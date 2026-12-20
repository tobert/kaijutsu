//! Per-source PCM history with local monotonic coverage, generations and
//! byte budgets. Device callbacks never touch this store: an owner worker
//! copies blocks into a bounded queue and feeds it off the timing thread.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use kaijutsu_audio::{
    max_keep_seconds, PcmError, PcmFormat, PcmRing, PcmSamples, PcmWindow,
    PCM_MIN_RATE, PCM_WAV_MIME,
};
use serde::Serialize;
use uuid::Uuid;

const STALE_HEAD: Duration = Duration::from_secs(1);
/// A started input that has delivered no block this long after start is
/// `no_first_frame`: past USB enumeration and stream start-up, short of a
/// human noticing.
pub(crate) const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(2);
/// Silence after the last block that makes a flowing input `stalled`: the
/// same bound that makes a head stale for keep.
pub(crate) const STALL_AFTER: Duration = STALE_HEAD;
/// Largest residual between a block's observed capture time and the clock
/// model before the block is a discontinuity (early) or suspect (late).
const MAX_CAPTURE_TIME_SKEW: Duration = Duration::from_millis(5);
const MAX_FUTURE_SKEW: Duration = Duration::from_millis(50);
/// Fit bound on device rate error against the local clock: device and host
/// crystals each within `kaijutsu_audio::DRIFT_PPM` (100 ppm).
const MAX_DRIFT_PPM: f64 = 200.0;
/// Each bucket contributes its earliest observation to the fit.
const FIT_BUCKET_SECONDS: f64 = 1.0;
/// Exponential memory of the fit; crystal drift changes far more slowly.
const FIT_MEMORY_SECONDS: f64 = 300.0;
/// Buckets before a fitted rate outside the bound is reported, so startup
/// noise on a two-point slope is not.
const CLAMP_EVIDENCE_BUCKETS: u32 = 10;
/// Late blocks are held until they span this much audio (and at least two
/// blocks): an on-time block inside it makes them stalls, a run that
/// outlasts it is a step.
const STEP_CONFIRM_SECONDS: f64 = 0.05;
const STAMP_UNVERIFIED_ERROR: &str = "PCM stamp clock is ambiguous and its MONOTONIC_RAW and MONOTONIC mappings disagree by over 1 ms; capture timing unverified";
const DRIFT_BOUND_ERROR: &str =
    "PCM device rate is outside the ±200 ppm fit bound; capture timing unverified";

/// Frame-to-local-time model for one stretch of contiguous coverage:
/// `at(frame) = anchor_at + x + y(x)`, with `x` the nominal seconds since
/// the anchor frame and `y` a line fitted to the lower envelope of observed
/// minus nominal time. Observations are late by receipt latency and pointer
/// granularity but never early, so each bucket's earliest one is kept and
/// the line is a weighted least-squares fit through those minima.
#[derive(Clone, Debug)]
struct CaptureClock {
    rate: f64,
    anchor_frame: u64,
    anchor_at: Instant,
    bucket: u64,
    bucket_min: (f64, f64),
    buckets: u32,
    /// Weighted sums in `u = x - origin_x` (seconds) and `y` (ns).
    origin_x: f64,
    s0: f64,
    sx: f64,
    sy: f64,
    sxx: f64,
    sxy: f64,
    /// Fitted line: `y = offset + slope·(x - origin_x)`, ns and ns/s.
    offset: f64,
    slope: f64,
    clamped: bool,
}

impl CaptureClock {
    fn new(rate: u32, anchor_frame: u64, anchor_at: Instant) -> Self {
        Self {
            rate: f64::from(rate),
            anchor_frame,
            anchor_at,
            bucket: 0,
            bucket_min: (0.0, 0.0),
            buckets: 0,
            origin_x: 0.0,
            s0: 0.0,
            sx: 0.0,
            sy: 0.0,
            sxx: 0.0,
            sxy: 0.0,
            offset: 0.0,
            slope: 0.0,
            clamped: false,
        }
    }

    fn x(&self, frame: u64) -> Option<f64> {
        let delta = frame.checked_sub(self.anchor_frame)?;
        Some(delta as f64 / self.rate)
    }

    fn y_observed(&self, x: f64, observed_at: Instant) -> f64 {
        signed_ns(observed_at, self.anchor_at) - x * 1e9
    }

    fn y_model(&self, x: f64) -> f64 {
        if self.buckets == 0 {
            // Until a bucket closes: nominal rate under the earliest so far.
            return self.bucket_min.1;
        }
        self.offset + self.slope * (x - self.origin_x)
    }

    /// Observed minus modeled capture time, ns; positive is late.
    fn residual_ns(&self, frame: u64, observed_at: Instant) -> Option<f64> {
        let x = self.x(frame)?;
        Some(self.y_observed(x, observed_at) - self.y_model(x))
    }

    /// Residual for the early check. Until the first bucket closes the model
    /// is a running minimum, which a backward drift could chase down, so the
    /// anchor line is checked as well.
    fn early_residual_ns(&self, frame: u64, observed_at: Instant) -> Option<f64> {
        let residual = self.residual_ns(frame, observed_at)?;
        if self.buckets > 0 {
            return Some(residual);
        }
        let x = self.x(frame)?;
        Some(residual.min(self.y_observed(x, observed_at)))
    }

    fn at(&self, frame: u64) -> Option<Instant> {
        let x = self.x(frame)?;
        offset_instant(self.anchor_at, x * 1e9 + self.y_model(x))
    }

    fn admit(&mut self, frame: u64, observed_at: Instant) {
        let Some(x) = self.x(frame) else {
            return;
        };
        let y = self.y_observed(x, observed_at);
        let bucket = (x / FIT_BUCKET_SECONDS) as u64;
        if bucket == self.bucket {
            if y < self.bucket_min.1 {
                self.bucket_min = (x, y);
            }
            return;
        }
        let (bx, by) = self.bucket_min;
        self.fold(bx, by);
        self.bucket = bucket;
        self.bucket_min = (x, y);
    }

    fn fold(&mut self, x: f64, y: f64) {
        // Move the origin to `x`, decay, then add the point at u = 0.
        let shift = x - self.origin_x;
        self.sxx += shift * shift * self.s0 - 2.0 * shift * self.sx;
        self.sxy -= shift * self.sy;
        self.sx -= shift * self.s0;
        self.origin_x = x;
        let decay = (-shift / FIT_MEMORY_SECONDS).exp();
        for sum in [&mut self.s0, &mut self.sx, &mut self.sy, &mut self.sxx, &mut self.sxy] {
            *sum *= decay;
        }
        self.s0 += 1.0;
        self.sy += y;
        self.buckets += 1;
        let spread = self.s0 * self.sxx - self.sx * self.sx;
        let fitted = if self.buckets >= 2 && spread > 1e-9 {
            (self.s0 * self.sxy - self.sx * self.sy) / spread
        } else {
            0.0
        };
        let bound = MAX_DRIFT_PPM * 1e3;
        self.slope = fitted.clamp(-bound, bound);
        self.clamped = self.buckets >= CLAMP_EVIDENCE_BUCKETS && fitted.abs() > bound;
        self.offset = (self.sy - self.slope * self.sx) / self.s0;
    }

    /// Device rate error against the local clock, ppb; positive is fast.
    fn drift_ppb(&self) -> i64 {
        let stretch = 1.0 + self.slope * 1e-9;
        ((1.0 / stretch - 1.0) * 1e9).round() as i64
    }
}

fn signed_ns(a: Instant, b: Instant) -> f64 {
    if a >= b {
        (a - b).as_nanos() as f64
    } else {
        -((b - a).as_nanos() as f64)
    }
}

fn offset_instant(at: Instant, ns: f64) -> Option<Instant> {
    if ns >= 0.0 {
        at.checked_add(Duration::from_nanos(ns.round() as u64))
    } else {
        at.checked_sub(Duration::from_nanos((-ns).round() as u64))
    }
}

/// How a committed block relates to the clock model.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fit {
    /// Start a new model at this block.
    Anchor,
    /// Start a new model at this block with this capture time.
    AnchorAt(Instant),
    /// Within tolerance: feed the fit.
    Admit,
    /// A resolved stall: valid coverage, but its observation is known late.
    Skip,
}

