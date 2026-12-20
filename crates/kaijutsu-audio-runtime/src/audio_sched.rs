//! PCM decoding, trim/gain and playback on a dedicated device thread.
//! The output is supervised: a lost or missing device is reopened when it
//! returns, and cues that come due without an output are dropped and counted.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::io::Cursor;
use std::time::{Duration, Instant};
use std::sync::{Arc, atomic::{AtomicBool, Ordering as AtomicOrdering}};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Player, Source, decoder::DecoderError};
use tracing::warn;

use kaijutsu_audio::{REF_STALE_MAX, StampAge, stamp_age};
use crate::devices::OutputTarget;
use crate::log_gate::{ErrorTally, TallyReporter};

/// One command the scheduler thread understands. Bevy systems never
/// construct these directly (see [`AudioSchedulerHandle`]'s convenience
/// methods) except in this crate's own tests, where asserting on a received
/// `SchedulerCmd` is how the dispatch logic in `audio.rs` gets checked
/// without a real rodio thread.
#[derive(Debug)]
pub(crate) enum SchedulerCmd {
    /// Decode + append right now — the play-now fast path, byte-for-byte
    /// parity with the pre-rodio `AudioPlayer` spawn (no trim, no gain, no
    /// heap round trip).
    PlayNow { bytes: Vec<u8> },
    /// Decode ahead of time, trim/gain, and fire at `deadline` (`<= now` fires ASAP).
    PlayAt {
        bytes: Vec<u8>,
        deadline: Instant,
        src_offset: Option<Duration>,
        src_len: Option<Duration>,
        gain_db: f64,
    },
    /// Transport stop/pause (`RENDER_FLUSH_MIME`): drop every pending sound
    /// and silence every sounding one.
    Flush,
}

/// The Bevy-side handle: a cheap `Sender` clone. Systems call
/// [`Self::play_now`]/[`Self::play_at`]/[`Self::flush`] rather than building
/// a [`SchedulerCmd`] themselves, so the wire shape stays an implementation
/// detail this module can change freely.
pub(crate) struct AudioSchedulerHandle {
    tx: Sender<SchedulerCmd>,
}

impl AudioSchedulerHandle {
    /// Play-now parity: decode + append immediately, no trim, no gain.
    pub(crate) fn play_now(&self, bytes: Vec<u8>) {
        // A closed receiver only means the scheduler thread is gone (app
        // shutting down) — never a reason to panic a render-cue frame.
        let _ = self.tx.send(SchedulerCmd::PlayNow { bytes });
    }

    /// Schedule playback at `deadline`, with optional source-range trim and gain.
    pub(crate) fn play_at(
        &self,
        bytes: Vec<u8>,
        deadline: Instant,
        src_offset: Option<Duration>,
        src_len: Option<Duration>,
        gain_db: f64,
    ) {
        let _ = self.tx.send(SchedulerCmd::PlayAt {
            bytes,
            deadline,
            src_offset,
            src_len,
            gain_db,
        });
    }

    /// Transport stop/pause: drop every pending sound, silence every
    /// sounding one.
    pub(crate) fn flush(&self) {
        let _ = self.tx.send(SchedulerCmd::Flush);
    }
}

/// The output the device supervisor wants, and what the scheduler made of it.
/// The supervisor writes `desired`; the scheduler thread alone opens, drops
/// and reports the stream.
pub(crate) struct OutputControl {
    desired: std::sync::Mutex<Option<OutputTarget>>,
    status: std::sync::Mutex<OutputStatus>,
    /// The output whose card the supervisor has cleared of open inputs.
    /// Some USB interfaces fail when playback starts while their capture
    /// runs (the bluebox wedges or drops off the bus), so a device output is
    /// opened only when this names it exactly. The grant names its target so
    /// it can never be spent on another card. The scheduler withdraws it when
    /// it drops that target's stream (inputs may have reopened meanwhile);
    /// `want` withdraws it when the target changes.
    cleared_for: std::sync::Mutex<Option<OutputTarget>>,
    /// Exactly what is open now, card index included.
    open: std::sync::Mutex<Option<OutputTarget>>,
}

/// How the output stands, for inventory and logs.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct OutputStatus {
    /// `none` (no preferred output present), `waiting` (for the card's
    /// inputs to close), `opening`, `open` or `retrying`.
    pub state: &'static str,
    /// The stable name of the output wanted now: `system` or `<card id>:<device>`.
    pub device: Option<String>,
    /// Streams opened since start; each loss and reopen adds one.
    pub opens: u64,
    /// Failed opens of the current output since it last opened.
    pub attempts: u32,
    /// The last open failure or stream error.
    pub error: Option<String>,
    /// Cues dropped because no output was open when they came due.
    pub dropped_cues: u64,
    /// The open stream's format, for a producer that prepares media to
    /// match it; `None` while no stream is open or a test device says none.
    pub format: Option<OutputFormat>,
}

/// An open output stream's format.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct OutputFormat {
    pub sample_rate: u32,
    pub channels: u16,
    /// cpal's name for the sample format the stream runs in: `f32`, `i16`.
    pub sample_format: String,
}

impl Default for OutputStatus {
    fn default() -> Self {
        Self { state: "none", device: None, opens: 0, attempts: 0, error: None, dropped_cues: 0, format: None }
    }
}

impl OutputControl {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self { desired: Default::default(), status: Default::default(), cleared_for: Default::default(), open: Default::default() })
    }

    /// Ask for `target`. Asking for the output already wanted changes nothing.
    pub(crate) fn want(&self, target: Option<OutputTarget>) {
        let mut desired = self.desired.lock().expect("output control lock poisoned");
        if *desired != target {
            *self.cleared_for.lock().expect("output control lock poisoned") = None;
            *desired = target;
        }
    }

    /// The supervisor has closed the inputs on `target`'s card.
    pub(crate) fn set_card_clear(&self, target: OutputTarget) {
        *self.cleared_for.lock().expect("output control lock poisoned") = Some(target);
    }

    /// `target`'s card is clear for its playback to start.
    pub(crate) fn card_clear_for(&self, target: &OutputTarget) -> bool {
        self.cleared_for.lock().expect("output control lock poisoned").as_ref() == Some(target)
    }

    fn withdraw_clear(&self, target: &OutputTarget) {
        let mut cleared = self.cleared_for.lock().expect("output control lock poisoned");
        if cleared.as_ref() == Some(target) { *cleared = None; }
    }

    /// `target` itself is open (same card index), so the inputs on its card
    /// may open.
    pub(crate) fn is_open(&self, target: &OutputTarget) -> bool {
        self.open.lock().expect("output control lock poisoned").as_ref() == Some(target)
    }

    fn set_open(&self, target: Option<OutputTarget>) {
        *self.open.lock().expect("output control lock poisoned") = target;
    }

    pub(crate) fn wanted(&self) -> Option<OutputTarget> {
        self.desired.lock().expect("output control lock poisoned").clone()
    }

    pub(crate) fn status(&self) -> OutputStatus {
        self.status.lock().expect("output control lock poisoned").clone()
    }

    /// Stand in for the scheduler in supervisor tests.
    #[cfg(test)]
    pub(crate) fn mark_open_for_test(&self) {
        self.set_state_for_test("open");
    }

    #[cfg(test)]
    pub(crate) fn set_state_for_test(&self, state: &'static str) {
        let device = self.wanted().map(|t| t.key());
        self.set_open(if state == "open" { self.wanted() } else { None });
        self.update(|s| { s.state = state; s.device = device; });
    }

    fn update(&self, f: impl FnOnce(&mut OutputStatus)) {
        f(&mut self.status.lock().expect("output control lock poisoned"));
    }
}

