//! The capture reader: one iteration of "wait, one status, read, push".
//!
//! `Reader::pump` is the whole production loop body, written against the
//! `CapturePcm` trait so tests drive it in synthetic time with a scripted fake
//! and no device. It runs on the RT reader thread, so it allocates nothing
//! in the loop (the read buffer and warm-up samples are preallocated at
//! construction), takes no lock, and does not log: errors
//! and counters go into atomics the owner thread reads.
//!
//! Each status read is judged by `observe`. A block it refuses is read out of
//! the ring and thrown away, never committed. A stream that xruns or suspends
//! is restarted in place, as one explicit gap in the same generation; a stream
//! that keeps failing stops with an error and the supervisor reopens it.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use alsa::pcm::{Frames, State};
use kaijutsu_audio::PcmFormat;

use super::alsa_status::{observe, MonotonicNs, ObserveError, Origin, StatusSnapshot, Timebase, TriggerWatch};
use crate::pcm_in::{PcmCaptureProducer, SLOT_BYTES};

/// How long one `wait` blocks. The stop flag is read before every wait, so a
/// stop is seen within this long.
pub(crate) const WAIT_TIMEOUT_MS: i32 = 50;
/// This many refused observations in a row stop the reader. A glitch is one or
/// two bad stamps; three in a row means the stamp clock or the device is wrong
/// and the supervisor should reopen it.
pub(crate) const REFUSAL_LIMIT: u32 = 3;
/// The 6th xrun within `XRUN_ESCALATE_WINDOW` stops the reader with an error,
/// so the supervisor reopens it as a new generation with its own bounded
/// backoff. Up to this many xruns in the window are recovered in place.
pub(crate) const XRUN_ESCALATE_COUNT: usize = 5;
/// The rolling window for `XRUN_ESCALATE_COUNT`.
pub(crate) const XRUN_ESCALATE_WINDOW: Duration = Duration::from_secs(10);
/// Restarts attempted for one xrun before recovery counts as failed. A restart
/// that is followed by another xrun with no good status between is the same
/// episode, not a new xrun.
pub(crate) const RECOVERY_ATTEMPTS: u32 = 3;
/// `resume()` answers EAGAIN while the device wakes; after this many tries the
/// reader falls back to prepare and start.
pub(crate) const RESUME_ATTEMPTS: u32 = 100;

/// Warm-up. After the stream starts, and again after every restart, the
/// reader reads frames out and discards them until frame position keeps pace
/// with capture time.
///
/// Observed (hardware runs 2026-12-19, every start including after an xrun
/// prepare/start): for the first 300 ms frames advance +20,900 ppm against
/// the status clock (about 49 frames/ms, a 5 ms wake cadence), a transition
/// near 300-400 ms, then 48 frames/ms (a 10 ms cadence). Committed, those
/// frames put frame position 5 ms ahead of capture time and the store rejected
/// a block. The warm-up rests on that observation alone. Inferred, not
/// verified: the device flushes about 6.8 ms of pre-buffered audio (49 frames
/// is its maximum packet), which would make the early frames older than their
/// stamps say.
///
/// Stable means: over the last `WARMUP_SPAN_NS` of capture time, frames
/// advanced within `WARMUP_PPM` of the nominal rate, for `WARMUP_STABLE_RUN`
/// statuses in a row. Against the traces: the transient runs at +20,900 ppm
/// (21 times the limit); the transition window's 200 ms span reads +2,400 ppm
/// at worst, so it fails; settled 100 ms windows reach -549 and +628 ppm (one
/// packet of quantization or jitter), which a 200 ms span halves or cancels.
/// 200 ppm over 100 ms is under one frame and is not usable as a rule.
pub(crate) const WARMUP_SPAN_NS: u64 = 200_000_000;
pub(crate) const WARMUP_PPM: f64 = 1000.0;
pub(crate) const WARMUP_STABLE_RUN: u32 = 5;
/// A stream that has not settled this long after its first status stops with
/// `StopReason::WarmupTimeout`, and the supervisor reopens it. The traces
/// settle by 400 ms (stable detected near 650 ms); 1.5 s is over twice that
/// and still under the store's 2 s first-frame timeout, so the distinct stop
/// arrives before the generic "no frames" error.
pub(crate) const WARMUP_TIMEOUT_NS: u64 = 1_500_000_000;
const WARMUP_SAMPLES: usize = 256;

