//! Speculation and commitment on a [`Timeline`] driven by external ticks.
//!
//! Each attempt owns a future. The timeline polls without waiting and validates
//! ready output before commitment. The kernel materializes accepted cells from
//! the in-memory log and content map into durable CAS and score blocks.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;
use std::sync::Arc;

use kaijutsu_cas::ContentHash;
use kaijutsu_types::{PrincipalId, Span, Tick, TickDelta, TrackId};

use crate::cell::{Body, Cell, CellState, Fallback, Recipe, ResolverId};
use crate::content::{ContentRef, ContextHash};
use crate::resolver::{ResolverCtx, Resolver};
use crate::{CostSample, Disposition, SampleOutcome, FallbackReason, Readiness, ResolveFuture, WorkId, WorkStatus};

/// How many measured attempts each resolver's cost window keeps.
pub const COST_WINDOW: usize = 32;

/// How many of a performer's newest samples [`Timeline::measured_cost`] reads.
pub const MEASURED_COST_SAMPLES: usize = 8;

/// The resolver id a requested fallback's recipe names; no resolver is
/// registered under it, so it settles through its fallback at commitment.
const REQUESTED_FALLBACK: &str = "requested_fallback";

/// Convert preparation costs into lead times at the external clock's tick rate.
/// `safety_factor` widens the initial lead; `commit_margin` leaves time between
/// the first commitment check and the intended start.
#[derive(Debug, Clone, Copy)]
pub struct TickClock {
    pub ticks_per_sec: f64,
    pub safety_factor: f64,
    pub commit_margin: TickDelta,
}

impl Default for TickClock {
    fn default() -> Self {
        Self {
            ticks_per_sec: 1.0,
            safety_factor: 1.5,
            commit_margin: TickDelta::new(1),
        }
    }
}

impl TickClock {
    fn validate(&self) {
        assert!(self.ticks_per_sec.is_finite() && self.ticks_per_sec > 0.0, "tick rate must be finite and positive");
        assert!(self.safety_factor.is_finite() && self.safety_factor >= 0.0, "lead safety factor must be finite and nonnegative");
        assert!(self.commit_margin.get() >= 0, "commit margin must be nonnegative");
    }
    /// Convert a wall-clock duration into ticks, rounding up so lead times are not underestimated.
    pub fn beats_for(&self, d: Duration) -> TickDelta {
        let ticks = (d.as_secs_f64() * self.ticks_per_sec).ceil();
        assert!(ticks.is_finite() && ticks < i64::MAX as f64, "lead time exceeds the tick range");
        TickDelta::new(ticks as i64)
    }

    fn duration_for(&self, ticks: TickDelta) -> Duration {
        Duration::from_secs_f64(ticks.get().max(0) as f64 / self.ticks_per_sec)
    }
}

/// The recovery action chosen at a squash, not the eventual output disposition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// A retry was started because at least `estimate_cost` remained. Its final
    /// settlement is scheduled at `start`; the retry can still fail or diverge.
    ReSpeculated,
    /// No time to recover — the required fallback fired.
    FellBack,
}

/// The most valuable output the system produces: a misprediction, with both the
/// predicted and the actual context digest, so you can see exactly where the
/// anticipation model was wrong — and what it cost.
#[derive(Debug, Clone)]
pub struct SquashEvent {
    pub work_id: WorkId,
    pub attempt: u32,
    pub at: Tick,
    pub start: Tick,
    pub predicted: ContextHash,
    pub actual: ContextHash,
    pub recovery: Recovery,
}

/// How many settled works and squash events a timeline keeps.
const HISTORY_LIMIT: usize = 256;

/// Default retention window for committed cells past materialization ack.
pub const COMMITTED_RETENTION: usize = HISTORY_LIMIT;

/// Default retention window for resolver failure events past failure ack.
pub const FAILURE_RETENTION: usize = HISTORY_LIMIT;

/// Ordered acknowledgment from the async materializer back to [`Timeline`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaterializeAck {
    /// Partial progress on a multi-artifact cell (e.g. source block inserted,
    /// derived sibling failed and awaits retry). Keeps the cell and its
    /// RAM-CAS bytes pinned until a matching `Complete` or `Skipped` arrives.
    Partial { index: usize, artifacts_done: usize },
    /// All artifacts (source + every derived sibling) for `index` are durable.
    Complete { index: usize },
    /// Poison cell explicitly skipped after exhausting its retry budget.
    Skipped { index: usize },
}

/// Errors surfaced loudly when an ack is out of order or a consumer falls
/// behind the timeline's retention window.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TimelineGapError {
    #[error("{kind} cursor {requested} fell behind trimmed base {base} (water {water})")]
    Trimmed { kind: &'static str, requested: usize, base: usize, water: usize },
    #[error("materialization ack out of order: expected logical index {expected}, got {got}")]
    OutOfOrderAck { expected: usize, got: usize },
    #[error("materialization ack for index {index} is already past ack water {ack_water}")]
    AlreadyAcked { index: usize, ack_water: usize },
    #[error("materialization ack for index {index} exceeds committed water {committed_len}")]
    FutureAck { index: usize, committed_len: usize },
    #[error(
        "materialization gap: {pending} unacked committed cell(s) exceed retention window \
         {retention} (ack_water {ack_water}, committed_len {committed_len})"
    )]
    LaggingPastRetention { ack_water: usize, committed_len: usize, pending: usize, retention: usize },
    #[error("failure ack out of order: expected logical index {expected}, got {got}")]
    OutOfOrderFailureAck { expected: usize, got: usize },
    #[error("failure ack for index {index} exceeds failure water {failure_len}")]
    FutureFailureAck { index: usize, failure_len: usize },
}

/// Snapshot of one committed cell header plus optional RAM-CAS bytes, copied
/// under a brief timeline lock so materialization runs lock-free off-thread.
#[derive(Debug, Clone)]
pub struct CommittedCellSnapshot {
    /// Logical committed index (stable across trims).
    pub index: usize,
    pub cell: Cell,
    /// Cloned bytes if still present in `Timeline.cas`; `None` if durable-only.
    pub cas_bytes: Option<Vec<u8>>,
}

/// A resolve that errored — recorded for Error-block surfacing and evals.
/// Sibling to [`SquashEvent`]: a squash is a recoverable misprediction; a
/// failure produced nothing (CAS read miss, validator reject).
#[derive(Debug, Clone)]
pub struct FailureEvent {
    /// Original input anchor for feedback, independent of current attachments.
    pub source_block: Option<kaijutsu_types::BlockId>,
    /// Absent for an emitted cell that could not be admitted.
    pub work_id: Option<WorkId>,
    pub attempt: u32,
    /// The playhead position when the failure was recorded.
    pub at: Tick,
    /// The failed cell's start tick — its intended musical position.
    pub start: Tick,
    /// Which resolver erred (the recipe's resolver id).
    pub resolver: ResolverId,
    /// The resolver's error string, preserved verbatim for surfacing.
    pub error: String,
    /// The principal whose cell failed; used to filter failures per producer
    /// when multiple producers share a track timeline.
    pub played_by: PrincipalId,
}

/// Engine bookkeeping wrapped around a deferred [`Cell`].
struct Scheduled {
    status: WorkStatus,
    order: u64,
    work: Option<ResolveFuture>,
    /// The resolver that prepares this cell. `None` for a requested fallback
    /// ([`Timeline::request_fallback`]): it never speculates, and settles
    /// through its recipe's fallback at its commitment.
    resolver: Option<Arc<dyn Resolver>>,
    observed_at: Tick,
    cell: Cell,
    start: Tick,
    commit_deadline: Tick,
    resolution: Option<crate::resolver::Resolution>,
    /// Exact refcount pin held for `resolution`'s `ContentHash` while ready in `future`.
    resolution_pin: Option<ContentHash>,
    /// Exact refcount pin held for `Fallback::Literal(cref)` while in `future`.
    literal_pin: Option<ContentHash>,
    /// Set once a squash re-speculated; the next commit check is at `start` and
    /// is the last — diverge there and the fallback fires.
    final_attempt: bool,
}

impl Scheduled {
    /// The resolver of resolver-backed work. Only such work speculates,
    /// polls, or validates a basis.
    fn resolver(&self) -> &Arc<dyn Resolver> {
        self.resolver.as_ref().expect("only resolver-backed work prepares")
    }

    /// The tick at which this cell's next lifecycle action is due, if any.
    fn next_at(&self) -> Option<Tick> {
        if self.resolver.is_none() {
            // A requested fallback settles at its commitment deadline.
            return Some(self.commit_deadline.max(self.observed_at));
        }
        match self.cell.state {
            CellState::Pending => Some(self.status.prepare_at),
            CellState::Speculating => Some(self.start),
            CellState::Speculated | CellState::Failed => Some((if self.final_attempt {
                self.start
            } else {
                self.commit_deadline
            }).max(self.observed_at)),
            _ => None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ScheduleError {
    #[error("cannot schedule a concrete cell as deferred work")]
    NotDeferred,
    #[error("cannot schedule at {start:?}: behind the playhead {now:?} — no room to speculate")]
    InThePast { start: Tick, now: Tick },
    #[error("unknown resolver: {0}")]
    UnknownResolver(String),
    #[error("timeline has reached its capacity of {0} open work items")]
    AtCapacity(usize),
    #[error("work is no longer pending on this timeline")]
    NotPending,
    #[error("the supplied resolver does not match the recipe")]
    ResolverMismatch,
}

/// Why a [`Timeline::seed_playhead`] call was rejected. Seeding is only valid on a
/// virgin timeline.
#[derive(Debug, thiserror::Error)]
pub enum SeedError {
    #[error(
        "cannot seed playhead to {at:?}: timeline is not virgin \
         (playhead {playhead:?}, {future} future cell(s), {committed} committed, {admitted} admitted)"
    )]
    NotVirgin {
        at: Tick,
        playhead: Tick,
        future: usize,
        committed: usize,
        admitted: u64,
    },
}

/// A single context's timeline: committed past + open future, over one store.
pub struct Timeline {
    clock: TickClock,
    playhead: Tick,
    resolvers: HashMap<String, Arc<dyn Resolver>>,
    /// The mutable context resolvers read (a beat counter, environment, …).
    ambient: HashMap<String, Vec<u8>>,
    /// The open future: deferred cells ahead of the commit point.
    future: Vec<Scheduled>,
    capacity: usize,
    next_order: u64,
    history: VecDeque<WorkStatus>,
    /// The durable past (retained window; logical index 0 starts at `committed_base`).
    committed: Vec<Cell>,
    /// Logical index of `committed[0]`.
    committed_base: usize,
    /// Retention cap for acked committed cells.
    committed_retention: usize,
    /// Next logical committed index awaiting a full (`Complete` / `Skipped`) ack.
    materialize_ack: usize,
    /// Unacked committed cells dropped by hard-cap eviction or lagging recovery.
    unacked_committed_drops: u64,
    /// Active partial-sibling progress (`(logical_index, artifacts_done)`).
    partial_materialize: Option<(usize, usize)>,
    /// Parallel to `committed`: `Some(hash)` iff that cell holds a live pin in `cas_pins`.
    cell_cas_pins: Vec<Option<ContentHash>>,
    /// Parallel to `committed`: `true` iff the cell was acked with `MaterializeAck::Skipped`
    /// and must therefore never satisfy `UseLastGood`.
    cell_skipped: Vec<bool>,
    /// Latest eligible non-repeat phrase per `(track, performer)`, preserved even
    /// if 256+ `PrincipalId::beat()` repeat copies evict the performer's original
    /// cell from the retained `committed` window.
    last_good_by_performer: HashMap<(TrackId, PrincipalId), (Tick, ContentRef)>,
    /// The content store (in-RAM stand-in for CAS). Crystallized at commit and
    /// evicted only when its refcount in `cas_pins` reaches zero.
    cas: HashMap<ContentHash, Vec<u8>>,
    /// Exact refcount of every live reference to a `ContentHash` across unacked
    /// committed cells, partial siblings, ready in-flight resolutions, and
    /// `Fallback::Literal` recipes in `future`.
    cas_pins: HashMap<ContentHash, usize>,
    /// The squash ledger — the bill, and the anticipation-model feedback. Keeps
    /// the newest [`HISTORY_LIMIT`] events.
    squashes: Vec<SquashEvent>,
    /// Resolver errors, drained by the kernel into each producer's conversation.
    /// Failed work keeps its deadline until its declared fallback settles.
    failures: Vec<FailureEvent>,
    /// Logical index of `failures[0]`.
    failure_base: usize,
    /// Retention cap for acked failure events.
    failure_retention: usize,
    /// Next logical failure index awaiting delivery ack.
    failure_ack: usize,
    /// Unacked failure events dropped by hard-cap eviction or lagging recovery.
    unacked_failure_drops: u64,
    /// The newest measured attempts per resolver id, oldest first, kept as raw
    /// samples. Nothing reads them yet; predictions will roll them on the fly.
    costs: HashMap<String, VecDeque<CostSample>>,

}

impl Timeline {
    pub fn new(clock: TickClock) -> Self {
        clock.validate();
        Self {
            clock,
            playhead: Tick::ZERO,
            resolvers: HashMap::new(),
            ambient: HashMap::new(),
            future: Vec::new(),
            capacity: 64,
            next_order: 0,
            history: VecDeque::new(),
            committed: Vec::new(),
            committed_base: 0,
            committed_retention: COMMITTED_RETENTION,
            materialize_ack: 0,
            unacked_committed_drops: 0,
            partial_materialize: None,
            cell_cas_pins: Vec::new(),
            cell_skipped: Vec::new(),
            last_good_by_performer: HashMap::new(),
            cas: HashMap::new(),
            cas_pins: HashMap::new(),
            squashes: Vec::new(),
            failures: Vec::new(),
            failure_base: 0,
            failure_retention: FAILURE_RETENTION,
            failure_ack: 0,
            unacked_failure_drops: 0,
            costs: HashMap::new(),
        }
    }

    fn add_cas_pin(&mut self, hash: &ContentHash) {
        *self.cas_pins.entry(hash.clone()).or_insert(0) += 1;
    }

    fn release_cas_pin(&mut self, hash: &ContentHash) {
        if let Some(count) = self.cas_pins.get_mut(hash) {
            debug_assert!(*count > 0, "cas pin count underflow for {}", hash.as_str());
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.cas_pins.remove(hash);
                self.cas.remove(hash);
            }
        } else {
            debug_assert!(
                false,
                "release_cas_pin called for unpinned hash {}",
                hash.as_str()
            );
        }
    }

    fn release_scheduled_pins(&mut self, mut s: Scheduled) {
        if let Some(hash) = s.resolution_pin.take() {
            self.release_cas_pin(&hash);
        }
        if let Some(hash) = s.literal_pin.take() {
            self.release_cas_pin(&hash);
        }
    }

    fn push_committed_cell(&mut self, cell: Cell, pin_hash: Option<ContentHash>) {
        if let Some(ref hash) = pin_hash {
            self.add_cas_pin(hash);
        }
        if cell.played_by != PrincipalId::beat()
            && let Body::Concrete(cref) = &cell.body
        {
            let key = (cell.track.clone(), cell.played_by);
            let should_update = self
                .last_good_by_performer
                .get(&key)
                .is_none_or(|(tick, _)| cell.span.start >= *tick);
            if should_update {
                self.last_good_by_performer
                    .insert(key, (cell.span.start, cref.clone()));
            }
        }
        self.committed.push(cell);
        self.cell_cas_pins.push(pin_hash);
        self.cell_skipped.push(false);
        self.trim_committed();
    }

    fn recompute_last_good_for(&mut self, track: &TrackId, performer: PrincipalId) {
        if performer == PrincipalId::beat() {
            return;
        }
        let latest = self
            .committed
            .iter()
            .zip(self.cell_skipped.iter())
            .filter(|(_, skipped)| !**skipped)
            .filter(|(c, _)| &c.track == track && c.played_by == performer)
            .filter_map(|(c, _)| match &c.body {
                Body::Concrete(cref) => Some((c.span.start, cref.clone())),
                _ => None,
            })
            .max_by_key(|(t, _)| *t);
        let key = (track.clone(), performer);
        match latest {
            Some(entry) => {
                self.last_good_by_performer.insert(key, entry);
            }
            None => {
                self.last_good_by_performer.remove(&key);
            }
        }
    }

    fn push_failure(&mut self, event: FailureEvent) {
        self.failures.push(event);
        self.trim_failures();
    }