/// An open output: anything with a mixer to play into. Tests use a mixer
/// with no device behind it.
pub(crate) trait OutputDevice: Send {
    fn mixer(&self) -> &rodio::mixer::Mixer;
    fn format(&self) -> Option<OutputFormat> { None }
}

/// A device stream and the format it was opened in.
struct OpenedSink {
    sink: MixerDeviceSink,
    format: Option<OutputFormat>,
}

impl OutputDevice for OpenedSink {
    fn mixer(&self) -> &rodio::mixer::Mixer { self.sink.mixer() }
    fn format(&self) -> Option<OutputFormat> { self.format.clone() }
}

/// Where one open stream reports errors. A fresh pair per open, so a dying
/// stream's late errors never mark its replacement failed.
#[derive(Clone)]
pub(crate) struct StreamErrors {
    failed: Arc<AtomicBool>,
    tally: Arc<ErrorTally<cpal::StreamError>>,
}

impl StreamErrors {
    pub(crate) fn new() -> Self { Self { failed: Arc::new(AtomicBool::new(false)), tally: Arc::new(ErrorTally::new()) } }
    fn failed(&self) -> bool { self.failed.load(AtomicOrdering::Acquire) }
}

/// Opens one output. It runs on a short-lived thread, so a slow ALSA open
/// never stalls the scheduler and the stream's worker never inherits the
/// scheduler's real-time priority.
pub(crate) type OutputOpener =
    Arc<dyn Fn(&OutputTarget, StreamErrors) -> Result<Box<dyn OutputDevice>, String> + Send + Sync>;

/// Start the scheduler. It plays through whatever `control` asks for, and
/// keeps running with no output: cues that come due then are dropped and counted.
pub(crate) fn spawn(control: Arc<OutputControl>, priority: u8) -> Result<(AudioSchedulerHandle, std::thread::JoinHandle<Result<(), String>>), String> {
    spawn_with(control, priority, Arc::new(open_output))
}

pub(crate) fn spawn_with(control: Arc<OutputControl>, priority: u8, opener: OutputOpener) -> Result<(AudioSchedulerHandle, std::thread::JoinHandle<Result<(), String>>), String> {
    let (tx, rx) = unbounded();
    let join = std::thread::Builder::new()
        .name("kaijutsu-audio-sched".into())
        .spawn(move || {
            if let Err(e) = crate::scheduling::set_priority(priority) {
                warn!("{e}; continuing at the current scheduling priority");
            }
            run(rx, control, opener)
        }).map_err(|e| e.to_string())?;
    Ok((AudioSchedulerHandle { tx }, join))
}

/// First retry after a failed open or a lost stream; doubles up to
/// [`REOPEN_MAX`]. Short, because a rack device that was just switched on
/// often refuses its first open.
const REOPEN_MIN: Duration = Duration::from_millis(500);
const REOPEN_MAX: Duration = Duration::from_secs(10);

/// A stream open this long has recovered: its next loss starts the backoff
/// over. A stream lost sooner keeps backing off, so a device that opens and
/// dies at once is not reopened twice a second forever.
pub(crate) const STABLE_AFTER: Duration = Duration::from_secs(10);

/// An output open still running after this is abandoned and retried. ALSA
/// can hold an open for seconds on a half-enumerated USB device.
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn reopen_delay(attempts: u32) -> Duration {
    REOPEN_MIN.saturating_mul(1u32 << attempts.min(5)).min(REOPEN_MAX)
}

pub(crate) fn open_output(target: &OutputTarget, errors: StreamErrors) -> Result<Box<dyn OutputDevice>, String> {
    use cpal::traits::{DeviceTrait, HostTrait};
    let host = cpal::default_host();
    let (device, rate) = match target {
        OutputTarget::Device(endpoint) => {
            let id = endpoint.cpal_id();
            let device = host.output_devices().map_err(|e| e.to_string())?
                .find(|d| d.id().is_ok_and(|found| found.to_string() == id))
                .ok_or_else(|| format!("audio output {} ({id}) is not listed", endpoint.key()))?;
            (device, endpoint.playback_rate())
        }
        OutputTarget::System => (host.default_output_device().ok_or("no system audio output")?, crate::devices::PREFERRED_RATE),
    };
    let mut builder = DeviceSinkBuilder::from_device(device.clone()).map_err(|e| e.to_string())?;
    let mut format = None;
    if let Ok(default) = device.default_output_config() {
        let ranges = device.supported_output_configs().map(|r| r.collect::<Vec<_>>()).unwrap_or_default();
        let config = crate::devices::choose_config(ranges, default.clone(), rate).ok_or_else(|| format!(
            "audio output {} offers no f32 or i16 config at {rate} Hz (default {default:?})", target.key()))?;
        format = Some(OutputFormat {
            sample_rate: config.sample_rate(),
            channels: config.channels(),
            sample_format: config.sample_format().to_string(),
        });
        builder = builder.with_supported_config(&config);
    }
    let sink = builder
        .with_error_callback(move |error| {
            // cpal calls this on every failed poll: count only, the owner logs.
            errors.tally.record(error);
            errors.failed.store(true, AtomicOrdering::Release);
        })
        .open_stream().map_err(|e| format!("cannot open audio output {}: {e}", target.key()))?;
    // Closing is routine here (loss, retarget, shutdown) and logged by the
    // scheduler; rodio's own drop notice goes to stderr.
    let mut sink = sink;
    sink.log_on_drop(false);
    Ok(Box::new(OpenedSink { sink, format }))
}

// ── Backdating (mirrors midi.rs::backdate_events, collapsed to one sound) ──

/// Re-anchor `lead` against how old the cue actually is on receipt — the
/// same ladder as `midi.rs::backdate_events`, collapsed to a single
/// go/no-go/when decision (a scheduled sound has no event list to partially
/// drop, unlike a phrase of MIDI events):
///
/// - `epoch_ns == 0` (unstamped), or a stamp from the future (clock skew):
///   `lead` at face value — `Some(lead)`.
/// - otherwise: `deficit = age.saturating_sub(lead)`; `deficit >
///   REF_STALE_MAX` rejects the WHOLE cue (`None`) rather than firing
///   arbitrarily late; otherwise `lead' = lead.saturating_sub(age)` — the
///   lead absorbs whatever age it can and clamps at zero (play now) once
///   fully spent.
pub(crate) fn backdated_lead(lead: Duration, epoch_ns: u64, now_epoch_ns: u64) -> Option<Duration> {
    let StampAge::Age(age) = stamp_age(epoch_ns, now_epoch_ns) else {
        return Some(lead); // unstamped or future-stamped: old behavior verbatim
    };
    let deficit = age.saturating_sub(lead);
    if deficit > REF_STALE_MAX {
        return None; // way too stale to trust even partially
    }
    Some(lead.saturating_sub(age))
}

/// [`backdated_lead`] anchored into the caller's `Instant` domain — what a
/// Bevy system sends as `SchedulerCmd::PlayAt::deadline`. `now` is passed in
/// (never read internally), so this stays pure and unit-testable.
pub(crate) fn effective_deadline(
    now: Instant,
    lead: Duration,
    epoch_ns: u64,
    now_epoch_ns: u64,
) -> Option<Instant> {
    backdated_lead(lead, epoch_ns, now_epoch_ns).map(|lead| now + lead)
}

/// dB → linear amplitude multiplier (`10^(dB/20)`; `0.0` dB == unity gain).
pub(crate) fn db_to_linear(gain_db: f64) -> f64 {
    10f64.powf(gain_db / 20.0)
}

// ── Skip-loud gate on late CAS-resolved cues ──────────────────────────────

