//! The reader against a real capture device. Every test here is `#[ignore]`d:
//! they open an ALSA device, and a device that is already capturing (the
//! live audiod) must not be disturbed. Run one at a time, with audiod stopped:
//!
//! ```text
//! KAIJUTSU_TEST_PCM=plughw:CARD=bluebox,DEV=0 \
//!   cargo test -p kaijutsu-audio-runtime --lib hardware_ -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! Run them in BOTH profiles. A release build once read every status as zeros
//! (alsa-rs wrote through a pointer derived from `&self`; the optimizer assumed
//! the buffer unchanged) while every debug run passed; capture now owns its
//! status buffer, and these tests are the only check that a status read in the
//! optimized build is real. The release command adds `--release`:
//!
//! ```text
//! KAIJUTSU_TEST_PCM=plughw:CARD=bluebox,DEV=0 nice -n 19 \
//!   cargo test --release -p kaijutsu-audio-runtime --lib hardware_open_and_read hardware_sleep \
//!   -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! `KAIJUTSU_TEST_RATE` (default 48000) is the device's native rate. The
//! reader runs on the test thread at normal priority; what these tests check
//! is the ALSA timestamps and recovery, not the RT scheduling.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use alsa::pcm::{State, TstampType};

use super::alsa_pcm::{open_capture, open_capture_forced, AlsaPcm};
use super::alsa_status::{observe, MonotonicNs, StatusSnapshot, Timebase, TriggerWatch};
use super::capture::take_origin;
use super::reader::{CapturePcm, Errno, Reader, ReaderConfig, ReaderCounters, Step};
use super::{PcmCaptureConsumer, PcmCaptureQueue, QueueDrainer};
use crate::pcm_history::PcmHistoryStore;


const ADDRESS: &str = "pcm:hardware";

/// Print the open's tracing lines (hardware parameters, warnings) to stderr.
fn init_tracing() {
    let _ = tracing_subscriber::fmt().with_writer(std::io::stderr).with_ansi(false).try_init();
}

fn device() -> String {
    std::env::var("KAIJUTSU_TEST_PCM").expect("set KAIJUTSU_TEST_PCM, e.g. plughw:CARD=bluebox,DEV=0")
}

/// The ALSA name to open: the endpoint's own `alsa_pcm_name()` (card by
/// index, as audiod opens it) for the card `KAIJUTSU_TEST_PCM` names by id or
/// index, so the tests open exactly what production would.
fn pcm_name() -> String {
    let name = device();
    let card = name.split([':', ',']).find_map(|part| part.strip_prefix("CARD=")).unwrap_or("").to_string();
    crate::devices::scan()
        .ok()
        .and_then(|endpoints| {
            endpoints.into_iter().find(|e| e.card_id == card || e.card_index.to_string() == card || e.alsa_pcm_name() == name)
        })
        .map_or(name, |endpoint| endpoint.alsa_pcm_name())
}

fn native_rate() -> u32 {
    std::env::var("KAIJUTSU_TEST_RATE").ok().map_or(48_000, |rate| rate.parse().expect("KAIJUTSU_TEST_RATE is a number"))
}

/// Records what each status said, and when it was read.
struct Probe {
    inner: AlsaPcm,
    rate: u32,
    /// `now - htstamp`, nanoseconds, with `now` read right after the status.
    stamp_age_ns: Vec<i64>,
    delay: Vec<i64>,
    avail: Vec<i64>,
    /// Step in `htstamp - delay / rate` between consecutive running statuses.
    capture_step_ns: Vec<i64>,
    last_capture_ns: Option<i64>,
    /// First running status's capture time less the trigger stamp.
    first_capture_minus_trigger_ns: Option<i64>,
    /// The first 20 statuses of any state, with when they were read and what
    /// `observe` made of them.
    first_statuses: Vec<String>,
    /// Every status `observe` refused: index, state, age, avail, the error.
    refusals: Vec<String>,
    statuses: u64,
    buffer: i64,
    watch: TriggerWatch,
    started: Instant,
    /// Preallocated; `status` pushes only while capacity remains, so a long
    /// run stops recording rather than allocating.
    timings: Vec<Timing>,
    wake_ns: u64,
    /// Written by the reader's clock closure each time `observe`'s `now` is read.
    now_cell: std::rc::Rc<std::cell::Cell<u64>>,
}