    fn committed_hard_cap(&self) -> usize {
        self.committed_retention.saturating_mul(2)
    }

    fn failure_hard_cap(&self) -> usize {
        self.failure_retention.saturating_mul(2)
    }

    fn trim_committed(&mut self) -> usize {
        let mut trimmed = 0;
        let excess = self.committed.len().saturating_sub(self.committed_retention);
        if excess > 0 {
            let acked_available = self.materialize_ack.saturating_sub(self.committed_base);
            let acked_trim = excess.min(acked_available);
            if acked_trim > 0 {
                for pin in &self.cell_cas_pins[..acked_trim] {
                    debug_assert!(
                        pin.is_none(),
                        "trim_committed: acked cell still holds a live CAS pin"
                    );
                }
                self.committed.drain(..acked_trim);
                self.cell_cas_pins.drain(..acked_trim);
                self.cell_skipped.drain(..acked_trim);
                self.committed_base += acked_trim;
                trimmed += acked_trim;
            }
        }
        // Hard unacked ceiling (`2 * committed_retention`) prevents unbounded
        // RAM growth when a consumer stalls or stops acking.
        let hard_excess = self.committed.len().saturating_sub(self.committed_hard_cap());
        if hard_excess > 0 {
            let dropped_pins: Vec<ContentHash> = self
                .cell_cas_pins
                .drain(..hard_excess)
                .flatten()
                .collect();
            for hash in dropped_pins {
                self.release_cas_pin(&hash);
            }
            self.committed.drain(..hard_excess);
            self.cell_skipped.drain(..hard_excess);
            self.committed_base += hard_excess;
            if self.materialize_ack < self.committed_base {
                let unacked_dropped = self.committed_base - self.materialize_ack;
                self.materialize_ack = self.committed_base;
                self.unacked_committed_drops += unacked_dropped as u64;
                if let Some((partial_idx, _)) = self.partial_materialize
                    && partial_idx < self.materialize_ack
                {
                    self.partial_materialize = None;
                }
            }
            trimmed += hard_excess;
        }
        trimmed
    }

    fn trim_failures(&mut self) -> usize {
        let mut trimmed = 0;
        let excess = self.failures.len().saturating_sub(self.failure_retention);
        if excess > 0 {
            let acked_available = self.failure_ack.saturating_sub(self.failure_base);
            let acked_trim = excess.min(acked_available);
            if acked_trim > 0 {
                self.failures.drain(..acked_trim);
                self.failure_base += acked_trim;
                trimmed += acked_trim;
            }
        }
        let hard_excess = self.failures.len().saturating_sub(self.failure_hard_cap());
        if hard_excess > 0 {
            self.failures.drain(..hard_excess);
            self.failure_base += hard_excess;
            if self.failure_ack < self.failure_base {
                let unacked_dropped = self.failure_base - self.failure_ack;
                self.failure_ack = self.failure_base;
                self.unacked_failure_drops += unacked_dropped as u64;
            }
            trimmed += hard_excess;
        }
        trimmed
    }

    pub fn register_resolver(&mut self, resolver: Box<dyn Resolver>) {
        self.resolvers.insert(resolver.id().0, Arc::from(resolver));
    }

    pub fn with_capacity(clock: TickClock, capacity: std::num::NonZeroUsize) -> Self {
        let mut timeline = Self::new(clock);
        timeline.capacity = capacity.get();
        timeline
    }

    /// Open work and the most recent [`HISTORY_LIMIT`] dispositions, local to this timeline.
    pub fn statuses(&self) -> Vec<WorkStatus> {
        self.history.iter().chain(self.future.iter().map(|s| &s.status)).cloned().collect()
    }

    /// The newest measured attempts of one resolver, oldest first.
    pub fn cost_samples(&self, resolver: &ResolverId) -> impl Iterator<Item = &CostSample> {
        self.costs.get(&resolver.0).into_iter().flatten()
    }

    /// What one performer's work through one resolver has recently cost in
    /// wall-clock time: the largest `queued + compute` among that performer's
    /// newest [`MEASURED_COST_SAMPLES`] samples. A `Missed` sample counts at
    /// its lower bound. `None` when the performer has no sample.
    pub fn measured_cost(&self, resolver: &ResolverId, played_by: PrincipalId) -> Option<Duration> {
        let mine: Vec<_> = self.cost_samples(resolver).filter(|s| s.played_by == played_by).collect();
        mine[mine.len().saturating_sub(MEASURED_COST_SAMPLES)..]
            .iter()
            .map(|s| s.timing.queued + s.timing.compute)
            .max()
    }

    pub fn status(&self, id: WorkId) -> Option<&WorkStatus> {
        self.future.iter().map(|s| &s.status).chain(self.history.iter()).find(|s| s.id == id)
    }

    fn finish(&mut self, mut status: WorkStatus, disposition: Disposition) {
        status.settled_at = Some(self.playhead);
        status.disposition = Some(disposition);
        if self.history.len() == HISTORY_LIMIT {
            self.history.pop_front();
        }
        self.history.push_back(status);
    }

    pub fn cancel(&mut self, id: WorkId) -> bool {
        let Some(idx) = self.future.iter().position(|s| s.status.id == id) else { return false };
        let mut s = self.future.swap_remove(idx);
        let status = s.status.clone();
        if let Some(hash) = s.resolution_pin.take() {
            self.release_cas_pin(&hash);
        }
        if let Some(hash) = s.literal_pin.take() {
            self.release_cas_pin(&hash);
        }
        self.finish(status, Disposition::Cancelled);
        true
    }

    /// Validate and admit the replacement before cancelling its predecessor.
    pub fn supersede(&mut self, id: WorkId, cell: Cell) -> Result<WorkId, ScheduleError> {
        let idx = self.future.iter().position(|s| s.status.id == id).ok_or(ScheduleError::NotPending)?;
        let by = self.schedule_inner(cell, true, None)?;
        let mut old = self.future.swap_remove(idx);
        let status = old.status.clone();
        if let Some(hash) = old.resolution_pin.take() {
            self.release_cas_pin(&hash);
        }
        if let Some(hash) = old.literal_pin.take() {
            self.release_cas_pin(&hash);
        }
        self.finish(status, Disposition::Superseded { by });
        drop(old.work);
        drop(old.resolver);
        let idx = self.future.iter().position(|s| s.status.id == by).expect("replacement was admitted");
        if self.future[idx].status.prepare_at <= self.playhead {
            self.speculate(idx);
        }
        Ok(by)
    }

    /// Use this rate for future admissions. Already admitted work retains the
    /// deadlines derived from the rate in force when it was scheduled.
    pub fn set_clock(&mut self, clock: TickClock) {
        clock.validate();
        self.clock = clock;
    }

    /// TEST-ONLY: the `prepare_at` tick of the Nth open-future cell, so a test
    /// can assert [`set_clock`](Self::set_clock) re-derived the speculation lead.
    #[cfg(any(test, feature = "test-util"))]
    pub fn scheduled_speculate_at(&self, idx: usize) -> Option<Tick> {
        self.future.get(idx).map(|s| s.status.prepare_at)
    }

    /// TEST-ONLY: the timeline's current speculation [`TickClock`], so a kernel/
    /// scheduler test can assert a tempo change slaved the new clock down here.
    #[cfg(any(test, feature = "test-util"))]
    pub fn clock_for_test(&self) -> TickClock {
        self.clock
    }

    /// Poke the ambient context — what a real beat / environment / sibling event
    /// would mutate between turns. Changing this between a speculate and its
    /// commit is what drives a squash.
    pub fn set_ambient(&mut self, key: impl Into<String>, value: impl Into<Vec<u8>>) {
        self.ambient.insert(key.into(), value.into());
    }

    /// TEST-ONLY: push a pre-built concrete cell straight into the committed log
    /// without writing its bytes to RAM-CAS, to test missing-CAS handling.
    #[cfg(any(test, feature = "test-util"))]
    pub fn push_committed_for_test(&mut self, cell: Cell) {
        self.push_committed_cell(cell, None);
    }

    /// Rehydrate a virgin timeline's committed log from durable history so
    /// `UseLastGood` (`last_committed_content_in`) sees prior phrases across a
    /// restart. Each cell's `played_by` must identify its performer (or
    /// [`PrincipalId::beat()`] for transport copies). Panics if `committed` is
    /// non-empty; empty `cells` is a no-op.
    pub fn rehydrate_committed(&mut self, cells: Vec<Cell>) {
        assert!(
            self.committed.is_empty() && self.committed_base == 0,
            "rehydrate_committed requires a virgin timeline (committed must be empty)"
        );
        let count = cells.len();
        self.last_good_by_performer.clear();
        for cell in &cells {
            if cell.played_by != PrincipalId::beat()
                && let Body::Concrete(cref) = &cell.body
            {
                let key = (cell.track.clone(), cell.played_by);
                let should_update = self
                    .last_good_by_performer
                    .get(&key)
                    .is_none_or(|(tick, _)| cell.span.start >= *tick);
                if should_update {
                    self.last_good_by_performer
                        .insert(key, (cell.span.start, cref.clone()));
                }
            }
        }
        self.committed = cells;
        self.cell_cas_pins = vec![None; count];
        self.cell_skipped = vec![false; count];
        self.committed_base = 0;
        self.materialize_ack = count;
        self.partial_materialize = None;
        self.trim_committed();
    }

    pub fn playhead(&self) -> Tick {
        self.playhead
    }
    pub fn committed(&self) -> &[Cell] {
        &self.committed
    }
    /// The newest [`HISTORY_LIMIT`] squash events, oldest first.
    pub fn squashes(&self) -> &[SquashEvent] {
        &self.squashes
    }

    fn record_squash(&mut self, event: SquashEvent) {
        if self.squashes.len() == HISTORY_LIMIT {
            self.squashes.remove(0);
        }
        self.squashes.push(event);
    }
    /// Every resolver error, recorded when observed. The kernel drains these
    /// into Error blocks independently of the later fallback commitment.
    pub fn failures(&self) -> &[FailureEvent] {
        &self.failures
    }

    /// Configure retention windows for committed cells and failure events.
    pub fn with_retention(mut self, committed_retention: usize, failure_retention: usize) -> Self {
        self.committed_retention = committed_retention.max(1);
        self.failure_retention = failure_retention.max(1);
        self.trim_committed();
        self.trim_failures();
        self
    }

    /// Total unacked committed cells dropped via hard-cap eviction or lagging recovery.
    pub fn unacked_committed_drops(&self) -> u64 {
        self.unacked_committed_drops
    }

    /// Total unacked failure events dropped via hard-cap eviction or lagging recovery.
    pub fn unacked_failure_drops(&self) -> u64 {
        self.unacked_failure_drops
    }

    /// Advance `materialize_ack` past cells that fell beyond `committed_retention`,
    /// releasing their RAM-CAS pins and trimming them so snapshotting can resume.
    /// Returns `(dropped_unacked_count, new_ack_water)`.
    pub fn fast_forward_lagging_ack(&mut self) -> (usize, usize) {
        let committed_len = self.committed_len();
        let target_ack = committed_len.saturating_sub(self.committed_retention);
        if target_ack <= self.materialize_ack {
            return (0, self.materialize_ack);
        }
        let start_offset = self.materialize_ack.saturating_sub(self.committed_base);
        let end_offset = target_ack
            .saturating_sub(self.committed_base)
            .min(self.cell_cas_pins.len());
        let mut dropped_pins = Vec::new();
        for pin in &mut self.cell_cas_pins[start_offset..end_offset] {
            if let Some(hash) = pin.take() {
                dropped_pins.push(hash);
            }
        }
        for hash in dropped_pins {
            self.release_cas_pin(&hash);
        }
        let dropped = target_ack - self.materialize_ack;
        self.materialize_ack = target_ack;
        if let Some((partial_idx, _)) = self.partial_materialize
            && partial_idx < self.materialize_ack
        {
            self.partial_materialize = None;
        }
        self.unacked_committed_drops += dropped as u64;
        self.trim_committed();
        (dropped, self.materialize_ack)
    }

    /// Advance `failure_ack` past failure events that fell beyond `failure_retention`
    /// and trim them. Returns `(dropped_unacked_count, new_failure_ack)`.
    pub fn fast_forward_lagging_failures(&mut self) -> (usize, usize) {
        let failure_len = self.failure_len();
        let target_ack = failure_len.saturating_sub(self.failure_retention);
        if target_ack <= self.failure_ack {
            return (0, self.failure_ack);
        }
        let dropped = target_ack - self.failure_ack;
        self.failure_ack = target_ack;
        self.unacked_failure_drops += dropped as u64;
        self.trim_failures();
        (dropped, self.failure_ack)
    }

    /// Logical index of `committed()[0]`.
    pub fn committed_base(&self) -> usize {
        self.committed_base
    }

    /// Total logical committed cell count (`committed_base() + committed().len()`).
    pub fn committed_len(&self) -> usize {
        self.committed_base + self.committed.len()
    }

    /// Fetch a committed cell by logical index; errors loudly if trimmed.
    pub fn committed_get(&self, logical_index: usize) -> Result<Option<&Cell>, TimelineGapError> {
        if logical_index < self.committed_base {
            return Err(TimelineGapError::Trimmed {
                kind: "committed",
                requested: logical_index,
                base: self.committed_base,
                water: self.committed_len(),
            });
        }
        Ok(self.committed.get(logical_index - self.committed_base))
    }

    /// Slice committed cells starting at `logical_index`; errors loudly if trimmed.
    pub fn committed_from(&self, logical_index: usize) -> Result<&[Cell], TimelineGapError> {
        if logical_index < self.committed_base {
            return Err(TimelineGapError::Trimmed {
                kind: "committed",
                requested: logical_index,
                base: self.committed_base,
                water: self.committed_len(),
            });
        }
        let start = (logical_index - self.committed_base).min(self.committed.len());
        Ok(&self.committed[start..])
    }

    /// Next logical committed index awaiting a full (`Complete`/`Skipped`) ack.
    pub fn materialize_ack_water(&self) -> usize {
        self.materialize_ack
    }

    /// Number of entries currently retained in RAM-only `Timeline.cas`.
    pub fn cas_len(&self) -> usize {
        self.cas.len()
    }

    /// Active pin count for `hash` across all live references in `Timeline`.
    pub fn cas_pin_count(&self, hash: &ContentHash) -> usize {
        self.cas_pins.get(hash).copied().unwrap_or(0)
    }

    /// Every `ContentHash` currently referenced by this timeline (active pins,
    /// RAM CAS entries, retained committed cells, scheduled future recipes/fallbacks,
    /// and `UseLastGood` cache). Used by CAS mark-and-sweep GC to keep live track
    /// media intact.
    pub fn live_cas_hashes(&self) -> Vec<ContentHash> {
        let mut seen = std::collections::HashSet::new();
        for (hash, &count) in &self.cas_pins {
            if count > 0 {
                seen.insert(hash.clone());
            }
        }
        for hash in self.cas.keys() {
            seen.insert(hash.clone());
        }
        for cell in &self.committed {
            if let Body::Concrete(ref cref) = cell.body {
                seen.insert(cref.hash.clone());
            }
        }
        for sched in &self.future {
            match &sched.cell.body {
                Body::Concrete(cref) => {
                    seen.insert(cref.hash.clone());
                }
                Body::Deferred(recipe) => {
                    if let Some(h) = recipe.params.get("hash").and_then(|v| v.as_str())
                        && let Ok(parsed) = ContentHash::from_str_checked(h)
                    {
                        seen.insert(parsed);
                    }
                    if let Fallback::Literal(ref cref) = recipe.fallback {
                        seen.insert(cref.hash.clone());
                    }
                }
            }
        }
        for (_, cref) in self.last_good_by_performer.values() {
            seen.insert(cref.hash.clone());
        }
        seen.into_iter().collect()
    }