/// Max lateness past a backdated deadline before a stamped CAS cue is dropped loud
/// (absorbs scheduler wakeup slop, not fetch latency).
pub(crate) const GRACE: Duration = Duration::from_millis(100);

/// Pure verdict for whether a CAS-resolved sound should still fire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeadlineDecision {
    Fire,
    DropLate { late_by: Duration },
}

/// Stamped (`epoch_ns != 0`) CAS cues drop loud past `deadline + GRACE`;
/// unstamped cues (`kj play`) always fire.
pub(crate) fn decide_deadline(deadline: Instant, stamped: bool, now: Instant) -> DeadlineDecision {
    if !stamped {
        return DeadlineDecision::Fire;
    }
    let late_by = now.saturating_duration_since(deadline);
    if late_by > GRACE {
        DeadlineDecision::DropLate { late_by }
    } else {
        DeadlineDecision::Fire
    }
}

// ── The pending queue: deadline-ordered, payload-agnostic ──────────────────

/// One pending scheduled sound, min-ordered by `deadline` (earliest first)
/// atop std's max-heap `BinaryHeap`, with a monotonic `seq` tie-break so
/// same-instant entries fire in arrival order. Generic over the payload so
/// the ordering/drain logic is unit-testable with a dummy payload — no rodio
/// `Source`, no audio device, anywhere near those tests.
struct Scheduled<T> {
    deadline: Instant,
    seq: u64,
    payload: T,
}

impl<T> PartialEq for Scheduled<T> {
    fn eq(&self, other: &Self) -> bool {
        self.deadline == other.deadline && self.seq == other.seq
    }
}
impl<T> Eq for Scheduled<T> {}
impl<T> PartialOrd for Scheduled<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl<T> Ord for Scheduled<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reversed: BinaryHeap is a max-heap, so flipping the comparison
        // (deadline, then the seq tie-break) makes `.peek()`/`.pop()` return
        // the EARLIEST-arriving entry instead of the latest.
        other
            .deadline
            .cmp(&self.deadline)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

/// Pop every entry whose deadline has arrived (`<= now`), earliest first,
/// leaving the rest in `heap`. Pure — no clock read, no I/O — so it's
/// unit-testable with a dummy payload and hand-picked `Instant`s.
fn drain_ready<T>(heap: &mut BinaryHeap<Scheduled<T>>, now: Instant) -> Vec<T> {
    let mut ready = Vec::new();
    while matches!(heap.peek(), Some(top) if top.deadline <= now) {
        ready.push(heap.pop().expect("just peeked Some").payload);
    }
    ready
}

// ── Decode + trim + gain (needs no audio device — just bytes) ─────────────

// rodio 0.21+ fixed `Source`'s associated `Item` to `Sample` (`f32` unless
// the `64bit` feature is on, which this crate doesn't enable) — `Decoder`
// no longer yields `i16` like it did under 0.20, and the `Source` trait
// itself is no longer generic over the sample type, so there is nothing to
// name here beyond `Send`.
type BoxedSource = Box<dyn Source + Send>;

/// Decode `bytes` and apply clip trim/gain ahead of the deadline.
fn build_source(
    bytes: Vec<u8>,
    src_offset: Option<Duration>,
    src_len: Option<Duration>,
    gain_db: f64,
) -> Result<BoxedSource, DecoderError> {
    let decoder = Decoder::new(Cursor::new(bytes))?;
    let gain = db_to_linear(gain_db) as f32;
    let source: BoxedSource = match (src_offset, src_len) {
        (None, None) => Box::new(decoder.amplify(gain)),
        (Some(off), None) => Box::new(decoder.skip_duration(off).amplify(gain)),
        (None, Some(len)) => Box::new(decoder.take_duration(len).amplify(gain)),
        (Some(off), Some(len)) => {
            Box::new(decoder.skip_duration(off).take_duration(len).amplify(gain))
        }
    };
    Ok(source)
}

// ── The thread body ─────────────────────────────────────────────────────

/// Play `source` through the open output, tracked in `live` so `Flush` can
/// stop it. With no output the cue is dropped and counted: it does not wait
/// for a device, because a cue played after its time is a wrong note.
fn fire(source: BoxedSource, output: Option<&dyn OutputDevice>, live: &mut Vec<Player>, dropped: &mut u64) {
    let Some(device) = output else {
        *dropped += 1;
        return;
    };
    let player = Player::connect_new(device.mixer());
    player.append(source);
    live.push(player);
}

/// Apply one command against the scheduler's state. Pure enough to unit-test
/// with `output: None` — the decode/heap/flush bookkeeping never touches
/// rodio's device-dependent bits unless `output` is `Some`.
fn handle_cmd(
    cmd: SchedulerCmd,
    output: Option<&dyn OutputDevice>,
    pending: &mut BinaryHeap<Scheduled<BoxedSource>>,
    live: &mut Vec<Player>,
    next_seq: &mut u64,
    dropped: &mut u64,
) {
    match cmd {
        SchedulerCmd::PlayNow { bytes } => match build_source(bytes, None, None, 0.0) {
            Ok(source) => fire(source, output, live, dropped),
            Err(e) => warn!("kaijutsu-audio-sched: play-now decode failed, dropping the cue: {e}"),
        },
        SchedulerCmd::PlayAt {
            bytes,
            deadline,
            src_offset,
            src_len,
            gain_db,
        } => {
            match build_source(bytes, src_offset, src_len, gain_db) {
                Ok(source) => {
                    if deadline <= Instant::now() {
                        // Already due (a zero backdated lead, or a CAS fetch
                        // that ran past its original deadline) — fire now
                        // rather than round-trip the heap for nothing.
                        fire(source, output, live, dropped);
                    } else {
                        *next_seq += 1;
                        pending.push(Scheduled {
                            deadline,
                            seq: *next_seq,
                            payload: source,
                        });
                    }
                }
                Err(e) => {
                    warn!("kaijutsu-audio-sched: scheduled decode failed, dropping the cue: {e}")
                }
            }
        }
        SchedulerCmd::Flush => {
            pending.clear();
            for player in live.drain(..) {
                player.stop();
            }
        }
    }
}

type OpenResult = Result<(Box<dyn OutputDevice>, StreamErrors), String>;

/// The open stream and the attempt to replace it. Owned by the scheduler
/// thread; the opener thread only builds a stream and hands it back.
struct Supervised {
    control: Arc<OutputControl>,
    opener: OutputOpener,
    /// The output being played or opened. `None` until the supervisor asks.
    target: Option<OutputTarget>,
    output: Option<(Box<dyn OutputDevice>, StreamErrors, TallyReporter<cpal::StreamError>)>,
    /// The open in flight and when it started.
    opening: Option<(Receiver<OpenResult>, Instant)>,
    /// When the current stream opened.
    opened_at: Option<Instant>,
    retry_at: Instant,
    attempts: u32,
    dropped_reported: u64,
}

impl Supervised {
    fn device(&self) -> Option<&dyn OutputDevice> {
        self.output.as_ref().map(|(device, _, _)| device.as_ref())
    }

    /// Drop the stream and every cue that was meant for it. After an outage
    /// the pending cues are past due; firing them on reopen would play a
    /// burst of stale notes.
    fn close(&mut self, pending: &mut BinaryHeap<Scheduled<BoxedSource>>, live: &mut Vec<Player>, dropped: &mut u64) {
        *dropped += pending.len() as u64;
        pending.clear();
        for player in live.drain(..) {
            player.stop();
        }
        if let Some((_, errors, mut reporter)) = self.output.take() {
            self.control.set_open(None);
            self.control.update(|s| s.format = None);
            if !errors.failed() { reporter.finish(Instant::now()); }
            // The card's inputs may have reopened while this stream played:
            // its next open waits for the supervisor to clear it again. A
            // grant for a new target stands.
            if let Some(target) = &self.target { self.control.withdraw_clear(target); }
        }
        self.opened_at = None;
    }

