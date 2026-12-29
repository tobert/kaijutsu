//! Coalescing beat scheduler and transport driver (`docs/time.md`).
//!
//! Runs a single server-wide `select!` loop over a min-heap of
//! `(wake_instant, TrackId, generation)` plus a command ingress. Playing tracks
//! advance their event-counted playhead by [`STEP`] per beat (pause freezes
//! musical time without catch-up; no rewind), materialize newly committed cells
//! into the score context, and fire the `tick` rc verb on OODA boundaries.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;

use kaijutsu_types::BlockId;
use kaijutsu_kernel::block_store::SharedBlockStore;
use kaijutsu_kernel::flows::BlockFlow;
use kaijutsu_kernel::hyoushigi::{
    Attachment, BEAT_INGRESS_CAPACITY, BeatAck, BeatCommand, BeatIngress, BeatPolicy, BeatRequest,
    Body, Cadence, Cell, ClockKind, CommittedCellSnapshot, ContentRef, DeriverRegistry,
    FailureEvent, MATERIALIZE_QUEUE_CAPACITY, MaterializeAck, MaterializeCursor, PreparedRenderCue,
    RENDER_CUE_RING_CAPACITY, RenderCueRing, ResolverId, Span, TickClock, TimelineGapError,
    TrackSnapshot, apply_materialize_acks, bpm_for_period, materialize_snapshots,
};
#[cfg(test)]
use kaijutsu_kernel::hyoushigi::BeatIngressError;
use kaijutsu_kernel::kernel_db::{
    ContextRow, PersistedAttachment, PersistedTrack,
};
use kaijutsu_kernel::{Kernel, KjDispatcher};
#[cfg(test)]
use kaijutsu_types::BlockSnapshot;
use kaijutsu_types::{
    ContentType, ContextId, ContextState, DocKind, PrincipalId,
    Tick, TickDelta, TrackId, now_millis,
};

use crate::clock::{ClockSource, ClockSourceKind};
use crate::rpc::ServerRegistry;

/// Score source-notation mime used at attach-time rehydration (only notation
/// blocks are rehydrated into the committed log; render crossing is mime-agnostic).
const ABC_MIME: &str = "text/vnd.abc";

/// Ticks the playhead advances per event-counted beat (PPQ 1).
const STEP: TickDelta = TickDelta::new(1);

/// Emit a `BeatSync` phasor reference every Nth beat (plus the first) so the
/// sink's continuous timebase stays locked without chasing per-beat jitter.
const BEAT_SYNC_EVERY: u64 = 8;

/// Whole periods a track may run late before `fire_due` re-seeds the grid at
/// `now` instead of catching up.
const GRID_RESEED_AFTER_PERIODS: u32 = 2;

/// Local instant to schedule a committed cell starting at `start`; clamps late
/// starts to `base` so renders are not scheduled into the past.
fn render_instant(base: Instant, period: Duration, start: Tick, playhead: Tick) -> Instant {
    let offset_beats = (start - playhead).get().max(0) as u32;
    base + period * offset_beats
}

/// Per-track clock domain and materialization state.
struct TrackState {
    /// Authoritative clock source (`set_tempo` mutates it; `period()` reads live).
    clock: ClockSourceKind,
    beats_per_phrase: u64,
    playing: bool,
    /// Bumped by `play()` so stale heap entries from before a stop/pause are ignored.
    generation: u64,
    /// Monotonic generation identifying this armed `TrackState` instance (bumped on
    /// every new track creation so completions from a deleted/re-armed track are dropped).
    track_gen: u64,
    /// Bumped on every play/pause/stop transition so lookahead cues materialized
    /// before a pause/hold are never published afterwards.
    play_gen: u64,
    /// Monotonic persistence generation shared with `"beat-materializer"` so stale
    /// off-thread `PersistTrack` jobs skip before touching `KernelDb`.
    persist_gen: Arc<std::sync::atomic::AtomicU64>,
    /// Event-counted musical time (forward-only, frozen across pause).
    playhead: Tick,
    /// Beats elapsed while playing (drives wakeup/phrase/rotate cadences).
    beat_count: u64,
    /// UNIX epoch ns latched once per beat in `process_track` (`KJ_EPOCH_NS`); 0 before first beat.
    last_epoch_ns: u64,
    /// Non-producer context holding the track's materialized score (`KJ_HEARD` reads it).
    score_context: ContextId,
    /// Single materialization cursor over the track's committed log.
    cursor: MaterializeCursor,
    /// True while a materialization job for this track is in flight on `"beat-materializer"`.
    materializing: bool,
    /// Consecutive failures on the head cell; skips at [`MATERIALIZE_RETRY_BUDGET`].
    materialize_failures: u32,
    /// Monotone cursor over the track's failure ledger (routed by `played_by`).
    failure_water: usize,
    /// True while a failure-drain job for this track is in flight on `"beat-materializer"`.
    failure_draining: bool,
    /// Consecutive pulses the head failure could not reach its producer; moves to lost+found at budget.
    failure_misses: u32,
    /// Bounded 8-phrase `$HEARD` ring updated on rehydrate and commit (zero `block_snapshots` on tick).
    heard: HeardRing,
    /// Next logical committed index not yet mirrored into `heard` (prevents duplicates between
    /// eager same-beat `$HEARD` updates and asynchronous worker completions).
    heard_water: usize,
    /// Bounded warm ring of pre-staged `RenderCue` payloads prepared off-thread.
    render_cue_ring: RenderCueRing,
    attached: HashMap<ContextId, AttachedContext>,
    /// Scheduled heap fire instant latched in `fire_due` (jitter-free render reference).
    last_fire_scheduled: Instant,
}

impl TrackState {
    /// Live [`BeatPolicy`] view derived from `clock.period()`.
    fn phrasing(&self) -> BeatPolicy {
        BeatPolicy {
            period: self.clock.period(),
            beats_per_phrase: self.beats_per_phrase,
        }
    }
}

/// One context's durable binding to a track.
struct AttachedContext {
    attachment: Attachment,
    /// Cached performer `PrincipalId` populated at `attach()` time so
    /// `transport_env` acquires zero `KernelDb` locks on the tick path.
    performer: Option<PrincipalId>,
}

impl AttachedContext {
    fn new(attachment: Attachment, performer: Option<PrincipalId>) -> Self {
        Self { attachment, performer }
    }
}

/// How many consecutive beats may fail to materialize the SAME poison cell before
/// the bridge gives up on it and skips it (loudly). Crash-over-corruption favors a
/// bounded, observable failure over an unbounded silent retry loop.
const MATERIALIZE_RETRY_BUDGET: u32 = 3;

/// How many consecutive pulses the first undelivered failure on a track may fail
/// to reach its producer before it moves to lost+found. Feedback is drained in
/// order, so a stuck head blocks every later failure on the track. Sixteen beats
/// (four 4/4 bars) leaves room for a source context that is still being created
/// and for a transient insert failure. Counted in track pulses, so a paused track
/// does not age its pending feedback.
const FAILURE_FEEDBACK_PULSE_BUDGET: u32 = 16;

/// The Error payload for a resolver failure reported to a producer or to lost+found.
fn failure_payload(detail: &str) -> kaijutsu_types::ErrorPayload {
    kaijutsu_types::ErrorPayload {
        category: kaijutsu_types::ErrorCategory::Parse,
        severity: kaijutsu_types::ErrorSeverity::Error,
        code: None,
        detail: Some(detail.to_string()),
        span: None,
        source_kind: None,
    }
}

/// What to do after a `materialize_committed` error, given how many consecutive
/// times the SAME poison cell has now failed. Pure so the budget logic is unit-
/// testable without injecting a real materialize failure.
#[derive(Debug, PartialEq, Eq)]
enum PoisonAction {
    /// Within budget — leave `high_water` un-advanced and retry next beat.
    Retry,
    /// Budget exhausted — advance `high_water` past the poison cell and move on.
    SkipPoison,
}

/// Decide the poison-cell action. `failures` is the count INCLUDING the failure
/// that just happened (≥ 1).
fn poison_action(failures: u32) -> PoisonAction {
    if failures >= MATERIALIZE_RETRY_BUDGET {
        PoisonAction::SkipPoison
    } else {
        PoisonAction::Retry
    }
}

/// The transport heartbeat vars seeded into the `tick` rc lifecycle at each OODA
/// boundary — the present-tense facts a player composes against ("you are at
/// phrase 8, tick 128, 120 BPM"). Returned as `(name, value)` pairs the
/// lifecycle folds into the kaish env (referenced as `$TICK` / `$PHRASE` /
/// `$TEMPO` in `S10-drive.kai`).
///
/// `$HEARD`, the windowed look-back at the track's recent phrases, is not one
/// of these three: `transport_env` seeds it from the track's score context.
///
/// Pure so the formatting is unit-testable without a live scheduler.
fn transport_vars(playhead: Tick, beat_count: u64, policy: &BeatPolicy) -> [(String, String); 3] {
    // 0 beats_per_phrase means unphrased -> phrase 0.
    let phrase = beat_count.checked_div(policy.beats_per_phrase).unwrap_or(0);
    let bpm = bpm_for_period(policy.period);
    [
        ("KJ_TICK".to_string(), playhead.get().to_string()),
        ("KJ_PHRASE".to_string(), phrase.to_string()),
        ("KJ_TEMPO".to_string(), bpm.to_string()),
    ]
}

/// The performer's measured cost, for the `tick` rc script to plan its target:
/// `KJ_COST_MS` (whole milliseconds), `KJ_LEAD_BEATS` (the beats the clock gives
/// that cost times its safety factor, rounded up as `Timeline::schedule` rounds
/// a lead) and `KJ_OPEN_WORK` (the performer's unsettled resolver work on the
/// track; a requested repeat is not counted).
/// Cost and lead are 0 when the performer has no measured sample.
fn cost_vars(
    measured: Option<Duration>, open_work: usize, clock: &TickClock,
) -> [(String, String); 3] {
    let (cost_ms, lead) = measured.map_or((0, 0), |cost| {
        (cost.as_millis(), clock.beats_for(cost.mul_f64(clock.safety_factor)).get())
    });
    [
        ("KJ_COST_MS".to_string(), cost_ms.to_string()),
        ("KJ_LEAD_BEATS".to_string(), lead.to_string()),
        ("KJ_OPEN_WORK".to_string(), open_work.to_string()),
    ]
}

/// Recent committed phrases carried in `$HEARD`.
/// TODO: make per-context tunable.
const HEARD_WINDOW_PHRASES: u64 = 8;

/// Maximum phrases retained in each track's in-memory `$HEARD` ring.
const HEARD_RING_CAPACITY: usize = 8;

/// Bounded in-memory ring of the newest [`HEARD_RING_CAPACITY`] committed ABC
/// phrases on a track, preserving commit order.
#[derive(Debug, Default)]
struct HeardRing {
    entries: std::collections::VecDeque<HeardEntry>,
}

impl HeardRing {
    fn new() -> Self {
        Self::default()
    }

    fn push(&mut self, entry: HeardEntry) {
        if self.entries.len() >= HEARD_RING_CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn as_slice(&self) -> Vec<HeardEntry> {
        self.entries.iter().cloned().collect()
    }

    /// Format phrases within `[now - window, now]`, oldest tick first, keeping
    /// commit order on ties.
    fn to_json(&self, now: Tick, window: TickDelta) -> String {
        let since = now - window;
        let mut entries: Vec<(Tick, &HeardEntry)> = self
            .entries
            .iter()
            .filter_map(|e| {
                let tick = Tick::new(e.tick);
                (tick >= since && tick <= now).then_some((tick, e))
            })
            .collect();
        entries.sort_by_key(|(t, _)| *t);
        let list: Vec<&HeardEntry> = entries.into_iter().map(|(_, e)| e).collect();
        serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string())
    }
}

/// Work sent from `"beat-scheduler"` to the dedicated `"beat-materializer"` thread.
enum WorkerJob {
    Materialize {
        track_id: TrackId,
        track_gen: u64,
        play_gen: u64,
        score_context: ContextId,
        timeline: kaijutsu_kernel::hyoushigi::SharedTimeline,
        snapshots: Vec<CommittedCellSnapshot>,
        cursor: MaterializeCursor,
        materialize_failures: u32,
        period: Duration,
        producer_contexts: Vec<(Option<PrincipalId>, ContextId)>,
        gap_notice: Option<String>,
    },
    RecordGapError {
        track_id: TrackId,
        score_context: ContextId,
        detail: String,
    },
    DrainFailures {
        track_id: TrackId,
        track_gen: u64,
        score_context: ContextId,
        timeline: kaijutsu_kernel::hyoushigi::SharedTimeline,
        events: Vec<FailureEvent>,
        start_water: usize,
        prior_misses: u32,
        producer_contexts: Vec<(Option<PrincipalId>, ContextId)>,
    },
    PersistTrack {
        track_id: TrackId,
        persist_gen: u64,
        current_persist_gen: Arc<std::sync::atomic::AtomicU64>,
        row: PersistedTrack,
        period: Duration,
    },
    RotateFallback {
        track_id: TrackId,
        track_gen: u64,
        context_id: ContextId,
        attach_gen: u64,
        attachment: Attachment,
    },
    Flush {
        reply: std::sync::mpsc::SyncSender<()>,
    },
}

/// Lightweight completion returned from `"beat-materializer"` to `"beat-scheduler"`.
enum WorkerCompletion {
    Materialized {
        track_id: TrackId,
        track_gen: u64,
        play_gen: u64,
        timeline: kaijutsu_kernel::hyoushigi::SharedTimeline,
        cursor: MaterializeCursor,
        materialize_failures: u32,
        heard_phrases: Vec<(usize, Tick, TrackId, String)>,
        prepared_cues: Vec<PreparedRenderCue>,
    },
    Failures {
        track_id: TrackId,
        track_gen: u64,
        timeline: kaijutsu_kernel::hyoushigi::SharedTimeline,
        new_water: usize,
        misses: u32,
    },
    RotateFallbackReattach {
        track_id: TrackId,
        track_gen: u64,
        context_id: ContextId,
        attach_gen: u64,
        attachment: Attachment,
        performer: Option<PrincipalId>,
    },
}

/// Helper used on the `"beat-materializer"` thread to route failures and
/// poison skips without touching `"beat-scheduler"`.
fn worker_producer_ctx_for(
    kernel: &Kernel,
    producer_contexts: &[(Option<PrincipalId>, ContextId)],
    played_by: PrincipalId,
) -> Option<ContextId> {
    let matches: Vec<ContextId> = producer_contexts
        .iter()
        .filter(|(p, _)| *p == Some(played_by))
        .map(|(_, c)| *c)
        .collect();
    if matches.len() == 1 {
        return Some(matches[0]);
    }
    // Fall back to KernelDb off the clock thread if performer cache had no match.
    let db = kernel.kernel_db().lock();
    let mut db_matches = Vec::new();
    for &(_, context) in producer_contexts {
        match db.get_context(context) {
            Ok(Some(row)) if row.performer == Some(played_by) => db_matches.push(context),
            Err(error) => log::error!("beat: could not read producer {context}: {error}"),
            _ => {}
        }
    }
    if db_matches.len() == 1 {
        return Some(db_matches[0]);
    }
    if db_matches.is_empty() && producer_contexts.len() == 1 {
        return Some(producer_contexts[0].1);
    }
    None
}

fn worker_deliver_failure(
    documents: &SharedBlockStore,
    target: ContextId,
    source_block: Option<BlockId>,
    detail: &str,
) -> Result<(), String> {
    let payload = failure_payload(detail);
    let summary = payload.summary_line();
    let anchor = source_block
        .or_else(|| documents.last_block_id(target))
        .ok_or_else(|| format!("{target} has no anchor block"))?;
    documents
        .insert_error_block_as(target, &anchor, &payload, summary, Some(PrincipalId::beat()))
        .map(|_| ())
        .map_err(|e| format!("insert into {target} failed: {e}"))
}

fn worker_write_lost_found_error(
    kernel: &Kernel,
    documents: &SharedBlockStore,
    detail: &str,
) -> Result<ContextId, String> {
    let lost_found = kaijutsu_kernel::drift::ensure_lost_found_context(
        kernel.drift(),
        documents,
        kernel.kernel_db(),
    )
    .map_err(|e| format!("lost+found unavailable: {e}"))?;
    let payload = failure_payload(detail);
    let summary = payload.summary_line();
    let block_id = documents
        .reserve_block_id(lost_found, PrincipalId::beat())
        .map_err(|e| format!("lost+found reserve: {e}"))?;
    let snapshot = kaijutsu_types::BlockSnapshotBuilder::new(block_id, kaijutsu_types::BlockKind::Error)
        .error_payload(payload)
        .content(summary)
        .build();
    let after = documents.last_block_id(lost_found);
    documents
        .insert_from_snapshot_as(lost_found, snapshot, after.as_ref(), Some(PrincipalId::beat()))
        .map_err(|e| format!("lost+found insert: {e}"))?;
    Ok(lost_found)
}

fn worker_surface_gap_error(
    documents: &SharedBlockStore,
    score_context: ContextId,
    track_id: &TrackId,
    detail: &str,
) {
    let payload = kaijutsu_types::ErrorPayload {
        category: kaijutsu_types::ErrorCategory::Kernel,
        severity: kaijutsu_types::ErrorSeverity::Error,
        code: None,
        detail: Some(detail.to_string()),
        span: None,
        source_kind: None,
    };
    let summary = payload.summary_line();
    let res = match documents.last_block_id(score_context) {
        Some(anchor) => documents
            .insert_error_block_as(score_context, &anchor, &payload, summary, Some(PrincipalId::beat()))
            .map(|_| ()),
        None => documents
            .reserve_block_id(score_context, PrincipalId::beat())
            .and_then(|block_id| {
                let snapshot = kaijutsu_types::BlockSnapshotBuilder::new(
                    block_id,
                    kaijutsu_types::BlockKind::Error,
                )
                .error_payload(payload)
                .content(summary)
                .build();
                documents
                    .insert_from_snapshot_as(score_context, snapshot, None, Some(PrincipalId::beat()))
                    .map(|_| ())
            }),
    };
    if let Err(e) = res {
        log::error!(
            "beat-materializer: failed to surface gap Error block on track {} ({score_context}): {e}",
            track_id.as_str()
        );
    }
}

fn spawn_beat_materializer(
    kernel: Arc<Kernel>,
    documents: SharedBlockStore,
) -> (
    std::sync::mpsc::SyncSender<WorkerJob>,
    mpsc::Receiver<WorkerCompletion>,
    Arc<std::sync::atomic::AtomicU64>,
    Option<std::thread::JoinHandle<()>>,
) {
    let (job_tx, job_rx) = std::sync::mpsc::sync_channel::<WorkerJob>(MATERIALIZE_QUEUE_CAPACITY);
    let (done_tx, done_rx) = mpsc::channel::<WorkerCompletion>(MATERIALIZE_QUEUE_CAPACITY);
    let drops = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let handle = match std::thread::Builder::new()
        .name("beat-materializer".into())
        .spawn(move || {
            let derivers = DeriverRegistry::production();
            let cas = kernel.cas().clone();
            while let Ok(job) = job_rx.recv() {
                match job {
                    WorkerJob::Materialize {
                        track_id,
                        track_gen,
                        play_gen,
                        score_context,
                        timeline,
                        snapshots,
                        mut cursor,
                        mut materialize_failures,
                        period,
                        producer_contexts,
                        gap_notice,
                    } => {
                        if let Some(detail) = gap_notice {
                            worker_surface_gap_error(&documents, score_context, &track_id, &detail);
                        }
                        let hw_before = cursor.high_water;
                        let mut poison_skipped: Option<(usize, String)> = None;

                        let (heard_phrases, prepared_cues) = match materialize_snapshots(
                            &snapshots,
                            &cas,
                            &documents,
                            score_context,
                            &mut cursor,
                            &derivers,
                            period,
                        ) {
                            Ok(outcome) => {
                                if let Err(e) = apply_materialize_acks(&timeline, &outcome.acks) {
                                    log::error!(
                                        "beat-materializer: ack failed for track {}: {e}",
                                        track_id.as_str()
                                    );
                                }
                                materialize_failures = 0;
                                (outcome.heard_phrases, outcome.prepared_cues)
                            }
                            Err(batch_err) => {
                                if let Err(e) = apply_materialize_acks(&timeline, &batch_err.outcome.acks) {
                                    log::error!(
                                        "beat-materializer: partial/completed ack failed for track {}: {e}",
                                        track_id.as_str()
                                    );
                                }
                                if cursor.high_water > hw_before {
                                    materialize_failures = 0;
                                    log::error!(
                                        "beat: materialize failed for track {} after crossing {} \
                                         cell(s) this beat; will retry the next cell: {}",
                                        track_id.as_str(),
                                        cursor.high_water - hw_before,
                                        batch_err.error
                                    );
                                } else {
                                    materialize_failures += 1;
                                    log::error!(
                                        "beat: materialize failed for track {} on cell at high_water={} \
                                         (consecutive failure #{materialize_failures} on the same cell): {}",
                                        track_id.as_str(),
                                        cursor.high_water,
                                        batch_err.error
                                    );
                                    if poison_action(materialize_failures) == PoisonAction::SkipPoison {
                                        let skipped_hw = cursor.high_water;
                                        cursor.high_water += 1;
                                        cursor.artifacts_done = 0;
                                        cursor.source_block_id = None;
                                        materialize_failures = 0;
                                        log::error!(
                                            "beat: skipping poison cell at high_water={skipped_hw} for track {} \
                                             after {MATERIALIZE_RETRY_BUDGET} failed attempts — cell \
                                             will NOT be materialized",
                                            track_id.as_str()
                                        );
                                        poison_skipped = Some((skipped_hw, batch_err.error.to_string()));
                                    }
                                }
                                (batch_err.outcome.heard_phrases, batch_err.outcome.prepared_cues)
                            }
                        };

                        if let Some((skipped_hw, err)) = poison_skipped {
                            let played_by = {
                                let mut g = timeline.lock();
                                let p = g.committed_get(skipped_hw).ok().flatten().map(|c| c.played_by);
                                if let Err(e) = g.ack_materialized(
                                    MaterializeAck::Skipped { index: skipped_hw },
                                ) {
                                    log::error!(
                                        "beat-materializer: poison-skip ack failed for track {} at {skipped_hw}: {e}",
                                        track_id.as_str()
                                    );
                                }
                                p
                            };
                            let target = played_by
                                .and_then(|p| worker_producer_ctx_for(&kernel, &producer_contexts, p))
                                .unwrap_or(score_context);
                            let payload = kaijutsu_types::ErrorPayload {
                                category: kaijutsu_types::ErrorCategory::Kernel,
                                severity: kaijutsu_types::ErrorSeverity::Error,
                                code: None,
                                detail: Some(format!(
                                    "a committed phrase could not be materialized after \
                                     {MATERIALIZE_RETRY_BUDGET} attempts and was skipped: {err}"
                                )),
                                span: None,
                                source_kind: None,
                            };
                            let summary = payload.summary_line();
                            match documents.last_block_id(target) {
                                Some(anchor) => {
                                    if let Err(e) = documents.insert_error_block_as(
                                        target,
                                        &anchor,
                                        &payload,
                                        summary,
                                        Some(PrincipalId::beat()),
                                    ) {
                                        log::error!(
                                            "beat: failed to surface poison-skip Error block for {target} \
                                             (skipped cell at high_water={skipped_hw}): {e}"
                                        );
                                    }
                                }
                                None => log::error!(
                                    "beat: poison-skip for {target} at high_water={skipped_hw} found no anchor block"
                                ),
                            }
                        }

                        if done_tx
                            .blocking_send(WorkerCompletion::Materialized {
                                track_id,
                                track_gen,
                                play_gen,
                                timeline,
                                cursor,
                                materialize_failures,
                                heard_phrases,
                                prepared_cues,
                            })
                            .is_err()
                        {
                            log::info!("beat-materializer: completion channel closed, worker exiting");
                            break;
                        }
                    }
                    WorkerJob::RecordGapError { track_id, score_context, detail } => {
                        worker_surface_gap_error(&documents, score_context, &track_id, &detail);
                    }
                    WorkerJob::DrainFailures {
                        track_id,
                        track_gen,
                        score_context,
                        timeline,
                        events,
                        start_water,
                        mut prior_misses,
                        producer_contexts,
                    } => {
                        let mut new_water = start_water;
                        for event in &events {
                            let detail = format!(
                                "a scheduled phrase failed to resolve at beat {} (resolver {}): {}",
                                event.start.get(),
                                event.resolver.as_str(),
                                event.error,
                            );
                            let target = event
                                .source_block
                                .as_ref()
                                .map(|id| id.context_id)
                                .or_else(|| {
                                    worker_producer_ctx_for(&kernel, &producer_contexts, event.played_by)
                                })
                                .or(Some(score_context));
                            let delivered = match target {
                                Some(target) => {
                                    worker_deliver_failure(&documents, target, event.source_block, &detail)
                                }
                                None => Err("no producer or score context to deliver to".to_string()),
                            };
                            if let Err(reason) = delivered {
                                prior_misses += 1;
                                let target_s =
                                    target.map_or_else(|| "no target".to_string(), |t| t.to_string());
                                if prior_misses == 1 {
                                    log::warn!(
                                        "beat: track {} failure feedback for {target_s} is pending ({reason}); \
                                         later failures wait behind it for up to \
                                         {FAILURE_FEEDBACK_PULSE_BUDGET} pulses: {detail}",
                                        track_id.as_str(),
                                    );
                                }
                                if prior_misses < FAILURE_FEEDBACK_PULSE_BUDGET {
                                    break;
                                }
                                let lost = format!(
                                    "failure feedback for {target_s} on track {} was undeliverable for {prior_misses} \
                                     pulses; {detail}; last delivery error: {reason}",
                                    track_id.as_str(),
                                );
                                match worker_write_lost_found_error(&kernel, &documents, &lost) {
                                    Ok(lost_found) => {
                                        log::error!(
                                            "beat: moved undeliverable failure feedback to lost+found \
                                             {lost_found}: {lost}"
                                        );
                                        kaijutsu_telemetry::record_failure_feedback_lost(
                                            track_id.as_str(),
                                        );
                                    }
                                    Err(e) => {
                                        log::error!(
                                            "beat: could not move failure feedback to lost+found, retrying next \
                                             pulse ({e}): {lost}"
                                        );
                                        break;
                                    }
                                }
                            }
                            new_water += 1;
                            prior_misses = 0;
                        }
                        if new_water > start_water
                            && let Err(e) = timeline.lock().ack_failures_through(new_water)
                        {
                            log::error!(
                                "beat-materializer: failure ack failed for track {}: {e}",
                                track_id.as_str()
                            );
                        }
                        if done_tx
                            .blocking_send(WorkerCompletion::Failures {
                                track_id,
                                track_gen,
                                timeline,
                                new_water,
                                misses: prior_misses,
                            })
                            .is_err()
                        {
                            log::info!("beat-materializer: completion channel closed, worker exiting");
                            break;
                        }
                    }
                    WorkerJob::PersistTrack {
                        track_id,
                        persist_gen,
                        current_persist_gen,
                        row,
                        period,
                    } => {
                        // Lock-free fast-path skip if a newer command save/delete already happened.
                        if current_persist_gen.load(std::sync::atomic::Ordering::Acquire)
                            != persist_gen
                        {
                            continue;
                        }
                        if let Some(db) = documents.db() {
                            let guard = db.lock();
                            // Re-check under the DB lock to close any TOCTOU window with a
                            // concurrent synchronous command save or delete.
                            if current_persist_gen.load(std::sync::atomic::Ordering::Acquire)
                                != persist_gen
                            {
                                continue;
                            }
                            if let Err(e) = guard.upsert_track_with_period(&row, period) {
                                log::error!(
                                    "beat-materializer: failed to persist track {}: {e}",
                                    track_id.as_str()
                                );
                            }
                        }
                    }
                    WorkerJob::RotateFallback {
                        track_id,
                        track_gen,
                        context_id,
                        attach_gen,
                        attachment,
                    } => {
                        let performer = match documents.db() {
                            Some(db) => match db.lock().get_context(context_id) {
                                Ok(Some(row)) if row.is_archived() => continue,
                                Ok(row) => row.and_then(|r| r.performer),
                                Err(error) => {
                                    log::error!(
                                        "beat: {context_id} left track '{}' for a page turn that could \
                                         not start; reading it to attach it again failed: {error}",
                                        track_id.as_str()
                                    );
                                    continue;
                                }
                            },
                            None => None,
                        };
                        if done_tx
                            .blocking_send(WorkerCompletion::RotateFallbackReattach {
                                track_id,
                                track_gen,
                                context_id,
                                attach_gen,
                                attachment,
                                performer,
                            })
                            .is_err()
                        {
                            log::info!("beat-materializer: completion channel closed, worker exiting");
                            break;
                        }
                    }
                    WorkerJob::Flush { reply } => {
                        let _ = reply.send(());
                    }
                }
            }
        }) {
        Ok(h) => Some(h),
        Err(e) => {
            log::error!("beat: failed to spawn beat-materializer thread: {e}");
            None
        }
    };
    (job_tx, done_rx, drops, handle)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct HeardEntry {
    tick: i64,
    track: String,
    abc: String,
}

/// Build `$HEARD` JSON (`now - window`..=`now`, oldest-first, `ContentType::Abc` only
/// because materialized score blocks are ephemeral and hydration-silent).
/// TODO: expose as a kaish array/pull query when kaish supports structured vars.
#[cfg(test)]
fn heard_json(blocks: &[BlockSnapshot], now: Tick, window: TickDelta) -> String {
    let since = now - window;
    let mut entries: Vec<(Tick, HeardEntry)> = blocks
        .iter()
        .filter(|b| b.content_type == ContentType::Abc)
        .filter_map(|b| {
            let tick = b.tick?;
            if tick < since || tick > now {
                return None;
            }
            let track = b
                .track
                .as_ref()
                .map(|t| t.as_str().to_string())
                .unwrap_or_default();
            Some((tick, HeardEntry { tick: tick.get(), track, abc: b.content.clone() }))
        })
        .collect();
    // Oldest→newest so the player reads its line in playing order. `Tick` is
    // `Ord`; ties (shared-coordinate doctrine) keep block-log order via the
    // stable sort.
    entries.sort_by_key(|(t, _)| *t);
    let list: Vec<HeardEntry> = entries.into_iter().map(|(_, e)| e).collect();
    serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string())
}

/// What one wake produced: which contexts beat, and which crossed an OODA
/// boundary (so should fire the `tick` verb). Split out so the cadence logic is
/// observable in tests without a live dispatcher.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BeatOutcome {
    pub fired: Vec<ContextId>,
    pub ooda_due: Vec<ContextId>,
    /// Contexts that crossed a phrase boundary this wake (`beat_count %
    /// beats_per_phrase == 0`). The observable seam for cue traps / quantized
    /// flush / standing per-phrase cells; independent of the OODA arm — a phrase
    /// boundary is a position in musical time, not a turn-firing decision.
    pub phrase_due: Vec<ContextId>,
    /// Contexts that hit a rotate horizon this wake. The scheduler has ALREADY
    /// detached each one synchronously (so no further tick can fire for it); the
    /// run loop fires the `rotate` rc lifecycle for them. A rotating context
    /// appears here and NOT in `ooda_due`/`phrase_due` (it retired this beat),
    /// with the track whose horizon it hit.
    pub rotate_due: Vec<(TrackId, ContextId)>,
}

/// The coalescing beat scheduler / transport. Holds the kernel (timelines +
/// CAS), the block store (materialization), and an optional kj dispatcher (to
/// fire the `tick` verb). The dispatcher is optional so the core is unit-testable
/// without a full server.
pub struct BeatScheduler {
    kernel: Arc<Kernel>,
    documents: SharedBlockStore,
    dispatcher: Option<Arc<KjDispatcher>>,
    /// One wakeup entry per playing track.
    heap: BinaryHeap<Reverse<(Instant, TrackId, u64)>>,
    tracks: HashMap<TrackId, TrackState>,
    /// 1:1 reverse index context -> track.
    context_track: HashMap<ContextId, TrackId>,
    /// Next monotonic `track_gen` assigned to newly armed tracks.
    next_track_gen: u64,
    /// Per-context explicit attach/detach generation (bumped on explicit `attach`
    /// and `detach` so an explicit detach invalidates any in-flight rotate fallback).
    context_attach_gen: HashMap<ContextId, u64>,
    /// Bounded retry queue for `WorkerJob::RotateFallback` when `materializer_tx`
    /// hits `Full`, so rotating contexts are never permanently stranded.
    pending_rotate_fallbacks: std::collections::VecDeque<(TrackId, u64, ContextId, u64, Attachment)>,
    /// Bounded queue to the dedicated `"beat-materializer"` thread (`None` after shutdown).
    materializer_tx: Option<std::sync::mpsc::SyncSender<WorkerJob>>,
    /// Bounded completion channel drained non-blockingly on `"beat-scheduler"`.
    materializer_rx: mpsc::Receiver<WorkerCompletion>,
    /// Join handle for `"beat-materializer"`, joined cleanly on [`Self::run`] exit.
    materializer_handle: Option<std::thread::JoinHandle<()>>,
    /// Count of jobs shed when the bounded materializer queue filled.
    materializer_drops: Arc<std::sync::atomic::AtomicU64>,
    /// Last `kernel.beat_backpressure_drops()` value forwarded to `kaijutsu_telemetry`.
    last_reported_ingress_drops: u64,
    /// What each context held when it last left a track, until it attaches
    /// there again. An attach never rewinds `KJ_PULSE`, and a page turn that
    /// cannot run puts its context back with the attachment it left with.
    departed: HashMap<(TrackId, ContextId), Attachment>,
    /// The first write that failed since the last command began.
    /// [`Self::apply_command`] reports it to the command's caller; a beat path
    /// has no caller and leaves the log as the report.
    unsaved: Option<String>,
}

impl BeatScheduler {
    pub fn new(kernel: Arc<Kernel>, documents: SharedBlockStore) -> Self {
        let (materializer_tx, materializer_rx, materializer_drops, materializer_handle) =
            spawn_beat_materializer(kernel.clone(), documents.clone());
        Self {
            kernel,
            documents,
            dispatcher: None,
            heap: BinaryHeap::new(),
            tracks: HashMap::new(),
            context_track: HashMap::new(),
            next_track_gen: 1,
            context_attach_gen: HashMap::new(),
            pending_rotate_fallbacks: std::collections::VecDeque::new(),
            materializer_tx: Some(materializer_tx),
            materializer_rx,
            materializer_handle,
            materializer_drops,
            last_reported_ingress_drops: 0,
            departed: HashMap::new(),
            unsaved: None,
        }
    }

    fn record_materializer_drop(&self, track_id: &TrackId) {
        self.materializer_drops.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        kaijutsu_telemetry::record_beat_materializer_drop(track_id.as_str());
    }

    fn sync_ingress_drop_metrics(&mut self) {
        let current = self.kernel.beat_backpressure_drops();
        let delta = current.saturating_sub(self.last_reported_ingress_drops);
        if delta > 0 {
            self.last_reported_ingress_drops = current;
            kaijutsu_telemetry::record_beat_ingress_drops(delta);
        }
    }

    fn bump_attach_gen(&mut self, ctx: ContextId) -> u64 {
        let entry = self.context_attach_gen.entry(ctx).or_insert(0);
        *entry += 1;
        *entry
    }

    fn current_attach_gen(&self, ctx: ContextId) -> u64 {
        self.context_attach_gen.get(&ctx).copied().unwrap_or(0)
    }

    /// Resolve a context's track via the reverse index.
    fn track_of(&self, ctx: ContextId) -> Option<TrackId> {
        self.context_track.get(&ctx).cloned()
    }

    /// Mint or recover the track's non-producer score context (`existing = Some` on restart).
    fn ensure_score_context(
        &self,
        track_id: &TrackId,
        existing: Option<ContextId>,
    ) -> Result<ContextId, String> {
        if let Some(ctx) = existing {
            return Ok(ctx);
        }
        let score_ctx = ContextId::new();
        // `-`, not `:` — colons are reserved for tag:prefix label syntax.
        let label = format!("score-{}", track_id.as_str());
        let system = PrincipalId::system();
        if let Some(db) = self.documents.db() {
            let db = db.lock();
            let ws = db.get_or_create_default_workspace(system).map_err(|e| {
                format!("beat: score context workspace for {}: {e}", track_id.as_str())
            })?;
            // The score answers to the console of the only live root.
            let supervisor = db.default_console_for(None).map_err(|e| {
                format!("beat: score context for {} has no supervisor: {e}", track_id.as_str())
            })?;
            let row = ContextRow {
                context_id: score_ctx,
                label: Some(label.clone()),
                system_prompt: None,
                context_state: ContextState::Live,
                created_at: now_millis() as i64,
                created_by: system,
                forked_from: None,
                fork_kind: None,
                archived_at: None,
                concluded_at: None,
                last_activity_at: None,
                promoted_at: None,
                pinned_slot: None,
                demoted_at: None,
                paused_at: None,
                workspace_id: None,
                preset_id: None,
                origin_host: None,
                performer: None, supervisor_ctx: Some(supervisor), persona: None, board_id: None,
            };
            db.insert_placed_context(&row, ws).map_err(|e| {
                format!("beat: creating score context for {}: {e}", track_id.as_str())
            })?;
        }
        self.documents
            .create_document(score_ctx, DocKind::Conversation, None)
            .map_err(|e| {
                format!("beat: score context document for {}: {e}", track_id.as_str())
            })?;
        self.kernel
            .drift()
            .write()
            .register(score_ctx, Some(label.as_str()), None, system)
            .map_err(|e| {
                format!("beat: registering score context for {}: {e}", track_id.as_str())
            })?;
        Ok(score_ctx)
    }