    /// Deliver an ordered materialization ack (`Partial`, `Complete`, or `Skipped`).
    /// Returns the number of committed cells trimmed.
    pub fn ack_materialized(&mut self, ack: MaterializeAck) -> Result<usize, TimelineGapError> {
        let committed_len = self.committed_len();
        match ack {
            MaterializeAck::Partial { index, artifacts_done } => {
                if index >= committed_len {
                    return Err(TimelineGapError::FutureAck { index, committed_len });
                }
                if index < self.materialize_ack {
                    return Err(TimelineGapError::AlreadyAcked {
                        index,
                        ack_water: self.materialize_ack,
                    });
                }
                if index > self.materialize_ack {
                    return Err(TimelineGapError::OutOfOrderAck {
                        expected: self.materialize_ack,
                        got: index,
                    });
                }
                self.partial_materialize = Some((index, artifacts_done));
                Ok(0)
            }
            MaterializeAck::Complete { index } | MaterializeAck::Skipped { index } => {
                if index >= committed_len {
                    return Err(TimelineGapError::FutureAck { index, committed_len });
                }
                if index < self.materialize_ack {
                    return Err(TimelineGapError::AlreadyAcked {
                        index,
                        ack_water: self.materialize_ack,
                    });
                }
                if index > self.materialize_ack {
                    return Err(TimelineGapError::OutOfOrderAck {
                        expected: self.materialize_ack,
                        got: index,
                    });
                }
                let offset = index - self.committed_base;
                if let Some(hash) = self.cell_cas_pins[offset].take() {
                    self.release_cas_pin(&hash);
                }
                if matches!(ack, MaterializeAck::Skipped { .. }) {
                    self.cell_skipped[offset] = true;
                    let track = self.committed[offset].track.clone();
                    let played_by = self.committed[offset].played_by;
                    self.recompute_last_good_for(&track, played_by);
                }
                self.partial_materialize = None;
                self.materialize_ack += 1;
                Ok(self.trim_committed())
            }
        }
    }

    /// Copy committed cell headers and any RAM-CAS bytes starting at `high_water`.
    pub fn snapshot_committed_since(
        &self,
        high_water: usize,
    ) -> Result<Vec<CommittedCellSnapshot>, TimelineGapError> {
        let committed_len = self.committed_len();
        if high_water < self.committed_base {
            return Err(TimelineGapError::Trimmed {
                kind: "committed",
                requested: high_water,
                base: self.committed_base,
                water: committed_len,
            });
        }
        let pending = committed_len.saturating_sub(self.materialize_ack);
        if pending > self.committed_retention {
            return Err(TimelineGapError::LaggingPastRetention {
                ack_water: self.materialize_ack,
                committed_len,
                pending,
                retention: self.committed_retention,
            });
        }
        let start = (high_water - self.committed_base).min(self.committed.len());
        Ok(self.committed[start..]
            .iter()
            .enumerate()
            .map(|(offset, cell)| {
                let cas_bytes = match &cell.body {
                    Body::Concrete(cref) => self.cas.get(&cref.hash).cloned(),
                    Body::Deferred(_) => None,
                };
                CommittedCellSnapshot {
                    index: self.committed_base + start + offset,
                    cell: cell.clone(),
                    cas_bytes,
                }
            })
            .collect())
    }

    /// Logical index of `failures()[0]`.
    pub fn failure_base(&self) -> usize {
        self.failure_base
    }

    /// Total logical failure count (`failure_base() + failures().len()`).
    pub fn failure_len(&self) -> usize {
        self.failure_base + self.failures.len()
    }

    /// Next logical failure index awaiting delivery ack.
    pub fn failure_ack_water(&self) -> usize {
        self.failure_ack
    }

    /// Slice failures starting at `logical_index`; errors loudly if trimmed.
    pub fn failures_from(&self, logical_index: usize) -> Result<&[FailureEvent], TimelineGapError> {
        if logical_index < self.failure_base {
            return Err(TimelineGapError::Trimmed {
                kind: "failures",
                requested: logical_index,
                base: self.failure_base,
                water: self.failure_len(),
            });
        }
        let start = (logical_index - self.failure_base).min(self.failures.len());
        Ok(&self.failures[start..])
    }

    /// Confirm failures strictly before `next_water` have been delivered or moved
    /// to lost+found. Returns the number of failure entries trimmed.
    pub fn ack_failures_through(&mut self, next_water: usize) -> Result<usize, TimelineGapError> {
        if next_water < self.failure_ack {
            return Err(TimelineGapError::OutOfOrderFailureAck {
                expected: self.failure_ack,
                got: next_water,
            });
        }
        let failure_len = self.failure_len();
        if next_water > failure_len {
            return Err(TimelineGapError::FutureFailureAck {
                index: next_water,
                failure_len,
            });
        }
        self.failure_ack = next_water;
        Ok(self.trim_failures())
    }
    /// Cells awaiting resolution, commitment, or their declared fallback.
    pub fn future_len(&self) -> usize {
        self.future.len()
    }
    /// Fetch crystallized content bytes by hash (in-RAM CAS).
    pub fn content_bytes(&self, hash: &ContentHash) -> Option<&[u8]> {
        self.cas.get(hash).map(|v| v.as_slice())
    }

    /// Schedule a deferred cell. Derives its lead time from `estimate_cost`:
    /// `prepare_at = start − beats_for(estimate × safety)`,
    /// `commit_deadline = start − commit_margin`.
    pub fn schedule(&mut self, cell: Cell) -> Result<WorkId, ScheduleError> {
        self.schedule_inner(cell, false, None)
    }

    /// Admit a dedicated preparation owner and capture its basis immediately.
    /// The resolver belongs to this work item, not the shared registry. Dropping
    /// or rejecting the admission releases it and its pending output channel.
    pub fn schedule_preparing(&mut self, cell: Cell, resolver: Box<dyn Resolver>) -> Result<WorkId, ScheduleError> {
        self.schedule_inner(cell, false, Some(resolver))
    }

    /// Admit an item that runs no resolver and settles through `fallback` at
    /// its commitment (`span.start` less the commit margin), as failed work
    /// does: [`Fallback::UseLastGood`] repeats `played_by`'s latest committed
    /// phrase on `track` at or before `span.start`, chosen at that commitment,
    /// or leaves silence when there is none. A repeat or literal is played by
    /// [`PrincipalId::beat()`]. The disposition is a fallback with
    /// [`FallbackReason::Requested`]. The item records no failure and no cost
    /// sample, and it is not [`open_work`](Self::open_work); it does take one
    /// of the timeline's capacity slots until it settles.
    pub fn request_fallback(&mut self, span: Span, track: TrackId, played_by: PrincipalId, fallback: Fallback) -> Result<WorkId, ScheduleError> {
        self.check_admission(span.start, false)?;
        let cell = Cell::deferred_on(span, Recipe {
            resolver: ResolverId::new(REQUESTED_FALLBACK),
            params: serde_json::Value::Null,
            query: crate::cell::ContextQuery::default(),
            fallback,
        }, track, played_by);
        let commit_deadline = span.start - self.clock.commit_margin;
        Ok(self.push_scheduled(cell, None, Duration::ZERO, commit_deadline))
    }

    /// The items `played_by` has admitted through a resolver that have not
    /// settled. A requested fallback is not counted.
    pub fn open_work(&self, played_by: PrincipalId) -> usize {
        self.future.iter().filter(|s| s.resolver.is_some() && s.status.played_by == played_by).count()
    }

    /// Refuse admission at capacity or at or behind the playhead.
    fn check_admission(&self, start: Tick, replacing: bool) -> Result<(), ScheduleError> {
        if !replacing && self.future.len() >= self.capacity {
            return Err(ScheduleError::AtCapacity(self.capacity));
        }
        if start <= self.playhead {
            return Err(ScheduleError::InThePast {
                start,
                now: self.playhead,
            });
        }
        Ok(())
    }

    /// Add an admitted item to the open future and return its id.
    fn push_scheduled(&mut self, cell: Cell, resolver: Option<Arc<dyn Resolver>>, est: Duration, prepare_at: Tick) -> WorkId {
        let start = cell.span.start;
        let id = WorkId(uuid::Uuid::new_v4());
        let order = self.next_order;
        self.next_order = self.next_order.checked_add(1).expect("timeline admission order overflow");
        let literal_pin = match &cell.body {
            Body::Deferred(recipe) => match &recipe.fallback {
                Fallback::Literal(cref) => {
                    self.add_cas_pin(&cref.hash);
                    Some(cref.hash.clone())
                }
                _ => None,
            },
            Body::Concrete(_) => None,
        };
        self.future.push(Scheduled {
            status: WorkStatus {
                id, track: cell.track.clone(), played_by: cell.played_by,
                start, admitted_at: self.playhead,
                estimate: self.clock.beats_for(est),
                estimate_wall: est,
                prepare_at,
                attempt: 0,
                started_at: None, ready_at: None, readiness: Readiness::Queued,
                predicted: None, actual: None, valid: None, error: None,
                timing: None, settled_at: None, disposition: None,
            },
            order,
            work: None,
            resolver,
            observed_at: self.playhead,
            start,
            commit_deadline: start - self.clock.commit_margin,
            resolution: None,
            resolution_pin: None,
            literal_pin,
            final_attempt: false,
            cell,
        });
        id
    }

    fn schedule_inner(&mut self, cell: Cell, replacing: bool, owned: Option<Box<dyn Resolver>>) -> Result<WorkId, ScheduleError> {
        let Body::Deferred(recipe) = &cell.body else {
            return Err(ScheduleError::NotDeferred);
        };
        let start = cell.span.start;
        self.check_admission(start, replacing)?;
        let preparing = owned.is_some();
        let resolver: Arc<dyn Resolver> = match owned {
            Some(resolver) => {
                if resolver.id() != recipe.resolver { return Err(ScheduleError::ResolverMismatch); }
                Arc::from(resolver)
            }
            None => self.resolvers.get(&recipe.resolver.0)
                .ok_or_else(|| ScheduleError::UnknownResolver(recipe.resolver.0.clone()))?.clone(),
        };

        let ctx = CommittedCtx {
            now: start,
            ambient: &self.ambient,
            committed: &self.committed,
        };
        let est = resolver.estimate_cost(&recipe.params, &ctx);
        let lead = self.clock.beats_for(est.mul_f64(self.clock.safety_factor));
        let prepare_at = if preparing { self.playhead } else { start - lead };
        let id = self.push_scheduled(cell, Some(resolver), est, prepare_at);
        if !replacing {
            let idx = self.future.len() - 1;
            if self.future[idx].status.prepare_at <= self.playhead {
                self.speculate(idx);
            }
        }
        Ok(id)
    }

    /// Seed the playhead to `at` on a virgin timeline (before any cell is
    /// scheduled or committed), e.g. to restore musical time after a restart.
    /// Fires no lifecycle actions.
    pub fn seed_playhead(&mut self, at: Tick) -> Result<(), SeedError> {
        if self.playhead != Tick::ZERO || !self.future.is_empty() || !self.committed.is_empty() || self.next_order != 0 {
            return Err(SeedError::NotVirgin {
                at,
                playhead: self.playhead,
                future: self.future.len(),
                committed: self.committed.len(),
                admitted: self.next_order,
            });
        }
        self.playhead = at;
        Ok(())
    }

    /// Observe work at `target` and process due actions by intended start, then
    /// admission order. Equal ticks poll without advancing time; earlier ticks
    /// are ignored. Readiness and validation are stamped at `target`, not backdated.
    pub fn advance_to(&mut self, target: Tick) {
        if target < self.playhead {
            return;
        }
        self.playhead = target;
        // Completions belong to this observation tick; a result first observed
        // after `start` is too late.
        for idx in 0..self.future.len() {
            if self.future[idx].cell.state == CellState::Speculating && target <= self.future[idx].start {
                self.poll_work(idx);
            }
        }
        loop {
            let next = self.future.iter().enumerate()
                .filter(|(_, s)| s.next_at().is_some_and(|at| at <= target))
                .min_by_key(|(_, s)| (s.start, s.order))
                .map(|(idx, _)| idx);
            let Some(idx) = next else { break };
            if self.future[idx].resolver.is_none() {
                self.fire_fallback(idx, FallbackReason::Requested);
                continue;
            }
            if target > self.future[idx].start && self.future[idx].cell.state != CellState::Failed {
                self.fire_fallback(idx, FallbackReason::DeadlineMissed);
                continue;
            }
            match self.future[idx].cell.state {
                CellState::Pending => self.speculate(idx),
                CellState::Speculating => self.fire_fallback(idx, FallbackReason::DeadlineMissed),
                CellState::Speculated => self.commit_or_squash(idx),
                CellState::Failed => self.fire_fallback(idx, FallbackReason::ResolveFailed),
                _ => unreachable!("next_at only yields actionable states"),
            }
        }
    }

    /// Snapshot the basis and start an owned resolution without waiting for it.
    fn speculate(&mut self, idx: usize) {
        let recipe = self.deferred_recipe(idx);
        let resolver = self.future[idx].resolver();
        let ctx = CommittedCtx {
            now: self.future[idx].start,
            ambient: &self.ambient,
            committed: &self.committed,
        };
        let basis = resolver.compute_basis(&recipe.params, &ctx);
        let work = resolver.resolve(&recipe.params, &ctx);
        let s = &mut self.future[idx];
        debug_assert!(s.cell.state.can_advance_to(CellState::Speculating));
        s.cell.state = CellState::Speculating;
        s.status.attempt += 1;
        s.status.started_at = Some(self.playhead);
        s.status.ready_at = None;
        s.status.readiness = Readiness::Running;
        s.status.predicted = Some(basis.clone());
        s.status.actual = None;
        s.status.valid = None;
        s.status.timing = None;
        s.work = Some(work);
        self.poll_work(idx);
    }

    fn poll_work(&mut self, idx: usize) {
        let s = &mut self.future[idx];
        let mut ctx = std::task::Context::from_waker(std::task::Waker::noop());
        let polled = s.work.as_mut().expect("running work owns its future").as_mut().poll(&mut ctx);
        let std::task::Poll::Ready(result) = polled else { return };
        s.work = None;
        s.observed_at = self.playhead;
        let timing = match &result {
            Ok(res) => res.timing,
            Err(error) => error.timing,
        };
        s.status.timing = timing;
        if let Some(timing) = timing {
            let outcome = if result.is_ok() { SampleOutcome::Ready } else { SampleOutcome::Failed };
            let sample = CostSample {
                at: self.playhead, played_by: s.cell.played_by,
                estimate: s.status.estimate_wall, timing, outcome,
            };
            let resolver = s.resolver().id();
            self.record_cost(resolver, sample);
        }
        let res_pin = match &result {
            Ok(res) => Some(res.content_ref().hash),
            Err(_) => None,
        };
        if let Some(ref hash) = res_pin {
            self.add_cas_pin(hash);
        }
        let s = &mut self.future[idx];
        match result {
            Ok(res) => {
                debug_assert!(
                    s.resolution_pin.is_none(),
                    "poll_work overwriting an unreleased resolution_pin"
                );
                s.status.readiness = Readiness::Ready;
                s.status.ready_at = Some(self.playhead);
                s.resolution_pin = res_pin;
                s.resolution = Some(res);
                s.cell.state = CellState::Speculated;
            }
            Err(crate::resolver::ResolveError { message: error, .. }) => {
                s.status.readiness = Readiness::Failed;
                s.status.error = Some(error.clone());
                s.cell.state = CellState::Failed;
                let Body::Deferred(recipe) = &s.cell.body else { unreachable!("scheduled work is deferred") };
                let event = FailureEvent {
                    source_block: s.resolver().source_block(),
                    work_id: Some(s.status.id), attempt: s.status.attempt,
                    at: self.playhead, start: s.start, resolver: recipe.resolver.clone(),
                    error, played_by: s.cell.played_by,
                };
                self.push_failure(event);
            }
        }
    }

    /// At the commit deadline (or the final attempt at `start`): recompute the
    /// basis against current context. Match → commit + crystallize. Diverge →
    /// squash, then re-speculate if budget remains, else fire the fallback.
    fn commit_or_squash(&mut self, idx: usize) {
        let recipe = self.deferred_recipe(idx);
        // Basis validation sees the same intended start as speculation. The
        // current playhead measures the remaining recovery budget separately.
        let current_tick = self.playhead;
        let start = self.future[idx].start;

        let resolver = self.future[idx].resolver();
        let ctx = CommittedCtx {
            now: start,
            ambient: &self.ambient,
            committed: &self.committed,
        };
        let actual = resolver.compute_basis(&recipe.params, &ctx);
        let retry_allowed = resolver.can_respeculate();
        let predicted = self.future[idx].status.predicted.clone().expect("speculated");

        self.future[idx].status.actual = Some(actual.clone());
        self.future[idx].status.valid = Some(actual == predicted);
        if actual == predicted {
            self.commit(idx);
            return;
        }

        // --- squash ---------------------------------------------------------
        let est_cost = self.future[idx].status.estimate;
        let budget = start - current_tick; // ticks left until the content is actually needed
        let can_respeculate = retry_allowed && !self.future[idx].final_attempt && budget >= est_cost;

        let recovery = if can_respeculate {
            Recovery::ReSpeculated
        } else {
            Recovery::FellBack
        };
        self.record_squash(SquashEvent {
            work_id: self.future[idx].status.id,
            attempt: self.future[idx].status.attempt,
            at: current_tick,
            start,
            predicted,
            actual,
            recovery,
        });

        {
            let s = &mut self.future[idx];
            debug_assert!(s.cell.state.can_advance_to(CellState::Squashed));
            s.cell.state = CellState::Squashed;
        }

        if can_respeculate {
            // Re-speculate immediately against the new context; the next commit
            // check is the final one at `start`. The Squashed → Speculating edge
            // is legal; `speculate` re-enters from there.
            let old_pin = {
                let s = &mut self.future[idx];
                s.final_attempt = true;
                s.resolution = None;
                s.resolution_pin.take()
            };
            if let Some(hash) = old_pin {
                self.release_cas_pin(&hash);
            }
            self.speculate(idx);
        } else {
            self.fire_fallback(idx, FallbackReason::InvalidBasis);
        }
    }