/// An errno from the PCM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Errno(pub i32);

impl Errno {
    pub(crate) const EPIPE: Errno = Errno(libc::EPIPE);
    pub(crate) const ESTRPIPE: Errno = Errno(libc::ESTRPIPE);
    pub(crate) const EAGAIN: Errno = Errno(libc::EAGAIN);
    pub(crate) const EINTR: Errno = Errno(libc::EINTR);
    pub(crate) const ENODEV: Errno = Errno(libc::ENODEV);
    pub(crate) const EBADFD: Errno = Errno(libc::EBADFD);
}

/// What the reader needs of a PCM. The real one wraps `alsa::PCM`
/// (`alsa_pcm::AlsaPcm`); tests use a scripted fake.
pub(crate) trait CapturePcm {
    /// Block up to `timeout_ms`; `Ok(true)` when frames or an error state are
    /// ready, `Ok(false)` on timeout.
    fn wait(&mut self, timeout_ms: i32) -> Result<bool, Errno>;
    /// One `snd_pcm_status`.
    fn status(&mut self) -> Result<StatusSnapshot, Errno>;
    /// Read whole frames into `buf` without blocking; returns the number of
    /// frames, not bytes.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Errno>;
    fn prepare(&mut self) -> Result<(), Errno>;
    fn start(&mut self) -> Result<(), Errno>;
    fn resume(&mut self) -> Result<(), Errno>;
}

/// Why the reader stopped. `Copy` so the hot path never allocates one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopReason {
    /// The stop flag was set.
    Requested,
    /// ENODEV or EBADFD, or a disconnected stream.
    Disconnected { errno: Errno },
    /// A call failed in a way the reader cannot recover.
    Io { op: &'static str, errno: Errno },
    /// `REFUSAL_LIMIT` refused observations in a row; this is the last.
    Refusals(ObserveError),
    /// The 6th xrun inside `XRUN_ESCALATE_WINDOW`.
    XrunStorm,
    /// `RECOVERY_ATTEMPTS` restarts without one good status.
    RecoveryFailed,
    /// The stream did not settle within `WARMUP_TIMEOUT_NS`.
    WarmupTimeout,
}

impl StopReason {
    fn code(self) -> u32 {
        match self {
            StopReason::Requested => 1,
            StopReason::Disconnected { .. } => 2,
            StopReason::Io { .. } => 3,
            StopReason::Refusals(_) => 4,
            StopReason::XrunStorm => 5,
            StopReason::RecoveryFailed => 6,
            StopReason::WarmupTimeout => 7,
        }
    }
}

/// What one `pump` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Timed out, or nothing was ready.
    Idle,
    /// This many frames were read and queued (or dropped by a full queue).
    Read { frames: u64 },
    /// The status was refused; this many frames were read out and discarded.
    Quarantined { frames: u64 },
    /// The stream was restarted; a gap is recorded at the next good status.
    Recovered,
    /// Warming up: this many frames were read and discarded, uncommitted.
    Skipped { frames: u64 },
    /// The device is still waking from suspend; call again after ~1 ms.
    Recovering,
    Stopped(StopReason),
}

/// What the reader tells the owner thread: counters and the stop reason, all
/// atomics. The owner logs from these.
#[derive(Debug, Default)]
pub(crate) struct ReaderCounters {
    xruns: AtomicU64,
    suspends: AtomicU64,
    refused_blocks: AtomicU64,
    quarantined_frames: AtomicU64,
    estimated_lost_frames: AtomicU64,
    stop_code: AtomicU32,
    stop_errno: AtomicI32,
    warming: AtomicBool,
    warmups: AtomicU64,
    warmup_skipped_frames: AtomicU64,
    warmup_skipped_ns: AtomicU64,
    warmup_last_ns: AtomicU64,
    xruns_in_warmup: AtomicU64,
    avail_max: AtomicU64,
    status_gap_max_ns: AtomicU64,
}