    /// Rebuild committed `ContentType::Abc` cells from the score context for `UseLastGood`
    /// rehydration on restart and seed the bounded 8-phrase `$HEARD` ring.
    fn reconstruct_score_cells(&self, score_ctx: ContextId, track_id: &TrackId) -> (Vec<Cell>, HeardRing) {
        let blocks = match self.documents.block_snapshots(score_ctx) {
            Ok(blocks) => blocks,
            Err(e) => {
                log::error!(
                    "beat: track {} starts with no committed phrases: reading its score context {score_ctx} failed: {e}",
                    track_id.as_str()
                );
                return (Vec::new(), HeardRing::new());
            }
        };
        let mut cells = Vec::new();
        let mut heard = HeardRing::new();
        for b in blocks {
            if b.content_type != ContentType::Abc {
                continue;
            }
            let Some(tick) = b.tick else { continue };
            let track = b.track.clone().unwrap_or_else(|| track_id.clone());
            heard.push(HeardEntry {
                tick: tick.get(),
                track: track.as_str().to_string(),
                abc: b.content.clone(),
            });
            cells.push(Cell::concrete_on(
                Span::instant(tick),
                ContentRef::of(b.content.as_bytes(), ABC_MIME),
                track,
                b.id.principal_id,
            ));
        }
        (cells, heard)
    }

    /// A track's current playhead, if the track has a live clock domain. Used by
    /// tests to observe musical position.
    #[cfg(test)]
    fn track_playhead(&self, track_id: &TrackId) -> Option<Tick> {
        self.tracks.get(track_id).map(|t| t.playhead)
    }

    /// A track's score context (where the materialized score lands). Test-only
    /// observer for the Stage-2 re-point.
    #[cfg(test)]
    fn score_context(&self, track_id: &TrackId) -> ContextId {
        self.tracks.get(track_id).expect("track exists").score_context
    }

    /// Attach the kj dispatcher so OODA boundaries fire the `tick` rc verb.
    pub fn with_dispatcher(mut self, dispatcher: Arc<KjDispatcher>) -> Self {
        self.dispatcher = Some(dispatcher);
        self
    }

    /// Attach a context to `track_id` (creating the track stopped if new).
    ///
    /// - New track playhead seeds from `max(persisted track row, attaching context's max_tick)`
    ///   and recovers period/clock_kind from `tracks` when present.
    /// - Contexts are 1:1 with tracks (attaching to another track moves it) and at most one
    ///   live context per performer may attach to a given track.
    pub fn attach(
        &mut self,
        track_id: TrackId,
        context_id: ContextId,
        attachment: Attachment,
        policy: BeatPolicy,
    ) -> Result<(), String> {
        let performer = self.refuse_a_second_context_of_one_performer(&track_id, context_id)?;
        // Both seeds use this tick. Read it before creating the track so a
        // failed read leaves no unattached track.
        let ctx_from_log = self
            .documents
            .max_tick(context_id)
            .map_err(|e| format!("beat: attach {context_id}: reading max committed tick: {e}"))?
            .unwrap_or(Tick::ZERO);
        if !self.tracks.contains_key(&track_id) {
            let persisted = match self.documents.db() {
                Some(db) => db.lock().get_track(track_id.as_str()).map_err(|e| {
                    format!(
                        "beat: attach to {}: reading persisted track: {e}",
                        track_id.as_str()
                    )
                })?,
                None => None,
            };
            let persisted_playhead = persisted.as_ref().and_then(|t| t.playhead_tick);
            let persisted_score = persisted.as_ref().and_then(|t| t.score_context_id);
            let seed = ctx_from_log.max(persisted_playhead.map(Tick::new).unwrap_or(Tick::ZERO));
            // Recover persisted clock/tempo on restart; `policy` only seeds a brand-new track.
            let persisted_period = match self.documents.db() {
                Some(db) => db.lock().track_period(track_id.as_str()).map_err(|e| {
                    format!("beat: attach to {}: reading persisted tempo: {e}", track_id.as_str())
                })?,
                None => None,
            };
            let active_policy = match persisted.as_ref().zip(persisted_period) {
                Some((t, period)) => BeatPolicy { period, beats_per_phrase: t.beats_per_phrase },
                None => policy,
            };
            let active_clock = match persisted.as_ref() {
                Some(t) => ClockSourceKind::from_persisted(&t.clock_kind, active_policy.period)?,
                None => ClockSourceKind::system(active_policy.period),
            };
            let score_context = self.ensure_score_context(&track_id, persisted_score)?;
            let tl = self.kernel.arm_track_timeline(track_id.clone(), active_policy.clock(), seed);
            // Rehydrate committed ABC cells for `UseLastGood`; cursor starts past them.
            let (restored, heard) = self.reconstruct_score_cells(score_context, &track_id);
            let restored_n = restored.len();
            tl.lock().rehydrate_committed(restored);
            let track_gen = self.next_track_gen;
            self.next_track_gen += 1;
            self.tracks.insert(
                track_id.clone(),
                TrackState {
                    clock: active_clock,
                    beats_per_phrase: active_policy.beats_per_phrase,
                    playing: false,
                    generation: 0,
                    track_gen,
                    play_gen: 0,
                    persist_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                    playhead: seed,
                    beat_count: 0,
                    last_epoch_ns: 0,
                    score_context,
                    cursor: MaterializeCursor { high_water: restored_n, ..Default::default() },
                    materializing: false,
                    materialize_failures: 0,
                    failure_water: 0,
                    failure_draining: false,
                    failure_misses: 0,
                    heard,
                    heard_water: restored_n,
                    render_cue_ring: RenderCueRing::new(RENDER_CUE_RING_CAPACITY),
                    attached: HashMap::new(),
                    last_fire_scheduled: Instant::now(),
                },
            );
        }
        // Pull track playhead forward if a joining context's committed log is ahead.
        let track_playhead = self.tracks[&track_id].playhead;
        if ctx_from_log > track_playhead {
            if let Some(t) = self.tracks.get_mut(&track_id) {
                t.playhead = ctx_from_log;
            }
            if let Some(tl) = self.kernel.track_timeline(&track_id) {
                let mut g = tl.lock();
                if ctx_from_log > g.playhead() {
                    g.advance_to(ctx_from_log);
                }
            }
        }
        // Enforce one track per context (the `context_track` reverse index is 1:1),
        // after every fallible step above, so a failed attach leaves the old binding.
        // If this context is already attached to a DIFFERENT track, MOVE it: detach
        // from the old track (live) and delete that stale persisted attachment row —
        // otherwise the reverse index, the `KJ_*` env injection, and a restart
        // re-attach would all see the context on two lanes (one track's beat firing
        // with another's facts; `beat_attach_payload` erroring on the ambiguous
        // `many` case). Rotation is unaffected: a forked child isn't in the index yet,
        // so this never fires for it.
        if let Some(old) = self.track_of(context_id)
            && old != track_id
        {
            self.detach(&old, context_id);
            if let Some(db) = self.documents.db() {
                let deleted = db.lock().delete_attachment(old.as_str(), context_id);
                if let Err(e) = deleted {
                    self.note_unsaved(format!(
                        "beat: failed to delete the attachment {} / {context_id} the context moved from: {e}",
                        old.as_str()
                    ));
                }
            }
        }
        // Register/update the binding (re-attach refreshes the announced attachment).
        // The pulse only advances: a context that left this track, or that the
        // track still holds, keeps the highest pulse it has had.
        let departed_pulse = self.departed.remove(&(track_id.clone(), context_id)).map_or(0, |left| left.pulse);
        let track = self.tracks.get_mut(&track_id).expect("track exists");
        track
            .attached
            .entry(context_id)
            .and_modify(|ac| {
                let pulse = ac.attachment.pulse.max(attachment.pulse);
                ac.attachment = Attachment { pulse, ..attachment };
                ac.performer = performer;
            })
            .or_insert_with(|| {
                AttachedContext::new(
                    Attachment { pulse: attachment.pulse.max(departed_pulse), ..attachment },
                    performer,
                )
            });
        self.context_track.insert(context_id, track_id.clone());
        self.bump_attach_gen(context_id);
        self.persist_track(&track_id);
        self.persist_attachment(&track_id, context_id);

        Ok(())
    }

    /// Refuse if another live (non-archived) context with the same performer is already
    /// attached to `track_id` (work, cost, and last-good are keyed by performer).
    /// Returns the attaching context's cached performer `PrincipalId` so `transport_env`
    /// never locks `KernelDb` on the tick path.
    fn refuse_a_second_context_of_one_performer(
        &self,
        track_id: &TrackId,
        context_id: ContextId,
    ) -> Result<Option<PrincipalId>, String> {
        let db = self.kernel.kernel_db().lock();
        let read = |context: ContextId| {
            db.get_context(context)
                .map_err(|e| format!("beat: attach to {}: reading context {context}: {e}", track_id.as_str()))
        };
        let Some(performer) = read(context_id)?.and_then(|row| row.performer) else {
            return Ok(None);
        };
        let Some(track) = self.tracks.get(track_id) else {
            return Ok(Some(performer));
        };
        for &other in track.attached.keys().filter(|&&other| other != context_id) {
            let Some(row) = read(other)? else { continue };
            if row.performer == Some(performer) && !row.is_archived() {
                let name = db.get_character(performer).ok().flatten()
                    .map_or_else(|| performer.to_string(), |sheet| sheet.name);
                return Err(format!(
                    "context {} was not attached to track '{}': context {} of the same character ({name}) \
                     is already attached there, and one character's work, cost and last good phrase on a \
                     track are shared, so one context's open work would make the other skip its tick. \
                     Use a different character for each chair (`kj character create drummer --model \
                     <backend>/<model> --rc musician`), or detach {} first",
                    context_id.short(), track_id.as_str(), other.short(), other.short()
                ));
            }
        }
        Ok(Some(performer))
    }

    /// Log a failed write and keep it for the command that caused it.
    fn note_unsaved(&mut self, message: String) {
        log::error!("{message}");
        self.unsaved.get_or_insert(message);
    }

    /// Build the durable `PersistedTrack` snapshot and period for `track_id`
    /// purely from in-memory state (no `KernelDb` lock).
    fn persisted_track_snapshot(&self, track_id: &TrackId) -> Option<(PersistedTrack, Duration)> {
        let track = self.tracks.get(track_id)?;
        let period = track.clock.period();
        let row = PersistedTrack {
            track_id: track_id.as_str().to_string(),
            period_ms: period.as_millis() as u64,
            beats_per_phrase: track.beats_per_phrase,
            playhead_tick: Some(track.playhead.get()),
            playing: track.playing,
            score_context_id: Some(track.score_context),
            clock_kind: track.clock.kind_str().to_string(),
        };
        Some((row, period))
    }

