//! The reader against a real capture device. Every test here is `#[ignore]`d:
//! they open an ALSA device, and a device that is already capturing (the
//! live audiod) must not be disturbed. Run one at a time, with audiod stopped:
//!
//! ```text
//! KAIJUTSU_TEST_PCM=plughw:CARD=bluebox,DEV=0 \
//!   cargo test -p kaijutsu-audio-runtime --lib hardware_ -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! `KAIJUTSU_TEST_RATE` (default 48000) is the device's native rate. The
//! reader runs on the test thread at normal priority; what these tests check
//! is the ALSA timestamps and recovery, not the RT scheduling.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use alsa::pcm::{State, TstampType};

use super::alsa_pcm::{open_capture, AlsaPcm};
use super::alsa_status::{MonotonicNs, StatusSnapshot};
use super::capture::take_origin;
use super::reader::{CapturePcm, Errno, Reader, ReaderConfig, ReaderCounters, Step};
use super::{PcmCaptureConsumer, PcmCaptureQueue, QueueDrainer};
use crate::pcm_history::PcmHistoryStore;


const ADDRESS: &str = "pcm:hardware";

fn device() -> String {
    std::env::var("KAIJUTSU_TEST_PCM").expect("set KAIJUTSU_TEST_PCM, e.g. plughw:CARD=bluebox,DEV=0")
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
}

impl Probe {
    fn new(inner: AlsaPcm, rate: u32) -> Self {
        Self {
            inner, rate, stamp_age_ns: Vec::new(), delay: Vec::new(), avail: Vec::new(),
            capture_step_ns: Vec::new(), last_capture_ns: None, first_capture_minus_trigger_ns: None,
        }
    }
}

impl CapturePcm for Probe {
    fn wait(&mut self, timeout_ms: i32) -> Result<bool, Errno> {
        self.inner.wait(timeout_ms)
    }

    fn status(&mut self) -> Result<StatusSnapshot, Errno> {
        let status = self.inner.status()?;
        let now = MonotonicNs::now().unwrap().as_nanos() as i64;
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
}

impl Live {
    fn open() -> Self {
        let opened = open_capture(&device(), native_rate()).expect("open the capture device");
        let (mode, kind) = opened.pcm.tstamp().unwrap();
        assert!(mode && kind == TstampType::Monotonic, "tstamp reads back {mode} {kind:?}");
        let format = opened.format;
        let parts = PcmCaptureQueue::split(format).unwrap();
        let counters = Arc::new(ReaderCounters::default());
        let origin = take_origin().unwrap();
        let config = ReaderConfig { format, buffer: opened.buffer, origin, epoch_origin_ns: 1_000_000_000_000 };
        let reader = Reader::new(parts.producer, config, counters.clone(), Arc::new(AtomicBool::new(false)));
        let mut store = PcmHistoryStore::default();
        let generation = store.watch_started(ADDRESS, format, Instant::now()).unwrap();
        Self {
            reader, pcm: Probe::new(opened.pcm, native_rate()), consumer: parts.consumer, counters, store,
            drainer: QueueDrainer::new(ADDRESS.into(), format), generation,
        }
    }

    fn start(&mut self) {
        self.pcm.start().expect("start the stream");
    }

    /// Pump on this thread for `duration`, draining into the store as it goes.
    fn run(&mut self, duration: Duration) {
        let mut clock = || MonotonicNs::now().unwrap();
        let end = Instant::now() + duration;
        while Instant::now() < end {
            match self.reader.pump(&mut self.pcm, &mut clock) {
                Step::Stopped(reason) => panic!("the reader stopped: {reason:?}"),
                Step::Recovering => std::thread::sleep(Duration::from_millis(1)),
                Step::Idle | Step::Read { .. } | Step::Quarantined { .. } | Step::Recovered => {}
            }
            self.drainer.drain(&mut self.consumer, &mut self.store, Instant::now());
        }
    }