impl ReaderCounters {
    /// Xrun episodes recovered or escalated: one per episode, not one per
    /// error return.
    pub(crate) fn xruns(&self) -> u64 {
        self.xruns.load(Ordering::Relaxed)
    }
    pub(crate) fn suspends(&self) -> u64 {
        self.suspends.load(Ordering::Relaxed)
    }
    pub(crate) fn refused_blocks(&self) -> u64 {
        self.refused_blocks.load(Ordering::Relaxed)
    }
    pub(crate) fn quarantined_frames(&self) -> u64 {
        self.quarantined_frames.load(Ordering::Relaxed)
    }
    /// Frames the reader inferred lost across restarts. An estimate.
    pub(crate) fn estimated_lost_frames(&self) -> u64 {
        self.estimated_lost_frames.load(Ordering::Relaxed)
    }
    /// 0 while running; else which `StopReason` ended the reader.
    pub(crate) fn stop_code(&self) -> u32 {
        self.stop_code.load(Ordering::Acquire)
    }
    pub(crate) fn stop_errno(&self) -> i32 {
        self.stop_errno.load(Ordering::Relaxed)
    }
    /// The reader is discarding a transient and has committed nothing in
    /// this phase.
    pub(crate) fn warming(&self) -> bool {
        self.warming.load(Ordering::Acquire)
    }
    /// Xrun episodes that began while a warm-up was running.
    pub(crate) fn xruns_in_warmup(&self) -> u64 {
        self.xruns_in_warmup.load(Ordering::Relaxed)
    }
    /// The most frames any good status reported ready: how close the stream
    /// came to overrunning the hardware buffer.
    pub(crate) fn avail_max(&self) -> u64 {
        self.avail_max.load(Ordering::Relaxed)
    }
    /// The longest gap between two consecutive statuses (a late wake or a
    /// slow device).
    pub(crate) fn status_gap_max_ns(&self) -> u64 {
        self.status_gap_max_ns.load(Ordering::Relaxed)
    }
    /// Warm-ups begun: the first, plus one per restart.
    pub(crate) fn warmups(&self) -> u64 {
        self.warmups.load(Ordering::Relaxed)
    }
    pub(crate) fn warmup_skipped_frames(&self) -> u64 {
        self.warmup_skipped_frames.load(Ordering::Relaxed)
    }
    /// Audio time those frames span.
    pub(crate) fn warmup_skipped_ns(&self) -> u64 {
        self.warmup_skipped_ns.load(Ordering::Relaxed)
    }
    /// Wall time the last finished warm-up took, first status to exit.
    pub(crate) fn warmup_last_ns(&self) -> u64 {
        self.warmup_last_ns.load(Ordering::Relaxed)
    }
}

/// The reader thread's loop: pump until the reader stops. The caller starts
/// the stream first. The only sleep is the 1 ms between resume tries.
pub(crate) fn run<P: CapturePcm>(reader: &mut Reader, pcm: &mut P) -> StopReason {
    // A clock that cannot be read yields zero, which `observe` refuses as a
    // stamp ahead of now, so the reader stops loudly rather than guessing.
    let mut clock = || MonotonicNs::now().unwrap_or(MonotonicNs::ZERO);
    loop {
        match reader.pump(pcm, &mut clock) {
            Step::Stopped(reason) => return reason,
            Step::Recovering => std::thread::sleep(Duration::from_millis(1)),
            Step::Idle | Step::Read { .. } | Step::Skipped { .. } | Step::Quarantined { .. } | Step::Recovered => {}
        }
    }
}

/// Fixed facts about the stream, read back after setup.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReaderConfig {
    pub format: PcmFormat,
    /// Hardware buffer in frames, as read back.
    pub buffer: Frames,
    pub origin: Origin,
    /// Kernel-epoch nanoseconds when `origin` was taken.
    pub epoch_origin_ns: u64,
    /// Discard the stream's start-up transient before committing audio, now
    /// and after every restart. Tests of the other paths turn it off.
    pub warmup: bool,
}