/// One pump's clock readings, all CLOCK_MONOTONIC nanoseconds.
#[derive(Clone, Copy, Default)]
struct Timing {
    /// Right after `wait` returned ready.
    wake: u64,
    /// Just before and just after the status ioctl.
    pre: u64,
    post: u64,
    /// The `now` handed to `observe`.
    now: u64,
    htstamp: u64,
    avail: i64,
    delay: i64,
    /// The stream's trigger stamp: it changes at every prepare/start.
    trigger: u64,
}

impl Probe {
    fn new(inner: AlsaPcm, rate: u32, buffer: i64, now_cell: std::rc::Rc<std::cell::Cell<u64>>) -> Self {
        Self {
            inner, rate, stamp_age_ns: Vec::new(), delay: Vec::new(), avail: Vec::new(),
            capture_step_ns: Vec::new(), last_capture_ns: None, first_capture_minus_trigger_ns: None,
            first_statuses: Vec::new(), refusals: Vec::new(), statuses: 0, buffer, watch: TriggerWatch::new(), started: Instant::now(),
            timings: Vec::with_capacity(200_000), wake_ns: 0, now_cell,
        }
    }
}

impl CapturePcm for Probe {
    fn wait(&mut self, timeout_ms: i32) -> Result<bool, Errno> {
        let ready = self.inner.wait(timeout_ms);
        if matches!(ready, Ok(true)) {
            self.wake_ns = MonotonicNs::now().unwrap().as_nanos();
        }
        ready
    }

    fn status(&mut self) -> Result<StatusSnapshot, Errno> {
        if let Some(prev) = self.timings.last_mut()
            && prev.now == 0
        {
            prev.now = self.now_cell.get();
        }
        let pre = MonotonicNs::now().unwrap().as_nanos();
        let status = self.inner.status()?;
        let post = MonotonicNs::now().unwrap().as_nanos();
        if self.timings.len() < self.timings.capacity() {
            self.timings.push(Timing { wake: self.wake_ns, pre, post, now: 0, htstamp: status.htstamp.as_nanos(), avail: status.avail, delay: status.delay, trigger: status.trigger.as_nanos() });
        }
        let now_mono = MonotonicNs::now().unwrap();
        let now = now_mono.as_nanos() as i64;
        let verdict = observe(status, Timebase { rate: self.rate, buffer: self.buffer, now: now_mono }, &mut self.watch);
        let line = format!(
            "#{} t={:.1}ms {:?} age={}ns avail={} delay={} trigger_age={}ns -> {:?}",
            self.statuses, self.started.elapsed().as_secs_f64() * 1e3, status.state, now - status.htstamp.as_nanos() as i64,
            status.avail, status.delay, now - status.trigger.as_nanos() as i64, verdict
        );
        if self.first_statuses.len() < 20 {
            self.first_statuses.push(line.clone());
        }
        if verdict.is_err() && self.refusals.len() < 1000 {
            self.refusals.push(line);
        }
        self.statuses += 1;
        if status.state == State::Running {
            self.stamp_age_ns.push(now - status.htstamp.as_nanos() as i64);
            self.delay.push(status.delay);
            self.avail.push(status.avail);
            let capture = status.htstamp.as_nanos() as i64 - status.delay * 1_000_000_000 / i64::from(self.rate);
            if let Some(last) = self.last_capture_ns {
                self.capture_step_ns.push(capture - last);
            } else {
                self.first_capture_minus_trigger_ns = Some(capture - status.trigger.as_nanos() as i64);
            }
            self.last_capture_ns = Some(capture);
        }
        Ok(status)
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Errno> {
        self.inner.read(buf)
    }

    fn prepare(&mut self) -> Result<(), Errno> {
        self.inner.prepare()
    }

    fn start(&mut self) -> Result<(), Errno> {
        self.inner.start()
    }

    fn resume(&mut self) -> Result<(), Errno> {
        self.inner.resume()
    }
}

fn describe(name: &str, values: &mut [i64]) {
    if values.is_empty() {
        println!("{name}: no samples");
        return;
    }
    values.sort_unstable();
    let at = |q: f64| values[((values.len() - 1) as f64 * q) as usize];
    println!("{name}: n={} min={} p50={} p99={} max={}", values.len(), values[0], at(0.5), at(0.99), values[values.len() - 1]);
}

/// A device opened and configured, a reader on it, and a store the drained
/// blocks land in. The stream is prepared, not started.
struct Live {
    reader: Reader,
    pcm: Probe,
    consumer: PcmCaptureConsumer,
    counters: Arc<ReaderCounters>,
    store: PcmHistoryStore,
    drainer: QueueDrainer,
    generation: uuid::Uuid,
    /// Quarantines and restarts the reader reported, with when and where.
    events: Vec<String>,
    started: Instant,
    now_cell: std::rc::Rc<std::cell::Cell<u64>>,
}

impl Live {
    fn open() -> Self {
        Self::open_with(open_capture(&pcm_name(), native_rate()).expect("open the capture device"))
    }