    fn status(&mut self) -> crate::pcm_history::PcmSourceStatus {
        self.store.inventory(Instant::now()).remove(0)
    }
}

#[test]
#[ignore = "needs a USB capture device: KAIJUTSU_TEST_PCM=plughw:CARD=bluebox,DEV=0; run on spaceghost"]
fn hardware_open_and_read_for_ten_seconds() {
    let mut live = Live::open();
    live.start();
    live.run(Duration::from_secs(10));
    let status = live.status();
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
    assert!(min >= 0 && max <= 5_000_000, "every block needs 0 <= now - htstamp <= 5 ms, saw {min}..{max} ns");
    assert_eq!(status.gaps, 0, "no gaps in ten seconds");
    assert_eq!((live.counters.xruns(), live.counters.refused_blocks()), (0, 0));
    let drift = status.drift_ppm.expect("ten seconds fit a rate");
    assert!(drift.abs() <= 200.0, "fitted rate is {drift} ppm from nominal");
}

#[test]
#[ignore = "needs a USB capture device: KAIJUTSU_TEST_PCM=plughw:CARD=bluebox,DEV=0; run on spaceghost"]
fn hardware_sleep_20ms_after_start_leaves_no_gap() {
    // The late first receipt that split coverage under cpal (ba588c967),
    // on the real device.
    let mut live = Live::open();
    live.start();
    std::thread::sleep(Duration::from_millis(20));
    live.run(Duration::from_secs(3));
    let status = live.status();
    println!("{status:#?}");
    println!("first capture - trigger (ns): {:?}", live.pcm.first_capture_minus_trigger_ns);
    assert_eq!(status.gaps, 0, "a late first read must not split coverage");
    assert_eq!((live.counters.xruns(), live.counters.refused_blocks()), (0, 0));
    assert!(status.covered_seconds > 2.5, "{status:?}");
}

#[test]
#[ignore = "needs a USB capture device: KAIJUTSU_TEST_PCM=plughw:CARD=bluebox,DEV=0; run on spaceghost"]
fn hardware_sleep_longer_than_the_buffer_recovers_in_place() {
    let mut live = Live::open();
    live.start();
    live.run(Duration::from_secs(1));
    let before = live.status();
    assert_eq!(before.gaps, 0);
    // The buffer holds 200 ms; 400 ms overruns it.
    std::thread::sleep(Duration::from_millis(400));
    live.run(Duration::from_secs(2));
    let after = live.status();
    println!("{after:#?} xruns={} estimated_lost={}", live.counters.xruns(), live.counters.estimated_lost_frames());
    assert_eq!(live.counters.xruns(), 1, "one xrun episode");
    assert_eq!(after.generation, live.generation, "recovered in place: the generation does not change");
    assert_eq!(after.gaps, 1, "one gap");
    assert!(after.head_frame > before.head_frame, "flowing again");
}

#[test]
#[ignore = "needs a USB capture device: KAIJUTSU_TEST_PCM=plughw:CARD=bluebox,DEV=0; run on spaceghost"]
fn hardware_ten_open_close_cycles_with_output_open() {
    use crate::audio_sched::{open_output, StreamErrors};
    use crate::devices::{scan, OutputTarget};
    // Playback opens first, as audiod orders them; it stays open throughout.
    let name = device();
    let endpoint = scan()
        .expect("scan the sound cards")
        .into_iter()
        .find(|endpoint| endpoint.alsa_pcm_name() == name || format!("plughw:CARD={},DEV={}", endpoint.card_id, endpoint.device) == name)
        .unwrap_or_else(|| panic!("no sound card matches {name}"));
    let _output = open_output(&OutputTarget::Device(endpoint), StreamErrors::new()).expect("open the output");
    for cycle in 0..10 {
        let mut live = Live::open();
        live.start();
        live.run(Duration::from_millis(500));
        let status = live.status();
        println!("cycle {cycle}: gaps={} covered={:.2}s refused={}", status.gaps, status.covered_seconds, live.counters.refused_blocks());
        assert_eq!(live.counters.refused_blocks(), 0, "cycle {cycle}: a block was refused");
        assert_eq!((status.gaps, live.counters.xruns()), (0, 0), "cycle {cycle}");
        assert!(status.covered_seconds > 0.3, "cycle {cycle}: {status:?}");
        // Dropping `live` closes the PCM before the next cycle opens it.
    }
}