pub(crate) struct Reader {
    producer: PcmCaptureProducer,
    counters: Arc<ReaderCounters>,
    stop: Arc<AtomicBool>,
    config: ReaderConfig,
    frame_bytes: usize,
    frames_per_slot: u64,
    buf: Vec<u8>,
    trigger: TriggerWatch,
    /// The reader's own count of frames, committed or lost: what the next
    /// block's `start_frame` is.
    frame_cursor: u64,
    /// When the frame at `frame_cursor` would have been captured had nothing
    /// been lost, on the PCM's clock.
    next_capture_ns: Option<u64>,
    /// The stream was restarted and no good status has followed.
    pending_resync: bool,
    recovery_attempts: u32,
    /// `Some(tries)` while waiting out a suspend.
    resuming: Option<u32>,
    /// A resume succeeded and the next pump's one status decides whether the
    /// stream came back Prepared (and must be started) or Running.
    check_prepared: bool,
    /// A restart has not yet been followed by a good status: another error
    /// now is the same episode. Warm-up statuses count as good.
    restart_unconfirmed: bool,
    last_status_at: Option<u64>,
    /// Suspends in a row with no good status between.
    suspend_streak: u32,
    consecutive_refusals: u32,
    /// Refused frames not yet announced to the queue; one marker per run.
    quarantined: u64,
    xrun_times_ns: [u64; XRUN_ESCALATE_COUNT],
    xrun_episodes: usize,
    warm: Warmup,
}

/// The rate evidence of one warm-up: `(capture ns, frames read)` per status.
struct Warmup {
    active: bool,
    /// `now` at the first status of this warm-up.
    started: Option<MonotonicNs>,
    samples: [(u64, u64); WARMUP_SAMPLES],
    next: usize,
    len: usize,
    /// Frames read out in this warm-up so far.
    frames: u64,
    stable_run: u32,
}

impl Reader {
    pub(crate) fn new(
        producer: PcmCaptureProducer,
        config: ReaderConfig,
        counters: Arc<ReaderCounters>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        let frame_bytes = config.format.frame_bytes();
        let frames_per_slot = (SLOT_BYTES / frame_bytes) as u64;
        let mut reader = Self {
            producer,
            counters,
            stop,
            config,
            frame_bytes,
            frames_per_slot,
            buf: vec![0u8; frames_per_slot as usize * frame_bytes],
            trigger: TriggerWatch::new(),
            frame_cursor: 0,
            next_capture_ns: None,
            pending_resync: false,
            recovery_attempts: 0,
            resuming: None,
            check_prepared: false,
            restart_unconfirmed: false,
            last_status_at: None,
            suspend_streak: 0,
            consecutive_refusals: 0,
            quarantined: 0,
            xrun_times_ns: [0; XRUN_ESCALATE_COUNT],
            xrun_episodes: 0,
            warm: Warmup { active: false, started: None, samples: [(0, 0); WARMUP_SAMPLES], next: 0, len: 0, frames: 0, stable_run: 0 },
        };
        if reader.config.warmup {
            reader.begin_warmup();
        }
        reader
    }

    /// Start (or restart) a warm-up: nothing is committed until the rate
    /// settles. Called for the first start and every restart.
    fn begin_warmup(&mut self) {
        self.warm = Warmup { active: true, started: None, samples: [(0, 0); WARMUP_SAMPLES], next: 0, len: 0, frames: 0, stable_run: 0 };
        self.counters.warmups.fetch_add(1, Ordering::Relaxed);
        self.counters.warming.store(true, Ordering::Release);
    }