    /// Commit: crystallize the speculated bytes to CAS, append the cell to the
    /// durable past, and release any emitted cells into the open future.
    fn commit(&mut self, idx: usize) {
        let mut s = self.future.swap_remove(idx);
        let res = s.resolution.take().expect("speculated has a resolution");
        let cref = res.content_ref();
        self.cas.entry(cref.hash.clone()).or_insert(res.bytes);

        debug_assert!(s.cell.state.can_advance_to(CellState::Committed));
        s.cell.body = Body::Concrete(cref.clone());
        s.cell.state = CellState::Committed;

        // The committing parent's lane + player are the authority for everything
        // it emits — an emission is part of the committing parent's act. Capture
        // them before the cell moves into the committed log.
        let parent_track = s.cell.track.clone();
        let parent_player = s.cell.played_by;
        let status = s.status.clone();
        // Add the committed cell's pin BEFORE releasing `Scheduled`'s pins so
        // the refcount never transiently drops to 0.
        self.push_committed_cell(s.cell, Some(cref.hash.clone()));
        if let Some(hash) = s.resolution_pin.take() {
            self.release_cas_pin(&hash);
        }
        if let Some(hash) = s.literal_pin.take() {
            self.release_cas_pin(&hash);
        }
        self.finish(status, Disposition::Committed { content: cref.clone() });

        // Emitted cells become real only on commit; squashed emissions vanish.
        for mut emitted in res.emitted {
            // An emission belongs to the committing parent's track and player.
            // Assert in debug and log+normalize in release so performance
            // continues without silently dropping the mismatch.
            debug_assert_eq!(
                emitted.track, parent_track,
                "emitted cell track must match the committing parent's track"
            );
            debug_assert_eq!(
                emitted.played_by, parent_player,
                "emitted cell played_by must match the committing parent's player"
            );
            if emitted.track != parent_track || emitted.played_by != parent_player {
                // Log BOTH axes (track and player): the guard above checks both, so
                // a player-only mismatch (track equal, played_by divergent) produces
                // this same error — without the player fields it would be
                // indistinguishable from a track mismatch in production logs.
                tracing::error!(
                    parent_track = parent_track.as_str(),
                    emitted_track = emitted.track.as_str(),
                    parent_player = %parent_player,
                    emitted_player = %emitted.played_by,
                    "emitted cell track/player diverged from committing parent; \
                     stamping with parent's values"
                );
            }
            emitted.track = parent_track.clone();
            emitted.played_by = parent_player;
            self.absorb_emitted(emitted);
        }
    }

    fn record_cost(&mut self, resolver: ResolverId, sample: CostSample) {
        let window = self.costs.entry(resolver.0).or_default();
        if window.len() == COST_WINDOW {
            window.pop_front();
        }
        window.push_back(sample);
    }

    /// Real-time miss handler.
    ///
    /// Fallback repeats and literals are authored by [`PrincipalId::beat()`]
    /// (transport-played, not player-played) and stay on the cell's `track`.
    /// A repeat uses the latest phrase the cell's own performer played on that track.
    fn fire_fallback(&mut self, idx: usize, reason: FallbackReason) {
        let s = self.future.swap_remove(idx);
        if s.cell.state == CellState::Speculating
            && let Some(started) = s.status.started_at
        {
            let ran = self.clock.duration_for(self.playhead - started);
            self.record_cost(s.resolver().id(), CostSample {
                at: self.playhead, played_by: s.cell.played_by, estimate: s.status.estimate_wall,
                timing: crate::Timing { queued: Duration::ZERO, compute: ran },
                outcome: SampleOutcome::Missed,
            });
        }
        let Body::Deferred(recipe) = &s.cell.body else { unreachable!("scheduled cells are deferred") };
        let policy = recipe.fallback.clone();
        let content = match &policy {
            Fallback::Skip => None,
            Fallback::UseLastGood => self.last_committed_content_in(&s.cell.track, s.cell.played_by, s.start),
            Fallback::Literal(content) => Some(content.clone()),
        };
        if let Some(content) = &content {
            self.push_committed_cell(
                Cell::concrete_on(s.cell.span, content.clone(), s.cell.track.clone(), PrincipalId::beat()),
                Some(content.hash.clone()),
            );
        }
        let status = s.status.clone();
        self.release_scheduled_pins(s);
        self.finish(status, Disposition::Fallback { reason, policy, content });
    }

    /// Place an emitted cell: a deferred emission re-enters scheduling; a concrete
    /// emission appends to the past without rewriting committed history.
    fn absorb_emitted(&mut self, cell: Cell) {
        match &cell.body {
            Body::Concrete(cref) => {
                let pin = Some(cref.hash.clone());
                self.push_committed_cell(cell, pin);
            }
            Body::Deferred(recipe) => {
                let resolver = recipe.resolver.clone();
                let start = cell.span.start;
                let played_by = cell.played_by;
                if let Err(error) = self.schedule(cell) {
                    self.push_failure(FailureEvent {
                        source_block: None,
                        work_id: None, attempt: 0,
                        at: self.playhead, start, resolver, played_by,
                        error: format!("emitted work was not admitted: {error}"),
                    });
                }
            }
        }
    }

    fn deferred_recipe(&self, idx: usize) -> Recipe {
        match &self.future[idx].cell.body {
            Body::Deferred(r) => r.clone(),
            Body::Concrete(_) => unreachable!("scheduled cells are deferred"),
        }
    }

    /// Most recent eligible committed content on `track` played by `performer`
    /// at or before `before` (what `UseLastGood` repeats).
    ///
    /// Scoped to both `track` and `performer`: another lane or performer's
    /// phrase does not satisfy `UseLastGood`, transport copies
    /// ([`PrincipalId::beat()`]) do not shadow the performer's own phrase,
    /// poison cells acked with [`MaterializeAck::Skipped`] are ineligible, and
    /// `last_good_by_performer` keeps the latest eligible phrase alive even if
    /// many transport repeat copies trim the retained committed window.
    fn last_committed_content_in(&self, track: &TrackId, performer: PrincipalId, before: Tick) -> Option<ContentRef> {
        let in_window = self
            .committed
            .iter()
            .zip(self.cell_skipped.iter())
            .filter(|(_, skipped)| !**skipped)
            .filter(|(c, _)| c.span.start <= before)
            .filter(|(c, _)| &c.track == track && c.played_by == performer)
            .filter_map(|(c, _)| match &c.body {
                Body::Concrete(cref) => Some((c.span.start, cref.clone())),
                _ => None,
            })
            .max_by_key(|(t, _)| *t);
        let cached = if performer == PrincipalId::beat() {
            None
        } else {
            self.last_good_by_performer
                .get(&(track.clone(), performer))
                .filter(|(t, _)| *t <= before)
                .cloned()
        };
        match (in_window, cached) {
            (Some((wt, wc)), Some((ct, cc))) => {
                if wt >= ct { Some(wc) } else { Some(cc) }
            }
            (Some((_, wc)), None) => Some(wc),
            (None, Some((_, cc))) => Some(cc),
            (None, None) => None,
        }
    }
}

/// Read-only committed view handed to a resolver. Uncommitted cells have no
/// representation here, so a speculation cannot read another speculation.
struct CommittedCtx<'a> {
    now: Tick,
    ambient: &'a HashMap<String, Vec<u8>>,
    committed: &'a [Cell],
}