    /// One supervision step: notice a lost stream or a new target, collect
    /// a finished open, start the next one when its backoff has passed.
    fn step(&mut self, now: Instant, pending: &mut BinaryHeap<Scheduled<BoxedSource>>, live: &mut Vec<Player>, dropped: &mut u64) {
        if let Some((_, errors, reporter)) = &mut self.output {
            if errors.failed() {
                // Read the cause before any poll: a poll takes it to log it.
                let cause = errors.tally.take_first().map(|e| e.to_string())
                    .or_else(|| reporter.first().map(str::to_string))
                    .unwrap_or_else(|| "unknown error".into());
                let count = errors.tally.count();
                let stable = self.opened_at.is_some_and(|at| now.duration_since(at) >= STABLE_AFTER);
                self.attempts = if stable { 0 } else { self.attempts.saturating_add(1) };
                let delay = reopen_delay(self.attempts);
                if self.attempts == 0 || self.attempts.is_multiple_of(5) {
                    let key = self.target.as_ref().map(OutputTarget::key).unwrap_or_default();
                    tracing::error!(output = key, errors = count, attempts = self.attempts, retry_in_ms = delay.as_millis() as u64,
                        "audio output lost: {cause}; reopening");
                }
                self.close(pending, live, dropped);
                self.retry_at = now + delay;
                let attempts = self.attempts;
                self.control.update(|s| { s.state = "retrying"; s.attempts = attempts; s.error = Some(cause); });
            } else {
                reporter.poll(now);
                if self.attempts > 0 && self.opened_at.is_some_and(|at| now.duration_since(at) >= STABLE_AFTER) {
                    self.attempts = 0;
                    self.control.update(|s| s.attempts = 0);
                }
            }
        }
        let wanted = self.control.wanted();
        if wanted != self.target {
            if let Some(old) = &self.target {
                tracing::info!(from = old.key(), to = wanted.as_ref().map(OutputTarget::key), "audio output changing");
            }
            self.close(pending, live, dropped);
            // An open in flight is for the old target; its result is dropped.
            self.opening = None;
            self.target = wanted;
            self.attempts = 0;
            self.retry_at = now;
            let device = self.target.as_ref().map(OutputTarget::key);
            let state = if self.target.is_some() { "opening" } else { "none" };
            self.control.update(|s| { s.state = state; s.device = device; s.attempts = 0; s.error = None; });
        }
        if let Some((rx, started)) = &self.opening {
            match rx.try_recv() {
                Err(crossbeam_channel::TryRecvError::Empty) if now.duration_since(*started) >= OPEN_TIMEOUT => {
                    // The opener thread is left to finish; its result is dropped.
                    self.opening = None;
                    self.failed_open(now, format!("audio output did not open within {} s", OPEN_TIMEOUT.as_secs()));
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {}
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.opening = None;
                    self.failed_open(now, "output opener thread died".into());
                }
                Ok(Ok((device, errors))) => {
                    self.opening = None;
                    let key = self.target.as_ref().map(OutputTarget::key).unwrap_or_default();
                    tracing::info!(output = key, "audio output open");
                    let reporter = TallyReporter::new("audio output stream", errors.tally.clone());
                    let format = device.format();
                    self.output = Some((device, errors, reporter));
                    self.control.set_open(self.target.clone());
                    self.opened_at = Some(now);
                    // `attempts` stays until the stream proves stable.
                    self.control.update(|s| { s.state = "open"; s.opens += 1; s.error = None; s.format = format; });
                }
                Ok(Err(error)) => {
                    self.opening = None;
                    self.failed_open(now, error);
                }
            }
        }
        let card_ready = match &self.target {
            Some(target @ OutputTarget::Device(_)) => self.control.card_clear_for(target),
            _ => true,
        };
        if self.output.is_none() && self.opening.is_none() && now >= self.retry_at && !card_ready {
            self.control.update(|s| s.state = "waiting");
        }
        if self.output.is_none() && self.opening.is_none() && now >= self.retry_at && card_ready
            && let Some(target) = self.target.clone()
        {
            self.control.update(|s| if s.state == "waiting" { s.state = "opening" });
            let (tx, rx) = crossbeam_channel::bounded(1);
            let opener = self.opener.clone();
            let spawned = std::thread::Builder::new().name("kaijutsu-audio-open".into()).spawn(move || {
                crate::scheduling::normal_priority();
                let errors = StreamErrors::new();
                let _ = tx.send(opener(&target, errors.clone()).map(|device| (device, errors)));
            });
            match spawned {
                Ok(_) => self.opening = Some((rx, now)),
                Err(e) => self.failed_open(now, format!("cannot start the output opener: {e}")),
            }
        }
        if *dropped != self.dropped_reported {
            if self.dropped_reported == 0 || *dropped / 100 != self.dropped_reported / 100 {
                tracing::warn!(dropped = *dropped, "audio cues dropped while no output was open");
            }
            self.dropped_reported = *dropped;
            let total = *dropped;
            self.control.update(|s| s.dropped_cues = total);
        }
    }

    fn failed_open(&mut self, now: Instant, error: String) {
        self.attempts = self.attempts.saturating_add(1);
        let delay = reopen_delay(self.attempts);
        self.retry_at = now + delay;
        // The first failure and every fifth after it: a device that stays
        // busy for minutes logs a line a minute, not one per retry.
        if self.attempts == 1 || self.attempts.is_multiple_of(5) {
            tracing::warn!(attempts = self.attempts, retry_in_ms = delay.as_millis() as u64, "{error}");
        }
        let attempts = self.attempts;
        self.control.update(|s| { s.state = "retrying"; s.attempts = attempts; s.error = Some(error); });
    }
}

/// The scheduler thread's whole life: sleep until the next command or the
/// earliest pending deadline, fire what is due, and keep the output open.
/// `rx.recv_timeout` is the sleep; it wakes at least every 100 ms so a lost
/// stream or a new target is noticed promptly.
fn run(rx: Receiver<SchedulerCmd>, control: Arc<OutputControl>, opener: OutputOpener) -> Result<(), String> {
    let mut pending: BinaryHeap<Scheduled<BoxedSource>> = BinaryHeap::new();
    let mut live: Vec<Player> = Vec::new();
    let mut next_seq: u64 = 0;
    let mut dropped: u64 = 0;
    let mut out = Supervised {
        control, opener, target: None, output: None, opening: None, opened_at: None,
        retry_at: Instant::now(), attempts: 0, dropped_reported: 0,
    };

    loop {
        out.step(Instant::now(), &mut pending, &mut live, &mut dropped);
        // Opportunistic pruning: cheap, and keeps `live` from growing
        // unbounded across a long session.
        live.retain(|p| !p.empty());

        let wait = match pending.peek() {
            None => Duration::from_millis(100),
            Some(top) => top.deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(100)),
        };
        match rx.recv_timeout(wait) {
            Ok(cmd) => handle_cmd(cmd, out.device(), &mut pending, &mut live, &mut next_seq, &mut dropped),
            Err(RecvTimeoutError::Timeout) => {
                for source in drain_ready(&mut pending, Instant::now()) {
                    fire(source, out.device(), &mut live, &mut dropped);
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                out.close(&mut pending, &mut live, &mut dropped);
                return Ok(());
            }
        }
    }
}