    /// Mirror a track's clock state into the `tracks` row synchronously (command paths).
    /// Bumps `persist_gen` first so any queued off-thread `PersistTrack` skips stale writes.
    fn persist_track(&mut self, track_id: &TrackId) {
        if let Some(track) = self.tracks.get(track_id) {
            track.persist_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        let Some((row, period)) = self.persisted_track_snapshot(track_id) else {
            return; // unknown track: nothing to mirror
        };
        let Some(db) = self.documents.db() else {
            return; // db-less store (embedded/test): nothing to persist to.
        };
        let saved = db.lock().upsert_track_with_period(&row, period);
        if let Err(e) = saved {
            self.note_unsaved(format!("beat: failed to persist track {}: {e}", track_id.as_str()));
        }
    }

    /// Offload track persistence to `"beat-materializer"` so the tick path never
    /// acquires `KernelDb`. Tagged with a monotonic `persist_gen` so any later
    /// synchronous command save or delete causes the worker to skip this write.
    fn queue_persist_track(&self, track_id: &TrackId) {
        if self.documents.db().is_none() {
            return;
        }
        let Some((persist_gen, current_persist_gen)) = self.tracks.get(track_id).map(|t| {
            let next = t.persist_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
            (next, t.persist_gen.clone())
        }) else {
            return;
        };
        let Some((row, period)) = self.persisted_track_snapshot(track_id) else {
            return;
        };
        let job = WorkerJob::PersistTrack {
            track_id: track_id.clone(),
            persist_gen,
            current_persist_gen,
            row,
            period,
        };
        match self.materializer_tx.as_ref().map(|tx| tx.try_send(job)) {
            Some(Ok(())) => {}
            Some(Err(std::sync::mpsc::TrySendError::Full(_))) => {
                self.record_materializer_drop(track_id);
                log::warn!(
                    "beat: materializer queue full ({MATERIALIZE_QUEUE_CAPACITY}); \
                     dropping async persist_track for {}",
                    track_id.as_str()
                );
            }
            Some(Err(std::sync::mpsc::TrySendError::Disconnected(_))) | None => {
                log::error!("beat: beat-materializer worker disconnected during persist_track");
            }
        }
    }

    /// Mirror one context's binding into the `attachments` row — the durable copy a
    /// fork or rotation successor inherits and a restart re-announces. db-less = no-op.
    fn persist_attachment(&mut self, track_id: &TrackId, context_id: ContextId) {
        let Some(track) = self.tracks.get(track_id) else {
            return;
        };
        let Some(ac) = track.attached.get(&context_id) else {
            return; // not attached: nothing to mirror
        };
        let Some(db) = self.documents.db() else {
            return;
        };
        let row = PersistedAttachment {
            track_id: track_id.as_str().to_string(),
            context_id,
            wakeup_every: ac.attachment.wakeup.every,
            rotate_every_phrases: ac.attachment.rotate.map(|c| c.every),
            ooda_armed: ac.attachment.ooda_armed,
        };
        let saved = db.lock().upsert_attachment(&row);
        if let Err(e) = saved {
            self.note_unsaved(format!(
                "beat: failed to persist attachment {} / {context_id}: {e}",
                track_id.as_str()
            ));
        }
    }

    /// Start or resume a track's clock (`generation` bump invalidates stale heap entries).
    pub fn play(&mut self, track_id: &TrackId, now: Instant) {
        let Some(track) = self.tracks.get_mut(track_id) else {
            log::warn!("beat: play on unknown track {} ignored", track_id.as_str());
            return;
        };
        if track.playing {
            // A retry after a failed save must not report success unsaved.
            self.persist_track(track_id);
            return;
        }
        track.playing = true;
        track.generation += 1;
        track.play_gen += 1;
        let generation = track.generation;
        // Ask the clock for `next_fire` (`ModeledClock` phase-locks onto the master beat;
        // `from = max(last, now)` ensures resume starts from `now` without catch-up).
        let last = track.last_fire_scheduled;
        let next = track.clock.next_fire(last, now);
        self.heap.push(Reverse((next, track_id.clone(), generation)));
        self.persist_track(track_id);
    }

    /// Publish a contentless `RENDER_FLUSH_MIME` cue to drop buffered speculation-lead
    /// events and silence sounding notes on pause/stop.
    fn publish_render_flush(&self, context_id: ContextId) {
        let cue = kaijutsu_audio::RenderCue {
            mime: kaijutsu_audio::RENDER_FLUSH_MIME.to_string(),
            payload: kaijutsu_audio::CuePayload::Inline(Vec::new()),
            lead: Duration::ZERO,
            // Dispatch on receipt; no track/beat association.
            epoch_ns: 0,
            onset_beat: None,
        };
        self.kernel
            .block_flows()
            .publish(BlockFlow::RenderCue { context_id, cue });
    }

    /// Freeze the track's clock and flush buffered cues; preserves rotate/OODA state.
    fn hold(&mut self, track_id: &TrackId) {
        let mut flush_ctx = None;
        if let Some(track) = self.tracks.get_mut(track_id) {
            track.playing = false;
            track.play_gen += 1;
            let _ = track.render_cue_ring.drain_all();
            flush_ctx = Some(track.score_context);
        }
        if let Some(ctx) = flush_ctx {
            self.publish_render_flush(ctx);
        }
        self.persist_track(track_id);
    }

    /// `kj transport pause` — see [`Self::hold`].
    pub fn pause(&mut self, track_id: &TrackId) {
        self.hold(track_id);
    }

    /// `kj transport stop` — see [`Self::hold`].
    pub fn stop(&mut self, track_id: &TrackId) {
        self.hold(track_id);
    }

    /// Set a track's beat period and re-slave its armed `Timeline`'s `TickClock`.
    pub fn set_tempo(&mut self, track_id: &TrackId, period: Duration) {
        let new_tick_clock = self.tracks.get_mut(track_id).map(|track| {
            track.clock.set_period(period);
            track.phrasing().clock()
        });
        if let Some(tick_clock) = new_tick_clock {
            match self.kernel.track_timeline(track_id) {
                Some(tl) => tl.lock().set_clock(tick_clock),
                None => log::warn!(
                    "beat: set_tempo on {} updated the firing clock but found no armed \
                     timeline to re-slave; speculation lead may be stale",
                    track_id.as_str()
                ),
            }
        }
        self.persist_track(track_id);
    }

    /// Switch the track's beat driver, carrying over the current period.
    pub fn set_clock(&mut self, track_id: &TrackId, kind: ClockKind) {
        if let Some(track) = self.tracks.get_mut(track_id) {
            let period = track.clock.period();
            let already = matches!(
                (&track.clock, kind),
                (ClockSourceKind::System(_), ClockKind::System)
                    | (ClockSourceKind::Modeled(_), ClockKind::Modeled)
            );
            if !already {
                track.clock = match kind {
                    ClockKind::System => ClockSourceKind::system(period),
                    ClockKind::Modeled => ClockSourceKind::modeled(period),
                };
                log::info!(
                    "beat: track {} clock → {}",
                    track_id.as_str(),
                    track.clock.kind_str()
                );
            }
        }
        self.persist_track(track_id);
    }

    /// Apply an observer clock reference to the sender's track (drops stale >5s stamps).
    fn apply_clock_estimate(
        &mut self,
        context_id: ContextId,
        beat: f64,
        tempo_bps: f64,
        epoch_ns: u64,
        source: &str,
    ) {
        let Some(track_id) = self
            .tracks
            .iter()
            .find(|(_, t)| t.attached.contains_key(&context_id))
            .map(|(id, _)| id.clone())
        else {
            log::debug!("beat: clock estimate from unattached {context_id} ({source}); dropped");
            return;
        };
        if !(beat.is_finite() && (0.0..=crate::clock::ModeledClock::MAX_ESTIMATE_BEAT).contains(&beat))
            || !(tempo_bps.is_finite() && tempo_bps > 0.0 && tempo_bps <= crate::clock::ModeledClock::MAX_ESTIMATE_TEMPO_BPS)
        {
            log::warn!(
                "beat: clock estimate from {source} has invalid beat={beat} or tempo_bps={tempo_bps}; dropped"
            );
            return;
        }
        // Re-anchor the observer's wallclock stamp at receipt into the local
        // Instant domain (the RenderCue receipt+lead move, run backwards; a
        // cross-node wallclock offset lands here — the recorded NTP caveat).
        let now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        if epoch_ns > now_ns.saturating_add(5_000_000_000) {
            log::warn!(
                "beat: clock estimate from {source} is {} ms in the future; dropped",
                epoch_ns.saturating_sub(now_ns) / 1_000_000
            );
            return;
        }
        let age_ns = now_ns.saturating_sub(epoch_ns);
        if age_ns > 5_000_000_000 {
            log::warn!(
                "beat: clock estimate from {source} is {} ms stale; dropped",
                age_ns / 1_000_000
            );
            return;
        }
        let at = Instant::now() - Duration::from_nanos(age_ns);

        let Some(track) = self.tracks.get_mut(&track_id) else {
            return;
        };
        match &mut track.clock {
            ClockSourceKind::Modeled(m) => {
                m.apply_estimate(beat, tempo_bps, at);
                // Re-slave the speculation TickClock to the slewed period
                // (the set_tempo pattern; cheap per ~2 Hz reference).
                let tick_clock = track.phrasing().clock();
                match self.kernel.track_timeline(&track_id) {
                    Some(tl) => tl.lock().set_clock(tick_clock),
                    None => log::warn!(
                        "beat: clock estimate updated track {} but found no armed \
                         timeline to re-slave; speculation lead may be stale",
                        track_id.as_str()
                    ),
                }
            }
            ClockSourceKind::System(_) => {
                log::debug!(
                    "beat: clock estimate from {source} at system-clock track {}; \
                     ignored (not slaved)",
                    track_id.as_str()
                );
            }
        }
    }

    /// Arm or disarm one attached context's OODA loop, without touching the clock.
    pub fn set_ooda(&mut self, track_id: &TrackId, context_id: ContextId, armed: bool) {
        if let Some(track) = self.tracks.get_mut(track_id)
            && let Some(ac) = track.attached.get_mut(&context_id)
        {
            ac.attachment.ooda_armed = armed;
        }
        self.persist_attachment(track_id, context_id);
    }

    /// Set (or clear) an attached context's rotate cadence in phrases (`0` -> `None`).
    pub fn set_rotate(
        &mut self,
        track_id: &TrackId,
        context_id: ContextId,
        every: Option<Cadence>,
    ) {
        if let Some(track) = self.tracks.get_mut(track_id)
            && let Some(ac) = track.attached.get_mut(&context_id)
        {
            ac.attachment.rotate = every.filter(|c| c.every > 0);
        }
        self.persist_attachment(track_id, context_id);
    }

    /// Unbind `context_id` from `track_id` in memory only, without touching `KernelDb`.
    fn detach_in_memory(&mut self, track_id: &TrackId, context_id: ContextId) {
        if let Some(left) = self
            .tracks
            .get_mut(track_id)
            .and_then(|track| track.attached.remove(&context_id))
        {
            self.departed.insert((track_id.clone(), context_id), left.attachment);
        }
        let other = self
            .tracks
            .iter()
            .find_map(|(tid, t)| (tid != track_id && t.attached.contains_key(&context_id)).then(|| tid.clone()));
        match other {
            Some(survivor) => {
                self.context_track.insert(context_id, survivor);
            }
            None => {
                self.context_track.remove(&context_id);
            }
        }
    }

    /// Unbind a context from a track in memory only and persist the track playhead.
    ///
    /// Keeps the persisted `attachments` row so rotation successors inherit it on
    /// `insert_forked_context`, and keeps the track timeline alive. Only `delete`
    /// removes persisted rows and disarms the track.
    pub fn detach(&mut self, track_id: &TrackId, context_id: ContextId) {
        self.bump_attach_gen(context_id);
        self.detach_in_memory(track_id, context_id);
        // Persist playhead on detach so a rotation gap crash doesn't re-seed stale.
        self.persist_track(track_id);
    }

    /// Tombstone-delete a track (leaves the score context intact as durable history).
    ///
    /// Persists the attachment purges and tombstone before tearing down in-memory
    /// state so a DB failure leaves the track listed and retryable.
    pub fn delete(&mut self, track_id: &TrackId) -> BeatAck {
        if !self.tracks.contains_key(track_id) {
            return self.delete_cold(track_id);
        }
        self.stop(track_id);
        // Collect first so `detach` can mutate `self.tracks` / `self.context_track`.
        let attached: Vec<ContextId> = self
            .tracks
            .get(track_id)
            .map(|t| t.attached.keys().copied().collect())
            .unwrap_or_default();
        for ctx in attached {
            self.detach(track_id, ctx);
            if let Some(db) = self.documents.db()
                && let Err(e) = db.lock().delete_attachment(track_id.as_str(), ctx)
            {
                return Err(format!(
                    "beat: failed to delete persisted attachment for {ctx} on track '{}': {e} \
                     — track left stopped + detached; retry the delete (or recover via sqlite)",
                    track_id.as_str()
                ));
            }
        }
        self.departed.retain(|(track, _), _| track != track_id);
        // Sweep persisted attachment rows the in-memory walk above can't see:
        // a context that plain-`detach`ed earlier left its row behind ON
        // PURPOSE (rotation's fork-inheritance) and is no longer in
        // `attached`, so the loop never touches it — and `tombstone_track`'s
        // dangling-row guard would then refuse forever, wedging the verb (a
        // manual detach-then-delete is a natural flow; found by the verb's
        // 4th live use). Same query-and-purge the cold path already does.
        if let Some(db) = self.documents.db() {
            let db = db.lock();
            let leftovers = db.list_attachments_for_track(track_id.as_str()).map_err(|e| {
                format!(
                    "beat: failed to list persisted attachments for track '{}': {e} — track \
                     left stopped + detached; retry the delete (or recover via sqlite)",
                    track_id.as_str()
                )
            })?;
            for a in &leftovers {
                db.delete_attachment(track_id.as_str(), a.context_id).map_err(|e| {
                    format!(
                        "beat: failed to delete persisted attachment for {} on track '{}': {e} \
                         — track left stopped + detached; retry the delete (or recover via \
                         sqlite)",
                        a.context_id,
                        track_id.as_str()
                    )
                })?;
            }
        }
        // Invalidate any queued async `PersistTrack` jobs before tombstoning in DB.
        if let Some(track) = self.tracks.get_mut(track_id) {
            track.persist_gen.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            track.play_gen += 1;
        }
        // Tombstone in DB before removing in-memory state.
        let tombstone = match self.documents.db() {
            None => None,
            Some(db) => match db.lock().tombstone_track(track_id.as_str()) {
                Ok(name) => Some(name),
                Err(e) => {
                    return Err(format!(
                        "beat: failed to tombstone track '{}': {e} — track left stopped + \
                         detached; retry the delete (or recover via sqlite)",
                        track_id.as_str()
                    ));
                }
            },
        };
        self.kernel.disarm_track_timeline(track_id);
        self.tracks.remove(track_id);
        Ok(tombstone)
    }

    /// Tombstone a persisted track that has no live `TrackState` (after restart).
    fn delete_cold(&mut self, track_id: &TrackId) -> BeatAck {
        let Some(db) = self.documents.db() else {
            return Err(format!(
                "track '{}' has no clock — nothing to delete",
                track_id.as_str()
            ));
        };
        let mut db = db.lock();
        let row = db
            .get_track(track_id.as_str())
            .map_err(|e| format!("beat: failed to read track '{}': {e}", track_id.as_str()))?;
        if row.is_none() {
            return Err(format!(
                "track '{}' has no clock and no persisted row — nothing to delete",
                track_id.as_str()
            ));
        }
        let attachments = db.list_attachments_for_track(track_id.as_str()).map_err(|e| {
            format!(
                "beat: failed to list persisted attachments for track '{}': {e}",
                track_id.as_str()
            )
        })?;
        for a in &attachments {
            db.delete_attachment(track_id.as_str(), a.context_id).map_err(|e| {
                format!(
                    "beat: failed to delete persisted attachment for {} on track '{}': {e} \
                     — retry the delete (or recover via sqlite)",
                    a.context_id,
                    track_id.as_str()
                )
            })?;
        }
        match db.tombstone_track(track_id.as_str()) {
            Ok(name) => Ok(Some(name)),
            Err(e) => Err(format!(
                "beat: failed to tombstone track '{}': {e} — retry the delete (or recover \
                 via sqlite)",
                track_id.as_str()
            )),
        }
    }

    /// The next wake instant, if any context is scheduled.
    pub fn next_wake(&self) -> Option<Instant> {
        self.heap.peek().map(|Reverse((t, _, _))| *t)
    }

    /// Process every track due at or before `now` and re-arm its next beat.
    pub fn fire_due(&mut self, now: Instant) -> BeatOutcome {
        self.drain_materializer_completions();
        self.retry_pending_rotate_fallbacks();
        let mut outcome = BeatOutcome::default();
        while let Some(Reverse((t, track_id, generation))) = self.heap.peek().cloned() {
            if t > now {
                break;
            }
            self.heap.pop();
            let Some((playing, period, cur_gen)) = self
                .tracks
                .get(&track_id)
                .map(|tr| (tr.playing, tr.clock.period(), tr.generation))
            else {
                continue;
            };
            if !playing {
                continue;
            }
            if generation != cur_gen {
                continue;
            }
            // Re-seed at `now` if late beyond `GRID_RESEED_AFTER_PERIODS` instead of
            // bursting to catch up (`docs/time.md`).
            let late = now.saturating_duration_since(t);
            let scheduled = if late > period * GRID_RESEED_AFTER_PERIODS {
                log::warn!(
                    "beat: track '{}' woke {:?} late (> {GRID_RESEED_AFTER_PERIODS} periods of \
                     {:?}) — re-seeding its grid at the actual wakeup instead of catching up",
                    track_id.as_str(),
                    late,
                    period,
                );
                kaijutsu_telemetry::record_grid_reseed(track_id.as_str());
                now
            } else {
                t
            };
            // Latch scheduled instant before processing so render cues stay jitter-free.
            if let Some(tr) = self.tracks.get_mut(&track_id) {
                tr.last_fire_scheduled = scheduled;
            }
            self.process_track(&track_id, &mut outcome, now);
            // Re-arm off `scheduled` via `clock.next_fire` (`ModeledClock` phase-locks).
            if let Some(tr) = self.tracks.get_mut(&track_id) {
                let next = tr.clock.next_fire(scheduled, scheduled);
                self.heap.push(Reverse((next, track_id, cur_gen)));
            }
        }
        outcome
    }

    /// Advance `track_id` one beat, materialize committed score cells, and evaluate
    /// attached context cadences (detaching rotating contexts after the loop).
    fn process_track(&mut self, track_id: &TrackId, outcome: &mut BeatOutcome, now: Instant) {
        // Back-date SystemTime to the scheduled beat instant so every context sees
        // the same deterministic `KJ_EPOCH_NS`.
        let wall_now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let scheduled_lateness = self
            .tracks
            .get(track_id)
            .map(|tr| now.saturating_duration_since(tr.last_fire_scheduled))
            .unwrap_or_default();
        let epoch_ns = wall_now_ns.saturating_sub(scheduled_lateness.as_nanos() as u64);
        let (beat_count, playhead, policy, attached_ids) = {
            let Some(track) = self.tracks.get_mut(track_id) else {
                return;
            };
            track.playhead += STEP;
            track.beat_count += 1;
            track.last_epoch_ns = epoch_ns;
            let ids: Vec<ContextId> = track.attached.keys().cloned().collect();
            (track.beat_count, track.playhead, track.phrasing(), ids)
        };
        kaijutsu_telemetry::record_beat_fired(track_id.as_str());
        let mut to_detach: Vec<ContextId> = Vec::new();
        // Materialize once per track (before per-context loop).
        self.materialize_track(track_id, playhead);
        if beat_count == 1 || beat_count % BEAT_SYNC_EVERY == 0 {
            self.publish_beat_sync(track_id, playhead);
        }
        self.drain_track_failures(track_id);
        for ctx in attached_ids {
            let Some(att) = self
                .tracks
                .get(track_id)
                .and_then(|t| t.attached.get(&ctx))
                .map(|ac| ac.attachment)
            else {
                continue;
            };
            outcome.fired.push(ctx);
            let phrase_due = policy.is_phrase_boundary(beat_count);
            let phrase = beat_count.checked_div(policy.beats_per_phrase).unwrap_or(0);
            let rotate_due = phrase_due
                && policy.beats_per_phrase > 0
                && att.rotate.is_some_and(|c| c.is_due(phrase));
            if rotate_due {
                to_detach.push(ctx);
                outcome.rotate_due.push((track_id.clone(), ctx));
                continue;
            }
            if phrase_due {
                outcome.phrase_due.push(ctx);
            }
            if att.ooda_armed && att.wakeup.is_due(beat_count) {
                if let Some(ac) = self
                    .tracks
                    .get_mut(track_id)
                    .and_then(|t| t.attached.get_mut(&ctx))
                {
                    ac.attachment.pulse += 1;
                }
                outcome.ooda_due.push(ctx);
            }
        }
        // Detach rotating contexts in memory after iteration (clock keeps running
        // across the handoff), and offload track playhead persistence off the tick path.
        if !to_detach.is_empty() {
            for ctx in to_detach {
                self.detach_in_memory(track_id, ctx);
            }
            self.queue_persist_track(track_id);
        }
    }

    /// Record a captured-MIDI batch as an ephemeral block in the attached track's
    /// score context (`ext.quantize` stores the grid anchor).
    fn commit_capture(
        &mut self,
        context_id: ContextId,
        payload: Vec<u8>,
        played_by: PrincipalId,
    ) -> Result<BlockId, String> {
        let mut batch = kaijutsu_audio::CaptureBatch::parse(&payload)
            .map_err(|e| format!("capture batch rejected: {e}"))?;

        let mut claims = self
            .tracks
            .iter()
            .filter(|(_, t)| t.attached.contains_key(&context_id));
        let (track_id, score_ctx, period, anchor_ns, playhead, playing) = claims
            .next()
            .map(|(id, t)| {
                (id.clone(), t.score_context, t.clock.period(), t.last_epoch_ns, t.playhead, t.playing)
            })
            .ok_or_else(|| {
                format!(
                    "capture context {context_id} is not attached to any track — \
                     `kj transport attach` first"
                )
            })?;
        if let Some((other, _)) = claims.next() {
            return Err(format!(
                "capture context {context_id} is attached to multiple tracks \
                 ({}, {}, …) — capture needs exactly one",
                track_id.as_str(),
                other.as_str()
            ));
        }
        drop(claims);

        // Quantize against `(playhead, last_epoch_ns)` when rolling; otherwise freeze at playhead.
        let period_ns = period.as_nanos() as i64;
        let rolling = playing && anchor_ns > 0 && period_ns > 0;
        let window_tick = if rolling {
            let offset_ns = batch.window_start_ns as i64 - anchor_ns as i64;
            let beats = (offset_ns as f64 / period_ns as f64).round() as i64;
            playhead + TickDelta::new(beats)
        } else {
            playhead
        };
        batch.ext.insert(
            "quantize".into(),
            serde_json::json!({
                "anchor_epoch_ns": anchor_ns,
                "anchor_tick": playhead.get(),
                "period_ns": period_ns,
                "ticks_per_beat": STEP.0,
                "rolling": rolling,
            }),
        );
        let content = String::from_utf8(
            batch
                .to_json_bytes()
                .map_err(|e| format!("capture batch re-serialize: {e}"))?,
        )
        .map_err(|e| format!("capture batch is not UTF-8 JSON: {e}"))?;

        let block_id = self
            .documents
            .reserve_block_id(score_ctx, played_by)
            .map_err(|e| format!("capture commit reserve: {e}"))?;
        let snapshot = kaijutsu_types::BlockSnapshotBuilder::new(block_id, kaijutsu_types::BlockKind::Text)
            .tick(window_tick)
            .role(kaijutsu_types::Role::Asset)
            .content(content)
            .content_type(ContentType::from_mime(kaijutsu_audio::MIDI_CAPTURE_MIME))
            .track(track_id)
            .ephemeral(true)
            .build();
        let after = self.documents.last_block_id(score_ctx);
        self.documents
            .insert_from_snapshot_as(score_ctx, snapshot, after.as_ref(), Some(played_by))
            .map_err(|e| format!("capture commit insert: {e}"))
    }

    /// Drain completed jobs from `"beat-materializer"` without blocking,
    /// updating track cursors, `$HEARD` rings, and publishing pre-staged cues.
    fn drain_materializer_completions(&mut self) {
        while let Ok(completion) = self.materializer_rx.try_recv() {
            self.apply_worker_completion(completion);
        }
        self.retry_pending_rotate_fallbacks();
    }

    fn apply_worker_completion(&mut self, completion: WorkerCompletion) {
        match completion {
            WorkerCompletion::Materialized {
                track_id,
                track_gen,
                play_gen,
                timeline,
                cursor,
                materialize_failures,
                heard_phrases,
                prepared_cues,
            } => {
                // Drop stale completions from a deleted or re-armed track.
                let timeline_matches = self
                    .kernel
                    .track_timeline(&track_id)
                    .is_some_and(|cur| Arc::ptr_eq(&cur, &timeline));
                let mut cue_evictions = 0u64;
                let Some((playhead, should_publish_cues)) = self.tracks.get_mut(&track_id).and_then(|t| {
                    if t.track_gen != track_gen || !timeline_matches {
                        log::debug!(
                            "beat: dropping stale Materialized completion for track {} \
                             (job track_gen={track_gen}, current={})",
                            track_id.as_str(),
                            t.track_gen
                        );
                        return None;
                    }
                    t.materializing = false;
                    t.cursor = cursor;
                    t.materialize_failures = materialize_failures;
                    for (index, tick, track, abc) in heard_phrases {
                        if index >= t.heard_water {
                            t.heard.push(HeardEntry {
                                tick: tick.get(),
                                track: track.as_str().to_string(),
                                abc,
                            });
                            t.heard_water = index + 1;
                        }
                    }
                    // Publish lookahead cues only if the track is still playing in the
                    // same play generation; durable cursor advances still land above.
                    let can_publish = t.playing && t.play_gen == play_gen;
                    if can_publish {
                        for cue in prepared_cues {
                            if t.render_cue_ring.push(cue) {
                                cue_evictions += 1;
                            }
                        }
                    }
                    Some((t.playhead, can_publish))
                }) else {
                    return;
                };
                for _ in 0..cue_evictions {
                    kaijutsu_telemetry::record_render_cue_ring_drop(track_id.as_str());
                }
                if should_publish_cues {
                    self.publish_render_cues(&track_id, playhead);
                }
                // If additional cells committed while this batch was in flight and the
                // batch did not stall on a retryable poison head, immediately kick off
                // the follow-up batch instead of waiting an extra beat.
                if materialize_failures == 0 {
                    self.materialize_track(&track_id, playhead);
                }
            }
            WorkerCompletion::Failures {
                track_id,
                track_gen,
                timeline,
                new_water,
                misses,
            } => {
                let timeline_matches = self
                    .kernel
                    .track_timeline(&track_id)
                    .is_some_and(|cur| Arc::ptr_eq(&cur, &timeline));
                let applied = match self.tracks.get_mut(&track_id) {
                    Some(t) if t.track_gen == track_gen && timeline_matches => {
                        t.failure_draining = false;
                        t.failure_water = new_water;
                        t.failure_misses = misses;
                        true
                    }
                    _ => false,
                };
                if applied && misses == 0 {
                    self.drain_track_failures(&track_id);
                }
            }
            WorkerCompletion::RotateFallbackReattach {
                track_id,
                track_gen,
                context_id,
                attach_gen,
                attachment,
                performer,
            } => {
                // Drop stale fallback reattach if the context was explicitly detached or
                // re-attached since the rotate horizon triggered.
                if self.current_attach_gen(context_id) != attach_gen {
                    log::debug!(
                        "beat: dropping stale RotateFallbackReattach for {context_id} on track {} \
                         (attach_gen={attach_gen}, current={})",
                        track_id.as_str(),
                        self.current_attach_gen(context_id)
                    );
                    return;
                }
                if self.track_of(context_id).is_some() {
                    return;
                }
                let Some(track) = self.tracks.get_mut(&track_id) else {
                    return;
                };
                if track.track_gen != track_gen {
                    return;
                }
                if let Some(p) = performer
                    && track
                        .attached
                        .iter()
                        .any(|(&other, ac)| other != context_id && ac.performer == Some(p))
                {
                    log::warn!(
                        "beat: {context_id} left track '{}' for a page turn that could not start, \
                         but another context of the same character is now attached; skipping re-attach",
                        track_id.as_str()
                    );
                    return;
                }
                let departed_pulse = self
                    .departed
                    .remove(&(track_id.clone(), context_id))
                    .map_or(0, |left| left.pulse);
                track.attached.insert(
                    context_id,
                    AttachedContext::new(
                        Attachment {
                            pulse: attachment.pulse.max(departed_pulse),
                            ..attachment
                        },
                        performer,
                    ),
                );
                self.context_track.insert(context_id, track_id);
            }
        }
    }

    /// Synchronously drain every in-flight `"beat-materializer"` job and apply
    /// all completions. Intended for tests that call [`Self::fire_due`] directly
    /// without running [`Self::run`].
    #[doc(hidden)]
    pub fn flush_materializer(&mut self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            self.drain_materializer_completions();
            let Some(tx) = self.materializer_tx.clone() else {
                break;
            };
            let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
            let mut pending_job = Some(WorkerJob::Flush { reply: reply_tx });
            while let Some(job) = pending_job.take() {
                match tx.try_send(job) {
                    Ok(()) => break,
                    Err(std::sync::mpsc::TrySendError::Full(job)) => {
                        self.drain_materializer_completions();
                        if std::time::Instant::now() >= deadline {
                            log::error!("beat: flush_materializer timed out queuing Flush");
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(1));
                        pending_job = Some(job);
                    }
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return,
                }
            }
            loop {
                self.drain_materializer_completions();
                match reply_rx.try_recv() {
                    Ok(()) => break,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        if std::time::Instant::now() >= deadline {
                            log::error!("beat: flush_materializer timed out waiting for worker");
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                }
            }
            self.drain_materializer_completions();
            if self.pending_rotate_fallbacks.is_empty()
                && !self.tracks.values().any(|t| t.materializing || t.failure_draining)
            {
                break;
            }
            if std::time::Instant::now() >= deadline {
                log::error!("beat: flush_materializer timed out with tracks still in flight");
                break;
            }
        }
    }

    /// Snapshot newly committed cells on `track_id` under a brief `timeline.lock()`,
    /// release the lock immediately, populate same-beat `$HEARD` from RAM-CAS bytes
    /// (even while a prior materialization batch is in flight), and hand CAS I/O,
    /// derivation, `BlockStore`, and `KernelDb` inserts to `"beat-materializer"`.
    fn materialize_track(&mut self, track_id: &TrackId, playhead: Tick) {
        let Some(timeline) = self.kernel.track_timeline(track_id) else {
            return;
        };
        let Some((
            track_gen,
            play_gen,
            score_context,
            cursor,
            heard_water,
            materialize_failures,
            materializing,
            period,
            producer_contexts,
        )) = self.tracks.get(track_id).map(|t| {
            let pcs = t
                .attached
                .iter()
                .map(|(&c, ac)| (ac.performer, c))
                .collect::<Vec<_>>();
            (
                t.track_gen,
                t.play_gen,
                t.score_context,
                t.cursor,
                t.heard_water,
                t.materialize_failures,
                t.materializing,
                t.clock.period(),
                pcs,
            )
        })
        else {
            return;
        };
        // Advance once per track, eagerly mirror newly committed RAM-CAS ABC phrases
        // for same-beat `$HEARD` (even if a prior batch is in flight), and snapshot
        // headers + RAM-CAS bytes under one brief lock.
        let mut recovered_cursor = cursor;
        let mut gap_notice: Option<String> = None;
        let mut eager_heard: Vec<HeardEntry> = Vec::new();
        let mut new_heard_water = heard_water;
        let snapshots = {
            let mut g = timeline.lock();
            if playhead > g.playhead() {
                g.advance_to(playhead);
            }
            // Mirror pure RAM-CAS ABC cells into `eager_heard` BEFORE checking
            // `materializing`, so same-beat `$HEARD` never lags behind an in-flight batch.
            let mut hw = new_heard_water.max(g.committed_base());
            if let Ok(slice) = g.committed_from(hw) {
                for cell in slice {
                    match &cell.body {
                        Body::Concrete(cref) if cref.mime == ABC_MIME => {
                            let Some(bytes) = g.content_bytes(&cref.hash) else {
                                break;
                            };
                            if let Ok(abc) = std::str::from_utf8(bytes) {
                                eager_heard.push(HeardEntry {
                                    tick: cell.span.start.get(),
                                    track: cell.track.as_str().to_string(),
                                    abc: abc.to_string(),
                                });
                            }
                            hw += 1;
                        }
                        Body::Concrete(_) => {
                            hw += 1;
                        }
                        Body::Deferred(_) => break,
                    }
                }
            }
            new_heard_water = hw;
            if materializing {
                None
            } else {
                Some(match g.snapshot_committed_since(recovered_cursor.high_water) {
                    Ok(s) => s,
                    Err(TimelineGapError::LaggingPastRetention {
                        ack_water,
                        committed_len,
                        pending,
                        retention,
                    }) => {
                        let (dropped, new_ack) = g.fast_forward_lagging_ack();
                        let old_hw = recovered_cursor.high_water;
                        if new_ack > recovered_cursor.high_water {
                            recovered_cursor.high_water = new_ack;
                            recovered_cursor.artifacts_done = 0;
                            recovered_cursor.source_block_id = None;
                        }
                        gap_notice = Some(format!(
                            "materialization fell behind retention ({pending} unacked > {retention}, \
                             ack_water {ack_water}, committed_len {committed_len}); dropped {dropped} \
                             unacked cell(s) and fast-forwarded cursor from {old_hw} to {}",
                            recovered_cursor.high_water
                        ));
                        g.snapshot_committed_since(recovered_cursor.high_water).unwrap_or_default()
                    }
                    Err(TimelineGapError::Trimmed { base, water, requested, .. }) => {
                        let (dropped, new_ack) = g.fast_forward_lagging_ack();
                        let new_hw = base.max(new_ack);
                        recovered_cursor.high_water = new_hw;
                        recovered_cursor.artifacts_done = 0;
                        recovered_cursor.source_block_id = None;
                        gap_notice = Some(format!(
                            "materialization cursor {requested} fell behind trimmed base {base} \
                             (water {water}); dropped {dropped} additional unacked cell(s) and \
                             fast-forwarded cursor to {new_hw}"
                        ));
                        g.snapshot_committed_since(recovered_cursor.high_water).unwrap_or_default()
                    }
                    Err(e) => {
                        log::error!(
                            "beat: track {} unexpected materialization snapshot error: {e}",
                            track_id.as_str()
                        );
                        return;
                    }
                })
            }
        };
        if let Some(t) = self.tracks.get_mut(track_id) {
            for entry in eager_heard {
                t.heard.push(entry);
            }
            t.heard_water = t.heard_water.max(new_heard_water);
        }
        let Some(snapshots) = snapshots else {
            return;
        };
        let mut effective_failures = materialize_failures;
        if let Some(ref detail) = gap_notice {
            log::error!("beat: track {} {detail}", track_id.as_str());
            effective_failures = 0;
            if let Some(t) = self.tracks.get_mut(track_id) {
                t.cursor = recovered_cursor;
                t.materialize_failures = 0;
                t.heard_water = t.heard_water.max(recovered_cursor.high_water);
            }
        }
        if snapshots.is_empty() {
            if let Some(detail) = gap_notice {
                let job = WorkerJob::RecordGapError {
                    track_id: track_id.clone(),
                    score_context,
                    detail,
                };
                match self.materializer_tx.as_ref().map(|tx| tx.try_send(job)) {
                    Some(Ok(())) => {}
                    Some(Err(std::sync::mpsc::TrySendError::Full(_))) => {
                        self.record_materializer_drop(track_id);
                    }
                    Some(Err(std::sync::mpsc::TrySendError::Disconnected(_))) | None => {
                        log::error!("beat: beat-materializer worker disconnected");
                    }
                }
            }
            return;
        }
        let job = WorkerJob::Materialize {
            track_id: track_id.clone(),
            track_gen,
            play_gen,
            score_context,
            timeline,
            snapshots,
            cursor: recovered_cursor,
            materialize_failures: effective_failures,
            period,
            producer_contexts,
            gap_notice,
        };
        match self.materializer_tx.as_ref().map(|tx| tx.try_send(job)) {
            Some(Ok(())) => {
                if let Some(t) = self.tracks.get_mut(track_id) {
                    t.materializing = true;
                }
            }
            Some(Err(std::sync::mpsc::TrySendError::Full(_))) => {
                self.record_materializer_drop(track_id);
                log::warn!(
                    "beat: materializer queue full ({MATERIALIZE_QUEUE_CAPACITY}); deferring track {}",
                    track_id.as_str()
                );
            }
            Some(Err(std::sync::mpsc::TrySendError::Disconnected(_))) | None => {
                log::error!("beat: beat-materializer worker disconnected");
            }
        }
    }

    /// Publish pre-staged wire `RenderCue`s from the track's warm in-memory ring.
    /// Zero `timeline.lock()`, zero `cas.retrieve`, and zero ABC tempo rewrite on tick.
    fn publish_render_cues(&mut self, track_id: &TrackId, playhead: Tick) {
        let Some((period, base, score_ctx, cues)) = self.tracks.get_mut(track_id).map(|t| {
            let cues = t.render_cue_ring.drain_all();
            (t.clock.period(), t.last_fire_scheduled, t.score_context, cues)
        }) else {
            return;
        };
        if cues.is_empty() {
            return;
        }
        if self.kernel.block_flows().topic_subscribers("block.render_cue") == 0 {
            return;
        }
        // Share one `(now, now_epoch_ns)` read across the batch so the sink's
        // back-dating cancels per-cue transfer latency jitter.
        let now = Instant::now();
        let now_epoch_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        for cue in cues {
            let at = render_instant(base, period, cue.start, playhead);
            let lead = at.saturating_duration_since(now);
            let wire_cue = kaijutsu_audio::RenderCue {
                mime: cue.mime,
                payload: kaijutsu_audio::CuePayload::Inline(cue.bytes),
                lead,
                epoch_ns: now_epoch_ns,
                onset_beat: Some(cue.start.get() as f64),
            };
            self.kernel
                .block_flows()
                .publish(BlockFlow::RenderCue { context_id: score_ctx, cue: wire_cue });
        }
    }

    /// Publish a low-rate `BeatSync` reference using the beat's back-dated `last_epoch_ns`.
    fn publish_beat_sync(&self, track_id: &TrackId, playhead: Tick) {
        if self.kernel.block_flows().topic_subscribers("block.beat_sync") == 0 {
            return;
        }
        let Some((period, score_ctx, epoch_ns)) = self
            .tracks
            .get(track_id)
            .map(|t| (t.clock.period(), t.score_context, t.last_epoch_ns))
        else {
            return;
        };
        let secs = period.as_secs_f64();
        if secs <= 0.0 {
            return; // a degenerate (zero) period has no defined tempo
        }
        let beat_ref = kaijutsu_audio::BeatRef {
            beat: playhead.get() as f64,
            tempo_bps: 1.0 / secs,
            epoch_ns,
        };
        self.kernel
            .block_flows()
            .publish(BlockFlow::BeatSync { context_id: score_ctx, beat_ref });
        kaijutsu_telemetry::record_beat_sync_published();
    }

    /// Snapshot newly observed resolver failures under a brief `timeline.lock()`,
    /// release the lock immediately, and hand `KernelDb` producer routing,
    /// `BlockStore` inserts, and lost+found writes to `"beat-materializer"`.
    fn drain_track_failures(&mut self, track_id: &TrackId) {
        let Some(timeline) = self.kernel.track_timeline(track_id) else {
            return;
        };
        let Some((track_gen, score_context, water, prior_misses, failure_draining, producer_contexts)) =
            self.tracks.get(track_id).map(|t| {
                let pcs = t
                    .attached
                    .iter()
                    .map(|(&c, ac)| (ac.performer, c))
                    .collect::<Vec<_>>();
                (
                    t.track_gen,
                    t.score_context,
                    t.failure_water,
                    t.failure_misses,
                    t.failure_draining,
                    pcs,
                )
            })
        else {
            return;
        };
        if failure_draining {
            return;
        }
        let mut start_water = water;
        let mut effective_misses = prior_misses;
        let new_events = {
            let g = timeline.lock();
            match g.failures_from(start_water) {
                Ok(slice) if slice.is_empty() => return,
                Ok(slice) => slice.to_vec(),
                Err(TimelineGapError::Trimmed { base, water: fwater, requested, .. }) => {
                    log::error!(
                        "beat: track {} failure cursor {requested} fell behind trimmed base {base} \
                         (water {fwater}); fast-forwarding failure cursor to {base}",
                        track_id.as_str()
                    );
                    start_water = base;
                    effective_misses = 0;
                    g.failures_from(base).map(|s| s.to_vec()).unwrap_or_default()
                }
                Err(e) => {
                    log::error!(
                        "beat: track {} failure drain snapshot error: {e}",
                        track_id.as_str()
                    );
                    return;
                }
            }
        };
        if start_water != water
            && let Some(t) = self.tracks.get_mut(track_id)
        {
            t.failure_water = start_water;
            t.failure_misses = 0;
        }
        if new_events.is_empty() {
            return;
        }
        let job = WorkerJob::DrainFailures {
            track_id: track_id.clone(),
            track_gen,
            score_context,
            timeline,
            events: new_events,
            start_water,
            prior_misses: effective_misses,
            producer_contexts,
        };
        match self.materializer_tx.as_ref().map(|tx| tx.try_send(job)) {
            Some(Ok(())) => {
                if let Some(t) = self.tracks.get_mut(track_id) {
                    t.failure_draining = true;
                }
            }
            Some(Err(std::sync::mpsc::TrySendError::Full(_))) => {
                self.record_materializer_drop(track_id);
                log::warn!(
                    "beat: materializer queue full ({MATERIALIZE_QUEUE_CAPACITY}); deferring failures for track {}",
                    track_id.as_str()
                );
            }
            Some(Err(std::sync::mpsc::TrySendError::Disconnected(_))) | None => {
                log::error!("beat: beat-materializer worker disconnected");
            }
        }
    }

    /// Snapshot the transport heartbeat for `ctx` — `KJ_TICK`/`KJ_PHRASE`/`KJ_TEMPO`
    /// plus `KJ_HEARD`, `KJ_PULSE`, `KJ_EPOCH_NS`, the performer's `KJ_COST_MS`,
    /// `KJ_LEAD_BEATS` and `KJ_OPEN_WORK` (see `cost_vars`; all 0 when the context
    /// has no performer or the track has no timeline) — read NOW, on the scheduler thread with the track + attachment in
    /// hand, so a spawned lifecycle sees facts coherent with the beat that triggered
    /// it. The position facts come from the TRACK (it owns the clock now). Empty when
    /// the context isn't attached to a track.
    pub fn transport_env(&self, ctx: ContextId) -> HashMap<String, String> {
        let Some(track_id) = self.track_of(ctx) else {
            return HashMap::new();
        };
        let Some(track) = self.tracks.get(&track_id) else {
            return HashMap::new();
        };
        let Some(ac) = track.attached.get(&ctx) else {
            return HashMap::new();
        };
        let playhead = track.playhead;
        let mut vars: HashMap<String, String> =
            transport_vars(playhead, track.beat_count, &track.phrasing())
                .into_iter()
                .collect();
        vars.insert("KJ_TRACK".into(), track_id.as_str().into());
        // 0 means "no phrasing".
        vars.insert("KJ_PHRASE_BEATS".to_string(), track.beats_per_phrase.to_string());
        // Read $HEARD from the bounded in-memory 8-phrase ring (zero BlockStore snapshot).
        let window = TickDelta::new((HEARD_WINDOW_PHRASES * track.beats_per_phrase) as i64);
        vars.insert("KJ_HEARD".to_string(), track.heard.to_json(playhead, window));
        // Read performer from attachment cache (zero KernelDb lock).
        let performer = ac.performer;
        let (measured, open) = match (performer, self.kernel.track_timeline(&track_id)) {
            (Some(performer), Some(timeline)) => {
                let timeline = timeline.lock();
                (
                    timeline.measured_cost(&ResolverId::new("model_output"), performer),
                    timeline.open_work(performer),
                )
            }
            _ => (None, 0),
        };
        vars.extend(cost_vars(measured, open, &track.phrasing().clock()));
        // KJ_PULSE is process-local (resets on restart alongside re-hydrated conversation).
        vars.insert("KJ_PULSE".to_string(), ac.attachment.pulse.to_string());
        vars.insert("KJ_EPOCH_NS".to_string(), track.last_epoch_ns.to_string());
        vars
    }

    /// Reserve a runtime slot and capture transport variables on the clock thread.
    /// `ContextAdmission::acquire` (and its `KernelDb` lock) runs off-clock inside
    /// the spawned runtime task via [`Kernel::submit_reserved_rc_lifecycle`].
    fn fire_lifecycle(&self, ctx: ContextId, verb: &'static str) -> bool {
        let Some(dispatcher) = self.dispatcher.clone() else {
            return false;
        };
        // Reserve runtime slot before deferred `admit_context`; synchronous and non-blocking.
        let slot = match self.kernel.reserve_runtime_slot() {
            Ok(slot) => slot,
            Err(error) => {
                log::warn!("beat: {verb} lifecycle worker was at capacity for context {ctx}: {error}");
                return false;
            }
        };
        let vars = self.transport_env(ctx);
        if let Err(error) = self.kernel.submit_reserved_rc_lifecycle(dispatcher, slot, ctx, verb, vars) {
            log::warn!("beat: accepted {verb} lifecycle for context {ctx} could not start: {error}");
            return false;
        }
        true
    }

    fn fire_tick(&self, ctx: ContextId) {
        self.fire_lifecycle(ctx, "tick");
    }

    /// Retry any `WorkerJob::RotateFallback` deferred while `materializer_tx` was full,
    /// discarding entries superseded by a track delete/re-arm or explicit attach/detach.
    fn retry_pending_rotate_fallbacks(&mut self) {
        while let Some((track_id, track_gen, context_id, attach_gen, attachment)) =
            self.pending_rotate_fallbacks.pop_front()
        {
            if self.current_attach_gen(context_id) != attach_gen {
                continue;
            }
            if !self.tracks.get(&track_id).is_some_and(|t| t.track_gen == track_gen) {
                continue;
            }
            let job = WorkerJob::RotateFallback {
                track_id: track_id.clone(),
                track_gen,
                context_id,
                attach_gen,
                attachment,
            };
            match self.materializer_tx.as_ref().map(|tx| tx.try_send(job)) {
                Some(Ok(())) => {}
                Some(Err(std::sync::mpsc::TrySendError::Full(_))) => {
                    self.pending_rotate_fallbacks
                        .push_front((track_id, track_gen, context_id, attach_gen, attachment));
                    break;
                }
                Some(Err(std::sync::mpsc::TrySendError::Disconnected(_))) | None => {
                    log::error!(
                        "beat: beat-materializer worker disconnected; cannot reattach {context_id} \
                         on track {}",
                        track_id.as_str()
                    );
                }
            }
        }
    }

    /// Run `rotate` after detaching the predecessor. The track clock keeps
    /// advancing and the successor’s `create` rc attaches it. If the lifecycle
    /// cannot start, offload the archived-status check to `"beat-materializer"`
    /// so the clock thread never acquires `KernelDb`, and re-attach live
    /// contexts when the completion returns. If `materializer_tx` is full,
    /// buffer the fallback for automatic retry on subsequent ticks/completions.
    /// If the lifecycle starts without rotating, the kernel restores the
    /// attachment when the verb ends.
    fn fire_rotate(&mut self, track_id: &TrackId, ctx: ContextId) {
        if self.fire_lifecycle(ctx, "rotate") {
            return;
        }
        let Some(attachment) = self.departed.get(&(track_id.clone(), ctx)).copied() else {
            return;
        };
        let Some(track_gen) = self.tracks.get(track_id).map(|t| t.track_gen) else {
            return;
        };
        let attach_gen = self.current_attach_gen(ctx);
        let job = WorkerJob::RotateFallback {
            track_id: track_id.clone(),
            track_gen,
            context_id: ctx,
            attach_gen,
            attachment,
        };
        match self.materializer_tx.as_ref().map(|tx| tx.try_send(job)) {
            Some(Ok(())) => {}
            Some(Err(std::sync::mpsc::TrySendError::Full(_))) => {
                self.record_materializer_drop(track_id);
                if self.pending_rotate_fallbacks.len() < BEAT_INGRESS_CAPACITY {
                    self.pending_rotate_fallbacks
                        .push_back((track_id.clone(), track_gen, ctx, attach_gen, attachment));
                    log::warn!(
                        "beat: materializer queue full ({MATERIALIZE_QUEUE_CAPACITY}); \
                         queued rotate-fallback retry for {ctx} on track {}",
                        track_id.as_str()
                    );
                } else {
                    log::error!(
                        "beat: pending rotate-fallback buffer full ({BEAT_INGRESS_CAPACITY}); \
                         cannot retry reattach for {ctx} on track {}",
                        track_id.as_str()
                    );
                }
            }
            Some(Err(std::sync::mpsc::TrySendError::Disconnected(_))) | None => {
                log::error!(
                    "beat: beat-materializer worker disconnected; cannot reattach {ctx} on track {}",
                    track_id.as_str()
                );
            }
        }
    }

    /// Apply one transport command synchronously (nonblocking; rc runs on the kernel runtime).
    fn apply_command(&mut self, command: BeatCommand) -> BeatAck {
        self.unsaved = None;
        // Delete reports its own write failures; the saves it makes on the
        // way are of a track it then removes.
        let deletes = matches!(command, BeatCommand::Delete { .. });
        let detaches = matches!(command, BeatCommand::Detach { .. });
        let ack = self.run_command(command);
        let Some(failure) = self.unsaved.take().filter(|_| !deletes) else {
            return ack;
        };
        let report = format!(
            "the change is in effect but was not saved, so a kernel restart would lose it: {failure}"
        );
        match ack {
            // A rotation detaches too, and must see the detach that happened.
            Ok(_) if detaches => Ok(Some(report)),
            Ok(_) => Err(report),
            Err(refusal) => Err(refusal),
        }
    }

    fn run_command(&mut self, command: BeatCommand) -> BeatAck {
        match command {
            BeatCommand::Attach { track, context_id, attachment, policy } => {
                self.attach(track, context_id, attachment, policy).map(|()| None)
            }
            BeatCommand::Detach { track, context_id } => {
                self.detach(&track, context_id);
                Ok(None)
            }
            BeatCommand::Play(track) => {
                self.play(&track, Instant::now());
                self.track_ack(&track)
            }
            BeatCommand::Pause(track) => {
                self.pause(&track);
                self.track_ack(&track)
            }
            BeatCommand::Stop(track) => {
                self.stop(&track);
                self.track_ack(&track)
            }
            BeatCommand::SetTempo { track, period } => {
                self.set_tempo(&track, period);
                self.track_ack(&track)
            }
            BeatCommand::SetOoda { track, context_id, armed } => {
                self.set_ooda(&track, context_id, armed);
                self.attached_ack(&track, context_id)
            }
            BeatCommand::SetRotate { track, context_id, every } => {
                self.set_rotate(&track, context_id, every);
                self.attached_ack(&track, context_id)
            }
            BeatCommand::SetClock { track, kind } => {
                self.set_clock(&track, kind);
                self.track_ack(&track)
            }
            BeatCommand::Delete { track } => self.delete(&track),
        }
    }

    /// Snapshot every track's live state for the wire (`listTracks`). Reads the
    /// in-memory `TrackState` map — the truth the persisted row lags behind
    /// (playhead is only persisted on transport transitions). Synchronous and
    /// allocation-proportional to track count (~handful), so it is safe inside
    /// the ingress arm's no-await contract.
    fn snapshot_tracks(&self) -> Vec<TrackSnapshot> {
        let mut out: Vec<_> = self
            .tracks
            .iter()
            .map(|(id, t)| TrackSnapshot {
                id: id.clone(),
                score_context: t.score_context,
                playing: t.playing,
                playhead: t.playhead.get(),
                period: t.clock.period(),
                beats_per_phrase: t.beats_per_phrase,
                beat_count: t.beat_count,
                last_epoch_ns: t.last_epoch_ns,
                clock_kind: t.clock.kind_str().to_string(),
                attached: t.attached.keys().copied().collect(),
            })
            .collect();
        // Stable order for the wire (HashMap iteration order is arbitrary).
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// `Ok(None)` if the track has a live clock domain (so a clock-domain command
    /// landed), else a loud `Err` — called only from `Play`/`Pause`/`Stop`/
    /// `SetTempo`/`SetClock`, none of which drop a track, so checking after the
    /// call is exact. (`Delete` is the one command that removes a track; it
    /// returns its own `BeatAck` directly rather than going through this.)
    fn track_ack(&self, track_id: &TrackId) -> BeatAck {
        if self.tracks.contains_key(track_id) {
            Ok(None)
        } else {
            Err(format!(
                "track '{}' has no clock — `kj transport attach` a context to it first",
                track_id.as_str()
            ))
        }
    }

    /// `Ok(None)` if the context is attached to the track (so a per-attachment
    /// command landed), else a loud `Err`.
    fn attached_ack(&self, track_id: &TrackId, ctx: ContextId) -> BeatAck {
        let attached = self
            .tracks
            .get(track_id)
            .is_some_and(|t| t.attached.contains_key(&ctx));
        if attached {
            Ok(None)
        } else {
            Err(format!(
                "context {} is not attached to track '{}' — run `kj transport attach` first",
                ctx.short(),
                track_id.as_str()
            ))
        }
    }

    /// Re-attach live contexts and resume any watch tracks opted into
    /// `autostart` that were playing before shutdown. Ordinary and musician
    /// tracks (`autostart = false`) remain dormant on cold start.
    pub fn restore_autostart_tracks(&mut self, now: Instant) -> Vec<TrackId> {
        let Some(db) = self.documents.db().cloned() else {
            return Vec::new();
        };
        let tracks = match db.lock().list_autostart_tracks() {
            Ok(tracks) => tracks,
            Err(e) => {
                log::error!("beat: failed to read autostart tracks at boot: {e}");
                return Vec::new();
            }
        };
        let mut resumed = Vec::new();
        for row in tracks {
            let track_id = match TrackId::new(&row.track_id) {
                Ok(id) => id,
                Err(e) => {
                    log::error!("beat: persisted autostart track '{}' has an invalid id: {e}", row.track_id);
                    continue;
                }
            };
            let live_attachments = {
                let db = db.lock();
                let attachments = match db.list_attachments_for_track(&row.track_id) {
                    Ok(a) => a,
                    Err(e) => {
                        log::error!("beat: failed to read attachments for autostart track '{}': {e}", row.track_id);
                        continue;
                    }
                };
                attachments
                    .into_iter()
                    .filter(|att| match db.get_context(att.context_id) {
                        Ok(ctx) => ctx.is_some_and(|ctx| !ctx.is_archived() && ctx.concluded_at.is_none()),
                        Err(e) => {
                            log::error!(
                                "beat: autostart track '{}' cannot read context {}: {e}; not attached",
                                row.track_id,
                                att.context_id.short()
                            );
                            false
                        }
                    })
                    .collect::<Vec<_>>()
            };
            if live_attachments.is_empty() {
                continue;
            }
            // An attach reads the stored period; this policy only seeds a track
            // with no row.
            let policy = BeatPolicy {
                period: Duration::from_millis(row.period_ms),
                beats_per_phrase: row.beats_per_phrase,
            };
            let mut attached_count = 0usize;
            for att in live_attachments {
                let attachment = Attachment {
                    wakeup: Cadence::new(att.wakeup_every),
                    rotate: att.rotate_every_phrases.map(Cadence::new),
                    ooda_armed: att.ooda_armed,
                    pulse: 0,
                };
                match self.attach(track_id.clone(), att.context_id, attachment, policy) {
                    Ok(()) => attached_count += 1,
                    Err(e) => log::warn!(
                        "beat: autostart track '{}' skipped attachment {}: {e}",
                        row.track_id,
                        att.context_id.short()
                    ),
                }
            }
            if attached_count > 0 {
                self.play(&track_id, now);
                log::info!(
                    "beat: restored autostart track '{}' ({attached_count} live attachment(s))",
                    row.track_id
                );
                resumed.push(track_id);
            }
        }
        resumed
    }

    fn handle_request(&mut self, msg: BeatRequest) {
        self.sync_ingress_drop_metrics();
        match msg {
            BeatRequest::Command { command, reply } => {
                // Reply without waiting for lifecycle execution. The
                // clock keeps serving transport while rc runs elsewhere.
                let ack = self.apply_command(command);
                // Report the real outcome to a caller that wants it (`kj
                // transport`), so its message can't lie about an un-armed
                // no-op. A dropped receiver (fire-and-forget) is fine.
                if let Some(reply) = reply {
                    let _ = reply.send(ack);
                }
            }
            BeatRequest::Snapshot { reply } => {
                let _ = reply.send(self.snapshot_tracks());
            }
            BeatRequest::CommitCapture { context_id, payload, played_by, reply } => {
                let _ = reply.send(self.commit_capture(context_id, payload, played_by));
            }
            BeatRequest::ClockEstimate { context_id, beat, tempo_bps, epoch_ns, source } => {
                self.apply_clock_estimate(context_id, beat, tempo_bps, epoch_ns, &source);
            }
        }
    }

    fn handle_tick(&mut self) {
        self.sync_ingress_drop_metrics();
        let outcome = self.fire_due(Instant::now());
        for ctx in outcome.ooda_due {
            self.fire_tick(ctx);
        }
        // Rotate-due contexts were already detached synchronously in
        // fire_due; fire their page-turn lifecycle (rotate + re-attach).
        for (track, ctx) in outcome.rotate_due {
            self.fire_rotate(&track, ctx);
        }
    }

    /// Run the scheduler/transport loop over the bounded [`BeatRequest`] ingress
    /// until the sender is dropped or [`Kernel::stop_beat_scheduler`] cancels
    /// shutdown. One `select!` over shutdown, the heap's nearest deadline, the
    /// bounded command ingress, and materializer completions.
    pub async fn run(mut self, mut ingress: mpsc::Receiver<BeatRequest>) {
        log::info!("Beat scheduler online (bounded ingress)");
        self.restore_autostart_tracks(Instant::now());
        let shutdown = self.kernel.beat_shutdown_token();
        let mut materializer_alive = true;
        loop {
            let next = self.next_wake();
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {
                    log::info!("Beat scheduler: shutdown token cancelled, exiting");
                    break;
                }
                msg = ingress.recv() => match msg {
                    Some(req) => self.handle_request(req),
                    None => break,
                },
                completion = self.materializer_rx.recv(), if materializer_alive => match completion {
                    Some(completion) => {
                        self.apply_worker_completion(completion);
                        self.retry_pending_rotate_fallbacks();
                    }
                    None => {
                        materializer_alive = false;
                        log::error!(
                            "beat-scheduler: beat-materializer worker exited unexpectedly; \
                             clearing in-flight materialization and failure-drain flags"
                        );
                        for track in self.tracks.values_mut() {
                            track.materializing = false;
                            track.failure_draining = false;
                        }
                    }
                },
                _ = sleep_until_opt(next) => self.handle_tick(),
            }
        }
        log::warn!("Beat scheduler: exiting and joining beat-materializer");
        // Drop job sender and drain completion receiver so any blocked
        // `blocking_send` wakes before joining the worker thread.
        drop(self.materializer_tx.take());
        self.materializer_rx.close();
        while self.materializer_rx.try_recv().is_ok() {}
        if let Some(handle) = self.materializer_handle.take()
            && let Err(e) = handle.join()
        {
            log::error!("beat-scheduler: beat-materializer thread panicked on join: {e:?}");
        }
    }
}

/// Sleep until `deadline`, or park forever if nothing is scheduled (so `select!`
/// only resolves on the ingress arm — zero CPU while idle).
async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending::<()>().await,
    }
}