    /// Record this status and say whether the stream has settled.
    fn warmup_settled(&mut self, capture: MonotonicNs) -> bool {
        let cap = capture.as_nanos();
        let frames = self.warm.frames;
        let warm = &mut self.warm;
        warm.samples[warm.next] = (cap, frames);
        warm.next = (warm.next + 1) % WARMUP_SAMPLES;
        warm.len = (warm.len + 1).min(WARMUP_SAMPLES);
        // The newest earlier sample at least one span back.
        let mut reference = None;
        for age in 1..warm.len {
            let (c, f) = warm.samples[(warm.next + WARMUP_SAMPLES - 1 - age) % WARMUP_SAMPLES];
            if cap.saturating_sub(c) >= WARMUP_SPAN_NS {
                reference = Some((c, f));
                break;
            }
        }
        let Some((c, f)) = reference else {
            warm.stable_run = 0;
            return false;
        };
        let audio_s = (frames - f) as f64 / f64::from(self.config.format.sample_rate);
        let clock_s = (cap - c) as f64 / 1e9;
        let ppm = (audio_s / clock_s - 1.0) * 1e6;
        warm.stable_run = if ppm.abs() <= WARMUP_PPM { warm.stable_run + 1 } else { 0 };
        warm.stable_run >= WARMUP_STABLE_RUN
    }

    #[cfg(test)]
    pub(crate) fn frame_cursor(&self) -> u64 {
        self.frame_cursor
    }

    /// One iteration. `clock` reads CLOCK_MONOTONIC; it is called after the
    /// status read, because `observe` judges the stamp against a `now` taken
    /// just after it.
    ///
    /// The order of calls is fixed, and a unit test pins it:
    ///
    /// 1. `wait` (blocks up to `WAIT_TIMEOUT_MS`; the stop flag is read first);
    /// 2. one `status`, the only one per pump;
    /// 3. `clock`, once, for `observe`'s `now`;
    ///    (After a successful resume the next pump skips step 1: a Prepared
    ///    stream never wakes `wait`. Its status starts a Prepared stream.)
    /// 4. `read`, repeated until the `avail` that status reported is taken,
    ///    in slot-sized pieces, with no second status in between.
    ///
    /// A refused status skips step 4's commit and reads the same frames out
    /// to discard them. `clock` is also called once per new xrun episode,
    /// for the escalation window. A late wake or a slow status ioctl moves
    /// nothing: the capture time is `htstamp - delay / rate` from the one
    /// status, so only the gap between status and `clock` can fail `observe`.
    pub(crate) fn pump<P: CapturePcm>(
        &mut self,
        pcm: &mut P,
        clock: &mut impl FnMut() -> MonotonicNs,
    ) -> Step {
        // Checked before any wait or recovery call, so a stop is seen within
        // one wait timeout and never waits out a suspend.
        if self.stop.load(Ordering::Relaxed) {
            return self.stopped(StopReason::Requested);
        }
        if let Some(tries) = self.resuming {
            return self.resume_step(pcm, tries);
        }
        // A Prepared capture stream never wakes `wait`, so the pump after a
        // resume goes straight to its one status.
        if !self.check_prepared {
            match pcm.wait(WAIT_TIMEOUT_MS) {
                Ok(true) => {}
                Ok(false) => return Step::Idle,
                Err(errno) => return self.on_errno(pcm, clock, "wait", errno),
            }
        }
        let snapshot = match pcm.status() {
            Ok(snapshot) => snapshot,
            // The flag stays: the next pump's status still has to decide.
            Err(errno) => return self.on_errno(pcm, clock, "status", errno),
        };
        let after_resume = std::mem::take(&mut self.check_prepared);
        let now = clock();
        let timebase = Timebase { rate: self.config.format.sample_rate, buffer: self.config.buffer, now };
        match observe(snapshot, timebase, &mut self.trigger) {
            Ok(observation) => self.accept(pcm, clock, snapshot.avail, observation.capture, observation.trigger_changed, now),
            Err(ObserveError::NotRunning { state: State::Prepared }) if after_resume => {
                if let Err(errno) = pcm.start() {
                    return self.stopped(StopReason::Io { op: "start", errno });
                }
                Step::Recovered
            }
            Err(ObserveError::Xrun) => self.recover_xrun(pcm, clock),
            Err(ObserveError::NotRunning { state: State::Suspended }) => self.begin_suspend(pcm),
            Err(ObserveError::NotRunning { state: State::Disconnected }) => {
                self.stopped(StopReason::Disconnected { errno: Errno::ENODEV })
            }
            Err(refused) => self.refuse(pcm, snapshot.avail, refused),
        }
    }