/// A late block withheld from coverage, keep and the fit until later blocks
/// say whether it was a stall or the start of a step.
#[derive(Debug)]
struct Suspect {
    start_frame: u64,
    epoch_ns: u64,
    observed_at: Instant,
    samples: PcmSamples,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmHistoryLimits {
    pub retention: Duration,
    pub source_bytes: usize,
    pub node_bytes: usize,
    pub max_sources: usize,
    pub artifact_bytes: usize,
}

/// How far past the read head a window's end may ask: as far as a head may
/// lag and still be fresh ([`STALE_HEAD`]).
pub(crate) const WINDOW_END_SLACK: Duration = STALE_HEAD;

/// Bytes a second of the busiest stream budgeted for: 48 kHz, stereo, f32.
const BUDGET_BYTES_PER_SECOND: usize = 48_000 * 2 * 4;

impl PcmHistoryLimits {
    /// Limits for keeping `retention` of each input: a 48 kHz stereo f32
    /// input fits, with a tenth spare for segment metadata. The node budget
    /// covers every source slot at that rate, so it bounds RAM rather than
    /// starving a second input.
    pub fn for_retention(retention: Duration) -> Self {
        let defaults = Self::default();
        let seconds = retention.as_secs_f64().ceil() as usize;
        let source_bytes = (seconds * BUDGET_BYTES_PER_SECOND).saturating_mul(11) / 10;
        Self {
            retention,
            source_bytes: source_bytes.max(defaults.source_bytes),
            node_bytes: source_bytes.max(defaults.source_bytes).saturating_mul(defaults.max_sources),
            ..defaults
        }
    }
}

impl Default for PcmHistoryLimits {
    fn default() -> Self {
        Self {
            retention: Duration::from_secs(60),
            source_bytes: 16 * 1024 * 1024,
            node_bytes: 32 * 1024 * 1024,
            max_sources: 4,
            artifact_bytes: 16 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmHead {
    /// Local capture time of the frame boundary at `frame` (the next frame).
    pub at: Instant,
    pub frame: u64,
}

/// The clock cpal's stream stamps were inferred to be on. On the hardware
/// path ALSA stamps with MONOTONIC_RAW, or MONOTONIC if the driver refused
/// it; cpal's fallback path stamps wakeup time on MONOTONIC and cannot be
/// told apart from MONOTONIC hardware stamps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PcmStampClock {
    /// Neither clock is singled out: they have not diverged (no slew), or
    /// both stamps' envelopes moved. Fallback is not excluded.
    #[default]
    Ambiguous,
    /// Hardware stamps on MONOTONIC_RAW: capture time excludes receipt
    /// latency.
    MonotonicRaw,
    /// MONOTONIC stamps: hardware (receipt latency excluded) or cpal's
    /// wakeup fallback (receipt latency included, as receipt minus delay).
    MonotonicOrFallback,
}

/// The capture side's stamp-clock inference for a source.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PcmStampState {
    pub clock: PcmStampClock,
    /// Ambiguous, and the candidate mappings disagree beyond the 1 ms map
    /// bound: keep refuses.
    pub unverified: bool,
}

/// Whether an input is delivering blocks, judged from receipt times on the
/// owner side. Visibility only: no state reopens or ends the capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PcmSourceState {
    /// Watch registered, no block yet, inside `FIRST_FRAME_TIMEOUT`.
    Starting,
    /// A block arrived within `STALL_AFTER`.
    Flowing,
    /// Still no block `FIRST_FRAME_TIMEOUT` after start.
    NoFirstFrame,
    /// Blocks arrived before, none for `STALL_AFTER`.
    Stalled,
    /// The watch ended (device error or shutdown); see `error`.
    Stopped,
}

/// A source's delivery state and, when it is a fault, its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PcmSourceHealth {
    pub state: PcmSourceState,
    /// Since the last block, or since start when none arrived.
    pub idle: Duration,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PcmSourceStatus {
    pub kind: &'static str,
    pub address: String,
    pub generation: Uuid,
    pub listening: bool,
    pub state: PcmSourceState,
    /// Milliseconds since the last block arrived (since start when none has).
    pub idle_ms: u64,
    pub format: PcmFormat,
    pub retained_frames: u64,
    pub retained_bytes: usize,
    pub covered_seconds: f64,
    pub max_keep_seconds: u32,
    pub head_frame: u64,
    pub head_epoch_ns: Option<u64>,
    pub head_age_ms: Option<u64>,
    pub lost: u64,
    pub lost_frames: u64,
    pub gaps: u64,
    pub drift_ppm: Option<f64>,
    pub drift_clamped: bool,
    pub stamp_clock: PcmStampClock,
    /// The capture reader is discarding a start-up (or post-restart) transient
    /// and has committed nothing yet in this phase.
    pub warming: bool,
    /// Frames the reader has discarded in warm-ups, all restarts included.
    pub warmup_skipped_frames: u64,
    /// Of `lost_frames`, the frames estimated from timestamps after a device
    /// restart (xrun or suspend), not counted.
    pub lost_frames_estimated: u64,
    /// Losses whose size could not be estimated at all: `lost_frames` does not
    /// include them, so it is a lower bound while this is above zero.
    pub loss_unknown: u64,
    pub error: Option<String>,
}

/// Owned window plus stream-wide loss counters for the manifest.
#[derive(Debug)]
pub struct PcmSnapshot {
    pub window: PcmWindow,
    pub stream_gaps: u64,
    pub stream_lost_frames: u64,
    /// Of `stream_lost_frames`, the estimated part (see inventory).
    pub stream_lost_frames_estimated: u64,
    /// Losses with no defensible size; `stream_lost_frames` is a lower bound.
    pub stream_loss_unknown: u64,
    pub drift_ppb: i64,
}

struct PcmSource {
    address: String,
    format: PcmFormat,
    generation: Uuid,
    listening: bool,
    ring: PcmRing,
    head: Option<PcmHead>,
    head_epoch_ns: Option<u64>,
    clock: Option<CaptureClock>,
    /// Consecutive late blocks, held in order.
    held: Vec<Suspect>,
    last_observed: Instant,
    started_at: Instant,
    /// Owner-side receipt time of the last block, kept or rejected.
    last_block_at: Option<Instant>,
    /// Model time of the last committed block's end; survives invalidation
    /// so a block after loss can still be checked for moving backward.
    last_end_at: Option<Instant>,
    /// A fit has saturated the drift bound in this generation; re-anchors
    /// restart the fit but do not clear it.
    drift_clamped: bool,
    stamp: PcmStampState,
    warming: bool,
    warmup_skipped_frames: u64,
    lost_frames_estimated: u64,
    loss_unknown: u64,
    lost: u64,
    error: Option<String>,
}

pub struct PcmHistoryStore {
    limits: PcmHistoryLimits,
    sources: BTreeMap<String, PcmSource>,
}

impl Default for PcmHistoryStore {
    fn default() -> Self {
        Self::new(PcmHistoryLimits::default()).expect("valid PCM history defaults")
    }
}

impl PcmHistoryStore {
    pub fn new(limits: PcmHistoryLimits) -> Result<Self, String> {
        if limits.retention.is_zero()
            || limits.source_bytes == 0
            || limits.node_bytes == 0
            || limits.max_sources == 0
            || limits.artifact_bytes == 0
        {
            return Err("PCM history limits must all be greater than zero".into());
        }
        if limits.retention.as_secs() == 0 {
            return Err("PCM history retention must be at least one second".into());
        }
        Ok(Self {
            limits,
            sources: BTreeMap::new(),
        })
    }

    /// Change the limits in place. Open rings are resized, keeping what they
    /// hold (a smaller budget evicts the oldest frames), so raising the
    /// retention never discards history.
    pub fn set_limits(&mut self, limits: PcmHistoryLimits) -> Result<(), String> {
        if limits.retention.is_zero() || limits.source_bytes == 0 || limits.node_bytes == 0 || limits.max_sources == 0 {
            return Err("PCM history limits must be positive".into());
        }
        for source in self.sources.values_mut() {
            source.ring.set_max_bytes(limits.source_bytes).map_err(|e| e.to_string())?;
        }
        self.limits = limits;
        Ok(())
    }

    pub fn limits(&self) -> PcmHistoryLimits {
        self.limits
    }

    /// Start a watch and return its new stream generation. Restarting an
    /// address replaces the old generation; retained history cannot be joined
    /// across generations.
    pub fn watch_started(
        &mut self,
        address: &str,
        format: PcmFormat,
        now: Instant,
    ) -> Result<Uuid, String> {
        validate_address(address)?;
        format.validate().map_err(|error| error.to_string())?;
        self.prune(now);
        if self.sources.get(address).is_some_and(|source| source.listening) {
            return Err(format!("PCM source '{address}' is already being watched"));
        }
        if !self.sources.contains_key(address) && self.sources.len() >= self.limits.max_sources {
            // Devices come and go. A stopped source keeps its history until
            // its slot is needed; the one stopped longest gives it up first.
            let oldest_stopped = self.sources.values()
                .filter(|source| !source.listening)
                .min_by_key(|source| source.last_observed)
                .map(|source| source.address.clone());
            if let Some(evicted) = oldest_stopped {
                self.sources.remove(&evicted);
            }
        }
        if !self.sources.contains_key(address) && self.sources.len() >= self.limits.max_sources {
            return Err(format!(
                "PCM history source limit {} reached; {address} is not retained",
                self.limits.max_sources
            ));
        }
        let ring = PcmRing::new(format, self.limits.source_bytes).map_err(|error| error.to_string())?;
        let generation = Uuid::new_v4();
        self.sources.insert(
            address.to_string(),
            PcmSource {
                address: address.to_string(),
                format,
                generation,
                listening: true,
                ring,
                head: None,
                head_epoch_ns: None,
                clock: None,
                held: Vec::new(),
                last_observed: now,
                started_at: now,
                last_block_at: None,
                last_end_at: None,
                drift_clamped: false,
                stamp: PcmStampState::default(),
                warming: false,
                warmup_skipped_frames: 0,
                lost_frames_estimated: 0,
                loss_unknown: 0,
                lost: 0,
                error: None,
            },
        );
        Ok(generation)
    }

    pub fn watch_stopped(&mut self, address: &str, now: Instant, error: Option<String>) {
        if let Some(source) = self.sources.get_mut(address) {
            source.listening = false;
            if source.drop_held() {
                source.lost = source.lost.saturating_add(1);
            }
            source.head = None;
            source.head_epoch_ns = None;
            source.clock = None;
            source.stamp = PcmStampState::default();
            source.last_observed = now;
            source.error = error;
        }
    }

    /// Explicit loss (callback overflow, device error, stale observation).
    /// Coverage is invalidated and the input head is dropped until new frames
    /// arrive; no silence is invented for the gap. `lost_frames` is the known
    /// frame count at the queue boundary, visible even before a later block.
    pub fn mark_loss_with_frames(&mut self, address: &str, now: Instant, lost_frames: u64) {
        self.mark_loss_counted(address, now, lost_frames, 0, 0);
    }