    fn open_with(opened: super::capture::OpenedCapture<AlsaPcm>) -> Self {
        println!("{}", opened.pcm.dump());
        let (mode, kind) = opened.pcm.tstamp().unwrap();
        assert!(mode && kind == TstampType::Monotonic, "tstamp reads back {mode} {kind:?}");
        let format = opened.format;
        let parts = PcmCaptureQueue::split(format).unwrap();
        let counters = Arc::new(ReaderCounters::default());
        let origin = take_origin().unwrap();
        let config = ReaderConfig { format, buffer: opened.buffer, origin, epoch_origin_ns: 1_000_000_000_000, warmup: true };
        let now_cell = std::rc::Rc::new(std::cell::Cell::new(0));
        let reader = Reader::new(parts.producer, config, counters.clone(), Arc::new(AtomicBool::new(false)));
        let mut store = PcmHistoryStore::default();
        let generation = store.watch_started(ADDRESS, format, Instant::now()).unwrap();
        store.note_stamp_verified(ADDRESS);
        Self {
            reader, pcm: Probe::new(opened.pcm, native_rate(), opened.buffer, now_cell.clone()), consumer: parts.consumer, counters, store,
            drainer: QueueDrainer::new(ADDRESS.into(), format), generation,
            events: Vec::new(), started: Instant::now(), now_cell,
        }
    }

    fn start(&mut self) {
        self.pcm.start().expect("start the stream");
    }

    /// Pump on this thread for `duration`, draining into the store as it goes.
    fn run(&mut self, duration: Duration) {
        let cell = self.now_cell.clone();
        let mut clock = move || {
            let now = MonotonicNs::now().unwrap();
            cell.set(now.as_nanos());
            now
        };
        let end = Instant::now() + duration;
        while Instant::now() < end {
            let step = self.reader.pump(&mut self.pcm, &mut clock);
            match step {
                Step::Stopped(reason) => {
                    self.report();
                    panic!("the reader stopped: {reason:?}");
                }
                Step::Recovering => std::thread::sleep(Duration::from_millis(1)),
                Step::Quarantined { .. } | Step::Recovered if self.events.len() < 40 => self.events.push(format!(
                    "t={:.1}ms {step:?} frame_cursor={}", self.started.elapsed().as_secs_f64() * 1e3, self.reader.frame_cursor()
                )),
                _ => {}
            }
            self.drainer.drain(&mut self.consumer, &mut self.store, Instant::now());
            // The owner thread does this in production.
            self.store.note_reader(ADDRESS, self.counters.warming(), self.counters.warmup_skipped_frames(), self.counters.xruns());
        }
    }

    /// Everything useful for working out a failure; call before asserting.
    fn report(&mut self) {
        let counters = &self.counters;
        println!(
            "counters: xruns={} suspends={} refused_blocks={} quarantined_frames={} estimated_lost_frames={} stop_code={} stop_errno={}",
            counters.xruns(), counters.suspends(), counters.refused_blocks(), counters.quarantined_frames(),
            counters.estimated_lost_frames(), counters.stop_code(), counters.stop_errno()
        );
        println!(
            "warm-up: warmups={} warming={} took_ms={} skipped_frames={} skipped_audio_ms={}",
            counters.warmups(), counters.warming(), counters.warmup_last_ns() / 1_000_000,
            counters.warmup_skipped_frames(), counters.warmup_skipped_ns() / 1_000_000
        );
        println!("frame_cursor={} statuses={}", self.reader.frame_cursor(), self.pcm.statuses);
        if let Some(last) = self.pcm.timings.last_mut()
            && last.now == 0
        {
            last.now = self.now_cell.get();
        }
        let split = |f: fn(&Timing) -> i64| -> Vec<i64> {
            self.pcm.timings.iter().filter(|t| t.now != 0 && t.wake != 0).map(f).collect()
        };
        describe("wake -> status start (ns)", &mut split(|t| t.pre as i64 - t.wake as i64));
        describe("status call duration (ns)", &mut split(|t| t.post as i64 - t.pre as i64));
        describe("status end -> now for observe (ns)", &mut split(|t| t.now as i64 - t.post as i64));
        describe("clock age, now - htstamp (ns)", &mut split(|t| t.now as i64 - t.htstamp as i64));
        self.rate_series();
        println!("first statuses:\n  {}", self.pcm.first_statuses.join("\n  "));
        println!("refused statuses ({}):\n  {}", self.pcm.refusals.len(), self.pcm.refusals.iter().take(20).cloned().collect::<Vec<_>>().join("\n  "));
        println!("reader events:\n  {}", self.events.join("\n  "));
        println!("{}", self.pcm.inner.dump());
    }