    fn rate(&self) -> u128 {
        u128::from(self.config.format.sample_rate)
    }

    fn frames_ns(&self, frames: u64) -> u64 {
        (u128::from(frames) * 1_000_000_000 / self.rate()) as u64
    }

    fn stopped(&mut self, reason: StopReason) -> Step {
        self.flush_quarantine();
        if self.pending_resync {
            // The stream restarted and no status ever sized the loss: still a
            // gap, with no defensible frame count.
            self.producer.record_drop_estimated(0);
            self.pending_resync = false;
        }
        let errno = match reason {
            StopReason::Disconnected { errno } | StopReason::Io { errno, .. } => errno.0,
            _ => 0,
        };
        self.counters.stop_errno.store(errno, Ordering::Relaxed);
        self.counters.stop_code.store(reason.code(), Ordering::Release);
        Step::Stopped(reason)
    }

    /// Announce the refused run to the queue as one loss.
    fn flush_quarantine(&mut self) {
        if self.quarantined > 0 {
            self.producer.record_drop(self.quarantined);
            self.quarantined = 0;
        }
    }

    fn on_errno<P: CapturePcm>(
        &mut self,
        pcm: &mut P,
        clock: &mut impl FnMut() -> MonotonicNs,
        op: &'static str,
        errno: Errno,
    ) -> Step {
        match errno {
            Errno::EPIPE => self.recover_xrun(pcm, clock),
            Errno::ESTRPIPE => self.begin_suspend(pcm),
            Errno::EAGAIN | Errno::EINTR => Step::Idle,
            Errno::ENODEV | Errno::EBADFD => self.stopped(StopReason::Disconnected { errno }),
            errno => self.stopped(StopReason::Io { op, errno }),
        }
    }

