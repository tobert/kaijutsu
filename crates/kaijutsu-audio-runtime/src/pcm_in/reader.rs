//! The capture reader: one iteration of "wait, one status, read, push".
//!
//! `Reader::pump` is the whole production loop body, written against the
//! `CapturePcm` trait so tests drive it in synthetic time with a scripted fake
//! and no device. It runs on the RT reader thread, so it allocates nothing
//! (the read buffer is preallocated), takes no lock, and does not log: errors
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
            Step::Idle | Step::Read { .. } | Step::Quarantined { .. } | Step::Recovered => {}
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
    consecutive_refusals: u32,
    /// Refused frames not yet announced to the queue; one marker per run.
    quarantined: u64,
    xrun_times_ns: [u64; XRUN_ESCALATE_COUNT],
    xrun_episodes: usize,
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
        Self {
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
            consecutive_refusals: 0,
            quarantined: 0,
            xrun_times_ns: [0; XRUN_ESCALATE_COUNT],
            xrun_episodes: 0,
        }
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
        match pcm.wait(WAIT_TIMEOUT_MS) {
            Ok(true) => {}
            Ok(false) => return Step::Idle,
            Err(errno) => return self.on_errno(pcm, clock, "wait", errno),
        }
        let snapshot = match pcm.status() {
            Ok(snapshot) => snapshot,
            Err(errno) => return self.on_errno(pcm, clock, "status", errno),
        };
        let now = clock();
        let timebase = Timebase { rate: self.config.format.sample_rate, buffer: self.config.buffer, now };
        match observe(snapshot, timebase, &mut self.trigger) {
            Ok(observation) => self.accept(pcm, clock, snapshot.avail, observation.capture, observation.trigger_changed),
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
    ) -> Step {
        let Some(first_at) = self.config.origin.instant_at(capture) else {
            return self.refuse(pcm, avail, ObserveError::Unrepresentable);
        };
        self.consecutive_refusals = 0;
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
        if self.pending_resync {
            self.recovery_attempts += 1;
            if self.recovery_attempts >= RECOVERY_ATTEMPTS {
                return self.stopped(StopReason::RecoveryFailed);
            }
        } else {
            let at = clock().as_nanos();
            self.counters.xruns.fetch_add(1, Ordering::Relaxed);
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
        self.restart(pcm)
    }

    fn restart<P: CapturePcm>(&mut self, pcm: &mut P) -> Step {
        if let Err(errno) = pcm.prepare() {
            return self.stopped(StopReason::Io { op: "prepare", errno });
        }
        if let Err(errno) = pcm.start() {
            return self.stopped(StopReason::Io { op: "start", errno });
        }
        Step::Recovered
    }

    fn begin_suspend<P: CapturePcm>(&mut self, pcm: &mut P) -> Step {
        self.counters.suspends.fetch_add(1, Ordering::Relaxed);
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
                // Some drivers resume into Prepared, not Running. A Prepared
                // capture stream never wakes `wait`, so the reader would sit
                // idle forever: start it. A status error is left for the
                // next pump to report.
                if matches!(pcm.status(), Ok(StatusSnapshot { state: State::Prepared, .. }))
                    && let Err(errno) = pcm.start()
                {
                    return self.stopped(StopReason::Io { op: "start", errno });
                }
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