    /// Frame position against capture time, per 100 ms window: how far the
    /// frames have run ahead of the status clock (a positive `ahead` that
    /// grows is a stream faster than its stamps; the store rejects at 5 ms)
    /// and the rate over the window against 48 kHz. The first 4 s only.
    fn rate_series(&self) {
        let rate = f64::from(native_rate());
        println!("rate series, one block per start of the stream (a restart after an xrun is a new one):");
        println!("  window_start_ms statuses mean_avail window_ppm ahead_ms (cumulative)");
        let mut segment_trigger = None;
        let (mut t0, mut frames, mut first): (u64, f64, Option<(f64, f64)>) = (0, 0.0, None);
        let mut window = (0u64, 0usize, 0i64, (0.0f64, 0.0f64));
        let mut skipping = false;
        for t in &self.pcm.timings {
            if segment_trigger != Some(t.trigger) {
                segment_trigger = Some(t.trigger);
                (t0, frames, first, window, skipping) = (t.pre, 0.0, None, (0, 0, 0, (0.0, 0.0)), false);
                println!("  -- stream start #{} (trigger {})", self.series_index(t.trigger), t.trigger);
            }
            let capture = t.htstamp as f64 - t.delay as f64 * 1e9 / rate;
            let (c0, f0) = *first.get_or_insert((capture, frames));
            let ahead = (frames - f0) / rate * 1e3 - (capture - c0) / 1e6;
            let ms = (t.pre - t0) / 1_000_000;
            if ms >= 4_000 {
                skipping = true;
            }
            if skipping {
                frames += t.avail as f64;
                continue;
            }
            if ms / 100 != window.0 && window.1 > 0 {
                let (n, sum, (cf, cc)) = (window.1, window.2, window.3);
                let ppm = if capture > cc { ((frames - cf) / rate / ((capture - cc) / 1e9) - 1.0) * 1e6 } else { 0.0 };
                println!("  {:>5} {n:>3} {:>6.0} {ppm:>8.0} {ahead:>7.2}", window.0 * 100, sum as f64 / n as f64);
                window = (ms / 100, 0, 0, (frames, capture));
            }
            if window.1 == 0 {
                window.0 = ms / 100;
                window.3 = (frames, capture);
            }
            window.1 += 1;
            window.2 += t.avail;
            frames += t.avail as f64;
        }
    }

    /// 1-based position of `trigger` among the distinct trigger stamps seen.
    fn series_index(&self, trigger: u64) -> usize {
        let mut seen: Vec<u64> = Vec::new();
        for t in &self.pcm.timings {
            if seen.last() != Some(&t.trigger) {
                seen.push(t.trigger);
            }
            if t.trigger == trigger {
                break;
            }
        }
        seen.len()
    }