impl ResolverCtx for CommittedCtx<'_> {
    fn now(&self) -> Tick {
        self.now
    }
    fn ambient(&self, key: &str) -> Option<Vec<u8>> {
        self.ambient.get(key).cloned()
    }
    /// Latest committed content across this timeline's lanes at or before the
    /// target tick. Model score admission uses this as part of its input basis.
    /// `last_committed_content_in` narrows the fallback read to one
    /// performer's cells on one lane.
    fn content_before(&self, tick: Tick) -> Option<ContentRef> {
        self.committed
            .iter()
            .filter(|c| c.span.start <= tick)
            .filter_map(|c| match &c.body {
                Body::Concrete(cref) => Some((c.span.start, cref.clone())),
                _ => None,
            })
            .max_by_key(|(t, _)| *t)
            .map(|(_, cref)| cref)
    }
    fn content_by(&self, performer: PrincipalId, tick: Tick) -> Option<ContentRef> {
        self.committed
            .iter()
            .filter(|c| c.played_by == performer && c.span.start <= tick)
            .filter_map(|c| match &c.body {
                Body::Concrete(cref) => Some((c.span.start, cref.clone())),
                _ => None,
            })
            .max_by_key(|(t, _)| *t)
            .map(|(_, cref)| cref)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cell::{ContextQuery, ResolverId};
    use crate::resolver::{ResolveError, Resolution};
    use crate::{SampleOutcome, Timing};
    use kaijutsu_types::Span;
    use serde_json::Value;

    /// A resolver whose content *and* basis are the ambient `beat` bytes — so
    /// changing `beat` between speculate and commit forces a basis divergence.
    struct EchoBeat {
        cost: Duration,
    }

    impl Resolver for EchoBeat {
        fn id(&self) -> ResolverId {
            ResolverId::new("echo")
        }
        fn estimate_cost(&self, _p: &Value, _ctx: &dyn ResolverCtx) -> Duration {
            self.cost
        }
        fn compute_basis(&self, _p: &Value, ctx: &dyn ResolverCtx) -> ContextHash {
            ContextHash::of(&ctx.ambient("beat").unwrap_or_default())
        }
        fn resolve(&self, p: &Value, ctx: &dyn ResolverCtx) -> crate::ResolveFuture {
            Box::pin(std::future::ready((|| {
                let beat = ctx.ambient("beat").unwrap_or_default();
                if p.get("fail_on").and_then(Value::as_str).map(str::as_bytes) == Some(beat.as_slice()) {
                    return Err(ResolveError::failed("changed input cannot resolve"));
                }
                Ok(Resolution::new(beat, "text/plain"))
            })()))
        }
    }

    /// A resolver whose basis is `ctx.now()`. Registered under `"echo"`.
    struct NowBasis;

    impl Resolver for NowBasis {
        fn id(&self) -> ResolverId {
            ResolverId::new("echo")
        }
        fn estimate_cost(&self, _p: &Value, _ctx: &dyn ResolverCtx) -> Duration {
            Duration::from_secs(3)
        }
        fn compute_basis(&self, _p: &Value, ctx: &dyn ResolverCtx) -> ContextHash {
            ContextHash::of(&ctx.now().get().to_le_bytes())
        }
        fn resolve(&self, _p: &Value, _ctx: &dyn ResolverCtx) -> crate::ResolveFuture {
            Box::pin(std::future::ready((|| {
                Ok(Resolution::new(b"X".to_vec(), "text/plain"))
            })()))
        }
    }

    fn deferred_at(start: i64, fallback: Fallback) -> Cell {
        deferred_at_track(start, fallback, TrackId::solo())
    }

    /// Like `deferred_at`, but on an explicit lane — drives the cross-track
    /// `UseLastGood` tests. Played by `PrincipalId::beat()`, as one
    /// performer for every cell.
    fn deferred_at_track(start: i64, fallback: Fallback, track: TrackId) -> Cell {
        deferred_by(start, fallback, track, PrincipalId::beat())
    }

    /// An `echo` cell on `track` played by `played_by`.
    fn deferred_by(start: i64, fallback: Fallback, track: TrackId, played_by: PrincipalId) -> Cell {
        Cell::deferred_on(
            Span::instant(Tick::new(start)),
            Recipe {
                resolver: ResolverId::new("echo"),
                params: Value::Null,
                query: ContextQuery::default(),
                fallback,
            },
            track,
            played_by,
        )
    }

    /// Advance one tick at a time to `to`, as the scheduler's pulse does.
    fn step_to(tl: &mut Timeline, to: i64) {
        for tick in tl.playhead().get() + 1..=to {
            tl.advance_to(Tick::new(tick));
        }
    }

    /// Commit `bytes` at `at` on `track`, played by `by`, through `echo`.
    fn play(tl: &mut Timeline, at: i64, track: &TrackId, by: PrincipalId, bytes: &[u8]) {
        tl.set_ambient("beat", bytes.to_vec());
        tl.schedule(deferred_by(at, Fallback::Skip, track.clone(), by)).unwrap();
        step_to(tl, at);
        assert!(tl.committed().iter().any(|c| c.span.start == Tick::new(at) && c.played_by == by),
            "the phrase at {at} committed");
    }

    /// A cell by `by` at `at` whose resolver fails, so it settles through
    /// `UseLastGood` at its commitment.
    fn failing_by(at: i64, track: &TrackId, by: PrincipalId) -> Cell {
        Cell::deferred_on(Span::instant(Tick::new(at)), Recipe {
            resolver: ResolverId::new("always_fails"),
            params: serde_json::json!({"cost": 1}),
            query: ContextQuery::default(),
            fallback: Fallback::UseLastGood,
        }, track.clone(), by)
    }

    fn committed_at(tl: &Timeline, at: i64) -> Vec<&Cell> {
        tl.committed().iter().filter(|c| c.span.start == Tick::new(at)).collect()
    }

    /// Last-good is scoped to the performer within the lane, ignoring other
    /// performers' phrases and transport copies.
    #[test]
    fn use_last_good_repeats_the_same_performers_last_phrase() {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(1),
        });
        tl.register_resolver(Box::new(EchoBeat { cost: Duration::from_secs(1) }));
        tl.register_resolver(Box::new(AlwaysFails { message: "missed" }));
        let track = TrackId::new("band").unwrap();
        let (bass, drums, keys) = (PrincipalId::new(), PrincipalId::new(), PrincipalId::new());
        let bass_phrase = ContentRef::of(b"bass phrase", "text/plain");
        let drum_phrase = ContentRef::of(b"drum phrase", "text/plain");

        play(&mut tl, 4, &track, bass, b"bass phrase");
        play(&mut tl, 8, &track, drums, b"drum phrase");
        for (at, by) in [(12, bass), (16, drums), (20, keys), (24, bass)] {
            tl.schedule(failing_by(at, &track, by)).unwrap();
            step_to(&mut tl, at);
        }

        let repeat = |at: i64| -> ContentRef {
            let cells = committed_at(&tl, at);
            assert_eq!(cells.len(), 1, "one repeat at {at}");
            assert_eq!(cells[0].played_by, PrincipalId::beat(), "the transport played the repeat at {at}");
            match &cells[0].body {
                Body::Concrete(content) => content.clone(),
                Body::Deferred(_) => panic!("a repeat is concrete"),
            }
        };
        assert_eq!(repeat(12), bass_phrase, "bass repeats its own phrase, not the newer drum phrase");
        assert_eq!(repeat(16), drum_phrase, "drums repeats its own phrase, not the copy at 12");
        assert!(committed_at(&tl, 20).is_empty(), "keys has no phrase of its own: silence");
        assert_eq!(repeat(24), bass_phrase, "a repeat of a repeat plays bass's own phrase again");
    }

    /// A requested repeat runs no resolver. Its content is chosen at its
    /// commitment: the performer's latest phrase at or before its tick, so a
    /// phrase committed after the request is the one repeated. It records no
    /// failure and settles as requested.
    #[test]
    fn a_requested_repeat_plays_the_performers_phrase_chosen_at_commitment() {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(1),
        });
        tl.register_resolver(Box::new(EchoBeat { cost: Duration::from_secs(1) }));
        let track = TrackId::new("band").unwrap();
        let (bass, drums) = (PrincipalId::new(), PrincipalId::new());
        play(&mut tl, 4, &track, bass, b"first");
        let id = tl.request_fallback(Span::instant(Tick::new(20)), track.clone(), bass, Fallback::UseLastGood).unwrap();
        let open = tl.status(id).unwrap().clone();
        assert_eq!((open.played_by, open.start, open.estimate), (bass, Tick::new(20), TickDelta::new(0)));
        assert_eq!(open.disposition, None);
        play(&mut tl, 10, &track, bass, b"second");
        play(&mut tl, 14, &track, drums, b"drums");
        step_to(&mut tl, 18);
        assert!(committed_at(&tl, 20).is_empty(), "nothing before the commitment");

        step_to(&mut tl, 19);
        let second = ContentRef::of(b"second", "text/plain");
        let cells = committed_at(&tl, 20);
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].body, Body::Concrete(second.clone()), "the phrase bass played after the request");
        assert_eq!(cells[0].played_by, PrincipalId::beat());
        assert_eq!(cells[0].track, track);
        let settled = tl.status(id).unwrap();
        assert_eq!(settled.disposition, Some(Disposition::Fallback {
            reason: FallbackReason::Requested, policy: Fallback::UseLastGood, content: Some(second),
        }));
        assert_eq!(settled.attempt, 0, "no resolver ran");
        assert_eq!(settled.started_at, None);
        assert!(tl.failures().is_empty(), "a requested repeat is not a failure");
        assert!(tl.squashes().is_empty());
        assert_eq!(tl.future_len(), 0);
    }

    /// A requested repeat with no earlier phrase by its performer is silence,
    /// still settled as requested, even when the playhead jumps past its tick.
    #[test]
    fn a_requested_repeat_without_a_phrase_is_silence() {
        let mut tl = timed_timeline();
        let track = TrackId::solo();
        let other = PrincipalId::new();
        tl.schedule(Cell::deferred_on(Span::instant(Tick::new(3)), Recipe {
            resolver: ResolverId::new("timed"), params: serde_json::json!({ "compute_ms": 700 }),
            query: ContextQuery::default(), fallback: Fallback::Skip,
        }, track.clone(), other)).unwrap();
        step_to(&mut tl, 3);
        let id = tl.request_fallback(Span::instant(Tick::new(8)), track, PrincipalId::new(), Fallback::UseLastGood).unwrap();
        tl.advance_to(Tick::new(30));
        assert!(committed_at(&tl, 8).is_empty(), "silence");
        assert_eq!(tl.status(id).unwrap().disposition, Some(Disposition::Fallback {
            reason: FallbackReason::Requested, policy: Fallback::UseLastGood, content: None,
        }));
        assert!(tl.failures().is_empty());
        assert_eq!(tl.cost_samples(&ResolverId::new("timed")).count(), 1, "only the played phrase was measured");
        assert_eq!(tl.measured_cost(&ResolverId::new("timed"), other), Some(Duration::from_millis(700)));
    }

    /// A requested repeat takes a capacity slot like admitted work, may not
    /// be placed at or behind the playhead, and is not open work.
    #[test]
    fn a_requested_repeat_takes_capacity_and_is_not_open_work() {
        let mut tl = Timeline::with_capacity(TickClock::default(), std::num::NonZeroUsize::new(2).unwrap());
        tl.register_resolver(Box::new(EchoBeat { cost: Duration::from_secs(1) }));
        let track = TrackId::solo();
        let me = PrincipalId::new();
        tl.advance_to(Tick::new(5));
        assert!(matches!(
            tl.request_fallback(Span::instant(Tick::new(5)), track.clone(), me, Fallback::UseLastGood),
            Err(ScheduleError::InThePast { .. })
        ));
        tl.request_fallback(Span::instant(Tick::new(9)), track.clone(), me, Fallback::UseLastGood).unwrap();
        assert_eq!(tl.open_work(me), 0, "a requested repeat is not open work");
        tl.schedule(deferred_by(12, Fallback::Skip, track.clone(), me)).unwrap();
        assert_eq!(tl.open_work(me), 1);
        assert_eq!(tl.open_work(PrincipalId::new()), 0);
        assert!(matches!(
            tl.request_fallback(Span::instant(Tick::new(16)), track, me, Fallback::UseLastGood),
            Err(ScheduleError::AtCapacity(2))
        ));
    }

    fn concrete_hash(bytes: &[u8]) -> ContentHash {
        ContentRef::of(bytes, "text/plain").hash
    }

    /// Clean commit: the predicted context still holds at the deadline.
    #[test]
    fn commits_when_context_holds() {
        let clock = TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(2),
        };
        let mut tl = Timeline::new(clock);
        tl.register_resolver(Box::new(EchoBeat {
            cost: Duration::from_secs(3),
        }));
        tl.set_ambient("beat", *b"A");

        // start=100 → lead=beats_for(6s)=6 → speculate_at=94; commit_deadline=98.
        tl.schedule(deferred_at(100, Fallback::Skip)).unwrap();

        tl.advance_to(Tick::new(94)); // speculate against beat="A"
        tl.advance_to(Tick::new(100)); // commit_deadline at 98 — basis holds

        assert!(tl.squashes().is_empty(), "no misprediction expected");
        assert_eq!(tl.committed().len(), 1);
        let cell = &tl.committed()[0];
        assert_eq!(cell.state, CellState::Committed);
        match &cell.body {
            Body::Concrete(cref) => {
                assert_eq!(cref.hash, concrete_hash(b"A"));
                // crystallized to CAS at commit
                assert_eq!(tl.content_bytes(&cref.hash), Some(b"A".as_slice()));
            }
            _ => panic!("committed cell must be concrete"),
        }
    }

    /// Work status puts the estimate beside what happened: the estimated cost
    /// and the tick preparation was planned for, then the ticks it started and
    /// was ready at. A player compares them to see whether the estimate held.
    #[test]
    fn status_reports_the_estimate_beside_the_observed_readiness() {
        let clock = TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(2),
        };
        let mut tl = Timeline::new(clock);
        tl.register_resolver(Box::new(EchoBeat {
            cost: Duration::from_secs(3),
        }));
        tl.set_ambient("beat", *b"A");

        // start=100, cost 3 s at 1 tick/s, lead 6 → preparation planned at 94.
        let id = tl.schedule(deferred_at(100, Fallback::Skip)).unwrap();
        let queued = tl.status(id).unwrap().clone();
        assert_eq!(queued.estimate, TickDelta::new(3));
        assert_eq!(queued.prepare_at, Tick::new(94));
        assert_eq!(queued.started_at, None);

        tl.advance_to(Tick::new(94));
        tl.advance_to(Tick::new(100));

        let settled = tl.status(id).unwrap();
        assert_eq!(settled.estimate, TickDelta::new(3));
        assert_eq!(settled.prepare_at, Tick::new(94));
        assert_eq!(settled.started_at, Some(Tick::new(94)));
        assert_eq!(settled.ready_at, Some(Tick::new(94)));
        assert!(matches!(settled.disposition, Some(Disposition::Committed { .. })));
    }

    /// `commit_or_squash` must validate the basis at the cell's musical `start`
    /// (matching `speculate`), not at the commit-deadline playhead.
    #[test]
    fn commit_validates_at_start_not_the_commit_deadline() {
        let clock = TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(2), // deadline = start − 2, strictly before start
        };
        let mut tl = Timeline::new(clock);
        tl.register_resolver(Box::new(NowBasis));
        tl.schedule(deferred_at(100, Fallback::Skip)).unwrap();

        tl.advance_to(Tick::new(94)); // speculate at start=100
        tl.advance_to(Tick::new(100)); // crosses commit_deadline=98; must re-validate at start=100

        assert!(
            tl.squashes().is_empty(),
            "a now()-based basis in a stable context must not squash (validate at start, not the deadline)",
        );
        assert_eq!(tl.committed().len(), 1, "the cell commits cleanly");
    }

    /// `set_clock` re-derives the speculation lead for subsequent cells while
    /// leaving already-scheduled cells with their original lead.
    #[test]
    fn set_clock_reslaves_the_speculation_lead() {
        // Clock A: 1 tick/sec, safety 2.0 → est 3s ⇒ lead beats_for(6s)=6 ⇒
        // a cell at start=100 speculates at 94.
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(2),
        });
        tl.register_resolver(Box::new(EchoBeat {
            cost: Duration::from_secs(3),
        }));
        tl.schedule(deferred_at(100, Fallback::Skip)).unwrap();
        assert_eq!(
            tl.scheduled_speculate_at(0),
            Some(Tick::new(94)),
            "clock A: speculate_at = start(100) − lead(6)"
        );

        // Faster clock B: 2 ticks/sec → est 3s ⇒ lead beats_for(6s)=12 ⇒ a cell at
        // start=101 speculates at 89. Proves the new schedule used B, not stale A.
        tl.set_clock(TickClock {
            ticks_per_sec: 2.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(2),
        });
        tl.schedule(deferred_at(101, Fallback::Skip)).unwrap();
        assert_eq!(
            tl.scheduled_speculate_at(1),
            Some(Tick::new(89)),
            "clock B re-slaved: speculate_at = start(101) − lead(12)"
        );
        // The pre-existing cell kept clock A's lead — not re-priced mid-flight.
        assert_eq!(
            tl.scheduled_speculate_at(0),
            Some(Tick::new(94)),
            "already-scheduled cell keeps its original lead"
        );
    }

    /// Squash with no recovery budget → the required fallback fires. The miss is
    /// recorded with predicted ≠ actual.
    #[test]
    fn the_squash_ledger_keeps_the_newest_events() {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(1),
        });
        let event = |attempt| SquashEvent {
            work_id: WorkId(uuid::Uuid::nil()),
            attempt,
            at: Tick::new(0),
            start: Tick::new(1),
            predicted: ContextHash::of(b"A"),
            actual: ContextHash::of(b"B"),
            recovery: Recovery::FellBack,
        };
        for attempt in 0..(HISTORY_LIMIT as u32 + 44) {
            tl.record_squash(event(attempt));
        }
        assert_eq!(tl.squashes().len(), HISTORY_LIMIT);
        assert_eq!(tl.squashes()[0].attempt, 44, "the oldest events are dropped");
        assert_eq!(tl.squashes()[HISTORY_LIMIT - 1].attempt, HISTORY_LIMIT as u32 + 43);
    }

    #[test]
    fn squashes_and_falls_back_when_no_budget() {
        let clock = TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(1), // deadline=99, budget at squash = 1
        };
        let mut tl = Timeline::new(clock);
        tl.register_resolver(Box::new(EchoBeat {
            cost: Duration::from_secs(3), // est_cost=3 ticks > budget 1 → no re-spec
        }));
        tl.set_ambient("beat", *b"A");

        let silence = ContentRef::of(b"SILENCE", "text/plain");
        tl.schedule(deferred_at(100, Fallback::Literal(silence.clone())))
            .unwrap();

        tl.advance_to(Tick::new(94)); // speculate against "A"
        tl.set_ambient("beat", *b"B"); // context diverges before commit
        tl.advance_to(Tick::new(100)); // commit_deadline=99 → squash → fallback

        assert_eq!(tl.squashes().len(), 1);
        let sq = &tl.squashes()[0];
        assert_eq!(sq.recovery, Recovery::FellBack);
        assert_eq!(sq.predicted, ContextHash::of(b"A"));
        assert_eq!(sq.actual, ContextHash::of(b"B"));
        assert_ne!(sq.predicted, sq.actual);

        // Fallback literal landed.
        assert_eq!(tl.committed().len(), 1);
        match &tl.committed()[0].body {
            Body::Concrete(cref) => assert_eq!(cref.hash, silence.hash),
            _ => panic!("fallback must commit concrete content"),
        }
    }

    /// Squash with budget remaining → re-speculate against the new context, then
    /// commit the corrected content at `start`.
    #[test]
    fn squashes_then_respeculates_and_commits() {
        let clock = TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(3), // deadline=97, budget at squash = 3
        };
        let mut tl = Timeline::new(clock);
        tl.register_resolver(Box::new(EchoBeat {
            cost: Duration::from_secs(2), // est_cost=2 ≤ budget 3 → re-speculate
        }));
        tl.set_ambient("beat", *b"A");

        tl.schedule(deferred_at(100, Fallback::Skip)).unwrap();

        tl.advance_to(Tick::new(96)); // lead=beats_for(4s)=4 → speculate_at=96, against "A"
        tl.set_ambient("beat", *b"B"); // diverges
        tl.advance_to(Tick::new(97)); // retry while budget remains
        tl.advance_to(Tick::new(100)); // final validation

        assert_eq!(tl.squashes().len(), 1);
        assert_eq!(tl.squashes()[0].recovery, Recovery::ReSpeculated);

        assert_eq!(tl.committed().len(), 1);
        match &tl.committed()[0].body {
            Body::Concrete(cref) => {
                assert_eq!(cref.hash, concrete_hash(b"B"), "corrected content commits");
                assert_eq!(tl.content_bytes(&cref.hash), Some(b"B".as_slice()));
            }
            _ => panic!("re-speculated content must commit concrete"),
        }
    }

    #[test]
    fn rejects_scheduling_in_the_past() {
        let mut tl = Timeline::new(TickClock::default());
        tl.register_resolver(Box::new(EchoBeat {
            cost: Duration::from_secs(1),
        }));
        tl.advance_to(Tick::new(50));
        let err = tl.schedule(deferred_at(10, Fallback::Skip)).unwrap_err();
        assert!(matches!(err, ScheduleError::InThePast { .. }));
    }

    /// A resolver that emits one concrete sibling cell on commit. The sibling's
    /// (track, played_by) are supplied by the test so it can exercise both the
    /// matching-inheritance and the deliberate-mismatch paths.
    struct EmitSibling {
        sibling_track: TrackId,
        sibling_player: PrincipalId,
        sibling_tick: i64,
    }

    impl Resolver for EmitSibling {
        fn id(&self) -> ResolverId {
            ResolverId::new("emit")
        }
        fn estimate_cost(&self, _p: &Value, _c: &dyn ResolverCtx) -> Duration {
            Duration::from_secs(1)
        }
        fn compute_basis(&self, _p: &Value, _c: &dyn ResolverCtx) -> ContextHash {
            ContextHash::of(b"stable")
        }
        fn resolve(&self, _p: &Value, _c: &dyn ResolverCtx) -> crate::ResolveFuture {
            Box::pin(std::future::ready((|| {
                let sibling = Cell::concrete_on(
                    Span::instant(Tick::new(self.sibling_tick)),
                    ContentRef::of(b"sibling", "text/plain"),
                    self.sibling_track.clone(),
                    self.sibling_player,
                );
                Ok(Resolution::new(b"parent".to_vec(), "text/plain").with_emitted(vec![sibling]))
            })()))
        }
    }

    fn emit_recipe() -> Recipe {
        Recipe {
            resolver: ResolverId::new("emit"),
            params: Value::Null,
            query: ContextQuery::default(),
            fallback: Fallback::Skip,
        }
    }

    /// A resolver whose `resolve` always errors with a fixed message — drives the
    /// failure-ledger path (T5). `estimate_cost`/`compute_basis` are trivially
    /// stable so the cell reaches `speculate` cleanly before the resolve fails.
    struct AlwaysFails {
        message: &'static str,
    }

    impl Resolver for AlwaysFails {
        fn id(&self) -> ResolverId {
            ResolverId::new("always_fails")
        }
        fn estimate_cost(&self, p: &Value, _c: &dyn ResolverCtx) -> Duration {
            Duration::from_secs(p.get("cost").and_then(Value::as_u64).unwrap_or(1))
        }
        fn compute_basis(&self, _p: &Value, _c: &dyn ResolverCtx) -> ContextHash {
            ContextHash::of(b"stable")
        }
        fn resolve(&self, _p: &Value, _c: &dyn ResolverCtx) -> crate::ResolveFuture {
            Box::pin(std::future::ready((|| {
                Err(ResolveError::failed(self.message))
            })()))
        }
    }

    /// A resolve error records a [`FailureEvent`], removes the cell from the
    /// open future, and commits nothing.
    #[test]
    fn resolve_failure_records_event_and_removes_cell() {
        let clock = TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0, // cost 1s → lead 2 → speculate_at = start - 2
            commit_margin: TickDelta::new(1),
        };
        let mut tl = Timeline::new(clock);
        tl.register_resolver(Box::new(AlwaysFails {
            message: "CAS read failed: missing entry",
        }));
        let track = TrackId::new("solo-lane").unwrap();
        let cell = Cell::deferred_on(
            Span::instant(Tick::new(20)),
            Recipe {
                resolver: ResolverId::new("always_fails"),
                params: Value::Null,
                query: ContextQuery::default(),
                fallback: Fallback::Skip,
            },
            track,
            PrincipalId::beat(),
        );
        tl.schedule(cell).unwrap();

        // Drive past speculate_at (18): resolve errors → ledger + removal.
        tl.advance_to(Tick::new(20));

        // The ledger holds exactly one event, carrying the resolver's error text.
        let fails = tl.failures();
        assert_eq!(fails.len(), 1, "the erring resolve records exactly one event");
        let ev = &fails[0];
        assert_eq!(ev.start, Tick::new(20), "event carries the cell's start tick");
        assert_eq!(ev.resolver, ResolverId::new("always_fails"));
        assert!(
            ev.error.contains("CAS read failed"),
            "the resolver's error string is preserved: {:?}",
            ev.error
        );

        // Cell is gone from the open future so advancing will not re-trip it.
        assert_eq!(
            tl.future_len(),
            0,
            "the failed cell is removed from the open future — no zombie"
        );

        // Nothing committed.
        assert!(
            tl.committed().is_empty(),
            "a failed resolve leaves a hole, never a phantom commit"
        );

        // Advancing again must not re-record: the cell is truly gone.
        tl.advance_to(Tick::new(40));
        assert_eq!(tl.failures().len(), 1, "no zombie re-firing on later beats");
    }

    #[test]
    fn failed_producer_uses_declared_fallback_at_commitment() {
        let literal = ContentRef::of(b"declared silence", "text/plain");
        for fallback in [Fallback::Skip, Fallback::UseLastGood, Fallback::Literal(literal.clone())] {
            let mut tl = Timeline::new(TickClock {
                ticks_per_sec: 1.0,
                safety_factor: 2.0,
                commit_margin: TickDelta::new(1),
            });
            tl.register_resolver(Box::new(AlwaysFails { message: "producer failed" }));
            tl.register_resolver(Box::new(EchoBeat { cost: Duration::from_secs(1) }));
            let track = TrackId::solo();
            let producer = PrincipalId::new();
            tl.schedule(Cell::deferred_on(
                Span::instant(Tick::new(12)),
                Recipe {
                    resolver: ResolverId::new("always_fails"),
                    params: serde_json::json!({"cost": 5}),
                    query: ContextQuery::default(),
                    fallback: fallback.clone(),
                },
                track.clone(),
                producer,
            )).unwrap();

            // The failed producer reports now, but can still supply its own
            // last good phrase before this commitment.
            tl.advance_to(Tick::new(2));
            assert_eq!(tl.failures().len(), 1);
            assert_eq!(tl.failures()[0].at, Tick::new(2));
            assert_eq!(tl.failures()[0].played_by, producer);
            assert_eq!(tl.future_len(), 1, "the declared fallback still owns its deadline");
            assert!(tl.committed().is_empty());

            tl.set_ambient("beat", b"accepted phrase".to_vec());
            tl.schedule(deferred_by(6, Fallback::Skip, track.clone(), producer)).unwrap();
            tl.advance_to(Tick::new(6));
            let last_good = match &tl.committed()[0].body {
                Body::Concrete(content) => content.clone(),
                _ => panic!("accepted phrase must be concrete"),
            };
            // A newer phrase by another performer on the same track is not
            // this producer's last good phrase.
            tl.set_ambient("beat", b"another performer".to_vec());
            tl.schedule(deferred_by(8, Fallback::Skip, track.clone(), PrincipalId::new())).unwrap();
            tl.advance_to(Tick::new(8));
            tl.set_ambient("beat", b"another lane".to_vec());
            tl.schedule(deferred_by(9, Fallback::Skip, TrackId::new("other").unwrap(), producer)).unwrap();
            tl.advance_to(Tick::new(9));
            tl.advance_to(Tick::new(10));
            assert_eq!(tl.committed().len(), 3, "no fallback before its deadline");

            tl.advance_to(Tick::new(11));
            let expected = match fallback {
                Fallback::Skip => None,
                Fallback::UseLastGood => Some(last_good),
                Fallback::Literal(content) => Some(content),
            };
            if let Some(content) = expected {
                assert_eq!(tl.committed().len(), 4);
                let accepted = &tl.committed()[3];
                assert_eq!(accepted.span.start, Tick::new(12));
                assert_eq!(accepted.body, Body::Concrete(content));
                assert_eq!(accepted.track, track);
                assert_eq!(accepted.played_by, PrincipalId::beat());
            } else {
                assert_eq!(tl.committed().len(), 3);
            }
            assert_eq!(tl.future_len(), 0);
            let committed = tl.committed().to_vec();
            tl.advance_to(Tick::new(30));
            assert_eq!(tl.committed(), committed);
            assert_eq!(tl.failures().len(), 1, "failure and fallback both settle once");
        }
    }

    #[test]
    fn late_admission_never_rewinds_failure_or_commitment() {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(4),
        });
        tl.register_resolver(Box::new(AlwaysFails { message: "late failure" }));
        tl.advance_to(Tick::new(10));
        tl.schedule(Cell::deferred_on(
            Span::instant(Tick::new(11)),
            Recipe {
                resolver: ResolverId::new("always_fails"),
                params: Value::Null,
                query: ContextQuery::default(),
                fallback: Fallback::Skip,
            },
            TrackId::solo(),
            PrincipalId::beat(),
        )).unwrap();
        tl.advance_to(Tick::new(11));
        assert_eq!(tl.failures()[0].at, Tick::new(10), "overdue preparation starts when admitted");
        assert_eq!(tl.playhead(), Tick::new(11));
        assert_eq!(tl.future_len(), 0);
    }

    #[test]
    fn failed_respeculation_keeps_final_deadline_and_discards_old_output() {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 3.0,
            commit_margin: TickDelta::new(2),
        });
        tl.register_resolver(Box::new(EchoBeat { cost: Duration::from_secs(1) }));
        let literal = ContentRef::of(b"declared fallback", "text/plain");
        tl.schedule(Cell::deferred_on(
            Span::instant(Tick::new(100)),
            Recipe {
                resolver: ResolverId::new("echo"),
                params: serde_json::json!({"fail_on": "B"}),
                query: ContextQuery::default(),
                fallback: Fallback::Literal(literal.clone()),
            },
            TrackId::solo(),
            PrincipalId::new(),
        )).unwrap();
        tl.set_ambient("beat", b"A".to_vec());
        tl.advance_to(Tick::new(97));
        tl.set_ambient("beat", b"B".to_vec());
        tl.advance_to(Tick::new(98));
        assert_eq!(tl.squashes()[0].recovery, Recovery::ReSpeculated);
        assert_eq!(tl.failures()[0].at, Tick::new(98));
        assert_eq!(tl.future_len(), 1);
        tl.advance_to(Tick::new(99));
        assert!(tl.committed().is_empty(), "the final attempt owns the start deadline");
        tl.advance_to(Tick::new(100));
        assert_eq!(tl.committed().len(), 1);
        assert_eq!(tl.committed()[0].body, Body::Concrete(literal));
        assert_eq!(tl.committed()[0].span.start, Tick::new(100));
        assert_eq!(tl.committed()[0].played_by, PrincipalId::beat());
        assert!(tl.content_bytes(&ContentRef::of(b"A", "text/plain").hash).is_none());
        tl.advance_to(Tick::new(101));
        assert_eq!(tl.failures().len(), 1);
        assert_eq!(tl.squashes().len(), 1);
        assert_eq!(tl.committed().len(), 1);
        assert_eq!(tl.future_len(), 0);
    }

    #[test]
    fn final_attempt_divergence_falls_back_without_a_third_attempt() {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 3.0,
            commit_margin: TickDelta::new(2),
        });
        tl.register_resolver(Box::new(EchoBeat { cost: Duration::from_secs(1) }));
        let literal = ContentRef::of(b"fallback", "text/plain");
        tl.schedule(deferred_at(100, Fallback::Literal(literal.clone()))).unwrap();
        tl.set_ambient("beat", b"A".to_vec());
        tl.advance_to(Tick::new(97));
        tl.set_ambient("beat", b"B".to_vec());
        tl.advance_to(Tick::new(98));
        tl.set_ambient("beat", b"C".to_vec());
        tl.advance_to(Tick::new(100));
        assert_eq!(tl.squashes().len(), 2, "each failed basis check records its own decision");
        assert_eq!(tl.squashes()[0].recovery, Recovery::ReSpeculated);
        assert_eq!(tl.squashes()[1].recovery, Recovery::FellBack);
        assert_eq!(tl.committed().len(), 1);
        assert_eq!(tl.committed()[0].body, Body::Concrete(literal));
        assert_eq!(tl.committed()[0].span.start, Tick::new(100));
        assert!(tl.failures().is_empty());
        assert_eq!(tl.future_len(), 0);
        tl.advance_to(Tick::new(110));
        assert_eq!(tl.committed().len(), 1);
        assert_eq!(tl.squashes().len(), 2);
    }

    #[test]
    fn equal_deadlines_keep_admission_order_after_an_unrelated_cancel() {
        let mut tl = Timeline::new(TickClock::default());
        tl.register_resolver(Box::new(AlwaysFails { message: "controlled" }));
        let make = |at, fallback| Cell::deferred_on(Span::instant(Tick::new(at)), Recipe {
            resolver: ResolverId::new("always_fails"),
            params: serde_json::json!({"cost": 10}),
            query: ContextQuery::default(), fallback,
        }, TrackId::solo(), PrincipalId::beat());
        let unrelated = tl.schedule(make(100, Fallback::Skip)).unwrap();
        tl.schedule(make(10, Fallback::Literal(ContentRef::of(b"first", "text/plain")))).unwrap();
        let latest = ContentRef::of(b"second", "text/plain");
        tl.schedule(make(10, Fallback::Literal(latest.clone()))).unwrap();
        tl.schedule(make(10, Fallback::UseLastGood)).unwrap();
        tl.cancel(unrelated);
        tl.advance_to(Tick::new(9));
        assert_eq!(tl.committed().len(), 3);
        assert_eq!(tl.committed()[2].body, Body::Concrete(latest));
    }

    /// Cross-track `UseLastGood` isolation: track B's committed content does
    /// not satisfy track A's empty-history fallback.
    #[test]
    fn use_last_good_does_not_cross_tracks() {
        let clock = TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0, // cost 3s → lead 6
            commit_margin: TickDelta::new(1),
        };
        let mut tl = Timeline::new(clock);
        tl.register_resolver(Box::new(EchoBeat {
            cost: Duration::from_secs(3), // est_cost 3 ticks
        }));
        let track_a = TrackId::new("a").unwrap();
        let track_b = TrackId::new("b").unwrap();

        tl.set_ambient("beat", *b"A");
        // B at 20: speculate_at 14, deadline 19. A at 30: speculate_at 24, deadline 29.
        tl.schedule(deferred_at_track(20, Fallback::Skip, track_b.clone()))
            .unwrap();
        tl.schedule(deferred_at_track(30, Fallback::UseLastGood, track_a.clone()))
            .unwrap();

        tl.advance_to(Tick::new(19)); // B is ready and commits while useful
        tl.advance_to(Tick::new(24)); // A starts against beat=A
        assert_eq!(tl.committed().len(), 1, "only B has committed so far");
        assert_eq!(tl.committed()[0].track, track_b);

        tl.set_ambient("beat", *b"Z"); // diverge before A's deadline
        tl.advance_to(Tick::new(30)); // A deadline@29: budget 1 < est 3 → squash → UseLastGood

        // A's lane has no history -> silence; B's content stays isolated on B.
        assert_eq!(tl.squashes().len(), 1);
        assert_eq!(tl.committed().len(), 1, "A committed nothing — empty lane → Skip");
        assert_eq!(tl.committed()[0].track, track_b);
        assert!(
            tl.committed().iter().all(|c| c.track != track_a),
            "no cell on track A; B's last-good must not cross lanes"
        );
    }

    /// Empty-track `UseLastGood` resolves to silence without panic.
    #[test]
    fn use_last_good_on_empty_track_resolves_to_skip() {
        let clock = TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(1),
        };
        let mut tl = Timeline::new(clock);
        tl.register_resolver(Box::new(EchoBeat {
            cost: Duration::from_secs(3),
        }));
        let track = TrackId::new("solo-lane").unwrap();
        tl.set_ambient("beat", *b"A");
        tl.schedule(deferred_at_track(20, Fallback::UseLastGood, track.clone()))
            .unwrap();

        tl.advance_to(Tick::new(14)); // speculate@14 against beat=A
        tl.set_ambient("beat", *b"Z"); // diverge
        tl.advance_to(Tick::new(20)); // deadline@19: budget 1 < est 3 → squash → UseLastGood → Skip

        assert_eq!(tl.squashes().len(), 1);
        assert!(
            tl.committed().is_empty(),
            "empty-track UseLastGood resolves to Skip (silence), not a panic or a phantom commit"
        );
        assert_eq!(tl.playhead(), Tick::new(20), "playhead passes the hole");
    }

    /// Emitted cells inherit the committing parent's `track` and `played_by`.
    #[test]
    fn emitted_cells_inherit_parent_track_and_played_by() {
        let clock = TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(1),
        };
        let parent_track = TrackId::new("keys").unwrap();
        let parent_player = PrincipalId::system();

        let mut tl = Timeline::new(clock);
        // The sibling is constructed already on the parent's lane + player (the
        // contract-respecting case).
        tl.register_resolver(Box::new(EmitSibling {
            sibling_track: parent_track.clone(),
            sibling_player: parent_player,
            sibling_tick: 25, // a recorded memory beside the parent
        }));

        let parent = Cell::deferred_on(
            Span::instant(Tick::new(20)),
            emit_recipe(),
            parent_track.clone(),
            parent_player,
        );
        tl.schedule(parent).unwrap();
        tl.advance_to(Tick::new(20)); // parent commits; sibling absorbed

        // Parent + sibling both committed, both on the parent's lane + player.
        assert_eq!(tl.committed().len(), 2);
        for c in tl.committed() {
            assert_eq!(c.track, parent_track, "every committed cell on the parent lane");
            assert_eq!(c.played_by, parent_player, "every committed cell carries the parent player");
        }
    }

    /// Emitted cell with a mismatched `track` trips the debug assert.
    #[test]
    #[should_panic(expected = "emitted cell track must match")]
    fn emitted_cell_track_mismatch_is_loud() {
        let parent_track = TrackId::new("keys").unwrap();
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(1),
        });
        tl.register_resolver(Box::new(EmitSibling {
            sibling_track: TrackId::new("wrong-lane").unwrap(), // deliberate mismatch
            sibling_player: PrincipalId::beat(),
            sibling_tick: 25,
        }));
        let parent = Cell::deferred_on(
            Span::instant(Tick::new(20)),
            emit_recipe(),
            parent_track,
            PrincipalId::beat(),
        );
        tl.schedule(parent).unwrap();
        tl.advance_to(Tick::new(20)); // commit → emitted-stamp path trips the assert
    }

    /// Emitted cell with matching `track` but mismatched `played_by` trips the debug assert.
    #[test]
    #[should_panic(expected = "emitted cell played_by must match")]
    fn emitted_cell_player_mismatch_is_loud() {
        let parent_track = TrackId::new("keys").unwrap();
        let parent_player = PrincipalId::system();
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(1),
        });
        tl.register_resolver(Box::new(EmitSibling {
            sibling_track: parent_track.clone(), // track MATCHES the parent
            sibling_player: PrincipalId::beat(),  // player DIVERGES from the parent
            sibling_tick: 25,
        }));
        let parent = Cell::deferred_on(
            Span::instant(Tick::new(20)),
            emit_recipe(),
            parent_track,
            parent_player,
        );
        tl.schedule(parent).unwrap();
        tl.advance_to(Tick::new(20)); // commit → emitted-stamp path trips the player assert
    }

    /// `seed_playhead` is only valid on a virgin timeline.
    #[test]
    fn seed_playhead_errs_on_non_virgin() {
        // Virgin: seeding succeeds and positions the playhead.
        let mut tl = Timeline::new(TickClock::default());
        assert!(tl.seed_playhead(Tick::new(42)).is_ok());
        assert_eq!(tl.playhead(), Tick::new(42));

        // After a schedule, the timeline is no longer virgin (open future).
        let mut tl2 = Timeline::new(TickClock::default());
        tl2.register_resolver(Box::new(EchoBeat {
            cost: Duration::from_secs(1),
        }));
        tl2.schedule(deferred_at(10, Fallback::Skip)).unwrap();
        assert!(matches!(
            tl2.seed_playhead(Tick::new(5)),
            Err(SeedError::NotVirgin { .. })
        ));

        // After a commit, likewise non-virgin (committed log non-empty).
        let mut tl3 = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(1),
        });
        tl3.register_resolver(Box::new(EchoBeat {
            cost: Duration::from_secs(1),
        }));
        tl3.set_ambient("beat", *b"A");
        tl3.schedule(deferred_at(10, Fallback::Skip)).unwrap();
        tl3.advance_to(Tick::new(10));
        assert_eq!(tl3.committed().len(), 1);
        assert!(matches!(
            tl3.seed_playhead(Tick::new(3)),
            Err(SeedError::NotVirgin { .. })
        ));
    }

    /// A producer that reports the wall-clock time its params declare (or the
    /// ambient `compute_ms`, when set), fails when `fail` is set, never
    /// finishes when `hang` is set, and takes its basis from ambient `beat`.
    struct Timed;

    impl Resolver for Timed {
        fn id(&self) -> ResolverId { ResolverId::new("timed") }
        fn estimate_cost(&self, p: &Value, _c: &dyn ResolverCtx) -> Duration {
            Duration::from_millis(p["cost_ms"].as_u64().unwrap_or(1000))
        }
        fn compute_basis(&self, _p: &Value, c: &dyn ResolverCtx) -> ContextHash {
            ContextHash::of(&c.ambient("beat").unwrap_or_default())
        }
        fn resolve(&self, p: &Value, c: &dyn ResolverCtx) -> crate::ResolveFuture {
            if p["hang"].as_bool().unwrap_or(false) {
                return Box::pin(std::future::pending());
            }
            let ambient = c.ambient("compute_ms")
                .map(|b| String::from_utf8(b).unwrap().parse::<u64>().unwrap());
            let timing = Timing {
                queued: Duration::from_millis(p["queued_ms"].as_u64().unwrap_or(0)),
                compute: Duration::from_millis(ambient.or(p["compute_ms"].as_u64()).unwrap_or(0)),
            };
            let result = if p["fail"].as_bool().unwrap_or(false) {
                Err(ResolveError::failed("timed failure").with_timing(timing))
            } else {
                Ok(Resolution::new(b"T".to_vec(), "text/plain").with_timing(timing))
            };
            Box::pin(std::future::ready(result))
        }
    }

    fn timed_at(start: i64, params: Value) -> Cell {
        Cell::deferred_on(
            Span::instant(Tick::new(start)),
            Recipe {
                resolver: ResolverId::new("timed"),
                params,
                query: ContextQuery::default(),
                fallback: Fallback::Skip,
            },
            TrackId::solo(),
            PrincipalId::beat(),
        )
    }

    fn timed_timeline() -> Timeline {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        });
        tl.register_resolver(Box::new(Timed));
        tl
    }

    /// The producer's measured time reaches the work status beside the
    /// estimate in the same unit, for failures as well as results, and each
    /// attempt adds one sample to its resolver's window.
    #[test]
    fn producer_timing_reaches_status_and_the_cost_window() {
        let mut tl = timed_timeline();
        let ok = tl.schedule(timed_at(10, serde_json::json!({
            "cost_ms": 2000, "queued_ms": 5, "compute_ms": 1500,
        }))).unwrap();
        let failed = tl.schedule(timed_at(12, serde_json::json!({
            "cost_ms": 1000, "compute_ms": 3000, "fail": true,
        }))).unwrap();
        for tick in 1..=12 {
            tl.advance_to(Tick::new(tick));
        }
        assert!(matches!(tl.status(ok).unwrap().disposition, Some(Disposition::Committed { .. })));

        let ok = tl.status(ok).unwrap();
        assert_eq!(ok.estimate_wall, Duration::from_millis(2000));
        assert_eq!(ok.timing, Some(Timing { queued: Duration::from_millis(5), compute: Duration::from_millis(1500) }));
        let json = serde_json::to_value(ok).unwrap();
        assert_eq!(json["estimate_ms"], 2000.0);
        assert_eq!(json["timing"]["queued_ms"], 5.0);
        assert_eq!(json["timing"]["compute_ms"], 1500.0);
        let back: WorkStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back.timing, ok.timing);
        assert_eq!(back.estimate_wall, ok.estimate_wall);

        let failed = tl.status(failed).unwrap();
        assert_eq!(failed.timing.unwrap().compute, Duration::from_millis(3000));
        assert_eq!(failed.error.as_deref(), Some("timed failure"));

        let samples: Vec<_> = tl.cost_samples(&ResolverId::new("timed")).collect();
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].outcome, SampleOutcome::Ready);
        assert_eq!(samples[0].timing.compute, Duration::from_millis(1500));
        assert_eq!(samples[0].estimate, Duration::from_millis(2000));
        assert_eq!(samples[1].outcome, SampleOutcome::Failed);
        assert_eq!(samples[1].timing.compute, Duration::from_millis(3000));
        assert_eq!(samples[1].played_by, PrincipalId::beat());
        assert_eq!(tl.cost_samples(&ResolverId::new("echo")).count(), 0);
    }

    /// Work that reports no timing leaves the status empty and adds no sample:
    /// an unmeasured attempt is not a zero-cost one.
    #[test]
    fn unmeasured_work_adds_no_sample() {
        let mut tl = timed_timeline();
        tl.register_resolver(Box::new(EchoBeat { cost: Duration::from_secs(1) }));
        let id = tl.schedule(deferred_at(5, Fallback::Skip)).unwrap();
        tl.advance_to(Tick::new(5));
        assert_eq!(tl.status(id).unwrap().timing, None);
        assert_eq!(tl.cost_samples(&ResolverId::new("echo")).count(), 0);
    }

    /// A retry after a squash reports its own timing, and both attempts are
    /// samples: the squashed attempt still cost what it cost.
    #[test]
    fn a_respeculated_attempt_reports_its_own_timing() {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(3),
        });
        tl.register_resolver(Box::new(Timed));
        tl.set_ambient("beat", *b"A");
        tl.set_ambient("compute_ms", *b"100");
        let id = tl.schedule(timed_at(100, serde_json::json!({ "cost_ms": 2000 }))).unwrap();
        tl.advance_to(Tick::new(96));
        tl.set_ambient("beat", *b"B");
        tl.set_ambient("compute_ms", *b"250");
        tl.advance_to(Tick::new(97));
        tl.advance_to(Tick::new(100));

        let status = tl.status(id).unwrap();
        assert_eq!(status.attempt, 2);
        assert!(matches!(status.disposition, Some(Disposition::Committed { .. })));
        assert_eq!(status.timing.unwrap().compute, Duration::from_millis(250));
        let computes: Vec<_> = tl.cost_samples(&ResolverId::new("timed")).map(|s| (s.outcome, s.timing.compute)).collect();
        assert_eq!(computes, [
            (SampleOutcome::Ready, Duration::from_millis(100)),
            (SampleOutcome::Ready, Duration::from_millis(250)),
        ]);
    }

    /// Work still running at its deadline is the overrun the window exists to
    /// show. Its sample is a lower bound: the ticks it ran, at the clock's rate.
    #[test]
    fn a_missed_deadline_adds_a_lower_bound_sample() {
        let mut tl = timed_timeline();
        let id = tl.schedule(timed_at(10, serde_json::json!({ "cost_ms": 3000, "hang": true }))).unwrap();
        let never_started = tl.schedule(timed_at(20, serde_json::json!({ "cost_ms": 3000 }))).unwrap();
        for tick in 1..=10 {
            tl.advance_to(Tick::new(tick));
        }
        let status = tl.status(id).unwrap();
        assert!(matches!(status.disposition, Some(Disposition::Fallback { reason: FallbackReason::DeadlineMissed, .. })));
        assert_eq!(status.timing, None, "the producer reported nothing");
        let samples: Vec<_> = tl.cost_samples(&ResolverId::new("timed")).collect();
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].outcome, SampleOutcome::Missed);
        assert_eq!(samples[0].timing, Timing { queued: Duration::ZERO, compute: Duration::from_secs(3) });
        assert_eq!(samples[0].estimate, Duration::from_millis(3000));

        // Work that misses before it starts never ran, so it adds nothing.
        tl.advance_to(Tick::new(25));
        assert!(matches!(tl.status(never_started).unwrap().disposition, Some(Disposition::Fallback { reason: FallbackReason::DeadlineMissed, .. })));
        assert_eq!(tl.cost_samples(&ResolverId::new("timed")).count(), 1);
    }

    fn sample_for(played_by: PrincipalId, queued_ms: u64, compute_ms: u64, outcome: SampleOutcome) -> CostSample {
        CostSample {
            at: Tick::new(0),
            played_by,
            estimate: Duration::ZERO,
            timing: Timing { queued: Duration::from_millis(queued_ms), compute: Duration::from_millis(compute_ms) },
            outcome,
        }
    }

    #[test]
    fn measured_cost_is_none_without_samples() {
        let tl = timed_timeline();
        assert_eq!(tl.measured_cost(&ResolverId::new("timed"), PrincipalId::beat()), None);
    }

    #[test]
    fn measured_cost_ignores_other_performers_and_resolvers() {
        let mut tl = timed_timeline();
        let me = PrincipalId::beat();
        let other = PrincipalId::new();
        tl.record_cost(ResolverId::new("timed"), sample_for(other, 0, 9000, SampleOutcome::Ready));
        tl.record_cost(ResolverId::new("echo"), sample_for(me, 0, 8000, SampleOutcome::Ready));
        assert_eq!(tl.measured_cost(&ResolverId::new("timed"), me), None);
        tl.record_cost(ResolverId::new("timed"), sample_for(me, 100, 400, SampleOutcome::Ready));
        assert_eq!(tl.measured_cost(&ResolverId::new("timed"), me), Some(Duration::from_millis(500)));
    }

    #[test]
    fn measured_cost_reads_only_the_newest_samples() {
        let mut tl = timed_timeline();
        let me = PrincipalId::beat();
        let resolver = ResolverId::new("timed");
        tl.record_cost(resolver.clone(), sample_for(me, 0, 30_000, SampleOutcome::Ready));
        for _ in 0..MEASURED_COST_SAMPLES - 1 {
            tl.record_cost(resolver.clone(), sample_for(me, 0, 2000, SampleOutcome::Ready));
        }
        assert_eq!(tl.measured_cost(&resolver, me), Some(Duration::from_secs(30)));
        tl.record_cost(resolver.clone(), sample_for(me, 0, 2000, SampleOutcome::Ready));
        assert_eq!(tl.measured_cost(&resolver, me), Some(Duration::from_secs(2)), "the old large sample aged out");
    }

    #[test]
    fn measured_cost_counts_a_missed_lower_bound() {
        let mut tl = timed_timeline();
        let me = PrincipalId::beat();
        let resolver = ResolverId::new("timed");
        tl.record_cost(resolver.clone(), sample_for(me, 0, 1000, SampleOutcome::Ready));
        tl.record_cost(resolver.clone(), sample_for(me, 0, 16_000, SampleOutcome::Missed));
        assert_eq!(tl.measured_cost(&resolver, me), Some(Duration::from_secs(16)));
    }

    /// The window keeps the newest samples, oldest first.
    #[test]
    fn the_cost_window_keeps_the_newest_samples() {
        let mut tl = timed_timeline();
        let extra = 3;
        for n in 0..(COST_WINDOW + extra) as i64 {
            tl.schedule(timed_at(10 + n, serde_json::json!({ "compute_ms": n }))).unwrap();
            tl.advance_to(Tick::new(10 + n));
        }
        let samples: Vec<_> = tl.cost_samples(&ResolverId::new("timed")).collect();
        assert_eq!(samples.len(), COST_WINDOW);
        assert_eq!(samples[0].timing.compute, Duration::from_millis(extra as u64));
        assert_eq!(samples.last().unwrap().timing.compute, Duration::from_millis((COST_WINDOW + extra - 1) as u64));
    }

    /// Helper: commit `bytes` at `at` through `EchoBeat` (writes bytes into RAM-CAS).
    fn commit_bytes(tl: &mut Timeline, at: i64, bytes: &[u8]) -> ContentHash {
        tl.set_ambient("beat", bytes.to_vec());
        tl.schedule(deferred_at(at, Fallback::Skip)).unwrap();
        step_to(tl, at);
        ContentRef::of(bytes, "text/plain").hash
    }

    #[test]
    fn timeline_trims_committed_and_cas_only_after_ordered_acks_preserving_partial_sibling_pins() {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        })
        .with_retention(3, 3);
        tl.register_resolver(Box::new(EchoBeat { cost: Duration::from_secs(0) }));

        // Cells 0 and 1 share the same bytes/hash; cells 2, 3, 4 are distinct.
        let shared = commit_bytes(&mut tl, 1, b"shared-phrase");
        let shared_again = commit_bytes(&mut tl, 2, b"shared-phrase");
        assert_eq!(shared, shared_again);
        let h2 = commit_bytes(&mut tl, 3, b"phrase-2");
        let h3 = commit_bytes(&mut tl, 4, b"phrase-3");
        let _h4 = commit_bytes(&mut tl, 5, b"phrase-4");

        // Nothing acked -> nothing trimmed (within hard cap 2 * 3 = 6), all RAM-CAS bytes stay pinned.
        assert_eq!(tl.committed().len(), 5);
        assert_eq!(tl.committed_base(), 0);
        assert_eq!(tl.committed_len(), 5);
        assert_eq!(tl.cas_pin_count(&shared), 2, "two unacked cells pin the shared hash");
        assert!(tl.content_bytes(&shared).is_some());

        // Partial sibling ack on cell 0 must NOT advance ack_water, trim, or unpin CAS.
        tl.ack_materialized(MaterializeAck::Partial { index: 0, artifacts_done: 1 }).unwrap();
        assert_eq!(tl.materialize_ack_water(), 0);
        assert_eq!(tl.committed_base(), 0);
        assert_eq!(tl.cas_pin_count(&shared), 2, "partial sibling keeps cell 0's pin alive");
        assert!(tl.content_bytes(&shared).is_some());

        // Completing cell 0 decrements the shared pin from 2 -> 1; bytes stay for cell 1.
        let mut trimmed = tl.ack_materialized(MaterializeAck::Complete { index: 0 }).unwrap();
        assert_eq!(tl.materialize_ack_water(), 1);
        assert_eq!(tl.cas_pin_count(&shared), 1, "cell 1 still pins shared bytes");
        assert!(tl.content_bytes(&shared).is_some());

        // Completing cell 1 drops the last pin -> RAM-CAS bytes are evicted.
        trimmed += tl.ack_materialized(MaterializeAck::Complete { index: 1 }).unwrap();
        assert_eq!(tl.materialize_ack_water(), 2);
        assert_eq!(tl.cas_pin_count(&shared), 0);
        assert!(tl.content_bytes(&shared).is_none(), "unpinned bytes evicted from RAM-CAS");

        // Completing cells 2 and 3 trims committed past retention (3), preserving logical indices.
        trimmed += tl.ack_materialized(MaterializeAck::Complete { index: 2 }).unwrap();
        assert!(tl.content_bytes(&h2).is_none());
        trimmed += tl.ack_materialized(MaterializeAck::Complete { index: 3 }).unwrap();
        assert_eq!(trimmed, 2, "acked entries past retention must trim");
        assert_eq!(tl.committed().len(), 3, "retention window keeps 3 cells");
        assert_eq!(tl.committed_base(), 2);
        assert_eq!(tl.committed_len(), 5, "high water preserves logical count across trim");
        assert!(tl.content_bytes(&h3).is_none());
        assert!(matches!(
            tl.committed_get(0),
            Err(TimelineGapError::Trimmed { kind: "committed", requested: 0, base: 2, water: 5 })
        ));
        assert!(tl.committed_get(2).unwrap().is_some());
    }

    #[test]
    fn timeline_trims_failures_only_after_ordered_acks_preserving_water() {
        let mut tl = Timeline::new(TickClock::default()).with_retention(3, 3);
        tl.register_resolver(Box::new(AlwaysFails { message: "boom" }));
        for i in 1..=5 {
            tl.schedule(Cell::deferred_on(
                Span::instant(Tick::new(i * 10)),
                Recipe {
                    resolver: ResolverId::new("always_fails"),
                    params: serde_json::json!({ "cost": 1 }),
                    query: ContextQuery::default(),
                    fallback: Fallback::Skip,
                },
                TrackId::solo(),
                PrincipalId::beat(),
            ))
            .unwrap();
            tl.advance_to(Tick::new(i * 10));
        }

        // Unacked failures within hard cap (2 * 3 = 6) are retained in full.
        assert_eq!(tl.failures().len(), 5);
        assert_eq!(tl.failure_base(), 0);
        assert_eq!(tl.failure_len(), 5);

        let trimmed = tl.ack_failures_through(4).unwrap();
        assert_eq!(trimmed, 2, "acked failures past retention must trim");
        assert_eq!(tl.failures().len(), 3);
        assert_eq!(tl.failure_base(), 2);
        assert_eq!(tl.failure_len(), 5, "logical failure water stays monotonic");
        assert!(matches!(
            tl.failures_from(1),
            Err(TimelineGapError::Trimmed { kind: "failures", requested: 1, base: 2, water: 5 })
        ));
        assert_eq!(tl.failures_from(2).unwrap().len(), 3);
    }

    #[test]
    fn timeline_rejects_out_of_order_ack_and_lagging_gap_loudly() {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        })
        .with_retention(2, 2);
        tl.register_resolver(Box::new(EchoBeat { cost: Duration::from_secs(0) }));
        for i in 1..=4 {
            commit_bytes(&mut tl, i, format!("p{i}").as_bytes());
        }

        // Skipping index 0 is rejected loudly.
        assert!(matches!(
            tl.ack_materialized(MaterializeAck::Complete { index: 1 }),
            Err(TimelineGapError::OutOfOrderAck { expected: 0, got: 1 })
        ));

        // Partial progress on index 0 does not allow completing index 1.
        tl.ack_materialized(MaterializeAck::Partial { index: 0, artifacts_done: 1 }).unwrap();
        assert!(matches!(
            tl.ack_materialized(MaterializeAck::Complete { index: 1 }),
            Err(TimelineGapError::OutOfOrderAck { expected: 0, got: 1 })
        ));

        // Future index beyond committed water is rejected loudly.
        assert!(matches!(
            tl.ack_materialized(MaterializeAck::Complete { index: 99 }),
            Err(TimelineGapError::FutureAck { index: 99, committed_len: 4 })
        ));

        // 4 unacked cells exceed retention window 2 -> explicit lagging-gap error.
        assert!(matches!(
            tl.snapshot_committed_since(0),
            Err(TimelineGapError::LaggingPastRetention {
                ack_water: 0,
                committed_len: 4,
                pending: 4,
                retention: 2,
            })
        ));

        // Failure ack cannot move backwards.
        tl.ack_failures_through(0).unwrap();
        tl.failures.push(FailureEvent {
            source_block: None,
            work_id: None,
            attempt: 1,
            at: Tick::new(1),
            start: Tick::new(1),
            resolver: ResolverId::new("r"),
            error: "e".into(),
            played_by: PrincipalId::beat(),
        });
        tl.ack_failures_through(1).unwrap();
        assert!(matches!(
            tl.ack_failures_through(0),
            Err(TimelineGapError::OutOfOrderFailureAck { expected: 1, got: 0 })
        ));
    }

    /// When committed cells `i` and `i + 3` share one `ContentHash`, acking and
    /// trimming `i` keeps `i + 3`'s bytes in `Timeline.cas` until `i + 3` is
    /// also acked. An in-flight `Fallback::Literal` referencing the same hash
    /// likewise keeps it pinned.
    #[test]
    fn shared_content_hash_stays_pinned_until_last_live_reference_acks() {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        })
        .with_retention(2, 2);
        tl.register_resolver(Box::new(EchoBeat { cost: Duration::from_secs(0) }));

        let shared_bytes = b"shared-across-gap";
        let shared = commit_bytes(&mut tl, 1, shared_bytes); // index 0
        let _h1 = commit_bytes(&mut tl, 2, b"distinct-1"); // index 1
        let _h2 = commit_bytes(&mut tl, 3, b"distinct-2"); // index 2
        let shared_again = commit_bytes(&mut tl, 4, shared_bytes); // index 3
        assert_eq!(shared, shared_again);
        assert_eq!(tl.cas_pin_count(&shared), 2);

        // Also schedule an in-flight cell with Fallback::Literal pointing at `shared`.
        let lit_id = tl
            .schedule(deferred_at(50, Fallback::Literal(ContentRef::of(shared_bytes, "text/plain"))))
            .unwrap();
        assert_eq!(tl.cas_pin_count(&shared), 3);

        // Ack and trim indices 0, 1, 2 (indices 0 and 1 are trimmed; 2 and 3 remain).
        let mut trimmed = tl.ack_materialized(MaterializeAck::Complete { index: 0 }).unwrap();
        trimmed += tl.ack_materialized(MaterializeAck::Complete { index: 1 }).unwrap();
        trimmed += tl.ack_materialized(MaterializeAck::Complete { index: 2 }).unwrap();
        assert_eq!(trimmed, 2, "indices 0 and 1 must be trimmed past retention 2");
        assert_eq!(tl.committed_base(), 2);
        assert_eq!(
            tl.cas_pin_count(&shared),
            2,
            "index 3 and the in-flight Fallback::Literal still pin the shared hash"
        );
        assert_eq!(tl.content_bytes(&shared), Some(shared_bytes.as_slice()));

        // Ack index 3; the in-flight Fallback::Literal still holds 1 pin.
        tl.ack_materialized(MaterializeAck::Complete { index: 3 }).unwrap();
        assert_eq!(tl.cas_pin_count(&shared), 1);
        assert_eq!(tl.content_bytes(&shared), Some(shared_bytes.as_slice()));

        // Cancelling the in-flight literal drops the final pin and evicts RAM-CAS.
        assert!(tl.cancel(lit_id));
        assert_eq!(tl.cas_pin_count(&shared), 0);
        assert!(tl.content_bytes(&shared).is_none());
    }

    #[test]
    fn hard_cap_evicts_oldest_unacked_cells_and_failures_releasing_pins() {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        })
        .with_retention(2, 2);
        tl.register_resolver(Box::new(EchoBeat { cost: Duration::from_secs(0) }));
        tl.register_resolver(Box::new(AlwaysFails { message: "boom" }));

        let mut hashes = Vec::new();
        for i in 1..=6 {
            hashes.push(commit_bytes(&mut tl, i, format!("cell-{i}").as_bytes()));
        }
        // Hard cap is 2 * 2 = 4; oldest 2 unacked cells must be evicted with pins released.
        assert_eq!(tl.committed().len(), 4);
        assert_eq!(tl.committed_base(), 2);
        assert_eq!(tl.materialize_ack_water(), 2);
        assert_eq!(tl.unacked_committed_drops(), 2);
        assert!(tl.content_bytes(&hashes[0]).is_none());
        assert!(tl.content_bytes(&hashes[1]).is_none());
        assert!(tl.content_bytes(&hashes[2]).is_some());
        assert!(tl.content_bytes(&hashes[5]).is_some());

        for i in 1..=6 {
            tl.schedule(Cell::deferred_on(
                Span::instant(Tick::new(10 + i * 10)),
                Recipe {
                    resolver: ResolverId::new("always_fails"),
                    params: serde_json::json!({ "cost": 1 }),
                    query: ContextQuery::default(),
                    fallback: Fallback::Skip,
                },
                TrackId::solo(),
                PrincipalId::beat(),
            ))
            .unwrap();
            tl.advance_to(Tick::new(10 + i * 10));
        }
        assert_eq!(tl.failures().len(), 4);
        assert_eq!(tl.failure_base(), 2);
        assert_eq!(tl.failure_ack_water(), 2);
        assert_eq!(tl.unacked_failure_drops(), 2);

        // Tightening retention via with_retention immediately enforces the new hard cap.
        let tl = tl.with_retention(1, 1);
        assert_eq!(tl.committed().len(), 2);
        assert_eq!(tl.committed_base(), 4);
        assert_eq!(tl.unacked_committed_drops(), 4);
        assert_eq!(tl.failures().len(), 2);
        assert_eq!(tl.failure_base(), 4);
        assert_eq!(tl.unacked_failure_drops(), 4);
    }

    #[test]
    fn fast_forward_lagging_ack_recovers_snapshot_and_releases_pins() {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        })
        .with_retention(2, 2);
        tl.register_resolver(Box::new(EchoBeat { cost: Duration::from_secs(0) }));

        let h0 = commit_bytes(&mut tl, 1, b"p0");
        let h1 = commit_bytes(&mut tl, 2, b"p1");
        let h2 = commit_bytes(&mut tl, 3, b"p2");
        let h3 = commit_bytes(&mut tl, 4, b"p3");

        assert!(matches!(
            tl.snapshot_committed_since(0),
            Err(TimelineGapError::LaggingPastRetention { pending: 4, retention: 2, .. })
        ));
        let (dropped, new_ack) = tl.fast_forward_lagging_ack();
        assert_eq!((dropped, new_ack), (2, 2));
        assert_eq!(tl.committed_base(), 2);
        assert_eq!(tl.unacked_committed_drops(), 2);
        assert!(tl.content_bytes(&h0).is_none());
        assert!(tl.content_bytes(&h1).is_none());
        assert!(tl.content_bytes(&h2).is_some());
        assert!(tl.content_bytes(&h3).is_some());

        let snaps = tl.snapshot_committed_since(new_ack).unwrap();
        assert_eq!(snaps.len(), 2);
        assert_eq!(snaps[0].index, 2);
        assert_eq!(snaps[1].index, 3);
    }

    #[test]
    fn supersede_preserves_shared_literal_pin_until_replacement_releases() {
        let mut tl = Timeline::new(TickClock::default());
        tl.register_resolver(Box::new(EchoBeat { cost: Duration::from_secs(1) }));
        let bytes = b"shared-literal";
        let hash = commit_bytes(&mut tl, 2, bytes);
        tl.ack_materialized(MaterializeAck::Complete { index: 0 }).unwrap();
        assert!(tl.content_bytes(&hash).is_none());

        // Commit again and keep pin via two literals across supersede.
        let hash = commit_bytes(&mut tl, 4, bytes);
        let lit = ContentRef::of(bytes, "text/plain");
        let old_id = tl.schedule(deferred_at(20, Fallback::Literal(lit.clone()))).unwrap();
        tl.ack_materialized(MaterializeAck::Complete { index: 1 }).unwrap();
        assert_eq!(tl.cas_pin_count(&hash), 1);

        let new_id = tl.supersede(old_id, deferred_at(20, Fallback::Literal(lit))).unwrap();
        assert_eq!(tl.cas_pin_count(&hash), 1, "replacement still holds literal pin");
        assert_eq!(tl.content_bytes(&hash), Some(bytes.as_slice()));

        assert!(tl.cancel(new_id));
        assert_eq!(tl.cas_pin_count(&hash), 0);
        assert!(tl.content_bytes(&hash).is_none());
    }

    #[test]
    fn commit_or_squash_releases_only_squashed_resolution_pin_when_hash_shared() {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(3),
        });
        tl.register_resolver(Box::new(EchoBeat { cost: Duration::from_secs(2) }));
        let hash_a = concrete_hash(b"A");
        tl.set_ambient("beat", b"A".to_vec());
        tl.schedule(deferred_at(10, Fallback::Skip)).unwrap();
        step_to(&mut tl, 10);
        assert_eq!(tl.cas_pin_count(&hash_a), 1);

        // start=30: lead=4 -> prepare_at=26, commit_deadline=27 (budget 3 >= est 2 -> ReSpeculated).
        tl.schedule(deferred_at(30, Fallback::Skip)).unwrap();
        step_to(&mut tl, 26);
        assert_eq!(tl.cas_pin_count(&hash_a), 2, "committed cell + ready resolution pin");

        tl.set_ambient("beat", b"B".to_vec());
        step_to(&mut tl, 27);
        assert_eq!(tl.squashes().len(), 1);
        assert_eq!(tl.squashes()[0].recovery, Recovery::ReSpeculated);
        assert_eq!(tl.cas_pin_count(&hash_a), 1, "squashed resolution pin released, committed pin kept");
        assert_eq!(tl.content_bytes(&hash_a), Some(b"A".as_slice()));
    }

    #[test]
    fn materialize_ack_skipped_releases_pin_and_evicts_cas() {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        });
        tl.register_resolver(Box::new(EchoBeat { cost: Duration::from_secs(0) }));
        let hash = commit_bytes(&mut tl, 1, b"poison-cell");
        assert_eq!(tl.cas_pin_count(&hash), 1);
        assert!(tl.content_bytes(&hash).is_some());

        tl.ack_materialized(MaterializeAck::Skipped { index: 0 }).unwrap();
        assert_eq!(tl.materialize_ack_water(), 1);
        assert_eq!(tl.cas_pin_count(&hash), 0);
        assert!(tl.content_bytes(&hash).is_none());
    }

    #[test]
    fn ack_failures_through_rejects_future_water_with_future_failure_ack() {
        let mut tl = Timeline::new(TickClock::default());
        assert!(matches!(
            tl.ack_failures_through(5),
            Err(TimelineGapError::FutureFailureAck { index: 5, failure_len: 0 })
        ));
    }

    #[test]
    fn skipped_poison_cell_is_ineligible_for_use_last_good() {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        });
        tl.register_resolver(Box::new(EchoBeat { cost: Duration::from_secs(0) }));
        tl.register_resolver(Box::new(AlwaysFails { message: "boom" }));
        let track = TrackId::new("band").unwrap();
        let bass = PrincipalId::new();

        // Cell 0: valid phrase (acked Complete).
        play(&mut tl, 2, &track, bass, b"good-phrase");
        tl.ack_materialized(MaterializeAck::Complete { index: 0 }).unwrap();

        // Cell 1: poison phrase (acked Skipped -> ineligible for UseLastGood).
        play(&mut tl, 4, &track, bass, b"poison-phrase");
        tl.ack_materialized(MaterializeAck::Skipped { index: 1 }).unwrap();

        // Cell 2: resolver fails -> UseLastGood must repeat cell 0, NOT the skipped poison cell 1.
        tl.schedule(failing_by(6, &track, bass)).unwrap();
        step_to(&mut tl, 6);
        let repeats = committed_at(&tl, 6);
        assert_eq!(repeats.len(), 1);
        assert_eq!(
            repeats[0].body,
            Body::Concrete(ContentRef::of(b"good-phrase", "text/plain")),
            "skipped poison cell must never satisfy UseLastGood"
        );
    }

    #[test]
    fn use_last_good_survives_more_than_256_beat_repeat_copies() {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        });
        tl.register_resolver(Box::new(EchoBeat { cost: Duration::from_secs(0) }));
        let track = TrackId::new("band").unwrap();
        let bass = PrincipalId::new();

        // Performer plays one phrase at tick 1 (logical index 0) and it is acked.
        let expected = ContentRef::of(b"bass-anchor", "text/plain");
        play(&mut tl, 1, &track, bass, b"bass-anchor");
        tl.ack_materialized(MaterializeAck::Complete { index: 0 }).unwrap();

        // 270 requested repeats (> COMMITTED_RETENTION = 256) authored by PrincipalId::beat()
        // trim index 0 out of the retained `committed` window.
        for i in 1..=270i64 {
            let tick = 1 + i;
            tl.request_fallback(Span::instant(Tick::new(tick)), track.clone(), bass, Fallback::UseLastGood)
                .unwrap();
            step_to(&mut tl, tick);
            let idx = tl.materialize_ack_water();
            tl.ack_materialized(MaterializeAck::Complete { index: idx }).unwrap();
        }
        assert!(tl.committed_base() > 0, "original phrase at index 0 must have trimmed from committed");

        // The 271st repeat must STILL resolve to bass's original phrase from `last_good_by_performer`.
        let final_tick = 272;
        tl.request_fallback(
            Span::instant(Tick::new(final_tick)),
            track.clone(),
            bass,
            Fallback::UseLastGood,
        )
        .unwrap();
        step_to(&mut tl, final_tick);
        let cells = committed_at(&tl, final_tick);
        assert_eq!(cells.len(), 1, "repeat must not silently turn into silence after >256 copies");
        assert_eq!(cells[0].body, Body::Concrete(expected));
        assert_eq!(cells[0].played_by, PrincipalId::beat());
    }
}
