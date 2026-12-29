//! Kernel-side hyoushigi integration: timeline ownership, resolvers, and
//! write-barrier materialization into the block log and CAS.
//!
//! The wall-clock timer that drives the beat lives in `kaijutsu-server`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use kaijutsu_abc::ParseMode;
use kaijutsu_audio::{Clip, CuePayload, RenderCue, CLIP_MIME, PREPARE_MIME};
use kaijutsu_cas::{ContentHash, ContentStore, FileStore};
use kaijutsu_hyoushigi::{ContextQuery, Fallback, Recipe, TickDelta, Timeline};
use kaijutsu_types::{
    BlockId, BlockKind, BlockSnapshotBuilder, ContentType, ContextId, PrincipalId, Role, TrackId,
};
use parking_lot::Mutex;

mod resolver;
pub mod model;
use resolver::CasCommitResolver;

use crate::flows::BlockFlow;

// Re-exported for `kaijutsu-server`'s beat scheduler.
pub use kaijutsu_hyoushigi::{
    Body, Cell, CommittedCellSnapshot, ContentRef, FailureEvent, MaterializeAck, ResolverId, Span,
    TickClock, TimelineGapError, WorkStatus,
};

use crate::block_store::SharedBlockStore;
use crate::kernel::Kernel;

/// The beat period of `bpm` beats per minute, to the nanosecond. `bpm` must be
/// positive.
pub fn period_for_bpm(bpm: u64) -> Duration {
    Duration::from_nanos((60_000_000_000 + bpm / 2) / bpm)
}

/// The nearest whole number of beats per minute for a beat `period`; 0 for a
/// zero period.
pub fn bpm_for_period(period: Duration) -> u64 {
    let ns = period.as_nanos();
    (60_000_000_000 + ns / 2).checked_div(ns).map_or(0, |bpm| bpm as u64)
}

/// Track-level musical clock parameters (tempo period and phrase length).
#[derive(Debug, Clone, Copy)]
pub struct BeatPolicy {
    /// Wall-clock duration of one beat.
    pub period: Duration,
    /// Beats per phrase.
    pub beats_per_phrase: u64,
}

impl BeatPolicy {
    /// 120 BPM quarter-note beat with 32-beat phrases (8 bars of 4/4).
    pub fn musician_default() -> Self {
        Self {
            period: Duration::from_millis(500),
            beats_per_phrase: 32,
        }
    }

    pub fn is_phrase_boundary(&self, beat_count: u64) -> bool {
        self.beats_per_phrase > 0 && beat_count.is_multiple_of(self.beats_per_phrase)
    }

    /// TickClock scaled so one logical tick equals one beat.
    pub fn clock(&self) -> kaijutsu_hyoushigi::TickClock {
        kaijutsu_hyoushigi::TickClock {
            ticks_per_sec: 1.0 / self.period.as_secs_f64(),
            safety_factor: 1.5,
            commit_margin: kaijutsu_hyoushigi::TickDelta::new(1),
        }
    }
}

/// Divisor on a beat or phrase counter (`0` never fires).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cadence {
    pub every: u64,
}

impl Cadence {
    pub fn new(every: u64) -> Self {
        Self { every }
    }

    pub fn is_due(&self, count: u64) -> bool {
        self.every > 0 && count.is_multiple_of(self.every)
    }
}

/// Per-context binding to a track (inherited across forks so children re-bind).
#[derive(Debug, Clone, Copy)]
pub struct Attachment {
    /// Wakeup cadence in beats for the context's `tick` rc hook.
    pub wakeup: Cadence,
    /// Self-fork rotation cadence in phrases (`None` disables auto-rotation).
    pub rotate: Option<Cadence>,
    /// Whether the `tick` rc fires while the track's clock is playing.
    pub ooda_armed: bool,
    /// Monotonic per-attachment wakeup counter (`KJ_PULSE`).
    pub pulse: u64,
}

impl Attachment {
    /// Wakeup once per 32-beat phrase so phrases tile back-to-back; OODA armed,
    /// clock starts stopped.
    pub fn musician_default() -> Self {
        Self {
            wakeup: Cadence::new(32),
            rotate: None,
            ooda_armed: true,
            pulse: 0,
        }
    }
}

/// Transport commands sent to `kaijutsu-server`'s beat scheduler.
///
/// The track tick is event-counted (advances only while playing, freezing on pause).
#[derive(Debug, Clone)]
pub enum BeatCommand {
    /// Bind a context to a track, creating the track stopped with `policy` if absent.
    Attach {
        track: TrackId,
        context_id: ContextId,
        attachment: Attachment,
        /// Initial clock policy used only when creating a new track.
        policy: BeatPolicy,
    },
    /// Unbind a context from a track (the track persists).
    Detach { track: TrackId, context_id: ContextId },
    /// Start the track's clock.
    Play(TrackId),
    /// Pause the track's clock, preserving playhead and attachment state.
    Pause(TrackId),
    /// Stop the track's clock, suspending rotation while keeping OODA arm state.
    Stop(TrackId),
    /// Set the track's beat period.
    SetTempo { track: TrackId, period: Duration },
    /// Arm or disarm one attached context's OODA loop.
    SetOoda { track: TrackId, context_id: ContextId, armed: bool },
    /// Set or clear an attached context's self-fork rotation cadence (in phrases).
    /// `Some(Cadence { every: 0 })` is treated as `None`.
    SetRotate { track: TrackId, context_id: ContextId, every: Option<Cadence> },
    /// Switch the track's beat driver (`System` or `Modeled`).
    SetClock { track: TrackId, kind: ClockKind },
    /// Tombstone-delete a track by name; preserves its score context for recovery.
    Delete { track: TrackId },
}

/// Which clock driver advances a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockKind {
    /// Local timer at a fixed tempo.
    System,
    /// Phase-locked to external `{beat, tempo}` clock estimates.
    Modeled,
}

/// Outcome of a [`BeatCommand`]: `Ok(Some(detail))` carries a command-specific
/// detail: `Delete`'s tombstone name, or why a `Detach` that happened could not
/// save its track.
pub type BeatAck = Result<Option<String>, String>;

/// Live in-memory snapshot of a track from the beat scheduler.
#[derive(Debug, Clone)]
pub struct TrackSnapshot {
    pub id: TrackId,
    /// Durable score context for this track.
    pub score_context: ContextId,
    pub playing: bool,
    /// Event-counted musical time (freezes on pause).
    pub playhead: i64,
    pub period: Duration,
    pub beats_per_phrase: u64,
    /// Beats elapsed while playing (resets on kernel restart).
    pub beat_count: u64,
    /// Wall clock (ns) of the most recent beat, or 0 if not yet fired.
    pub last_epoch_ns: u64,
    pub clock_kind: String,
    pub attached: Vec<ContextId>,
}

/// Message into the beat scheduler.
#[derive(Debug)]
pub enum BeatRequest {
    Command {
        command: BeatCommand,
        reply: Option<tokio::sync::oneshot::Sender<BeatAck>>,
    },
    Snapshot {
        reply: tokio::sync::oneshot::Sender<Vec<TrackSnapshot>>,
    },
    /// External clock reference (`beat`, `tempo_bps`) at observer wallclock `epoch_ns`.
    ClockEstimate {
        context_id: ContextId,
        beat: f64,
        tempo_bps: f64,
        epoch_ns: u64,
        source: String,
    },
    /// Quantize and commit a captured MIDI batch onto the capture context's track score.
    CommitCapture {
        context_id: ContextId,
        /// `MIDI_CAPTURE_MIME` JSON payload.
        payload: Vec<u8>,
        played_by: PrincipalId,
        reply: tokio::sync::oneshot::Sender<Result<BlockId, String>>,
    },
}

impl BeatRequest {
    pub fn kind_name(&self) -> &'static str {
        match self {
            BeatRequest::Command { .. } => "command",
            BeatRequest::Snapshot { .. } => "snapshot",
            BeatRequest::ClockEstimate { .. } => "clock_estimate",
            BeatRequest::CommitCapture { .. } => "commit_capture",
        }
    }
}

impl From<BeatCommand> for BeatRequest {
    fn from(command: BeatCommand) -> Self {
        BeatRequest::Command { command, reply: None }
    }
}

/// Bounded command ingress capacity for the beat scheduler.
pub const BEAT_INGRESS_CAPACITY: usize = 256;

/// Error returned when a bounded [`BeatIngress`] cannot accept a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeatIngressError {
    Full,
    Closed,
}

/// Error returned when [`Kernel`](crate::Kernel) cannot submit a request to the
/// beat scheduler, distinguishing an unwired scheduler from backpressure or shutdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BeatSendError {
    #[error("no beat scheduler is active")]
    NotWired,
    #[error("beat scheduler ingress queue is full")]
    Full,
    #[error("beat scheduler ingress channel is closed")]
    Closed,
}

impl From<BeatIngressError> for BeatSendError {
    fn from(err: BeatIngressError) -> Self {
        match err {
            BeatIngressError::Full => BeatSendError::Full,
            BeatIngressError::Closed => BeatSendError::Closed,
        }
    }
}

/// Bounded [`BeatRequest`] ingress carrying an explicit backpressure counter.
#[derive(Clone)]
pub struct BeatIngress {
    tx: tokio::sync::mpsc::Sender<BeatRequest>,
    backpressure_drops: Arc<std::sync::atomic::AtomicU64>,
}

impl BeatIngress {
    pub fn with_capacity(capacity: usize) -> (Self, tokio::sync::mpsc::Receiver<BeatRequest>) {
        let (tx, rx) = tokio::sync::mpsc::channel(capacity.max(1));
        (
            Self {
                tx,
                backpressure_drops: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            },
            rx,
        )
    }