    /// As `mark_loss_with_frames`, saying how much of the loss is an estimate
    /// (`estimated_frames`, part of `lost_frames`) and how many losses had no
    /// defensible size (`unknown`).
    pub fn mark_loss_counted(&mut self, address: &str, _now: Instant, lost_frames: u64, estimated_frames: u64, unknown: u64) {
        if let Some(source) = self.sources.get_mut(address) {
            source.drop_held();
            source.invalidate();
            source.ring.mark_gap_with_frames(lost_frames);
            source.lost_frames_estimated = source.lost_frames_estimated.saturating_add(estimated_frames);
            source.loss_unknown = source.loss_unknown.saturating_add(unknown);
        }
    }

    pub fn mark_loss(&mut self, address: &str, now: Instant) {
        self.mark_loss_with_frames(address, now, 0);
    }

    /// Record the capture side's current inference of cpal's stamp clock.
    // Nothing records a stamp state since capture reads ALSA's MONOTONIC
    // stamps; the stamp state itself goes in the next commit.
    #[allow(dead_code)]
    pub(crate) fn note_stamp_state(&mut self, address: &str, stamp: PcmStampState) {
        if let Some(source) = self.sources.get_mut(address) {
            source.stamp = stamp;
        }
    }

    /// The capture reader's warm-up state, from its counters. While warming
    /// no block has been committed in this phase, so no coverage is claimed.
    pub(crate) fn note_warmup(&mut self, address: &str, warming: bool, skipped_frames: u64) {
        if let Some(source) = self.sources.get_mut(address) {
            source.warming = warming;
            source.warmup_skipped_frames = skipped_frames;
        }
    }

    /// The owner drained a block for this source at `now`.
    pub(crate) fn note_block_received(&mut self, address: &str, now: Instant) {
        if let Some(source) = self.sources.get_mut(address) {
            source.last_block_at = Some(now);
        }
    }

    /// The stream is playing: the first-frame clock starts here, not at the
    /// watch's registration, so a slow device open is not a missing frame.
    pub(crate) fn note_stream_playing(&mut self, address: &str, now: Instant) {
        if let Some(source) = self.sources.get_mut(address) {
            source.started_at = now;
        }
    }

    pub(crate) fn source_health(&self, address: &str, now: Instant) -> Option<PcmSourceHealth> {
        self.sources.get(address).map(|source| source.health(now))
    }

    pub fn head(&self, address: &str) -> Option<PcmHead> {
        self.sources.get(address).and_then(|source| source.head)
    }

    pub fn format(&self, address: &str) -> Option<PcmFormat> {
        self.sources.get(address).map(|source| source.format)
    }

    pub fn generation(&self, address: &str) -> Option<Uuid> {
        self.sources.get(address).map(|source| source.generation)
    }

    pub fn ingest_block(
        &mut self,
        address: &str,
        start_frame: u64,
        epoch_ns: u64,
        observed_at: Instant,
        samples: PcmSamples,
    ) -> Result<(), String> {
        self.ingest_block_at(address, start_frame, epoch_ns, observed_at, samples, Instant::now())
    }

    /// `ingest_block` with the receipt clock reading supplied by the caller.
    pub(crate) fn ingest_block_at(
        &mut self,
        address: &str,
        start_frame: u64,
        epoch_ns: u64,
        observed_at: Instant,
        samples: PcmSamples,
        wall_now: Instant,
    ) -> Result<(), String> {
        // Validate the timestamp before global pruning: a future callback must
        // not evict unrelated sources' valid coverage.
        if observed_at > wall_now + MAX_FUTURE_SKEW {
            if let Some(source) = self.sources.get_mut(address) {
                source.drop_held();
                source.invalidate();
                source.ring.mark_gap();
            }
            return Err("PCM capture time is in the future; coverage invalidated".into());
        }
        self.prune(observed_at);
        let other_bytes: usize = self
            .sources
            .iter()
            .filter(|(key, _)| key.as_str() != address)
            .map(|(_, source)| source.ring.retained_bytes())
            .sum();
        let source = self
            .sources
            .get_mut(address)
            .ok_or_else(|| format!("PCM history has no observed source {address}"))?;
        if !source.listening {
            return Err("PCM history source is not listening".into());
        }
        let channels = usize::from(source.format.channels);
        if samples.sample_format() != source.format.sample_format
            || samples.is_empty()
            || !samples.len().is_multiple_of(channels)
        {
            source.drop_held();
            source.invalidate();
            source.ring.mark_gap();
            return Err("PCM block samples do not match the watched format; coverage invalidated".into());
        }
        let allowed = source
            .ring
            .max_bytes()
            .min(self.limits.source_bytes)
            .min(self.limits.node_bytes.saturating_sub(other_bytes));
        if samples.byte_len() + PcmRing::segment_overhead() > allowed {
            source.drop_held();
            source.invalidate();
            source.ring.mark_gap();
            return Err("PCM history byte limit exceeded; coverage invalidated".into());
        }
        let skew = MAX_CAPTURE_TIME_SKEW.as_nanos() as f64;
        let rate = f64::from(source.format.sample_rate);
        let frames = (samples.len() / channels) as u64;
        // Early is checked against the model, including across a frame
        // jump; with no model, against the last committed end. Receipt
        // jitter longer than a period reorders observations within T of the
        // model, so the raw observation order is not checked.
        let residual = source
            .clock
            .as_ref()
            .and_then(|clock| clock.residual_ns(start_frame, observed_at));
        let early_residual = source
            .clock
            .as_ref()
            .and_then(|clock| clock.early_residual_ns(start_frame, observed_at));
        let early = match (&source.clock, early_residual) {
            (Some(_), Some(residual)) => residual < -skew,
            (Some(_), None) => true,
            (None, _) => source
                .last_end_at
                .is_some_and(|end| signed_ns(observed_at, end) < -skew),
        };
        if early {
            let with_model = source.clock.is_some();
            source.drop_held();
            source.invalidate();
            source.ring.mark_gap();
            return Err(if with_model {
                "PCM capture time moved backward relative to sample position; coverage invalidated"
            } else {
                "PCM observation time moved backward; coverage invalidated"
            }
            .into());
        }
        let block = Suspect {
            start_frame,
            epoch_ns,
            observed_at,
            samples,
        };
        let held_end = source
            .held
            .last()
            .map(|last| last.start_frame + last.samples.len() as u64 / channels as u64);
        let contiguous = held_end.is_none_or(|end| end == start_frame);
        let late = residual.is_some_and(|residual| residual > skew);
        let mut reanchor = false;
        let mut held_error = None;
        if !source.held.is_empty() {
            if contiguous && !late {
                // On the old timeline again: the held blocks were stalls.
                let run = std::mem::take(&mut source.held);
                if let Err(error) = source.commit_run(run, allowed, Fit::Skip, Fit::Skip) {
                    held_error = Some(error);
                    reanchor = true;
                }
            } else if contiguous && late {
                source.held.push(block);
                let first = source.held[0].start_frame;
                let span = (start_frame + frames - first) as f64 / rate;
                if span < STEP_CONFIRM_SECONDS || source.held.len() < 2 {
                    return Ok(());
                }
                return source.confirm_step(allowed);
            } else if held_end.is_some_and(|end| start_frame < end) {
                source.drop_held();
                source.invalidate();
                source.ring.mark_gap();
                return Err("PCM frame position moved backward; coverage invalidated".into());
            } else {
                // A frame jump ends the run unresolved.
                source.drop_held();
                source.lost = source.lost.saturating_add(1);
                reanchor = true;
            }
        } else if late {
            source.held.push(block);
            return Ok(());
        }
        let frame_gap = source.head.is_some_and(|head| start_frame > head.frame);
        let reanchor = reanchor || frame_gap || source.head.is_none() || source.clock.is_none();
        source.commit(block, allowed, if reanchor { Fit::Anchor } else { Fit::Admit })?;
        held_error.map_or(Ok(()), Err)
    }

    /// The clock model's local capture time of `frame` in current coverage.
    #[cfg(test)]
    pub(crate) fn capture_time_at_frame(&self, address: &str, frame: u64) -> Option<Instant> {
        let source = self.sources.get(address)?;
        let head = source.head?;
        if frame > head.frame {
            return None;
        }
        source.clock.as_ref()?.at(frame)
    }

    pub fn head_is_stale(&self, address: &str, now: Instant) -> bool {
        self.sources
            .get(address)
            .and_then(|source| source.head)
            .is_none_or(|head| now.saturating_duration_since(head.at) > STALE_HEAD)
    }

    /// Resolve a relative window ending at the sampled local head. Coverage,
    /// generation, format and artifact limits fail explicitly; no partial
    /// window is returned.
    pub fn keep(
        &mut self,
        address: &str,
        generation: Uuid,
        seconds: f64,
        now: Instant,
    ) -> Result<PcmSnapshot, String> {
        self.keep_window(address, generation, seconds, None, now)
    }

    /// Keep the frames captured in `[start, end)` on the local clock, counted
    /// back from the read head at the source's fitted rate. An end up to
    /// [`WINDOW_END_SLACK`] after the head (the head lags capture by about a
    /// period) is taken as the head.
    pub fn keep_between(
        &mut self,
        address: &str,
        generation: Uuid,
        start: Instant,
        end: Instant,
        now: Instant,
    ) -> Result<PcmSnapshot, String> {
        if end <= start {
            return Err("PCM window must end after it starts".into());
        }
        let seconds = end.duration_since(start).as_secs_f64();
        self.keep_window(address, generation, seconds, Some((start, end)), now)
    }