/// Spawn the server-lifetime clock/transport runtime. Lifecycle execution is
/// queued on the kernel runtime; transport commands return through this bounded ingress.
pub fn spawn_beat_scheduler(registry: Arc<ServerRegistry>) {
    let (tx, rx) = BeatIngress::with_capacity(BEAT_INGRESS_CAPACITY);
    if !registry.kernel.kernel.set_beat_ingress(tx) {
        log::warn!("beat-scheduler: beat ingress already installed; skipping duplicate scheduler spawn");
        return;
    }

    let kernel = registry.kernel.kernel.clone();
    let documents = registry.kernel.documents.clone();
    let dispatcher = registry.kernel.kj_dispatcher.clone();
    if let Err(e) = std::thread::Builder::new().name("beat-scheduler".into()).spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                log::error!("beat-scheduler: failed to build runtime: {e}");
                return;
            }
        };
        rt.block_on(async move {
            BeatScheduler::new(kernel, documents)
                .with_dispatcher(dispatcher)
                .run(rx)
                .await;
        });
    }) {
        log::error!("Failed to spawn beat-scheduler thread: {e}");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use kaijutsu_hyoushigi::{
        Cell, ContextHash, ContextQuery, Fallback, Recipe, ResolveError, Resolution, Resolver,
        ResolverCtx, ResolverId, Span, Tick, TickClock, TickDelta,
    };
    use kaijutsu_kernel::Kernel;
    use kaijutsu_kernel::block_store::{BlockStore, DocumentKind, SharedBlockStore};
    use kaijutsu_kernel::flows::{BlockFlow, FlowBus, SharedBlockFlowBus};
    use kaijutsu_kernel::kernel_db::{PersistedAttachment, PersistedTrack};
    use kaijutsu_kernel::hyoushigi::{Attachment, BeatPolicy, Cadence, ClockKind};
    use kaijutsu_types::{ContextId, PrincipalId, TrackId};
    use tokio::time::Instant;

    use crate::clock::{ClockSourceKind, ModeledClock};

    use super::BeatScheduler;
    use super::{
        FAILURE_FEEDBACK_PULSE_BUDGET, MATERIALIZE_RETRY_BUDGET, PoisonAction, heard_json,
        cost_vars, poison_action, render_instant, transport_vars,
    };
    use kaijutsu_types::{
        BlockId, BlockKind, BlockSnapshot, BlockSnapshotBuilder, ContentType, Role as BlockRole,
    };

    /// A committed score block shaped as the materializer emits the ABC source:
    /// `Role::Model` + `ContentType::Abc` + a tick + a track.
    fn abc_block(seq: u64, tick: i64, track: &str, abc: &str) -> BlockSnapshot {
        BlockSnapshotBuilder::new(
            BlockId::new(ContextId::new(), PrincipalId::new(), seq),
            BlockKind::Text,
        )
        .role(BlockRole::Model)
        .content(abc)
        .content_type(ContentType::Abc)
        .tick(Tick::new(tick))
        .track(TrackId::new(track).unwrap())
        .build()
    }

    /// `$HEARD` collects committed notation in the window, oldest→newest, with
    /// track labels — the recent line the player composes against.
    #[test]
    fn heard_json_collects_recent_notation_in_order() {
        // Built out of order to prove the sort; window 32 ticks (2 phrases).
        let blocks = vec![
            abc_block(2, 16, "bass", "B2"),
            abc_block(1, 0, "bass", "A2"),
            abc_block(3, 32, "bass", "C2"),
        ];
        let json = heard_json(&blocks, Tick::new(32), TickDelta::new(32));
        let v: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        let arr = v.as_array().expect("array");
        assert_eq!(arr.len(), 3, "all three in [0,32] window");
        assert_eq!(arr[0]["tick"], 0, "oldest first");
        assert_eq!(arr[0]["abc"], "A2");
        assert_eq!(arr[0]["track"], "bass");
        assert_eq!(arr[2]["tick"], 32, "newest last");
        assert_eq!(arr[2]["abc"], "C2");
    }

    #[test]
    fn heard_json_excludes_old_and_non_notation() {
        let midi_sibling = BlockSnapshotBuilder::new(
            BlockId::new(ContextId::new(), PrincipalId::new(), 99),
            BlockKind::Text,
        )
        .role(BlockRole::Asset)
        .content("deadbeefdeadbeefdeadbeefdeadbeef")
        .content_type(ContentType::Plain)
        .tick(Tick::new(48))
        .track(TrackId::new("bass").unwrap())
        .build();
        let blocks = vec![
            abc_block(1, 0, "bass", "OLD"),  // tick 0 < since(32) → dropped
            abc_block(2, 16, "bass", "OLD"), // tick 16 < since(32) → dropped
            abc_block(3, 48, "bass", "KEEP"),
            midi_sibling, // non-Abc → never included
        ];
        let json = heard_json(&blocks, Tick::new(64), TickDelta::new(32));
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 1, "only the in-window notation block survives");
        assert_eq!(arr[0]["abc"], "KEEP");
    }

    #[test]
    fn heard_json_excludes_stored_notation_ahead_of_restarted_playhead() {
        let blocks = vec![
            abc_block(1, 4371, "bass", "old"),
            abc_block(2, 4372, "bass", "window start"),
            abc_block(3, 4404, "bass", "playhead"),
            abc_block(4, 4405, "bass", "next tick"),
            abc_block(5, 5000, "bass", "later in the score"),
        ];
        let json = heard_json(&blocks, Tick::new(4404), TickDelta::new(32));
        let entries: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(entries, serde_json::json!([
            { "tick": 4372, "track": "bass", "abc": "window start" },
            { "tick": 4404, "track": "bass", "abc": "playhead" },
        ]));
    }

    /// No notation yet → an empty JSON array (a fresh player, not an error).
    #[test]
    fn heard_json_empty_is_array() {
        assert_eq!(heard_json(&[], Tick::new(0), TickDelta::new(32)), "[]");
    }

    fn vars_map(pairs: [(String, String); 3]) -> std::collections::HashMap<String, String> {
        pairs.into_iter().collect()
    }

    #[test]
    fn transport_vars_report_now_facts() {
        // musician_default: 500 ms/beat (= 120 BPM), 32 beats/phrase (8 bars).
        let m = vars_map(transport_vars(Tick::new(128), 128, &BeatPolicy::musician_default()));
        assert_eq!(m["KJ_TICK"], "128", "playhead tick verbatim");
        assert_eq!(m["KJ_PHRASE"], "4", "128 beats / 32 per phrase = phrase 4");
        assert_eq!(m["KJ_TEMPO"], "120", "500 ms/beat rounds to 120 BPM");
    }

    #[test]
    fn transport_vars_floor_phrase_and_round_bpm() {
        let policy = BeatPolicy {
            period: Duration::from_millis(300), // 200 BPM
            beats_per_phrase: 16,
        };
        let m = vars_map(transport_vars(Tick::new(40), 40, &policy));
        assert_eq!(m["KJ_TICK"], "40");
        assert_eq!(m["KJ_PHRASE"], "2", "40 / 16 floors to 2 (mid third phrase)");
        assert_eq!(m["KJ_TEMPO"], "200", "300 ms/beat = 200 BPM");
    }

    /// Defensive: a zero `beats_per_phrase` (no phrasing) reports phrase 0 rather
    /// than dividing by zero — same guard as `is_phrase_boundary`.
    #[test]
    fn transport_vars_zero_phrase_guard() {
        let policy = BeatPolicy {
            period: Duration::from_millis(500),
            beats_per_phrase: 0,
        };
        let m = vars_map(transport_vars(Tick::new(5), 5, &policy));
        assert_eq!(m["KJ_PHRASE"], "0", "no phrasing → phrase 0, never a divide-by-zero");
    }

    /// The cost variables convert the measured cost into whole milliseconds and
    /// into beats at the clock's rate times its safety factor, rounding the lead up.
    #[test]
    fn cost_vars_convert_cost_to_milliseconds_and_lead_beats() {
        let clock = BeatPolicy::musician_default().clock(); // 2 beats/s, safety 1.5
        let m = vars_map(cost_vars(Some(Duration::from_secs(20)), 2, &clock));
        assert_eq!(m["KJ_COST_MS"], "20000");
        assert_eq!(m["KJ_LEAD_BEATS"], "60", "20 s x 1.5 = 30 s = 60 beats");
        assert_eq!(m["KJ_OPEN_WORK"], "2");
        let m = vars_map(cost_vars(Some(Duration::from_millis(1001)), 0, &clock));
        assert_eq!(m["KJ_COST_MS"], "1001");
        assert_eq!(m["KJ_LEAD_BEATS"], "4", "3.003 beats round up");
    }

    #[test]
    fn cost_vars_are_zero_without_a_measured_cost() {
        let m = vars_map(cost_vars(None, 0, &BeatPolicy::musician_default().clock()));
        assert_eq!(m["KJ_COST_MS"], "0");
        assert_eq!(m["KJ_LEAD_BEATS"], "0");
        assert_eq!(m["KJ_OPEN_WORK"], "0");
    }

    /// A resolver under the model resolver's id that reports one fixed measured
    /// time, so a performer's cost window holds a sample.
    struct ReportsTime(Duration);
    impl Resolver for ReportsTime {
        fn id(&self) -> ResolverId { ResolverId::new("model_output") }
        fn estimate_cost(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> Duration { Duration::ZERO }
        fn compute_basis(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> ContextHash { ContextHash::of(b"stable") }
        fn resolve(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> kaijutsu_hyoushigi::ResolveFuture {
            let timing = kaijutsu_hyoushigi::Timing { queued: Duration::from_secs(1), compute: self.0 - Duration::from_secs(1) };
            Box::pin(std::future::ready(Ok(Resolution::new(b"T".to_vec(), "text/plain").with_timing(timing))))
        }
    }

    /// Work that never finishes before its deadline stays open.
    struct StaysOpen;
    impl Resolver for StaysOpen {
        fn id(&self) -> ResolverId { ResolverId::new("stays_open") }
        fn estimate_cost(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> Duration { Duration::ZERO }
        fn compute_basis(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> ContextHash { ContextHash::of(b"stable") }
        fn resolve(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> kaijutsu_hyoushigi::ResolveFuture {
            Box::pin(std::future::pending())
        }
    }

    /// The tick environment carries the context's own performer's measured cost
    /// and open work: another performer's samples and work do not count, and a
    /// settled item is not open.
    #[tokio::test]
    async fn transport_env_reports_the_performers_cost_and_open_work() {
        use kaijutsu_kernel::kernel_db::ContextRow;
        use kaijutsu_types::ContextState;

        let (kernel, documents) = fresh_kernel_and_docs().await;
        let a = ContextId::new();
        let b = ContextId::new();
        documents.create_document(a, DocumentKind::Conversation, None).unwrap();
        documents.create_document(b, DocumentKind::Conversation, None).unwrap();
        let (pa, pb) = (PrincipalId::new(), PrincipalId::new());
        let track = TrackId::solo();
        let policy = BeatPolicy::musician_default(); // 500 ms/beat
        let tl = kernel.arm_track_timeline(track.clone(), policy.clock(), Tick::ZERO);
        let cell = |resolver: &str, at: i64, by: PrincipalId| Cell::deferred_on(
            Span::instant(Tick::new(at)),
            Recipe {
                resolver: ResolverId::new(resolver), params: serde_json::Value::Null,
                query: ContextQuery::default(), fallback: Fallback::Skip,
            },
            track.clone(), by,
        );
        {
            let mut g = tl.lock();
            g.register_resolver(Box::new(ReportsTime(Duration::from_secs(20))));
            g.register_resolver(Box::new(StaysOpen));
            g.schedule(cell("model_output", 1, pa)).unwrap();
            g.schedule(cell("stays_open", 500, pa)).unwrap();
            g.schedule(cell("stays_open", 501, pb)).unwrap();
            g.schedule(cell("stays_open", 502, pb)).unwrap();
            // A requested repeat is not open work.
            g.request_fallback(Span::instant(Tick::new(503)), track.clone(), pa, Fallback::UseLastGood).unwrap();
        }
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        for (context, performer) in [(a, pa), (b, pb)] {
            let db = kernel.kernel_db().lock();
            let workspace = db.get_or_create_default_workspace(performer).unwrap();
            db.insert_context_with_document(&ContextRow {
                context_id: context, label: None, system_prompt: None,
                context_state: ContextState::Live,
                created_at: 0, created_by: performer,
                forked_from: None, fork_kind: None, archived_at: None, workspace_id: None,
                preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None, pinned_slot: None,
                demoted_at: None, paused_at: None, origin_host: None,
                performer: None, supervisor_ctx: None, persona: None, board_id: None,
            }, workspace).unwrap();
            db.update_performer(context, Some(performer)).unwrap();
        }
        sched.attach(track.clone(), a, slow_attachment(), policy).unwrap();
        sched.attach(track.clone(), b, slow_attachment(), policy).unwrap();
        sched.play(&track, base);
        sched.fire_due(base + Duration::from_millis(500)); // tick 1 settles pa's measured turn
        sched.flush_materializer();

        let env_a = sched.transport_env(a);
        assert_eq!(env_a["KJ_COST_MS"], "20000");
        assert_eq!(env_a["KJ_LEAD_BEATS"], "60");
        assert_eq!(env_a["KJ_OPEN_WORK"], "1", "the settled item is not open");
        let env_b = sched.transport_env(b);
        assert_eq!(env_b["KJ_COST_MS"], "0", "another performer's sample is not b's");
        assert_eq!(env_b["KJ_LEAD_BEATS"], "0");
        assert_eq!(env_b["KJ_OPEN_WORK"], "2");
    }

    /// A track holds one live context per performer: work, measured cost,
    /// `KJ_OPEN_WORK` and last-good are keyed by performer, so two live
    /// contexts of one character would be indistinguishable. A second one is
    /// refused with the consequence and the fix; a re-attach, another
    /// performer, a context with no performer, the page turn's successor after
    /// the predecessor's detach, and a successor beside an archived
    /// predecessor are not.
    #[tokio::test]
    async fn attach_refuses_a_second_live_context_of_one_performer() {
        use kaijutsu_kernel::kernel_db::ContextRow;
        use kaijutsu_types::ContextState;

        let (kernel, documents) = fresh_kernel_and_docs().await;
        let context_of = |performer: Option<PrincipalId>| {
            let context = ContextId::new();
            documents.create_document(context, DocumentKind::Conversation, None).unwrap();
            let db = kernel.kernel_db().lock();
            let creator = performer.unwrap_or_else(PrincipalId::new);
            let workspace = db.get_or_create_default_workspace(creator).unwrap();
            db.insert_context_with_document(&ContextRow {
                context_id: context, label: None, system_prompt: None,
                context_state: ContextState::Live,
                created_at: 0, created_by: creator,
                forked_from: None, fork_kind: None, archived_at: None, workspace_id: None,
                preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None, pinned_slot: None,
                demoted_at: None, paused_at: None, origin_host: None,
                performer: None, supervisor_ctx: None, persona: None, board_id: None,
            }, workspace).unwrap();
            if performer.is_some() {
                db.update_performer(context, performer).unwrap();
            }
            context
        };
        let (bass, keys) = (PrincipalId::new(), PrincipalId::new());
        let first = context_of(Some(bass));
        let twin = context_of(Some(bass));
        let other = context_of(Some(keys));
        let (probe, capture) = (context_of(None), context_of(None));
        let track = TrackId::new("band").unwrap();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let attach = |sched: &mut BeatScheduler, context| {
            sched.attach(track.clone(), context, slow_attachment(), slow_policy())
        };

        attach(&mut sched, first).unwrap();
        attach(&mut sched, first).expect("a re-attach is idempotent");
        let refusal = attach(&mut sched, twin).expect_err("a second live context of one performer is refused");
        assert!(refusal.contains(&first.short()) && refusal.contains("skip its tick")
            && refusal.contains("kj character create"), "{refusal}");
        assert_eq!(sched.track_of(twin), None, "a refused context is not attached");
        attach(&mut sched, other).expect("another performer shares the track");
        attach(&mut sched, probe).expect("a context with no performer is not restricted");
        attach(&mut sched, capture).expect("nor is a second one");

        // The page turn detaches the predecessor before its successor attaches.
        sched.detach(&track, first);
        attach(&mut sched, twin).expect("the successor attaches after the predecessor's detach");
        // An archived context left attached is not live.
        kernel.kernel_db().lock().archive_context(twin).unwrap();
        attach(&mut sched, first).expect("an archived context of the performer does not block");
    }

    #[test]
    fn poison_action_retries_within_budget_then_skips() {
        // The first `BUDGET - 1` consecutive failures stay in Retry (leave the
        // poison cell in place, try again next beat).
        for failures in 1..MATERIALIZE_RETRY_BUDGET {
            assert_eq!(
                poison_action(failures),
                PoisonAction::Retry,
                "failure #{failures} (< budget) must retry, not skip"
            );
        }
        // At the budget — and beyond — the bridge gives up and skips the poison
        // cell so the loop terminates.
        assert_eq!(
            poison_action(MATERIALIZE_RETRY_BUDGET),
            PoisonAction::SkipPoison,
            "the budget-th consecutive failure must skip the poison cell"
        );
        assert_eq!(
            poison_action(MATERIALIZE_RETRY_BUDGET + 5),
            PoisonAction::SkipPoison,
            "past the budget stays SkipPoison"
        );
    }

    /// A resolver that always errs — drives a cell into the engine failure ledger
    /// (§6) so the scheduler-side drain (§8 / T21) can be exercised. Cost ZERO so
    /// it resolves the instant the playhead reaches the cell's tick (like Marker),
    /// keeping the beat-test window small.
    struct AlwaysFails;
    impl Resolver for AlwaysFails {
        fn id(&self) -> ResolverId {
            ResolverId::new("always_fails")
        }
        fn estimate_cost(&self, _p: &serde_json::Value, _c: &dyn ResolverCtx) -> Duration {
            Duration::ZERO
        }
        fn compute_basis(&self, _p: &serde_json::Value, _c: &dyn ResolverCtx) -> ContextHash {
            ContextHash::of(b"stable")
        }
        fn resolve(
            &self,
            _p: &serde_json::Value,
            _c: &dyn ResolverCtx,
        ) -> kaijutsu_hyoushigi::ResolveFuture {
            Box::pin(std::future::ready((|| {
                Err(ResolveError::failed("CAS read failed: missing entry".to_string()))
            })()))
        }
    }

    /// A beat marker: at tick T it emits `beat-T`. Distinct content per beat so
    /// ordering is observable. Stable basis → clean commit, no squashes.
    struct Marker;
    impl Resolver for Marker {
        fn id(&self) -> ResolverId {
            ResolverId::new("marker")
        }
        fn estimate_cost(&self, _p: &serde_json::Value, _c: &dyn ResolverCtx) -> Duration {
            Duration::ZERO
        }
        fn compute_basis(&self, _p: &serde_json::Value, _c: &dyn ResolverCtx) -> ContextHash {
            ContextHash::of(b"stable")
        }
        fn resolve(
            &self,
            _p: &serde_json::Value,
            c: &dyn ResolverCtx,
        ) -> kaijutsu_hyoushigi::ResolveFuture {
            Box::pin(std::future::ready((|| {
                Ok(Resolution::new(format!("beat-{}", c.now().get()), "text/plain"))
            })()))
        }
    }

    fn marker_cell(tick: i64) -> Cell {
        Cell::deferred_on(
            Span::instant(Tick::new(tick)),
            Recipe {
                resolver: ResolverId::new("marker"),
                params: serde_json::Value::Null,
                query: ContextQuery::default(),
                fallback: Fallback::Skip,
            },
            TrackId::solo(),
            PrincipalId::beat(),
        )
    }

    /// A resolver that commits a fixed, valid ABC tune (mime `text/vnd.abc`) — the
    /// render-cue tests need a real ABC cell to cross the barrier.
    struct ValidAbc;
    impl Resolver for ValidAbc {
        fn id(&self) -> ResolverId {
            ResolverId::new("valid_abc")
        }
        fn estimate_cost(&self, _p: &serde_json::Value, _c: &dyn ResolverCtx) -> Duration {
            Duration::ZERO
        }
        fn compute_basis(&self, _p: &serde_json::Value, _c: &dyn ResolverCtx) -> ContextHash {
            ContextHash::of(b"stable")
        }
        fn resolve(
            &self,
            _p: &serde_json::Value,
            _c: &dyn ResolverCtx,
        ) -> kaijutsu_hyoushigi::ResolveFuture {
            Box::pin(std::future::ready((|| {
                Ok(Resolution::new(b"X:1\nK:C\nCDEF|\n".to_vec(), "text/vnd.abc"))
            })()))
        }
    }

    async fn fresh_kernel_and_docs() -> (Arc<Kernel>, SharedBlockStore) {
        let kernel = Arc::new(Kernel::new_ephemeral("test").await);
        // lost+found and score contexts answer to the only live root's console.
        kernel.kernel_db().lock().seed_test_root_console().unwrap();
        let bus: SharedBlockFlowBus = Arc::new(FlowBus::new(256));
        let documents: SharedBlockStore =
            Arc::new(BlockStore::with_flows(PrincipalId::new(), bus));
        (kernel, documents)
    }

    /// Pre-arm a context's timeline with marker cells at ticks `1..=count`. Clock
    /// margin 0 so committing a cell coincides with the playhead reaching its
    /// tick. Pre-arming wins (the scheduler's arm() is idempotent).
    fn preseed_markers(kernel: &Kernel, ctx: ContextId, count: i64) {
        let tl = kernel.arm_timeline(
            ctx,
            TickClock { ticks_per_sec: 1.0, safety_factor: 1.0, commit_margin: TickDelta::new(0) },
            Tick::ZERO,
        );
        let mut g = tl.lock();
        g.register_resolver(Box::new(Marker));
        for t in 1..=count {
            g.schedule(marker_cell(t)).unwrap();
        }
    }

    /// Arm `track` with commit_margin=0 and `count` marker cells (call before `attach`).
    fn arm_track_with_markers(kernel: &Kernel, track: &TrackId, count: i64) {
        let tl = kernel.arm_track_timeline(
            track.clone(),
            TickClock { ticks_per_sec: 1.0, safety_factor: 1.0, commit_margin: TickDelta::new(0) },
            Tick::ZERO,
        );
        let mut g = tl.lock();
        g.register_resolver(Box::new(Marker));
        for t in 1..=count {
            g.schedule(marker_cell(t)).unwrap();
        }
    }

    fn slow_policy() -> BeatPolicy {
        BeatPolicy {
            period: Duration::from_secs(1),
            beats_per_phrase: 1_000_000,
        }
    }

    fn slow_attachment() -> Attachment {
        Attachment {
            wakeup: Cadence::new(1_000_000),
            rotate: None,
            ooda_armed: true,
            pulse: 0,
        }
    }

    fn contents(documents: &SharedBlockStore, ctx: ContextId) -> Vec<String> {
        documents
            .block_snapshots(ctx)
            .unwrap()
            .into_iter()
            .map(|b| b.content)
            .collect()
    }

    /// `snapshot_tracks` (the `listTracks` wire answer) reports the scheduler's
    /// in-memory truth: track identity, score context, transport state, live
    /// playhead, tempo, and the attachment roster — sorted by id for a stable
    /// wire order.
    #[tokio::test]
    async fn snapshot_tracks_reports_live_in_memory_state() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        assert!(sched.snapshot_tracks().is_empty(), "no tracks yet");

        let base = Instant::now();
        // Two tracks, attached out of name order to prove the sort.
        let zither = TrackId::new("zither").unwrap();
        let bass = TrackId::new("bass").unwrap();
        arm_track_with_markers(&kernel, &zither, 3);
        arm_track_with_markers(&kernel, &bass, 3);
        sched.attach(zither.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        let ctx2 = ContextId::new();
        documents.create_document(ctx2, DocumentKind::Conversation, None).unwrap();
        sched.attach(bass.clone(), ctx2, slow_attachment(), slow_policy()).unwrap();

        let snap = sched.snapshot_tracks();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].id, bass, "sorted by id for a stable wire order");
        assert_eq!(snap[1].id, zither);

        let b = &snap[0];
        assert_eq!(b.score_context, sched.score_context(&bass));
        assert!(!b.playing, "a track is created stopped");
        assert_eq!(b.playhead, 0, "no beats yet");
        assert_eq!(b.period, Duration::from_secs(1), "slow_policy period");
        assert_eq!(b.clock_kind, "system");
        assert_eq!(b.attached, vec![ctx2], "the roster");
        assert_eq!(b.last_epoch_ns, 0, "never fired");

        // Play + beat: the snapshot follows the LIVE playhead (the persisted
        // row would still say 0 here — that lag is why the wire reads memory).
        sched.play(&bass, base);
        sched.fire_due(base + Duration::from_secs(1));
        let snap = sched.snapshot_tracks();
        let b = &snap[0];
        assert!(b.playing);
        assert!(b.playhead > 0, "playhead advanced in memory: {}", b.playhead);
        assert_eq!(b.beat_count, 1);
        assert!(b.last_epoch_ns > 0, "epoch latched on the beat");
    }

    fn capture_batch(window_start_ns: u64, window_end_ns: u64, epochs: &[u64]) -> Vec<u8> {
        let batch = kaijutsu_audio::CaptureBatch {
            v: kaijutsu_audio::MIDI_CAPTURE_VERSION,
            window_start_ns,
            window_end_ns,
            events: epochs
                .iter()
                .map(|&e| kaijutsu_audio::CaptureEvent {
                    epoch_ns: e,
                    source: "24:0".into(),
                    bytes: vec![0x90, 60, 100],
                })
                .collect(),
            lost: 0,
            ext: serde_json::Map::new(),
        };
        batch.to_json_bytes().unwrap()
    }

    #[tokio::test]
    async fn commit_capture_lands_annotated_block_in_score_context() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let track_id = TrackId::new("ear").unwrap();
        arm_track_with_markers(&kernel, &track_id, 3);
        sched.attach(track_id.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        let score = sched.score_context(&track_id);
        let played_by = PrincipalId::new();

        let payload = capture_batch(1_000, 2_000, &[1_100, 1_500]);
        let id = sched.commit_capture(ctx, payload, played_by).unwrap();

        let blocks = documents.block_snapshots(score).unwrap();
        assert_eq!(blocks.len(), 1, "one block per batch");
        let b = &blocks[0];
        assert_eq!(b.id, id, "reply carries the landed block id");
        assert_eq!(b.id.principal_id, played_by, "played_by = the shipping caller");
        assert_eq!(b.tick, Some(Tick::new(0)), "stopped track → frozen playhead");
        assert_eq!(b.track.as_ref(), Some(&track_id));
        assert!(b.ephemeral, "a score record, not a conversation turn");
        assert_ne!(b.content_type, ContentType::Abc, "not notation");

        // The stored record parses back and carries its quantization anchor.
        let back = kaijutsu_audio::CaptureBatch::parse(b.content.as_bytes()).unwrap();
        assert_eq!(back.events.len(), 2, "events survive the annotate round-trip");
        let q = &back.ext["quantize"];
        assert_eq!(q["rolling"], serde_json::json!(false), "no rolling grid yet");
        assert_eq!(q["anchor_tick"], serde_json::json!(0));
        assert_eq!(q["ticks_per_beat"], serde_json::json!(1));

        // Invisible to the notation consumers — score first, perception later.
        let heard = heard_json(&blocks, Tick::new(10), TickDelta::new(100));
        assert_eq!(heard, "[]", "KJ_HEARD stays notation-pure: {heard}");
        let (cells, heard) = sched.reconstruct_score_cells(score, &track_id);
        assert!(
            cells.is_empty() && heard.len() == 0,
            "timeline reconstruction ignores capture blocks"
        );
    }

    /// While the clock rolls, the batch's window quantizes against the live
    /// anchor: the last beat's (playhead, wallclock) pair + the period.
    #[tokio::test]
    async fn commit_capture_quantizes_against_the_rolling_anchor() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let track_id = TrackId::new("ear").unwrap();
        arm_track_with_markers(&kernel, &track_id, 3);
        sched.attach(track_id.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        let score = sched.score_context(&track_id);

        // One real beat: playhead 0→1, last_epoch_ns latched from wallclock.
        let base = Instant::now();
        sched.play(&track_id, base);
        sched.fire_due(base + Duration::from_secs(1));
        let snap = sched.snapshot_tracks();
        let anchor_ns = snap[0].last_epoch_ns;
        assert!(anchor_ns > 0, "the beat latched an epoch anchor");
        assert_eq!(snap[0].playhead, 1);

        // Window opens 2.4 beats after the anchor (period = 1s): rounds to +2.
        let start = anchor_ns + 2_400_000_000;
        let payload = capture_batch(start, start + 1_000_000_000, &[start + 1_000]);
        let played_by = PrincipalId::new();
        let id = sched.commit_capture(ctx, payload, played_by).unwrap();

        // Find by the returned id — the beat also materialized marker cells
        // into this score context, so content-type sniffing is ambiguous.
        let blocks = documents.block_snapshots(score).unwrap();
        let b = blocks.iter().find(|b| b.id == id).expect("the capture block");
        assert_eq!(b.tick, Some(Tick::new(3)), "playhead 1 + round(2.4) beats");
        let back = kaijutsu_audio::CaptureBatch::parse(b.content.as_bytes()).unwrap();
        let q = &back.ext["quantize"];
        assert_eq!(q["rolling"], serde_json::json!(true));
        assert_eq!(q["anchor_tick"], serde_json::json!(1));
        assert_eq!(q["anchor_epoch_ns"], serde_json::json!(anchor_ns));
    }

    /// Refusals are loud and land nothing: an unattached context, a malformed
    /// batch, and an unknown record version each return `Err` with the reason.
    #[tokio::test]
    async fn commit_capture_refuses_unattached_and_malformed() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let played_by = PrincipalId::new();

        // Not attached to any track.
        let err = sched
            .commit_capture(ctx, capture_batch(0, 10, &[5]), played_by)
            .unwrap_err();
        assert!(err.contains("not attached"), "names the refusal: {err}");

        // Attached, but the payload is garbage.
        let track_id = TrackId::new("ear").unwrap();
        arm_track_with_markers(&kernel, &track_id, 3);
        sched.attach(track_id.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        let err = sched
            .commit_capture(ctx, b"not json".to_vec(), played_by)
            .unwrap_err();
        assert!(err.contains("rejected"), "malformed batch is refused: {err}");

        // Nothing landed in the score context either way.
        let score = sched.score_context(&track_id);
        assert!(documents.block_snapshots(score).unwrap().is_empty());
    }

    #[tokio::test]
    async fn commit_capture_follows_a_reattach_move() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let a = TrackId::new("ear-a").unwrap();
        let b = TrackId::new("ear-b").unwrap();
        arm_track_with_markers(&kernel, &a, 3);
        arm_track_with_markers(&kernel, &b, 3);
        sched.attach(a.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        sched.attach(b.clone(), ctx, slow_attachment(), slow_policy()).unwrap();

        let id = sched
            .commit_capture(ctx, capture_batch(0, 10, &[5]), PrincipalId::new())
            .expect("capture commits against the moved-to track");
        let on_b = documents.block_snapshots(sched.score_context(&b)).unwrap();
        assert!(on_b.iter().any(|blk| blk.id == id), "lands on the NEW track's score");
        assert!(
            documents.block_snapshots(sched.score_context(&a)).unwrap().is_empty(),
            "the old track's score receives nothing"
        );
    }

    fn epoch_now_ns() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
    }

    /// `kj transport clock`: switching drivers preserves the period, reports
    /// through the snapshot, is idempotent, and estimates only bite when the
    /// track is modeled.
    #[tokio::test]
    async fn set_clock_switches_driver_and_estimates_slave_it() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let track_id = TrackId::new("slaved").unwrap();
        arm_track_with_markers(&kernel, &track_id, 3);
        sched.attach(track_id.clone(), ctx, slow_attachment(), slow_policy()).unwrap();

        // System clock: an estimate is ignored (ambient sense, not slaved).
        sched.apply_clock_estimate(ctx, 8.0, 2.4, epoch_now_ns(), "24:0");
        let snap = sched.snapshot_tracks();
        assert_eq!(snap[0].clock_kind, "system");
        assert_eq!(snap[0].period, Duration::from_secs(1), "unchanged");

        // Switch to modeled: period carries over, kind flips + persists.
        sched.set_clock(&track_id, ClockKind::Modeled);
        let snap = sched.snapshot_tracks();
        assert_eq!(snap[0].clock_kind, "modeled");
        assert_eq!(snap[0].period, Duration::from_secs(1), "period carried over");

        // Now an estimate bites — slew-limited (max 5% per reference).
        sched.apply_clock_estimate(ctx, 8.0, 2.4, epoch_now_ns(), "24:0");
        let snap = sched.snapshot_tracks();
        assert_eq!(snap[0].period, Duration::from_millis(950), "1000 ms − 5%");

        // Idempotent same-kind set keeps the slewed state.
        sched.set_clock(&track_id, ClockKind::Modeled);
        assert_eq!(sched.snapshot_tracks()[0].period, Duration::from_millis(950));

        // Back to system: the last modeled tempo freezes in.
        sched.set_clock(&track_id, ClockKind::System);
        let snap = sched.snapshot_tracks();
        assert_eq!(snap[0].clock_kind, "system");
        assert_eq!(snap[0].period, Duration::from_millis(950));
    }

    /// Estimate hygiene: unattached senders and stale stamps are dropped
    /// without panic or effect.
    #[tokio::test]
    async fn clock_estimates_from_strangers_and_the_past_are_dropped() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());

        // Unattached sender: nothing to resolve, no panic.
        sched.apply_clock_estimate(ContextId::new(), 1.0, 2.0, epoch_now_ns(), "24:0");

        let track_id = TrackId::new("slaved").unwrap();
        arm_track_with_markers(&kernel, &track_id, 3);
        sched.attach(track_id.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        sched.set_clock(&track_id, ClockKind::Modeled);

        // A stamp 10 s in the past is stale — dropped, period untouched.
        sched.apply_clock_estimate(ctx, 8.0, 2.4, epoch_now_ns() - 10_000_000_000, "24:0");
        assert_eq!(sched.snapshot_tracks()[0].period, Duration::from_secs(1));
    }

    /// An estimate steers the track its sender is attached to, and no other.
    #[tokio::test]
    async fn a_clock_estimate_steers_only_its_senders_track() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let mut slaved = Vec::new();
        for name in ["one", "two"] {
            let ctx = ContextId::new();
            documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
            let track = TrackId::new(name).unwrap();
            arm_track_with_markers(&kernel, &track, 3);
            sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
            sched.set_clock(&track, ClockKind::Modeled);
            slaved.push((track, ctx));
        }
        let period = |sched: &BeatScheduler, track: &TrackId| {
            sched.snapshot_tracks().into_iter().find(|s| &s.id == track).unwrap().period
        };

        for (turn, (track, ctx)) in slaved.iter().enumerate() {
            sched.apply_clock_estimate(*ctx, 8.0, 2.4, epoch_now_ns(), "24:0");
            assert_ne!(period(&sched, track), Duration::from_secs(1), "{track:?} takes its sender's tempo");
            for (other, _) in &slaved[turn + 1..] {
                assert_eq!(period(&sched, other), Duration::from_secs(1), "{other:?} has heard nothing");
            }
        }
    }

    #[tokio::test]
    async fn modeled_clock_play_and_rearm_land_on_the_masters_grid() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let track = TrackId::solo();
        arm_track_with_markers(&kernel, &track, 5);
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();

        // Anchor a 500ms-period ModeledClock directly (bypassing the real-time
        // `apply_clock_estimate` path for a deterministic test): master beat
        // 4.25 was true at `t0` — mirrors clock.rs's own
        // `modeled_fires_on_the_masters_integer_beats`, whose next integer
        // beats land at t0+375ms, then t0+875ms, ...
        let t0 = Instant::now();
        let mut mc = ModeledClock::new(Duration::from_millis(500));
        mc.apply_estimate(4.25, 2.0, t0);
        sched.tracks.get_mut(&track).unwrap().clock = ClockSourceKind::Modeled(mc);

        // `play` must ask the clock, not assume `now + period` (t0+500ms,
        // OFF the master's grid).
        sched.play(&track, t0);
        assert_eq!(
            sched.next_wake(),
            Some(t0 + Duration::from_millis(375)),
            "play lands on the master's grid, not a naive now+period"
        );

        // Fire that beat, then force a scheduler stall well beyond the
        // GRID_RESEED_AFTER_PERIODS cap (2 * 500ms = 1s): due at t0+375ms,
        // actually processed at t0+2125ms (1.75s late). This triggers a grid
        // RE-SEED (`scheduled = now`) at an instant that is NOT on the
        // anchor's integer-beat grid (t0+2125ms is master beat 8.5, not a
        // whole beat) — so the re-arm's `next_fire` call must re-derive the
        // true next beat (t0+2375ms) rather than a bare `scheduled + period`
        // (t0+2125ms + 500ms = t0+2625ms), which would drift 250ms off the
        // master's actual grid. That drift is exactly the bug this closes.
        sched.fire_due(t0 + Duration::from_millis(2125));
        assert_eq!(
            sched.next_wake(),
            Some(t0 + Duration::from_millis(2375)),
            "re-arm re-locks to the master's true next beat after a reseed, \
             not a bare scheduled+period"
        );
    }

    /// Playing drives one ticked block per beat in tick order; attaching alone
    /// produces nothing (track created stopped); detach halts.
    #[tokio::test]
    async fn play_produces_ticked_blocks_in_order_arm_is_stopped() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let track_id = TrackId::solo();
        arm_track_with_markers(&kernel, &track_id, 5);

        // Attached but not played: track created stopped → no heap entry, no blocks.
        sched.attach(track_id.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        let score = sched.score_context(&track_id);
        assert!(sched.next_wake().is_none(), "attach alone schedules nothing (track stopped)");
        let out = sched.fire_due(base + Duration::from_secs(1));
        assert!(out.fired.is_empty());
        assert_eq!(contents(&documents, score).len(), 0);

        // Play: now it beats — the score materializes into the track's score context.
        sched.play(&track_id, base);
        for i in 1..=5 {
            let out = sched.fire_due(base + Duration::from_secs(i));
            sched.flush_materializer();
            assert_eq!(out.fired, vec![ctx], "beat {i}");
            assert_eq!(contents(&documents, score).len(), i as usize);
        }
        assert_eq!(
            contents(&documents, score),
            vec!["beat-1", "beat-2", "beat-3", "beat-4", "beat-5"],
        );

        // Detach: the context is removed; the track clock keeps running but fires
        // no contexts. This is `disarm` in the old API — now explicit with track.
        sched.detach(&track_id, ctx);
        let out = sched.fire_due(base + Duration::from_secs(6));
        assert!(out.fired.is_empty(), "detached → context no longer fires");
    }

    #[tokio::test]
    async fn grid_rearm_anchors_on_scheduled_not_actual_wakeup() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let track = TrackId::solo();
        arm_track_with_markers(&kernel, &track, 5);
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();

        let base = Instant::now();
        sched.play(&track, base);
        assert_eq!(sched.next_wake(), Some(base + Duration::from_secs(1)));

        // Woken 300ms late — within the 2-period cap, so no re-seed.
        sched.fire_due(base + Duration::from_millis(1300));
        assert_eq!(
            sched.next_wake(),
            Some(base + Duration::from_secs(2)),
            "re-arm is scheduled(+1s) + period, not the late actual wakeup(+1.3s) + period"
        );
    }

    /// Lateness within the cap `(0, GRID_RESEED_AFTER_PERIODS]` periods is bounded
    /// catch-up: the SAME `fire_due` call pops and fires every beat the grid now
    /// owes, in one pass, without re-seeding.
    #[tokio::test]
    async fn moderate_lateness_catches_up_within_cap_in_one_call() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let track = TrackId::solo();
        arm_track_with_markers(&kernel, &track, 5);
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();

        let base = Instant::now();
        sched.play(&track, base); // first entry due at base+1s

        // Woken 2.5s after play — 1.5s late against the first deadline, within
        // the 2-period cap: both owed beats fire in this one call.
        let out = sched.fire_due(base + Duration::from_millis(2500));
        assert_eq!(out.fired, vec![ctx, ctx], "two beats caught up in one call");
        assert_eq!(sched.snapshot_tracks()[0].beat_count, 2);
        assert_eq!(
            sched.next_wake(),
            Some(base + Duration::from_secs(3)),
            "caught up to scheduled+period, never re-seeded"
        );
    }

    /// Beyond the cap, catching up is not worth it: the grid gives up and
    /// re-seeds at the actual wakeup, firing exactly ONE beat no matter how long
    /// the stall — missed beats are missed (the metronome's own stance, not a
    /// silent unbounded catch-up burst).
    #[tokio::test]
    async fn stalled_wakeup_reseeds_grid_and_fires_once() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let track = TrackId::solo();
        arm_track_with_markers(&kernel, &track, 5);
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();

        let base = Instant::now();
        sched.play(&track, base); // first entry due at base+1s

        // 9s late against the first deadline — way past the 2-period cap.
        let out = sched.fire_due(base + Duration::from_secs(10));
        assert_eq!(
            out.fired,
            vec![ctx],
            "only ONE beat fires despite the huge gap — the grid re-seeded instead of \
             bursting through 9 owed beats"
        );
        assert_eq!(sched.snapshot_tracks()[0].beat_count, 1);
        assert_eq!(
            sched.next_wake(),
            Some(base + Duration::from_secs(11)),
            "re-seeded at the actual wakeup (+10s), not caught up from the stale deadline"
        );
    }

    /// `KJ_EPOCH_NS`/`BeatSync.epoch_ns` is the beat's SCHEDULED wallclock, not
    /// the actual-wakeup one: firing 800ms late (still within the catch-up cap)
    /// must back-date the stamp by ~0.8s off a raw `SystemTime::now()` reading
    /// taken just before the fire.
    #[tokio::test]
    async fn beat_epoch_is_backdated_to_the_scheduled_instant() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let track = TrackId::solo();
        arm_track_with_markers(&kernel, &track, 2);
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();

        let base = Instant::now();
        sched.play(&track, base); // first entry due at base+1s

        let wall_before_ns = epoch_now_ns();
        // 800ms late — within the cap, so the scheduled instant (base+1s) is
        // still what's latched; the epoch should trail the raw read by ~0.8s.
        sched.fire_due(base + Duration::from_millis(1800));
        let epoch_ns = sched.snapshot_tracks()[0].last_epoch_ns;

        let backdate_ns = wall_before_ns.saturating_sub(epoch_ns);
        // ~800ms of backdating, with generous slack for the two SystemTime
        // reads' own scheduling overhead.
        assert!(
            (700_000_000..=950_000_000).contains(&backdate_ns),
            "epoch should be backdated by ~0.8s of scheduler lateness, got {backdate_ns}ns"
        );
    }

    /// [`ValidAbc`] that says it takes ten seconds, so its work starts before
    /// the commit deadline.
    struct SlowValidAbc;
    impl Resolver for SlowValidAbc {
        fn id(&self) -> ResolverId {
            ValidAbc.id()
        }
        fn estimate_cost(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> Duration {
            Duration::from_secs(10)
        }
        fn compute_basis(&self, p: &serde_json::Value, c: &dyn ResolverCtx) -> ContextHash {
            ValidAbc.compute_basis(p, c)
        }
        fn resolve(&self, p: &serde_json::Value, c: &dyn ResolverCtx) -> kaijutsu_hyoushigi::ResolveFuture {
            ValidAbc.resolve(p, c)
        }
    }

    /// A cell committed ahead of the playhead is sent with the time still to
    /// go until its tick, so a player sounds it on the beat.
    #[tokio::test]
    async fn a_cell_committed_ahead_is_cued_with_its_lead() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let track = TrackId::solo();
        let tl = kernel.arm_track_timeline(
            track.clone(),
            TickClock { ticks_per_sec: 1.0, safety_factor: 1.0, commit_margin: TickDelta::new(2) },
            Tick::ZERO,
        );
        {
            let mut g = tl.lock();
            g.register_resolver(Box::new(SlowValidAbc));
            g.schedule(Cell::deferred_on(
                Span::instant(Tick::new(5)),
                Recipe {
                    resolver: ResolverId::new("valid_abc"),
                    params: serde_json::Value::Null,
                    query: ContextQuery::default(),
                    fallback: Fallback::Skip,
                },
                track.clone(),
                PrincipalId::beat(),
            ))
            .unwrap();
        }
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        let mut sub = kernel.block_flows().subscribe("block.render_cue");

        sched.play(&track, base);
        // Beats 1 to 4: the cell at tick 5 commits before the playhead reaches it.
        let msg = (1..5)
            .find_map(|beat| {
                sched.fire_due(base + Duration::from_secs(beat));
                sched.flush_materializer();
                sub.try_recv()
            })
            .expect("the cell commits ahead and is cued");
        let BlockFlow::RenderCue { cue, .. } = msg.payload else { panic!("expected a render cue") };
        assert_eq!(cue.onset_beat, Some(5.0));
        // Tick 5 is five one-second beats after `base`; the cue was sent at
        // some real instant after `base`.
        assert!(
            cue.lead > Duration::from_secs(4) && cue.lead <= Duration::from_secs(5),
            "lead {:?}",
            cue.lead
        );
    }

    #[tokio::test]
    async fn crossing_an_abc_cell_publishes_a_render_cue() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();

        let track = TrackId::solo();
        // Arm the track with a DEFERRED cell + a resolver that commits valid ABC;
        // resolving commits it Concrete AND stores its bytes in CAS, so the
        // publish path's `retrieve` finds them (commit-margin 0 → the cell commits
        // when the playhead reaches its tick).
        let tl = kernel.arm_track_timeline(
            track.clone(),
            TickClock { ticks_per_sec: 1.0, safety_factor: 1.0, commit_margin: TickDelta::new(0) },
            Tick::ZERO,
        );
        {
            let mut g = tl.lock();
            g.register_resolver(Box::new(ValidAbc));
            g.schedule(Cell::deferred_on(
                Span::instant(Tick::new(1)),
                Recipe {
                    resolver: ResolverId::new("valid_abc"),
                    params: serde_json::Value::Null,
                    query: ContextQuery::default(),
                    fallback: Fallback::Skip,
                },
                track.clone(),
                PrincipalId::beat(),
            ))
            .unwrap();
        }
        // What ValidAbc resolves to, at the track's one beat per second.
        let abc = "X:1\nQ:1/4=60\nK:C\nCDEF|\n";

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        let score = sched.score_context(&track);

        // Subscribe BEFORE playing: the sink-dependency gate needs an active
        // receiver on the topic, and the FlowBus is a live broadcast.
        let mut sub = kernel.block_flows().subscribe("block.render_cue");

        sched.play(&track, base);
        sched.fire_due(base + Duration::from_secs(1)); // playhead reaches tick 1
        sched.flush_materializer();

        let msg = sub
            .try_recv()
            .expect("a RenderCue must be published for the crossed ABC cell");
        match msg.payload {
            BlockFlow::RenderCue { context_id, cue } => {
                assert_eq!(context_id, score, "cue is keyed by the track's score context");
                assert_eq!(cue.mime, kaijutsu_audio::ABC_MIME, "ABC cue mime");
                assert!(cue.epoch_ns > 0, "a render cue is stamped with its emission wallclock");
                assert_eq!(
                    cue.onset_beat,
                    Some(1.0),
                    "onset_beat matches the committed cell's Tick (1 tick == 1 beat)"
                );
                match cue.payload {
                    kaijutsu_audio::CuePayload::Inline(bytes) => {
                        assert_eq!(bytes, abc.as_bytes(), "the resolved ABC rides inline, at the track's tempo");
                    }
                    other => panic!("expected Inline payload, got {other:?}"),
                }
            }
            other => panic!("expected RenderCue, got {other:?}"),
        }
    }

    /// Commits the ABC named in its params.
    struct GivenAbc;
    impl Resolver for GivenAbc {
        fn id(&self) -> ResolverId { ResolverId::new("given_abc") }
        fn estimate_cost(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> Duration { Duration::ZERO }
        fn compute_basis(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> ContextHash { ContextHash::of(b"stable") }
        fn resolve(&self, params: &serde_json::Value, _: &dyn ResolverCtx) -> kaijutsu_hyoushigi::ResolveFuture {
            let abc = params.as_str().unwrap().to_string();
            Box::pin(std::future::ready(Ok(Resolution::new(abc, "text/vnd.abc"))))
        }
    }

    /// Microseconds per quarter note named by a MIDI event or file.
    fn midi_tempo(bytes: &[u8]) -> u32 {
        let at = bytes.windows(3).position(|w| w == [0xFF, 0x51, 0x03]).expect("a tempo");
        u32::from_be_bytes([0, bytes[at + 3], bytes[at + 4], bytes[at + 5]])
    }

    #[tokio::test]
    async fn a_phrase_without_a_tempo_plays_at_the_tracks_tempo() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let track = TrackId::solo();
        let timeline = kernel.arm_track_timeline(
            track.clone(),
            TickClock { ticks_per_sec: 1.0, safety_factor: 1.0, commit_margin: TickDelta::new(0) },
            Tick::ZERO,
        );
        let plain = "X:1\nL:1/4\nK:C\nCDEF|\n";
        let named = "X:1\nL:1/4\nQ:1/4=150\nK:C\nCDEF|\n";
        {
            let mut g = timeline.lock();
            g.register_resolver(Box::new(GivenAbc));
            for (tick, abc) in [(1, plain), (2, named), (3, plain)] {
                g.schedule(Cell::deferred_on(
                    Span::instant(Tick::new(tick)),
                    Recipe {
                        resolver: ResolverId::new("given_abc"),
                        params: serde_json::json!(abc),
                        query: ContextQuery::default(),
                        fallback: Fallback::Skip,
                    },
                    track.clone(),
                    PrincipalId::beat(),
                ))
                .unwrap();
            }
        }
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        // 90 BPM.
        let period = Duration::from_micros(666_666);
        let policy = BeatPolicy { period, beats_per_phrase: 1_000_000 };
        sched.attach(track.clone(), ctx, slow_attachment(), policy).unwrap();
        let score = sched.score_context(&track);
        let mut sub = kernel.block_flows().subscribe("block.render_cue");
        let base = Instant::now();
        sched.play(&track, base);
        sched.fire_due(base + period);
        sched.flush_materializer();
        sched.fire_due(base + period * 2);
        sched.flush_materializer();
        sched.set_tempo(&track, Duration::from_millis(500));
        sched.fire_due(base + period * 3);
        sched.flush_materializer();

        let mut cues = Vec::new();
        while let Some(msg) = sub.try_recv() {
            if let BlockFlow::RenderCue { cue, .. } = msg.payload
                && let kaijutsu_audio::CuePayload::Inline(bytes) = cue.payload
            {
                cues.push(String::from_utf8(bytes).unwrap());
            }
        }
        // What a sink reads from each cue, as it parses it.
        let played: Vec<u32> = cues
            .iter()
            .map(|abc| {
                let tune = kaijutsu_abc::parse(abc).value.remove(0);
                let events = kaijutsu_abc::midi::events(&tune, &Default::default());
                midi_tempo(&events.iter().find(|e| e.data.starts_with(&[0xFF, 0x51])).unwrap().data)
            })
            .collect();
        assert_eq!(played, [666_666, 400_000, 500_000], "live playback: {cues:?}");

        let stored: Vec<u32> = documents
            .block_snapshots(score)
            .unwrap()
            .iter()
            .filter(|b| b.role == kaijutsu_types::Role::Asset)
            .map(|b| {
                let hash = b.content.parse().unwrap();
                midi_tempo(&kaijutsu_cas::ContentStore::retrieve(kernel.cas().as_ref(), &hash).unwrap().unwrap())
            })
            .collect();
        assert_eq!(stored, [666_666, 400_000, 500_000], "stored artifacts");
    }

    /// A resolver that commits a fixed, structurally-valid Shape A clip record
    /// (mime `application/vnd.kaijutsu.clip+json`) — the R3 crossing test needs
    /// a real clip cell to cross the barrier.
    struct ValidClip;
    impl ValidClip {
        fn record() -> String {
            let media = kaijutsu_cas::ContentHash::from_data(b"clip-media-bytes");
            format!(r#"{{"v":1,"media":"{media}","mime":"audio/wav","label":"rimshot"}}"#)
        }
    }
    impl Resolver for ValidClip {
        fn id(&self) -> ResolverId {
            ResolverId::new("valid_clip")
        }
        fn estimate_cost(&self, _p: &serde_json::Value, _c: &dyn ResolverCtx) -> Duration {
            Duration::ZERO
        }
        fn compute_basis(&self, _p: &serde_json::Value, _c: &dyn ResolverCtx) -> ContextHash {
            ContextHash::of(b"valid-clip")
        }
        fn resolve(
            &self,
            _p: &serde_json::Value,
            _c: &dyn ResolverCtx,
        ) -> kaijutsu_hyoushigi::ResolveFuture {
            Box::pin(std::future::ready((|| {
                Ok(Resolution::new(Self::record(), kaijutsu_audio::CLIP_MIME))
            })()))
        }
    }

    #[tokio::test]
    async fn crossing_a_clip_cell_publishes_a_render_cue() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();

        let track = TrackId::solo();
        let tl = kernel.arm_track_timeline(
            track.clone(),
            TickClock { ticks_per_sec: 1.0, safety_factor: 1.0, commit_margin: TickDelta::new(0) },
            Tick::ZERO,
        );
        {
            let mut g = tl.lock();
            g.register_resolver(Box::new(ValidClip));
            g.schedule(Cell::deferred_on(
                Span::instant(Tick::new(1)),
                Recipe {
                    resolver: ResolverId::new("valid_clip"),
                    params: serde_json::Value::Null,
                    query: ContextQuery::default(),
                    fallback: Fallback::Skip,
                },
                track.clone(),
                PrincipalId::beat(),
            ))
            .unwrap();
        }

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        let score = sched.score_context(&track);

        let mut sub = kernel.block_flows().subscribe("block.render_cue");

        sched.play(&track, base);
        sched.fire_due(base + Duration::from_secs(1)); // playhead reaches tick 1
        sched.flush_materializer();

        let msg = sub
            .try_recv()
            .expect("a RenderCue must be published for the crossed clip cell");
        match msg.payload {
            BlockFlow::RenderCue { context_id, cue } => {
                assert_eq!(context_id, score, "cue is keyed by the track's score context");
                assert_eq!(cue.mime, kaijutsu_audio::CLIP_MIME, "clip cue mime");
                assert!(cue.epoch_ns > 0, "a render cue is stamped with its emission wallclock");
                assert_eq!(
                    cue.onset_beat,
                    Some(1.0),
                    "onset_beat matches the committed cell's Tick (1 tick == 1 beat)"
                );
                match cue.payload {
                    kaijutsu_audio::CuePayload::Inline(bytes) => {
                        assert_eq!(
                            bytes,
                            ValidClip::record().into_bytes(),
                            "the committed clip record rides inline; its media stays CAS"
                        );
                    }
                    other => panic!("expected Inline payload, got {other:?}"),
                }
            }
            other => panic!("expected RenderCue, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stop_publishes_a_render_flush_cue() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let track = TrackId::solo();
        arm_track_with_markers(&kernel, &track, 1);
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        let score = sched.score_context(&track);

        let mut sub = kernel.block_flows().subscribe("block.render_cue");
        sched.stop(&track);

        let msg = sub.try_recv().expect("stop must publish a flush cue");
        match msg.payload {
            BlockFlow::RenderCue { context_id, cue } => {
                assert_eq!(context_id, score, "flush is keyed by the track's score context");
                assert_eq!(cue.mime, kaijutsu_audio::RENDER_FLUSH_MIME, "flush cue mime");
                assert!(
                    matches!(cue.payload, kaijutsu_audio::CuePayload::Inline(ref b) if b.is_empty()),
                    "flush is a contentless directive cue",
                );
            }
            other => panic!("expected a flush RenderCue, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_rolling_clock_emits_beat_sync_references() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let track = TrackId::solo();
        arm_track_with_markers(&kernel, &track, 4);
        // slow_policy() → 1s period → 1.0 beats/sec (60 BPM).
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        let score = sched.score_context(&track);

        // Subscribe BEFORE playing — the sink-dependency gate needs a live receiver.
        let mut sub = kernel.block_flows().subscribe("block.beat_sync");

        let base = Instant::now();
        sched.play(&track, base);
        // Fire beats 1..8. The phasor free-runs between references, so the kernel
        // emits at a LOW rate: beat 1 (anchor) + beat 8 (BEAT_SYNC_EVERY), and
        // NOT the beats in between.
        for beat in 1..=8u64 {
            sched.fire_due(base + Duration::from_secs(beat));
        }

        let (ctx1, ref1) = match sub.try_recv().expect("beat 1 anchor reference").payload {
            BlockFlow::BeatSync { context_id, beat_ref } => (context_id, beat_ref),
            other => panic!("expected BeatSync, got {other:?}"),
        };
        assert_eq!(ctx1, score, "keyed by the track's score context");
        assert!((ref1.tempo_bps - 1.0).abs() < 1e-9, "60 BPM = 1 beat/sec, got {}", ref1.tempo_bps);

        // Beats 2..7 emit nothing (low-rate) — the next reference is beat 8.
        let (_ctx2, ref2) = match sub.try_recv().expect("beat 8 reference").payload {
            BlockFlow::BeatSync { context_id, beat_ref } => (context_id, beat_ref),
            other => panic!("expected the beat-8 BeatSync, got {other:?}"),
        };
        assert!((ref2.tempo_bps - 1.0).abs() < 1e-9);
        assert!(
            (ref2.beat - ref1.beat - 7.0).abs() < 1e-9,
            "references are 7 beats apart (beat 1 → beat 8): {} → {}",
            ref1.beat,
            ref2.beat,
        );

        // And nothing else was published in that window (no per-beat chatter).
        assert!(sub.try_recv().is_none(), "only beats 1 and 8 emit, not every beat");
    }

    /// A headless kernel (no sink subscribed on `block.beat_sync`) emits no beat
    /// references — the same sink-dependency gate as the render cue. No subscriber,
    /// no work.
    #[tokio::test]
    async fn no_subscriber_no_beat_sync() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let track = TrackId::solo();
        arm_track_with_markers(&kernel, &track, 2);
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();

        // Subscribe only AFTER the beat fires — the gate saw zero subscribers, so
        // nothing was published; this late subscriber receives nothing.
        let base = Instant::now();
        sched.play(&track, base);
        sched.fire_due(base + Duration::from_secs(1));

        let mut sub = kernel.block_flows().subscribe("block.beat_sync");
        assert!(
            sub.try_recv().is_none(),
            "no beat references should have been published without a subscriber",
        );
    }

    /// `set_tempo` re-slaves the armed track timeline's speculation `TickClock`
    /// (WI 2), not just the clock source — so a tempo change can't leave the lead
    /// stale and wedge the fallback.
    #[tokio::test]
    async fn set_tempo_reslaves_the_track_timeline_clock() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let track_id = TrackId::solo();
        // attach arms the track timeline from slow_policy()'s 1s period → 1 tick/sec.
        sched.attach(track_id.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        assert_eq!(
            kernel.track_timeline(&track_id).unwrap().lock().clock_for_test().ticks_per_sec,
            1.0,
            "armed at the 1s policy period",
        );

        // Quadruple the tempo (250 ms/beat): both the clock source AND the timeline's
        // speculation clock must move to 4 ticks/sec.
        sched.set_tempo(&track_id, Duration::from_millis(250));
        assert_eq!(
            kernel.track_timeline(&track_id).unwrap().lock().clock_for_test().ticks_per_sec,
            4.0,
            "set_tempo slaved the new TickClock down to the track timeline",
        );
    }

    /// SEV-1 (gemini-pro Stage-3 review): a cold restart must recover the
    /// **persisted** tempo + phrasing, not silently revert to the attaching
    /// context's [`BeatPolicy`] DTO (which defaults to 120 BPM). `set_tempo`
    /// persists the new period *precisely so a restart recovers it* — but `attach`
    /// armed the live clock + speculation timeline from the DTO, throwing the saved
    /// tempo away on the first re-attach. This persists a fast 240-BPM / 4-beat
    /// track, then re-attaches with the SLOW default policy and asserts the live
    /// clock came from the row, not the DTO.
    #[tokio::test]
    async fn attach_recovers_persisted_tempo_not_the_dto_policy() {
        let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;
        let track = TrackId::new("bass").unwrap();

        // A prior session saved a fast track: 250 ms/beat (240 BPM), 4-beat phrase.
        db.lock()
            .upsert_track(&PersistedTrack {
                track_id: "bass".to_string(),
                period_ms: 250,
                beats_per_phrase: 4,
                playhead_tick: None,
                playing: false,
                score_context_id: None,
                clock_kind: "system".to_string(),
            })
            .unwrap();

        // Restart: a fresh scheduler re-attaches with the SLOW default policy (1
        // s/beat, 1_000_000-beat phrase) — the DTO the Attach command carries, NOT
        // the saved tempo.
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();

        // The live clock and the armed speculation timeline both reflect the
        // PERSISTED 250 ms/beat → 4 ticks/sec, not the DTO's 1 s/beat → 1 tick/sec.
        let phrasing = sched.tracks.get(&track).expect("track exists").phrasing();
        assert_eq!(
            phrasing.period,
            Duration::from_millis(250),
            "restart recovers the persisted beat period, not the DTO default",
        );
        assert_eq!(
            phrasing.beats_per_phrase, 4,
            "restart recovers the persisted phrase length, not the DTO default",
        );
        assert_eq!(
            kernel.track_timeline(&track).unwrap().lock().clock_for_test().ticks_per_sec,
            4.0,
            "the speculation timeline is armed from the persisted period, not the DTO",
        );
    }

    /// Re-attach reconstructs the clock SOURCE from the persisted
    /// `clock_kind`. A `"system"` row re-arms a system clock (no regression). A
    /// `"modeled"` row names a driver M1 can't construct ([`ModeledClock`] is
    /// uninhabited until M3) — `attach` crashes loud rather than silently
    /// downgrading the clock to the system one (CLAUDE.md: crash over corruption).
    #[tokio::test]
    async fn attach_crashes_loud_on_an_unconstructable_clock_kind() {
        let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;

        // A persisted "modeled" row is legal since M3: it reconstructs a
        // free-running modeled clock at the persisted tempo (the anchor is
        // process-local; the observer re-locks it). This was the M1-era
        // crash case — its premise dissolved when ModeledClock got a body.
        db.lock()
            .upsert_track(&PersistedTrack {
                track_id: "bass".to_string(),
                period_ms: 250,
                beats_per_phrase: 4,
                playhead_tick: None,
                playing: false,
                score_context_id: None,
                clock_kind: "modeled".to_string(),
            })
            .unwrap();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let bass = TrackId::new("bass").unwrap();
        sched
            .attach(bass.clone(), ctx, slow_attachment(), slow_policy())
            .expect("a persisted modeled clock reconstructs free-running");
        let snap = sched.snapshot_tracks();
        assert_eq!(snap[0].clock_kind, "modeled");
        assert_eq!(snap[0].period, Duration::from_millis(250), "persisted tempo, not the DTO");

        // An UNKNOWN kind still crashes loud — no silent downgrade.
        db.lock()
            .upsert_track(&PersistedTrack {
                track_id: "keys".to_string(),
                period_ms: 250,
                beats_per_phrase: 4,
                playhead_tick: None,
                playing: false,
                score_context_id: None,
                clock_kind: "quantum-flux".to_string(),
            })
            .unwrap();
        let keys = TrackId::new("keys").unwrap();
        let ctx2 = ContextId::new();
        documents.create_document(ctx2, DocumentKind::Conversation, None).unwrap();
        let err = sched
            .attach(keys.clone(), ctx2, slow_attachment(), slow_policy())
            .expect_err("an unknown clock_kind must fail loud");
        assert!(
            err.contains("clock_kind") && err.contains("quantum-flux"),
            "the error names the unknown clock_kind, got: {err}"
        );
        assert!(
            !sched.tracks.contains_key(&keys),
            "a failed clock reconstruction leaves no half-armed track"
        );
    }

    /// Pause freezes the track playhead; resume picks up at +1 with no wall-clock
    /// catch-up, even after a long quiescent gap.
    #[tokio::test]
    async fn pause_freezes_and_resume_continues_at_plus_one() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let track_id = TrackId::solo();
        arm_track_with_markers(&kernel, &track_id, 5);
        sched.attach(track_id.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        let score = sched.score_context(&track_id);
        sched.play(&track_id, base);

        sched.fire_due(base + Duration::from_secs(1)); // tick 1
        sched.flush_materializer();
        sched.fire_due(base + Duration::from_secs(2)); // tick 2
        sched.flush_materializer();
        assert_eq!(contents(&documents, score), vec!["beat-1", "beat-2"]);

        // Pause; the stale heap entry fires once and is dropped — no advance.
        sched.pause(&track_id);
        sched.fire_due(base + Duration::from_secs(3));
        sched.flush_materializer();
        assert_eq!(contents(&documents, score).len(), 2, "paused → frozen");

        // Resume much later in wall-clock; the tick continues at 3, not jumping.
        sched.play(&track_id, base + Duration::from_secs(3600));
        sched.fire_due(base + Duration::from_secs(3601));
        sched.flush_materializer();
        assert_eq!(
            contents(&documents, score),
            vec!["beat-1", "beat-2", "beat-3"],
            "resume at +1, no catch-up for the hour spent paused"
        );
    }

    /// A second context attached to the same track mid-run also beats when the
    /// track fires. Both contexts share one clock domain (the track), so the
    /// second `play` call is a no-op (the track is already playing).
    #[tokio::test]
    async fn second_context_played_midrun_also_beats() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let a = ContextId::new();
        let b = ContextId::new();
        documents.create_document(a, DocumentKind::Conversation, None).unwrap();
        documents.create_document(b, DocumentKind::Conversation, None).unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let track_id = TrackId::solo();
        arm_track_with_markers(&kernel, &track_id, 5);
        sched.attach(track_id.clone(), a, slow_attachment(), slow_policy()).unwrap();
        let score = sched.score_context(&track_id);
        sched.play(&track_id, base);

        let out1 = sched.fire_due(base + Duration::from_secs(1));
        sched.flush_materializer();
        let out2 = sched.fire_due(base + Duration::from_secs(2));
        sched.flush_materializer();
        assert_eq!(out1.fired, vec![a]);
        assert_eq!(out2.fired, vec![a], "only a attached so far");
        // The score is the TRACK's — materialized once per beat regardless of how
        // many contexts are attached (the hoist; no per-producer double-emit).
        assert_eq!(contents(&documents, score).len(), 2);

        // Attach b to the already-playing track (same clock domain). `play` is a
        // no-op — the track is already running.
        sched.attach(track_id.clone(), b, slow_attachment(), slow_policy()).unwrap();
        sched.play(&track_id, base + Duration::from_secs(2));
        // Beat 3: BOTH a and b fire (the beat wakes every attached context); the
        // shared score advances by exactly one, not once per producer.
        let out3 = sched.fire_due(base + Duration::from_secs(3));
        sched.flush_materializer();
        assert!(
            out3.fired.contains(&a) && out3.fired.contains(&b),
            "both contexts fire on beat 3"
        );
        assert_eq!(contents(&documents, score).len(), 3, "shared score advanced once");
    }

    /// The wakeup cadence fires every N beats — but only while OODA is armed.
    /// `set_ooda(false)` suppresses it without touching the clock. The wakeup
    /// cadence moved from `BeatPolicy.ooda_every` onto `Attachment.wakeup`.
    #[tokio::test]
    async fn ooda_cadence_fires_every_n_beats_when_armed() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        kernel.arm_timeline(
            ctx,
            TickClock { ticks_per_sec: 1.0, safety_factor: 1.0, commit_margin: TickDelta::new(0) },
            Tick::ZERO,
        );

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let track_id = TrackId::solo();
        // wakeup every 3 beats (was `ooda_every: 3` on BeatPolicy).
        sched.attach(
            track_id.clone(),
            ctx,
            Attachment { wakeup: Cadence::new(3), rotate: None, ooda_armed: true, pulse: 0 },
            BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 1_000_000 },
        )
        .unwrap();
        sched.play(&track_id, base);

        let mut ooda_beats = Vec::new();
        for i in 1..=6 {
            let out = sched.fire_due(base + Duration::from_secs(i));
            if !out.ooda_due.is_empty() {
                ooda_beats.push(i);
            }
        }
        assert_eq!(ooda_beats, vec![3, 6], "OODA boundary every 3 beats while armed");

        // Disarm OODA: wakeup cadence boundaries no longer report due.
        sched.set_ooda(&track_id, ctx, false);
        let mut after = Vec::new();
        for i in 7..=12 {
            let out = sched.fire_due(base + Duration::from_secs(i));
            if !out.ooda_due.is_empty() {
                after.push(i);
            }
        }
        assert!(after.is_empty(), "OODA disarmed → no cadence fires (beat 9 would have)");
    }

    /// T3 (design-chameleon-batch1-f2-notation §16) — phrase boundaries are
    /// reported on `BeatOutcome.phrase_due` every `beats_per_phrase` beats. With
    /// `beats_per_phrase = 4`, beats 4, 8, 12 are phrase-due (and 1-3, 5-7, etc.
    /// are not). This is the observable seam for cue traps / quantized flush /
    /// standing per-phrase cells; unlike OODA, it is independent of the OODA arm.
    #[tokio::test]
    async fn phrase_boundaries_reported_every_beats_per_phrase() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        kernel.arm_timeline(
            ctx,
            TickClock { ticks_per_sec: 1.0, safety_factor: 1.0, commit_margin: TickDelta::new(0) },
            Tick::ZERO,
        );

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let track_id = TrackId::solo();
        // beats_per_phrase = 4; large wakeup so the OODA cadence never coincides.
        sched.attach(
            track_id.clone(),
            ctx,
            Attachment { wakeup: Cadence::new(1_000_000), rotate: None, ooda_armed: true, pulse: 0 },
            BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 4 },
        )
        .unwrap();
        sched.play(&track_id, base);

        let mut phrase_beats = Vec::new();
        for i in 1..=12 {
            let out = sched.fire_due(base + Duration::from_secs(i));
            if !out.phrase_due.is_empty() {
                assert_eq!(out.phrase_due, vec![ctx], "phrase_due names the context");
                phrase_beats.push(i);
            }
        }
        assert_eq!(
            phrase_beats,
            vec![4, 8, 12],
            "phrase boundary every 4 beats"
        );
    }

    /// At a rotate horizon the scheduler DETACHES the parent SYNCHRONOUSLY in
    /// `fire_due` — it reports `rotate_due` (NOT `ooda_due`, even when the OODA
    /// cadence coincides) and the parent does not fire again. This closes the
    /// stray-tick / double-fork race that an async disarm could not. In the new
    /// model, "retirement" is a synchronous detach (not just stop), and the
    /// track's clock KEEPS RUNNING — continuity is free.
    #[tokio::test]
    async fn rotate_horizon_retires_parent_synchronously() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        kernel.arm_timeline(
            ctx,
            TickClock { ticks_per_sec: 1.0, safety_factor: 1.0, commit_margin: TickDelta::new(0) },
            Tick::ZERO,
        );

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let track_id = TrackId::solo();
        // phrase = 2 beats; wakeup also every 2 beats so the rotate beat COINCIDES
        // with an OODA boundary — proving rotate suppresses the stray ooda tick.
        sched.attach(
            track_id.clone(),
            ctx,
            Attachment { wakeup: Cadence::new(2), rotate: None, ooda_armed: true, pulse: 0 },
            BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 2 },
        )
        .unwrap();
        sched.set_rotate(&track_id, ctx, Some(Cadence::new(1))); // rotate every phrase
        sched.play(&track_id, base);

        // Beat 1: mid-phrase — nothing due.
        let b1 = sched.fire_due(base + Duration::from_secs(1));
        assert_eq!(b1.fired, vec![ctx]);
        assert!(b1.rotate_due.is_empty() && b1.ooda_due.is_empty());

        // Beat 2: phrase 1 horizon → rotate. Reported on rotate_due, and NOT on
        // ooda_due even though beat_count % wakeup_cadence == 0.
        let b2 = sched.fire_due(base + Duration::from_secs(2));
        assert_eq!(b2.rotate_due, vec![(track_id.clone(), ctx)], "horizon reports rotate_due");
        assert!(b2.ooda_due.is_empty(), "rotate suppresses the coincident ooda tick");
        // In the new model, rotation DETACHES the context (not just stops it).
        // The context is removed from the track's attached set and reverse index.
        assert!(
            !sched.tracks[&track_id].attached.contains_key(&ctx),
            "parent is detached from the track after a rotate horizon (synchronous retire)"
        );
        assert!(
            !sched.context_track.contains_key(&ctx),
            "parent removed from the context→track reverse index"
        );
        // The track clock KEEPS RUNNING — continuity is free across the page-turn.
        assert!(
            sched.tracks[&track_id].playing,
            "the track clock never pauses across a rotation page-turn"
        );

        // Beat 3+: detached parent does not tick again.
        let b3 = sched.fire_due(base + Duration::from_secs(3));
        assert!(b3.fired.is_empty(), "retired parent does not tick again");
    }

    /// Rotation only fires at `phrase % every == 0`: with `every = 2` and a
    /// 2-beat phrase, phrase 1 (beat 2) is a phrase boundary but NOT a rotate
    /// horizon — it ticks normally; phrase 2 (beat 4) rotates.
    #[tokio::test]
    async fn rotate_cadence_gates_on_the_modulus() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        kernel.arm_timeline(
            ctx,
            TickClock { ticks_per_sec: 1.0, safety_factor: 1.0, commit_margin: TickDelta::new(0) },
            Tick::ZERO,
        );

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let track_id = TrackId::solo();
        sched.attach(
            track_id.clone(),
            ctx,
            Attachment { wakeup: Cadence::new(1_000_000), rotate: None, ooda_armed: true, pulse: 0 },
            BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 2 },
        )
        .unwrap();
        sched.set_rotate(&track_id, ctx, Some(Cadence::new(2))); // rotate every 2 phrases
        sched.play(&track_id, base);

        let mut rotate_beats = Vec::new();
        for i in 1..=4 {
            let out = sched.fire_due(base + Duration::from_secs(i));
            if !out.rotate_due.is_empty() {
                rotate_beats.push(i);
                break; // parent retires here; later wakes won't fire it
            }
        }
        assert_eq!(rotate_beats, vec![4], "phrase 2 (beat 4) is the first rotate horizon, not phrase 1");
    }

    /// With no rotate cadence set, a phrase horizon is a normal beat — no
    /// rotate_due, the context keeps ticking (the default, non-rotating player).
    #[tokio::test]
    async fn no_rotate_when_cadence_unset() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        kernel.arm_timeline(
            ctx,
            TickClock { ticks_per_sec: 1.0, safety_factor: 1.0, commit_margin: TickDelta::new(0) },
            Tick::ZERO,
        );

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let track_id = TrackId::solo();
        sched.attach(
            track_id.clone(),
            ctx,
            Attachment { wakeup: Cadence::new(1_000_000), rotate: None, ooda_armed: true, pulse: 0 },
            BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 2 },
        )
        .unwrap();
        sched.play(&track_id, base);

        for i in 1..=4 {
            let out = sched.fire_due(base + Duration::from_secs(i));
            assert!(out.rotate_due.is_empty(), "unset rotate cadence must not rotate (beat {i})");
            assert_eq!(out.fired, vec![ctx], "keeps ticking (beat {i})");
        }
    }

    fn insert_player_abc(
        documents: &SharedBlockStore,
        ctx: ContextId,
        player: PrincipalId,
        abc: &str,
    ) -> kaijutsu_types::BlockId {
        use kaijutsu_types::{BlockKind, ContentType, Role, Status};
        documents
            .insert_block_as(
                ctx,
                None,
                documents.last_block_id(ctx).as_ref(),
                Role::Model,
                BlockKind::Text,
                abc.to_string(),
                Status::Done,
                ContentType::Plain,
                Some(player),
            )
            .unwrap()
    }

    #[tokio::test]
    async fn arm_seeds_playhead_from_max_committed_tick() {
        use kaijutsu_types::{BlockId, BlockKind, BlockSnapshotBuilder};

        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();

        // Pre-insert blocks carrying ticks up to T = 7 (the persisted musical
        // high-water: what a restart would load before re-arm).
        let player = PrincipalId::new();
        let big_t = 7i64;
        for t in [0i64, 3, big_t, 1] {
            let seq = documents.reserve_block_id(ctx, player).unwrap().seq;
            let snap = BlockSnapshotBuilder::new(
                BlockId::new(ctx, player, seq),
                BlockKind::Text,
            )
            .tick(Tick::new(t))
            .order_key(format!("V{:0>11}AAAA", t))
            .content("c")
            .build();
            documents.insert_from_snapshot_as(ctx, snap, None, Some(player)).unwrap();
        }
        assert_eq!(documents.max_tick(ctx).unwrap(), Some(Tick::new(big_t)));

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());

        // Arm: the playhead seeds to the max committed tick, not Tick::ZERO.
        sched.attach(TrackId::solo(), ctx, slow_attachment(), slow_policy()).unwrap();
        let playhead_after_arm = sched.track_playhead(&TrackId::solo()).unwrap();
        assert_eq!(
            playhead_after_arm,
            Tick::new(big_t),
            "arm seeds the playhead from max_tick (musical time stays monotone)"
        );

        // First beat advances from the seeded position: T → T+1.
        let base = Instant::now();
        sched.play(&TrackId::solo(), base);
        sched.fire_due(base + Duration::from_secs(1));
        let playhead_after_beat = sched.track_playhead(&TrackId::solo()).unwrap();
        assert_eq!(
            playhead_after_beat,
            Tick::new(big_t + 1),
            "the first beat advances from the seeded playhead, not from zero"
        );

        // Re-arm of the live timeline must not re-seed or rewind.
        sched.attach(TrackId::solo(), ctx, slow_attachment(), slow_policy()).unwrap();
        let playhead_after_rearm = sched.track_playhead(&TrackId::solo()).unwrap();
        assert_eq!(
            playhead_after_rearm,
            Tick::new(big_t + 1),
            "re-arm of a live timeline must not re-seed"
        );
    }

    /// Build a db-backed block store + the context row its `beat_state` FKs to, so
    /// the scheduler's persistence write-through has somewhere to land. Returns the
    /// shared DB handle (to read `beat_state` back) and the context id.
    async fn db_backed_kernel_and_docs() -> (
        Arc<Kernel>,
        SharedBlockStore,
        kaijutsu_kernel::block_store::DbHandle,
        ContextId,
    ) {
        db_backed_kernel_and_docs_in(kaijutsu_kernel::kernel_db::KernelDb::temporary().unwrap()).await
    }

    async fn db_backed_kernel_and_docs_in(
        db: kaijutsu_kernel::kernel_db::KernelDb,
    ) -> (
        Arc<Kernel>,
        SharedBlockStore,
        kaijutsu_kernel::block_store::DbHandle,
        ContextId,
    ) {
        use kaijutsu_kernel::block_store::shared_block_store_with_db;
        use kaijutsu_kernel::kernel_db::ContextRow;
        use kaijutsu_types::ContextState;

        let kernel = Arc::new(Kernel::new_ephemeral("test").await);
        let db: kaijutsu_kernel::block_store::DbHandle = Arc::new(parking_lot::Mutex::new(db));
        let principal = PrincipalId::new();
        let ctx = ContextId::new();
        let ws_id = {
            let g = db.lock();
            // The score context answers to the only live root's console.
            g.seed_test_root_console().unwrap();
            let ws = g.get_or_create_default_workspace(principal).unwrap();
            // beat_state FKs to contexts(context_id): the row must exist first.
            g.insert_context_with_document(
                &ContextRow {
                    context_id: ctx,
                    label: Some("bass".to_string()),
                    system_prompt: None,
                    context_state: ContextState::Live,
                    created_at: 0,
                    created_by: principal,
                    forked_from: None,
                    fork_kind: None,
                    archived_at: None,
                    workspace_id: None,
                    preset_id: None,
                    concluded_at: None,
                    last_activity_at: None,
                    promoted_at: None,
                    pinned_slot: None,
                    demoted_at: None,
                    paused_at: None,
                    origin_host: None,
                    performer: None, supervisor_ctx: None, persona: None, board_id: None,
                },
                ws,
            )
            .unwrap();
            ws
        };
        let documents = shared_block_store_with_db(db.clone(), ws_id, principal);
        documents
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        (kernel, documents, db, ctx)
    }

    /// A scheduler and one live context whose performer runs rc directory
    /// `dir`, with `body` mounted as the only rc script at `/<dir>/<verb>/`. A
    /// caller that passes a directory other than the musician's shows the
    /// beat's rc lookup is not musician-specific.
    async fn lifecycle_scheduler(
        dir: &str,
        verb: &str,
        body: &str,
    ) -> (BeatScheduler, Arc<Kernel>, ContextId) {
        use kaijutsu_kernel::kernel_db::ContextRow;
        use kaijutsu_kernel::vfs::{MemoryBackend, VfsOps};
        use kaijutsu_kernel::KjDispatcher;
        use kaijutsu_types::ContextState;
        use std::path::Path;

        let kernel = Arc::new(Kernel::new_ephemeral("archived-tick").await);
        let db = kernel.kernel_db().clone();
        let documents = kernel.blocks().clone();
        let principal = PrincipalId::new();
        let ctx = ContextId::new();
        {
            let db = db.lock();
            let workspace = db.get_or_create_default_workspace(principal).unwrap();
            db.insert_context_with_document(
                &ContextRow {
                    context_id: ctx,
                    label: Some("archived-tick".to_string()),
                    system_prompt: None,
                    context_state: ContextState::Live,
                    created_at: 0,
                    created_by: principal,
                    forked_from: None,
                    fork_kind: None,
                    archived_at: None,
                    workspace_id: None,
                    preset_id: None,
                    concluded_at: None,
                    last_activity_at: None,
                    promoted_at: None,
                    pinned_slot: None,
                    demoted_at: None,
                    paused_at: None,
                    origin_host: None,
                    performer: None, supervisor_ctx: None, persona: None, board_id: None,
                },
                workspace,
            )
            .unwrap();
            // The lifecycle runs the performer's rc directory.
            let performer = PrincipalId::new();
            db.insert_character(&kaijutsu_kernel::kernel_db::CharacterRow {
                rc_dir: Some(dir.to_string()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: performer,
                name: format!("rc-{dir}"), created_at: 0, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
            db.update_performer(ctx, Some(performer)).unwrap();
        }
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let rc = MemoryBackend::new();
        rc.mkdir(Path::new(&format!("/{dir}")), 0o755).await.unwrap();
        rc.mkdir(Path::new(&format!("/{dir}/{verb}")), 0o755).await.unwrap();
        rc.write_all(
            Path::new(&format!("/{dir}/{verb}/S00-marker.kai")),
            body.as_bytes(),
        )
        .await
        .unwrap();
        kernel.mount("/", kaijutsu_kernel::LocalBackend::read_only("/")).await;
        kernel.mount("/config/rc", rc).await;
        let dispatcher = Arc::new(KjDispatcher::new(
            kernel.drift().clone(),
            documents.clone(),
            db.clone(),
            kernel.clone(),
        ));
        dispatcher.set_self_arc();
        let scheduler = BeatScheduler::new(kernel.clone(), documents.clone()).with_dispatcher(dispatcher);

        (scheduler, kernel, ctx)
    }

    fn run_lifecycle_test<F: std::future::Future<Output = ()> + 'static>(
        make: impl FnOnce() -> F + Send + 'static,
    ) {
        kaijutsu_kernel::spawn_kaish_thread("beat-lifecycle-test", move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            tokio::task::LocalSet::new().block_on(&runtime, make());
        }).unwrap().join().unwrap();
    }

    async fn wait_for_lifecycle_marker(kernel: &Kernel, context: ContextId, marker: &str) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if kernel.blocks().block_snapshots(context).unwrap().iter().any(|block| block.content == marker) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.unwrap_or_else(|_| panic!("lifecycle marker did not arrive: {marker}"));
    }

    #[test]
    fn archived_context_does_not_fire_tick_lifecycle() {
        run_lifecycle_test(|| async {
            let (scheduler, kernel, ctx) = lifecycle_scheduler("musician", "tick",
                "kj block create --role system --kind text --content tick-must-not-run").await;
            kernel.kernel_db().lock().archive_context(ctx).unwrap();
            scheduler.fire_tick(ctx);
            tokio::time::sleep(Duration::from_millis(25)).await;
            assert!(kernel.blocks().block_snapshots(ctx).unwrap().iter()
                .all(|block| block.content != "tick-must-not-run"));
            kernel.shutdown_runtime_worker().await.unwrap();
        });
    }

    /// The scheduler's own entry points must reach their rc verbs; the tests
    /// below fire `fire_lifecycle` directly and would pass if `fire_tick` or
    /// `fire_rotate` named the wrong verb or stopped calling it.
    #[test]
    fn fire_tick_and_fire_rotate_run_their_own_verbs() {
        run_lifecycle_test(|| async {
            for verb in ["tick", "rotate"] {
                let (mut scheduler, kernel, ctx) = lifecycle_scheduler("musician", verb,
                    &format!("kj block create --role system --kind text --content {verb}-fired")).await;
                match verb {
                    "tick" => scheduler.fire_tick(ctx),
                    _ => scheduler.fire_rotate(&TrackId::solo(), ctx),
                }
                wait_for_lifecycle_marker(&kernel, ctx, &format!("{verb}-fired")).await;
                kernel.shutdown_runtime_worker().await.unwrap();
            }
        });
    }

    /// A context type other than the musician gets its own `tick` and
    /// `rotate` rc: a `companion` runs `/companion/tick/`, and the musician's
    /// scripts stay out of its way.
    #[test]
    fn companion_type_runs_its_own_tick_and_rotate_rc() {
        run_lifecycle_test(|| async {
            for verb in ["tick", "rotate"] {
                let (mut scheduler, kernel, ctx) = lifecycle_scheduler("companion", verb,
                    &format!("kj block create --role system --kind text --content companion-{verb}-fired")).await;
                match verb {
                    "tick" => scheduler.fire_tick(ctx),
                    _ => scheduler.fire_rotate(&TrackId::solo(), ctx),
                }
                wait_for_lifecycle_marker(&kernel, ctx, &format!("companion-{verb}-fired")).await;
                kernel.shutdown_runtime_worker().await.unwrap();
            }
        });
    }

    #[test]
    fn fire_lifecycle_returns_while_the_worker_pool_is_full() {
        run_lifecycle_test(|| async {
            let (scheduler, kernel, ctx) = lifecycle_scheduler("musician", "tick",
                "kj block create --role system --kind text --content must-not-run-pool-full").await;
            let before = kernel.blocks().block_snapshots(ctx).unwrap().len();
            let releases = kernel.fill_runtime_pool_for_test().await;
            assert!(kernel.reserve_runtime_slot().is_err(),
                "the pool must be fully admitted for this test to mean anything");
            scheduler.fire_tick(ctx);
            assert_eq!(kernel.blocks().block_snapshots(ctx).unwrap().len(), before,
                "a refused lifecycle trigger must leave no block behind; fire_tick returned \
                 before any rc work could run, so no wait is needed to observe that");
            drop(releases);
            kernel.shutdown_runtime_worker().await.unwrap();
        });
    }

    #[test]
    fn shutdown_joins_active_tick_and_rotate_lifecycles() {
        run_lifecycle_test(|| async {
            for verb in ["tick", "rotate"] {
                let (scheduler, kernel, ctx) = lifecycle_scheduler("musician", verb,
                    "kj block create --role system --kind text --content lifecycle-entered\nsleep 60\n").await;
                use kaijutsu_kernel::vfs::VfsOps;
                kernel.vfs().write_all(std::path::Path::new(&format!("/config/rc/musician/{verb}/S10-later.kai")),
                    b"kj block create --role system --kind text --content must-not-run").await.unwrap();
                scheduler.fire_lifecycle(ctx, verb);
                wait_for_lifecycle_marker(&kernel, ctx, "lifecycle-entered").await;
                tokio::time::timeout(Duration::from_secs(3), kernel.shutdown_runtime_worker()).await
                    .expect("shutdown must signal and join the accepted lifecycle").unwrap();
                let blocks = kernel.blocks().block_snapshots(ctx).unwrap();
                assert!(blocks.iter().any(|block| block.kind == kaijutsu_types::BlockKind::Error
                    && block.content.contains("cancelled")),
                    "shutdown returned before {verb} cleanup recorded its failure: {blocks:?}");
                assert!(!kernel.blocks().block_snapshots(ctx).unwrap().iter().any(|block| block.content == "must-not-run"));
            }
        });
    }

    #[test]
    fn admitted_tick_and_rotate_lifecycles_survive_archive() {
        run_lifecycle_test(|| async {
            for verb in ["tick", "rotate"] {
                let (scheduler, kernel, ctx) = lifecycle_scheduler("musician", verb,
                    "kj block create --role system --kind text --content lifecycle-entered\nwhile test ! -e /config/rc/release; do sleep 0.01; done\nkj block create --role system --kind text --content lifecycle-finished").await;
                scheduler.fire_lifecycle(ctx, verb);
                wait_for_lifecycle_marker(&kernel, ctx, "lifecycle-entered").await;
                kernel.kernel_db().lock().archive_context(ctx).unwrap();
                use kaijutsu_kernel::vfs::VfsOps;
                kernel.vfs().write_all(std::path::Path::new("/config/rc/release"), b"release").await.unwrap();
                wait_for_lifecycle_marker(&kernel, ctx, "lifecycle-finished").await;
                kernel.shutdown_runtime_worker().await.unwrap();
            }
        });
    }

    #[tokio::test]
    async fn cold_watch_needs_reattach_and_explicit_play() {
        let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;
        let track = TrackId::new("watch").unwrap();
        let attachment = Attachment { wakeup: Cadence::new(2), rotate: Some(Cadence::new(7)), ooda_armed: true, pulse: 0 };
        let policy = BeatPolicy { period: Duration::from_millis(500), beats_per_phrase: 12 };
        {
            let mut first = BeatScheduler::new(kernel.clone(), documents.clone());
            first.attach(track.clone(), ctx, attachment, policy).unwrap();
            first.play(&track, Instant::now());
            assert!(first.next_wake().is_some());
        }

        let mut cold = BeatScheduler::new(kernel, documents);
        assert!(db.lock().get_track("watch").unwrap().unwrap().playing);
        let row = db.lock().get_attachment("watch", ctx).unwrap().unwrap();
        assert!(cold.snapshot_tracks().is_empty(), "a stored track is not a live clock");
        assert!(cold.next_wake().is_none());
        let now = Instant::now() + Duration::from_secs(10);
        assert!(cold.fire_due(now).ooda_due.is_empty());

        let restored = Attachment {
            wakeup: Cadence::new(row.wakeup_every),
            rotate: row.rotate_every_phrases.map(Cadence::new),
            ooda_armed: row.ooda_armed,
            pulse: 0,
        };
        cold.attach(track.clone(), ctx, restored, slow_policy()).unwrap();
        let snap = cold.snapshot_tracks();
        assert_eq!(snap[0].attached, vec![ctx]);
        assert!(!snap[0].playing, "reattaching alone must not start the watch");
        assert_eq!(snap[0].period, Duration::from_millis(500));
        assert!(cold.next_wake().is_none());
        assert!(cold.fire_due(now).ooda_due.is_empty());
        assert_eq!(cold.snapshot_tracks()[0].beat_count, 0);

        cold.play(&track, now);
        assert!(cold.snapshot_tracks()[0].playing);
        assert!(cold.fire_due(now + Duration::from_millis(500)).ooda_due.is_empty());
        assert_eq!(cold.fire_due(now + Duration::from_secs(1)).ooda_due, vec![ctx]);
        assert_eq!(cold.snapshot_tracks()[0].beat_count, 2);
    }

    /// Attach + tempo + rotate write the live clock through to the `tracks` row and
    /// the binding through to the `attachments` row, so a kernel restart can recover
    /// the clock domain + binding with their real values. The durable half of "re-arm
    /// after a cold start"; the read half is `kj transport attach`.
    #[tokio::test]
    async fn attach_and_tempo_persist_track_and_attachment() {
        let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;
        let mut sched = BeatScheduler::new(kernel, documents);

        // Attach with a non-default policy + attachment on the `bass` lane.
        let policy = BeatPolicy { period: Duration::from_millis(500), beats_per_phrase: 12 };
        let track = TrackId::new("bass").unwrap();
        let attachment =
            Attachment { wakeup: Cadence::new(96), rotate: None, ooda_armed: true, pulse: 0 };
        sched.attach(track.clone(), ctx, attachment, policy).unwrap();

        // The track row mirrors the clock (tempo + phrase). Fresh ctx → playhead 0.
        // attach also minted a score context; the row carries its id.
        let score_ctx = sched.tracks.get(&track).expect("track exists").score_context;
        assert_eq!(
            db.lock().get_track("bass").unwrap(),
            Some(PersistedTrack {
                track_id: "bass".to_string(),
                period_ms: 500,
                beats_per_phrase: 12,
                playhead_tick: Some(0),
                playing: false,
                clock_kind: "system".to_string(),
                score_context_id: Some(score_ctx),
            }),
            "attach mirrors the clock into the tracks row for restart recovery"
        );
        // The attachment row mirrors the binding.
        assert_eq!(
            db.lock().get_attachment("bass", ctx).unwrap(),
            Some(PersistedAttachment {
                track_id: "bass".to_string(),
                context_id: ctx,
                wakeup_every: 96,
                rotate_every_phrases: None,
                ooda_armed: true,
            }),
            "attach mirrors the binding into the attachments row"
        );

        // A tempo change to 240 BPM (250 ms) updates the persisted period in place.
        sched.set_tempo(&track, Duration::from_millis(250));
        assert_eq!(
            db.lock().get_track("bass").unwrap().unwrap().period_ms,
            250,
            "set_tempo write-through updates the persisted period"
        );

        // Setting a rotate cadence write-throughs to the attachment row.
        sched.set_rotate(&track, ctx, Some(Cadence::new(4)));
        assert_eq!(
            db.lock().get_attachment("bass", ctx).unwrap().unwrap().rotate_every_phrases,
            Some(4),
            "set_rotate persists the cadence for restart recovery"
        );
        // Clearing it persists the cleared (NULL) state.
        sched.set_rotate(&track, ctx, None);
        assert_eq!(
            db.lock().get_attachment("bass", ctx).unwrap().unwrap().rotate_every_phrases,
            None,
            "rotate off persists as NULL"
        );
    }

    #[tokio::test]
    async fn attach_of_context_without_policy_leaves_policy_unset() {
        let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;
        let player = PrincipalId::new();
        insert_player_abc(&documents, ctx, player, "X:1\nT:t\nK:C\nC|\n");
        assert!(
            db.lock().get_hydration_policy(ctx).unwrap().is_none(),
            "precondition: no policy yet"
        );

        let mut sched = BeatScheduler::new(kernel, documents);
        let track = TrackId::new("bass").unwrap();
        sched
            .attach(track, ctx, Attachment::musician_default(), BeatPolicy::musician_default())
            .unwrap();

        assert!(
            db.lock().get_hydration_policy(ctx).unwrap().is_none(),
            "attach must leave hydration policy unset when none existed (musicians set their own via rc)"
        );
    }

    #[tokio::test]
    async fn attach_does_not_override_existing_policy() {
        let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;
        let player = PrincipalId::new();
        let existing_marker = insert_player_abc(&documents, ctx, player, "X:1\nT:t\nK:C\nC|\n");
        db.lock().set_hydration_policy(ctx, existing_marker, 7).unwrap();

        let mut sched = BeatScheduler::new(kernel, documents);
        let track = TrackId::new("bass").unwrap();
        sched
            .attach(track, ctx, Attachment::musician_default(), BeatPolicy::musician_default())
            .unwrap();

        let (marker, window) = db.lock().get_hydration_policy(ctx).unwrap().unwrap();
        assert_eq!(window, 7, "attach must not override an existing policy's window");
        assert_eq!(marker, existing_marker, "attach must not override an existing policy's marker");
    }

    #[tokio::test]
    async fn attach_mints_a_viewable_nonproducer_score_context_reused_on_restart() {
        let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;
        let track = TrackId::new("bass").unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        sched
            .attach(track.clone(), ctx, Attachment::musician_default(), BeatPolicy::musician_default())
            .unwrap();
        let score = sched.tracks.get(&track).expect("track exists").score_context;

        let row = db.lock().get_context(score).unwrap().expect("score context has a row");
        assert_eq!(row.performer, None, "a score context has no performer");
        assert_eq!(
            row.context_state,
            kaijutsu_types::ContextState::Live,
            "score context is live (not archived)"
        );

        assert!(kernel.timeline(score).is_none(), "score context has no producer timeline");
        assert!(sched.track_of(score).is_none(), "score context is not attached to a track");
        assert_ne!(score, ctx, "the score context is distinct from the producing context");

        // Restart: a fresh scheduler over the same DB recovers the SAME score context
        // from the persisted `tracks` row — it does not mint a second one.
        let mut sched2 = BeatScheduler::new(kernel.clone(), documents.clone());
        sched2
            .attach(track.clone(), ctx, Attachment::musician_default(), BeatPolicy::musician_default())
            .unwrap();
        assert_eq!(
            sched2.tracks.get(&track).expect("track exists").score_context,
            score,
            "restart reuses the persisted score context, not a fresh mint"
        );
    }

    #[tokio::test]
    async fn attach_rehydrates_committed_from_persisted_score() {
        use kaijutsu_types::{BlockId, BlockKind, BlockSnapshotBuilder, Role};

        let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;
        let track = TrackId::new("bass").unwrap();

        // A pre-existing score context carrying one committed ABC phrase at tick 5 (a
        // prior session's materialized score) plus a non-ABC sibling that must be
        // ignored. The persisted `tracks` row points the track at it (restart state).
        let score = ContextId::new();
        documents.create_document(score, DocumentKind::Conversation, None).unwrap();
        let player = PrincipalId::new();
        let seq = documents.reserve_block_id(score, player).unwrap().seq;
        let abc = BlockSnapshotBuilder::new(BlockId::new(score, player, seq), BlockKind::Text)
            .role(Role::Model)
            .content("X:1\nK:C\nCDEF|\n")
            .content_type(ContentType::Abc)
            .tick(Tick::new(5))
            .track(track.clone())
            .build();
        documents.insert_from_snapshot_as(score, abc, None, Some(player)).unwrap();
        let seq2 = documents.reserve_block_id(score, player).unwrap().seq;
        let midi = BlockSnapshotBuilder::new(BlockId::new(score, player, seq2), BlockKind::Text)
            .role(Role::Asset)
            .content("00112233445566778899aabbccddeeff")
            .content_type(ContentType::Plain)
            .tick(Tick::new(5))
            .track(track.clone())
            .build();
        documents.insert_from_snapshot_as(score, midi, None, Some(player)).unwrap();
        db.lock()
            .upsert_track(&PersistedTrack {
                track_id: "bass".to_string(),
                period_ms: 500,
                beats_per_phrase: 16,
                playhead_tick: Some(5),
                playing: false,
                score_context_id: Some(score),
                clock_kind: "system".to_string(),
            })
            .unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        assert_eq!(sched.score_context(&track), score, "recovered the persisted score context");

        // The committed log was rehydrated from the ABC source (the MIDI sibling is not
        // a committed cell) — UseLastGood now has a view across the restart.
        let tl = kernel.track_timeline(&track).unwrap();
        assert_eq!(
            tl.lock().committed().len(),
            1,
            "the prior ABC phrase rehydrated into the committed log; the MIDI sibling is excluded"
        );
        assert_eq!(tl.lock().committed()[0].played_by, player,
            "a restored phrase keeps its performer, so last-good stays scoped to it after a restart");

        // The cursor starts past it: a beat must NOT re-materialize the rehydrated cell
        // (the score context keeps exactly its one ABC block).
        let base = Instant::now();
        sched.play(&track, base);
        sched.fire_due(base + Duration::from_secs(1));
        let abc_blocks = documents
            .block_snapshots(score)
            .unwrap()
            .into_iter()
            .filter(|b| b.content_type == ContentType::Abc)
            .count();
        assert_eq!(abc_blocks, 1, "the rehydrated cell is not re-materialized (cursor past it)");
    }

    #[tokio::test]
    async fn attach_continues_from_persisted_track_playhead_no_carry() {
        let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;

        // The track's durable row carries playhead 512 (e.g. left by the parent
        // before the page-turn); the attaching child has no committed blocks.
        db.lock()
            .upsert_track(&PersistedTrack {
                track_id: "bass".to_string(),
                period_ms: 500,
                beats_per_phrase: 16,
                playhead_tick: Some(512),
                playing: false,
                score_context_id: None,
                clock_kind: "system".to_string(),
            })
            .unwrap();
        assert_eq!(
            documents.max_tick(ctx).unwrap(),
            None,
            "the thin child has no committed blocks — without the track row, seed = 0"
        );

        let mut sched = BeatScheduler::new(kernel.clone(), documents);
        sched
            .attach(TrackId::new("bass").unwrap(), ctx, slow_attachment(), slow_policy())
            .unwrap();

        assert_eq!(
            sched.track_playhead(&TrackId::new("bass").unwrap()).unwrap(),
            Tick::new(512),
            "attach continues musical time from the track's persisted playhead, not tick 0"
        );
    }

    #[tokio::test]
    async fn committed_max_tick_wins_over_stale_persisted_track_playhead() {
        use kaijutsu_types::{BlockId, BlockKind, BlockSnapshotBuilder};

        let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;

        // Real committed history up to tick 1000 (what a restart loads).
        let player = PrincipalId::new();
        let big_t = 1000i64;
        for t in [0i64, 500, big_t] {
            let seq = documents.reserve_block_id(ctx, player).unwrap().seq;
            let snap =
                BlockSnapshotBuilder::new(BlockId::new(ctx, player, seq), BlockKind::Text)
                    .tick(Tick::new(t))
                    .order_key(format!("V{:0>11}AAAA", t))
                    .content("c")
                    .build();
            documents.insert_from_snapshot_as(ctx, snap, None, Some(player)).unwrap();
        }
        // A stale persisted track playhead BELOW the committed high-water.
        db.lock()
            .upsert_track(&PersistedTrack {
                track_id: "bass".to_string(),
                period_ms: 500,
                beats_per_phrase: 16,
                playhead_tick: Some(42),
                playing: false,
                score_context_id: None,
                clock_kind: "system".to_string(),
            })
            .unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents);
        sched
            .attach(TrackId::new("bass").unwrap(), ctx, slow_attachment(), slow_policy())
            .unwrap();

        assert_eq!(
            sched.track_playhead(&TrackId::new("bass").unwrap()).unwrap(),
            Tick::new(big_t),
            "the committed max tick wins over a stale lower persisted track playhead"
        );
    }

    #[tokio::test]
    async fn attach_fails_loud_on_corrupt_track_row_never_seeds_zero() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kernel.db");
        let (kernel, documents, db, ctx) =
            db_backed_kernel_and_docs_in(kaijutsu_kernel::kernel_db::KernelDb::open(&path).unwrap()).await;

        // Poison the track row: a zero period is corrupt (it would spin the beat
        // scheduler), and `get_track` rejects it on read. Stands in for bit-rot /
        // tampering / a non-Rust writer.
        db.lock()
            .upsert_track(&PersistedTrack {
                track_id: "bass".to_string(),
                period_ms: 500,
                beats_per_phrase: 16,
                playhead_tick: Some(0),
                playing: false,
                score_context_id: None,
                clock_kind: "system".to_string(),
            })
            .unwrap();
        // The store refuses to write a zero period, so write it past the store.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute("UPDATE tracks SET period_ms = 0, period_ns = 0", [])
            .unwrap();
        assert!(kernel.timeline(ctx).is_none(), "no timeline before attach");

        let mut sched = BeatScheduler::new(kernel.clone(), documents);
        let result =
            sched.attach(TrackId::new("bass").unwrap(), ctx, slow_attachment(), slow_policy());

        assert!(result.is_err(), "attach must bubble the corrupt-row read error, not seed zero");
        assert!(
            kernel.timeline(ctx).is_none(),
            "a failed attach must NOT seed a (rewound) timeline — crash over corruption"
        );
    }

    #[tokio::test]
    async fn rotate_horizon_detaches_context_but_track_keeps_beating() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        preseed_markers(&kernel, ctx, 6);

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let track_id = TrackId::solo();
        // 2-beat phrase, rotate every phrase → beat 2 is the rotate horizon.
        let policy = BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 2 };
        let attachment = Attachment {
            wakeup: Cadence::new(1_000_000),
            rotate: Some(Cadence::new(1)),
            ooda_armed: true,
            pulse: 0,
        };
        sched.attach(track_id.clone(), ctx, attachment, policy).unwrap();
        sched.play(&track_id, base);

        // Beat 1: mid-phrase, no rotate.
        let b1 = sched.fire_due(base + Duration::from_secs(1));
        assert!(b1.rotate_due.is_empty());

        // Beat 2: the horizon — the context rotates (is detached) this beat.
        let b2 = sched.fire_due(base + Duration::from_secs(2));
        assert_eq!(b2.rotate_due, vec![(track_id.clone(), ctx)], "the context hits its rotate horizon");
        assert!(
            sched.track_of(ctx).is_none(),
            "the rotating context is detached synchronously (live-only)"
        );

        // Beat 3: the TRACK kept beating across the page-turn — its playhead is at 3,
        // not paused/rewound — even though no context is attached to produce.
        let b3 = sched.fire_due(base + Duration::from_secs(3));
        assert!(
            b3.fired.is_empty(),
            "no producer is attached during the gap (the child re-binds via rc)"
        );
        assert_eq!(
            sched.track_playhead(&track_id),
            Some(Tick::new(3)),
            "the track clock keeps advancing across the page turn"
        );
    }

    /// `KJ_PULSE` is the ordering key within a run, so an attach never rewinds it:
    /// not for a context the scheduler still holds (a re-attach after a partial
    /// detach refreshes the binding), and not for one that left and came back (an
    /// abandoned rotation puts its predecessor back with the pulse it had).
    #[tokio::test]
    async fn an_attach_never_rewinds_the_pulse() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let track_id = TrackId::solo();
        let att = Attachment { wakeup: Cadence::new(1), rotate: None, ooda_armed: true, pulse: 0 };
        sched.attach(track_id.clone(), ctx, att, slow_policy()).unwrap();
        sched.play(&track_id, base);
        for i in 1..=3 {
            sched.fire_due(base + Duration::from_secs(i));
        }
        assert_eq!(sched.transport_env(ctx)["KJ_PULSE"], "3");

        sched.attach(track_id.clone(), ctx, att, slow_policy()).unwrap();
        assert_eq!(sched.transport_env(ctx)["KJ_PULSE"], "3", "a re-attach of a held context keeps its pulse");

        sched.detach(&track_id, ctx);
        sched.attach(track_id.clone(), ctx, att, slow_policy()).unwrap();
        assert_eq!(sched.transport_env(ctx)["KJ_PULSE"], "3", "a context that left keeps its pulse when it comes back");
    }

    /// A page turn that cannot start its `rotate` lifecycle leaves nothing to
    /// rotate the context, so the scheduler puts it back on its track with the
    /// attachment it left with.
    #[tokio::test]
    async fn a_rotate_lifecycle_that_cannot_start_attaches_the_context_again() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let track_id = TrackId::solo();
        let policy = BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 2 };
        let attachment = Attachment { wakeup: Cadence::new(1), rotate: Some(Cadence::new(1)), ooda_armed: true, pulse: 0 };
        sched.attach(track_id.clone(), ctx, attachment, policy).unwrap();
        sched.play(&track_id, base);
        sched.fire_due(base + Duration::from_secs(1));
        let horizon = sched.fire_due(base + Duration::from_secs(2));
        assert_eq!(horizon.rotate_due, vec![(track_id.clone(), ctx)]);
        assert!(sched.track_of(ctx).is_none(), "the horizon detaches the context");

        // The scheduler has no dispatcher, so the lifecycle cannot start.
        sched.fire_rotate(&track_id, ctx);
        sched.flush_materializer();
        assert_eq!(sched.track_of(ctx), Some(track_id.clone()), "the context is attached again");
        assert_eq!(sched.transport_env(ctx)["KJ_PULSE"], "1", "with the pulse it had");
    }

    /// The page turn that cannot start puts the context back on the track whose
    /// horizon fired, not on another track it once left.
    #[tokio::test]
    async fn a_failed_rotate_attaches_the_context_to_the_track_that_fired() {
        let policy = BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 2 };
        let attachment = Attachment { wakeup: Cadence::new(1), rotate: Some(Cadence::new(1)), ooda_armed: true, pulse: 0 };
        // The departed map's order is arbitrary per scheduler; repeat so a lookup
        // by context alone is caught.
        for _ in 0..24 {
            let (kernel, documents) = fresh_kernel_and_docs().await;
            let ctx = ContextId::new();
            documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
            let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
            let (a, b) = (TrackId::new("alpha").unwrap(), TrackId::new("beta").unwrap());
            sched.attach(a.clone(), ctx, attachment, policy).unwrap();
            sched.detach(&a, ctx);
            sched.attach(b.clone(), ctx, attachment, policy).unwrap();
            sched.detach(&b, ctx);
            sched.fire_rotate(&b, ctx);
            sched.flush_materializer();
            assert_eq!(sched.track_of(ctx), Some(b.clone()), "the context returns to the track that fired");
        }
    }

    /// A context archived between its horizon and the lifecycle is not put back.
    #[tokio::test]
    async fn a_failed_rotate_leaves_an_archived_context_off_its_track() {
        let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let policy = BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 2 };
        let attachment = Attachment { wakeup: Cadence::new(1), rotate: Some(Cadence::new(1)), ooda_armed: true, pulse: 0 };
        let track_id = TrackId::solo();
        sched.attach(track_id.clone(), ctx, attachment, policy).unwrap();
        sched.detach(&track_id, ctx);
        db.lock().archive_context(ctx).unwrap();
        sched.fire_rotate(&track_id, ctx);
        sched.flush_materializer();
        assert!(sched.track_of(ctx).is_none(), "an archived context is not attached again");
    }

    /// Make every write to the tracks and attachments tables of the database at
    /// `path` fail, as a full disk would. Reads keep working.
    fn refuse_saves(path: &std::path::Path) {
        let conn = rusqlite::Connection::open(path).unwrap();
        for table in ["tracks", "attachments"] {
            for op in ["INSERT", "UPDATE", "DELETE"] {
                conn.execute_batch(&format!(
                    "CREATE TRIGGER refuse_{table}_{op} BEFORE {op} ON {table}
                     BEGIN SELECT RAISE(ABORT, 'save refused'); END;"
                ))
                .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn kj_transport_reports_a_track_it_could_not_save() {
        use kaijutsu_kernel::kj::KjCaller;
        use kaijutsu_kernel::invocation::Invocation;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kernel.db");
        let (kernel, documents, db, ctx) =
            db_backed_kernel_and_docs_in(kaijutsu_kernel::kernel_db::KernelDb::open(&path).unwrap()).await;
        let dispatcher = Arc::new(kaijutsu_kernel::KjDispatcher::new(
            kernel.drift().clone(),
            documents.clone(),
            db.clone(),
            kernel.clone(),
        ));
        dispatcher.set_self_arc();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let track = TrackId::new("bass").unwrap();
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        let (tx, rx) = super::BeatIngress::with_capacity(64);
        kernel.set_beat_ingress(tx);
        refuse_saves(&path);

        let principal = PrincipalId::new();
        let mut caller = KjCaller::new(Invocation::new(principal, Some(ctx), kaijutsu_types::SessionId::new()));
        caller.privileged = true;
        let commands = async {
            for line in [
                "play --track bass",
                // Already playing: the retry must not claim the save worked.
                "play --track bass",
                "tempo 90 --track bass",
                "pause --track bass",
                "stop --track bass",
                "clock modeled --track bass",
                "ooda off --track bass",
                "rotate --every 4 --track bass",
                "attach --track bass",
                "detach --track bass",
            ] {
                let argv: Vec<String> = std::iter::once("transport")
                    .chain(line.split(' '))
                    .map(str::to_string)
                    .collect();
                let result = dispatcher.dispatch(&argv, &caller).await;
                assert!(!result.is_ok(), "{line} claimed success: {}", result.message());
                assert!(
                    result.message().contains("not saved") && result.message().contains("save refused"),
                    "{line}: {}",
                    result.message()
                );
            }
        };
        tokio::select! {
            _ = sched.run(rx) => panic!("the scheduler stopped"),
            _ = commands => {}
        }
    }

    /// `kj transport <line>` as the context's own privileged caller.
    async fn transport(dispatcher: &kaijutsu_kernel::KjDispatcher, ctx: ContextId, line: &str) -> String {
        let principal = PrincipalId::new();
        let invocation = kaijutsu_kernel::invocation::Invocation::new(
            principal, Some(ctx), kaijutsu_types::SessionId::new(),
        );
        let mut caller = kaijutsu_kernel::kj::KjCaller::new(invocation);
        caller.privileged = true;
        let argv: Vec<String> =
            std::iter::once("transport").chain(line.split(' ')).map(str::to_string).collect();
        let result = dispatcher.dispatch(&argv, &caller).await;
        assert!(result.is_ok(), "{line}: {}", result.message());
        result.message().to_string()
    }

    /// The BPM column of the `bass` row of `kj transport list`.
    fn listed_bpm(table: &str) -> String {
        let at = table.lines().next().unwrap().split_whitespace().position(|h| h == "BPM").unwrap();
        let row = table.lines().find(|l| l.starts_with("bass")).expect("a bass row");
        row.split_whitespace().nth(at).unwrap().to_string()
    }

    /// The clock, the stored row and `kj transport list` all keep the tempo
    /// that was set, across a restart too.
    #[tokio::test]
    async fn a_tempo_is_played_stored_and_listed_as_set() {
        let track = TrackId::new("bass").unwrap();
        for bpm in [130u64, 174] {
            let exact = Duration::from_nanos((60_000_000_000f64 / bpm as f64).round() as u64);
            let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;
            let dispatcher_for = |kernel: &Arc<Kernel>| {
                let dispatcher = Arc::new(kaijutsu_kernel::KjDispatcher::new(
                    kernel.drift().clone(),
                    documents.clone(),
                    db.clone(),
                    kernel.clone(),
                ));
                dispatcher.set_self_arc();
                dispatcher
            };
            let dispatcher = dispatcher_for(&kernel);
            let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
            sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
            let (tx, rx) = super::BeatIngress::with_capacity(64);
            kernel.set_beat_ingress(tx);
            let live = tokio::select! {
                _ = sched.run(rx) => panic!("the scheduler stopped"),
                table = async {
                    transport(&dispatcher, ctx, &format!("tempo {bpm} --track bass")).await;
                    transport(&dispatcher, ctx, "list").await
                } => table,
            };
            assert_eq!(listed_bpm(&live), bpm.to_string(), "{live}");

            // A new kernel holds no live track: it reads the stored row.
            let cold = Arc::new(Kernel::new_ephemeral("restarted").await);
            let dormant = transport(&dispatcher_for(&cold), ctx, "list").await;
            assert_eq!(listed_bpm(&dormant), bpm.to_string(), "{dormant}");
            let mut restarted = BeatScheduler::new(cold, documents.clone());
            restarted.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
            assert_eq!(restarted.snapshot_tracks()[0].period, exact, "{bpm} BPM");
        }
    }

    #[tokio::test]
    async fn a_failed_save_does_not_stop_the_beat() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kernel.db");
        let (kernel, documents, _db, ctx) =
            db_backed_kernel_and_docs_in(kaijutsu_kernel::kernel_db::KernelDb::open(&path).unwrap()).await;
        let mut sched = BeatScheduler::new(kernel, documents);
        let track = TrackId::new("bass").unwrap();
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        refuse_saves(&path);
        let now = Instant::now();
        sched.play(&track, now);
        sched.fire_due(now + Duration::from_secs(1));
        assert!(sched.snapshot_tracks()[0].playing);
        assert_eq!(sched.snapshot_tracks()[0].beat_count, 1);
    }

    /// A move to a new track that fails leaves the context on its old track,
    /// with its attachment row.
    #[tokio::test]
    async fn a_failed_move_leaves_the_context_on_its_old_track() {
        let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let old = TrackId::new("old").unwrap();
        sched.attach(old.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        db.lock()
            .upsert_track(&PersistedTrack {
                track_id: "keys".to_string(),
                period_ms: 250,
                beats_per_phrase: 4,
                playhead_tick: None,
                playing: false,
                score_context_id: None,
                clock_kind: "quantum-flux".to_string(),
            })
            .unwrap();
        let keys = TrackId::new("keys").unwrap();
        sched.attach(keys.clone(), ctx, slow_attachment(), slow_policy()).expect_err("an unknown clock_kind fails the attach");
        assert_eq!(sched.track_of(ctx), Some(old.clone()), "the context stays on its old track");
        assert!(db.lock().list_attachments_for_context(ctx).unwrap().iter().any(|a| a.track_id == old.as_str()), "its old attachment row survives");
    }

    /// Pre-insert `count` beat()-authored blocks at seqs `0..count` carrying ticks
    /// `0..count`, as a restart would load before re-arm. Returns the seqs used.
    /// The materialize barrier must mint PAST these on the same beat() lane.
    fn preseed_beat_blocks(
        documents: &SharedBlockStore,
        ctx: ContextId,
        count: u64,
    ) -> Vec<u64> {
        use kaijutsu_types::{BlockId, BlockKind, BlockSnapshotBuilder};
        let mut seqs = Vec::new();
        for i in 0..count {
            let seq = documents.reserve_block_id(ctx, PrincipalId::beat()).unwrap().seq;
            let snap = BlockSnapshotBuilder::new(
                BlockId::new(ctx, PrincipalId::beat(), seq),
                BlockKind::Text,
            )
            .tick(Tick::new(i as i64))
            .order_key(format!("V{:0>11}AAAA", i))
            .content(format!("persisted-beat-{i}"))
            .build();
            documents.insert_from_snapshot_as(ctx, snap, None, Some(PrincipalId::beat())).unwrap();
            seqs.push(seq);
        }
        seqs
    }

    #[tokio::test]
    async fn track_lane_seq_seeds_from_block_log_no_duplicate_after_rearm() {
        use kaijutsu_types::BlockKind;

        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();

        // Arm the track timeline with a marker (commit-margin-0), then attach to learn
        // the SCORE context — the score lives there now, so its beat() seq lane is what
        // materialization mints from.
        let track = TrackId::solo();
        arm_track_with_markers(&kernel, &track, 1);
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        let score = sched.score_context(&track);

        // Persisted beat() blocks at seqs 0,1,2 in the SCORE context (a restart's
        // loaded history on the lane materialization will mint onto).
        let seeded = preseed_beat_blocks(&documents, score, 3);
        assert_eq!(seeded, vec![0, 1, 2], "preseeded the score beat() lane 0..=2");

        sched.play(&track, base);
        sched.fire_due(base + Duration::from_secs(1));
        sched.flush_materializer();

        // No Error block: a DuplicateBlock collision would surface (or wedge) here.
        let snaps = documents.block_snapshots(score).unwrap();
        let errors = snaps.iter().filter(|b| b.kind == BlockKind::Error).count();
        assert_eq!(errors, 0, "materialization after re-arm must not error (no DuplicateBlock)");

        // Materialized marker landed on the beat() lane past persisted seqs 0..=2.
        let materialized = snaps
            .iter()
            .find(|b| b.content == "beat-1")
            .expect("the marker cell materialized");
        assert_eq!(
            materialized.id.principal_id,
            PrincipalId::beat(),
            "the transport marker is authored by beat()"
        );
        assert!(
            materialized.id.seq >= 3,
            "the post-restart materialize must mint past the persisted beat() seqs (0..=2), \
             got seq {} — a seq ≤ 2 is the DuplicateBlock collision",
            materialized.id.seq,
        );
    }

    /// Pre-arm a context's timeline with `count` always-failing cells at ticks
    /// `1..=count`. Each will record a `FailureEvent` in the engine ledger when the
    /// playhead reaches its tick — the data source the scheduler drains into Error
    /// blocks (§6, §8).
    fn preseed_failing_cells(kernel: &Kernel, _ctx: ContextId, count: i64) {
        // Schedule onto the TRACK timeline (the score lives there now); a following
        // `attach` keeps this commit-margin-0 clock (arm is idempotent).
        let tl = kernel.arm_track_timeline(
            TrackId::solo(),
            TickClock { ticks_per_sec: 1.0, safety_factor: 1.0, commit_margin: TickDelta::new(0) },
            Tick::ZERO,
        );
        let mut g = tl.lock();
        g.register_resolver(Box::new(AlwaysFails));
        for t in 1..=count {
            g.schedule(Cell::deferred_on(
                Span::instant(Tick::new(t)),
                Recipe {
                    resolver: ResolverId::new("always_fails"),
                    params: serde_json::Value::Null,
                    query: ContextQuery::default(),
                    fallback: Fallback::Skip,
                },
                TrackId::solo(),
                PrincipalId::beat(),
            ))
            .unwrap();
        }
    }

    #[tokio::test]
    async fn resolve_failure_surfaces_error_block() {
        use kaijutsu_types::BlockKind;

        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        // An anchor block so the Error blocks (which parent to the document tail)
        // have something to attach to.
        let player = PrincipalId::new();
        insert_player_abc(&documents, ctx, player, "X:1\nK:C\nCDEF|\n");

        // Two cells that will fail at ticks 1 and 2.
        preseed_failing_cells(&kernel, ctx, 2);

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        sched.attach(TrackId::solo(), ctx, slow_attachment(), slow_policy()).unwrap();
        sched.play(&TrackId::solo(), base);

        let errors = |documents: &SharedBlockStore| -> Vec<String> {
            documents
                .block_snapshots(ctx)
                .unwrap()
                .into_iter()
                .filter(|b| b.kind == BlockKind::Error)
                .map(|b| b.content)
                .collect()
        };

        // Beat 1: the tick-1 cell fails → one Error block drained.
        sched.fire_due(base + Duration::from_secs(1));
        sched.flush_materializer();
        assert_eq!(errors(&documents).len(), 1, "first failure surfaces one Error block");

        // Beat 2: the tick-2 cell fails → a second, distinct Error block.
        sched.fire_due(base + Duration::from_secs(2));
        sched.flush_materializer();
        assert_eq!(errors(&documents).len(), 2, "second failure surfaces a second Error block");

        // Later beats with no new failures must NOT re-drain old events: the
        // failure_water cursor is monotone, so no duplicates.
        for i in 3..=6 {
            sched.fire_due(base + Duration::from_secs(i));
            sched.flush_materializer();
        }
        assert_eq!(
            errors(&documents).len(),
            2,
            "failure_water advances past drained events — no duplicate Error blocks"
        );
    }

    #[tokio::test]
    async fn anchored_failure_retries_a_failed_insert_without_retargeting() {
        struct AnchoredFailure(BlockId);
        impl Resolver for AnchoredFailure {
            fn id(&self) -> ResolverId { ResolverId::new("anchored-failure") }
            fn source_block(&self) -> Option<BlockId> { Some(self.0) }
            fn estimate_cost(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> Duration { Duration::ZERO }
            fn compute_basis(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> ContextHash { ContextHash::of(b"fixed") }
            fn resolve(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> kaijutsu_hyoushigi::ResolveFuture {
                Box::pin(std::future::ready(Err(ResolveError::failed("source failure"))))
            }
        }
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let attached = ContextId::new();
        documents.create_document(attached, DocumentKind::Conversation, None).unwrap();
        insert_player_abc(&documents, attached, PrincipalId::new(), "X:1\nK:C\nCDEF|\n");
        let source = BlockId::new(ContextId::new(), PrincipalId::new(), 0);
        let track = TrackId::solo();
        let mut scheduler = BeatScheduler::new(kernel.clone(), documents.clone());
        scheduler.attach(track.clone(), attached, slow_attachment(), slow_policy()).unwrap();
        kernel.track_timeline(&track).unwrap().lock().schedule_preparing(Cell::deferred_on(
            Span::instant(Tick::new(5)), Recipe {
                resolver: ResolverId::new("anchored-failure"), params: serde_json::Value::Null,
                query: ContextQuery::default(), fallback: Fallback::Skip,
            }, track.clone(), source.principal_id,
        ), Box::new(AnchoredFailure(source))).unwrap();
        let base = Instant::now();
        scheduler.play(&track, base);
        scheduler.fire_due(base + Duration::from_secs(1));
        scheduler.flush_materializer();
        assert_eq!(scheduler.tracks[&track].failure_water, 0, "failed insert retains feedback");
        assert!(!documents.block_snapshots(attached).unwrap().iter().any(|b| b.kind == BlockKind::Error),
            "an unavailable origin must not retarget feedback to an attached sibling");
        documents.create_document(source.context_id, DocumentKind::Conversation, None).unwrap();
        documents.insert_from_snapshot_as(source.context_id, BlockSnapshotBuilder::new(source, BlockKind::Text)
            .role(BlockRole::User).content("original seed").build(), None, Some(source.principal_id)).unwrap();
        for beat in 2..=6 {
            scheduler.fire_due(base + Duration::from_secs(beat));
            scheduler.flush_materializer();
        }
        assert_eq!(scheduler.tracks[&track].failure_water, 1);
        let errors: Vec<_> = documents.block_snapshots(source.context_id).unwrap().into_iter()
            .filter(|block| block.kind == BlockKind::Error).collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].parent_id, Some(source));
    }

    #[tokio::test]
    async fn failure_feedback_waits_for_an_anchor_then_delivers_once() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let context = ContextId::new();
        documents.create_document(context, DocumentKind::Conversation, None).unwrap();
        preseed_failing_cells(&kernel, context, 1);
        let track = TrackId::solo();
        let mut scheduler = BeatScheduler::new(kernel, documents.clone());
        let base = Instant::now();
        scheduler.attach(track.clone(), context, slow_attachment(), slow_policy()).unwrap();
        scheduler.play(&track, base);
        scheduler.fire_due(base + Duration::from_secs(1));
        scheduler.flush_materializer();
        assert_eq!(scheduler.tracks[&track].failure_water, 0, "missing anchor retains delivery");
        let anchor = insert_player_abc(&documents, context, PrincipalId::new(), "X:1\nK:C\nCDEF|\n");
        for beat in 2..=4 {
            scheduler.fire_due(base + Duration::from_secs(beat));
            scheduler.flush_materializer();
        }
        assert_eq!(scheduler.tracks[&track].failure_water, 1);
        let errors: Vec<_> = documents.block_snapshots(context).unwrap().into_iter()
            .filter(|block| block.kind == kaijutsu_types::BlockKind::Error).collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].parent_id, Some(anchor));
    }

    /// Feedback that cannot be delivered within the pulse budget moves to
    /// lost+found, and the track's later failures then deliver in order.
    #[tokio::test]
    async fn undeliverable_failure_goes_to_lost_found_and_unblocks_the_track() {
        struct SourcedFailure(BlockId);
        impl Resolver for SourcedFailure {
            fn id(&self) -> ResolverId { ResolverId::new("sourced-failure") }
            fn source_block(&self) -> Option<BlockId> { Some(self.0) }
            fn estimate_cost(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> Duration { Duration::ZERO }
            fn compute_basis(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> ContextHash { ContextHash::of(b"fixed") }
            fn resolve(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> kaijutsu_hyoushigi::ResolveFuture {
                Box::pin(std::future::ready(Err(ResolveError::failed("source failure"))))
            }
        }
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let attached = ContextId::new();
        documents.create_document(attached, DocumentKind::Conversation, None).unwrap();
        let anchor = insert_player_abc(&documents, attached, PrincipalId::new(), "X:1\nK:C\nCDEF|\n");
        let missing = BlockId::new(ContextId::new(), PrincipalId::new(), 0);
        let track = TrackId::solo();
        let mut scheduler = BeatScheduler::new(kernel.clone(), documents.clone());
        scheduler.attach(track.clone(), attached, slow_attachment(), slow_policy()).unwrap();
        let recipe = || Recipe {
            resolver: ResolverId::new("sourced-failure"), params: serde_json::Value::Null,
            query: ContextQuery::default(), fallback: Fallback::Skip,
        };
        {
            let timeline = kernel.track_timeline(&track).unwrap();
            let mut g = timeline.lock();
            g.schedule_preparing(Cell::deferred_on(Span::instant(Tick::new(5)), recipe(),
                track.clone(), missing.principal_id), Box::new(SourcedFailure(missing))).unwrap();
            g.schedule_preparing(Cell::deferred_on(Span::instant(Tick::new(6)), recipe(),
                track.clone(), anchor.principal_id), Box::new(SourcedFailure(anchor))).unwrap();
        }
        let errors_in = |ctx: ContextId| -> Vec<BlockSnapshot> {
            documents.block_snapshots(ctx).unwrap().into_iter()
                .filter(|block| block.kind == BlockKind::Error).collect()
        };
        let base = Instant::now();
        scheduler.play(&track, base);
        scheduler.fire_due(base + Duration::from_secs(1));
        scheduler.flush_materializer();
        assert_eq!(scheduler.tracks[&track].failure_water, 0, "the head failure is still pending");
        assert!(errors_in(attached).is_empty(), "a later failure waits behind the pending head");

        let mut pulses = 1u64;
        while kernel.drift().read().lost_found_id().is_none() {
            pulses += 1;
            assert!(pulses <= 4 * u64::from(FAILURE_FEEDBACK_PULSE_BUDGET), "the stuck failure never moved");
            scheduler.fire_due(base + Duration::from_secs(pulses));
            scheduler.flush_materializer();
        }
        assert!(pulses >= u64::from(FAILURE_FEEDBACK_PULSE_BUDGET),
            "the stuck failure moved after {pulses} pulses, before the budget");
        let lost_found = kernel.drift().read().lost_found_id().unwrap();
        let dead = errors_in(lost_found);
        assert_eq!(dead.len(), 1, "one lost+found entry for the stuck failure");
        let detail = dead[0].error.as_ref().and_then(|e| e.detail.clone()).unwrap_or_default();
        assert!(detail.contains("sourced-failure") && detail.contains(&missing.context_id.to_string()),
            "the lost+found entry names the resolver and the missing target: {detail}");

        for beat in 1..=3 {
            scheduler.fire_due(base + Duration::from_secs(pulses + beat));
            scheduler.flush_materializer();
        }
        assert_eq!(scheduler.tracks[&track].failure_water, 2, "the later failure delivers");
        let delivered = errors_in(attached);
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].parent_id, Some(anchor));
        assert_eq!(errors_in(lost_found).len(), 1, "the stuck failure moves exactly once");
    }

    #[tokio::test]
    async fn two_producers_failures_route_to_their_own_conversations() {
        use kaijutsu_kernel::kernel_db::ContextRow;
        use kaijutsu_types::ContextState;
        use kaijutsu_types::BlockKind;

        let (kernel, documents) = fresh_kernel_and_docs().await;
        let a = ContextId::new();
        let b = ContextId::new();
        documents.create_document(a, DocumentKind::Conversation, None).unwrap();
        documents.create_document(b, DocumentKind::Conversation, None).unwrap();
        // Each producer plays under its own principal; anchor blocks give the Error
        // blocks a document tail to attach to.
        let pa = PrincipalId::new();
        let pb = PrincipalId::new();
        insert_player_abc(&documents, a, pa, "X:1\nK:C\nCDEF|\n");
        insert_player_abc(&documents, b, pb, "X:1\nK:C\nCDEF|\n");

        // Two failing cells on the shared TRACK timeline: one authored by pa (tick 1),
        // one by pb (tick 2).
        let track = TrackId::solo();
        let tl = kernel.arm_track_timeline(
            track.clone(),
            TickClock { ticks_per_sec: 1.0, safety_factor: 1.0, commit_margin: TickDelta::new(0) },
            Tick::ZERO,
        );
        {
            let mut g = tl.lock();
            g.register_resolver(Box::new(AlwaysFails));
            for (t, played_by) in [(1i64, pa), (2i64, pb)] {
                g.schedule(Cell::deferred_on(
                    Span::instant(Tick::new(t)),
                    Recipe {
                        resolver: ResolverId::new("always_fails"),
                        params: serde_json::Value::Null,
                        query: ContextQuery::default(),
                        fallback: Fallback::Skip,
                    },
                    track.clone(),
                    played_by,
                ))
                .unwrap();
            }
        }

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        for (context, performer) in [(a, pa), (b, pb)] {
            let db = kernel.kernel_db().lock();
            let workspace = db.get_or_create_default_workspace(performer).unwrap();
            db.insert_context_with_document(&ContextRow {
                context_id: context, label: None, system_prompt: None,
                context_state: ContextState::Live,
                created_at: 0, created_by: performer,
                forked_from: None, fork_kind: None, archived_at: None, workspace_id: None,
                preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None, pinned_slot: None,
                demoted_at: None, paused_at: None, origin_host: None,
                performer: None, supervisor_ctx: None, persona: None, board_id: None,
            }, workspace).unwrap();
            db.update_performer(context, Some(performer)).unwrap();
        }
        sched.attach(track.clone(), a, slow_attachment(), slow_policy()).unwrap();
        sched.attach(track.clone(), b, slow_attachment(), slow_policy()).unwrap();
        sched.play(&track, base);

        let errors = |ctx: ContextId| -> usize {
            documents
                .block_snapshots(ctx)
                .unwrap()
                .into_iter()
                .filter(|b| b.kind == BlockKind::Error)
                .count()
        };

        sched.fire_due(base + Duration::from_secs(1)); // pa's cell fails
        sched.flush_materializer();
        sched.fire_due(base + Duration::from_secs(2)); // pb's cell fails
        sched.flush_materializer();

        assert_eq!(errors(a), 1, "producer a's failure surfaces in a's conversation");
        assert_eq!(errors(b), 1, "producer b's failure surfaces in b's conversation — not a's");
    }

    /// A resolver that COMMITS garbage bytes under the ABC mime — bypassing the
    /// cas_commit validator — so the cell commits clean but its derivation at the
    /// write barrier fails every beat (unparseable ABC violates the first-commit
    /// invariant, §5c). The persistent materialize wedge the poison budget bounds.
    struct GarbageAbc;
    impl Resolver for GarbageAbc {
        fn id(&self) -> ResolverId {
            ResolverId::new("garbage_abc")
        }
        fn estimate_cost(&self, _p: &serde_json::Value, _c: &dyn ResolverCtx) -> Duration {
            Duration::ZERO
        }
        fn compute_basis(&self, _p: &serde_json::Value, _c: &dyn ResolverCtx) -> ContextHash {
            ContextHash::of(b"stable")
        }
        fn resolve(
            &self,
            _p: &serde_json::Value,
            _c: &dyn ResolverCtx,
        ) -> kaijutsu_hyoushigi::ResolveFuture {
            Box::pin(std::future::ready((|| {
                Ok(Resolution::new(b"this is not abc {{{ ][".to_vec(), "text/vnd.abc"))
            })()))
        }
    }

    #[tokio::test]
    async fn poison_cell_skip_surfaces_error_block() {
        use kaijutsu_types::BlockKind;

        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let player = PrincipalId::new();
        insert_player_abc(&documents, ctx, player, "X:1\nK:C\nCDEF|\n");

        // Cell at tick 1 commits clean but fails to derive (garbage ABC).
        let tl = kernel.arm_track_timeline(
            TrackId::solo(),
            TickClock { ticks_per_sec: 1.0, safety_factor: 1.0, commit_margin: TickDelta::new(0) },
            Tick::ZERO,
        );
        {
            let mut g = tl.lock();
            g.register_resolver(Box::new(GarbageAbc));
            g.schedule(Cell::deferred_on(
                Span::instant(Tick::new(1)),
                Recipe {
                    resolver: ResolverId::new("garbage_abc"),
                    params: serde_json::Value::Null,
                    query: ContextQuery::default(),
                    fallback: Fallback::Skip,
                },
                TrackId::solo(),
                PrincipalId::beat(),
            ))
            .unwrap();
        }

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        sched.attach(TrackId::solo(), ctx, slow_attachment(), slow_policy()).unwrap();
        sched.play(&TrackId::solo(), base);

        let errors = |documents: &SharedBlockStore| -> usize {
            documents
                .block_snapshots(ctx)
                .unwrap()
                .into_iter()
                .filter(|b| b.kind == BlockKind::Error)
                .count()
        };

        // Beats 1..MATERIALIZE_RETRY_BUDGET wedge: the cell commits at tick 1 and
        // fails to derive every beat (Retry, no Error block yet).
        for i in 1..MATERIALIZE_RETRY_BUDGET as u64 {
            sched.fire_due(base + Duration::from_secs(i));
            sched.flush_materializer();
            assert_eq!(
                errors(&documents),
                0,
                "no poison Error block while still within the retry budget (beat {i})"
            );
        }

        // The budget-th failure trips SkipPoison → exactly one Error block.
        sched.fire_due(base + Duration::from_secs(MATERIALIZE_RETRY_BUDGET as u64));
        sched.flush_materializer();
        assert_eq!(
            errors(&documents),
            1,
            "budget exhaustion surfaces exactly one poison-skip Error block"
        );

        // The cell was skipped (high_water advanced past it): later beats add no
        // duplicate poison Error block.
        for i in (MATERIALIZE_RETRY_BUDGET as u64 + 1)..(MATERIALIZE_RETRY_BUDGET as u64 + 5) {
            sched.fire_due(base + Duration::from_secs(i));
            sched.flush_materializer();
        }
        assert_eq!(
            errors(&documents),
            1,
            "the skipped poison cell surfaces ONE Error block, not one per later beat"
        );
    }

    #[test]
    fn render_instant_offsets_by_lead_and_clamps_at_zero() {
        let base = Instant::now();
        let period = Duration::from_millis(500);
        // 3 beats ahead → base + 1500 ms.
        assert_eq!(
            render_instant(base, period, Tick::new(8), Tick::new(5)),
            base + Duration::from_millis(1500)
        );
        // Exactly at the playhead → base (offset 0).
        assert_eq!(render_instant(base, period, Tick::new(5), Tick::new(5)), base);
        // Behind the playhead (shouldn't happen for a fresh commit) → clamped to base.
        assert_eq!(render_instant(base, period, Tick::new(3), Tick::new(5)), base);
    }



    #[tokio::test]
    async fn one_beat_shares_epoch_and_tick_across_woken_contexts() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let a = ContextId::new();
        let b = ContextId::new();
        documents.create_document(a, DocumentKind::Conversation, None).unwrap();
        documents.create_document(b, DocumentKind::Conversation, None).unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let track_id = TrackId::solo();
        let att = Attachment { wakeup: Cadence::new(1), rotate: None, ooda_armed: true, pulse: 0 };
        sched.attach(track_id.clone(), a, att, slow_policy()).unwrap();
        sched.attach(track_id.clone(), b, att, slow_policy()).unwrap();
        sched.play(&track_id, base);

        let out = sched.fire_due(base + Duration::from_secs(1));
        assert!(
            out.ooda_due.contains(&a) && out.ooda_due.contains(&b),
            "both contexts woke on beat 1"
        );
        let env_a = sched.transport_env(a);
        let env_b = sched.transport_env(b);
        assert_eq!(env_a["KJ_TRACK"], track_id.as_str());
        assert_eq!(env_b["KJ_TRACK"], track_id.as_str());
        assert_eq!(
            env_a.get("KJ_EPOCH_NS"),
            env_b.get("KJ_EPOCH_NS"),
            "both see the beat's single latched wall-clock epoch"
        );
        assert!(
            env_a.get("KJ_EPOCH_NS").is_some_and(|e| e != "0"),
            "epoch is latched to a real instant"
        );
        assert_eq!(env_a.get("KJ_TICK"), env_b.get("KJ_TICK"), "same musical tick");
    }

    #[tokio::test]
    async fn pulse_is_per_attachment_not_per_track_beat() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let probe = ContextId::new();
        let musician = ContextId::new();
        documents.create_document(probe, DocumentKind::Conversation, None).unwrap();
        documents.create_document(musician, DocumentKind::Conversation, None).unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let track_id = TrackId::solo();
        let probe_att =
            Attachment { wakeup: Cadence::new(1), rotate: None, ooda_armed: true, pulse: 0 };
        let musician_att =
            Attachment { wakeup: Cadence::new(2), rotate: None, ooda_armed: true, pulse: 0 };
        sched.attach(track_id.clone(), probe, probe_att, slow_policy()).unwrap();
        sched.attach(track_id.clone(), musician, musician_att, slow_policy()).unwrap();
        sched.play(&track_id, base);

        for i in 1..=4 {
            sched.fire_due(base + Duration::from_secs(i));
        }
        assert_eq!(sched.transport_env(probe).get("KJ_PULSE").unwrap(), "4");
        assert_eq!(sched.transport_env(musician).get("KJ_PULSE").unwrap(), "2");
        assert_eq!(
            sched.transport_env(probe).get("KJ_EPOCH_NS"),
            sched.transport_env(musician).get("KJ_EPOCH_NS"),
        );
        assert_eq!(sched.transport_env(probe).get("KJ_TICK").unwrap(), "4");
    }

    #[tokio::test]
    async fn fresh_context_attaches_at_track_playhead_no_catchup() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let a = ContextId::new();
        documents.create_document(a, DocumentKind::Conversation, None).unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let track_id = TrackId::solo();
        sched.attach(track_id.clone(), a, slow_attachment(), slow_policy()).unwrap();
        sched.play(&track_id, base);
        for i in 1..=5 {
            sched.fire_due(base + Duration::from_secs(i));
        }
        assert_eq!(sched.track_playhead(&track_id), Some(Tick::new(5)));

        // A FRESH context b (no pre-existing timeline) attaches to the running track.
        let b = ContextId::new();
        documents.create_document(b, DocumentKind::Conversation, None).unwrap();
        sched.attach(track_id.clone(), b, slow_attachment(), slow_policy()).unwrap();
        assert_eq!(
            sched.track_playhead(&track_id).unwrap(),
            Tick::new(5),
            "fresh context seeds at the track's current playhead, not zero"
        );

        // One more beat: b's Timeline advances exactly one step (5→6), no catch-up.
        sched.fire_due(base + Duration::from_secs(6));
        assert_eq!(
            sched.track_playhead(&track_id).unwrap(),
            Tick::new(6),
            "the first beat after attach is one step, not a catch-up from zero"
        );
    }

    /// `stop` halts ONE track's clock and leaves a sibling track beating — two
    /// independent clock domains.
    #[tokio::test]
    async fn stop_halts_one_track_leaves_sibling_running() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let a = ContextId::new();
        let b = ContextId::new();
        documents.create_document(a, DocumentKind::Conversation, None).unwrap();
        documents.create_document(b, DocumentKind::Conversation, None).unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let solo = TrackId::solo();
        let bass = TrackId::new("bass").unwrap();
        arm_track_with_markers(&kernel, &solo, 5);
        arm_track_with_markers(&kernel, &bass, 5);
        sched.attach(solo.clone(), a, slow_attachment(), slow_policy()).unwrap();
        sched.attach(bass.clone(), b, slow_attachment(), slow_policy()).unwrap();
        let score_a = sched.score_context(&solo);
        let score_b = sched.score_context(&bass);
        sched.play(&solo, base);
        sched.play(&bass, base);

        sched.fire_due(base + Duration::from_secs(1));
        sched.flush_materializer();
        assert_eq!(contents(&documents, score_a).len(), 1);
        assert_eq!(contents(&documents, score_b).len(), 1);

        // Stop only the solo track; the bass track is a separate clock domain.
        sched.stop(&solo);
        let out = sched.fire_due(base + Duration::from_secs(2));
        sched.flush_materializer();
        assert_eq!(out.fired, vec![b], "only the bass track still beats");
        assert_eq!(contents(&documents, score_a).len(), 1, "solo frozen");
        assert_eq!(contents(&documents, score_b).len(), 2, "bass kept beating");
    }

    /// `stop` is clock-only: it does NOT disarm a context's OODA. After stop+play the
    /// context fires its `tick` again with no manual re-arm (MIDI transport idiom;
    /// the OLD per-context `Stop` cleared OODA, the track `Stop` does not).
    #[tokio::test]
    async fn stop_is_clock_only_does_not_disarm_ooda() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let track_id = TrackId::solo();
        let att = Attachment { wakeup: Cadence::new(1), rotate: None, ooda_armed: true, pulse: 0 };
        sched.attach(track_id.clone(), ctx, att, slow_policy()).unwrap();
        sched.play(&track_id, base);

        let out1 = sched.fire_due(base + Duration::from_secs(1));
        assert_eq!(out1.ooda_due, vec![ctx], "OODA fires while playing");

        // Stop, then play again within one period — OODA must survive (clock-only stop),
        // no manual re-arm, and the generation token keeps it to a single beat.
        sched.stop(&track_id);
        sched.play(&track_id, base + Duration::from_secs(1));
        let out2 = sched.fire_due(base + Duration::from_secs(2));
        assert_eq!(
            out2.ooda_due,
            vec![ctx],
            "stop did not disarm OODA — it fires again after play with no re-arm"
        );
    }

    #[tokio::test]
    async fn stop_then_play_within_one_period_beats_once() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let track_id = TrackId::solo();
        arm_track_with_markers(&kernel, &track_id, 10);
        sched.attach(track_id.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        let score = sched.score_context(&track_id);
        sched.play(&track_id, base);
        sched.fire_due(base + Duration::from_secs(1)); // beat 1 → re-pushes at +2 (gen 1)
        sched.flush_materializer();
        assert_eq!(contents(&documents, score).len(), 1);

        // stop + play WITHIN the same period, before the re-pushed (gen 1) entry pops.
        sched.stop(&track_id);
        sched.play(&track_id, base + Duration::from_secs(1)); // gen 2, pushes at +2

        // At +2 BOTH the stale gen-1 re-push and the fresh gen-2 entry are due; only the
        // current generation processes.
        let out = sched.fire_due(base + Duration::from_secs(2));
        sched.flush_materializer();
        assert_eq!(out.fired, vec![ctx], "exactly one beat, not two (generation token)");
        assert_eq!(contents(&documents, score).len(), 2, "playhead advanced once: +beat-2");
    }

    #[tokio::test]
    async fn thick_context_attach_bumps_a_lagging_track_playhead() {
        use kaijutsu_types::{BlockId, BlockKind, BlockSnapshotBuilder};
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let thin = ContextId::new();
        documents.create_document(thin, DocumentKind::Conversation, None).unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let base = Instant::now();
        let track_id = TrackId::solo();
        // A thin context (no committed blocks) creates the track and runs it to tick 5.
        sched.attach(track_id.clone(), thin, slow_attachment(), slow_policy()).unwrap();
        sched.play(&track_id, base);
        for i in 1..=5 {
            sched.fire_due(base + Duration::from_secs(i));
        }
        assert_eq!(sched.track_playhead(&track_id), Some(Tick::new(5)));

        // A thick context with committed history up to tick 20 attaches.
        let thick = ContextId::new();
        documents.create_document(thick, DocumentKind::Conversation, None).unwrap();
        let player = PrincipalId::new();
        let seq = documents.reserve_block_id(thick, player).unwrap().seq;
        let snap = BlockSnapshotBuilder::new(BlockId::new(thick, player, seq), BlockKind::Text)
            .tick(Tick::new(20))
            .order_key(format!("V{:0>11}AAAA", 20))
            .content("c")
            .build();
        documents.insert_from_snapshot_as(thick, snap, None, Some(player)).unwrap();
        assert_eq!(documents.max_tick(thick).unwrap(), Some(Tick::new(20)));

        sched.attach(track_id.clone(), thick, slow_attachment(), slow_policy()).unwrap();
        assert_eq!(
            sched.track_playhead(&track_id),
            Some(Tick::new(20)),
            "the track is pulled up to the joining context's committed frontier"
        );
        assert_eq!(
            kernel.track_timeline(&track_id).unwrap().lock().playhead(),
            Tick::new(20),
            "the thick context's Timeline is at its frontier, not frozen behind the track"
        );
    }

    /// `detach` persists the track's CURRENT playhead — the rotate-horizon handoff is
    /// the durable record a 0-block child inherits across a crash. The beat path does
    /// NOT persist every beat, so without the detach-persist a crash in the rotation
    /// gap would rewind the lane on the child's re-attach (gemini review).
    #[tokio::test]
    async fn detach_persists_the_track_playhead_for_crash_safe_handoff() {
        let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;
        let mut sched = BeatScheduler::new(kernel, documents);
        let track = TrackId::new("bass").unwrap();
        let base = Instant::now();
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        sched.play(&track, base);
        for i in 1..=4 {
            sched.fire_due(base + Duration::from_secs(i));
        }
        // The beat path didn't persist: the row still reads the attach/play playhead.
        assert_eq!(
            db.lock().get_track("bass").unwrap().unwrap().playhead_tick,
            Some(0),
            "the beat path does not persist every beat"
        );
        // Detach (the rotation handoff) snapshots the live playhead durably.
        sched.detach(&track, ctx);
        assert_eq!(
            db.lock().get_track("bass").unwrap().unwrap().playhead_tick,
            Some(4),
            "detach persists the handoff playhead so a 0-block child inherits it across a crash"
        );
    }

    // ── delete (kj transport delete) ────────────────────────────────────

    /// `delete` refuses an unknown track loudly (mirrors `track_ack`'s style for
    /// every other clock-domain command) rather than reporting a blind success.
    #[tokio::test]
    async fn delete_refuses_unknown_track() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let mut sched = BeatScheduler::new(kernel, documents);
        let track = TrackId::new("nope").unwrap();
        let err = sched.delete(&track).unwrap_err();
        assert!(
            err.contains("nothing to delete"),
            "refusal explains why: {err}"
        );
    }

    /// `delete` is the scheduler's first real track-teardown path: after it, the
    /// track is gone from `snapshot_tracks` (the `listTracks` wire surface) and
    /// its live `Timeline` is torn down — a db-less (embedded/test) store simply
    /// skips the tombstone step (`Ok(None)`, no DB to write to).
    #[tokio::test]
    async fn delete_tears_down_the_live_track_and_timeline() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let track = TrackId::new("bass").unwrap();
        arm_track_with_markers(&kernel, &track, 3);
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        assert!(kernel.track_timeline(&track).is_some(), "armed by attach");

        let ack = sched.delete(&track);
        assert_eq!(ack, Ok(None), "db-less store: nothing to tombstone");
        assert!(
            sched.snapshot_tracks().is_empty(),
            "the track vanishes from the roster"
        );
        assert!(
            kernel.track_timeline(&track).is_none(),
            "the live Timeline is disarmed — the first real teardown"
        );

        // A second delete of the same (now-gone) track refuses.
        let err = sched.delete(&track).unwrap_err();
        assert!(err.contains("nothing to delete"), "{err}");
    }

    #[tokio::test]
    async fn delete_detaches_every_context_purges_attachments_and_tombstones_the_row() {
        let (kernel, documents, db, ctx_a) = db_backed_kernel_and_docs().await;
        // A second context on the same db/workspace, attached to the SAME track —
        // proves "every attached context," not just the one `db_backed_kernel_and_docs`
        // hands back.
        use kaijutsu_kernel::kernel_db::ContextRow;
        use kaijutsu_types::ContextState;
        let ctx_b = ContextId::new();
        {
            let g = db.lock();
            let ws = g.get_or_create_default_workspace(PrincipalId::new()).unwrap();
            g.insert_context_with_document(
                &ContextRow {
                    context_id: ctx_b,
                    label: Some("lead".to_string()),
                    system_prompt: None,
                    context_state: ContextState::Live,
                    created_at: 0,
                    created_by: PrincipalId::new(),
                    forked_from: None,
                    fork_kind: None,
                    archived_at: None,
                    workspace_id: None,
                    preset_id: None,
                    concluded_at: None,
                    last_activity_at: None,
                    promoted_at: None,
                    pinned_slot: None,
                    demoted_at: None,
                    paused_at: None,
                    origin_host: None,
                    performer: None, supervisor_ctx: None, persona: None, board_id: None,
                },
                ws,
            )
            .unwrap();
        }
        documents.create_document(ctx_b, DocumentKind::Conversation, None).unwrap();

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let track = TrackId::new("bass").unwrap();
        let base = Instant::now();
        sched.attach(track.clone(), ctx_a, slow_attachment(), slow_policy()).unwrap();
        sched.attach(track.clone(), ctx_b, slow_attachment(), slow_policy()).unwrap();
        sched.play(&track, base);
        for i in 1..=3 {
            sched.fire_due(base + Duration::from_secs(i));
        }
        assert_eq!(
            sched.snapshot_tracks()[0].attached.len(),
            2,
            "both contexts attached before delete"
        );
        let score_ctx = sched.score_context(&track);

        let tombstone = sched
            .delete(&track)
            .expect("delete succeeds")
            .expect("delete reports the tombstone name");
        assert!(
            tombstone.starts_with("bass~tombstone-"),
            "tombstone name carries the original id: {tombstone}"
        );

        // Both attachment rows are permanently gone (not just live-detached).
        assert!(
            db.lock().get_attachment("bass", ctx_a).unwrap().is_none(),
            "ctx_a's persisted attachment row is purged"
        );
        assert!(
            db.lock().get_attachment("bass", ctx_b).unwrap().is_none(),
            "ctx_b's persisted attachment row is purged"
        );

        // Hidden under the original name from both read paths.
        assert!(
            db.lock().get_track("bass").unwrap().is_none(),
            "get_track(original name) sees nothing post-tombstone"
        );
        assert!(
            db.lock().list_tracks().unwrap().is_empty(),
            "list_tracks excludes the tombstoned row"
        );

        // The row survives under the tombstone name: playhead persisted (the
        // SAME handoff a plain detach snapshots) and score_context_id intact —
        // the durable recovery payload.
        let row = db.lock().get_track(&tombstone).unwrap().unwrap();
        assert_eq!(
            row.playhead_tick,
            Some(3),
            "the handoff playhead persisted before the rename"
        );
        assert_eq!(
            row.score_context_id,
            Some(score_ctx),
            "score_context_id survives — the durable recovery payload"
        );

        // Gone from the live roster and its Timeline torn down.
        assert!(sched.snapshot_tracks().is_empty());
        assert!(kernel.track_timeline(&track).is_none());
    }

    #[tokio::test]
    async fn delete_after_a_manual_detach_sweeps_the_leftover_row() {
        let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;
        let track = TrackId::new("bass").unwrap();
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();

        sched.detach(&track, ctx);
        assert!(
            db.lock().get_attachment("bass", ctx).unwrap().is_some(),
            "plain detach leaves the persisted row (rotation inheritance)"
        );

        let tombstone = sched
            .delete(&track)
            .expect("delete succeeds after a manual detach")
            .expect("tombstone name reported");
        assert!(tombstone.starts_with("bass~tombstone-"), "{tombstone}");
        assert!(db.lock().get_attachment("bass", ctx).unwrap().is_none());
        assert!(db.lock().get_track("bass").unwrap().is_none());
    }

    #[tokio::test]
    async fn delete_cold_tombstones_a_persisted_row_with_no_live_clock() {
        let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;
        let track = TrackId::new("bass").unwrap();
        {
            // First life: attach persists the track + attachment rows.
            let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
            sched.attach(track.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
        }

        // Second life: a fresh scheduler over the same store — no TrackState.
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        assert!(sched.snapshot_tracks().is_empty(), "restart: no live clock domains");

        let tombstone = sched
            .delete(&track)
            .expect("cold delete succeeds against the persisted row")
            .expect("cold delete reports the tombstone name");
        assert!(tombstone.starts_with("bass~tombstone-"), "{tombstone}");
        assert!(
            db.lock().get_attachment("bass", ctx).unwrap().is_none(),
            "cold delete purges the persisted attachment row"
        );
        assert!(db.lock().get_track("bass").unwrap().is_none());

        // A name with no live clock AND no persisted row refuses, loudly
        // naming both absences.
        let err = sched.delete(&TrackId::new("ghost").unwrap()).unwrap_err();
        assert!(err.contains("no persisted row"), "{err}");
    }

    #[tokio::test]
    async fn restore_autostart_tracks_resumes_only_opted_in_playing_watches() {
        let (kernel, documents, db, ctx_watch) = db_backed_kernel_and_docs().await;
        let ctx_stopped = ContextId::new();
        let ctx_music = ContextId::new();
        let ctx_concluded = ContextId::new();
        for ctx in [ctx_stopped, ctx_music, ctx_concluded] {
            let ws = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
            db.lock().insert_context_with_document(&kaijutsu_kernel::ContextRow {
                context_id: ctx, label: None, system_prompt: None,
                context_state: kaijutsu_types::ContextState::Live,
                created_at: 0, created_by: PrincipalId::system(),
                forked_from: None, fork_kind: None, archived_at: None,
                concluded_at: (ctx == ctx_concluded).then_some(100), last_activity_at: None, promoted_at: None, pinned_slot: None,
                demoted_at: None, paused_at: None, workspace_id: None,
                preset_id: None, origin_host: None, performer: None,
                supervisor_ctx: None, persona: None, board_id: None,
            }, ws).unwrap();
            documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        }
        let watch = TrackId::new("banto-watch").unwrap();
        let stopped_watch = TrackId::new("paused-watch").unwrap();
        let concluded_watch = TrackId::new("concluded-watch").unwrap();
        let music = TrackId::new("bass").unwrap();
        {
            let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
            let base = Instant::now();
            sched.attach(watch.clone(), ctx_watch, slow_attachment(), slow_policy()).unwrap();
            sched.play(&watch, base);
            sched.attach(stopped_watch.clone(), ctx_stopped, slow_attachment(), slow_policy()).unwrap();
            sched.play(&stopped_watch, base);
            sched.stop(&stopped_watch);
            sched.attach(concluded_watch.clone(), ctx_concluded, slow_attachment(), slow_policy()).unwrap();
            sched.play(&concluded_watch, base);
            sched.attach(music.clone(), ctx_music, slow_attachment(), slow_policy()).unwrap();
            sched.play(&music, base);
        }
        assert!(db.lock().set_track_autostart("banto-watch", true).unwrap());
        assert!(db.lock().set_track_autostart("paused-watch", true).unwrap());
        assert!(db.lock().set_track_autostart("concluded-watch", true).unwrap());
        // `bass` keeps the default autostart = false.

        // Simulate cold restart: fresh scheduler restores only `banto-watch`.
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let now = Instant::now();
        let resumed = sched.restore_autostart_tracks(now);
        assert_eq!(resumed, vec![watch.clone()]);
        let snap = sched.snapshot_tracks();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].id, watch);
        assert!(snap[0].playing);
        assert_eq!(snap[0].attached, vec![ctx_watch]);
        assert!(sched.next_wake().is_some(), "resumed watch is scheduled to beat");
    }

    /// Records this thread's `log` messages.
    struct ThreadLog;

    thread_local! {
        static LOGGED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    impl log::Log for ThreadLog {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }
        fn log(&self, record: &log::Record<'_>) {
            LOGGED.with_borrow_mut(|lines| lines.push(record.args().to_string()));
        }
        fn flush(&self) {}
    }

    #[tokio::test]
    async fn restore_autostart_tracks_reports_a_context_it_cannot_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kernel.db");
        let (kernel, documents, db, ctx) =
            db_backed_kernel_and_docs_in(kaijutsu_kernel::kernel_db::KernelDb::open(&path).unwrap()).await;
        let watch = TrackId::new("banto-watch").unwrap();
        {
            let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
            sched.attach(watch.clone(), ctx, slow_attachment(), slow_policy()).unwrap();
            sched.play(&watch, Instant::now());
        }
        assert!(db.lock().set_track_autostart("banto-watch", true).unwrap());
        let changed = rusqlite::Connection::open(&path)
            .unwrap()
            .execute("UPDATE contexts SET created_at = 'not a time'", [])
            .unwrap();
        assert!(changed > 0);
        assert!(db.lock().get_context(ctx).is_err(), "the row is unreadable");

        log::set_logger(&ThreadLog).expect("no other logger in this test binary");
        log::set_max_level(log::LevelFilter::Trace);
        let mut sched = BeatScheduler::new(kernel.clone(), documents);
        let resumed = sched.restore_autostart_tracks(Instant::now());

        assert!(resumed.is_empty(), "an unreadable context is not attached");
        let logged = LOGGED.with_borrow(|lines| lines.join("\n"));
        assert!(
            logged.contains(&ctx.short().to_string()) && logged.contains("banto-watch"),
            "the read error was dropped; logged: {logged}"
        );
    }

    /// Verifies that a track's tick path (`fire_due` + `transport_env` + `fire_tick`)
    /// completes without stalling when `KernelDb` mutex is held on another thread,
    /// with a real dispatcher wired so `reserve_runtime_slot()` and
    /// `submit_reserved_rc_lifecycle()` execute, and that the tick runs once unlocked.
    #[test]
    fn beat_scheduler_tick_does_not_stall_when_kernel_db_is_locked() {
        run_lifecycle_test(|| async {
            let (mut sched, kernel, ctx) = lifecycle_scheduler(
                "offload-tick",
                "tick",
                "kj block create --role system --kind text --content offload-tick-ran",
            )
            .await;
            kernel.kernel_db().lock().seed_test_root_console().unwrap();
            let track = TrackId::new("offload").unwrap();
            arm_track_with_markers(&kernel, &track, 1);

            let policy = BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 16 };
            let att = Attachment { wakeup: Cadence::new(1), rotate: None, ooda_armed: true, pulse: 0 };
            sched.attach(track.clone(), ctx, att, policy).unwrap();
            let base = Instant::now();
            sched.play(&track, base);

            let db = kernel.kernel_db().clone();
            let (locked_tx, locked_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let db_holder = std::thread::spawn(move || {
                let _guard = db.lock();
                locked_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
            });
            locked_rx.recv_timeout(Duration::from_secs(1)).unwrap();

            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let tick_thread = std::thread::spawn(move || {
                let started = std::time::Instant::now();
                let outcome = sched.fire_due(base + Duration::from_secs(1));
                assert_eq!(outcome.ooda_due, vec![ctx]);
                let _env = sched.transport_env(ctx);
                for c in outcome.ooda_due {
                    sched.fire_tick(c);
                }
                let _ = done_tx.send(started.elapsed());
            });

            let wait_res = done_rx.recv_timeout(Duration::from_millis(200));
            let _ = release_tx.send(());
            let _ = db_holder.join();
            let _ = tick_thread.join();

            let elapsed = wait_res.expect(
                "beat-scheduler tick stalled >200ms while KernelDb mutex was held on another thread",
            );
            assert!(
                elapsed < Duration::from_millis(100),
                "tick took {elapsed:?} while KernelDb was held (expected <100ms)"
            );

            wait_for_lifecycle_marker(&kernel, ctx, "offload-tick-ran").await;
            kernel.shutdown_runtime_worker().await.unwrap();
        });
    }

    /// Verifies that a rotate horizon beat (`rotate: Some(Cadence::new(1))`)
    /// completes without stalling when `KernelDb` mutex is held on another thread
    /// (both the detach persistence and the rotate lifecycle submission/fallback),
    /// and that the rotate lifecycle runs once `KernelDb` unlocks.
    #[test]
    fn beat_scheduler_rotate_tick_does_not_stall_when_kernel_db_is_locked() {
        run_lifecycle_test(|| async {
            let (mut sched, kernel, ctx) = lifecycle_scheduler(
                "offload-rotate",
                "rotate",
                "kj block create --role system --kind text --content offload-rotate-ran",
            )
            .await;
            kernel.kernel_db().lock().seed_test_root_console().unwrap();
            let track = TrackId::new("offload-rot").unwrap();
            arm_track_with_markers(&kernel, &track, 1);

            let policy = BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 1 };
            let att = Attachment {
                wakeup: Cadence::new(1),
                rotate: Some(Cadence::new(1)),
                ooda_armed: true,
                pulse: 0,
            };
            sched.attach(track.clone(), ctx, att, policy).unwrap();
            let base = Instant::now();
            sched.play(&track, base);

            let db = kernel.kernel_db().clone();
            let (locked_tx, locked_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let db_holder = std::thread::spawn(move || {
                let _guard = db.lock();
                locked_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
            });
            locked_rx.recv_timeout(Duration::from_secs(1)).unwrap();

            let track_expected = track.clone();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let tick_thread = std::thread::spawn(move || {
                let started = std::time::Instant::now();
                let outcome = sched.fire_due(base + Duration::from_secs(1));
                assert_eq!(outcome.rotate_due, vec![(track_expected, ctx)]);
                for (t, c) in outcome.rotate_due {
                    sched.fire_rotate(&t, c);
                }
                let _ = done_tx.send(started.elapsed());
            });

            let wait_res = done_rx.recv_timeout(Duration::from_millis(200));
            let _ = release_tx.send(());
            let _ = db_holder.join();
            let _ = tick_thread.join();

            let elapsed = wait_res.expect(
                "beat-scheduler rotate tick stalled >200ms while KernelDb mutex was held",
            );
            assert!(
                elapsed < Duration::from_millis(100),
                "rotate tick took {elapsed:?} while KernelDb was held (expected <100ms)"
            );

            wait_for_lifecycle_marker(&kernel, ctx, "offload-rotate-ran").await;
            kernel.shutdown_runtime_worker().await.unwrap();
        });
    }

    /// Verifies that `LaggingPastRetention` recovers loudly (fast-forwarding the
    /// cursor and surfacing an Error block) instead of wedging materialization.
    #[tokio::test]
    async fn materialize_track_recovers_from_lagging_past_retention_and_surfaces_error() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let track = TrackId::new("gap-recover").unwrap();

        let clock = TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        };
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let policy = BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 16 };
        sched.attach(track.clone(), ctx, slow_attachment(), policy).unwrap();
        let score = sched.score_context(&track);
        let tl = kernel.track_timeline(&track).unwrap();
        {
            let mut g = tl.lock();
            *g = std::mem::replace(&mut *g, kaijutsu_hyoushigi::Timeline::new(clock))
                .with_retention(2, 2);
            struct FixedAbc;
            impl Resolver for FixedAbc {
                fn id(&self) -> ResolverId { ResolverId::new("fixed_abc") }
                fn estimate_cost(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> Duration { Duration::ZERO }
                fn compute_basis(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> ContextHash { ContextHash::of(b"ok") }
                fn resolve(&self, p: &serde_json::Value, _: &dyn ResolverCtx) -> kaijutsu_hyoushigi::ResolveFuture {
                    let abc = p["abc"].as_str().unwrap().to_string();
                    Box::pin(std::future::ready(Ok(Resolution::new(abc.into_bytes(), super::ABC_MIME))))
                }
            }
            g.register_resolver(Box::new(FixedAbc));
            for beat in 1..=4 {
                g.schedule(Cell::deferred_on(
                    Span::instant(Tick::new(beat)),
                    Recipe {
                        resolver: ResolverId::new("fixed_abc"),
                        params: serde_json::json!({ "abc": format!("X:{beat}\nK:C\nCDEF|\n") }),
                        query: ContextQuery::default(),
                        fallback: Fallback::Skip,
                    },
                    track.clone(),
                    PrincipalId::beat(),
                ))
                .unwrap();
            }
            // Commit 4 cells without acking (pending = 4 > retention = 2 -> LaggingPastRetention).
            for beat in 1..=4 {
                g.advance_to(Tick::new(beat));
            }
            assert_eq!(g.committed_len(), 4);
        }

        let base = Instant::now();
        sched.play(&track, base);

        // Next beat triggers materialize_track, which must recover from LaggingPastRetention,
        // surface an Error block, and materialize the retained tail (cells 2 and 3).
        sched.fire_due(base + Duration::from_secs(1));
        sched.flush_materializer();

        let blocks = documents.block_snapshots(score).unwrap();
        assert!(
            blocks.iter().any(|b| b.kind == BlockKind::Error && b.content.contains("retention")),
            "expected gap recovery Error block in score, got: {blocks:?}"
        );
        let abc_blocks: Vec<_> = blocks
            .iter()
            .filter(|b| b.content_type == ContentType::Abc)
            .collect();
        assert_eq!(abc_blocks.len(), 2, "retained cells 2 and 3 must materialize after recovery");
        assert!(abc_blocks.iter().any(|b| b.content.contains("X:3")));
        assert!(abc_blocks.iter().any(|b| b.content.contains("X:4")));
    }

    /// Verifies that same-beat `$HEARD` sees newly committed ABC phrases
    /// immediately after `fire_due` (before `flush_materializer` completes),
    /// and that worker completion does not duplicate them.
    #[tokio::test]
    async fn same_beat_heard_sees_newly_committed_abc_before_worker_flush() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let track = TrackId::new("same-beat-heard").unwrap();
        let clock = TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        };
        let tl = kernel.arm_track_timeline(track.clone(), clock, Tick::ZERO);
        {
            let mut g = tl.lock();
            struct OnceAbc;
            impl Resolver for OnceAbc {
                fn id(&self) -> ResolverId { ResolverId::new("once_abc") }
                fn estimate_cost(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> Duration { Duration::ZERO }
                fn compute_basis(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> ContextHash { ContextHash::of(b"ok") }
                fn resolve(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> kaijutsu_hyoushigi::ResolveFuture {
                    Box::pin(std::future::ready(Ok(Resolution::new(
                        b"X:1\nK:C\nCDEF|\n".to_vec(),
                        super::ABC_MIME,
                    ))))
                }
            }
            g.register_resolver(Box::new(OnceAbc));
            g.schedule(Cell::deferred_on(
                Span::instant(Tick::new(1)),
                Recipe {
                    resolver: ResolverId::new("once_abc"),
                    params: serde_json::Value::Null,
                    query: ContextQuery::default(),
                    fallback: Fallback::Skip,
                },
                track.clone(),
                PrincipalId::beat(),
            ))
            .unwrap();
        }

        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let policy = BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 16 };
        sched.attach(track.clone(), ctx, slow_attachment(), policy).unwrap();
        let base = Instant::now();
        sched.play(&track, base);

        // Fire beat 1 WITHOUT calling flush_materializer: `$HEARD` must already contain X:1.
        sched.fire_due(base + Duration::from_secs(1));
        let before_flush: Vec<serde_json::Value> =
            serde_json::from_str(&sched.transport_env(ctx)["KJ_HEARD"]).unwrap();
        assert_eq!(before_flush.len(), 1, "same-beat $HEARD must see X:1 immediately");
        assert_eq!(before_flush[0]["abc"], "X:1\nK:C\nCDEF|\n");

        // After worker flush, X:1 must NOT be duplicated.
        sched.flush_materializer();
        let after_flush: Vec<serde_json::Value> =
            serde_json::from_str(&sched.transport_env(ctx)["KJ_HEARD"]).unwrap();
        assert_eq!(after_flush.len(), 1, "worker completion must not duplicate eager $HEARD entry");
    }

    #[tokio::test]
    async fn beat_scheduler_run_joins_materializer_on_shutdown() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let (tx, rx) = super::BeatIngress::with_capacity(8);
        let sched = BeatScheduler::new(kernel, documents);
        let run_task = tokio::spawn(sched.run(rx));
        drop(tx);
        tokio::time::timeout(Duration::from_secs(5), run_task)
            .await
            .expect("scheduler exits promptly when ingress closes")
            .expect("scheduler task joins cleanly");
    }

    #[test]
    fn heard_ring_caps_at_eight_phrases_in_commit_order() {
        let mut ring = super::HeardRing::new();
        for i in 1..=12i64 {
            ring.push(super::HeardEntry {
                tick: (i / 2) * 16, // intentional ties to assert commit-order preservation
                track: "bass".into(),
                abc: format!("p{i}"),
            });
        }
        assert_eq!(ring.len(), super::HEARD_RING_CAPACITY, "ring must cap at 8 phrases");
        let abcs: Vec<String> = ring.as_slice().into_iter().map(|e| e.abc).collect();
        assert_eq!(
            abcs,
            vec!["p5", "p6", "p7", "p8", "p9", "p10", "p11", "p12"],
            "oldest phrases must drop first, preserving commit order"
        );
    }

    #[test]
    fn bounded_beat_ingress_reports_backpressure_when_full() {
        let (tx, _rx) = super::BeatIngress::with_capacity(2);
        let mk_req = || kaijutsu_kernel::hyoushigi::BeatRequest::Command {
            command: kaijutsu_kernel::hyoushigi::BeatCommand::Play(TrackId::solo()),
            reply: None,
        };
        assert_eq!(tx.try_send(mk_req()), Ok(()));
        assert_eq!(tx.try_send(mk_req()), Ok(()));
        assert_eq!(
            tx.try_send(mk_req()),
            Err(super::BeatIngressError::Full),
            "ingress must reject with Full instead of growing unbounded"
        );
        assert_eq!(tx.backpressure_drops(), 1, "backpressure drop metric must increment");
    }

    #[tokio::test]
    async fn stale_persist_track_is_skipped_after_pause_and_delete() {
        let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let track = TrackId::new("persist-gen").unwrap();
        let policy = BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 16 };
        sched.attach(track.clone(), ctx, slow_attachment(), policy).unwrap();
        sched.play(&track, Instant::now());

        // Capture a stale playing snapshot + generation BEFORE pause().
        let (stale_row, stale_period) = sched.persisted_track_snapshot(&track).unwrap();
        let (stale_gen, current_persist_gen) = {
            let t = &sched.tracks[&track];
            (t.persist_gen.load(std::sync::atomic::Ordering::Acquire), t.persist_gen.clone())
        };
        assert!(stale_row.playing);

        // Synchronous pause() bumps persist_gen and persists playing = false.
        sched.pause(&track);
        assert!(!db.lock().get_track(track.as_str()).unwrap().unwrap().playing);

        // Deliver the stale PersistTrack job; worker must skip it before writing to DB.
        sched
            .materializer_tx
            .as_ref()
            .unwrap()
            .send(super::WorkerJob::PersistTrack {
                track_id: track.clone(),
                persist_gen: stale_gen,
                current_persist_gen: current_persist_gen.clone(),
                row: stale_row.clone(),
                period: stale_period,
            })
            .unwrap();
        sched.flush_materializer();
        assert!(
            !db.lock().get_track(track.as_str()).unwrap().unwrap().playing,
            "stale PersistTrack must not overwrite a newer pause"
        );

        // Now delete the track and send another stale PersistTrack with pre-delete gen.
        let pre_delete_gen = current_persist_gen.load(std::sync::atomic::Ordering::Acquire);
        sched.delete(&track).unwrap();
        assert!(db.lock().get_track(track.as_str()).unwrap().is_none());
        sched
            .materializer_tx
            .as_ref()
            .unwrap()
            .send(super::WorkerJob::PersistTrack {
                track_id: track.clone(),
                persist_gen: pre_delete_gen,
                current_persist_gen,
                row: stale_row,
                period: stale_period,
            })
            .unwrap();
        sched.flush_materializer();
        assert!(
            db.lock().get_track(track.as_str()).unwrap().is_none(),
            "stale PersistTrack must not resurrect a deleted track"
        );
    }

    #[tokio::test]
    async fn stale_materialization_completion_is_dropped_after_delete_and_rearm() {
        let (kernel, documents, db, ctx) = db_backed_kernel_and_docs().await;
        let mut sub = kernel.block_flows().subscribe("block.render_cue");
        let mut sched = BeatScheduler::new(kernel.clone(), documents.clone());
        let track = TrackId::new("rearm-gen").unwrap();
        let policy = BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 16 };
        sched.attach(track.clone(), ctx, slow_attachment(), policy).unwrap();
        sched.play(&track, Instant::now());
        let old_score = sched.score_context(&track);
        let old_gen = sched.tracks[&track].track_gen;
        let old_play_gen = sched.tracks[&track].play_gen;
        let old_tl = kernel.track_timeline(&track).unwrap();

        // Delete, archive old score label, and re-arm the same track name -> strictly newer track_gen and Timeline.
        sched.delete(&track).unwrap();
        db.lock().archive_context(old_score).unwrap();
        let _ = kernel.drift().write().rename(old_score, None);
        while sub.try_recv().is_some() {}
        sched.attach(track.clone(), ctx, slow_attachment(), policy).unwrap();
        sched.play(&track, Instant::now());
        assert_ne!(sched.tracks[&track].track_gen, old_gen);

        sched.apply_worker_completion(super::WorkerCompletion::Materialized {
            track_id: track.clone(),
            track_gen: old_gen,
            play_gen: old_play_gen,
            timeline: old_tl,
            cursor: kaijutsu_kernel::hyoushigi::MaterializeCursor {
                high_water: 99,
                artifacts_done: 0,
                source_block_id: None,
            },
            materialize_failures: 2,
            heard_phrases: vec![(0, Tick::new(1), track.clone(), "X:1\nK:C\nC|\n".into())],
            prepared_cues: vec![kaijutsu_kernel::hyoushigi::PreparedRenderCue {
                index: 0,
                track: track.clone(),
                mime: super::ABC_MIME.into(),
                bytes: b"X:1\nK:C\nC|\n".to_vec(),
                start: Tick::new(1),
            }],
        });

        assert_eq!(sched.tracks[&track].cursor.high_water, 0, "stale cursor must be ignored");
        assert_eq!(sched.tracks[&track].materialize_failures, 0);
        assert_eq!(sched.tracks[&track].heard.len(), 0, "stale heard phrase must be ignored");
        assert!(sub.try_recv().is_none(), "stale cue from deleted track must not publish");
    }

    #[tokio::test]
    async fn explicit_detach_invalidates_inflight_rotate_fallback_reattach() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let mut sched = BeatScheduler::new(kernel, documents);
        let track = TrackId::new("detach-gen").unwrap();
        let policy = BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 1 };
        let att = Attachment {
            wakeup: Cadence::new(1),
            rotate: Some(Cadence::new(1)),
            ooda_armed: true,
            pulse: 0,
        };
        sched.attach(track.clone(), ctx, att, policy).unwrap();
        let track_gen = sched.tracks[&track].track_gen;
        let pre_detach_gen = sched.current_attach_gen(ctx);
        let base = Instant::now();
        sched.play(&track, base);
        let out = sched.fire_due(base + Duration::from_secs(1));
        assert_eq!(out.rotate_due, vec![(track.clone(), ctx)]);

        // Explicit detach bumps attach_gen before the in-flight fallback completion returns.
        sched.detach(&track, ctx);
        sched.apply_worker_completion(super::WorkerCompletion::RotateFallbackReattach {
            track_id: track,
            track_gen,
            context_id: ctx,
            attach_gen: pre_detach_gen,
            attachment: att,
            performer: None,
        });
        assert!(
            sched.track_of(ctx).is_none(),
            "explicit detach must invalidate in-flight RotateFallbackReattach"
        );
    }

    #[tokio::test]
    async fn play_gen_blocks_stale_lookahead_cues_after_pause() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let mut sub = kernel.block_flows().subscribe("block.render_cue");
        let mut sched = BeatScheduler::new(kernel.clone(), documents);
        let track = TrackId::new("play-gen").unwrap();
        let policy = BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 16 };
        sched.attach(track.clone(), ctx, slow_attachment(), policy).unwrap();
        sched.play(&track, Instant::now());

        let track_gen = sched.tracks[&track].track_gen;
        let old_play_gen = sched.tracks[&track].play_gen;
        let tl = kernel.track_timeline(&track).unwrap();

        // Pause flushes cues and bumps play_gen.
        sched.pause(&track);
        let flush = sub.try_recv().expect("pause emits flush cue");
        assert!(matches!(
            flush.payload,
            BlockFlow::RenderCue { ref cue, .. } if cue.mime == kaijutsu_audio::RENDER_FLUSH_MIME
        ));

        // Completion from before pause lands: cursor advances, cue is suppressed.
        sched.apply_worker_completion(super::WorkerCompletion::Materialized {
            track_id: track.clone(),
            track_gen,
            play_gen: old_play_gen,
            timeline: tl.clone(),
            cursor: kaijutsu_kernel::hyoushigi::MaterializeCursor {
                high_water: 1,
                artifacts_done: 0,
                source_block_id: None,
            },
            materialize_failures: 0,
            heard_phrases: Vec::new(),
            prepared_cues: vec![kaijutsu_kernel::hyoushigi::PreparedRenderCue {
                index: 0,
                track: track.clone(),
                mime: super::ABC_MIME.into(),
                bytes: b"X:1\nK:C\nC|\n".to_vec(),
                start: Tick::new(2),
            }],
        });
        assert_eq!(sched.tracks[&track].cursor.high_water, 1, "durable cursor must still advance");
        assert!(sub.try_recv().is_none(), "paused track must not publish stale lookahead cue");

        // Even after resuming with a new play_gen, an older play_gen completion is still suppressed.
        sched.play(&track, Instant::now());
        sched.apply_worker_completion(super::WorkerCompletion::Materialized {
            track_id: track.clone(),
            track_gen,
            play_gen: old_play_gen,
            timeline: tl,
            cursor: kaijutsu_kernel::hyoushigi::MaterializeCursor {
                high_water: 2,
                artifacts_done: 0,
                source_block_id: None,
            },
            materialize_failures: 0,
            heard_phrases: Vec::new(),
            prepared_cues: vec![kaijutsu_kernel::hyoushigi::PreparedRenderCue {
                index: 1,
                track: track.clone(),
                mime: super::ABC_MIME.into(),
                bytes: b"X:2\nK:C\nD|\n".to_vec(),
                start: Tick::new(3),
            }],
        });
        assert_eq!(sched.tracks[&track].cursor.high_water, 2);
        assert!(sub.try_recv().is_none(), "stale play_gen cue must stay suppressed after resume");
    }

    #[tokio::test]
    async fn beat_shutdown_token_joins_materializer_while_kernel_retains_ingress() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let (tx, rx) = super::BeatIngress::with_capacity(8);
        // Kernel retains `tx`, so dropping nothing would otherwise keep `rx` open.
        assert!(kernel.set_beat_ingress(tx));
        let sched = BeatScheduler::new(kernel.clone(), documents);
        let run_task = tokio::spawn(sched.run(rx));

        kernel.stop_beat_scheduler();
        tokio::time::timeout(Duration::from_secs(5), run_task)
            .await
            .expect("stop_beat_scheduler must terminate run() even while Kernel holds beat_ingress")
            .expect("scheduler task joins cleanly");
    }

    #[tokio::test]
    async fn same_beat_heard_updates_even_while_prior_materialization_is_in_flight() {
        let (kernel, documents) = fresh_kernel_and_docs().await;
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let track = TrackId::new("inflight-heard").unwrap();
        let clock = TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        };
        let tl = kernel.arm_track_timeline(track.clone(), clock, Tick::ZERO);
        {
            let mut g = tl.lock();
            struct AbcCell;
            impl Resolver for AbcCell {
                fn id(&self) -> ResolverId { ResolverId::new("abc_cell") }
                fn estimate_cost(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> Duration { Duration::ZERO }
                fn compute_basis(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> ContextHash { ContextHash::of(b"ok") }
                fn resolve(&self, _: &serde_json::Value, _: &dyn ResolverCtx) -> kaijutsu_hyoushigi::ResolveFuture {
                    Box::pin(std::future::ready(Ok(Resolution::new(
                        b"X:1\nK:C\nEFGA|\n".to_vec(),
                        super::ABC_MIME,
                    ))))
                }
            }
            g.register_resolver(Box::new(AbcCell));
            g.schedule(Cell::deferred_on(
                Span::instant(Tick::new(1)),
                Recipe {
                    resolver: ResolverId::new("abc_cell"),
                    params: serde_json::Value::Null,
                    query: ContextQuery::default(),
                    fallback: Fallback::Skip,
                },
                track.clone(),
                PrincipalId::beat(),
            ))
            .unwrap();
        }
        let mut sched = BeatScheduler::new(kernel, documents);
        let policy = BeatPolicy { period: Duration::from_secs(1), beats_per_phrase: 16 };
        sched.attach(track.clone(), ctx, slow_attachment(), policy).unwrap();
        let base = Instant::now();
        sched.play(&track, base);
        // Simulate a prior materialization batch still in flight.
        sched.tracks.get_mut(&track).unwrap().materializing = true;

        sched.fire_due(base + Duration::from_secs(1));
        let heard: Vec<serde_json::Value> =
            serde_json::from_str(&sched.transport_env(ctx)["KJ_HEARD"]).unwrap();
        assert_eq!(heard.len(), 1, "$HEARD must update even while materializing == true");
        assert_eq!(heard[0]["abc"], "X:1\nK:C\nEFGA|\n");
    }
}