    /// A good status: take what is ready.
    fn accept<P: CapturePcm>(
        &mut self,
        pcm: &mut P,
        clock: &mut impl FnMut() -> MonotonicNs,
        avail: Frames,
        capture: MonotonicNs,
        trigger_changed: bool,
        now: MonotonicNs,
    ) -> Step {
        let Some(first_at) = self.config.origin.instant_at(capture) else {
            return self.refuse(pcm, avail, ObserveError::Unrepresentable);
        };
        self.consecutive_refusals = 0;
        self.suspend_streak = 0;
        // A good status confirms the last restart; later errors are new.
        self.restart_unconfirmed = false;
        self.recovery_attempts = 0;
        self.counters.avail_max.fetch_max(avail.max(0) as u64, Ordering::Relaxed);
        if let Some(last) = self.last_status_at.replace(now.as_nanos()) {
            self.counters.status_gap_max_ns.fetch_max(now.as_nanos().saturating_sub(last), Ordering::Relaxed);
        }
        if trigger_changed && !self.warm.active && self.config.warmup {
            // A restart we did not make: the transient was seen after every
            // restart we did make, so expect it again.
            self.begin_warmup();
            self.pending_resync = true;
        }
        if self.warm.active {
            let started = *self.warm.started.get_or_insert(now);
            let waited = now.as_nanos().saturating_sub(started.as_nanos());
            if waited > WARMUP_TIMEOUT_NS {
                return self.stopped(StopReason::WarmupTimeout);
            }
            // Refused frames inside a warm-up are part of it, not a loss.
            self.quarantined = 0;
            if !self.warmup_settled(capture) {
                return self.warm_skip(pcm, clock, avail);
            }
            self.warm.active = false;
            self.counters.warmup_last_ns.store(waited, Ordering::Relaxed);
            self.counters.warming.store(false, Ordering::Release);
        }
        self.flush_quarantine();
        if self.pending_resync || trigger_changed {
            // The stream restarted: the frames between the last one read and
            // this status's capture time are gone, sized from the clock.
            if let Some(next) = self.next_capture_ns {
                let gap_ns = capture.as_nanos().saturating_sub(next) as u128;
                let lost = ((gap_ns * self.rate() + 500_000_000) / 1_000_000_000).max(1) as u64;
                self.frame_cursor += lost;
                self.producer.record_drop_estimated(lost);
                self.counters.estimated_lost_frames.fetch_add(lost, Ordering::Relaxed);
            }
            self.pending_resync = false;
            self.recovery_attempts = 0;
        }
        let mut remaining = avail.max(0) as u64;
        let mut done = 0u64;
        while remaining > 0 {
            let want = remaining.min(self.frames_per_slot) as usize;
            let bytes = want * self.frame_bytes;
            match pcm.read(&mut self.buf[..bytes]) {
                Ok(0) => break,
                Ok(got) => {
                    let got = got.min(want);
                    let at = capture.plus_ns(self.frames_ns(done));
                    let observed_at = self.config.origin.instant_at(at).unwrap_or(first_at);
                    let epoch_ns = self.config.origin.epoch_ns(at, self.config.epoch_origin_ns);
                    // A full queue counts the loss itself; the cursor moves
                    // either way so the next block shows the gap.
                    self.producer.push_block(
                        self.frame_cursor,
                        observed_at,
                        epoch_ns,
                        &self.buf[..got * self.frame_bytes],
                    );
                    self.frame_cursor += got as u64;
                    done += got as u64;
                    remaining -= got as u64;
                }
                Err(Errno::EAGAIN | Errno::EINTR) => break,
                Err(errno) => {
                    self.next_capture_ns = Some(capture.as_nanos() + self.frames_ns(done));
                    return self.on_errno(pcm, clock, "read", errno);
                }
            }
        }
        self.next_capture_ns = Some(capture.as_nanos() + self.frames_ns(done));
        if done == 0 { Step::Idle } else { Step::Read { frames: done } }
    }

    /// Warming up: read what is ready and throw it away, uncommitted.
    fn warm_skip<P: CapturePcm>(
        &mut self,
        pcm: &mut P,
        clock: &mut impl FnMut() -> MonotonicNs,
        avail: Frames,
    ) -> Step {
        let mut remaining = avail.clamp(0, self.config.buffer) as u64;
        let mut skipped = 0u64;
        while remaining > 0 {
            let want = remaining.min(self.frames_per_slot) as usize;
            match pcm.read(&mut self.buf[..want * self.frame_bytes]) {
                Ok(0) => break,
                Ok(got) => {
                    let got = got.min(want) as u64;
                    skipped += got;
                    remaining -= got;
                }
                Err(Errno::EAGAIN | Errno::EINTR) => break,
                Err(errno) => return self.on_errno(pcm, clock, "read", errno),
            }
        }
        self.warm.frames += skipped;
        self.counters.warmup_skipped_frames.fetch_add(skipped, Ordering::Relaxed);
        self.counters.warmup_skipped_ns.fetch_add(self.frames_ns(skipped), Ordering::Relaxed);
        Step::Skipped { frames: skipped }
    }

    /// A status `observe` refused: read what is ready out of the ring and
    /// discard it. The frames are never committed; a run of refusals is one
    /// loss, announced when the run ends.
    fn refuse<P: CapturePcm>(&mut self, pcm: &mut P, avail: Frames, why: ObserveError) -> Step {
        self.counters.refused_blocks.fetch_add(1, Ordering::Relaxed);
        self.consecutive_refusals += 1;
        let mut remaining = avail.clamp(0, self.config.buffer) as u64;
        let mut discarded = 0u64;
        while remaining > 0 {
            let want = remaining.min(self.frames_per_slot) as usize;
            match pcm.read(&mut self.buf[..want * self.frame_bytes]) {
                // A read error here is dropped on purpose: the frames are
                // already refused, and the next status reports the stream's
                // real state (xrun, suspend, disconnect).
                Ok(0) | Err(_) => break,
                Ok(got) => {
                    let got = got.min(want) as u64;
                    discarded += got;
                    remaining -= got;
                }
            }
        }
        self.frame_cursor += discarded;
        self.quarantined += discarded;
        self.counters.quarantined_frames.fetch_add(discarded, Ordering::Relaxed);
        if let Some(next) = self.next_capture_ns {
            self.next_capture_ns = Some(next + self.frames_ns(discarded));
        }
        if self.consecutive_refusals >= REFUSAL_LIMIT {
            return self.stopped(StopReason::Refusals(why));
        }
        Step::Quarantined { frames: discarded }
    }