    fn keep_window(
        &mut self,
        address: &str,
        generation: Uuid,
        seconds: f64,
        bounds: Option<(Instant, Instant)>,
        now: Instant,
    ) -> Result<PcmSnapshot, String> {
        if !seconds.is_finite() || seconds <= 0.0 {
            return Err("PCM window seconds must be greater than zero".into());
        }
        if seconds > self.limits.retention.as_secs_f64() {
            return Err(format!(
                "PCM window seconds must be greater than zero and at most {}",
                self.limits.retention.as_secs_f64()
            ));
        }
        self.prune(now);
        let source = self
            .sources
            .get(address)
            .ok_or("unknown PCM history source")?;
        if source.generation != generation {
            return Err("PCM history generation changed; inspect inventory again".into());
        }
        if !source.listening {
            return Err("PCM history source stopped; relative live windows are unavailable".into());
        }
        if source.drift_clamped {
            return Err(DRIFT_BOUND_ERROR.into());
        }
        if source.stamp.unverified {
            return Err(STAMP_UNVERIFIED_ERROR.into());
        }
        let head = source
            .head
            .ok_or("PCM input has not reported a complete read head")?;
        let retention_secs = self
            .limits
            .retention
            .as_secs()
            .min(u64::from(u32::MAX)) as u32;
        let max_seconds = max_keep_seconds(
            source.format,
            retention_secs,
            self.limits.artifact_bytes as u64,
        )
        .map_err(|error| error.to_string())?;
        if seconds > f64::from(max_seconds) {
            return Err(format!(
                "PCM window of {seconds}s exceeds supported maximum {max_seconds}s for {} Hz, {} channel(s), {} at {} bytes; request a shorter window",
                source.format.sample_rate,
                source.format.channels,
                source.format.sample_format.as_str(),
                self.limits.artifact_bytes
            ));
        }
        let frames = (seconds * f64::from(source.format.sample_rate)).round() as u64;
        if frames == 0 {
            return Err("PCM window rounds to zero frames".into());
        }
        let max_frames = kaijutsu_audio::max_frames_for_artifact(
            source.format,
            self.limits.artifact_bytes as u64,
        )
        .map_err(|error| error.to_string())?;
        if frames > max_frames {
            return Err(format!(
                "PCM window needs {frames} frames; the {} byte artifact limit supports at most {max_frames} frames at {} Hz",
                self.limits.artifact_bytes, source.format.sample_rate
            ));
        }
        let (start_frame, end_frame) = match bounds {
            None => {
                let end_frame = head.frame;
                (end_frame.checked_sub(frames).ok_or("PCM window starts before the captured stream")?, end_frame)
            }
            Some((start, end)) => {
                if end > head.at && end.duration_since(head.at) > WINDOW_END_SLACK {
                    return Err("PCM window ends after the latest captured audio".into());
                }
                // Both ends by one rule, counted back from the head at the
                // fitted rate, so consecutive windows meet on the same frame.
                // An end within the slack past the head is the head.
                let rate = f64::from(source.format.sample_rate)
                    * (1.0 + source.clock.as_ref().map_or(0, CaptureClock::drift_ppb) as f64 / 1e9);
                let frame_at = |at: Instant| -> Option<u64> {
                    let back = head.at.saturating_duration_since(at).as_secs_f64();
                    head.frame.checked_sub((back * rate).round() as u64)
                };
                let end_frame = frame_at(end).ok_or("PCM window ends before the captured stream")?;
                let start_frame = frame_at(start).ok_or("PCM window starts before the captured stream")?;
                if end_frame <= start_frame {
                    return Err("PCM window holds no frames".into());
                }
                if end_frame - start_frame > max_frames {
                    return Err(format!("PCM window needs {} frames; one artifact holds at most {max_frames}", end_frame - start_frame));
                }
                (start_frame, end_frame)
            }
        };
        let mut window = source
            .ring
            .read_frames(start_frame, end_frame, self.limits.artifact_bytes)
            .map_err(|error| match error {
                PcmError::Expired { .. } => format!(
                    "PCM window has incomplete coverage: expired, not yet watched, or evicted ({error})"
                ),
                PcmError::GapInWindow { .. } => format!(
                    "PCM window has incomplete coverage: gap or input loss ({error})"
                ),
                other => other.to_string(),
            })?;
        // Map the window from the head back at the fitted rate; the ring's
        // own map runs at the nominal rate from its segment's first block.
        let drift_ppb = source.clock.as_ref().map_or(0, CaptureClock::drift_ppb);
        if let Some(head_epoch_ns) = source.head_epoch_ns {
            window.time_map = kaijutsu_audio::PcmTimeMap::new(source.format.sample_rate, head.frame, head_epoch_ns)
                .and_then(|map| map.with_drift_ppb(drift_ppb))
                .map_err(|error| error.to_string())?
                .rebase(start_frame);
        }
        Ok(PcmSnapshot {
            window,
            stream_gaps: source.ring.gaps(),
            stream_lost_frames: source.ring.lost_frames(),
            stream_lost_frames_estimated: source.lost_frames_estimated,
            stream_loss_unknown: source.loss_unknown,
            drift_ppb,
        })
    }

    pub fn inventory(&mut self, now: Instant) -> Vec<PcmSourceStatus> {
        self.prune(now);
        self.sources
            .values()
            .map(|source| {
                let head = source.head;
                let head_frame = head.map_or(source.ring.head_frame(), |head| head.frame);
                let head_epoch_ns = head.and(source.head_epoch_ns);
                let max_keep_seconds = max_keep_seconds(
                    source.format,
                    self.limits.retention.as_secs().min(u64::from(u32::MAX)) as u32,
                    self.limits.artifact_bytes as u64,
                )
                .unwrap_or(0);
                let health = source.health(now);
                PcmSourceStatus {
                    kind: "pcm",
                    address: source.address.clone(),
                    generation: source.generation,
                    listening: source.listening,
                    state: health.state,
                    idle_ms: health.idle.as_millis().min(u128::from(u64::MAX)) as u64,
                    format: source.format,
                    retained_frames: source.ring.retained_frames(),
                    retained_bytes: source.ring.retained_bytes(),
                    covered_seconds: source.ring.latest_contiguous_frames() as f64
                        / f64::from(source.format.sample_rate),
                    max_keep_seconds,
                    head_frame,
                    head_epoch_ns,
                    head_age_ms: head.map(|head| {
                        now.saturating_duration_since(head.at).as_millis().min(u128::from(u64::MAX)) as u64
                    }),
                    lost: source.lost,
                    lost_frames: source.ring.lost_frames(),
                    gaps: source.ring.gaps(),
                    drift_ppm: source
                        .clock
                        .as_ref()
                        .map(|clock| clock.drift_ppb() as f64 / 1e3),
                    drift_clamped: source.drift_clamped,
                    stamp_clock: source.stamp.clock,
                    warming: source.warming,
                    warmup_skipped_frames: source.warmup_skipped_frames,
                    lost_frames_estimated: source.lost_frames_estimated,
                    loss_unknown: source.loss_unknown,
                    error: source
                        .error
                        .clone()
                        .or_else(|| source.stamp.unverified.then(|| STAMP_UNVERIFIED_ERROR.to_string()))
                        .or(health.error),
                }
            })
            .collect()
    }

    pub fn inventory_json(&mut self, now: Instant) -> serde_json::Value {
        let sources = self.inventory(now);
        let state = if sources.iter().any(|source| source.listening) {
            "watching"
        } else if sources.is_empty() {
            "disabled"
        } else {
            "stopped"
        };
        let error = sources.iter().find_map(|source| source.error.clone());
        serde_json::json!({
            "state": state,
            "mime": PCM_WAV_MIME,
            "export_scope": "explicit kj audio keep only; no automatic uploads or disk recording",
            "supported_sample_formats": ["i16", "f32"],
            "supported_sample_rates_hz": [PCM_MIN_RATE, kaijutsu_audio::PCM_MAX_RATE],
            "supported_channels": [1, kaijutsu_audio::PCM_MAX_CHANNELS],
            "retention_seconds": self.limits.retention.as_secs_f64(),
            "source_bytes": self.limits.source_bytes,
            "node_bytes": self.limits.node_bytes,
            "max_sources": self.limits.max_sources,
            "artifact_max_bytes": self.limits.artifact_bytes,
            "sources": sources,
            "error": error,
        })
    }

    fn prune(&mut self, now: Instant) {
        let retention = self.limits.retention;
        let Some(cutoff_time) = now.checked_sub(retention) else {
            return;
        };
        for source in self.sources.values_mut() {
            let reference = source.head.map_or(source.last_observed, |head| head.at);
            if reference <= cutoff_time {
                source.ring.trim_before_frame(source.ring.head_frame());
                continue;
            }
            if let Some(head) = source.head {
                let kept = head.at.saturating_duration_since(cutoff_time);
                let keep_frames = u64::try_from(
                    kept.as_nanos() * u128::from(source.format.sample_rate) / 1_000_000_000,
                )
                .unwrap_or(u64::MAX);
                let cutoff_frame = head.frame.saturating_sub(keep_frames);
                source.ring.trim_before_frame(cutoff_frame);
            }
        }
        self.sources.retain(|_, source| {
            source.listening || now.saturating_duration_since(source.last_observed) <= retention
        });
    }
}

impl PcmSource {
    fn health(&self, now: Instant) -> PcmSourceHealth {
        let since = |at: Instant| now.saturating_duration_since(at);
        let (state, idle, error) = match (self.listening, self.last_block_at) {
            (false, last) => (PcmSourceState::Stopped, since(last.unwrap_or(self.started_at)), None),
            (true, None) => {
                let idle = since(self.started_at);
                if idle < FIRST_FRAME_TIMEOUT {
                    (PcmSourceState::Starting, idle, None)
                } else {
                    let error = format!("no frames received {} ms after start", idle.as_millis());
                    (PcmSourceState::NoFirstFrame, idle, Some(error))
                }
            }
            (true, Some(last)) => {
                let idle = since(last);
                if idle <= STALL_AFTER {
                    (PcmSourceState::Flowing, idle, None)
                } else {
                    (PcmSourceState::Stalled, idle, Some(format!("no frames for {} ms", idle.as_millis())))
                }
            }
        };
        PcmSourceHealth { state, idle, error }
    }

