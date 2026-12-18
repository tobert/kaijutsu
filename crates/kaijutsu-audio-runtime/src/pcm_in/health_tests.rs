//! Delivery-state evidence on synthetic time: the fake queue and drainer feed
//! the store, and nothing opens a device or sleeps.

use std::time::{Duration, Instant};

use kaijutsu_audio::{PcmFormat, PcmSampleFormat};

use super::*;
use crate::log_gate::test_support::captured_lines;

const ADDRESS: &str = "pcm:health";
const RATE: u32 = 8_000;
const AMB: PcmStampState = PcmStampState { clock: PcmStampClock::Ambiguous, unverified: false };

struct Rig {
    producer: PcmCaptureProducer,
    consumer: PcmCaptureConsumer,
    drainer: QueueDrainer,
    store: PcmHistoryStore,
    watch: HealthWatch,
    base: Instant,
    frames: u64,
}

impl Rig {
    fn new() -> Self {
        let format = PcmFormat { sample_rate: RATE, channels: 1, sample_format: PcmSampleFormat::F32 };
        let parts = PcmCaptureQueue::split(format).unwrap();
        // In the past, so synthetic capture times are never in the future.
        let base = Instant::now() - Duration::from_secs(30);
        let mut store = PcmHistoryStore::default();
        store.watch_started(ADDRESS, format, base).unwrap();
        Self {
            producer: parts.producer,
            consumer: parts.consumer,
            drainer: QueueDrainer::new(ADDRESS.into(), format),
            store,
            watch: HealthWatch::new(ADDRESS.into()),
            base,
            frames: 0,
        }
    }

    /// One 20 ms block captured at `at`, drained at `at`.
    fn block_at(&mut self, at: Duration) {
        let bytes: Vec<u8> = (0..160).flat_map(|_| 0.1f32.to_ne_bytes()).collect();
        let when = self.base + at;
        assert!(self.producer.push_block(self.frames, when, 1_000_000 + at.as_nanos() as u64, AMB, &bytes));
        self.frames += 160;
        self.drainer.drain(&mut self.consumer, &mut self.store, when);
    }

    fn tick(&mut self, at: Duration) {
        self.watch.observe(&self.store, self.base + at);
    }

    fn status(&mut self, at: Duration) -> crate::pcm_history::PcmSourceStatus {
        self.store.inventory(self.base + at).remove(0)
    }
}

const MS: fn(u64) -> Duration = Duration::from_millis;

#[test]
fn no_frames_ever_is_starting_then_no_first_frame_with_one_log_line() {
    let mut rig = Rig::new();
    let lines = captured_lines(|| {
        for ms in (0..4_000).step_by(5) {
            rig.tick(MS(ms));
        }
    });
    let early = rig.status(MS(1_900));
    assert_eq!(early.state, PcmSourceState::Starting);
    assert_eq!(early.error, None);
    let late = rig.status(MS(2_100));
    assert_eq!(late.state, PcmSourceState::NoFirstFrame);
    assert!(late.error.as_deref().unwrap().contains("no frames"), "{:?}", late.error);
    assert!(late.listening, "visibility only: the watch stays registered");
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains("ERROR") && lines[0].contains(ADDRESS), "{}", lines[0]);
}

#[test]
fn frames_then_silence_stalls_after_a_second_and_logs_once() {
    let mut rig = Rig::new();
    for ms in (0..200).step_by(20) {
        rig.block_at(MS(ms));
    }
    let flowing = rig.status(MS(900));
    assert_eq!(flowing.state, PcmSourceState::Flowing);
    assert_eq!(flowing.error, None);
    let lines = captured_lines(|| {
        for ms in (200..3_000).step_by(5) {
            rig.tick(MS(ms));
        }
    });
    let stalled = rig.status(MS(1_500));
    assert_eq!(stalled.state, PcmSourceState::Stalled);
    assert_eq!(stalled.idle_ms, 1_320);
    assert!(stalled.error.as_deref().unwrap().contains("1320"), "{:?}", stalled.error);
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(lines[0].contains("ERROR"), "{}", lines[0]);
}

#[test]
fn resumed_frames_return_to_flowing_and_clear_the_error() {
    let mut rig = Rig::new();
    rig.block_at(MS(0));
    let lines = captured_lines(|| {
        for ms in (0..2_000).step_by(5) {
            rig.tick(MS(ms));
        }
        rig.block_at(MS(2_000));
        for ms in (2_000..2_500).step_by(5) {
            rig.tick(MS(ms));
        }
    });
    let status = rig.status(MS(2_100));
    assert_eq!(status.state, PcmSourceState::Flowing);
    assert_eq!(status.error, None);
    assert_eq!(lines.len(), 2, "stall once, recovery once: {lines:#?}");
    assert!(lines[0].contains("ERROR") && lines[1].contains("INFO"), "{lines:#?}");
}

#[test]
fn a_stopped_watch_reports_stopped_and_keeps_its_error() {
    let mut rig = Rig::new();
    rig.block_at(MS(0));
    rig.store.watch_stopped(ADDRESS, rig.base + MS(10), Some("device gone".into()));
    let status = rig.status(MS(5_000));
    assert_eq!(status.state, PcmSourceState::Stopped);
    assert_eq!(status.error.as_deref(), Some("device gone"));
}

#[test]
fn the_pcm_rollup_surfaces_a_stalled_source() {
    let mut rig = Rig::new();
    rig.block_at(MS(0));
    let json = rig.store.inventory_json(rig.base + MS(3_000));
    assert_eq!(json["state"], "watching");
    assert_eq!(json["sources"][0]["state"], "stalled");
    assert!(json["error"].as_str().unwrap().contains("no frames"), "{json}");
}

#[test]
fn a_run_of_rejected_blocks_logs_one_warning_per_interval() {
    let mut rig = Rig::new();
    let future = Instant::now() + Duration::from_secs(600);
    let bytes: Vec<u8> = (0..160).flat_map(|_| 0.1f32.to_ne_bytes()).collect();
    let lines = captured_lines(|| {
        for i in 0..14u64 {
            // The queue holds 16 blocks; drain every few so none overflow.
            assert!(rig.producer.push_block(i * 160, future, 9, AMB, &bytes));
            if i % 4 == 3 {
                rig.drainer.drain(&mut rig.consumer, &mut rig.store, rig.base + MS(i));
            }
        }
    });
    let rejected = lines.iter().filter(|line| line.contains("PCM block rejected")).count();
    assert_eq!(rejected, 1, "{lines:#?}");
}

#[test]
fn drops_with_an_empty_queue_log_one_overrun_per_interval() {
    let mut rig = Rig::new();
    let lines = captured_lines(|| {
        for i in 0..200u64 {
            // Every callback block dropped (e.g. a bogus stamp), queue empty.
            rig.producer.record_drop(160);
            rig.drainer.drain(&mut rig.consumer, &mut rig.store, rig.base + MS(i * 5));
        }
    });
    let overruns = lines.iter().filter(|line| line.contains("queue overran")).count();
    assert_eq!(overruns, 1, "{lines:#?}");
    assert_eq!(rig.status(MS(1_000)).lost_frames, 200 * 160, "the count stays exact");
}

#[test]
fn the_first_frame_clock_starts_when_the_stream_plays() {
    let mut rig = Rig::new();
    // Opening the device took 5 s after the watch was registered.
    rig.store.note_stream_playing(ADDRESS, rig.base + MS(5_000));
    assert_eq!(rig.status(MS(6_000)).state, PcmSourceState::Starting);
    assert_eq!(rig.status(MS(7_100)).state, PcmSourceState::NoFirstFrame);
}