    fn status(&mut self) -> crate::pcm_history::PcmSourceStatus {
        self.store.inventory(Instant::now()).remove(0)
    }
}

#[test]
#[ignore = "needs a USB capture device: KAIJUTSU_TEST_PCM=plughw:CARD=bluebox,DEV=0; run on a host with that device"]
fn hardware_open_and_read_for_ten_seconds() {
    init_tracing();
    let mut live = Live::open();
    live.start();
    live.run(Duration::from_secs(10));
    let status = live.status();
    live.report();
    println!("{status:#?}");
    describe("now - htstamp (ns)", &mut live.pcm.stamp_age_ns.clone());
    describe("delay (frames)", &mut live.pcm.delay.clone());
    describe("avail (frames)", &mut live.pcm.avail.clone());
    describe("step in htstamp - delay/rate (ns)", &mut live.pcm.capture_step_ns.clone());
    println!("first capture - trigger (ns): {:?}", live.pcm.first_capture_minus_trigger_ns);
    let (min, max) = (
        live.pcm.stamp_age_ns.iter().copied().min().expect("statuses were read"),
        live.pcm.stamp_age_ns.iter().copied().max().unwrap(),
    );
    // htstamp may sit up to 1 ms ahead of `now`, which is observe's allowance.
    assert!(min >= -1_000_000 && max <= 5_000_000, "every status needs -1 ms <= now - htstamp <= 5 ms, saw {min}..{max} ns");
    assert!(!status.warming && live.counters.warmups() == 1, "one warm-up, finished");
    assert_eq!(status.warmup_skipped_frames, live.counters.warmup_skipped_frames(), "inventory carries the skipped frames");
    assert!(status.warmup_skipped_frames > 0);
    assert!(live.counters.warmup_last_ns() < 1_500_000_000, "settled well inside the timeout");
    assert_eq!(status.gaps, 0, "no gap after warm-up");
    assert_eq!((live.counters.xruns(), live.counters.refused_blocks()), (0, 0));
    let drift = status.drift_ppm.expect("ten seconds fit a rate");
    assert!(drift.abs() <= 200.0, "fitted rate is {drift} ppm from nominal");
}

#[test]
#[ignore = "needs a USB capture device: KAIJUTSU_TEST_PCM=plughw:CARD=bluebox,DEV=0; run on a host with that device"]
fn hardware_sleep_20ms_after_start_leaves_no_gap() {
    // The late first receipt that split coverage under cpal (ba588c967),
    // on the real device.
    init_tracing();
    let mut live = Live::open();
    live.start();
    std::thread::sleep(Duration::from_millis(20));
    live.run(Duration::from_secs(4));
    let status = live.status();
    live.report();
    println!("{status:#?}");
    println!("first capture - trigger (ns): {:?}", live.pcm.first_capture_minus_trigger_ns);
    assert_eq!(status.gaps, 0, "a late first read must not split coverage");
    assert_eq!((live.counters.xruns(), live.counters.refused_blocks()), (0, 0));
    assert!(!status.warming && live.counters.warmups() == 1, "one warm-up, finished");
    assert!(status.covered_seconds > 2.5, "3 s after warm-up: {status:?}");
}

#[test]
#[ignore = "needs a USB capture device: KAIJUTSU_TEST_PCM=plughw:CARD=bluebox,DEV=0; run on a host with that device"]
fn hardware_sleep_longer_than_the_buffer_recovers_in_place() {
    init_tracing();
    let mut live = Live::open();
    live.start();
    live.run(Duration::from_secs(2));
    let before = live.status();
    live.report();
    assert_eq!(before.gaps, 0);
    // The buffer holds 200 ms; 400 ms overruns it.
    std::thread::sleep(Duration::from_millis(400));
    live.run(Duration::from_secs(2));
    let after = live.status();
    live.report();
    println!("{after:#?} xruns={} estimated_lost={}", live.counters.xruns(), live.counters.estimated_lost_frames());
    assert_eq!(live.counters.xruns(), 1, "one xrun episode");
    assert_eq!(live.counters.warmups(), 2, "the restart warmed up again");
    assert!(!after.warming, "and finished");
    assert_eq!(after.generation, live.generation, "recovered in place: the generation does not change");
    assert_eq!(after.gaps, 1, "one gap");
    assert!(after.head_frame > before.head_frame, "flowing again");
}

#[test]
#[ignore = "needs a USB capture device: KAIJUTSU_TEST_PCM=plughw:CARD=bluebox,DEV=0; run on a host with that device"]
fn hardware_ten_open_close_cycles_with_output_open() {
    use crate::audio_sched::{open_output, StreamErrors};
    use crate::devices::{scan, OutputTarget};
    // Opening capture beside running playback wedged the bluebox until it was
    // power-cycled (2026-12-19). Do not run this without meaning to.
    assert!(
        std::env::var("KAIJUTSU_TEST_PCM_WITH_OUTPUT").is_ok_and(|value| value == "1"),
        "refusing: this opens capture beside running playback, which once wedged the device; set KAIJUTSU_TEST_PCM_WITH_OUTPUT=1 to run it"
    );
    // Playback opens first, as audiod orders them; it stays open throughout.
    let name = device();
    let endpoint = scan()
        .expect("scan the sound cards")
        .into_iter()
        .find(|endpoint| endpoint.alsa_pcm_name() == name || format!("plughw:CARD={},DEV={}", endpoint.card_id, endpoint.device) == name)
        .unwrap_or_else(|| panic!("no sound card matches {name}"));
    let _output = open_output(&OutputTarget::Device(endpoint), StreamErrors::new()).expect("open the output");
    for cycle in 0..10 {
        init_tracing();
    let mut live = Live::open();
        live.start();
        // Sample the stream's own view every 100 ms, so a stream that never
        // delivers still says what state it is in.
        for tick in 0..12 {
            live.run(Duration::from_millis(100));
            match live.pcm.inner.status() {
                Ok(s) => println!("cycle {cycle} +{}ms: state={:?} avail={} delay={} trigger={:?}", (tick + 1) * 100, s.state, s.avail, s.delay, s.trigger),
                Err(errno) => println!("cycle {cycle} +{}ms: status errno {}", (tick + 1) * 100, errno.0),
            }
        }
        live.report();
        let status = live.status();
        println!("cycle {cycle}: gaps={} covered={:.2}s refused={}", status.gaps, status.covered_seconds, live.counters.refused_blocks());
        assert_eq!(live.counters.refused_blocks(), 0, "cycle {cycle}: a block was refused");
        assert_eq!((status.gaps, live.counters.xruns()), (0, 0), "cycle {cycle}");
        assert!(status.covered_seconds > 0.3, "cycle {cycle}: {status:?}");
        assert!(!status.warming, "cycle {cycle}: still warming at 1.2 s");
        // Dropping `live` closes the PCM before the next cycle opens it.
    }
}

/// Capture for `KAIJUTSU_TEST_SOAK_SECS` (default 60) at a geometry given by
/// `KAIJUTSU_TEST_PERIOD` and `KAIJUTSU_TEST_BUFFER` (frames), and print how
/// close the stream comes to overrunning: the distribution of frames ready at
/// each wake, the longest gap between statuses, xruns and warm-ups. This is
/// the experiment that says whether the buffer, not only the period, matters.
/// Run it with no playback open first (no wedge risk); beside playback it
/// refuses a mismatched geometry without `KAIJUTSU_TEST_ALLOW_MISMATCH=1`.
#[test]
#[ignore = "needs a USB capture device: KAIJUTSU_TEST_PCM=plughw:CARD=bluebox,DEV=0; run on a host with that device"]
fn hardware_geometry_soak() {
    init_tracing();
    let env = |key: &str| std::env::var(key).unwrap_or_else(|_| panic!("set {key}")).parse::<i64>().expect("a number of frames");
    let secs = std::env::var("KAIJUTSU_TEST_SOAK_SECS").ok().map_or(60, |s| s.parse().expect("seconds"));
    let opened = open_capture_forced(&pcm_name(), native_rate(), env("KAIJUTSU_TEST_PERIOD"), env("KAIJUTSU_TEST_BUFFER"))
        .expect("open the capture device at that geometry");
    let mut live = Live::open_with(opened);
    // KAIJUTSU_TEST_RT=<priority> runs this reader thread real-time, as the
    // production reader is, so the soak and the deploy compare.
    if let Some(priority) = std::env::var("KAIJUTSU_TEST_RT").ok().map(|p| p.parse::<u8>().expect("an RT priority 1-99")) {
        match crate::scheduling::set_priority(priority) {
            Ok(()) => println!("reader thread at SCHED_RR {priority}"),
            Err(error) => println!("WARNING: {error}; the soak runs at normal priority"),
        }
    } else {
        println!("reader thread at normal priority (set KAIJUTSU_TEST_RT=<prio> for RT)");
    }
    live.start();
    live.run(Duration::from_secs(secs));
    crate::scheduling::normal_priority();
    live.report();
    let c = &live.counters;
    println!(
        "soak: secs={secs} xruns={} xruns_in_warmup={} warmups={} avail_max={} status_gap_max_ms={:.1}",
        c.xruns(), c.xruns_in_warmup(), c.warmups(), c.avail_max(), c.status_gap_max_ns() as f64 / 1e6
    );
    let mut avail = live.pcm.avail.clone();
    describe("frames ready per wake", &mut avail);
    assert_eq!(c.xruns(), 0, "the stream overran at this geometry");
}