    pub fn try_send(&self, req: BeatRequest) -> Result<(), BeatIngressError> {
        let request = req.kind_name();
        match self.tx.try_send(req) {
            Ok(()) => Ok(()),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                self.backpressure_drops.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::warn!(
                    request,
                    drops = self.backpressure_drops(),
                    "beat ingress queue full; dropping BeatRequest"
                );
                Err(BeatIngressError::Full)
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                tracing::warn!(request, "beat ingress channel closed; dropping BeatRequest");
                Err(BeatIngressError::Closed)
            }
        }
    }

    pub fn backpressure_drops(&self) -> u64 {
        self.backpressure_drops.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Shared track timeline. Hold the lock only for bounded sync work; never await while held.
pub type SharedTimeline = Arc<Mutex<Timeline>>;

const ABC_MIME: &str = "text/vnd.abc";

/// Validate ABC bytes using [`ParseMode::Strict`] (the default Generous mode
/// fabricates tunes from arbitrary bytes).
fn validate_abc(bytes: &[u8]) -> Result<Vec<kaijutsu_abc::Tune>, String> {
    let abc = std::str::from_utf8(bytes).map_err(|e| format!("ABC is not UTF-8: {e}"))?;
    let parsed = kaijutsu_abc::parse_with_mode(abc, ParseMode::Strict);
    if parsed.has_errors() {
        let first = parsed
            .errors()
            .next()
            .map(|f| f.message.clone())
            .unwrap_or_else(|| "unknown parse error".into());
        return Err(format!("ABC parse error: {first}"));
    }
    if parsed.value.is_empty() {
        return Err("ABC contained no tune".into());
    }
    Ok(parsed.value)
}

pub fn register_resolvers(timeline: &mut Timeline, cas: Arc<FileStore>) {
    timeline.register_resolver(Box::new(CasCommitResolver::new(cas)));
}

/// Validate and schedule a clip cell on `track` (`Fallback::Skip` so missed
/// one-shots don't repeat), then publish a prepare cue so sinks warm their CAS cache.
/// `at: None` defaults to `playhead + 1` computed under the timeline lock.
pub fn schedule_clip_cell(
    kernel: &Kernel,
    clip_json: &str,
    at: Option<kaijutsu_types::Tick>,
    track: TrackId,
    played_by: PrincipalId,
) -> anyhow::Result<kaijutsu_types::Tick> {
    let clip = Clip::parse_validated(clip_json, kernel.cas().as_ref())
        .map_err(|e| anyhow::anyhow!("schedule_clip_cell: invalid clip record: {e}"))?;

    let timeline = kernel.track_timeline(&track).ok_or_else(|| {
        anyhow::anyhow!("schedule_clip_cell: track {} is not armed", track.as_str())
    })?;
    let hash = kernel.cas().store(clip_json.as_bytes(), CLIP_MIME)?;

    let start = {
        let mut g = timeline.lock();
        let start = at.unwrap_or_else(|| g.playhead() + TickDelta::new(1));
        g.schedule(Cell::deferred_on(
            Span::instant(start),
            Recipe {
                resolver: ResolverId::new(CasCommitResolver::ID),
                params: serde_json::json!({ "hash": hash.as_str(), "mime": CLIP_MIME }),
                query: ContextQuery::default(),
                fallback: Fallback::Skip,
            },
            track,
            played_by,
        ))
        .map_err(|e| anyhow::anyhow!("schedule_clip_cell: {e}"))?;
        start
    };

    publish_prepare_cue(kernel, clip.media);

    Ok(start)
}

/// Publish a `PREPARE_MIME` cue at commit time so sinks warm `media` before
/// the cell crosses the write barrier. Uses `ContextId::nil()` because this
/// crate doesn't hold the track→score-context map (sinks ignore `context_id`).
fn publish_prepare_cue(kernel: &Kernel, media: ContentHash) {
    let epoch_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    kernel.block_flows().publish(BlockFlow::RenderCue {
        context_id: ContextId::nil(),
        cue: RenderCue {
            mime: PREPARE_MIME.to_string(),
            payload: CuePayload::Cas(media),
            lead: Duration::ZERO,
            epoch_ns,
            onset_beat: None,
        },
    });
}

/// Fast, deterministic projection run off the timeline lock during materialization.
pub trait Deriver: Send + Sync {
    fn source_mime(&self) -> &'static str;
    /// `beat` is the track's beat period, one quarter note.
    fn derive(&self, bytes: &[u8], beat: Duration) -> anyhow::Result<Vec<(Vec<u8>, String)>>;
}

/// Mime-keyed derivation registry run off the timeline lock during materialization.
pub struct DeriverRegistry {
    by_mime: HashMap<&'static str, Box<dyn Deriver>>,
}

impl DeriverRegistry {
    pub fn production() -> Self {
        let mut by_mime: HashMap<&'static str, Box<dyn Deriver>> = HashMap::new();
        let d = AbcToMidiDeriver;
        by_mime.insert(d.source_mime(), Box::new(d));
        Self { by_mime }
    }

    pub fn empty() -> Self {
        Self {
            by_mime: HashMap::new(),
        }
    }

    pub fn get(&self, mime: &str) -> Option<&dyn Deriver> {
        self.by_mime.get(mime).map(|b| b.as_ref())
    }
}

struct AbcToMidiDeriver;

impl Deriver for AbcToMidiDeriver {
    fn source_mime(&self) -> &'static str {
        ABC_MIME
    }

    fn derive(&self, bytes: &[u8], beat: Duration) -> anyhow::Result<Vec<(Vec<u8>, String)>> {
        let abc = std::str::from_utf8(bytes)
            .map_err(|e| anyhow::anyhow!("abc→midi derive: committed ABC is not UTF-8: {e}"))?;
        let at_tempo = kaijutsu_abc::with_default_tempo(abc, beat);
        let tunes = validate_abc(at_tempo.as_bytes()).map_err(|e| {
            anyhow::anyhow!("abc→midi derive: committed ABC failed to re-parse: {e}")
        })?;
        let tune = tunes
            .first()
            .ok_or_else(|| anyhow::anyhow!("abc→midi derive: validated ABC had no tune"))?;
        let midi = kaijutsu_abc::to_midi(tune, &kaijutsu_abc::MidiParams::default());
        Ok(vec![(midi, "audio/midi".to_string())])
    }
}

/// Per-context materialization watermark and mid-group retry cursor.
#[derive(Debug, Default, Clone, Copy)]
pub struct MaterializeCursor {
    /// Committed cells fully materialized by this process (resets to 0 on restart).
    pub high_water: usize,
    /// Artifacts of the in-progress cell already inserted (non-zero only after a mid-group fault).
    pub artifacts_done: usize,
    /// Source block id carried across a mid-group fault so siblings parent to it
    /// even if another writer appends before retry. `Some` iff `artifacts_done >= 1`.
    pub source_block_id: Option<BlockId>,
}

/// Bounded queue depth for the off-thread beat materializer worker.
pub const MATERIALIZE_QUEUE_CAPACITY: usize = 64;

/// Bounded warm ring capacity for pre-staged `RenderCue` payloads per track.
pub const RENDER_CUE_RING_CAPACITY: usize = 64;

/// Off-thread pre-staged cue payload ready for zero-I/O emission on beat tick.
#[derive(Debug, Clone)]
pub struct PreparedRenderCue {
    /// Logical committed cell index this cue originated from.
    pub index: usize,
    pub track: TrackId,
    pub mime: String,
    /// Already tempo-normalized bytes (no `cas.retrieve` or ABC rewrite on tick).
    pub bytes: Vec<u8>,
    pub start: kaijutsu_types::Tick,
}

/// Bounded warm ring of pre-staged `RenderCue` payloads per track.
#[derive(Debug)]
pub struct RenderCueRing {
    entries: std::collections::VecDeque<PreparedRenderCue>,
    capacity: usize,
    dropped: u64,
}