    /// Drop the read head and clock model; the next block re-anchors.
    fn invalidate(&mut self) {
        self.lost = self.lost.saturating_add(1);
        self.head = None;
        self.head_epoch_ns = None;
        self.clock = None;
    }

    /// Unresolved held blocks have unverified timing: count their frames
    /// lost. Returns whether there were any.
    fn drop_held(&mut self) -> bool {
        if self.held.is_empty() {
            return false;
        }
        let channels = u64::from(self.format.channels);
        let frames: u64 = self
            .held
            .drain(..)
            .map(|held| held.samples.len() as u64 / channels)
            .sum();
        self.ring.mark_gap_with_frames(frames);
        true
    }

    /// The held run outlasted the confirmation window: a gap before its
    /// first block, and a new timeline at the run's earliest lateness.
    fn confirm_step(&mut self, allowed: usize) -> Result<(), String> {
        let held = std::mem::take(&mut self.held);
        let anchor_at = self.clock.as_ref().and_then(|clock| {
            let step = held
                .iter()
                .filter_map(|block| clock.residual_ns(block.start_frame, block.observed_at))
                .fold(f64::INFINITY, f64::min);
            clock
                .at(held[0].start_frame)
                .and_then(|at| offset_instant(at, step))
        });
        self.lost = self.lost.saturating_add(1);
        self.ring.mark_gap();
        let first = anchor_at.map_or(Fit::Anchor, Fit::AnchorAt);
        self.commit_run(held, allowed, first, Fit::Admit)
    }

    /// Commit a run in order. If one fails, the rest have no timeline to
    /// join: count their frames lost.
    fn commit_run(&mut self, run: Vec<Suspect>, allowed: usize, first: Fit, rest: Fit) -> Result<(), String> {
        let mut fit = first;
        let mut run = run.into_iter();
        while let Some(block) = run.next() {
            if let Err(error) = self.commit(block, allowed, fit) {
                let channels = u64::from(self.format.channels);
                let frames: u64 = run.map(|block| block.samples.len() as u64 / channels).sum();
                self.ring.mark_gap_with_frames(frames);
                return Err(error);
            }
            fit = rest;
        }
        Ok(())
    }