// ── Test-only channel access (audio.rs's tests assert on sent commands) ───

#[cfg(test)]
pub(crate) fn test_handle() -> (AudioSchedulerHandle, Receiver<SchedulerCmd>) {
    let (tx, rx) = unbounded();
    (AudioSchedulerHandle { tx }, rx)
}

/// A real, decodable WAV for tests: 100 ms of a 440 Hz sine, mono 16-bit PCM
/// at 8 kHz, built in memory so the tests run the same on every host.
#[cfg(test)]
pub(crate) fn test_wav_bytes() -> Vec<u8> {
    const SAMPLE_RATE: u32 = 8_000;
    const NUM_SAMPLES: u32 = SAMPLE_RATE / 10;
    let data_size = NUM_SAMPLES * 2;
    let mut wav = Vec::with_capacity(44 + data_size as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_size).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_size.to_le_bytes());
    for n in 0..NUM_SAMPLES {
        let phase = 2.0 * std::f64::consts::PI * 440.0 * n as f64 / SAMPLE_RATE as f64;
        wav.extend_from_slice(&((phase.sin() * 8_000.0) as i16).to_le_bytes());
    }
    wav
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── backdated_lead: mirrors midi.rs::backdate_events's own suite ──────

    /// Stamp `epoch_ns` as `age` old, in the u64-ns wallclock domain.
    fn aged(epoch_ns: u64, age: Duration) -> u64 {
        epoch_ns + age.as_nanos() as u64
    }

    const EPOCH: u64 = 1_000_000_000; // arbitrary non-zero "emission instant"

    #[test]
    fn fresh_cue_shrinks_lead_by_its_age() {
        let lead = Duration::from_millis(300);
        let now_epoch_ns = aged(EPOCH, Duration::from_millis(120));
        assert_eq!(
            backdated_lead(lead, EPOCH, now_epoch_ns),
            Some(Duration::from_millis(180))
        );
    }

    #[test]
    fn age_equal_to_lead_is_the_fresh_boundary_not_the_late_one() {
        let lead = Duration::from_millis(200);
        let now_epoch_ns = aged(EPOCH, Duration::from_millis(200));
        assert_eq!(
            backdated_lead(lead, EPOCH, now_epoch_ns),
            Some(Duration::ZERO),
            "lead fully consumed, but not via the late/reject branch"
        );
    }

    #[test]
    fn late_cue_clamps_lead_to_zero_rather_than_going_negative() {
        // age=350ms, lead=100ms -> deficit=250ms, well within REF_STALE_MAX.
        let lead = Duration::from_millis(100);
        let now_epoch_ns = aged(EPOCH, Duration::from_millis(350));
        assert_eq!(
            backdated_lead(lead, EPOCH, now_epoch_ns),
            Some(Duration::ZERO),
            "no lead left to spend once behind — play now, never negative"
        );
    }

    #[test]
    fn a_cue_stale_beyond_the_max_is_rejected_outright() {
        let lead = Duration::from_millis(50);
        let now_epoch_ns = aged(EPOCH, REF_STALE_MAX + Duration::from_millis(1) + lead);
        assert_eq!(
            backdated_lead(lead, EPOCH, now_epoch_ns),
            None,
            "a cue this stale is rejected whole, not fired arbitrarily late"
        );
    }

    #[test]
    fn a_cue_exactly_at_the_stale_boundary_is_still_accepted() {
        let lead = Duration::from_millis(50);
        let now_epoch_ns = aged(EPOCH, REF_STALE_MAX + lead); // deficit == REF_STALE_MAX exactly
        assert!(
            backdated_lead(lead, EPOCH, now_epoch_ns).is_some(),
            "exactly REF_STALE_MAX deficit is still accepted (boundary is inclusive)"
        );
    }

    #[test]
    fn an_unstamped_cue_passes_lead_through_verbatim() {
        let lead = Duration::from_millis(300);
        assert_eq!(
            backdated_lead(lead, 0, 999_999_999),
            Some(lead),
            "epoch_ns == 0 means unstamped — no age to backdate against"
        );
    }

    // ── effective_deadline ────────────────────────────────────────────────

    #[test]
    fn effective_deadline_anchors_the_backdated_lead_onto_now() {
        let now = Instant::now();
        let lead = Duration::from_millis(300);
        let now_epoch_ns = aged(EPOCH, Duration::from_millis(100));
        let deadline = effective_deadline(now, lead, EPOCH, now_epoch_ns).expect("not stale");
        assert_eq!(deadline, now + Duration::from_millis(200));
    }

    #[test]
    fn effective_deadline_is_none_when_the_cue_is_too_stale() {
        let now = Instant::now();
        let lead = Duration::from_millis(50);
        let now_epoch_ns = aged(EPOCH, REF_STALE_MAX + Duration::from_secs(1) + lead);
        assert!(effective_deadline(now, lead, EPOCH, now_epoch_ns).is_none());
    }

    // ── decide_deadline: R4's skip-loud gate ───────────────────────────────

    #[test]
    fn a_stamped_cue_past_grace_drops_late() {
        let deadline = Instant::now();
        let now = deadline + GRACE + Duration::from_millis(1);
        assert_eq!(
            decide_deadline(deadline, true, now),
            DeadlineDecision::DropLate {
                late_by: GRACE + Duration::from_millis(1)
            },
            "a musically-placed cue more than GRACE late must drop, not fire"
        );
    }

    #[test]
    fn a_stamped_cue_on_time_fires() {
        let deadline = Instant::now();
        let now = deadline; // exactly on time
        assert_eq!(
            decide_deadline(deadline, true, now),
            DeadlineDecision::Fire,
            "on time (or early) always fires"
        );
    }

    #[test]
    fn a_stamped_cue_exactly_at_the_grace_boundary_still_fires() {
        let deadline = Instant::now();
        let now = deadline + GRACE; // exactly GRACE late — inclusive boundary
        assert_eq!(
            decide_deadline(deadline, true, now),
            DeadlineDecision::Fire,
            "exactly GRACE late is still accepted (boundary is inclusive)"
        );
    }

    #[test]
    fn an_unstamped_cue_always_fires_however_late() {
        // asap semantics (`kj play --cas`) — no musical placement to violate,
        // so lateness (even wildly past GRACE) never drops it.
        let deadline = Instant::now();
        let now = deadline + GRACE * 100;
        assert_eq!(
            decide_deadline(deadline, false, now),
            DeadlineDecision::Fire,
            "unstamped cues fire regardless of how late — asap semantics preserved"
        );
    }

    // ── db_to_linear ─────────────────────────────────────────────────────

    #[test]
    fn db_to_linear_is_unity_at_zero_db() {
        assert_eq!(db_to_linear(0.0), 1.0);
    }

    #[test]
    fn db_to_linear_matches_familiar_reference_points() {
        assert!(
            (db_to_linear(20.0) - 10.0).abs() < 1e-9,
            "20 dB is a 10x multiplier"
        );
        assert!(
            (db_to_linear(-20.0) - 0.1).abs() < 1e-9,
            "-20 dB is a 0.1x multiplier"
        );
    }

    // ── Scheduled/drain_ready: deadline-ordered, payload-agnostic ─────────

    #[test]
    fn drain_ready_pops_entries_at_or_before_now_in_deadline_order() {
        let base = Instant::now();
        let mut heap = BinaryHeap::new();
        // Pushed out of deadline order on purpose.
        heap.push(Scheduled {
            deadline: base + Duration::from_millis(30),
            seq: 2,
            payload: "c",
        });
        heap.push(Scheduled {
            deadline: base + Duration::from_millis(10),
            seq: 0,
            payload: "a",
        });
        heap.push(Scheduled {
            deadline: base + Duration::from_millis(20),
            seq: 1,
            payload: "b",
        });

        let now = base + Duration::from_millis(20);
        let ready = drain_ready(&mut heap, now);
        assert_eq!(
            ready,
            vec!["a", "b"],
            "earliest-first, only entries at/before now"
        );
        assert_eq!(heap.len(), 1, "the 30ms-out entry is still pending");
    }

    #[test]
    fn drain_ready_on_an_empty_heap_returns_nothing() {
        let mut heap: BinaryHeap<Scheduled<i32>> = BinaryHeap::new();
        assert!(drain_ready(&mut heap, Instant::now()).is_empty());
    }

    #[test]
    fn drain_ready_breaks_a_deadline_tie_by_arrival_order() {
        let same = Instant::now() + Duration::from_millis(5);
        let mut heap = BinaryHeap::new();
        heap.push(Scheduled {
            deadline: same,
            seq: 5,
            payload: "later-arrival",
        });
        heap.push(Scheduled {
            deadline: same,
            seq: 1,
            payload: "earlier-arrival",
        });
        assert_eq!(
            drain_ready(&mut heap, same),
            vec!["earlier-arrival", "later-arrival"]
        );
    }

    // ── build_source: decode + trim + gain, no device involved ────────────

    #[test]
    fn build_source_decodes_real_wav_bytes_with_no_trim_or_gain() {
        let bytes = test_wav_bytes();
        let source = build_source(bytes, None, None, 0.0).expect("real WAV decodes");
        // `channels()` returns `NonZero<u16>` as of rodio 0.21+ (was plain
        // `u16` under 0.20) — `.get()` to compare against a bare literal.
        assert!(source.channels().get() > 0);
    }

    #[test]
    fn build_source_applies_offset_and_length_trim_without_erroring() {
        let bytes = test_wav_bytes();
        let trimmed = build_source(
            bytes,
            Some(Duration::from_millis(10)),
            Some(Duration::from_millis(20)),
            -6.0,
        )
        .expect("decodes with trim + gain");
        assert!(trimmed.channels().get() > 0);
    }

    #[test]
    fn build_source_rejects_garbage_bytes_loudly_never_a_panic() {
        let garbage = vec![0u8; 16];
        assert!(
            build_source(garbage, None, None, 0.0).is_err(),
            "garbage bytes must fail to decode as a Result, never panic"
        );
    }

    // ── handle_cmd: the state machine, exercised with output: None ────────
    //
    // `output: None` never reaches `Player::connect_new`/`MixerDeviceSink` —
    // only `run`'s `DeviceSinkBuilder::open_default_sink()` call is
    // genuinely device-bound, so all of this is real coverage of the
    // decode/heap/flush bookkeeping without a device anywhere in the loop.

    #[test]
    fn play_now_with_no_device_decodes_but_plays_nothing() {
        let bytes = test_wav_bytes();
        let mut pending = BinaryHeap::new();
        let mut live = Vec::new();
        let mut seq = 0u64;
        handle_cmd(
            SchedulerCmd::PlayNow { bytes },
            None,
            &mut pending,
            &mut live,
            &mut seq,
            &mut 0,
        );
        assert!(pending.is_empty());
        assert!(
            live.is_empty(),
            "no device means no Sink to track, but must not panic"
        );
    }

    #[test]
    fn play_at_with_a_future_deadline_enqueues_rather_than_firing() {
        let bytes = test_wav_bytes();
        let mut pending = BinaryHeap::new();
        let mut live = Vec::new();
        let mut seq = 0u64;
        let deadline = Instant::now() + Duration::from_secs(60);
        handle_cmd(
            SchedulerCmd::PlayAt {
                bytes,
                deadline,
                src_offset: None,
                src_len: None,
                gain_db: 0.0,
            },
            None,
            &mut pending,
            &mut live,
            &mut seq,
            &mut 0,
        );
        assert_eq!(
            pending.len(),
            1,
            "a future deadline is enqueued, not fired immediately"
        );
    }

    #[test]
    fn play_at_with_a_past_deadline_fires_immediately_instead_of_enqueuing() {
        let bytes = test_wav_bytes();
        let mut pending = BinaryHeap::new();
        let mut live = Vec::new();
        let mut seq = 0u64;
        let deadline = Instant::now(); // already due
        handle_cmd(
            SchedulerCmd::PlayAt {
                bytes,
                deadline,
                src_offset: None,
                src_len: None,
                gain_db: 0.0,
            },
            None,
            &mut pending,
            &mut live,
            &mut seq,
            &mut 0,
        );
        assert!(
            pending.is_empty(),
            "an already-due deadline fires immediately rather than sitting in the heap"
        );
    }

    #[test]
    fn flush_clears_pending_and_stops_every_live_sink() {
        let bytes = test_wav_bytes();
        let mut pending = BinaryHeap::new();
        let mut live = Vec::new();
        let mut seq = 0u64;
        for _ in 0..2 {
            let deadline = Instant::now() + Duration::from_secs(60);
            handle_cmd(
                SchedulerCmd::PlayAt {
                    bytes: bytes.clone(),
                    deadline,
                    src_offset: None,
                    src_len: None,
                    gain_db: 0.0,
                },
                None,
                &mut pending,
                &mut live,
                &mut seq,
                &mut 0,
            );
        }
        assert_eq!(pending.len(), 2);
        handle_cmd(SchedulerCmd::Flush, None, &mut pending, &mut live, &mut seq, &mut 0);
        assert!(pending.is_empty(), "flush drops every pending sound");
        assert!(
            live.is_empty(),
            "no device ever populated `live` here, but flush must not panic"
        );
    }

    #[test]
    fn decode_failure_in_play_now_warns_rather_than_panicking() {
        let mut pending = BinaryHeap::new();
        let mut live = Vec::new();
        let mut seq = 0u64;
        handle_cmd(
            SchedulerCmd::PlayNow {
                bytes: vec![0u8; 4],
            },
            None,
            &mut pending,
            &mut live,
            &mut seq,
            &mut 0,
        );
        assert!(
            pending.is_empty(),
            "a decode failure never lands in the pending queue"
        );
    }

    // ── The genuinely device-bound edge ────────────────────────────────────

    /// Live device smoke test (needs a real audio output; `#[ignore]`d like
    /// `midi.rs`'s ALSA loopback tests, so CI stays green). Spawns the real
    /// scheduler thread, plays the pawlsa fixture now and on a short lead,
    /// then flushes — the only assertion CI can't make is "it sounded," so
    /// this just proves the whole path runs without panicking end to end.
    #[test]
    #[ignore = "needs a real audio output device; run manually (e.g. on the zorak runner)"]
    fn live_scheduler_thread_plays_and_flushes_without_panicking() {
        let bytes = test_wav_bytes();
        let control = OutputControl::new();
        control.want(Some(OutputTarget::System));
        let (handle, join) = spawn(control, 0).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        handle.play_now(bytes.clone());
        handle.play_at(
            bytes,
            Instant::now() + Duration::from_millis(200),
            None,
            None,
            -6.0,
        );
        std::thread::sleep(Duration::from_millis(400));
        handle.flush();
        std::thread::sleep(Duration::from_millis(50));
        drop(handle);
        join.join().unwrap().unwrap();
    }

    // ── Output supervision, with a fake opener ─────────────────────────────

    struct FakeDevice { mixer: rodio::mixer::Mixer, _source: rodio::mixer::MixerSource }

    impl OutputDevice for FakeDevice {
        fn mixer(&self) -> &rodio::mixer::Mixer { &self.mixer }
        fn format(&self) -> Option<OutputFormat> {
            Some(OutputFormat { sample_rate: 48_000, channels: 2, sample_format: "f32".into() })
        }
    }

    /// An opener that refuses while `refuse` is above zero and hands each
    /// opened stream's error flag to the test.
    #[derive(Clone, Default)]
    struct FakeOpener {
        refuse: Arc<std::sync::atomic::AtomicU32>,
        opened: Arc<std::sync::Mutex<Vec<(String, StreamErrors)>>>,
    }

    impl FakeOpener {
        fn opener(&self) -> OutputOpener {
            let fake = self.clone();
            Arc::new(move |target: &OutputTarget, errors: StreamErrors| {
                if fake.refuse.load(AtomicOrdering::SeqCst) > 0 {
                    fake.refuse.fetch_sub(1, AtomicOrdering::SeqCst);
                    return Err(format!("{} is busy", target.key()));
                }
                fake.opened.lock().unwrap().push((target.key(), errors));
                let (mixer, source) = rodio::mixer::mixer(
                    std::num::NonZero::new(2).unwrap(), std::num::NonZero::new(48_000).unwrap());
                Ok(Box::new(FakeDevice { mixer, _source: source }) as Box<dyn OutputDevice>)
            })
        }
        fn opens(&self) -> usize { self.opened.lock().unwrap().len() }
        fn fail_last(&self) {
            let opened = self.opened.lock().unwrap();
            let (_, errors) = opened.last().unwrap();
            errors.tally.record(cpal::StreamError::DeviceNotAvailable);
            errors.failed.store(true, AtomicOrdering::Release);
        }
    }

    fn supervised(fake: &FakeOpener, control: Arc<OutputControl>) -> Supervised {
        Supervised {
            control, opener: fake.opener(), target: None, output: None, opening: None, opened_at: None,
            retry_at: Instant::now(), attempts: 0, dropped_reported: 0,
        }
    }

    /// Step until `done` holds, as the run loop would; the opener runs on its
    /// own thread, so give it real time.
    fn step_until(out: &mut Supervised, pending: &mut BinaryHeap<Scheduled<BoxedSource>>, dropped: &mut u64, done: impl Fn(&Supervised) -> bool) {
        let mut live = Vec::new();
        let give_up = Instant::now() + Duration::from_secs(5);
        while !done(out) {
            assert!(Instant::now() < give_up, "supervision did not settle: {:?}", out.control.status());
            // The supervisor's half: the card has no inputs open.
            if let Some(target) = out.control.wanted() { out.control.set_card_clear(target); }
            out.step(Instant::now(), pending, &mut live, dropped);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn bluebox(index: u32) -> OutputTarget {
        OutputTarget::Device(crate::devices::PcmEndpoint {
            card_index: index, card_id: "bluebox".into(), driver: "USB-Audio".into(),
            card_name: "1010music bluebox".into(), long_name: String::new(), device: 0,
            device_name: "USB Audio".into(), playback: true, capture: true,
            playback_rates: vec![(44_100, 44_100), (48_000, 48_000)], capture_rates: vec![(44_100, 44_100), (48_000, 48_000)],
        })
    }

    #[test]
    fn nothing_opens_until_an_output_is_wanted() {
        let fake = FakeOpener::default();
        let control = OutputControl::new();
        let mut out = supervised(&fake, control.clone());
        let (mut pending, mut dropped) = (BinaryHeap::new(), 0);
        for _ in 0..3 { out.step(Instant::now(), &mut pending, &mut Vec::new(), &mut dropped); }
        assert_eq!(fake.opens(), 0);
        assert_eq!(control.status().state, "none");
        control.want(Some(bluebox(6)));
        step_until(&mut out, &mut pending, &mut dropped, |o| o.output.is_some());
        assert_eq!(control.status().state, "open");
        assert_eq!(control.status().device.as_deref(), Some("bluebox:0"));
        assert_eq!(control.status().format.map(|f| (f.sample_rate, f.channels)), Some((48_000, 2)),
            "inventory says what format to prepare media in");
        control.want(None);
        out.step(Instant::now(), &mut pending, &mut Vec::new(), &mut dropped);
        assert_eq!(control.status().format, None);
    }

    #[test]
    fn a_lost_stream_drops_its_cues_and_reopens() {
        let fake = FakeOpener::default();
        let control = OutputControl::new();
        control.want(Some(bluebox(6)));
        let mut out = supervised(&fake, control.clone());
        let (mut pending, mut dropped) = (BinaryHeap::new(), 0);
        step_until(&mut out, &mut pending, &mut dropped, |o| o.output.is_some());
        let mut seq = 0;
        handle_cmd(SchedulerCmd::PlayAt {
            bytes: test_wav_bytes(), deadline: Instant::now() + Duration::from_secs(60),
            src_offset: None, src_len: None, gain_db: 0.0,
        }, out.device(), &mut pending, &mut Vec::new(), &mut seq, &mut dropped);
        assert_eq!(pending.len(), 1);

        fake.fail_last();
        out.step(Instant::now(), &mut pending, &mut Vec::new(), &mut dropped);
        assert!(out.output.is_none());
        assert!(pending.is_empty(), "a cue meant for the lost stream must not fire on the next one");
        assert_eq!(dropped, 1);
        let status = control.status();
        assert_eq!(status.state, "retrying");
        let expected = cpal::StreamError::DeviceNotAvailable.to_string();
        assert_eq!(status.error.as_deref(), Some(expected.as_str()), "the cause, not 'unknown error'");

        step_until(&mut out, &mut pending, &mut dropped, |o| o.output.is_some());
        assert_eq!(fake.opens(), 2);
        assert_eq!(control.status().opens, 2);
        assert_eq!(control.status().dropped_cues, 1);
    }

    #[test]
    fn refused_opens_back_off_and_are_retried() {
        let fake = FakeOpener::default();
        fake.refuse.store(2, AtomicOrdering::SeqCst);
        let control = OutputControl::new();
        control.want(Some(bluebox(6)));
        let mut out = supervised(&fake, control.clone());
        let (mut pending, mut dropped) = (BinaryHeap::new(), 0);
        step_until(&mut out, &mut pending, &mut dropped, |o| o.attempts == 1 && o.opening.is_none());
        assert_eq!(control.status().state, "retrying");
        assert_eq!(control.status().error.as_deref(), Some("bluebox:0 is busy"));
        assert!(out.retry_at > Instant::now(), "the retry waits out its backoff");
        // Skip the backoff rather than sleep through it.
        out.retry_at = Instant::now();
        step_until(&mut out, &mut pending, &mut dropped, |o| o.attempts == 2 && o.opening.is_none());
        out.retry_at = Instant::now();
        step_until(&mut out, &mut pending, &mut dropped, |o| o.output.is_some());
        assert_eq!(control.status().error, None);
        assert_eq!(control.status().attempts, 2, "attempts stay until the stream proves stable");
        out.opened_at = Some(Instant::now() - STABLE_AFTER);
        out.step(Instant::now(), &mut pending, &mut Vec::new(), &mut dropped);
        assert_eq!(control.status().attempts, 0);
    }

    #[test]
    fn a_renumbered_card_is_reopened_and_an_unwanted_output_closed() {
        let fake = FakeOpener::default();
        let control = OutputControl::new();
        control.want(Some(bluebox(6)));
        let mut out = supervised(&fake, control.clone());
        let (mut pending, mut dropped) = (BinaryHeap::new(), 0);
        step_until(&mut out, &mut pending, &mut dropped, |o| o.output.is_some());
        control.want(Some(bluebox(7)));
        step_until(&mut out, &mut pending, &mut dropped, |o| o.output.is_some() && fake.opens() == 2);
        control.want(None);
        out.step(Instant::now(), &mut pending, &mut Vec::new(), &mut dropped);
        assert!(out.output.is_none());
        assert_eq!(control.status().state, "none");
    }

    #[test]
    fn cues_with_no_output_are_counted_not_queued_forever() {
        let fake = FakeOpener::default();
        let control = OutputControl::new();
        let mut out = supervised(&fake, control.clone());
        let (mut pending, mut dropped, mut seq) = (BinaryHeap::new(), 0, 0);
        handle_cmd(SchedulerCmd::PlayNow { bytes: test_wav_bytes() }, out.device(), &mut pending, &mut Vec::new(), &mut seq, &mut dropped);
        out.step(Instant::now(), &mut pending, &mut Vec::new(), &mut dropped);
        assert_eq!(control.status().dropped_cues, 1);
    }

    #[test]
    fn the_cause_survives_a_poll_that_logged_it_first() {
        let fake = FakeOpener::default();
        let control = OutputControl::new();
        control.want(Some(bluebox(6)));
        let mut out = supervised(&fake, control.clone());
        let (mut pending, mut dropped) = (BinaryHeap::new(), 0);
        step_until(&mut out, &mut pending, &mut dropped, |o| o.output.is_some());
        // The callback counts before it sets the flag; a poll between the
        // two takes the first error to log it.
        fake.opened.lock().unwrap().last().unwrap().1.tally.record(cpal::StreamError::DeviceNotAvailable);
        out.step(Instant::now(), &mut pending, &mut Vec::new(), &mut dropped);
        fake.opened.lock().unwrap().last().unwrap().1.failed.store(true, AtomicOrdering::Release);
        out.step(Instant::now(), &mut pending, &mut Vec::new(), &mut dropped);
        let expected = cpal::StreamError::DeviceNotAvailable.to_string();
        assert_eq!(control.status().error.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn a_stream_lost_soon_after_opening_keeps_backing_off() {
        let fake = FakeOpener::default();
        let control = OutputControl::new();
        control.want(Some(bluebox(6)));
        let mut out = supervised(&fake, control.clone());
        let (mut pending, mut dropped) = (BinaryHeap::new(), 0);
        for expected in 1..=3u32 {
            out.retry_at = Instant::now();
            step_until(&mut out, &mut pending, &mut dropped, |o| o.output.is_some());
            fake.fail_last();
            let now = Instant::now();
            out.step(now, &mut pending, &mut Vec::new(), &mut dropped);
            assert_eq!(out.attempts, expected);
            assert_eq!(out.retry_at, now + reopen_delay(expected));
        }
        // A stream that stayed up resets the count at its loss.
        out.retry_at = Instant::now();
        step_until(&mut out, &mut pending, &mut dropped, |o| o.output.is_some());
        out.opened_at = Some(Instant::now() - STABLE_AFTER);
        fake.fail_last();
        out.step(Instant::now(), &mut pending, &mut Vec::new(), &mut dropped);
        assert_eq!(out.attempts, 0);
    }

    #[test]
    fn an_open_that_hangs_is_abandoned_and_retried() {
        let control = OutputControl::new();
        control.want(Some(bluebox(6)));
        let release = Arc::new(AtomicBool::new(false));
        let gate = release.clone();
        let opener: OutputOpener = Arc::new(move |_target: &OutputTarget, _errors: StreamErrors| {
            while !gate.load(AtomicOrdering::SeqCst) { std::thread::sleep(Duration::from_millis(5)); }
            Err("released".into())
        });
        let mut out = Supervised {
            control: control.clone(), opener, target: None, output: None, opening: None, opened_at: None,
            retry_at: Instant::now(), attempts: 0, dropped_reported: 0,
        };
        let (mut pending, mut dropped) = (BinaryHeap::new(), 0);
        let start = Instant::now();
        control.set_card_clear(bluebox(6));
        out.step(start, &mut pending, &mut Vec::new(), &mut dropped);
        assert!(out.opening.is_some());
        out.step(start + Duration::from_secs(1), &mut pending, &mut Vec::new(), &mut dropped);
        assert!(out.opening.is_some(), "still within the open timeout");
        out.step(start + OPEN_TIMEOUT, &mut pending, &mut Vec::new(), &mut dropped);
        assert!(out.opening.is_none());
        let status = control.status();
        assert_eq!(status.state, "retrying");
        assert!(status.error.as_deref().is_some_and(|e| e.contains("did not open")), "{status:?}");
        release.store(true, AtomicOrdering::SeqCst);
    }

    #[test]
    fn a_device_output_waits_until_its_card_is_clear() {
        let fake = FakeOpener::default();
        let control = OutputControl::new();
        control.want(Some(bluebox(6)));
        let mut out = supervised(&fake, control.clone());
        let (mut pending, mut dropped) = (BinaryHeap::new(), 0);
        for _ in 0..3 { out.step(Instant::now(), &mut pending, &mut Vec::new(), &mut dropped); }
        assert_eq!(fake.opens(), 0, "an input may still be capturing on this card");
        assert_eq!(control.status().state, "waiting");
        step_until(&mut out, &mut pending, &mut dropped, |o| o.output.is_some());
        // A loss puts the card back to not-clear: the reopen waits again.
        fake.fail_last();
        out.step(Instant::now(), &mut pending, &mut Vec::new(), &mut dropped);
        out.retry_at = Instant::now();
        out.step(Instant::now(), &mut pending, &mut Vec::new(), &mut dropped);
        assert!(out.opening.is_none() && out.output.is_none());
        assert_eq!(control.status().state, "waiting");
        // The system output shares no card with an input.
        control.want(Some(OutputTarget::System));
        step_until(&mut out, &mut pending, &mut dropped, |o| o.output.is_some());
    }

    #[test]
    fn a_clear_granted_for_another_card_is_not_spent() {
        let fake = FakeOpener::default();
        let control = OutputControl::new();
        control.want(Some(bluebox(6)));
        let mut out = supervised(&fake, control.clone());
        let (mut pending, mut dropped) = (BinaryHeap::new(), 0);
        out.step(Instant::now(), &mut pending, &mut Vec::new(), &mut dropped);
        // The supervisor moved on and cleared a different card.
        control.set_card_clear(bluebox(7));
        out.step(Instant::now(), &mut pending, &mut Vec::new(), &mut dropped);
        assert_eq!(fake.opens(), 0, "the bluebox at index 6 was not cleared");
        assert!(out.opening.is_none());
    }

    #[test]
    fn a_retarget_keeps_the_new_targets_clear() {
        let fake = FakeOpener::default();
        let control = OutputControl::new();
        control.want(Some(bluebox(6)));
        let mut out = supervised(&fake, control.clone());
        let (mut pending, mut dropped) = (BinaryHeap::new(), 0);
        step_until(&mut out, &mut pending, &mut dropped, |o| o.output.is_some());
        // The supervisor wants index 7 and clears it in the same step,
        // before the scheduler drops the index-6 stream.
        control.want(Some(bluebox(7)));
        control.set_card_clear(bluebox(7));
        out.step(Instant::now(), &mut pending, &mut Vec::new(), &mut dropped);
        assert!(out.opening.is_some(), "the new target opens without waiting another supervisor tick");
    }

    #[test]
    fn reopen_delay_doubles_to_a_cap() {
        assert_eq!(reopen_delay(0), Duration::from_millis(500));
        assert_eq!(reopen_delay(1), Duration::from_secs(1));
        assert_eq!(reopen_delay(3), Duration::from_secs(4));
        assert_eq!(reopen_delay(30), REOPEN_MAX);
    }
}