impl RenderCueRing {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: std::collections::VecDeque::with_capacity(capacity.min(RENDER_CUE_RING_CAPACITY)),
            capacity: capacity.max(1),
            dropped: 0,
        }
    }

    /// Push a pre-staged cue into the ring, evicting the oldest unsent cue when
    /// at capacity. Returns `true` if an unsent cue was evicted.
    pub fn push(&mut self, cue: PreparedRenderCue) -> bool {
        let evicted = if self.entries.len() >= self.capacity {
            if let Some(old) = self.entries.pop_front() {
                self.dropped += 1;
                tracing::warn!(
                    track = old.track.as_str(),
                    index = old.index,
                    capacity = self.capacity,
                    dropped = self.dropped,
                    "render cue ring full; evicting unsent cue"
                );
                true
            } else {
                false
            }
        } else {
            false
        };
        self.entries.push_back(cue);
        evicted
    }

    pub fn drain_all(&mut self) -> Vec<PreparedRenderCue> {
        self.entries.drain(..).collect()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

/// Copy newly committed cell headers and any RAM-CAS bytes under a brief
/// `timeline.lock()`, releasing the lock immediately before any CAS I/O,
/// derivation, or `BlockStore`/`KernelDb` access runs.
pub fn snapshot_committed(
    timeline: &SharedTimeline,
    from_high_water: usize,
) -> Result<Vec<CommittedCellSnapshot>, TimelineGapError> {
    timeline.lock().snapshot_committed_since(from_high_water)
}

/// Outcome of materializing a batch of committed-cell snapshots off the lock.
#[derive(Debug, Default)]
pub struct MaterializeBatchOutcome {
    pub inserted: Vec<BlockId>,
    pub acks: Vec<MaterializeAck>,
    pub prepared_cues: Vec<PreparedRenderCue>,
    /// Committed ABC phrases `(logical_index, tick, track, abc)` in commit order
    /// for updating the track's `$HEARD` ring.
    pub heard_phrases: Vec<(usize, kaijutsu_types::Tick, TrackId, String)>,
}

/// Error from [`materialize_snapshots`], preserving any ordered acks and cues
/// produced for whole cells completed before the fault (plus a `Partial` ack
/// if the failing cell faulted mid-group).
#[derive(Debug)]
pub struct MaterializeBatchError {
    pub outcome: MaterializeBatchOutcome,
    pub error: anyhow::Error,
}

/// Materialize committed-cell snapshots into `context_id`'s block log and
/// durable CAS **without holding `timeline.lock()`**.
pub fn materialize_snapshots(
    snapshots: &[CommittedCellSnapshot],
    cas: &FileStore,
    blocks: &SharedBlockStore,
    context_id: ContextId,
    cursor: &mut MaterializeCursor,
    derivers: &DeriverRegistry,
    beat: Duration,
) -> Result<MaterializeBatchOutcome, MaterializeBatchError> {
    let mut outcome = MaterializeBatchOutcome::default();
    let mut after = blocks.last_block_id(context_id);

    for snap in snapshots {
        if snap.index < cursor.high_water {
            continue;
        }
        let cell = &snap.cell;
        let Body::Concrete(cref) = &cell.body else {
            return Err(MaterializeBatchError {
                outcome,
                error: anyhow::anyhow!(
                    "committed cell at index {} is not concrete — timeline invariant violated",
                    snap.index
                ),
            });
        };

        let src_bytes = match &snap.cas_bytes {
            Some(b) => b.clone(),
            None => match cas.retrieve(&cref.hash) {
                Ok(Some(b)) => b,
                Ok(None) => {
                    return Err(MaterializeBatchError {
                        outcome,
                        error: anyhow::anyhow!(
                            "materialize: committed cref {} has no bytes in RAM-CAS or durable CAS — \
                             corruption, refusing to materialize a dangling-hash block",
                            cref.hash.as_str()
                        ),
                    });
                }
                Err(e) => {
                    return Err(MaterializeBatchError {
                        outcome,
                        error: anyhow::anyhow!("materialize: durable CAS read: {e}"),
                    });
                }
            },
        };

        // Derive before any insert so a failure leaves no half-cell.
        let derived = match derivers.get(&cref.mime) {
            Some(d) => match d.derive(&src_bytes, beat) {
                Ok(v) => v,
                Err(e) => {
                    return Err(MaterializeBatchError {
                        outcome,
                        error: anyhow::anyhow!(
                            "materialize: deriver for mime {} failed (invariant violation — \
                             committed content must derive): {e}",
                            cref.mime
                        ),
                    });
                }
            },
            None => Vec::new(),
        };

        let stored = match cas.store(&src_bytes, &cref.mime) {
            Ok(h) => h,
            Err(e) => {
                return Err(MaterializeBatchError { outcome, error: e.into() });
            }
        };
        debug_assert_eq!(
            stored, cref.hash,
            "durable CAS hash must match the cell's ContentRef hash"
        );
        let mut artifacts: Vec<(String, ContentHash)> = Vec::with_capacity(1 + derived.len());
        artifacts.push((cref.mime.clone(), cref.hash.clone()));
        for (bytes, dmime) in derived {
            let dhash = match cas.store(&bytes, &dmime) {
                Ok(h) => h,
                Err(e) => {
                    return Err(MaterializeBatchError { outcome, error: e.into() });
                }
            };
            artifacts.push((dmime, dhash));
        }

        let mut src_id: Option<BlockId> = None;
        for (i, (amime, ahash)) in artifacts.iter().enumerate() {
            if i < cursor.artifacts_done {
                if i == 0 {
                    src_id = cursor.source_block_id;
                    debug_assert!(
                        src_id.is_some(),
                        "resume with artifacts_done>0 must carry the source block id"
                    );
                }
                continue;
            }

            let block_id = match blocks.reserve_block_id(context_id, cell.played_by) {
                Ok(id) => id,
                Err(e) => {
                    if cursor.artifacts_done > 0 {
                        outcome.acks.push(MaterializeAck::Partial {
                            index: snap.index,
                            artifacts_done: cursor.artifacts_done,
                        });
                    }
                    return Err(MaterializeBatchError { outcome, error: e.into() });
                }
            };
            debug_assert_eq!(block_id.principal_id, cell.played_by);

            let snapshot = if i == 0 {
                let mut snap_block = cell
                    .materialize(block_id, &src_bytes)
                    .expect("a concrete cell always materializes");
                snap_block.ephemeral = true;
                snap_block
            } else {
                let parent = src_id.expect("source artifact precedes its siblings");
                BlockSnapshotBuilder::new(block_id, BlockKind::Text)
                    .tick(cell.span.start)
                    .role(Role::Asset)
                    .content(ahash.as_str())
                    .content_type(ContentType::from_mime(amime))
                    .parent_id(parent)
                    .track(cell.track.clone())
                    .ephemeral(true)
                    .build()
            };

            let id = match blocks.insert_from_snapshot_as(
                context_id,
                snapshot,
                after.as_ref(),
                Some(cell.played_by),
            ) {
                Ok(id) => id,
                Err(e) => {
                    if cursor.artifacts_done > 0 {
                        outcome.acks.push(MaterializeAck::Partial {
                            index: snap.index,
                            artifacts_done: cursor.artifacts_done,
                        });
                    }
                    return Err(MaterializeBatchError { outcome, error: e.into() });
                }
            };
            if i == 0 {
                src_id = Some(id);
                // Persist before bumping artifacts_done so a sibling fault resumes with the real source.
                cursor.source_block_id = Some(id);
            }
            after = Some(id);
            outcome.inserted.push(id);
            cursor.artifacts_done = i + 1;
        }

        // Pre-stage cue bytes (tempo-normalized off-thread) for zero-I/O tick emission.
        let cue_bytes = match (cref.mime.as_str(), std::str::from_utf8(&src_bytes)) {
            (kaijutsu_audio::ABC_MIME, Ok(abc)) => {
                outcome
                    .heard_phrases
                    .push((snap.index, cell.span.start, cell.track.clone(), abc.to_string()));
                kaijutsu_abc::with_default_tempo(abc, beat).into_owned().into_bytes()
            }
            _ => src_bytes,
        };
        outcome.prepared_cues.push(PreparedRenderCue {
            index: snap.index,
            track: cell.track.clone(),
            mime: cref.mime.clone(),
            bytes: cue_bytes,
            start: cell.span.start,
        });

        cursor.artifacts_done = 0;
        cursor.source_block_id = None;
        cursor.high_water = snap.index + 1;
        outcome.acks.push(MaterializeAck::Complete { index: snap.index });
    }

    Ok(outcome)
}

/// Apply ordered [`MaterializeAck`]s under a brief `timeline.lock()`.
///
/// Prefix acks already superseded by hard-ceiling eviction or lagging recovery
/// (`TimelineGapError::AlreadyAcked`) are skipped so valid suffix acks in the
/// same batch still release their pins and advance water.
pub fn apply_materialize_acks(
    timeline: &SharedTimeline,
    acks: &[MaterializeAck],
) -> Result<usize, TimelineGapError> {
    if acks.is_empty() {
        return Ok(0);
    }
    let mut g = timeline.lock();
    let mut trimmed = 0;
    for &ack in acks {
        match g.ack_materialized(ack) {
            Ok(n) => trimmed += n,
            Err(TimelineGapError::AlreadyAcked { .. }) => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(trimmed)
}

/// Bridge newly-committed timeline cells into `context_id`'s block log using
/// snapshot-and-release: holds `timeline.lock()` only to copy headers + RAM-CAS
/// bytes and to deliver ordered acks afterwards, never during CAS I/O, derive,
/// or `BlockStore`/`KernelDb` inserts.
pub fn materialize_committed(
    timeline: &SharedTimeline,
    cas: &FileStore,
    blocks: &SharedBlockStore,
    context_id: ContextId,
    cursor: &mut MaterializeCursor,
    derivers: &DeriverRegistry,
    beat: Duration,
) -> anyhow::Result<Vec<BlockId>> {
    let snapshots = snapshot_committed(timeline, cursor.high_water)
        .map_err(|e| anyhow::anyhow!("materialize snapshot: {e}"))?;
    if snapshots.is_empty() {
        return Ok(Vec::new());
    }
    match materialize_snapshots(&snapshots, cas, blocks, context_id, cursor, derivers, beat) {
        Ok(outcome) => {
            apply_materialize_acks(timeline, &outcome.acks)
                .map_err(|e| anyhow::anyhow!("materialize ack: {e}"))?;
            Ok(outcome.inserted)
        }
        Err(batch_err) => {
            if let Err(ack_err) = apply_materialize_acks(timeline, &batch_err.outcome.acks) {
                tracing::error!("materialize: failed to apply partial/completed acks after error: {ack_err}");
            }
            Err(batch_err.error)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use kaijutsu_hyoushigi::{
        Cell, ContextHash, ContextQuery, Fallback, Recipe, Resolution, Resolver,
        ResolverCtx, ResolverId, Span, Tick, TickClock, TickDelta, Timeline,
    };
    use kaijutsu_types::ContextId;
    use parking_lot::Mutex;

    use super::{DeriverRegistry, MaterializeCursor, SharedTimeline, materialize_committed};
    use crate::block_store::{BlockStore, DocumentKind};
    use crate::flows::{BlockFlow, FlowBus, SharedBlockFlowBus};
    use crate::kernel::Kernel;

    /// B-flat Dorian two-chord vamp (16 beats) from the kaijutsu-abc fixture suite.
    const VAMP_ABC: &str = include_str!("../../../kaijutsu-abc/tests/fixtures/chameleon_vamp.abc");

    struct Fixed {
        bytes: Vec<u8>,
        mime: String,
    }
    impl Resolver for Fixed {
        fn id(&self) -> ResolverId {
            ResolverId::new("fixed")
        }
        fn estimate_cost(&self, _p: &serde_json::Value, _c: &dyn ResolverCtx) -> std::time::Duration {
            std::time::Duration::from_secs(1)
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
                Ok(Resolution::new(self.bytes.clone(), self.mime.clone()))
            })()))
        }
    }

    async fn wait_prepared(mut poll: impl FnMut() -> bool) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !poll() {
                tokio::task::yield_now().await;
            }
        }).await.expect("CAS preparation must finish");
    }

    async fn prepare_local(tl: &mut Timeline, at: Tick) {
        let prepare_at = at - TickDelta::new(1);
        wait_prepared(|| {
            tl.advance_to(prepare_at);
            tl.statuses().iter().all(|s| s.readiness != kaijutsu_hyoushigi::Readiness::Running)
        }).await;
        tl.advance_to(at);
    }

    async fn prepare_shared(tl: &SharedTimeline, at: Tick) {
        let prepare_at = at - TickDelta::new(1);
        wait_prepared(|| {
            let mut g = tl.lock();
            g.advance_to(prepare_at);
            g.statuses().iter().all(|s| s.readiness != kaijutsu_hyoushigi::Readiness::Running)
        }).await;
        tl.lock().advance_to(at);
    }

    fn timeline_with_one_committed(mime: &str, bytes: &[u8]) -> SharedTimeline {
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(1),
        });
        tl.register_resolver(Box::new(Fixed {
            bytes: bytes.to_vec(),
            mime: mime.to_string(),
        }));
        tl.schedule(Cell::deferred_on(
            Span::instant(Tick::new(10)),
            Recipe {
                resolver: ResolverId::new("fixed"),
                params: serde_json::Value::Null,
                query: ContextQuery::default(),
                fallback: Fallback::Skip,
            },
            kaijutsu_types::TrackId::solo(),
            kaijutsu_types::PrincipalId::beat(),
        ))
        .unwrap();
        tl.advance_to(Tick::new(10));
        assert_eq!(tl.committed().len(), 1, "cell should have committed");
        Arc::new(Mutex::new(tl))
    }

    async fn timeline_with_committed_abc(cas: &Arc<kaijutsu_cas::FileStore>, abc: &str) -> SharedTimeline {
        use kaijutsu_cas::ContentStore;
        let hash = cas.store(abc.as_bytes(), super::ABC_MIME).unwrap();
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        });
        super::register_resolvers(&mut tl, cas.clone());
        tl.schedule(Cell::deferred_on(
            Span::instant(Tick::new(10)),
            Recipe {
                resolver: ResolverId::new(super::CasCommitResolver::ID),
                params: serde_json::json!({ "hash": hash.as_str(), "mime": super::ABC_MIME }),
                query: ContextQuery::default(),
                fallback: Fallback::UseLastGood,
            },
            kaijutsu_types::TrackId::solo(),
            kaijutsu_types::PrincipalId::beat(),
        ))
        .unwrap();
        prepare_local(&mut tl, Tick::new(10)).await;
        assert_eq!(tl.committed().len(), 1, "the notation cell committed");
        Arc::new(Mutex::new(tl))
    }

    /// Common DB-less block store + a fresh durable CAS for the materializer tests.
    fn store_and_cas() -> (
        crate::block_store::SharedBlockStore,
        Arc<kaijutsu_cas::FileStore>,
        ContextId,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cas = Arc::new(kaijutsu_cas::FileStore::at_path(dir.path()));
        let blocks: crate::block_store::SharedBlockStore =
            Arc::new(BlockStore::new(kaijutsu_types::PrincipalId::new()));
        let ctx = ContextId::new();
        blocks
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        (blocks, cas, ctx, dir)
    }

    #[tokio::test]
    async fn bridge_materializes_committed_cell_into_block_and_cas() {
        let dir = tempfile::tempdir().unwrap();
        let cas = kaijutsu_cas::FileStore::at_path(dir.path());
        let bus: SharedBlockFlowBus = Arc::new(FlowBus::new(64));
        let blocks: crate::block_store::SharedBlockStore =
            Arc::new(BlockStore::with_flows(kaijutsu_types::PrincipalId::new(), bus.clone()));
        let mut sub = bus.subscribe("block.>");

        let ctx = ContextId::new();
        blocks.create_document(ctx, DocumentKind::Conversation, None).unwrap();

        let tl = timeline_with_one_committed("audio/midi", b"MThd-test-bytes");
        let mut cursor = MaterializeCursor::default();
        // An empty registry: this F1 pin exercises the generic single-block bridge
        // (binary cell → Asset block), independent of ABC→MIDI derivation.
        let derivers = DeriverRegistry::empty();

        let inserted =
            materialize_committed(&tl, &cas, &blocks, ctx, &mut cursor, &derivers, std::time::Duration::from_millis(500)).unwrap();
        assert_eq!(inserted.len(), 1, "one committed cell → one block");
        assert_eq!(cursor.high_water, 1, "high-water advances past the materialized cell");

        // (1) bytes are crystallized in the durable CAS under the cell's hash.
        let cref = {
            let g = tl.lock();
            match &g.committed()[0].body {
                kaijutsu_hyoushigi::Body::Concrete(c) => c.clone(),
                _ => panic!("committed cell must be concrete"),
            }
        };
        use kaijutsu_cas::ContentStore;
        assert_eq!(
            cas.retrieve(&cref.hash).unwrap().as_deref(),
            Some(b"MThd-test-bytes".as_slice()),
            "durable CAS holds the cell bytes"
        );

        // (2) the block is in the log, carrying its beat tick, content = CAS hash,
        // and its LANE (track). The shim cell plays under beat() on the solo() lane,
        // so track=Some(solo()) and the author is beat() — the lane is NOT the author.
        let snaps = blocks.block_snapshots(ctx).unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].tick, Some(Tick::new(10)), "block carries the beat coordinate");
        assert_eq!(snaps[0].content, cref.hash.as_str(), "binary content points at CAS by hash");
        assert_eq!(
            snaps[0].track,
            Some(kaijutsu_types::TrackId::solo()),
            "the materialized block carries its lane"
        );
        assert_eq!(snaps[0].id.principal_id, kaijutsu_types::PrincipalId::beat());

        // (3) a BlockFlow::Inserted was emitted (it syncs).
        let msg = sub.try_recv().expect("an Inserted event should have been emitted");
        assert!(matches!(msg.payload, BlockFlow::Inserted { .. }));

        // Idempotent: nothing new on a second pass.
        let again =
            materialize_committed(&tl, &cas, &blocks, ctx, &mut cursor, &derivers, std::time::Duration::from_millis(500)).unwrap();
        assert!(again.is_empty(), "no new committed cells → no new blocks");
        assert_eq!(blocks.block_snapshots(ctx).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn materialize_after_reload_mints_fresh_seq_no_duplicate() {
        use kaijutsu_types::{PrincipalId, now_millis};

        use crate::block_store::{DbHandle, SharedBlockStore};
        use crate::kernel_db::{DocumentRow, KernelDb};

        let dir = tempfile::tempdir().unwrap();
        let cas = kaijutsu_cas::FileStore::at_path(dir.path());

        // A DB-backed store so the materialized block survives drop+reload.
        let db_path = dir.path().join("t9.db");
        let db: DbHandle = Arc::new(Mutex::new(KernelDb::open(&db_path).expect("open DB")));
        let creator = PrincipalId::system();
        let ws_id = {
            let g = db.lock();
            g.get_or_create_default_workspace(creator).expect("workspace")
        };

        let ctx = ContextId::new();
        {
            let g = db.lock();
            g.insert_document(&DocumentRow {
                document_id: ctx,
                workspace_id: ws_id,
                doc_kind: DocumentKind::Conversation,
                language: None,
                path: None,
                created_at: now_millis() as i64,
                created_by: creator,
            })
            .unwrap();
        }

        let blocks: SharedBlockStore = Arc::new(BlockStore::with_db(db.clone(), ws_id, creator));
        blocks
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        // First materialization (pre-restart). The shim Cell plays under beat().
        let tl1 = timeline_with_one_committed("audio/midi", b"MThd-pre-restart");
        let mut cursor = MaterializeCursor::default();
        let derivers = DeriverRegistry::empty();
        let inserted =
            materialize_committed(&tl1, &cas, &blocks, ctx, &mut cursor, &derivers, std::time::Duration::from_millis(500)).unwrap();
        assert_eq!(inserted.len(), 1);
        let pre_seq = inserted[0].seq;
        assert_eq!(inserted[0].principal_id, PrincipalId::beat(), "shim cell plays under beat()");

        // Drop the store; reload through the REAL restore path. The fresh store's
        // seq_lanes must be seeded from the loaded log so beat()'s lane = pre+1.
        drop(blocks);
        let blocks2: SharedBlockStore = Arc::new(BlockStore::with_db(db.clone(), ws_id, creator));
        blocks2.load_from_db().expect("load_from_db");
        assert_eq!(
            blocks2.block_snapshots(ctx).unwrap().len(),
            1,
            "the pre-restart block survives reload"
        );

        // The re-arm shape: a brand-new committed timeline, cursor back to 0.
        let tl2 = timeline_with_one_committed("audio/midi", b"MThd-post-restart");
        let mut cursor2 = MaterializeCursor::default();

        // THE hazard pin: must be Ok (NOT DuplicateBlock swallowed at beat.rs:234).
        let inserted2 = materialize_committed(&tl2, &cas, &blocks2, ctx, &mut cursor2, &derivers, std::time::Duration::from_millis(500))
            .expect("post-restart materialization must not DuplicateBlock");
        assert_eq!(inserted2.len(), 1, "post-restart cell → one fresh block");
        assert_eq!(
            inserted2[0].seq,
            pre_seq + 1,
            "fresh seq must be old max + 1 (seeded from the loaded log), not a re-mint of seq {pre_seq}",
        );
        assert_eq!(
            inserted2[0].principal_id,
            PrincipalId::beat(),
            "fresh block stays in the player's (beat()) lane"
        );

        // Both blocks coexist — no collision, no overwrite.
        assert_eq!(
            blocks2.block_snapshots(ctx).unwrap().len(),
            2,
            "the reloaded block and the fresh one coexist"
        );
    }

    #[tokio::test]
    async fn cas_commit_rejects_malformed_hash() {
        use kaijutsu_cas::FileStore;
        let dir = tempfile::tempdir().unwrap();
        let cas = Arc::new(FileStore::at_path(dir.path()));

        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        });
        super::register_resolvers(&mut tl, cas);

        tl.schedule(Cell::deferred_on(
            Span::instant(Tick::new(1)),
            Recipe {
                resolver: ResolverId::new(super::CasCommitResolver::ID),
                params: serde_json::json!({ "hash": "not-a-hash", "mime": super::ABC_MIME }),
                query: ContextQuery::default(),
                fallback: Fallback::Skip,
            },
            kaijutsu_types::TrackId::solo(),
            kaijutsu_types::PrincipalId::beat(),
        ))
        .unwrap();
        prepare_local(&mut tl, Tick::new(1)).await;

        assert!(tl.committed().is_empty(), "a bad hash must not commit content");
    }

    #[tokio::test]
    async fn score_cell_commits_abc_and_derives_midi_sibling() {
        use kaijutsu_cas::ContentStore;
        let (blocks, cas, ctx, _dir) = store_and_cas();

        let tl = timeline_with_committed_abc(&cas, VAMP_ABC).await;
        let mut cursor = MaterializeCursor::default();
        let derivers = DeriverRegistry::production();

        let t22 = std::time::Instant::now();
        let inserted =
            materialize_committed(&tl, &cas, &blocks, ctx, &mut cursor, &derivers, std::time::Duration::from_millis(500)).unwrap();
        let t22_elapsed = t22.elapsed();
        println!(
            "T22 derive+insert per cell (ABC parse + to_midi + CAS + 2 inserts): {:?} \
             (budget ≲1 ms)",
            t22_elapsed
        );
        assert_eq!(inserted.len(), 2, "ABC source + one derived MIDI sibling");
        assert_eq!(cursor.high_water, 1, "one committed cell crossed");

        let snaps = blocks.block_snapshots(ctx).unwrap();
        assert_eq!(snaps.len(), 2);

        let src = &snaps[0];
        assert_eq!(src.role, kaijutsu_types::Role::Model, "ABC inlines as a model staff");
        assert_eq!(src.content, VAMP_ABC, "the committed body IS the ABC text");
        assert_eq!(src.content_type, kaijutsu_types::ContentType::Abc);
        assert!(src.ephemeral, "the score block is ephemeral (hydration-silent)");
        assert_eq!(src.tick, Some(Tick::new(10)), "ABC carries the beat coordinate");

        let sib = &snaps[1];
        assert_eq!(sib.role, kaijutsu_types::Role::Asset, "MIDI is an asset");
        assert_eq!(sib.content.len(), 32, "content is the 32-hex CAS hash");
        assert_eq!(
            sib.parent_id,
            Some(src.id),
            "the MIDI sibling parents to its ABC source (one-hop provenance)"
        );
        assert_eq!(sib.tick, Some(Tick::new(10)), "same beat coordinate as the ABC");
        assert!(sib.ephemeral, "the MIDI sibling is ephemeral too");
        assert_eq!(sib.track, src.track, "same lane");

        let hash = kaijutsu_cas::ContentHash::from_str_checked(&sib.content).unwrap();
        let midi = cas.retrieve(&hash).unwrap().expect("MIDI bytes in CAS");
        assert!(midi.starts_with(b"MThd"), "derived MIDI is a valid SMF");

        // Idempotent: a second pass inserts nothing (siblings included).
        let again =
            materialize_committed(&tl, &cas, &blocks, ctx, &mut cursor, &derivers, std::time::Duration::from_millis(500)).unwrap();
        assert!(again.is_empty(), "second pass is a no-op");
        assert_eq!(blocks.block_snapshots(ctx).unwrap().len(), 2);
    }

    #[test]
    fn durable_only_score_materializes_its_text_and_midi() {
        use kaijutsu_cas::ContentStore;
        let (blocks, cas, ctx, _dir) = store_and_cas();
        let hash = cas.store(VAMP_ABC.as_bytes(), super::ABC_MIME).unwrap();
        let mut timeline = Timeline::new(TickClock::default());
        timeline.push_committed_for_test(Cell::concrete_on(
            Span::instant(Tick::new(10)),
            super::ContentRef::new(hash.clone(), super::ABC_MIME),
            kaijutsu_types::TrackId::solo(),
            kaijutsu_types::PrincipalId::beat(),
        ));
        assert!(timeline.content_bytes(&hash).is_none());
        let tl = Arc::new(Mutex::new(timeline));
        let mut cursor = MaterializeCursor::default();
        materialize_committed(&tl, &cas, &blocks, ctx, &mut cursor, &DeriverRegistry::production(), std::time::Duration::from_millis(500)).unwrap();

        let snaps = blocks.block_snapshots(ctx).unwrap();
        assert_eq!(snaps.len(), 2);
        assert_eq!(snaps[0].content, VAMP_ABC);
        assert_eq!(snaps[0].content_type, kaijutsu_types::ContentType::Abc);
        assert_eq!(snaps[1].parent_id, Some(snaps[0].id));
        let midi_hash = kaijutsu_cas::ContentHash::from_str_checked(&snaps[1].content).unwrap();
        assert!(cas.retrieve(&midi_hash).unwrap().unwrap().starts_with(b"MThd"));
    }

    #[tokio::test]
    async fn resume_parents_sibling_to_real_source_not_log_tail() {
        use kaijutsu_types::{BlockKind, ContentType, PrincipalId, Role, Status};

        let (blocks, cas, ctx, _dir) = store_and_cas();
        let tl = timeline_with_committed_abc(&cas, VAMP_ABC).await;
        let mut cursor = MaterializeCursor::default();
        let derivers = DeriverRegistry::production();

        // Fault the sibling insert (artifact list is [source, MIDI]; the MIDI is
        // insert #2) so the source lands and the cell faults mid-group — the REAL
        // boundary, same seam as T13.
        blocks.arm_insert_fault(2);
        let r1 = materialize_committed(&tl, &cas, &blocks, ctx, &mut cursor, &derivers, std::time::Duration::from_millis(500));
        assert!(r1.is_err(), "the injected sibling fault surfaces as Err");
        assert_eq!(cursor.artifacts_done, 1, "the source landed; resume at the sibling");
        let source_id = blocks.block_snapshots(ctx).unwrap()[0].id;
        assert_eq!(
            cursor.source_block_id,
            Some(source_id),
            "the faulting beat carried the source id forward on the cursor"
        );

        // A foreign writer (async model output, a failure/poison Error block, …)
        // appends between beats — the source is NO LONGER the log tail.
        let foreign = blocks
            .insert_block_as(
                ctx,
                None,
                Some(&source_id),
                Role::Model,
                BlockKind::Text,
                "an interleaved chat/tool/error block",
                Status::Done,
                ContentType::Plain,
                Some(PrincipalId::system()),
            )
            .unwrap();
        assert_ne!(foreign, source_id);
        assert_eq!(
            blocks.last_block_id(ctx),
            Some(foreign),
            "the log tail is now the foreign block, not the source"
        );

        // The retry beat resumes the SAME cell at the MIDI sibling (fault spent).
        let inserted =
            materialize_committed(&tl, &cas, &blocks, ctx, &mut cursor, &derivers, std::time::Duration::from_millis(500)).unwrap();
        assert_eq!(inserted.len(), 1, "resume inserts exactly the missing MIDI sibling");

        let sib = blocks.get_block_snapshot(ctx, &inserted[0]).unwrap().unwrap();
        assert_eq!(
            sib.parent_id,
            Some(source_id),
            "the resumed MIDI sibling parents its REAL ABC source, not the log tail"
        );
        assert_ne!(
            sib.parent_id,
            Some(foreign),
            "and emphatically NOT the foreign block that became the tail"
        );
    }

    /// Commit the VAMP ABC at a chosen tick via the real `cas_commit` resolver,
    /// returning a timeline with exactly that one notation cell committed. The
    /// tick parameter lets a second (post-restart) phrase land after the first.
    async fn timeline_with_committed_abc_at(
        cas: &Arc<kaijutsu_cas::FileStore>,
        abc: &str,
        tick: i64,
    ) -> SharedTimeline {
        use kaijutsu_cas::ContentStore;
        let hash = cas.store(abc.as_bytes(), super::ABC_MIME).unwrap();
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        });
        super::register_resolvers(&mut tl, cas.clone());
        tl.schedule(Cell::deferred_on(
            Span::instant(Tick::new(tick)),
            Recipe {
                resolver: ResolverId::new(super::CasCommitResolver::ID),
                params: serde_json::json!({ "hash": hash.as_str(), "mime": super::ABC_MIME }),
                query: ContextQuery::default(),
                fallback: Fallback::UseLastGood,
            },
            kaijutsu_types::TrackId::solo(),
            kaijutsu_types::PrincipalId::beat(),
        ))
        .unwrap();
        prepare_local(&mut tl, Tick::new(tick)).await;
        assert_eq!(tl.committed().len(), 1, "the notation cell committed");
        Arc::new(Mutex::new(tl))
    }

    #[tokio::test]
    async fn materialize_after_restart_does_not_collide() {
        use kaijutsu_types::{PrincipalId, now_millis};

        use crate::block_store::{DbHandle, SharedBlockStore};
        use crate::kernel_db::{DocumentRow, KernelDb};

        let dir = tempfile::tempdir().unwrap();
        let cas = Arc::new(kaijutsu_cas::FileStore::at_path(dir.path()));

        // A DB-backed store so the materialized pair survives drop+reload.
        let db_path = dir.path().join("t20.db");
        let db: DbHandle = Arc::new(Mutex::new(KernelDb::open(&db_path).expect("open DB")));
        let creator = PrincipalId::system();
        let ws_id = {
            let g = db.lock();
            g.get_or_create_default_workspace(creator).expect("workspace")
        };
        let ctx = ContextId::new();
        {
            let g = db.lock();
            g.insert_document(&DocumentRow {
                document_id: ctx,
                workspace_id: ws_id,
                doc_kind: DocumentKind::Conversation,
                language: None,
                path: None,
                created_at: now_millis() as i64,
                created_by: creator,
            })
            .unwrap();
        }

        let blocks: SharedBlockStore = Arc::new(BlockStore::with_db(db.clone(), ws_id, creator));
        blocks.create_document(ctx, DocumentKind::Conversation, None).unwrap();

        let derivers = DeriverRegistry::production();

        // Pre-restart: a phrase at tick 10 materializes the ABC+MIDI pair.
        let tl1 = timeline_with_committed_abc_at(&cas, VAMP_ABC, 10).await;
        let mut cursor1 = MaterializeCursor::default();
        let pre = materialize_committed(&tl1, &cas, &blocks, ctx, &mut cursor1, &derivers, std::time::Duration::from_millis(500)).unwrap();
        assert_eq!(pre.len(), 2, "pre-restart phrase → ABC source + MIDI sibling");
        let pre_max_seq = pre.iter().map(|id| id.seq).max().unwrap();

        // Drop the store; reload through the REAL restore path. The Timeline and
        // cursor evaporate; only the block log + CAS persist. seq_lanes must be
        // re-seeded from the loaded log so the beat() lane resumes past pre_max_seq.
        drop(blocks);
        let blocks2: SharedBlockStore = Arc::new(BlockStore::with_db(db.clone(), ws_id, creator));
        blocks2.load_from_db().expect("load_from_db");
        let reloaded = blocks2.block_snapshots(ctx).unwrap();
        assert_eq!(reloaded.len(), 2, "the pre-restart pair survives reload");

        // The re-arm shape: a brand-new committed timeline at a LATER tick, cursor
        // back to 0 (it counts this-process materialization only).
        let tl2 = timeline_with_committed_abc_at(&cas, VAMP_ABC, 26).await;
        let mut cursor2 = MaterializeCursor::default();
        let post = materialize_committed(&tl2, &cas, &blocks2, ctx, &mut cursor2, &derivers, std::time::Duration::from_millis(500))
            .expect("post-restart materialization must not DuplicateBlock");
        assert_eq!(post.len(), 2, "post-restart phrase → its own ABC+MIDI pair");

        // Both new blocks mint PAST every persisted seq — no re-mint, no collision.
        for id in &post {
            assert!(
                id.seq > pre_max_seq,
                "post-restart block seq {} must exceed the persisted max seq {} \
                 (re-minting is the DuplicateBlock collision)",
                id.seq,
                pre_max_seq,
            );
        }

        // Four blocks coexist and the post-restart pair sorts AFTER the reloaded
        // pair: the later phrase appends, never interleaves mid-document.
        let final_snaps = blocks2.block_snapshots(ctx).unwrap();
        assert_eq!(final_snaps.len(), 4, "two pairs coexist after restart");
        let post_set: std::collections::HashSet<_> = post.iter().copied().collect();
        let tail_two: Vec<_> = final_snaps.iter().rev().take(2).map(|s| s.id).collect();
        for id in &tail_two {
            assert!(
                post_set.contains(id),
                "the two trailing blocks must be the post-restart pair (later phrase sorts last)"
            );
        }
    }

    #[tokio::test]
    async fn fallback_committed_abc_also_derives_midi() {
        let (blocks, cas, ctx, _dir) = store_and_cas();

        // A resolver that commits the VAMP ABC but whose BASIS reads ambient "beat" —
        // a change to ambient between speculate and commit drives a squash. With no
        // respeculation budget the squash fires the `UseLastGood` fallback: a concrete
        // copy of the last good ABC on this lane, at the new tick. Resolver errors
        // also use the declared fallback, after recording their failure separately.
        struct AbcBeat;
        impl Resolver for AbcBeat {
            fn id(&self) -> ResolverId {
                ResolverId::new("abc_beat")
            }
            fn estimate_cost(&self, _p: &serde_json::Value, _c: &dyn ResolverCtx) -> std::time::Duration {
                std::time::Duration::from_secs(3) // est 3 ticks > budget → no re-spec
            }
            fn compute_basis(&self, _p: &serde_json::Value, c: &dyn ResolverCtx) -> ContextHash {
                ContextHash::of(&c.ambient("beat").unwrap_or_default())
            }
            fn resolve(
                &self,
                _p: &serde_json::Value,
                _c: &dyn ResolverCtx,
            ) -> kaijutsu_hyoushigi::ResolveFuture {
                Box::pin(std::future::ready((|| {
                    Ok(Resolution::new(VAMP_ABC.as_bytes().to_vec(), super::ABC_MIME.to_string()))
                })()))
            }
        }

        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(1),
        });
        tl.register_resolver(Box::new(AbcBeat));
        tl.set_ambient("beat", *b"A");

        // Good phrase at tick 10 (commits the VAMP ABC under the solo lane).
        tl.schedule(Cell::deferred_on(
            Span::instant(Tick::new(10)),
            Recipe {
                resolver: ResolverId::new("abc_beat"),
                params: serde_json::Value::Null,
                query: ContextQuery::default(),
                fallback: Fallback::UseLastGood,
            },
            kaijutsu_types::TrackId::solo(),
            kaijutsu_types::PrincipalId::beat(),
        ))
        .unwrap();
        tl.advance_to(Tick::new(10));
        assert_eq!(tl.committed().len(), 1, "good phrase committed");

        // Next phrase at tick 20: speculate against "A", diverge ambient → squash with
        // no budget → UseLastGood fires a concrete copy of the good ABC at tick 20.
        tl.schedule(Cell::deferred_on(
            Span::instant(Tick::new(20)),
            Recipe {
                resolver: ResolverId::new("abc_beat"),
                params: serde_json::Value::Null,
                query: ContextQuery::default(),
                fallback: Fallback::UseLastGood,
            },
            kaijutsu_types::TrackId::solo(),
            kaijutsu_types::PrincipalId::beat(),
        ))
        .unwrap();
        tl.advance_to(Tick::new(14)); // speculate against "A"
        tl.set_ambient("beat", *b"B"); // diverge before commit
        tl.advance_to(Tick::new(20)); // squash → UseLastGood fallback
        assert_eq!(tl.squashes().len(), 1, "the missed phrase squashed");
        assert_eq!(tl.committed().len(), 2, "the fallback pushed a concrete repeat of the good ABC");

        let tl = Arc::new(Mutex::new(tl));
        let mut cursor = MaterializeCursor::default();
        let derivers = DeriverRegistry::production();
        let inserted =
            materialize_committed(&tl, &cas, &blocks, ctx, &mut cursor, &derivers, std::time::Duration::from_millis(500)).unwrap();
        // Two cells × (ABC + MIDI) = 4 blocks.
        assert_eq!(inserted.len(), 4, "both phrases materialize ABC + MIDI");

        let snaps = blocks.block_snapshots(ctx).unwrap();
        assert_eq!(snaps.len(), 4);
        let midis: Vec<_> = snaps
            .iter()
            .filter(|s| s.role == kaijutsu_types::Role::Asset)
            .collect();
        assert_eq!(midis.len(), 2, "the original and the fallback each got a MIDI sibling");
        assert_eq!(
            midis[0].content, midis[1].content,
            "same ABC → same MIDI bytes → same CAS hash (the fallback is the SAME phrase)"
        );
        assert_ne!(
            midis[0].id, midis[1].id,
            "but distinct BlockIds at distinct ticks — a fresh repeat the sink can fire"
        );
        let ticks: Vec<_> = midis.iter().map(|s| s.tick).collect();
        assert!(
            ticks.contains(&Some(Tick::new(10))) && ticks.contains(&Some(Tick::new(20))),
            "the fallback MIDI lands at the new tick (20), not just the original (10)"
        );
    }

    #[tokio::test]
    async fn derivation_failure_materializes_nothing_and_bails() {
        let (blocks, cas, ctx, _dir) = store_and_cas();

        // A Fixed resolver commits raw garbage UNDER the ABC mime, bypassing the
        // cas_commit validator — the only way to reach a committed-but-unparseable
        // ABC cell (which §5c calls corruption, not weather).
        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(1),
        });
        tl.register_resolver(Box::new(Fixed {
            bytes: b"this is not abc {{{ ][".to_vec(),
            mime: super::ABC_MIME.to_string(),
        }));
        tl.schedule(Cell::deferred_on(
            Span::instant(Tick::new(10)),
            Recipe {
                resolver: ResolverId::new("fixed"),
                params: serde_json::Value::Null,
                query: ContextQuery::default(),
                fallback: Fallback::Skip,
            },
            kaijutsu_types::TrackId::solo(),
            kaijutsu_types::PrincipalId::beat(),
        ))
        .unwrap();
        tl.advance_to(Tick::new(10));
        let tl = Arc::new(Mutex::new(tl));

        let mut cursor = MaterializeCursor::default();
        let derivers = DeriverRegistry::production();
        let r1 = materialize_committed(&tl, &cas, &blocks, ctx, &mut cursor, &derivers, std::time::Duration::from_millis(500));
        assert!(r1.is_err(), "unparseable committed ABC must bail at derive");
        assert_eq!(cursor.high_water, 0, "high_water unchanged — no half-cell");
        assert_eq!(
            blocks.block_snapshots(ctx).unwrap().len(),
            0,
            "zero blocks: a derive failure inserts nothing"
        );

        // Retry errs again (a loud head-of-line wedge, never a silent skip).
        let r2 = materialize_committed(&tl, &cas, &blocks, ctx, &mut cursor, &derivers, std::time::Duration::from_millis(500));
        assert!(r2.is_err(), "the wedge persists across beats");
        assert_eq!(blocks.block_snapshots(ctx).unwrap().len(), 0);
    }

    #[tokio::test]
    async fn materialize_bails_on_missing_bytes() {
        let (blocks, cas, ctx, _dir) = store_and_cas();

        // Commit a cell via Fixed (bytes land in the producer's RAM-CAS), then clone
        // the concrete cell into a SECOND timeline with an empty RAM-CAS and never
        // store it durably — bytes are absent from both, so materialize must BAIL.
        // The mime is unregistered so the bail can ONLY come from the missing-bytes
        // branch (no deriver to mask it).
        let mut producer = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(1),
        });
        producer.register_resolver(Box::new(Fixed {
            bytes: b"some-automation-bytes".to_vec(),
            mime: "application/x-test-absent".to_string(),
        }));
        producer
            .schedule(Cell::deferred_on(
                Span::instant(Tick::new(10)),
                Recipe {
                    resolver: ResolverId::new("fixed"),
                    params: serde_json::Value::Null,
                    query: ContextQuery::default(),
                    fallback: Fallback::Skip,
                },
                kaijutsu_types::TrackId::solo(),
                kaijutsu_types::PrincipalId::beat(),
            ))
            .unwrap();
        producer.advance_to(Tick::new(10));
        let committed_cell = producer.committed()[0].clone();

        let mut empty = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 2.0,
            commit_margin: TickDelta::new(1),
        });
        empty.push_committed_for_test(committed_cell);
        let tl = Arc::new(Mutex::new(empty));

        let mut cursor = MaterializeCursor::default();
        let derivers = DeriverRegistry::production();
        let r = materialize_committed(&tl, &cas, &blocks, ctx, &mut cursor, &derivers, std::time::Duration::from_millis(500));
        assert!(r.is_err(), "missing bytes must bail loudly, never a dangling-hash block");
        assert_eq!(blocks.block_snapshots(ctx).unwrap().len(), 0, "no block inserted");
        assert_eq!(cursor.high_water, 0);
    }

    #[tokio::test]
    async fn automation_mime_materializes_without_sibling() {
        let (blocks, cas, ctx, _dir) = store_and_cas();

        use kaijutsu_cas::ContentStore;
        let knob = br#"{"knob":"cutoff","value":0.5}"#;
        let hash = cas.store(knob, "application/vnd.kaijutsu.knob+json").unwrap();

        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        });
        super::register_resolvers(&mut tl, cas.clone());
        tl.schedule(Cell::deferred_on(
            Span::instant(Tick::new(10)),
            Recipe {
                resolver: ResolverId::new(super::CasCommitResolver::ID),
                params: serde_json::json!({
                    "hash": hash.as_str(),
                    "mime": "application/vnd.kaijutsu.knob+json",
                }),
                query: ContextQuery::default(),
                fallback: Fallback::Skip,
            },
            kaijutsu_types::TrackId::solo(),
            kaijutsu_types::PrincipalId::beat(),
        ))
        .unwrap();
        prepare_local(&mut tl, Tick::new(10)).await;
        let tl = Arc::new(Mutex::new(tl));

        let mut cursor = MaterializeCursor::default();
        let derivers = DeriverRegistry::production();
        let inserted =
            materialize_committed(&tl, &cas, &blocks, ctx, &mut cursor, &derivers, std::time::Duration::from_millis(500)).unwrap();
        assert_eq!(inserted.len(), 1, "unregistered mime → exactly one block, no sibling");
        assert_eq!(blocks.block_snapshots(ctx).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn committed_log_never_contains_midi() {
        let (blocks, cas, ctx, _dir) = store_and_cas();
        let tl = timeline_with_committed_abc(&cas, VAMP_ABC).await;
        let mut cursor = MaterializeCursor::default();
        let derivers = DeriverRegistry::production();
        materialize_committed(&tl, &cas, &blocks, ctx, &mut cursor, &derivers, std::time::Duration::from_millis(500)).unwrap();

        let g = tl.lock();
        for cell in g.committed() {
            if let kaijutsu_hyoushigi::Body::Concrete(c) = &cell.body {
                assert_ne!(
                    c.mime, "audio/midi",
                    "no MIDI cref may ever enter the committed log (pool purity)"
                );
                assert_eq!(c.mime, super::ABC_MIME, "committed bodies are notation only");
            }
        }
    }

    #[tokio::test]
    async fn partial_insert_resumes_per_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Arc::new(kaijutsu_cas::FileStore::at_path(dir.path()));

        let blocks: crate::block_store::SharedBlockStore =
            Arc::new(BlockStore::new(kaijutsu_types::PrincipalId::new()));
        let ctx = ContextId::new();
        blocks
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();

        let tl = timeline_with_committed_abc(&cas, VAMP_ABC).await;
        let mut cursor = MaterializeCursor::default();
        let derivers = DeriverRegistry::production();

        // Fault the SECOND insert (artifact list is [source, sibling]; the sibling is
        // insert #2). The source lands, the sibling faults → Err.
        blocks.arm_insert_fault(2);
        let r1 = materialize_committed(&tl, &cas, &blocks, ctx, &mut cursor, &derivers, std::time::Duration::from_millis(500));
        assert!(r1.is_err(), "the injected sibling fault surfaces as Err");
        assert_eq!(cursor.artifacts_done, 1, "the source landed; resume at the sibling");
        assert_eq!(cursor.high_water, 0, "the cell has NOT fully crossed");
        assert_eq!(
            blocks.block_snapshots(ctx).unwrap().len(),
            1,
            "only the source is in the log"
        );
        let src_id = blocks.block_snapshots(ctx).unwrap()[0].id;

        // Second call: the fault is spent; only the sibling inserts (the source is NOT
        // re-inserted — its id is unchanged). No DuplicateBlock, no doubled source.
        let r2 = materialize_committed(&tl, &cas, &blocks, ctx, &mut cursor, &derivers, std::time::Duration::from_millis(500));
        assert!(r2.is_ok(), "the resume succeeds once the fault clears");
        let snaps = blocks.block_snapshots(ctx).unwrap();
        assert_eq!(snaps.len(), 2, "source + sibling, no doubled source");
        assert_eq!(snaps[0].id, src_id, "the source kept its id across the resume");
        assert_eq!(cursor.high_water, 1, "the cell fully crossed");
        assert_eq!(cursor.artifacts_done, 0, "resume point reset after the group landed");
        let sib = &snaps[1];
        assert_eq!(sib.role, kaijutsu_types::Role::Asset);
        assert_eq!(sib.parent_id, Some(src_id), "sibling still parents the original source");
    }

    /// Arming a context gives it a timeline; an un-armed context has none.
    #[tokio::test]
    async fn arm_then_lookup_returns_some_unarmed_returns_none() {
        let kernel = Kernel::new_ephemeral("test").await;
        let armed = ContextId::new();
        let bare = ContextId::new();

        assert!(kernel.timeline(armed).is_none(), "not armed yet");
        kernel.arm_timeline(armed, TickClock::default(), kaijutsu_types::Tick::ZERO);
        assert!(kernel.timeline(armed).is_some(), "armed → has a timeline");
        assert!(kernel.timeline(bare).is_none(), "a different context stays bare");
    }

    /// Re-arming never clobbers the live timeline — the same handle comes back.
    #[tokio::test]
    async fn arm_is_idempotent() {
        let kernel = Kernel::new_ephemeral("test").await;
        let ctx = ContextId::new();
        let a = kernel.arm_timeline(ctx, TickClock::default(), kaijutsu_types::Tick::ZERO);
        let b = kernel.arm_timeline(ctx, TickClock::default(), kaijutsu_types::Tick::ZERO);
        assert!(std::sync::Arc::ptr_eq(&a, &b), "re-arm returns the same timeline");
    }

    #[test]
    fn musician_default_speaks_phrases() {
        let p = super::BeatPolicy::musician_default();
        assert_eq!(p.beats_per_phrase, 32, "an 8-bar phrase in 4/4 is 32 beats");
        assert!(p.is_phrase_boundary(32), "beat 32 is a phrase boundary");
        assert!(p.is_phrase_boundary(64), "beat 64 is a phrase boundary");
        assert!(!p.is_phrase_boundary(33), "beat 33 is mid-phrase, not a boundary");

        // The wakeup cadence now lives on the Attachment, not BeatPolicy — one phrase
        // so the producer composes the next window back-to-back (gapless, GPU-friendly).
        let a = super::Attachment::musician_default();
        assert_eq!(
            a.wakeup.every, 32,
            "OODA wakeup is one phrase (32 beats) on the Attachment so phrases tile"
        );
        assert!(a.ooda_armed, "musician default: OODA armed");
    }

    /// Disarming drops the entry — the scheduler will skip a context with none.
    #[tokio::test]
    async fn disarm_removes_the_timeline() {
        let kernel = Kernel::new_ephemeral("test").await;
        let ctx = ContextId::new();
        kernel.arm_timeline(ctx, TickClock::default(), kaijutsu_types::Tick::ZERO);
        kernel.disarm_timeline(ctx);
        assert!(kernel.timeline(ctx).is_none(), "disarmed → no timeline");
    }

    // Per-track timelines

    #[tokio::test]
    async fn arm_track_then_lookup_returns_some_two_tracks_independent() {
        let kernel = Kernel::new_ephemeral("test").await;
        let bass = kaijutsu_types::TrackId::new("vbass").unwrap();
        let drums = kaijutsu_types::TrackId::new("vdrums").unwrap();

        assert!(kernel.track_timeline(&bass).is_none(), "not armed yet");
        kernel.arm_track_timeline(bass.clone(), TickClock::default(), kaijutsu_types::Tick::ZERO);
        assert!(kernel.track_timeline(&bass).is_some(), "armed → has a timeline");
        assert!(
            kernel.track_timeline(&drums).is_none(),
            "a different track is its own independent clock domain"
        );
    }

    #[tokio::test]
    async fn arm_track_is_idempotent() {
        let kernel = Kernel::new_ephemeral("test").await;
        let t = kaijutsu_types::TrackId::new("vbass").unwrap();
        let a = kernel.arm_track_timeline(t.clone(), TickClock::default(), kaijutsu_types::Tick::ZERO);
        let b = kernel.arm_track_timeline(t.clone(), TickClock::default(), kaijutsu_types::Tick::ZERO);
        assert!(std::sync::Arc::ptr_eq(&a, &b), "re-arm returns the same track timeline");
    }

    #[tokio::test]
    async fn arm_track_seeds_once_rearm_does_not_rewind() {
        let kernel = Kernel::new_ephemeral("test").await;
        let t = kaijutsu_types::TrackId::new("vbass").unwrap();
        let tl = kernel.arm_track_timeline(t.clone(), TickClock::default(), kaijutsu_types::Tick::new(40));
        assert_eq!(tl.lock().playhead(), kaijutsu_types::Tick::new(40), "seeded at creation");
        // A re-arm with a different (earlier) seed must be a no-op on the playhead.
        kernel.arm_track_timeline(t.clone(), TickClock::default(), kaijutsu_types::Tick::ZERO);
        assert_eq!(
            kernel.track_timeline(&t).unwrap().lock().playhead(),
            kaijutsu_types::Tick::new(40),
            "re-arm never re-seeds a live track playhead"
        );
    }

    #[tokio::test]
    async fn disarm_track_removes_the_timeline() {
        let kernel = Kernel::new_ephemeral("test").await;
        let t = kaijutsu_types::TrackId::new("vbass").unwrap();
        kernel.arm_track_timeline(t.clone(), TickClock::default(), kaijutsu_types::Tick::ZERO);
        kernel.disarm_track_timeline(&t);
        assert!(kernel.track_timeline(&t).is_none(), "disarmed → no track timeline");
    }

    // Clip cells

    use kaijutsu_audio::{Clip, CLIP_MIME, CLIP_VERSION};
    use kaijutsu_cas::{ContentHash, ContentStore};

    use crate::block_store::SharedBlockStore;

    /// Build a minimal, structurally-valid Shape A clip record whose `media`
    /// is already present in `cas` — the happy-path shape every clip test
    /// starts from. Returns `(json, media_hash)`.
    fn a_valid_clip_json(cas: &kaijutsu_cas::FileStore, label: &str) -> (String, ContentHash) {
        let media = cas.store(b"RIFF....WAVEfake-but-hashable", "audio/wav").unwrap();
        let clip = Clip {
            v: CLIP_VERSION,
            media: media.clone(),
            mime: "audio/wav".to_string(),
            label: label.to_string(),
            src_offset_ms: 0,
            src_len_ms: None,
            gain_db: 0.0,
            ext: serde_json::Map::new(),
        };
        (clip.to_json().expect("clip serializes"), media)
    }

    /// Happy path: a valid clip record with present media schedules under the
    /// ASAP default (`playhead + 1`) and commits at the barrier under the
    /// `CLIP_MIME` mime — an immutable prepared artifact.
    #[tokio::test]
    async fn schedule_clip_cell_commits_and_returns_tick() {
        let kernel = Kernel::new_ephemeral("test").await;
        let track = kaijutsu_types::TrackId::new("clips").unwrap();
        kernel.arm_track_timeline(track.clone(), TickClock::default(), kaijutsu_types::Tick::ZERO);

        let (json, _media) = a_valid_clip_json(kernel.cas(), "kick");

        let tick = super::schedule_clip_cell(
            &kernel,
            &json,
            None,
            track.clone(),
            kaijutsu_types::PrincipalId::new(),
        )
        .expect("a valid clip with present media schedules");
        assert_eq!(tick, Tick::new(1), "ASAP default is playhead(0) + 1");

        let tl = kernel.track_timeline(&track).expect("armed");
        prepare_shared(&tl, tick).await;
        assert_eq!(tl.lock().committed().len(), 1, "the clip cell commits at the barrier");

        let cref = {
            let g = tl.lock();
            match &g.committed()[0].body {
                kaijutsu_hyoushigi::Body::Concrete(c) => c.clone(),
                _ => panic!("committed cell must be concrete"),
            }
        };
        assert_eq!(cref.mime, CLIP_MIME, "committed body carries the clip MIME");
    }

    #[tokio::test]
    async fn schedule_clip_cell_publishes_a_prepare_cue_at_commit() {
        let kernel = Kernel::new_ephemeral("test").await;
        let track = kaijutsu_types::TrackId::new("clips").unwrap();
        kernel.arm_track_timeline(track.clone(), TickClock::default(), kaijutsu_types::Tick::ZERO);
        let (json, media) = a_valid_clip_json(kernel.cas(), "kick");

        let mut sub = kernel.block_flows().subscribe("block.render_cue");

        super::schedule_clip_cell(
            &kernel,
            &json,
            None,
            track.clone(),
            kaijutsu_types::PrincipalId::new(),
        )
        .expect("a valid clip schedules");

        // Nothing has crossed the write barrier — no beat has fired — yet the
        // prepare cue must already have landed.
        let tl = kernel.track_timeline(&track).expect("armed");
        assert_eq!(
            tl.lock().committed().len(),
            0,
            "the prepare cue must precede any crossing, not follow one"
        );

        let msg = sub.try_recv().expect(
            "BlockFlow::RenderCue (the prepare directive) should have been published at commit",
        );
        match msg.payload {
            BlockFlow::RenderCue { cue, .. } => {
                assert_eq!(
                    cue.mime,
                    kaijutsu_audio::PREPARE_MIME,
                    "commit publishes the prepare mime, never a fire cue"
                );
                assert_eq!(cue.lead, std::time::Duration::ZERO, "prepare has no fire-time lead");
                assert_ne!(cue.epoch_ns, 0, "the sender stamps its emission wallclock");
                match cue.payload {
                    kaijutsu_audio::CuePayload::Cas(hash) => {
                        assert_eq!(hash, media, "prepare cue names the clip's media hash")
                    }
                    other => panic!("expected Cas(media), got {other:?}"),
                }
            }
            other => panic!("expected RenderCue, got {other:?}"),
        }
    }

    /// An explicit `--at` tick is honored verbatim (no ASAP default applied)
    /// when it is ahead of the playhead.
    #[tokio::test]
    async fn schedule_clip_cell_honors_explicit_at_tick() {
        let kernel = Kernel::new_ephemeral("test").await;
        let track = kaijutsu_types::TrackId::new("clips").unwrap();
        kernel.arm_track_timeline(track.clone(), TickClock::default(), kaijutsu_types::Tick::ZERO);
        let (json, _media) = a_valid_clip_json(kernel.cas(), "kick");

        let tick = super::schedule_clip_cell(
            &kernel,
            &json,
            Some(Tick::new(50)),
            track.clone(),
            kaijutsu_types::PrincipalId::new(),
        )
        .expect("an explicit future tick schedules");
        assert_eq!(tick, Tick::new(50), "the explicit --at tick is used verbatim, no ASAP default");
    }

    #[tokio::test]
    async fn schedule_clip_cell_rejects_absent_media_with_zero_residue() {
        let kernel = Kernel::new_ephemeral("test").await;
        let track = kaijutsu_types::TrackId::new("clips").unwrap();
        kernel.arm_track_timeline(track.clone(), TickClock::default(), kaijutsu_types::Tick::ZERO);

        // A well-formed hash, but never stored anywhere.
        let dangling = ContentHash::from_data(b"never-stored-anywhere");
        let clip = Clip {
            v: CLIP_VERSION,
            media: dangling,
            mime: "audio/wav".to_string(),
            label: "kick".to_string(),
            src_offset_ms: 0,
            src_len_ms: None,
            gain_db: 0.0,
            ext: serde_json::Map::new(),
        };
        let json = clip.to_json().unwrap();
        let would_be_record_hash = ContentHash::from_data(json.as_bytes());

        let err = super::schedule_clip_cell(
            &kernel,
            &json,
            None,
            track.clone(),
            kaijutsu_types::PrincipalId::new(),
        );
        assert!(err.is_err(), "absent media must reject loudly at schedule time");

        assert!(
            !kernel.cas().exists(&would_be_record_hash),
            "a rejected clip leaves zero residue — the record itself is never stored"
        );
        let tl = kernel.track_timeline(&track).expect("armed");
        assert_eq!(tl.lock().future_len(), 0, "nothing scheduled either");
    }

    #[tokio::test]
    async fn schedule_clip_cell_rejects_past_tick() {
        let kernel = Kernel::new_ephemeral("test").await;
        let track = kaijutsu_types::TrackId::new("clips").unwrap();
        // Seed the playhead ahead so an --at behind it is unambiguously in the past.
        kernel.arm_track_timeline(track.clone(), TickClock::default(), kaijutsu_types::Tick::new(10));
        let (json, _media) = a_valid_clip_json(kernel.cas(), "kick");

        let err = super::schedule_clip_cell(
            &kernel,
            &json,
            Some(Tick::new(5)),
            track.clone(),
            kaijutsu_types::PrincipalId::new(),
        );
        assert!(err.is_err(), "a tick behind the playhead must reject");
        assert!(
            err.unwrap_err().to_string().contains("schedule_clip_cell"),
            "error names the function for grep-ability"
        );
    }

    #[tokio::test]
    async fn schedule_clip_cell_rejects_unarmed_track() {
        let kernel = Kernel::new_ephemeral("test").await;
        let track = kaijutsu_types::TrackId::new("never-armed").unwrap();
        let (json, _media) = a_valid_clip_json(kernel.cas(), "kick");

        let err = super::schedule_clip_cell(
            &kernel,
            &json,
            None,
            track.clone(),
            kaijutsu_types::PrincipalId::new(),
        );
        assert!(err.is_err(), "an unarmed track must reject");
        assert!(
            err.unwrap_err().to_string().contains("not armed"),
            "error explains the track isn't armed"
        );
    }

    #[tokio::test]
    async fn cas_commit_resolver_clip_mime_accepts_valid_record() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Arc::new(kaijutsu_cas::FileStore::at_path(dir.path()));
        let (json, _media) = a_valid_clip_json(&cas, "kick");
        let hash = cas.store(json.as_bytes(), CLIP_MIME).unwrap();

        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        });
        super::register_resolvers(&mut tl, cas.clone());
        tl.schedule(Cell::deferred_on(
            Span::instant(Tick::new(1)),
            Recipe {
                resolver: ResolverId::new(super::CasCommitResolver::ID),
                params: serde_json::json!({ "hash": hash.as_str(), "mime": CLIP_MIME }),
                query: ContextQuery::default(),
                fallback: Fallback::Skip,
            },
            kaijutsu_types::TrackId::solo(),
            kaijutsu_types::PrincipalId::beat(),
        ))
        .unwrap();
        prepare_local(&mut tl, Tick::new(1)).await;

        assert_eq!(
            tl.committed().len(),
            1,
            "a well-formed clip record under CLIP_MIME resolves and commits"
        );
    }

    #[tokio::test]
    async fn cas_commit_resolver_clip_mime_rejects_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let cas = Arc::new(kaijutsu_cas::FileStore::at_path(dir.path()));
        let hash = cas.store(b"not a clip record at all", CLIP_MIME).unwrap();

        let mut tl = Timeline::new(TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        });
        super::register_resolvers(&mut tl, cas.clone());
        tl.schedule(Cell::deferred_on(
            Span::instant(Tick::new(1)),
            Recipe {
                resolver: ResolverId::new(super::CasCommitResolver::ID),
                params: serde_json::json!({ "hash": hash.as_str(), "mime": CLIP_MIME }),
                query: ContextQuery::default(),
                fallback: Fallback::Skip,
            },
            kaijutsu_types::TrackId::solo(),
            kaijutsu_types::PrincipalId::beat(),
        ))
        .unwrap();
        prepare_local(&mut tl, Tick::new(1)).await;

        assert!(tl.committed().is_empty(), "garbage under CLIP_MIME must not commit");
    }

    #[tokio::test]
    async fn clip_cell_schedules_commits_and_materializes_into_score() {
        use kaijutsu_types::PrincipalId;

        let kernel = Kernel::new_ephemeral("test").await;
        let track = kaijutsu_types::TrackId::new("clips").unwrap();
        kernel.arm_track_timeline(track.clone(), TickClock::default(), kaijutsu_types::Tick::ZERO);

        let (json, _media) = a_valid_clip_json(kernel.cas(), "kick");
        let record_hash = ContentHash::from_data(json.as_bytes());
        let played_by = PrincipalId::new();

        let tick = super::schedule_clip_cell(&kernel, &json, None, track.clone(), played_by)
            .expect("a valid clip schedules");

        let tl = kernel.track_timeline(&track).expect("armed");
        prepare_shared(&tl, tick).await;
        assert_eq!(tl.lock().committed().len(), 1, "the clip cell committed at the barrier");

        // A fresh, DB-less block store + context to materialize into.
        let blocks: SharedBlockStore = Arc::new(BlockStore::new(PrincipalId::new()));
        let ctx = ContextId::new();
        blocks.create_document(ctx, DocumentKind::Conversation, None).unwrap();

        let mut cursor = MaterializeCursor::default();
        let derivers = DeriverRegistry::production(); // no clip deriver — pass-through (§9)
        let inserted =
            materialize_committed(&tl, kernel.cas().as_ref(), &blocks, ctx, &mut cursor, &derivers, std::time::Duration::from_millis(500))
                .unwrap();
        assert_eq!(inserted.len(), 1, "no deriver for CLIP_MIME → one block, no sibling");

        let snaps = blocks.block_snapshots(ctx).unwrap();
        assert_eq!(snaps.len(), 1);
        let snap = &snaps[0];
        assert_eq!(
            snap.role,
            kaijutsu_types::Role::Asset,
            "a non-text/* mime materializes as an asset"
        );
        assert_eq!(
            snap.content,
            record_hash.as_str(),
            "content is the clip record's own CAS hash (not the media hash inside it)"
        );
        assert_eq!(
            snap.content_type,
            kaijutsu_types::ContentType::Plain,
            "CLIP_MIME has no dedicated ContentType yet — the documented Plain default"
        );
        assert_eq!(snap.tick, Some(tick), "carries the beat coordinate");
        assert_eq!(snap.track, Some(track), "carries the lane");
        assert!(snap.ephemeral, "score blocks are hydration-silent");
        assert_eq!(snap.id.principal_id, played_by, "materializes under the committing principal");
    }

    /// Verifies that derivation never runs while `timeline.lock()` is held.
    #[tokio::test]
    async fn materialize_does_not_hold_timeline_lock_during_derive() {
        let (blocks, cas, ctx, _dir) = store_and_cas();
        let tl = timeline_with_committed_abc(&cas, VAMP_ABC).await;
        let saw_unlocked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = saw_unlocked.clone();
        let tl_check = tl.clone();

        struct ProbeDeriver {
            tl: SharedTimeline,
            saw_unlocked: Arc<std::sync::atomic::AtomicBool>,
        }
        impl super::Deriver for ProbeDeriver {
            fn source_mime(&self) -> &'static str {
                super::ABC_MIME
            }
            fn derive(
                &self,
                _bytes: &[u8],
                _beat: std::time::Duration,
            ) -> anyhow::Result<Vec<(Vec<u8>, String)>> {
                if let Some(_g) = self.tl.try_lock() {
                    self.saw_unlocked.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                Ok(Vec::new())
            }
        }

        let mut by_mime: std::collections::HashMap<&'static str, Box<dyn super::Deriver>> =
            std::collections::HashMap::new();
        by_mime.insert(super::ABC_MIME, Box::new(ProbeDeriver { tl: tl_check, saw_unlocked: flag }));
        let derivers = DeriverRegistry { by_mime };
        let mut cursor = MaterializeCursor::default();
        materialize_committed(
            &tl,
            &cas,
            &blocks,
            ctx,
            &mut cursor,
            &derivers,
            std::time::Duration::from_millis(500),
        )
        .unwrap();
        assert!(
            saw_unlocked.load(std::sync::atomic::Ordering::SeqCst),
            "timeline.lock() must be released before deriver.derive() runs"
        );
    }

    #[test]
    fn beat_ingress_reports_closed_and_full_distinctly() {
        let (tx, rx) = super::BeatIngress::with_capacity(1);
        let mk = || super::BeatRequest::Command {
            command: super::BeatCommand::Play(kaijutsu_types::TrackId::solo()),
            reply: None,
        };
        assert_eq!(tx.try_send(mk()), Ok(()));
        assert_eq!(tx.try_send(mk()), Err(super::BeatIngressError::Full));
        assert_eq!(tx.backpressure_drops(), 1);
        drop(rx);
        assert_eq!(tx.try_send(mk()), Err(super::BeatIngressError::Closed));
        assert_eq!(tx.backpressure_drops(), 1, "closed channel does not count as backpressure drop");
    }

    #[test]
    fn render_cue_ring_evicts_oldest_unsent_cue_at_capacity() {
        let mut ring = super::RenderCueRing::new(2);
        let mk = |index| super::PreparedRenderCue {
            index,
            track: kaijutsu_types::TrackId::solo(),
            mime: "text/plain".into(),
            bytes: vec![index as u8],
            start: Tick::new(index as i64),
        };
        assert!(!ring.push(mk(0)));
        assert!(!ring.push(mk(1)));
        assert!(ring.push(mk(2)), "third push at capacity 2 must evict oldest cue");
        assert_eq!(ring.dropped(), 1);
        let drained: Vec<usize> = ring.drain_all().into_iter().map(|c| c.index).collect();
        assert_eq!(drained, vec![1, 2]);
    }

    #[test]
    fn apply_materialize_acks_skips_already_acked_prefix_after_hard_cap_eviction() {
        let clock = TickClock {
            ticks_per_sec: 1.0,
            safety_factor: 1.0,
            commit_margin: TickDelta::new(0),
        };
        let mut tl = Timeline::new(clock).with_retention(2, 2);
        tl.register_resolver(Box::new(Fixed {
            bytes: b"p".to_vec(),
            mime: "text/plain".into(),
        }));
        let mut hashes = Vec::new();
        for i in 1..=5i64 {
            let bytes = format!("cell-{i}").into_bytes();
            hashes.push(kaijutsu_hyoushigi::ContentRef::of(&bytes, "text/plain").hash);
            tl.register_resolver(Box::new(Fixed { bytes, mime: "text/plain".into() }));
            tl.schedule(Cell::deferred_on(
                Span::instant(Tick::new(i)),
                Recipe {
                    resolver: ResolverId::new("fixed"),
                    params: serde_json::Value::Null,
                    query: ContextQuery::default(),
                    fallback: Fallback::Skip,
                },
                kaijutsu_types::TrackId::solo(),
                kaijutsu_types::PrincipalId::beat(),
            ))
            .unwrap();
            tl.advance_to(Tick::new(i));
        }
        // Hard cap = 2 * 2 = 4 -> index 0 was evicted and materialize_ack is already 1.
        assert_eq!(tl.materialize_ack_water(), 1);
        let shared: SharedTimeline = Arc::new(Mutex::new(tl));

        // A worker batch carrying Complete(0) + Complete(1) + Partial(2, 1) must skip
        // AlreadyAcked(0) and still apply Complete(1) and Partial(2, 1).
        super::apply_materialize_acks(
            &shared,
            &[
                super::MaterializeAck::Complete { index: 0 },
                super::MaterializeAck::Complete { index: 1 },
                super::MaterializeAck::Partial { index: 2, artifacts_done: 1 },
            ],
        )
        .unwrap();
        let g = shared.lock();
        assert_eq!(g.materialize_ack_water(), 2, "Complete(1) must still apply past AlreadyAcked(0)");
        assert_eq!(g.cas_pin_count(&hashes[1]), 0, "index 1's RAM-CAS pin must be released");
        assert_eq!(g.cas_pin_count(&hashes[2]), 1, "Partial(2, 1) keeps index 2 pinned");
    }
}