    /// Append a block to coverage and advance the head on the clock model.
    fn commit(&mut self, block: Suspect, allowed: usize, fit: Fit) -> Result<(), String> {
        let Suspect {
            start_frame,
            epoch_ns,
            observed_at,
            samples,
        } = block;
        if fit == Fit::Skip && self.clock.is_none() {
            // A stall is timed by the model; without one its timing is
            // unverified.
            self.invalidate();
            self.ring.mark_gap_with_frames(samples.len() as u64 / u64::from(self.format.channels));
            return Err("PCM stalled block has no clock model; coverage invalidated".into());
        }
        let channels = usize::from(self.format.channels);
        let frames = (samples.len() / channels) as u64;
        let push = match &samples {
            PcmSamples::I16(data) => self.ring.push_i16_bounded(start_frame, epoch_ns, data, allowed),
            PcmSamples::F32(data) => self.ring.push_f32_bounded(start_frame, epoch_ns, data, allowed),
        };
        if let Err(error) = push {
            self.invalidate();
            self.ring.mark_gap();
            if matches!(error, PcmError::FormatMismatch | PcmError::InvalidBuffer(_)) {
                self.error = Some(error.to_string());
            }
            return Err(format!("PCM block rejected: {error}; coverage invalidated"));
        }
        let clock = match (&mut self.clock, fit) {
            (Some(clock), Fit::Admit) => {
                clock.admit(start_frame, observed_at);
                clock
            }
            (Some(clock), Fit::Skip) => clock,
            (_, Fit::AnchorAt(at)) => self
                .clock
                .insert(CaptureClock::new(self.format.sample_rate, start_frame, at)),
            _ => self
                .clock
                .insert(CaptureClock::new(self.format.sample_rate, start_frame, observed_at)),
        };
        let end_frame = start_frame + frames;
        let end_at = clock
            .at(end_frame)
            .ok_or("PCM capture time is outside the local clock range; coverage invalidated")?;
        self.drift_clamped |= clock.clamped;
        let clamped = self.drift_clamped;
        self.head = Some(PcmHead {
            at: end_at,
            frame: end_frame,
        });
        let since_observed = signed_ns(end_at, observed_at);
        self.head_epoch_ns = Some(if since_observed >= 0.0 {
            epoch_ns.saturating_add(since_observed as u64)
        } else {
            epoch_ns.saturating_sub((-since_observed) as u64)
        });
        self.last_observed = observed_at;
        self.last_end_at = Some(end_at);
        self.error = clamped.then(|| DRIFT_BOUND_ERROR.to_string());
        Ok(())
    }
}

fn validate_address(address: &str) -> Result<(), String> {
    if !address.starts_with("pcm:") || address.len() <= 4 || address.len() > 256 {
        return Err(format!(
            "PCM source address '{address}' must be 'pcm:' followed by a name of at most 251 bytes"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_audio::PcmSampleFormat;

    fn format(rate: u32) -> PcmFormat {
        PcmFormat {
            sample_rate: rate,
            channels: 1,
            sample_format: PcmSampleFormat::F32,
        }
    }

    #[test]
    fn generation_lifecycle_rejects_stale_and_stopped_sources() {
        let now = Instant::now();
        let mut store = PcmHistoryStore::default();
        let old = store
            .watch_started("pcm:music", format(48_000), now)
            .unwrap();
        store
            .ingest_block(
                "pcm:music",
                0,
                1_000,
                now + Duration::from_millis(10),
                PcmSamples::F32(vec![0.0; 48]),
            )
            .unwrap();
        assert!(store.head_is_stale("pcm:music", now + Duration::from_secs(2)));
        let head = store.head("pcm:music").unwrap();
        assert!(store.keep("pcm:music", old, 0.001, head.at).is_ok());
        store.watch_stopped("pcm:music", now + Duration::from_millis(200), None);
        assert!(store
            .keep("pcm:music", old, 0.001, now + Duration::from_millis(300))
            .unwrap_err()
            .contains("stopped"));
        let new = store
            .watch_started("pcm:music", format(48_000), now + Duration::from_millis(400))
            .unwrap();
        assert_ne!(new, old);
        assert!(store
            .keep("pcm:music", old, 0.001, now + Duration::from_millis(500))
            .unwrap_err()
            .contains("generation changed"));
        assert!(store
            .keep("pcm:music", new, 0.001, now + Duration::from_millis(500))
            .unwrap_err()
            .contains("read head"));
    }

    #[test]
    fn keep_between_takes_a_past_window_counted_back_from_the_head() {
        let rate = 8_000u32;
        let mut store = PcmHistoryStore::new(PcmHistoryLimits::for_retention(Duration::from_secs(60))).unwrap();
        let base = Instant::now() - Duration::from_secs(13);
        let generation = store.watch_started("pcm:music", format(rate), base).unwrap();
        // One impulse a second, 100 frames in, sized by the second it marks.
        let total = 12u64;
        let mut frame = 0u64;
        while frame < total * u64::from(rate) {
            let mut samples = vec![0.0f32; 400];
            for second in 0..total {
                let impulse = second * u64::from(rate) + 100;
                if impulse >= frame && impulse < frame + 400 {
                    samples[(impulse - frame) as usize] = (second + 1) as f32 / 16.0;
                }
            }
            let observed = base + Duration::from_nanos((frame as u128 * 1_000_000_000 / u128::from(rate)) as u64);
            store.ingest_block("pcm:music", frame, 1_000_000_000 + frame * 1_000_000_000 / u64::from(rate), observed, PcmSamples::F32(samples)).unwrap();
            frame += 400;
        }
        let head = store.head("pcm:music").unwrap();
        // Seconds 7 and 8 of the stream: 5 s to 3 s before the head.
        let snapshot = store.keep_between("pcm:music", generation, head.at - Duration::from_secs(5), head.at - Duration::from_secs(3), head.at).unwrap();
        assert_eq!(snapshot.window.frames(), 2 * u64::from(rate));
        let PcmSamples::F32(samples) = &snapshot.window.samples else { panic!("f32 window") };
        let impulses: Vec<(usize, f32)> = samples.iter().enumerate().filter(|(_, v)| **v != 0.0).map(|(i, v)| (i, *v)).collect();
        assert_eq!(impulses, [(100, 8.0 / 16.0), (8_100, 9.0 / 16.0)], "the window holds seconds 7 and 8");
        // An end just past the head is the head; far past it is refused.
        assert!(store.keep_between("pcm:music", generation, head.at - Duration::from_secs(1), head.at + Duration::from_millis(100), head.at).is_ok());
        assert!(store.keep_between("pcm:music", generation, head.at - Duration::from_secs(1), head.at + Duration::from_secs(2), head.at)
            .unwrap_err().contains("after the latest"));
        // Before the retained stream: refused, not padded.
        assert!(store.keep_between("pcm:music", generation, head.at - Duration::from_secs(30), head.at - Duration::from_secs(20), head.at).is_err());
    }

    #[test]
    fn changing_retention_resizes_rings_in_place() {
        let rate = 8_000u32;
        let mut store = PcmHistoryStore::new(PcmHistoryLimits::for_retention(Duration::from_secs(60))).unwrap();
        let base = Instant::now() - Duration::from_secs(11);
        let generation = store.watch_started("pcm:music", format(rate), base).unwrap();
        let mut frame = 0u64;
        while frame < 10 * u64::from(rate) {
            let observed = base + Duration::from_nanos(frame * 1_000_000_000 / u64::from(rate));
            store.ingest_block("pcm:music", frame, 1_000_000_000 + frame * 1_000_000_000 / u64::from(rate), observed, PcmSamples::F32(vec![0.0; 400])).unwrap();
            frame += 400;
        }
        let head = store.head("pcm:music").unwrap();
        let before = store.inventory(head.at).remove(0).retained_frames;
        store.set_limits(PcmHistoryLimits::for_retention(Duration::from_secs(600))).unwrap();
        let after = store.inventory(head.at).remove(0);
        assert_eq!((after.retained_frames, after.generation), (before, generation), "raising retention keeps the history and its generation");
        // A budget too small for the history evicts the oldest frames.
        store.set_limits(PcmHistoryLimits { source_bytes: 4 * u64::from(rate) as usize * 4, ..store.limits() }).unwrap();
        assert!(store.inventory(head.at).remove(0).retained_frames < before);
    }

    #[test]
    fn consecutive_windows_meet_on_the_same_frame_despite_drift() {
        let rate = 48_000u32;
        let mut store = PcmHistoryStore::new(PcmHistoryLimits::for_retention(Duration::from_secs(60))).unwrap();
        let base = Instant::now() - Duration::from_secs(40);
        let generation = store.watch_started("pcm:music", format(rate), base).unwrap();
        // A device 150 ppm fast: frames arrive a little quicker than nominal.
        let fast = 1.0 + 150e-6;
        let mut frame = 0u64;
        while frame < 30 * u64::from(rate) {
            let observed = base + Duration::from_secs_f64(frame as f64 / (f64::from(rate) * fast));
            store.ingest_block("pcm:music", frame, 1_000_000_000 + frame * 1_000_000_000 / u64::from(rate), observed, PcmSamples::F32(vec![0.0; 960])).unwrap();
            frame += 960;
        }
        let head = store.head("pcm:music").unwrap();
        let drift = store.inventory(head.at).remove(0).drift_ppm.expect("the drift is fitted");
        assert!((drift - 150.0).abs() < 20.0, "fitted {drift} ppm: the test needs real drift to mean anything");
        let cut = |from: u64, to: u64| (head.at - Duration::from_secs(from), head.at - Duration::from_secs(to));
        let (a0, a1) = cut(20, 12);
        let (b0, b1) = cut(12, 4);
        let a = store.keep_between("pcm:music", generation, a0, a1, head.at).unwrap();
        let b = store.keep_between("pcm:music", generation, b0, b1, head.at).unwrap();
        assert_eq!(a.window.end_frame, b.window.start_frame, "no gap or overlap at the boundary");
        // An end a little past the head is the head; the start stays put.
        let late = store.keep_between("pcm:music", generation, b1, head.at + Duration::from_millis(300), head.at).unwrap();
        assert_eq!(late.window.start_frame, b.window.end_frame);
        assert_eq!(late.window.end_frame, head.frame);
    }

    #[test]
    fn keep_resolves_last_eight_seconds_across_wrap_and_refuses_gap() {
        let rate = 8_000u32;
        let fmt = format(rate);
        let mut store = PcmHistoryStore::new(PcmHistoryLimits {
            source_bytes: 10 * rate as usize * 4 + 4096,
            ..PcmHistoryLimits::default()
        })
        .unwrap();
        let base = Instant::now() - Duration::from_secs(13);
        let generation = store.watch_started("pcm:music", fmt, base).unwrap();
        let total = 12u64;
        let mut frame = 0u64;
        let block = 400usize;
        while frame < total * u64::from(rate) {
            let frames = block.min((total * u64::from(rate) - frame) as usize);
            let mut samples = vec![0.0f32; frames];
            for second in 0..total {
                let impulse = second * u64::from(rate) + 100;
                if impulse >= frame && impulse < frame + frames as u64 {
                    samples[(impulse - frame) as usize] = (second + 1) as f32 / 16.0;
                }
            }
            let observed = base + Duration::from_nanos(
                (frame as u128 * 1_000_000_000 / u128::from(rate)) as u64,
            );
            store
                .ingest_block(
                    "pcm:music",
                    frame,
                    1_000_000_000 + frame * 1_000_000_000 / u64::from(rate),
                    observed,
                    PcmSamples::F32(samples),
                )
                .unwrap();
            frame += frames as u64;
        }
        let head = store.head("pcm:music").unwrap();
        let snapshot = store.keep("pcm:music", generation, 8.0, head.at).unwrap();
        assert_eq!(snapshot.window.frames(), 8 * u64::from(rate));
        assert_eq!(snapshot.stream_gaps, 0);
        let status = store.inventory(head.at).remove(0);
        assert!(status.retained_frames >= 8 * u64::from(rate));
        assert!(status.covered_seconds >= 8.0);
        assert!(status.retained_bytes <= store.limits.source_bytes);

        // A lost block invalidates the head and a gap crossing rejects the window.
        store.mark_loss("pcm:music", head.at + Duration::from_millis(10));
        assert!(store.keep("pcm:music", generation, 8.0, head.at + Duration::from_millis(10)).is_err());
        let after_gap = head.frame + 100;
        let observed = head.at + Duration::from_millis(100);
        store
            .ingest_block(
                "pcm:music",
                after_gap,
                1_000_000_000 + after_gap * 1_000_000_000 / u64::from(rate),
                observed,
                PcmSamples::F32(vec![0.0; 400]),
            )
            .unwrap();
        let new_head = store.head("pcm:music").unwrap();
        let error = store
            .keep("pcm:music", generation, 8.0, new_head.at)
            .unwrap_err();
        assert!(error.contains("gap") || error.contains("incomplete coverage"), "{error}");
    }

    #[test]
    fn supported_durations_and_format_limits_are_explicit() {
        let now = Instant::now() - Duration::from_secs(1);
        let fmt = PcmFormat {
            sample_rate: 48_000,
            channels: 2,
            sample_format: PcmSampleFormat::F32,
        };
        let mut store = PcmHistoryStore::default();
        let generation = store.watch_started("pcm:music", fmt, now).unwrap();
        let observed = now + Duration::from_millis(10);
        store
            .ingest_block(
                "pcm:music",
                0,
                1,
                observed,
                PcmSamples::F32(vec![0.0; 2 * 480]),
            )
            .unwrap();
        let status = store.inventory(observed).remove(0);
        assert_eq!(status.max_keep_seconds, 43);
        let error = store
            .keep("pcm:music", generation, 44.0, observed)
            .unwrap_err();
        assert!(error.contains("maximum 43s"), "{error}");
        assert!(error.contains("48000 Hz") && error.contains("f32"), "{error}");
        assert!(store
            .keep("pcm:music", generation, 61.0, observed)
            .unwrap_err()
            .contains("at most 60"));
        assert!(PcmHistoryStore::new(PcmHistoryLimits {
            source_bytes: 3,
            ..PcmHistoryLimits::default()
        })
        .unwrap()
        .watch_started("pcm:music", fmt, now)
        .is_err());
    }

    #[test]
    fn a_new_source_takes_the_slot_of_the_one_stopped_longest() {
        let now = Instant::now();
        let mut store = PcmHistoryStore::new(PcmHistoryLimits { max_sources: 2, ..PcmHistoryLimits::default() }).unwrap();
        store.watch_started("pcm:a", format(8_000), now).unwrap();
        store.watch_started("pcm:b", format(8_000), now).unwrap();
        assert!(store.watch_started("pcm:c", format(8_000), now).is_err(), "both slots are listening");
        store.watch_stopped("pcm:a", now + Duration::from_millis(1), None);
        store.watch_stopped("pcm:b", now + Duration::from_millis(2), None);
        store.watch_started("pcm:c", format(8_000), now + Duration::from_millis(3)).unwrap();
        assert!(store.generation("pcm:a").is_none(), "the older stopped source gave up its slot");
        assert!(store.generation("pcm:b").is_some(), "the newer stopped source keeps its history");
    }

    #[test]
    fn node_budget_rejects_without_corrupting_other_sources() {
        let now = Instant::now() - Duration::from_secs(1);
        let mut store = PcmHistoryStore::new(PcmHistoryLimits {
            node_bytes: 4096,
            source_bytes: 4096,
            ..PcmHistoryLimits::default()
        })
        .unwrap();
        let a = store
            .watch_started("pcm:a", format(8_000), now)
            .unwrap();
        let b = store
            .watch_started("pcm:b", format(8_000), now)
            .unwrap();
        store
            .ingest_block(
                "pcm:a",
                0,
                1,
                now + Duration::from_millis(1),
                PcmSamples::F32(vec![0.25; 400]),
            )
            .unwrap();
        let before = store.inventory(now + Duration::from_millis(2));
        let error = store
            .ingest_block(
                "pcm:b",
                0,
                1,
                now + Duration::from_millis(2),
                PcmSamples::F32(vec![0.5; 800]),
            )
            .unwrap_err();
        assert!(error.contains("byte limit"), "{error}");
        let after = store.inventory(now + Duration::from_millis(2));
        let a_before = before.iter().find(|s| s.address == "pcm:a").unwrap();
        let a_after = after.iter().find(|s| s.address == "pcm:a").unwrap();
        assert_eq!(a_before.retained_bytes, a_after.retained_bytes);
        assert_eq!(a_after.lost, 0);
        let b_after = after.iter().find(|s| s.address == "pcm:b").unwrap();
        assert_eq!(b_after.lost, 1);
        assert_eq!(b_after.gaps, 1);
        assert!(store.head("pcm:b").is_none());
        assert!(store.keep("pcm:b", b, 0.01, now).unwrap_err().contains("read head"));
        let _ = a;
    }

    #[test]
    fn inventory_reports_formats_retention_and_loss_counters() {
        let now = Instant::now() - Duration::from_secs(1);
        let mut store = PcmHistoryStore::default();
        store
            .watch_started("pcm:music", format(48_000), now)
            .unwrap();
        store
            .ingest_block(
                "pcm:music",
                0,
                5_000_000_000,
                now + Duration::from_millis(10),
                PcmSamples::F32(vec![0.0; 480]),
            )
            .unwrap();
        let json = store.inventory_json(now + Duration::from_millis(20));
        assert_eq!(json["state"], "watching");
        assert_eq!(json["mime"], "audio/wav");
        assert_eq!(json["supported_sample_formats"][0], "i16");
        assert_eq!(json["sources"][0]["kind"], "pcm");
        assert_eq!(json["sources"][0]["format"]["sample_rate"], 48_000);
        assert_eq!(json["sources"][0]["covered_seconds"], 0.01);
        assert_eq!(json["sources"][0]["max_keep_seconds"], 60);
        assert_eq!(json["sources"][0]["head_epoch_ns"], 5_010_000_000u64);
    }
    #[test]
    fn adjacent_frames_with_a_capture_time_jump_are_refused_as_a_gap() {
        let rate = 8_000u32;
        let format = format(rate);
        let base = Instant::now() - Duration::from_secs(11);
        let mut store = PcmHistoryStore::default();
        let generation = store.watch_started("pcm:jump", format, base).unwrap();
        store
            .ingest_block(
                "pcm:jump",
                0,
                1_000_000_000,
                base,
                PcmSamples::F32(vec![0.0; 4000]),
            )
            .unwrap();
        store
            .ingest_block(
                "pcm:jump",
                4000,
                11_000_000_000,
                base + Duration::from_secs(10),
                PcmSamples::F32(vec![0.0; 4000]),
            )
            .unwrap();
        // A late block is withheld until the next block confirms the jump.
        assert_eq!(store.head("pcm:jump").unwrap().frame, 4000);
        store
            .ingest_block(
                "pcm:jump",
                8000,
                11_500_000_000,
                base + Duration::from_millis(10_500),
                PcmSamples::F32(vec![0.0; 4000]),
            )
            .unwrap();
        let head = store.head("pcm:jump").unwrap();
        assert_eq!(head.frame, 12000);
        let status = store.inventory(base + Duration::from_secs(10))[0].clone();
        assert!(status.gaps >= 1, "time jump must be recorded as a gap: {status:?}");
        let error = store
            .keep("pcm:jump", generation, 1.5, head.at)
            .unwrap_err();
        assert!(error.contains("gap") || error.contains("incomplete coverage"), "{error}");
        // The gap sits before the first late block.
        let after = store.keep("pcm:jump", generation, 1.0, head.at).unwrap();
        assert_eq!(after.window.start_frame, 4000);
    }

    #[test]
    fn cumulative_capture_skew_and_future_heads_are_rejected() {
        let rate = 8_000u32;
        let format = format(rate);
        let base = Instant::now() - Duration::from_secs(1);
        let mut store = PcmHistoryStore::default();
        let generation = store.watch_started("pcm:skew", format, base).unwrap();
        // 10 ms blocks delivered every 12 ms: local tolerance accepts the first
        // two small offsets but cumulative skew must eventually split coverage.
        // Each split waits out the 50 ms confirmation window.
        for index in 0..40u64 {
            let observed = base + Duration::from_millis(index * 12);
            store
                .ingest_block(
                    "pcm:skew",
                    index * 80,
                    1_000_000_000 + index * 10_000_000,
                    observed,
                    PcmSamples::F32(vec![0.0; 80]),
                )
                .unwrap();
        }
        let head = store.head("pcm:skew").unwrap();
        let status = store.inventory(head.at).remove(0);
        assert!(status.gaps >= 4, "cumulative skew must keep splitting coverage: {status:?}");
        assert!(store.keep("pcm:skew", generation, 0.1, head.at).is_err());

        let future = Instant::now() + Duration::from_secs(120);
        let error = store
            .ingest_block(
                "pcm:skew",
                40 * 80,
                9_000_000_000,
                future,
                PcmSamples::F32(vec![0.0; 80]),
            )
            .unwrap_err();
        assert!(error.contains("future"), "{error}");
        assert!(store.head("pcm:skew").is_none());
    }

    const BLOCK: usize = 80;

    /// Block `index` of 10 ms at 8 kHz, observed `late` after its true time
    /// (negative is early) and received 20 ms after that.
    fn ingest_at(
        store: &mut PcmHistoryStore,
        address: &str,
        base: Instant,
        index: u64,
        late_ms: i64,
    ) -> Result<(), String> {
        let frame = index * BLOCK as u64;
        let truth = base + Duration::from_millis(1_000 + index * 10);
        let observed = if late_ms >= 0 {
            truth + Duration::from_millis(late_ms as u64)
        } else {
            truth - Duration::from_millis(late_ms.unsigned_abs())
        };
        store.ingest_block_at(
            address,
            frame,
            1_000_000_000 + index * 10_000_000,
            observed,
            PcmSamples::F32(vec![0.0; BLOCK]),
            observed + Duration::from_millis(20),
        )
    }

    fn two_seconds_on_time(address: &str) -> (PcmHistoryStore, Uuid, Instant) {
        let base = Instant::now();
        let mut store = PcmHistoryStore::default();
        let generation = store.watch_started(address, format(8_000), base).unwrap();
        for index in 0..200 {
            ingest_at(&mut store, address, base, index, 0).unwrap();
        }
        (store, generation, base)
    }

    #[test]
    fn a_late_block_is_withheld_from_an_immediate_keep_until_resolved() {
        let (mut store, generation, base) = two_seconds_on_time("pcm:late");
        ingest_at(&mut store, "pcm:late", base, 200, 8).unwrap();
        let head = store.head("pcm:late").unwrap();
        assert_eq!(head.frame, 16_000, "the suspect block must not advance the head");
        let snapshot = store.keep("pcm:late", generation, 0.5, head.at).unwrap();
        assert_eq!(snapshot.window.end_frame, 16_000, "an immediate keep must end before the suspect");
        assert_eq!(store.inventory(head.at)[0].gaps, 0);

        // The next block agrees with the old timeline: the stall resolves and
        // the withheld block becomes valid coverage.
        ingest_at(&mut store, "pcm:late", base, 201, 0).unwrap();
        let head = store.head("pcm:late").unwrap();
        assert_eq!(head.frame, 16_160);
        let snapshot = store.keep("pcm:late", generation, 1.0, head.at).unwrap();
        assert!(snapshot.window.start_frame < 16_000);
        assert_eq!(store.inventory(head.at)[0].gaps, 0);
    }

    #[test]
    fn a_sustained_step_gaps_at_the_first_suspect_block() {
        let (mut store, generation, base) = two_seconds_on_time("pcm:step");
        // Late blocks are held until they span the 50 ms confirmation window.
        for index in 200..204 {
            ingest_at(&mut store, "pcm:step", base, index, 8).unwrap();
            assert_eq!(store.head("pcm:step").unwrap().frame, 16_000, "block {index} held");
        }
        ingest_at(&mut store, "pcm:step", base, 204, 8).unwrap();
        let head = store.head("pcm:step").unwrap();
        assert_eq!(head.frame, 16_400, "all held blocks are kept on the new timeline");
        assert_eq!(store.inventory(head.at)[0].gaps, 1);
        let after = store.keep("pcm:step", generation, 0.05, head.at).unwrap();
        assert_eq!(after.window.start_frame, 16_000, "the gap sits before the first late block");
        let crossing = store.keep("pcm:step", generation, 0.06, head.at).unwrap_err();
        assert!(crossing.contains("gap"), "{crossing}");
        // The new timeline sits at the step, not at the first block's latency.
        let first = store.capture_time_at_frame("pcm:step", 16_000).unwrap();
        let truth = base + Duration::from_millis(1_000 + 2_000 + 8);
        assert!(signed_ns(first, truth).abs() < 1e6, "{}", signed_ns(first, truth));
    }

    #[test]
    fn a_held_run_inside_the_window_resolves_as_stalls() {
        let (mut store, generation, base) = two_seconds_on_time("pcm:stalls");
        for index in 200..203 {
            ingest_at(&mut store, "pcm:stalls", base, index, 8).unwrap();
        }
        ingest_at(&mut store, "pcm:stalls", base, 203, 0).unwrap();
        let head = store.head("pcm:stalls").unwrap();
        assert_eq!(head.frame, 16_320);
        assert_eq!(store.inventory(head.at)[0].gaps, 0);
        assert!(store.keep("pcm:stalls", generation, 1.0, head.at).is_ok());
        let held = store.capture_time_at_frame("pcm:stalls", 16_080).unwrap();
        let truth = base + Duration::from_millis(1_000 + 2_010);
        assert!(signed_ns(held, truth).abs() < 1e6, "held blocks are timed by the model");
    }

    #[test]
    fn an_early_block_is_a_backward_jump_with_or_without_a_model() {
        // Earlier than the model by more than T, even across a frame jump.
        let (mut store, _, base) = two_seconds_on_time("pcm:early-jump");
        let error = ingest_at(&mut store, "pcm:early-jump", base, 203, -8).unwrap_err();
        assert!(error.contains("moved backward"), "{error}");
        // With no model after loss: earlier than the last committed end by
        // more than T.
        let (mut store, _, base) = two_seconds_on_time("pcm:early-loss");
        store.mark_loss_with_frames("pcm:early-loss", base, 80);
        let error = ingest_at(&mut store, "pcm:early-loss", base, 201, -30).unwrap_err();
        assert!(error.contains("moved backward"), "{error}");
        // Out-of-order observations within T of the model are jitter.
        let (mut store, _, base) = two_seconds_on_time("pcm:jitter");
        ingest_at(&mut store, "pcm:jitter", base, 200, 4).unwrap();
        ingest_at(&mut store, "pcm:jitter", base, 201, -4).unwrap();
        assert_eq!(store.inventory(base)[0].gaps, 0);
        assert_eq!(store.head("pcm:jitter").unwrap().frame, 16_160);
    }

    #[test]
    fn a_backward_drift_in_the_first_bucket_is_caught() {
        // Each block 4 ms earlier than the last relative to nominal: within T
        // of the running minimum, but 8 ms before the anchor by the second.
        let base = Instant::now();
        let mut store = PcmHistoryStore::default();
        store.watch_started("pcm:drift", format(8_000), base).unwrap();
        ingest_at(&mut store, "pcm:drift", base, 0, 8).unwrap();
        ingest_at(&mut store, "pcm:drift", base, 1, 4).unwrap();
        let error = ingest_at(&mut store, "pcm:drift", base, 2, 0).unwrap_err();
        assert!(error.contains("moved backward"), "{error}");
    }

    #[test]
    fn a_block_overlapping_a_held_run_is_refused_and_loss_is_exact() {
        let (mut store, _, base) = two_seconds_on_time("pcm:overlap");
        ingest_at(&mut store, "pcm:overlap", base, 200, 8).unwrap();
        let frame = 16_040u64;
        let observed = base + Duration::from_millis(1_000 + 2_005);
        let error = store
            .ingest_block_at(
                "pcm:overlap",
                frame,
                1,
                observed,
                PcmSamples::F32(vec![0.0; 80]),
                observed + Duration::from_millis(20),
            )
            .unwrap_err();
        assert!(error.contains("frame position moved backward"), "{error}");
        let observed = base + Duration::from_millis(1_000 + 2_015);
        store
            .ingest_block_at(
                "pcm:overlap",
                16_120,
                1,
                observed,
                PcmSamples::F32(vec![0.0; 80]),
                observed + Duration::from_millis(20),
            )
            .unwrap();
        let status = store.inventory(observed)[0].clone();
        assert_eq!(status.lost_frames, 120, "frames 16000..16120 are missing: {status:?}");
    }

    #[test]
    fn known_loss_inside_a_held_run_is_never_bridged() {
        // Explicit loss mid-run, then a block back on the old timeline: the
        // held blocks must not resolve as stalls across the loss.
        let (mut store, generation, base) = two_seconds_on_time("pcm:bridge-loss");
        ingest_at(&mut store, "pcm:bridge-loss", base, 200, 8).unwrap();
        ingest_at(&mut store, "pcm:bridge-loss", base, 201, 8).unwrap();
        store.mark_loss_with_frames("pcm:bridge-loss", base, 0);
        ingest_at(&mut store, "pcm:bridge-loss", base, 202, 0).unwrap();
        let head = store.head("pcm:bridge-loss").unwrap();
        assert_eq!(head.frame, 16_240);
        let status = store.inventory(head.at)[0].clone();
        assert_eq!(status.lost_frames, 160, "both held blocks are lost: {status:?}");
        assert!(store.keep("pcm:bridge-loss", generation, 0.02, head.at).is_err(), "a keep reached across the loss");
        assert!(store.capture_time_at_frame("pcm:bridge-loss", 16_000).is_none());

        // A frame jump mid-run: the run ends unresolved, never joined.
        let (mut store, generation, base) = two_seconds_on_time("pcm:bridge-jump");
        ingest_at(&mut store, "pcm:bridge-jump", base, 200, 8).unwrap();
        ingest_at(&mut store, "pcm:bridge-jump", base, 201, 8).unwrap();
        ingest_at(&mut store, "pcm:bridge-jump", base, 203, 0).unwrap();
        let head = store.head("pcm:bridge-jump").unwrap();
        assert_eq!(head.frame, 16_320);
        let status = store.inventory(head.at)[0].clone();
        assert_eq!(status.lost_frames, 240, "held blocks and the jumped block are lost: {status:?}");
        assert!(store.keep("pcm:bridge-jump", generation, 0.02, head.at).is_err());
    }

    #[test]
    fn frame_gaps_early_blocks_loss_and_restarts_stay_immediate() {
        // An early block is a backward jump: refused at once.
        let (mut store, _, base) = two_seconds_on_time("pcm:early");
        let error = ingest_at(&mut store, "pcm:early", base, 200, -8).unwrap_err();
        assert!(error.contains("moved backward"), "{error}");
        assert!(store.head("pcm:early").is_none());
        assert_eq!(store.inventory(base)[0].gaps, 1);

        // A frame jump is a gap at that block.
        let (mut store, _, base) = two_seconds_on_time("pcm:jump");
        ingest_at(&mut store, "pcm:jump", base, 201, 0).unwrap();
        assert_eq!(store.head("pcm:jump").unwrap().frame, 16_160);
        assert_eq!(store.inventory(base)[0].gaps, 1);

        // An early block while another is quarantined is still a backward
        // jump, not a new anchor.
        let (mut store, _, base) = two_seconds_on_time("pcm:early-suspect");
        ingest_at(&mut store, "pcm:early-suspect", base, 200, 8).unwrap();
        let error = ingest_at(&mut store, "pcm:early-suspect", base, 201, -8).unwrap_err();
        assert!(error.contains("moved backward"), "{error}");
        assert!(store.head("pcm:early-suspect").is_none());
        let status = store.inventory(base)[0].clone();
        assert_eq!(status.lost_frames, 80, "the withheld block is counted lost: {status:?}");

        // Explicit loss while a block is quarantined: the head is dropped
        // and the suspect never joins the earlier coverage.
        let (mut store, generation, base) = two_seconds_on_time("pcm:loss");
        ingest_at(&mut store, "pcm:loss", base, 200, 8).unwrap();
        store.mark_loss_with_frames("pcm:loss", base, 80);
        assert!(store.head("pcm:loss").is_none());
        ingest_at(&mut store, "pcm:loss", base, 202, 8).unwrap();
        let head = store.head("pcm:loss").unwrap();
        assert!(store.keep("pcm:loss", generation, 0.05, head.at).is_err());

        // A restart discards a quarantined block with its generation.
        let (mut store, old, base) = two_seconds_on_time("pcm:restart");
        ingest_at(&mut store, "pcm:restart", base, 200, 8).unwrap();
        store.watch_stopped("pcm:restart", base, None);
        let stopped = store.inventory(base)[0].clone();
        assert_eq!(stopped.lost_frames, 80, "{stopped:?}");
        assert_eq!(stopped.lost, 1, "{stopped:?}");
        let new = store.watch_started("pcm:restart", format(8_000), base).unwrap();
        assert_ne!(new, old);
        assert!(store.head("pcm:restart").is_none());
        assert_eq!(store.inventory(base)[0].retained_frames, 0);
    }

    #[test]
    fn future_timestamp_rejection_does_not_prune_unrelated_sources() {
        let rate = 8_000u32;
        let format = format(rate);
        let base = Instant::now() - Duration::from_secs(5);
        let mut store = PcmHistoryStore::default();
        store.watch_started("pcm:a", format, base).unwrap();
        store.watch_started("pcm:b", format, base).unwrap();
        for address in ["pcm:a", "pcm:b"] {
            store
                .ingest_block(
                    address,
                    0,
                    1_000_000_000,
                    base,
                    PcmSamples::F32(vec![0.1; 800]),
                )
                .unwrap();
        }
        let before_b = store.inventory(base + Duration::from_millis(100))
            .into_iter()
            .find(|source| source.address == "pcm:b")
            .unwrap();
        assert_eq!(before_b.retained_frames, 800);
        assert!(before_b.head_epoch_ns.is_some());
        let future = Instant::now() + Duration::from_secs(120);
        let error = store
            .ingest_block(
                "pcm:a",
                800,
                9_000_000_000,
                future,
                PcmSamples::F32(vec![0.2; 800]),
            )
            .unwrap_err();
        assert!(error.contains("future"), "{error}");
        let after_b = store.inventory(base + Duration::from_millis(100))
            .into_iter()
            .find(|source| source.address == "pcm:b")
            .unwrap();
        assert_eq!(after_b.retained_frames, 800, "unrelated source must keep its retained ring");
        assert_eq!(after_b.lost, 0);
        assert_eq!(after_b.gaps, 0);
        assert!(after_b.head_epoch_ns.is_some());
        let a = store.inventory(base + Duration::from_millis(100))
            .into_iter()
            .find(|source| source.address == "pcm:a")
            .unwrap();
        assert!(a.lost >= 1);
        assert!(a.gaps >= 1);
    }

}