    /// Restart the stream in place. One call counts one xrun episode: another
    /// error before a good status is the same episode, retried a bounded
    /// number of times.
    fn recover_xrun<P: CapturePcm>(
        &mut self,
        pcm: &mut P,
        clock: &mut impl FnMut() -> MonotonicNs,
    ) -> Step {
        if self.restart_unconfirmed {
            self.recovery_attempts += 1;
            if self.recovery_attempts >= RECOVERY_ATTEMPTS {
                return self.stopped(StopReason::RecoveryFailed);
            }
        } else {
            let at = clock().as_nanos();
            self.counters.xruns.fetch_add(1, Ordering::Relaxed);
            if self.warm.active {
                self.counters.xruns_in_warmup.fetch_add(1, Ordering::Relaxed);
            }
            let slot = self.xrun_episodes % XRUN_ESCALATE_COUNT;
            let fifth_back = self.xrun_times_ns[slot];
            let storm = self.xrun_episodes >= XRUN_ESCALATE_COUNT
                && at.saturating_sub(fifth_back) <= XRUN_ESCALATE_WINDOW.as_nanos() as u64;
            self.xrun_times_ns[slot] = at;
            self.xrun_episodes += 1;
            if storm {
                return self.stopped(StopReason::XrunStorm);
            }
            self.recovery_attempts = 0;
        }
        self.pending_resync = true;
        self.restart_unconfirmed = true;
        self.restart(pcm)
    }

    fn restart<P: CapturePcm>(&mut self, pcm: &mut P) -> Step {
        if let Err(errno) = pcm.prepare() {
            return self.stopped(StopReason::Io { op: "prepare", errno });
        }
        if let Err(errno) = pcm.start() {
            return self.stopped(StopReason::Io { op: "start", errno });
        }
        if self.config.warmup {
            self.begin_warmup();
        }
        Step::Recovered
    }

    fn begin_suspend<P: CapturePcm>(&mut self, pcm: &mut P) -> Step {
        self.counters.suspends.fetch_add(1, Ordering::Relaxed);
        // A resume that reports Ok while the stream stays suspended would
        // otherwise spin forever.
        self.suspend_streak += 1;
        if self.suspend_streak > RECOVERY_ATTEMPTS {
            return self.stopped(StopReason::RecoveryFailed);
        }
        self.resume_step(pcm, 0)
    }

    /// One `resume()` try. EAGAIN means the device is still waking: return
    /// and let the caller pace the next try; the stop flag is read first on
    /// every pump, so a stop never waits out a suspend.
    fn resume_step<P: CapturePcm>(&mut self, pcm: &mut P, tries: u32) -> Step {
        match pcm.resume() {
            Ok(()) => {
                self.resuming = None;
                self.pending_resync = true;
                self.recovery_attempts = 0;
                if self.config.warmup {
                    self.begin_warmup();
                }
                // Some drivers resume into Prepared, not Running. The next
                // pump's single status says which, and starts a Prepared one.
                self.check_prepared = true;
                Step::Recovered
            }
            Err(Errno::EAGAIN) if tries + 1 < RESUME_ATTEMPTS => {
                self.resuming = Some(tries + 1);
                Step::Recovering
            }
            Err(_) => {
                self.resuming = None;
                self.pending_resync = true;
                self.recovery_attempts = 0;
                self.restart(pcm)
            }
        }
    }
}
