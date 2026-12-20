//! The capture reader against a scripted fake PCM in synthetic time.
//!
//! The fake is a small stream model, not the clock harness's `Scenario`: that
//! one drives the store directly from computed observations and has no read,
//! recover or error path, so reusing it would have meant rebuilding most of
//! `simulate`. The fake produces frames from the shared clock, reports a
//! status like the kernel (stamp = now, delay = avail, XRun when the ring
//! overflows) and fails calls on a script. Frame data carries the frame's own
//! wire index so tests can see which frames were committed.

use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use alsa::pcm::State;
use kaijutsu_audio::{PcmFormat, PcmSampleFormat};

use super::alsa_status::{MonotonicNs, ObserveError, Origin, StatusSnapshot};
use super::reader::*;
use crate::pcm_history::PcmHistoryStore;
use crate::pcm_in::{
    PcmBlockMeta, PcmCaptureConsumer, PcmCaptureQueue, QueueDrainer, QUEUE_SLOTS, SLOT_BYTES,
};

const ADDRESS: &str = "pcm:fake";
const RATE: u32 = 48_000;
const BUFFER: i64 = 9_600;
const PERIOD: i64 = 240;
const MONO0: u64 = 3_000_000_000_000;
const MS: u64 = 1_000_000;

fn format() -> PcmFormat {
    PcmFormat { sample_rate: RATE, channels: 1, sample_format: PcmSampleFormat::F32 }
}

struct FakePcm {
    clock: Rc<Cell<u64>>,
    t0: u64,
    trigger: Option<u64>,
    consumed: i64,
    xrun: bool,
    state_override: Option<State>,
    /// htstamp = now + this many ns per second of stream age (a stamp clock
    /// that slews against MONOTONIC).
    stamp_slew_ppm: f64,
    /// The next this-many statuses carry a stamp 5 ms ahead of now.
    refuse_next: u32,
    wait_errs: VecDeque<Errno>,
    status_errs: VecDeque<Errno>,
    read_errs: VecDeque<Errno>,
    prepare_results: VecDeque<Result<(), Errno>>,
    start_results: VecDeque<Result<(), Errno>>,
    resume_results: VecDeque<Result<(), Errno>>,
    resume_always: Option<Errno>,
    /// A successful resume leaves the stream Prepared, as some drivers do.
    resume_leaves_prepared: bool,
    /// A resume that returns Ok but leaves the stream Suspended.
    resume_keeps_state: bool,
    on_prepare: Option<Box<dyn FnMut()>>,
    waits: Vec<i32>,
    /// Every trait call, in order, when a test wants the sequence.
    log: Option<Rc<std::cell::RefCell<Vec<&'static str>>>>,
    /// `wait` reports ready whatever is available, as a spurious poll does.
    wake_always: bool,
    /// Most frames one `read` returns.
    read_cap: Option<usize>,
    /// From this status on, the trigger stamp moves (a driver that restamps).
    restamp_trigger_at: Option<u32>,
    /// The next this-many statuses carry a stamp 60 ms behind now.
    stale_next: u32,
    statuses: u32,
    /// The stream delivers frames this much faster than real time for the
    /// first `fast_start_ns` of its life, then at the nominal rate.
    fast_start: Option<(f64, u64)>,
    prepares: u32,
    starts: u32,
    resumes: u32,
}

impl FakePcm {
    fn new(clock: Rc<Cell<u64>>) -> Self {
        let t0 = clock.get();
        Self {
            clock, t0, trigger: None, consumed: 0, xrun: false, state_override: None,
            stamp_slew_ppm: 0.0, refuse_next: 0,
            wait_errs: VecDeque::new(), status_errs: VecDeque::new(), read_errs: VecDeque::new(),
            prepare_results: VecDeque::new(), start_results: VecDeque::new(),
            resume_results: VecDeque::new(), resume_always: None, resume_leaves_prepared: false, resume_keeps_state: false, on_prepare: None,
            waits: Vec::new(), log: None, wake_always: false, read_cap: None, restamp_trigger_at: None, stale_next: 0, statuses: 0, fast_start: None, prepares: 0, starts: 0, resumes: 0,
        }
    }

    fn note(&self, call: &'static str) {
        if let Some(log) = &self.log {
            log.borrow_mut().push(call);
        }
    }

    fn produced(&self) -> i64 {
        self.trigger.map_or(0, |t| {
            let age = (self.clock.get() - t) as f64;
            let frames = match self.fast_start {
                Some((factor, window)) => age.min(window as f64) * factor + (age - window as f64).max(0.0) * 1.000033,
                None => age,
            };
            (frames * RATE as f64 / 1e9) as i64
        })
    }

    fn avail(&mut self) -> i64 {
        let avail = self.produced() - self.consumed;
        if avail > BUFFER {
            self.xrun = true;
        }
        if self.xrun { 0 } else { avail }
    }

    fn state(&self) -> State {
        match (self.state_override, self.xrun, self.trigger) {
            (Some(state), ..) => state,
            (None, true, _) => State::XRun,
            (None, false, Some(_)) => State::Running,
            (None, false, None) => State::Prepared,
        }
    }

    /// The device overran while nobody read: latches XRun.
    fn inject_xrun(&mut self) {
        self.xrun = true;
    }
}

impl CapturePcm for FakePcm {
    fn wait(&mut self, timeout_ms: i32) -> Result<bool, Errno> {
        self.note("wait");
        self.waits.push(timeout_ms);
        if let Some(e) = self.wait_errs.pop_front() {
            return Err(e);
        }
        let avail = self.avail();
        Ok(self.wake_always || self.xrun || self.state_override.is_some() || avail >= PERIOD)
    }

    fn status(&mut self) -> Result<StatusSnapshot, Errno> {
        self.note("status");
        self.statuses += 1;
        if let Some(e) = self.status_errs.pop_front() {
            return Err(e);
        }
        let avail = self.avail();
        let now = self.clock.get();
        let mut stamp = now as f64;
        if self.stamp_slew_ppm != 0.0 {
            stamp += self.stamp_slew_ppm * 1e-6 * (now - self.t0) as f64;
        }
        if self.stale_next > 0 {
            self.stale_next -= 1;
            stamp = (now - 60 * MS) as f64;
        }
        if self.refuse_next > 0 {
            self.refuse_next -= 1;
            stamp = (now + 5 * MS) as f64;
        }
        Ok(StatusSnapshot {
            state: self.state(),
            htstamp: MonotonicNs::from_nanos(stamp as u64),
            trigger: MonotonicNs::from_nanos(self.trigger.unwrap_or(1) + if self.restamp_trigger_at.is_some_and(|n| self.statuses >= n) { 3 * MS } else { 0 }),
            avail,
            delay: avail,
        })
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Errno> {
        self.note("read");
        if let Some(e) = self.read_errs.pop_front() {
            return Err(e);
        }
        let avail = self.avail();
        if self.xrun {
            return Err(Errno::EPIPE);
        }
        let n = (buf.len() / 4).min(avail as usize).min(self.read_cap.unwrap_or(usize::MAX));
        let base = self.trigger.map_or(0, |t| (t - self.t0) as u128 * RATE as u128 / 1_000_000_000) as u32
            + self.consumed as u32;
        for i in 0..n {
            buf[i * 4..i * 4 + 4].copy_from_slice(&(base + i as u32).to_le_bytes());
        }
        self.consumed += n as i64;
        Ok(n)
    }

    fn prepare(&mut self) -> Result<(), Errno> {
        self.note("prepare");
        self.prepares += 1;
        if let Some(hook) = self.on_prepare.as_mut() {
            hook();
        }
        self.prepare_results.pop_front().unwrap_or(Ok(()))?;
        self.xrun = false;
        self.state_override = None;
        self.trigger = None;
        self.consumed = 0;
        Ok(())
    }

    fn start(&mut self) -> Result<(), Errno> {
        self.note("start");
        self.starts += 1;
        self.start_results.pop_front().unwrap_or(Ok(()))?;
        self.trigger = Some(self.clock.get());
        self.consumed = 0;
        Ok(())
    }

    fn resume(&mut self) -> Result<(), Errno> {
        self.note("resume");
        self.resumes += 1;
        if let Some(e) = self.resume_always {
            return Err(e);
        }
        self.resume_results.pop_front().unwrap_or(Ok(()))?;
        if self.resume_keeps_state {
            return Ok(());
        }
        self.state_override = None;
        self.trigger = if self.resume_leaves_prepared { None } else { Some(self.clock.get()) };
        self.consumed = 0;
        Ok(())
    }
}

struct Rig {
    clock: Rc<Cell<u64>>,
    fake: FakePcm,
    reader: Reader,
    consumer: PcmCaptureConsumer,
    counters: Arc<ReaderCounters>,
    stop: Arc<AtomicBool>,
    base: Instant,
}

impl Rig {
    /// A reader on a started stream at synthetic time 0.
    fn new() -> Self {
        Self::build(false)
    }

    /// A reader that warms up before committing, as production does.
    fn warming() -> Self {
        Self::build(true)
    }

    fn build(warmup: bool) -> Self {
        let clock = Rc::new(Cell::new(MONO0));
        let mut fake = FakePcm::new(clock.clone());
        fake.start().unwrap();
        let parts = PcmCaptureQueue::split(format()).unwrap();
        let counters = Arc::new(ReaderCounters::default());
        let stop = Arc::new(AtomicBool::new(false));
        // Far enough in the past that no block is ever in the store's future.
        let base = Instant::now() - Duration::from_secs(600);
        let config = ReaderConfig {
            format: format(),
            buffer: BUFFER,
            origin: Origin::new(base, MonotonicNs::from_nanos(MONO0)),
            epoch_origin_ns: 1_000_000_000_000,
            warmup,
        };
        let reader = Reader::new(parts.producer, config, counters.clone(), stop.clone());
        Self { clock, fake, reader, consumer: parts.consumer, counters, stop, base }
    }

    fn elapsed_ns(&self) -> u64 {
        self.clock.get() - MONO0
    }

    fn pump(&mut self) -> Step {
        let clock = self.clock.clone();
        self.reader.pump(&mut self.fake, &mut || MonotonicNs::from_nanos(clock.get()))
    }

    /// Advance 5 ms, then pump once.
    fn step(&mut self) -> Step {
        self.clock.set(self.clock.get() + 5 * MS);
        self.pump()
    }

    fn steps(&mut self, n: u32) -> Vec<Step> {
        (0..n).map(|_| self.step()).collect()
    }

    fn pop_all(&mut self) -> Vec<(PcmBlockMeta, u32, u64)> {
        let mut out = Vec::new();
        while let Some(item) = self.consumer.pop_with(|meta, bytes| {
            let first = u32::from_le_bytes(bytes[..4].try_into().unwrap());
            (meta, first, (bytes.len() / 4) as u64)
        }) {
            out.push(item);
        }
        out
    }

    fn store(&self) -> (PcmHistoryStore, QueueDrainer, uuid::Uuid) {
        let mut store = PcmHistoryStore::default();
        let generation = store.watch_started(ADDRESS, format(), self.base).unwrap();
        (store, QueueDrainer::new(ADDRESS.into(), format()), generation)
    }

    fn drain(&mut self, store: &mut PcmHistoryStore, drainer: &mut QueueDrainer) {
        let now = self.base + Duration::from_nanos(self.elapsed_ns());
        drainer.drain(&mut self.consumer, store, now);
    }
}

fn frames_of(steps: &[Step]) -> u64 {
    steps.iter().map(|s| if let Step::Read { frames } = s { *frames } else { 0 }).sum()
}

#[test]
fn the_queue_is_256_slots_of_8_kib() {
    assert_eq!((QUEUE_SLOTS, SLOT_BYTES), (256, 8 * 1024));
}

#[test]
fn a_read_larger_than_a_slot_is_split_with_times_advancing_by_frames() {
    let mut rig = Rig::new();
    // 5000 frames ready at once: 2048 + 2048 + 904.
    rig.clock.set(MONO0 + 5000 * 1_000_000_000 / RATE as u64 + 1);
    assert!(matches!(rig.pump(), Step::Read { frames: 5000 }));
    let blocks = rig.pop_all();
    let starts: Vec<u64> = blocks.iter().map(|(m, ..)| m.start_frame).collect();
    assert_eq!(starts, vec![0, 2048, 4096]);
    let lens: Vec<u64> = blocks.iter().map(|b| b.2).collect();
    assert_eq!(lens, vec![2048, 2048, 904]);
    let gap = blocks[1].0.observed_at - blocks[0].0.observed_at;
    let want = Duration::from_nanos(2048 * 1_000_000_000 / RATE as u64);
    assert!(gap.abs_diff(want) < Duration::from_micros(2), "{gap:?} vs {want:?}");
}

#[test]
fn a_late_first_status_gives_no_gap_through_the_reader() {
    // The original bug: the first receipt 20 ms late split coverage at stream
    // start. The reader takes one status per block, so lateness only grows
    // delay, and the first block is still stamped at the stream start.
    let mut rig = Rig::new();
    let (mut store, mut drainer, _) = rig.store();
    rig.clock.set(MONO0 + 20 * MS);
    assert!(matches!(rig.pump(), Step::Read { frames: 960 }));
    rig.steps(200);
    rig.drain(&mut store, &mut drainer);
    let status = store.inventory(rig.base + Duration::from_nanos(rig.elapsed_ns())).remove(0);
    assert_eq!((status.gaps, status.lost), (0, 0), "{status:?}");
    assert!(status.covered_seconds > 1.0);
}

#[test]
fn an_xrun_is_one_gap_in_the_same_generation_and_flow_resumes() {
    let mut rig = Rig::new();
    let (mut store, mut drainer, generation) = rig.store();
    rig.steps(20);
    let last_pump = rig.elapsed_ns();
    // A 300 ms stall overruns the 200 ms ring.
    rig.clock.set(MONO0 + last_pump + 300 * MS);
    assert_eq!(rig.pump(), Step::Recovered);
    let restarted = rig.elapsed_ns();
    assert_eq!((rig.fake.prepares, rig.fake.starts), (1, 2), "prepare then start, same PCM");
    assert_eq!(rig.counters.xruns(), 1);
    let after = rig.steps(20);
    assert!(frames_of(&after) > 0, "flow resumes");
    assert!(!after.iter().any(|s| matches!(s, Step::Stopped(_))));
    // The loss is the time from the last frame read to the restart.
    let lost = rig.counters.estimated_lost_frames() as i64;
    let want = ((restarted - last_pump) * RATE as u64 / 1_000_000_000) as i64;
    assert!((lost - want).abs() <= 48, "lost {lost}, stall {want}");
    rig.drain(&mut store, &mut drainer);
    assert_eq!(store.generation(ADDRESS), Some(generation));
    let status = store.inventory(rig.base + Duration::from_nanos(rig.elapsed_ns())).remove(0);
    assert_eq!(status.gaps, 1, "{status:?}");
    assert!((status.lost_frames as i64 - want).abs() <= 48, "{status:?}");
    // The store keeps the frames from before the gap (4800 before and 4800
    // after are retained) and only splits coverage: a window cannot cross it,
    // so the contiguous coverage is the post-gap 0.1 s. `mark_loss` drops the
    // head and the rate fit (a fresh timing segment) but not the ring.
    assert_eq!(status.retained_frames, 9_600, "{status:?}");
    assert!((status.covered_seconds - 0.1).abs() < 0.011, "{status:?}");
}

#[test]
fn an_xrun_seen_by_wait_status_and_read_is_each_recovered_once() {
    for which in ["wait", "status", "read"] {
        let mut rig = Rig::new();
        rig.steps(5);
        match which {
            "wait" => rig.fake.wait_errs.push_back(Errno::EPIPE),
            "status" => rig.fake.status_errs.push_back(Errno::EPIPE),
            _ => rig.fake.read_errs.push_back(Errno::EPIPE),
        }
        assert_eq!(rig.step(), Step::Recovered, "{which}");
        rig.steps(5);
        assert_eq!(rig.counters.xruns(), 1, "{which}");
        assert!(rig.counters.estimated_lost_frames() > 0, "{which}");
    }
}

#[test]
fn repeated_errors_before_a_good_status_are_one_episode() {
    let mut rig = Rig::new();
    rig.steps(5);
    rig.fake.wait_errs.extend([Errno::EPIPE, Errno::EPIPE]);
    assert_eq!(rig.step(), Step::Recovered);
    assert_eq!(rig.step(), Step::Recovered, "the restart is retried");
    assert!(matches!(rig.step(), Step::Read { .. } | Step::Idle));
    rig.steps(3);
    assert_eq!(rig.counters.xruns(), 1, "one episode, not one per error return");
}

#[test]
fn a_restart_that_keeps_failing_stops_the_reader() {
    let mut rig = Rig::new();
    rig.steps(5);
    rig.fake.wait_errs.extend([Errno::EPIPE; 4]);
    let steps = rig.steps(4);
    assert_eq!(*steps.last().unwrap(), Step::Stopped(StopReason::RecoveryFailed));
    assert_eq!(rig.counters.stop_code(), 6);
    // A failed prepare or start is also an error, not a retry.
    let mut rig = Rig::new();
    rig.fake.prepare_results.push_back(Err(Errno(libc::EIO)));
    rig.fake.inject_xrun();
    assert_eq!(
        rig.step(),
        Step::Stopped(StopReason::Io { op: "prepare", errno: Errno(libc::EIO) })
    );
    let mut rig = Rig::new();
    rig.fake.start_results.push_back(Err(Errno(libc::EIO)));
    rig.fake.inject_xrun();
    assert_eq!(
        rig.step(),
        Step::Stopped(StopReason::Io { op: "start", errno: Errno(libc::EIO) })
    );
}

#[test]
fn a_suspend_resumes_through_eagain_and_counts_no_xrun() {
    let mut rig = Rig::new();
    rig.steps(5);
    rig.fake.state_override = Some(State::Suspended);
    rig.fake.resume_results.extend([Err(Errno::EAGAIN), Err(Errno::EAGAIN)]);
    assert_eq!(rig.step(), Step::Recovering);
    assert_eq!(rig.step(), Step::Recovering);
    assert_eq!(rig.step(), Step::Recovered);
    assert_eq!(rig.fake.resumes, 3);
    assert_eq!((rig.fake.prepares, rig.fake.starts), (0, 1), "no restart when resume works");
    let after = rig.steps(10);
    assert!(frames_of(&after) > 0);
    assert_eq!((rig.counters.xruns(), rig.counters.suspends()), (0, 1));
    assert!(rig.counters.estimated_lost_frames() > 0, "the suspend lost frames");
}

#[test]
fn a_resume_that_leaves_the_stream_prepared_starts_it() {
    let mut rig = Rig::new();
    rig.steps(5);
    rig.fake.state_override = Some(State::Suspended);
    rig.fake.resume_leaves_prepared = true;
    assert_eq!(rig.step(), Step::Recovered);
    assert_eq!(rig.fake.starts, 1, "resume itself makes no second status or start");
    assert_eq!(rig.step(), Step::Recovered, "the next pump's one status finds Prepared and starts it");
    assert_eq!((rig.fake.prepares, rig.fake.starts), (0, 2), "the reader starts a Prepared stream after resume");
    assert!(frames_of(&rig.steps(10)) > 0, "flow resumes");
    assert_eq!((rig.counters.xruns(), rig.counters.suspends()), (0, 1));
    assert!(rig.counters.estimated_lost_frames() > 0, "the suspend lost frames");
}

#[test]
fn a_suspend_that_cannot_resume_falls_back_to_prepare_and_start() {
    let mut rig = Rig::new();
    rig.steps(5);
    rig.fake.state_override = Some(State::Suspended);
    rig.fake.resume_results.push_back(Err(Errno(libc::ENOSYS)));
    assert_eq!(rig.step(), Step::Recovered);
    assert_eq!((rig.fake.prepares, rig.fake.starts), (1, 2));
    assert!(frames_of(&rig.steps(10)) > 0);

    // EAGAIN forever gives up after RESUME_ATTEMPTS and falls back too.
    let mut rig = Rig::new();
    rig.steps(5);
    rig.fake.state_override = Some(State::Suspended);
    rig.fake.resume_always = Some(Errno::EAGAIN);
    let mut recovering = 0;
    loop {
        match rig.step() {
            Step::Recovering => recovering += 1,
            Step::Recovered => break,
            other => panic!("{other:?}"),
        }
        assert!(recovering < 1000, "must not wait forever");
    }
    assert_eq!(recovering, RESUME_ATTEMPTS - 1);
    assert_eq!(rig.fake.prepares, 1);
}

#[test]
fn a_disconnect_stops_with_an_error() {
    for (errno, via) in [(Errno::ENODEV, "wait"), (Errno::EBADFD, "status"), (Errno::ENODEV, "read")] {
        let mut rig = Rig::new();
        rig.steps(3);
        match via {
            "wait" => rig.fake.wait_errs.push_back(errno),
            "status" => rig.fake.status_errs.push_back(errno),
            _ => rig.fake.read_errs.push_back(errno),
        }
        assert_eq!(rig.step(), Step::Stopped(StopReason::Disconnected { errno }), "{via}");
        assert_eq!((rig.counters.stop_code(), rig.counters.stop_errno()), (2, errno.0));
    }
    let mut rig = Rig::new();
    rig.fake.state_override = Some(State::Disconnected);
    assert!(matches!(rig.step(), Step::Stopped(StopReason::Disconnected { .. })));
}

#[test]
fn fewer_than_three_refusals_in_a_row_are_one_gap_and_nothing_committed() {
    let mut rig = Rig::new();
    let (mut store, mut drainer, _) = rig.store();
    rig.steps(5);
    rig.fake.refuse_next = 2;
    let steps = rig.steps(2);
    assert!(steps.iter().all(|s| matches!(s, Step::Quarantined { .. })), "{steps:?}");
    assert!(matches!(rig.step(), Step::Read { .. }));
    rig.steps(5);
    assert_eq!(rig.counters.refused_blocks(), 2);
    let quarantined = rig.counters.quarantined_frames();
    assert!(quarantined >= 400);
    // No committed block holds a quarantined frame: the data carries the wire
    // index, which must equal the block's start frame (nothing else was lost).
    let blocks = rig.pop_all();
    let mut covered = 0;
    for (meta, first, frames) in &blocks {
        assert_eq!(u64::from(*first), meta.start_frame);
        covered += frames;
    }
    assert_eq!(covered + quarantined, rig.reader.frame_cursor());
    // Two refusals in a row coalesce into ONE gap.
    let mut rig = Rig::new();
    let (mut store2, mut drainer2, _) = rig.store();
    rig.steps(5);
    rig.fake.refuse_next = 2;
    rig.steps(10);
    rig.drain(&mut store2, &mut drainer2);
    let status = store2.inventory(rig.base + Duration::from_nanos(rig.elapsed_ns())).remove(0);
    assert_eq!(status.gaps, 1, "{status:?}");
    assert_eq!(status.lost_frames, rig.counters.quarantined_frames());
    let _ = (&mut store, &mut drainer);
}

#[test]
fn three_refusals_in_a_row_stop_the_reader() {
    let mut rig = Rig::new();
    rig.steps(5);
    rig.fake.refuse_next = 3;
    let steps = rig.steps(3);
    assert!(matches!(steps[0], Step::Quarantined { .. }) && matches!(steps[1], Step::Quarantined { .. }));
    assert!(
        matches!(steps[2], Step::Stopped(StopReason::Refusals(ObserveError::StampAheadOfNow { .. }))),
        "{steps:?}"
    );
    assert_eq!(rig.counters.stop_code(), 4);
}

#[test]
fn a_good_status_resets_the_refusal_run() {
    let mut rig = Rig::new();
    rig.steps(5);
    for _ in 0..4 {
        rig.fake.refuse_next = 2;
        rig.steps(2);
        assert!(matches!(rig.step(), Step::Read { .. }));
    }
    assert_eq!(rig.counters.refused_blocks(), 8);
}

#[test]
fn a_stamp_clock_slewing_out_of_range_stops_visibly_never_silently_accepted() {
    for (ppm, want_ahead) in [(-20_000.0, false), (20_000.0, true)] {
        let mut rig = Rig::new();
        rig.fake.stamp_slew_ppm = ppm;
        let mut stopped = None;
        for _ in 0..1200 {
            if let Step::Stopped(reason) = rig.step() {
                stopped = Some(reason);
                break;
            }
        }
        let reason = stopped.unwrap_or_else(|| panic!("{ppm} ppm was accepted for 6 s"));
        match reason {
            StopReason::Refusals(ObserveError::StampBehindNow { .. }) => assert!(!want_ahead),
            StopReason::Refusals(ObserveError::StampAheadOfNow { .. }) => assert!(want_ahead),
            other => panic!("{other:?}"),
        }
        // The bound is 50 ms behind or 1 ms ahead; 2 % slew crosses it in
        // 2.5 s or 50 ms, so the reader stops soon after, not at 6 s.
        let limit = if want_ahead { 100 * MS } else { 2_600 * MS };
        assert!(rig.elapsed_ns() < limit, "stopped at {} ms", rig.elapsed_ns() / MS);
    }
}

#[test]
fn the_sixth_xrun_in_ten_seconds_stops_the_reader_and_a_new_reader_does_it_again() {
    for generation in 0..3 {
        let mut rig = Rig::new();
        let mut outcome = None;
        for episode in 1..=6 {
            rig.steps(190); // about 1 s apart
            rig.fake.inject_xrun();
            outcome = Some(rig.step());
            if episode < 6 {
                assert_eq!(outcome, Some(Step::Recovered), "generation {generation} xrun {episode}");
            }
        }
        assert_eq!(outcome, Some(Step::Stopped(StopReason::XrunStorm)), "generation {generation}");
        assert_eq!((rig.counters.xruns(), rig.counters.stop_code()), (6, 5));
    }
}

#[test]
fn xruns_spread_over_more_than_the_window_never_escalate() {
    let mut rig = Rig::new();
    for _ in 0..12 {
        rig.steps(590); // about 3 s apart: at most 4 in any 10 s
        rig.fake.inject_xrun();
        assert_eq!(rig.step(), Step::Recovered);
    }
    assert_eq!(rig.counters.xruns(), 12);
}

#[test]
fn stop_is_seen_before_the_next_wait() {
    let mut rig = Rig::new();
    rig.steps(3);
    let waits = rig.fake.waits.len();
    rig.stop.store(true, Ordering::Relaxed);
    assert_eq!(rig.step(), Step::Stopped(StopReason::Requested));
    assert_eq!(rig.fake.waits.len(), waits, "no wait after the flag");
    assert!(rig.fake.waits.iter().all(|t| *t == WAIT_TIMEOUT_MS && *t <= 50));
    assert_eq!(rig.counters.stop_code(), 1);
}

#[test]
fn stop_during_a_suspend_exits_cleanly_without_waiting_it_out() {
    let mut rig = Rig::new();
    rig.steps(3);
    rig.fake.state_override = Some(State::Suspended);
    rig.fake.resume_always = Some(Errno::EAGAIN);
    assert_eq!(rig.step(), Step::Recovering);
    let resumes = rig.fake.resumes;
    rig.stop.store(true, Ordering::Relaxed);
    assert_eq!(rig.step(), Step::Stopped(StopReason::Requested));
    assert_eq!(rig.fake.resumes, resumes);
}

#[test]
fn stop_set_while_prepare_is_running_exits_on_the_next_pump() {
    let mut rig = Rig::new();
    rig.steps(3);
    let stop = rig.stop.clone();
    rig.fake.on_prepare = Some(Box::new(move || stop.store(true, Ordering::Relaxed)));
    rig.fake.inject_xrun();
    assert_eq!(rig.step(), Step::Recovered, "the restart in flight finishes");
    assert_eq!(rig.step(), Step::Stopped(StopReason::Requested));
    assert_eq!(rig.fake.starts, 2);
}

#[test]
fn queue_overflow_is_counted_and_the_reader_keeps_going() {
    let mut rig = Rig::new();
    // Nobody drains: 300 blocks of 240 frames into 256 slots.
    let steps = rig.steps(300);
    assert!(steps.iter().all(|s| matches!(s, Step::Read { .. })));
    let (blocks, frames) = rig.consumer.dropped_snapshot();
    assert_eq!(blocks, 300 - QUEUE_SLOTS as u64);
    assert_eq!(frames, blocks * 240);
    let committed: u64 = rig.pop_all().iter().map(|b| b.2).sum();
    assert_eq!(committed + frames, rig.reader.frame_cursor());
}

#[test]
fn frames_read_before_an_xrun_never_cross_the_gap() {
    let mut rig = Rig::new();
    rig.steps(10);
    rig.clock.set(rig.clock.get() + 300 * MS);
    assert_eq!(rig.pump(), Step::Recovered);
    rig.steps(10);
    let blocks = rig.pop_all();
    let split = blocks.iter().position(|(m, ..)| m.dropped_before.blocks > 0).expect("a marker");
    assert!(split > 0 && split < blocks.len());
    let (before, after) = blocks.split_at(split);
    // Before the marker nothing is counted lost; the marker is on the first
    // block after the restart, and no block lies in between.
    assert!(before.iter().all(|(m, ..)| m.dropped_before.blocks == 0));
    let (last, last_first, last_len) = before.last().unwrap();
    let (next, next_first, _) = &after[0];
    assert_eq!(next.dropped_before.blocks, 1);
    assert_eq!(next.dropped_before.estimated, next.dropped_before.frames, "marked estimated");
    assert_eq!(next.start_frame, last.start_frame + last_len + next.dropped_before.frames);
    // The pre-gap frames are the real ones read before; the post-gap frames
    // are the ones produced after the restart: the stalled ring was dropped.
    assert_eq!(u64::from(*last_first), last.start_frame);
    assert!(u64::from(*next_first) > last.start_frame + last_len + 14_000);
    // Timing from after the restart is never given to a block from before.
    assert!(next.observed_at > last.observed_at + Duration::from_millis(290));
    assert!(after.iter().all(|(m, ..)| m.observed_at >= next.observed_at));
}

#[test]
fn loss_across_xrun_refusal_and_overflow_adds_up() {
    let mut rig = Rig::new();
    rig.steps(10);
    rig.fake.refuse_next = 2;
    rig.steps(5);
    rig.fake.inject_xrun();
    rig.steps(5);
    rig.fake.refuse_next = 1;
    // Overflow the queue: never drained until the end.
    rig.steps(300);
    let (_, dropped_frames) = rig.consumer.dropped_snapshot();
    let committed: u64 = rig.pop_all().iter().map(|b| b.2).sum();
    // Every frame the reader counted is committed or dropped, once.
    assert_eq!(committed + dropped_frames, rig.reader.frame_cursor());
    assert!(dropped_frames >= rig.counters.estimated_lost_frames() + rig.counters.quarantined_frames());
    assert_eq!(rig.counters.xruns(), 1);
    assert_eq!(rig.counters.refused_blocks(), 3);
}

#[test]
fn a_pump_calls_wait_status_now_read_and_never_a_second_status() {
    let mut rig = Rig::new();
    let log = Rc::new(std::cell::RefCell::new(Vec::new()));
    rig.fake.log = Some(log.clone());
    rig.clock.set(rig.clock.get() + 5 * MS);
    let clock = rig.clock.clone();
    let clock_log = log.clone();
    let step = rig.reader.pump(&mut rig.fake, &mut || {
        clock_log.borrow_mut().push("now");
        MonotonicNs::from_nanos(clock.get())
    });
    assert!(matches!(step, Step::Read { .. }), "{step:?}");
    assert_eq!(*log.borrow(), ["wait", "status", "now", "read"]);
    // More than one slot ready: more reads, still one status and one now.
    log.borrow_mut().clear();
    rig.clock.set(rig.clock.get() + 60 * MS);
    let clock = rig.clock.clone();
    let clock_log = log.clone();
    rig.reader.pump(&mut rig.fake, &mut || {
        clock_log.borrow_mut().push("now");
        MonotonicNs::from_nanos(clock.get())
    });
    assert_eq!(*log.borrow(), ["wait", "status", "now", "read", "read"], "2880 frames are two slots");
}

/// Start-up gap analysis (hardware run 2026-12-19: one gap right at stream
/// start, 441 frames in T1 and 245 in T2). Each test reproduces one
/// plausible start sequence through the reader, drainer and store, and says
/// what it yields. Only a refused first status loses frames equal to what
/// was ready, which is the size seen; the others lose nothing or one frame.
fn start_up_loss(rig: &mut Rig) -> (u64, u64) {
    let (mut store, mut drainer, _) = rig.store();
    rig.drain(&mut store, &mut drainer);
    let status = store.inventory(rig.base + Duration::from_nanos(rig.elapsed_ns())).remove(0);
    (status.gaps, status.lost_frames)
}

#[test]
fn start_up_a_spurious_empty_wake_loses_nothing() {
    let mut rig = Rig::new();
    rig.fake.wake_always = true;
    assert_eq!(rig.step(), Step::Read { frames: 240 });
    let mut rig = Rig::new();
    rig.fake.wake_always = true;
    assert_eq!(rig.pump(), Step::Idle, "a wake with no frames reads nothing");
    rig.steps(5);
    assert_eq!(start_up_loss(&mut rig), (0, 0));
}

#[test]
fn start_up_a_short_first_read_loses_nothing() {
    let mut rig = Rig::new();
    rig.fake.read_cap = Some(100);
    rig.steps(6);
    assert_eq!(start_up_loss(&mut rig), (0, 0));
}

#[test]
fn start_up_an_xrun_before_the_first_read_records_no_gap() {
    // Nothing was ever read, so there is no position to lose: the reader
    // restarts the stream and the first block is simply the first.
    let mut rig = Rig::new();
    rig.fake.inject_xrun();
    rig.steps(6);
    assert_eq!(rig.counters.xruns(), 1);
    assert_eq!(start_up_loss(&mut rig), (0, 0));
}

#[test]
fn start_up_a_trigger_that_is_restamped_loses_about_one_frame() {
    let mut rig = Rig::new();
    rig.fake.restamp_trigger_at = Some(3);
    rig.steps(8);
    let (gaps, lost) = start_up_loss(&mut rig);
    assert_eq!(gaps, 1);
    assert!(lost <= 2, "a restamp with no real loss is sized from the clock: {lost} frames");
}

#[test]
fn start_up_a_refused_first_status_loses_exactly_what_was_ready() {
    // Stamp 60 ms behind now: StampBehindNow. The frames ready are read out
    // and thrown away, then announced as one loss when the next block lands.
    for (ready_ms, frames) in [(5_100_000u64, 244u64), (9_200_000, 441)] {
        let mut rig = Rig::new();
        rig.fake.stale_next = 1;
        rig.clock.set(rig.clock.get() + ready_ms);
        assert!(matches!(rig.pump(), Step::Quarantined { .. }));
        rig.steps(6);
        let (gaps, lost) = start_up_loss(&mut rig);
        assert_eq!(gaps, 1);
        assert!(lost.abs_diff(frames) <= 1, "ready {ready_ms} ns -> {lost} frames lost, expected {frames}");
        assert_eq!(rig.counters.refused_blocks(), 1);
        assert_eq!(rig.counters.quarantined_frames(), lost);
    }
}

#[test]
fn start_up_after_a_20_ms_sleep_a_refused_first_status_would_lose_960_not_245() {
    // T2's loss was 245 frames after a 20 ms sleep, so a refused first
    // status does not explain T2 with a buffer that holds 20 ms.
    let mut rig = Rig::new();
    rig.fake.stale_next = 1;
    rig.clock.set(rig.clock.get() + 20 * MS);
    assert!(matches!(rig.pump(), Step::Quarantined { frames: 960 }));
    rig.steps(6);
    assert_eq!(start_up_loss(&mut rig), (1, 960));
}

#[test]
fn start_up_a_stream_that_runs_fast_for_a_quarter_second_is_rejected_by_the_store_once() {
    // Hardware run 2 (2026-12-19): for about the first 0.25 s the bluebox
    // was observed delivering 49 frames per ms (2.1% fast; frames ran 2.1 ms ahead of the
    // status clock per 100 ms), then 48. The statuses were fresh and
    // consistent (clock age in microseconds); the pair is not at fault.
    // Frame position drifts 5 ms against capture time by 0.25 s, the store's
    // early bound, and it rejects one block: one gap, one block lost.
    let mut rig = Rig::new();
    rig.fake.fast_start = Some((1.0208, 250 * MS));
    rig.steps(120);
    let (gaps, lost) = start_up_loss(&mut rig);
    assert_eq!(rig.counters.refused_blocks(), 0, "the reader sees nothing wrong");
    assert_eq!((rig.counters.xruns(), rig.counters.estimated_lost_frames()), (0, 0));
    assert_eq!(gaps, 1, "one rejection at the 5 ms bound");
    assert!((240..=500).contains(&lost), "one block: {lost} frames");

    // Control: the same run at the nominal rate has no gap.
    let mut rig = Rig::new();
    rig.steps(120);
    assert_eq!(start_up_loss(&mut rig), (0, 0));
}

/// The hardware trace shape: 49 frames/ms for 300 ms, then 48 with +33 ppm.
/// Steps jitter by +-40 us around 5 ms.
fn jitter_step(rig: &mut Rig, i: u32) -> Step {
    let jitter = [0i64, 40_000, 0, -40_000][(i % 4) as usize];
    rig.clock.set((rig.clock.get() as i64 + 5 * MS as i64 + jitter) as u64);
    rig.pump()
}

#[test]
fn warm_up_discards_the_fast_start_and_nothing_reaches_the_store_early() {
    let mut rig = Rig::warming();
    rig.fake.fast_start = Some((1.0208, 300 * MS));
    let mut steps = Vec::new();
    for i in 0..300 {
        steps.push(jitter_step(&mut rig, i));
        if i < 100 {
            assert!(rig.consumer.is_empty(), "step {i}: committed audio while warming");
        }
    }
    let first_read = steps.iter().position(|s| matches!(s, Step::Read { .. })).expect("it settles");
    assert!(steps[..first_read].iter().all(|s| matches!(s, Step::Skipped { .. } | Step::Idle)));
    let at_ms = (first_read as u64 + 1) * 5;
    assert!((450..=900).contains(&at_ms), "settled at {at_ms} ms");
    let c = rig.counters.clone();
    assert_eq!((c.warmups(), c.warming()), (1, false));
    let skipped_ms = c.warmup_skipped_ns() / 1_000_000;
    assert!(skipped_ms > 300 + 6, "the transient and the settling time were skipped: {skipped_ms} ms");
    assert!(c.warmup_skipped_frames().abs_diff(c.warmup_skipped_ns() * 48 / 1_000_000) <= 50);
    assert!(c.warmup_last_ns() > 400 * MS && c.warmup_last_ns() < 900 * MS);
    let (mut store, mut drainer, _) = rig.store();
    rig.drain(&mut store, &mut drainer);
    let status = store.inventory(rig.base + Duration::from_nanos(rig.elapsed_ns())).remove(0);
    assert_eq!((status.gaps, status.lost_frames), (0, 0), "red without warm-up: the earlier 1-gap test");
    let blocks = rig.pop_all();
    assert!(blocks.is_empty(), "drained above");
    assert!(frames_of(&steps) > 0 && c.refused_blocks() == 0 && c.xruns() == 0);
}

#[test]
fn a_stream_that_never_settles_times_out_with_a_distinct_stop() {
    let mut rig = Rig::warming();
    rig.fake.fast_start = Some((1.0208, 1_000_000 * MS));
    let mut stopped = None;
    for i in 0..400 {
        if let Step::Stopped(reason) = jitter_step(&mut rig, i) {
            stopped = Some((reason, rig.elapsed_ns()));
            break;
        }
        assert!(rig.consumer.is_empty());
    }
    let (reason, at) = stopped.expect("warm-up must time out");
    assert_eq!(reason, StopReason::WarmupTimeout);
    assert!((1_500 * MS..1_560 * MS).contains(&at), "at {} ms", at / MS);
    assert_eq!(rig.counters.stop_code(), 7);
    assert!(rig.counters.warming(), "never finished");
    assert!(rig.counters.warmup_skipped_frames() > 0);
}

#[test]
fn every_restart_warms_up_again_and_records_one_gap() {
    let mut rig = Rig::warming();
    for i in 0..150 {
        jitter_step(&mut rig, i);
    }
    assert_eq!((rig.counters.warmups(), rig.counters.warming()), (1, false));
    let before = rig.fake.starts;
    rig.fake.inject_xrun();
    let mut reads_while_warming = 0;
    let mut recovered = false;
    for i in 0..200 {
        match jitter_step(&mut rig, i) {
            Step::Recovered => recovered = true,
            Step::Read { .. } if rig.counters.warming() => reads_while_warming += 1,
            _ => {}
        }
        if recovered && !rig.counters.warming() {
            break;
        }
    }
    assert!(recovered && rig.fake.starts == before + 1);
    assert_eq!((rig.counters.xruns(), rig.counters.warmups(), rig.counters.warming()), (1, 2, false));
    assert_eq!(reads_while_warming, 0);
    rig.steps(20);
    let (mut store, mut drainer, _) = rig.store();
    rig.drain(&mut store, &mut drainer);
    let status = store.inventory(rig.base + Duration::from_nanos(rig.elapsed_ns())).remove(0);
    assert_eq!(status.gaps, 1, "one gap for the whole restart: {status:?}");
}

#[test]
fn a_failed_status_after_resume_does_not_strand_a_prepared_stream() {
    let mut rig = Rig::new();
    rig.steps(5);
    rig.fake.state_override = Some(State::Suspended);
    rig.fake.resume_leaves_prepared = true;
    assert_eq!(rig.step(), Step::Recovered);
    // The status that should have found Prepared fails; the flag survives.
    rig.fake.status_errs.push_back(Errno::EAGAIN);
    assert_eq!(rig.step(), Step::Idle);
    assert_eq!(rig.fake.starts, 1);
    assert_eq!(rig.step(), Step::Recovered, "the next status still starts it");
    assert_eq!(rig.fake.starts, 2);
    assert!(frames_of(&rig.steps(10)) > 0);
}

#[test]
fn the_pump_after_a_resume_takes_a_status_without_waiting() {
    let mut rig = Rig::new();
    rig.steps(5);
    rig.fake.state_override = Some(State::Suspended);
    rig.fake.resume_leaves_prepared = true;
    let log = Rc::new(std::cell::RefCell::new(Vec::new()));
    rig.fake.log = Some(log.clone());
    assert_eq!(rig.step(), Step::Recovered);
    log.borrow_mut().clear();
    rig.step();
    assert_eq!(*log.borrow(), ["status", "start"], "no wait: a Prepared stream never wakes it");
}

#[test]
fn a_resume_that_says_ok_while_still_suspended_stops_instead_of_spinning() {
    let mut rig = Rig::new();
    rig.steps(5);
    rig.fake.state_override = Some(State::Suspended);
    rig.fake.resume_keeps_state = true;
    let mut stopped = None;
    for _ in 0..50 {
        if let Step::Stopped(reason) = rig.step() {
            stopped = Some(reason);
            break;
        }
    }
    assert_eq!(stopped, Some(StopReason::RecoveryFailed));
    assert!(rig.fake.resumes <= RECOVERY_ATTEMPTS + 1, "{} resumes", rig.fake.resumes);
}

#[test]
fn an_xrun_during_a_restarts_warm_up_is_a_new_counted_episode() {
    // Hardware (2026-12-19 deploy): warmups ran ahead of xruns, because an xrun
    // after a restart's good statuses but before its warm-up ended was taken
    // for the same episode: not counted, not toward the storm bound.
    let mut rig = Rig::warming();
    for i in 0..150 {
        jitter_step(&mut rig, i);
    }
    rig.fake.inject_xrun();
    let mut i = 150;
    while !matches!(jitter_step(&mut rig, i), Step::Recovered) {
        i += 1;
        assert!(i < 400);
    }
    assert_eq!(rig.counters.xruns(), 1);
    // Good statuses inside the new warm-up, then another overrun.
    for j in 0..30 {
        jitter_step(&mut rig, 1000 + j);
    }
    assert!(rig.counters.warming());
    assert_eq!(rig.counters.xruns(), 1);
    rig.fake.inject_xrun();
    for j in 0..5 {
        jitter_step(&mut rig, 2000 + j);
    }
    assert_eq!(rig.counters.xruns(), 2, "a second overrun in the warm-up is its own episode");
    assert_eq!(rig.counters.xruns_in_warmup(), 1);
}

#[test]
fn six_xruns_inside_warm_ups_stop_the_reader_for_a_reopen() {
    let mut rig = Rig::warming();
    for i in 0..150 {
        jitter_step(&mut rig, i);
    }
    let mut stopped = None;
    'outer: for round in 0..12u32 {
        rig.fake.inject_xrun();
        for j in 0..40 {
            if let Step::Stopped(reason) = jitter_step(&mut rig, 3000 + round * 100 + j) {
                stopped = Some(reason);
                break 'outer;
            }
        }
    }
    assert_eq!(stopped, Some(StopReason::XrunStorm));
    assert!(rig.counters.xruns() >= 6);
}
