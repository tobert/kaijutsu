//! Synthetic-time evidence for the PCM input clock. Nothing here opens a
//! device or sleeps: a modeled ALSA capture stream on cpal 0.17.1's hardware
//! or fallback timestamp path feeds `StampMapper` and `PcmHistoryStore`.
//!
//! True time is CLOCK_MONOTONIC, the clock behind `std::time::Instant`.
//! `device_ppm > 0` means the device sample clock runs fast against it.
//! `raw_ppm > 0` means CLOCK_MONOTONIC_RAW runs fast against it (NTP is
//! slowing MONOTONIC). Hardware stamps are on RAW (cpal's first choice) or
//! MONOTONIC (the driver refused RAW); receipt latency after the status read
//! is controlled separately from both.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use kaijutsu_audio::{PcmFormat, PcmSampleFormat, PcmSamples};

use super::{StampMapper, MAX_CAPTURE_DELAY};
use crate::pcm_history::{PcmHistoryLimits, PcmHistoryStore, PcmStampClock, PcmStampState};

const ADDRESS: &str = "pcm:clock";
const NS: f64 = 1e9;
/// Largest error a block's computed capture time may have against its true
/// capture time at any stream age: the modeled 1 ms pointer granularity plus
/// up to 1 ms from status read to receipt.
const CAPTURE_ERROR_BOUND: Duration = Duration::from_millis(2);
/// Mirrors `takes::MAX_FUTURE_HEAD`.
const KEEP_FUTURE_HEAD: Duration = Duration::from_millis(50);
/// A silent loss or timestamp step that must stay a discontinuity.
const STEP: Duration = Duration::from_millis(10);
/// Largest error of the store's frame-to-time map against truth, anywhere in
/// the retained window, and of a keep window's start.
const MAP_ERROR_BOUND: Duration = Duration::from_millis(1);
/// Retention is short so a multi-hour run stays cheap in debug builds; the
/// clock checks do not depend on it.
const RETENTION: Duration = Duration::from_secs(4);
const KEEP_SECONDS: f64 = 2.0;
/// Local epoch of `base`; block stamps are this plus the observed offset,
/// as pcm_in derives them from its origin.
const EPOCH_BASE_NS: u64 = 1_000_000_000_000;

/// Phase 3's observation, kept as the reference: receipt minus cpal's
/// callback-to-capture delay.
fn receipt_minus_delay(timestamp: cpal::InputStreamTimestamp, receipt: Instant) -> Option<Instant> {
    let delay = timestamp.callback.duration_since(&timestamp.capture)?;
    if delay > MAX_CAPTURE_DELAY {
        return None;
    }
    receipt.checked_sub(delay)
}

/// The clock ALSA stamps the hardware path with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stamps {
    Raw,
    Monotonic,
}

/// What the harness feeds the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Observe {
    /// Option C: `StampMapper`.
    Mapper,
    /// Phase 3 (`51385007d`): receipt minus delay.
    Phase3,
}

fn hours(h: u64) -> Duration {
    Duration::from_secs(h * 3600)
}

#[derive(Clone, Copy, Debug)]
enum StepKind {
    /// Callbacks lost before the store; the frame counter jumps past them.
    DroppedBlocks(u64),
    /// Device audio lost without the frame counter knowing: later frames were
    /// captured this much later than the counter implies.
    SilentForward(Duration),
    /// Frames stay contiguous but later ones were captured this much earlier
    /// than the counter implies (the device delivered extra frames).
    Backward(Duration),
    /// cpal's absolute stamp clock steps while true timing is unchanged.
    StampGlitch(Duration),
    /// One block reports this much more delay than it has.
    BogusDelay(Duration),
    /// One block reports capture after its callback.
    InvertedDelay,
    /// One block's receipt is this late (preempted between cpal's status
    /// read and receipt); true timing is unchanged.
    Stall(Duration),
    /// Two consecutive blocks' receipts are this late.
    DoubleStall(Duration),
    /// This many consecutive blocks' receipts are this late.
    Stalls(u32, Duration),
    /// One late receipt, then a true backward step on the next block.
    StallThenBackward(Duration, Duration),
    /// The next `blocks` receipts each gain up to `max` extra latency.
    JitterBurst { blocks: u32, max: Duration },
    /// Every later receipt is this much later.
    LatencyRise(Duration),
    /// cpal re-prepared the stream: the trigger stamp moves to now, so
    /// `callback` restarts near zero. True timing is unchanged.
    Retrigger,
    /// A silent forward step, then this many dropped blocks on the next.
    ForwardThenDropped(Duration, u64),
    /// One block's stamps read this much later than the truth (a bogus
    /// `htstamp` for one period).
    ForwardStampOutlier(Duration),
    /// Receipt latency grows by `per_second` each second for `seconds`,
    /// then holds: a floor that moves too slowly to be a step.
    LatencyRamp { per_second: Duration, seconds: u64 },
}

#[derive(Clone, Copy, Debug)]
struct Scenario {
    rate: u32,
    channels: u16,
    period: u64,
    device_ppm: f64,
    raw_ppm: f64,
    /// Hardware pointer granularity in frames (USB audio moves about 1 ms).
    pointer_granularity: u64,
    /// Bound of deterministic callback wakeup delay after a period completes.
    max_wake: Duration,
    /// Bound of deterministic latency from the status read to receipt.
    max_receipt_latency: Duration,
    /// cpal's fallback path: stamps are `Instant` time since stream creation,
    /// taken after `readi`.
    fallback: bool,
    stamps: Stamps,
    observe: Observe,
    /// Owner worker drain delay after the callback (it sleeps 5 ms).
    drain: Duration,
    retention: Duration,
    /// Seconds between frame-map checks.
    map_check_every: f64,
    duration: Duration,
    step: Option<(Duration, StepKind)>,
}

impl Scenario {
    fn new(device_ppm: f64, raw_ppm: f64, duration: Duration) -> Self {
        Self {
            rate: 48_000,
            channels: 1,
            period: 1024,
            device_ppm,
            raw_ppm,
            pointer_granularity: 48,
            max_wake: Duration::from_millis(2),
            max_receipt_latency: Duration::from_micros(500),
            fallback: false,
            stamps: Stamps::Raw,
            observe: Observe::Mapper,
            drain: Duration::from_millis(5),
            retention: RETENTION,
            map_check_every: 60.0,
            duration,
            step: None,
        }
    }

    fn with_receipt_latency(mut self, latency: Duration) -> Self {
        self.max_receipt_latency = latency;
        self
    }

    /// 64-frame periods (1.33 ms at 48 kHz): receipt jitter exceeds a period.
    /// Each push is a ring chunk and the ring's accounting walks them all,
    /// so retention is 2 s to keep debug runs cheap.
    fn small_periods(mut self) -> Self {
        self.period = 64;
        self.max_receipt_latency = Duration::from_millis(2);
        self.retention = Duration::from_secs(2);
        self
    }

    /// The final keep probe: half the retention, at most `KEEP_SECONDS`.
    fn keep_seconds(&self) -> f64 {
        (self.retention.as_secs_f64() / 2.0).min(KEEP_SECONDS)
    }

    fn with_map_checks_every(mut self, seconds: f64) -> Self {
        self.map_check_every = seconds;
        self
    }

    /// Largest error of a committed block's time: pointer granularity plus
    /// receipt latency plus 0.5 ms.
    fn commit_bound_ns(&self) -> f64 {
        self.pointer_granularity as f64 / f64::from(self.rate) * NS
            + self.max_receipt_latency.as_nanos() as f64
            + 0.5e6
    }

    fn with_retention(mut self, retention: Duration) -> Self {
        self.retention = retention;
        self
    }

    fn stamped_on(mut self, stamps: Stamps) -> Self {
        self.stamps = stamps;
        self
    }

    fn observed_by(mut self, observe: Observe) -> Self {
        self.observe = observe;
        self
    }

    /// The bluebox as seen through ALSA's plug layer: 44.1 kHz stereo,
    /// 221-frame periods in a 442-frame buffer, USB pointer moves of 1 ms.
    /// The buffer is 10 ms, so wakeup plus receipt stays under one period.
    fn bluebox(mut self) -> Self {
        self.rate = 44_100;
        self.channels = 2;
        self.period = 221;
        self.pointer_granularity = 44;
        self.max_wake = Duration::from_millis(2);
        self.max_receipt_latency = Duration::from_micros(500);
        self
    }

    fn on_fallback_path(mut self) -> Self {
        self.fallback = true;
        self
    }

    fn with_step(mut self, at: Duration, kind: StepKind) -> Self {
        self.step = Some((at, kind));
        self
    }
}

#[derive(Debug)]
struct StepOutcome {
    at_s: f64,
    start_frame: u64,
    result: Result<(), String>,
    gaps_before: u64,
    gaps_after: u64,
    /// Read head right after the step block.
    head_after: Option<u64>,
    /// Gaps once the step-confirmation window has passed.
    gaps_after_confirm: Option<u64>,
    /// The head passed the step block with no new gap before confirmation:
    /// a late block joined earlier coverage.
    joined_without_gap: bool,
}

impl StepOutcome {
    fn detected(&self) -> bool {
        self.result.is_err() || self.gaps_after > self.gaps_before
    }

    /// Detected within the confirmation window, with the step block never
    /// joining earlier coverage.
    fn detected_after_quarantine(&self) -> bool {
        !self.joined_without_gap && self.gaps_after_confirm.is_some_and(|gaps| gaps > self.gaps_before)
    }
}

#[derive(Debug, Default)]
struct Report {
    blocks: u64,
    gaps: u64,
    lost: u64,
    lost_frames: u64,
    first_gap_s: Option<f64>,
    future_rejections: u64,
    first_future_s: Option<f64>,
    backward_rejections: u64,
    first_backward_s: Option<f64>,
    other_rejections: u64,
    first_other: Option<(f64, String)>,
    capture_time_drops: u64,
    max_error_ns: f64,
    max_error_at_s: f64,
    first_over_bound_s: Option<f64>,
    end_error_ns: f64,
    first_stale_s: Option<f64>,
    first_head_future_s: Option<f64>,
    end_head_age_ns: Option<f64>,
    keep_tail: Option<Result<(), String>>,
    window_start_error_ns: Option<f64>,
    max_map_error_ns: f64,
    max_map_error_at_s: f64,
    map_checks: u64,
    map_errors: Vec<f64>,
    /// Committed blocks' model time against truth, checked as committed.
    commit_bound_ns: f64,
    commit_checks: u64,
    max_commit_error_ns: f64,
    max_commit_error_at_s: f64,
    keep_failures: u64,
    first_keep_failure: Option<(f64, String)>,
    clamped_at_s: Option<f64>,
    end_drift_ppm: Option<f64>,
    end_source_error: Option<String>,
    step: Option<StepOutcome>,
    commit_errors: Vec<f64>,
    /// The mapper's stamp clock at the end and when it first left
    /// `Ambiguous`.
    stamp_clock: PcmStampClock,
    first_decision: Option<(f64, PcmStampClock)>,
    /// Largest |mapped − receipt minus delay| from `compare_from_s` on.
    max_vs_phase3_ns: f64,
    compare_from_s: f64,
    unverified_seen: bool,
}

fn signed_ns(a: Instant, b: Instant) -> f64 {
    if a >= b {
        (a - b).as_nanos() as f64
    } else {
        -((b - a).as_nanos() as f64)
    }
}

fn at(base: Instant, ns: f64) -> Instant {
    assert!(ns >= 0.0, "synthetic time before base: {ns}");
    base + Duration::from_nanos(ns.round() as u64)
}

/// cpal 0.17.1 `host/alsa/mod.rs` `frames_to_duration`, at the nominal rate.
fn frames_to_duration(frames: u64, rate: u32) -> Duration {
    let secsf = frames as f64 / f64::from(rate);
    let secs = secsf as u64;
    let nanos = ((secsf - secs as f64) * 1_000_000_000.0) as u32;
    Duration::new(secs, nanos)
}

fn stream_instant(ns: i64) -> cpal::StreamInstant {
    cpal::StreamInstant::new(ns.div_euclid(1_000_000_000), ns.rem_euclid(1_000_000_000) as u32)
}

fn simulate(scenario: Scenario) -> Report {
    let Scenario {
        rate,
        channels,
        period,
        device_ppm,
        raw_ppm,
        pointer_granularity,
        max_wake,
        max_receipt_latency,
        fallback,
        stamps,
        observe,
        drain,
        retention,
        map_check_every,
        duration,
        step,
    } = scenario;
    let format = PcmFormat {
        sample_rate: rate,
        channels,
        sample_format: PcmSampleFormat::I16,
    };
    let base = Instant::now();
    let rate_dev = f64::from(rate) * (1.0 + device_ppm * 1e-6);
    let raw_scale = 1.0 + raw_ppm * 1e-6;
    // RAW and MONOTONIC differ by an arbitrary constant since boot.
    let raw_of = |mono_ns: f64| 7.0 * NS + mono_ns * raw_scale;
    let t0 = NS;
    let trigger_raw = raw_of(t0);
    // The fallback origin: `Instant::now()` when cpal built the stream.
    let creation = t0 - 0.25 * NS;
    let mut store = PcmHistoryStore::new(PcmHistoryLimits {
        retention,
        ..PcmHistoryLimits::default()
    })
    .unwrap();
    let generation = store.watch_started(ADDRESS, format, base).unwrap();
    let mut report = Report {
        commit_bound_ns: scenario.commit_bound_ns(),
        compare_from_s: 30.0,
        ..Report::default()
    };
    let mut mapper = StampMapper::new(base);
    let mut device_frame = 0u64;
    let mut app_frame = 0u64;
    let mut true_offset_ns = 0.0f64;
    let mut stamp_offset_ns = 0.0f64;
    let mut pending_step = step;
    let mut lcg = 0x2545_f491_4f6c_dd1du64;
    let mut jitter = |bound: Duration| {
        lcg = lcg
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((lcg >> 33) % (bound.as_nanos() as u64 + 1)) as f64
    };
    let mut next_check_s = 1.0f64;
    let mut wall_now = base;
    // (first app frame, true-time offset) for frame-to-truth lookups.
    let mut offsets: Vec<(u64, f64)> = vec![(0, 0.0)];
    let mut late_receipts = 0u32;
    let mut late_by_ns = 0.0f64;
    let mut then: Option<StepKind> = None;
    let mut burst_left = 0u32;
    let mut burst_max = Duration::ZERO;
    let mut latency_rise_ns = 0.0f64;
    let mut ramp: Option<(f64, f64, f64)> = None;
    let mut outlier_ns = 0.0f64;
    let mut prev_receipt = 0.0f64;
    let mut checked_to = 0u64;
    let mut confirm_at_ns: Option<f64> = None;
    let mut next_map_check_s = map_check_every;
    loop {
        let mut elapsed_ns = device_frame as f64 / rate_dev * NS + true_offset_ns;
        if elapsed_ns > duration.as_nanos() as f64 {
            break;
        }
        let mut is_step = false;
        let mut extra_delay_ns = 0.0f64;
        let mut inverted = false;
        if let Some((step_at, kind)) = pending_step
            && elapsed_ns >= step_at.as_nanos() as f64
        {
            match kind {
                StepKind::DroppedBlocks(blocks) => {
                    device_frame += blocks * period;
                    app_frame += blocks * period;
                }
                StepKind::SilentForward(d) => true_offset_ns += d.as_nanos() as f64,
                StepKind::Backward(d) => true_offset_ns -= d.as_nanos() as f64,
                StepKind::StampGlitch(d) => stamp_offset_ns -= d.as_nanos() as f64,
                StepKind::BogusDelay(d) => extra_delay_ns = d.as_nanos() as f64,
                StepKind::InvertedDelay => inverted = true,
                StepKind::Stall(d) => {
                    late_receipts = 1;
                    late_by_ns = d.as_nanos() as f64;
                }
                StepKind::DoubleStall(d) => {
                    late_receipts = 2;
                    late_by_ns = d.as_nanos() as f64;
                }
                StepKind::Stalls(count, d) => {
                    late_receipts = count;
                    late_by_ns = d.as_nanos() as f64;
                }
                StepKind::StallThenBackward(stall, back) => {
                    late_receipts = 1;
                    late_by_ns = stall.as_nanos() as f64;
                    then = Some(StepKind::Backward(back));
                }
                StepKind::Retrigger => {
                    // The new trigger lands one period before this status read.
                    let status_estimate = t0 + elapsed_ns + period as f64 / rate_dev * NS;
                    let stamp_now = match stamps {
                        Stamps::Raw => raw_of(status_estimate) - trigger_raw,
                        Stamps::Monotonic => status_estimate - t0,
                    };
                    stamp_offset_ns = -(stamp_now - period as f64 / f64::from(rate) * NS);
                }
                StepKind::ForwardThenDropped(d, blocks) => {
                    true_offset_ns += d.as_nanos() as f64;
                    then = Some(StepKind::DroppedBlocks(blocks));
                }
                StepKind::JitterBurst { blocks, max } => {
                    burst_left = blocks;
                    burst_max = max;
                }
                StepKind::LatencyRise(d) => latency_rise_ns = d.as_nanos() as f64,
                StepKind::ForwardStampOutlier(d) => outlier_ns = d.as_nanos() as f64,
                StepKind::LatencyRamp { per_second, seconds } => {
                    ramp = Some((elapsed_ns, per_second.as_nanos() as f64, elapsed_ns + seconds as f64 * NS));
                }
            }
            offsets.push((app_frame, true_offset_ns));
            elapsed_ns = device_frame as f64 / rate_dev * NS + true_offset_ns;
            // A chained step lands on the next block.
            pending_step = then.take().map(|kind| (Duration::ZERO, kind));
            is_step = true;
            confirm_at_ns = Some(elapsed_ns + 100e6);
        }
        let start_true = t0 + elapsed_ns;
        let end_true = t0 + (device_frame + period) as f64 / rate_dev * NS + true_offset_ns;
        // One callback thread: the next status read follows the last receipt.
        let status_true = (end_true + jitter(max_wake)).max(prev_receipt);
        let ramp_ns = ramp.map_or(0.0, |(from, per_second, until)| (elapsed_ns.min(until) - from) / NS * per_second);
        let mut readi_done = status_true + jitter(max_receipt_latency) + latency_rise_ns + ramp_ns;
        if late_receipts > 0 {
            late_receipts -= 1;
            readi_done += late_by_ns;
        }
        if burst_left > 0 {
            burst_left -= 1;
            readi_done += jitter(burst_max);
        }
        prev_receipt = readi_done;
        // The pointer read at status time, quantized like a coarse driver.
        let captured = ((status_true - t0 - true_offset_ns) / NS * rate_dev).floor() as u64;
        let hw_ptr = (captured / pointer_granularity * pointer_granularity).max(device_frame + period);
        let delay_frames = hw_ptr - device_frame;
        // Hardware: callback = htstamp - trigger_htstamp, from the status read.
        // Fallback: callback = Instant::now() - creation, after readi.
        // Both: capture = callback - delay.
        let callback_ns = match (fallback, stamps) {
            (true, _) => readi_done - creation + stamp_offset_ns,
            (false, Stamps::Raw) => raw_of(status_true) + stamp_offset_ns - trigger_raw,
            (false, Stamps::Monotonic) => status_true + stamp_offset_ns - t0,
        };
        let callback = stream_instant((callback_ns + std::mem::take(&mut outlier_ns)).round() as i64);
        let delay = frames_to_duration(delay_frames, rate) + Duration::from_nanos(extra_delay_ns as u64);
        let capture = if inverted {
            callback.add(Duration::from_millis(1)).unwrap()
        } else {
            callback.sub(delay).unwrap()
        };
        let timestamp = cpal::InputStreamTimestamp { callback, capture };
        let receipt = at(base, readi_done);
        wall_now = receipt + drain;
        let sim_s = elapsed_ns / NS;
        let phase3 = receipt_minus_delay(timestamp, receipt);
        let mapped = match observe {
            Observe::Mapper => mapper.map(timestamp, receipt, Some(raw_of(readi_done).round() as i64)),
            Observe::Phase3 => phase3,
        };
        if observe == Observe::Mapper {
            let clock = mapper.clock();
            store.note_stamp_state(ADDRESS, mapper.state());
            report.unverified_seen |= mapper.state().unverified;
            report.stamp_clock = clock;
            if clock != PcmStampClock::Ambiguous && report.first_decision.is_none() {
                report.first_decision = Some((elapsed_ns / NS, clock));
            }
        }
        if let (Some(mapped), Some(phase3)) = (mapped, phase3)
            && elapsed_ns / NS >= report.compare_from_s
        {
            report.max_vs_phase3_ns = report.max_vs_phase3_ns.max(signed_ns(mapped, phase3).abs());
        }
        let Some(observed) = mapped else {
            // pcm_in counts the block as a queue drop; the drainer marks it.
            // `detected()` is then true by construction: assert the drop.
            report.capture_time_drops += 1;
            let gaps_before = if is_step { store.inventory(wall_now)[0].gaps } else { 0 };
            store.mark_loss_with_frames(ADDRESS, wall_now, period);
            if is_step {
                report.step = Some(StepOutcome {
                    at_s: sim_s,
                    start_frame: app_frame,
                    result: Err("the mapper refused the block".into()),
                    gaps_before,
                    gaps_after: store.inventory(wall_now)[0].gaps,
                    head_after: store.head(ADDRESS).map(|head| head.frame),
                    gaps_after_confirm: None,
                    joined_without_gap: false,
                });
            }
            device_frame += period;
            app_frame += period;
            continue;
        };
        let error_ns = signed_ns(observed, at(base, start_true));
        if error_ns.abs() > report.max_error_ns.abs() {
            report.max_error_ns = error_ns;
            report.max_error_at_s = sim_s;
        }
        if report.first_over_bound_s.is_none() && error_ns.abs() > CAPTURE_ERROR_BOUND.as_nanos() as f64 {
            report.first_over_bound_s = Some(sim_s);
        }
        report.end_error_ns = error_ns;
        let gaps_before = if is_step { store.inventory(wall_now)[0].gaps } else { 0 };
        let epoch_ns = EPOCH_BASE_NS + observed.saturating_duration_since(base).as_nanos() as u64;
        // The drainer notes receipt before each ingest; this harness has no drainer.
        store.note_block_received(ADDRESS, wall_now);
        let result = store.ingest_block_at(
            ADDRESS,
            app_frame,
            epoch_ns,
            observed,
            PcmSamples::I16(vec![0; period as usize * usize::from(channels)]),
            wall_now,
        );
        report.blocks += 1;
        if let Err(error) = &result {
            if error.contains("future") {
                report.future_rejections += 1;
                report.first_future_s.get_or_insert(sim_s);
            } else if error.contains("relative to sample position") {
                report.backward_rejections += 1;
                report.first_backward_s.get_or_insert(sim_s);
            } else {
                report.other_rejections += 1;
                report.first_other.get_or_insert((sim_s, error.clone()));
            }
        }
        if is_step {
            report.step = Some(StepOutcome {
                at_s: sim_s,
                start_frame: app_frame,
                result: result.clone(),
                gaps_before,
                gaps_after: store.inventory(wall_now)[0].gaps,
                head_after: store.head(ADDRESS).map(|head| head.frame),
                gaps_after_confirm: None,
                joined_without_gap: false,
            });
        } else if let (Some(confirm_ns), Some(step)) = (confirm_at_ns, report.step.as_mut()) {
            let gaps = store.inventory(wall_now)[0].gaps;
            if gaps == step.gaps_before
                && store.head(ADDRESS).is_some_and(|head| head.frame > step.start_frame)
            {
                step.joined_without_gap = true;
            }
            if elapsed_ns >= confirm_ns {
                step.gaps_after_confirm = Some(gaps);
                confirm_at_ns = None;
            }
        }
        check_commits(&store, base, t0, rate_dev, &offsets, period, sim_s, &mut checked_to, &mut report);
        if sim_s >= next_map_check_s {
            next_map_check_s += map_check_every;
            check_map(&mut store, base, t0, rate, rate_dev, &offsets, generation, sim_s, &mut report);
        }
        if sim_s >= next_check_s {
            next_check_s += 1.0;
            let status = store.inventory(wall_now).remove(0);
            if status.gaps > 0 {
                report.first_gap_s.get_or_insert(sim_s);
            }
            // A missing head is a coverage matter; stale here means aged.
            if store.head(ADDRESS).is_some() && store.head_is_stale(ADDRESS, wall_now) {
                report.first_stale_s.get_or_insert(sim_s);
            }
            if store.head(ADDRESS).is_some_and(|head| head.at > wall_now + KEEP_FUTURE_HEAD) {
                report.first_head_future_s.get_or_insert(sim_s);
            }
            if status.drift_clamped {
                report.clamped_at_s.get_or_insert(sim_s);
            }
        }
        device_frame += period;
        app_frame += period;
    }
    check_map(&mut store, base, t0, rate, rate_dev, &offsets, generation, duration.as_secs_f64(), &mut report);
    let status = store.inventory(wall_now).remove(0);
    report.gaps = status.gaps;
    report.lost = status.lost;
    report.lost_frames = status.lost_frames;
    report.end_drift_ppm = status.drift_ppm;
    report.end_source_error = status.error.clone();
    if let Some(head) = store.head(ADDRESS) {
        report.end_head_age_ns = Some(signed_ns(wall_now, head.at));
        let kept = store.keep(ADDRESS, generation, scenario.keep_seconds(), head.at);
        if let Ok(snapshot) = &kept {
            let truth = true_epoch(base, t0, rate_dev, &offsets, snapshot.window.start_frame);
            report.window_start_error_ns = Some(snapshot.window.start_epoch_ns() as f64 - truth);
        }
        report.keep_tail = Some(kept.map(|_| ()));
    }
    report
}

/// Check the model time of every block committed since the last check.
#[allow(clippy::too_many_arguments)]
fn check_commits(
    store: &PcmHistoryStore,
    base: Instant,
    t0: f64,
    rate_dev: f64,
    offsets: &[(u64, f64)],
    period: u64,
    sim_s: f64,
    checked_to: &mut u64,
    report: &mut Report,
) {
    let Some(head) = store.head(ADDRESS) else {
        return;
    };
    let mut frame = *checked_to;
    while frame < head.frame {
        if let Some(mapped) = store.capture_time_at_frame(ADDRESS, frame) {
            let error_ns = signed_ns(mapped, true_capture(base, t0, rate_dev, offsets, frame));
            report.commit_checks += 1;
            report.commit_errors.push(error_ns.abs());
            if error_ns.abs() > report.max_commit_error_ns.abs() {
                report.max_commit_error_ns = error_ns;
                report.max_commit_error_at_s = sim_s;
            }
        }
        frame += period;
    }
    *checked_to = (*checked_to).max(head.frame);
}

fn true_capture(base: Instant, t0: f64, rate_dev: f64, offsets: &[(u64, f64)], frame: u64) -> Instant {
    let offset = offsets
        .iter()
        .rev()
        .find(|(from, _)| frame >= *from)
        .map_or(0.0, |(_, offset)| *offset);
    at(base, t0 + frame as f64 / rate_dev * NS + offset)
}

/// True local epoch of `frame`, in the stamps' domain.
fn true_epoch(base: Instant, t0: f64, rate_dev: f64, offsets: &[(u64, f64)], frame: u64) -> f64 {
    EPOCH_BASE_NS as f64 + signed_ns(true_capture(base, t0, rate_dev, offsets, frame), base)
}

/// True epoch of the boundary that ends at `frame`: one frame after the
/// last frame before it, so a step starting at `frame` does not apply.
fn true_end_epoch(base: Instant, t0: f64, rate_dev: f64, offsets: &[(u64, f64)], frame: u64) -> f64 {
    true_epoch(base, t0, rate_dev, offsets, frame.saturating_sub(1)) + NS / rate_dev
}

/// Compare the store's frame-to-time map with truth at each retained second
/// of the current coverage, the inventory's head epoch, and the exported
/// time map of a keep covering it all.
#[allow(clippy::too_many_arguments)]
fn check_map(
    store: &mut PcmHistoryStore,
    base: Instant,
    t0: f64,
    rate: u32,
    rate_dev: f64,
    offsets: &[(u64, f64)],
    generation: uuid::Uuid,
    sim_s: f64,
    report: &mut Report,
) {
    let Some(head) = store.head(ADDRESS) else {
        return;
    };
    let record = |error_ns: f64, report: &mut Report| {
        report.map_checks += 1;
        report.map_errors.push(error_ns.abs());
        if error_ns.abs() > report.max_map_error_ns.abs() {
            report.max_map_error_ns = error_ns;
            report.max_map_error_at_s = sim_s;
        }
    };
    let status = store.inventory(head.at).remove(0);
    let covered_seconds = status.covered_seconds;
    if let Some(head_epoch_ns) = status.head_epoch_ns {
        record(head_epoch_ns as f64 - true_end_epoch(base, t0, rate_dev, offsets, head.frame), report);
    }
    let covered = (covered_seconds * f64::from(rate)).round() as u64;
    let mut frame = head.frame.saturating_sub(covered);
    while frame < head.frame {
        if let Some(mapped) = store.capture_time_at_frame(ADDRESS, frame) {
            record(signed_ns(mapped, true_capture(base, t0, rate_dev, offsets, frame)), report);
        }
        frame += u64::from(rate) / 10;
    }
    let seconds = covered_seconds.floor();
    if seconds < 1.0 {
        return;
    }
    match store.keep(ADDRESS, generation, seconds, head.at) {
        Ok(snapshot) => {
            let map = snapshot.window.time_map;
            let start = snapshot.window.start_frame;
            let end = snapshot.window.end_frame;
            record(map.epoch_ns_at_frame(start) as f64 - true_epoch(base, t0, rate_dev, offsets, start), report);
            record(map.epoch_ns_at_frame(end) as f64 - true_end_epoch(base, t0, rate_dev, offsets, end), report);
        }
        Err(error) => {
            report.keep_failures += 1;
            report.first_keep_failure.get_or_insert((sim_s, error));
        }
    }
}

fn ms(ns: f64) -> String {
    format!("{:.3} ms", ns / 1e6)
}

fn secs(s: Option<f64>) -> String {
    s.map_or("never".into(), |s| format!("{s:.1} s"))
}

/// Uninterrupted coverage: no gap, rejection or loss, and the tail keeps.
fn coverage_violations(r: &Report) -> Vec<String> {
    let mut out = Vec::new();
    if r.gaps > 0 || r.lost > 0 {
        out.push(format!(
            "coverage split: gaps={} lost={} first gap by {}",
            r.gaps,
            r.lost,
            secs(r.first_gap_s)
        ));
    }
    if r.backward_rejections > 0 {
        out.push(format!(
            "{} blocks rejected as 'capture time moved backward relative to sample position', first at {}",
            r.backward_rejections,
            secs(r.first_backward_s)
        ));
    }
    if let Some((at_s, error)) = &r.first_other {
        out.push(format!("{} other rejections, first at {at_s:.1} s: {error}", r.other_rejections));
    }
    if r.capture_time_drops > 0 {
        out.push(format!("{} blocks dropped by capture_local_time", r.capture_time_drops));
    }
    if let Some((at_s, error)) = &r.first_keep_failure {
        out.push(format!("{} keeps of covered history refused, first at {at_s:.1} s: {error}", r.keep_failures));
    }
    match &r.keep_tail {
        Some(Ok(())) => {}
        Some(Err(error)) => out.push(format!("final keep refused: {error}")),
        None => out.push("no read head at the end".into()),
    }
    out
}

/// Capture time stays within `CAPTURE_ERROR_BOUND` of truth at every age.
fn capture_bound_violations(r: &Report) -> Vec<String> {
    if r.max_error_ns.abs() <= CAPTURE_ERROR_BOUND.as_nanos() as f64 {
        return Vec::new();
    }
    vec![format!(
        "capture time error exceeded {:?} at {}; worst {} at {:.1} s; at end {}",
        CAPTURE_ERROR_BOUND,
        secs(r.first_over_bound_s),
        ms(r.max_error_ns),
        r.max_error_at_s,
        ms(r.end_error_ns)
    )]
}

/// The head stays keepable: never future, never stale, no future rejections.
fn head_violations(r: &Report) -> Vec<String> {
    let mut out = Vec::new();
    if r.future_rejections > 0 {
        out.push(format!(
            "{} blocks rejected as 'PCM capture time is in the future', first at {}",
            r.future_rejections,
            secs(r.first_future_s)
        ));
    }
    if r.first_head_future_s.is_some() {
        out.push(format!("head ahead of receipt by more than {KEEP_FUTURE_HEAD:?} at {}", secs(r.first_head_future_s)));
    }
    if r.first_stale_s.is_some() {
        out.push(format!(
            "head older than 1 s at receipt by {}; head age at end {}",
            secs(r.first_stale_s),
            r.end_head_age_ns.map_or("no head".into(), ms)
        ));
    }
    out
}

/// The frame-to-time map stays within `MAP_ERROR_BOUND` of truth.
fn map_violations(r: &Report) -> Vec<String> {
    let mut out = Vec::new();
    if r.map_checks == 0 {
        out.push("map never checked".into());
    }
    if r.max_map_error_ns.abs() > MAP_ERROR_BOUND.as_nanos() as f64 {
        out.push(format!(
            "frame-to-time map error {} at {:.1} s exceeds {MAP_ERROR_BOUND:?}",
            ms(r.max_map_error_ns),
            r.max_map_error_at_s
        ));
    }
    out
}

/// Every committed block's time stays within the scenario's bound of truth.
fn commit_violations(r: &Report) -> Vec<String> {
    let mut out = Vec::new();
    if r.commit_checks == 0 {
        out.push("no committed block checked".into());
    }
    if r.max_commit_error_ns.abs() > r.commit_bound_ns {
        out.push(format!(
            "committed block mistimed by {} at {:.3} s (bound {})",
            ms(r.max_commit_error_ns),
            r.max_commit_error_at_s,
            ms(r.commit_bound_ns)
        ));
    }
    out
}

/// p99 and worst absolute frame-map error, ns.
fn map_p99_and_worst(r: &Report) -> (f64, f64) {
    p99_and_worst(&r.map_errors)
}

/// p99 and worst of absolute errors, ns.
fn p99_and_worst(errors: &[f64]) -> (f64, f64) {
    let mut errors = errors.to_vec();
    errors.sort_by(f64::total_cmp);
    let worst = errors.last().copied().unwrap_or(0.0);
    let p99 = errors
        .get(((errors.len() as f64 * 0.99).ceil() as usize).saturating_sub(1))
        .copied()
        .unwrap_or(0.0);
    (p99, worst)
}

/// The fitted rate stays inside the bound.
fn clamp_violations(r: &Report) -> Vec<String> {
    match r.clamped_at_s {
        Some(at_s) => vec![format!("rate fit clamped at {at_s:.1} s: {:?}", r.end_source_error)],
        None => Vec::new(),
    }
}

fn assert_clean(scenario: Scenario, checks: &[fn(&Report) -> Vec<String>]) {
    let report = simulate(scenario);
    let mut violations: Vec<String> = checks.iter().flat_map(|check| check(&report)).collect();
    if report.blocks == 0 {
        violations.push("no block reached the store".into());
    }
    let mut summary = String::new();
    let _ = write!(
        summary,
        "device {:+} ppm, RAW {:+} ppm vs MONOTONIC, {:.1} h, {} blocks: ",
        scenario.device_ppm,
        scenario.raw_ppm,
        scenario.duration.as_secs_f64() / 3600.0,
        report.blocks
    );
    assert!(
        violations.is_empty(),
        "{summary}{}\n{report:#?}",
        violations.join("; ")
    );
}

// Hypothesis 1: the 5 ms skew is cumulative from the capture origin with no
// rate allowance, so an honest device clock that differs from the host clock
// splits coverage. Capture stamps stay accurate; only the store objects.

#[test]
fn device_slow_20ppm_against_host_keeps_coverage_for_an_hour() {
    assert_clean(Scenario::new(-20.0, 0.0, hours(1)), &[coverage_violations, capture_bound_violations, map_violations]);
}

#[test]
fn device_fast_20ppm_against_host_keeps_coverage_for_an_hour() {
    assert_clean(Scenario::new(20.0, 0.0, hours(1)), &[coverage_violations, capture_bound_violations, map_violations]);
}

#[test]
fn device_slow_100ppm_against_host_keeps_coverage_for_an_hour() {
    assert_clean(Scenario::new(-100.0, 0.0, hours(1)), &[coverage_violations, capture_bound_violations, map_violations]);
}

#[test]
fn device_fast_100ppm_against_host_keeps_coverage_for_an_hour() {
    assert_clean(Scenario::new(100.0, 0.0, hours(1)), &[coverage_violations, capture_bound_violations, map_violations]);
}

/// Control: exact clocks with wakeup jitter and pointer granularity must run
/// clean for hours, or the harness itself is wrong.
#[test]
fn exact_clocks_with_jitter_stay_clean_for_four_hours() {
    assert_clean(
        Scenario::new(0.0, 0.0, hours(4)),
        &[coverage_violations, capture_bound_violations, head_violations],
    );
}

// Hypothesis 2: capture_local_time adds MONOTONIC_RAW deltas to a MONOTONIC
// anchor taken once, so capture time drifts from Instant::now() at the NTP
// slew rate until blocks look future (RAW fast) or the head goes stale (RAW
// slow). The device is exact against MONOTONIC here.

#[test]
fn raw_fast_20ppm_capture_time_stays_bounded_and_head_keepable_for_two_hours() {
    assert_clean(Scenario::new(0.0, 20.0, hours(2)), &[capture_bound_violations, head_violations]);
}

#[test]
fn raw_slow_20ppm_capture_time_stays_bounded_and_head_keepable_for_sixteen_hours() {
    assert_clean(Scenario::new(0.0, -20.0, hours(16)), &[capture_bound_violations, head_violations]);
}

#[test]
fn raw_fast_100ppm_capture_time_stays_bounded_and_head_keepable_for_two_hours() {
    assert_clean(Scenario::new(0.0, 100.0, hours(2)), &[capture_bound_violations, head_violations]);
}

#[test]
fn raw_slow_100ppm_capture_time_stays_bounded_and_head_keepable_for_four_hours() {
    assert_clean(Scenario::new(0.0, -100.0, hours(4)), &[capture_bound_violations, head_violations]);
}

// Negatives: real discontinuities stay discontinuities after an hour of
// drift. A fix that absorbs drift by widening the tolerance fails these.

const DRIFTS: [(f64, f64); 5] = [(0.0, 0.0), (100.0, 0.0), (-100.0, 0.0), (0.0, 100.0), (0.0, -100.0)];

fn assert_step_detected(kind: StepKind) {
    assert_step_detected_with(kind, false, hours(1), Stamps::Raw);
}

fn assert_step_detected_with(kind: StepKind, small_periods: bool, drift: Duration, stamps: Stamps) {
    let mut missed = Vec::new();
    let mut seen = Vec::new();
    for (device_ppm, raw_ppm) in DRIFTS {
        let mut scenario = Scenario::new(device_ppm, raw_ppm, drift).with_step(drift, kind).stamped_on(stamps);
        if small_periods {
            scenario = scenario.small_periods();
        }
        // The final keep window reaches back across the step.
        scenario.duration = drift + Duration::from_secs_f64(scenario.keep_seconds() / 2.0);
        let report = simulate(scenario);
        let step = report.step.as_ref().expect("step was injected");
        let line = format!(
            "period {}, {stamps:?} stamps, device {device_ppm:+} ppm, RAW {raw_ppm:+} ppm: step at {:.3} s -> {:?}, gaps {} -> {} -> {:?}, joined without gap {}, head after step {:?} (step frame {})",
            scenario.period, step.at_s, step.result, step.gaps_before, step.gaps_after, step.gaps_after_confirm,
            step.joined_without_gap, step.head_after, step.start_frame
        );
        // Late blocks are quarantined until the confirmation window decides;
        // frame jumps and early blocks are immediate.
        let detected = match kind {
            StepKind::SilentForward(_) => step.detected_after_quarantine(),
            _ => step.detected(),
        };
        if !detected {
            missed.push(line.clone());
        }
        if report.keep_tail.as_ref().is_some_and(|kept| kept.is_ok()) {
            missed.push(format!("{line}; a keep window crossing the step was accepted"));
        }
        for violation in commit_violations(&report) {
            missed.push(format!("{line}; {violation}"));
        }
        seen.push(line);
    }
    assert!(missed.is_empty(), "{kind:?} not detected:\n{}\nall:\n{}", missed.join("\n"), seen.join("\n"));
}

#[test]
fn dropped_blocks_after_an_hour_of_drift_stay_a_gap() {
    assert_step_detected(StepKind::DroppedBlocks(1));
}

#[test]
fn silent_forward_step_after_an_hour_of_drift_stays_a_gap() {
    assert_step_detected(StepKind::SilentForward(STEP));
}

#[test]
fn backward_step_after_an_hour_of_drift_stays_a_gap() {
    assert_step_detected(StepKind::Backward(STEP));
}

// Observation: each block is its receipt minus cpal's callback-to-capture
// delay, so no cross-clock anchor outlives a callback.

#[test]
fn receipt_jitter_up_to_1ms_stays_within_the_capture_bound_for_four_hours() {
    assert_clean(
        Scenario::new(0.0, 20.0, hours(4)).with_receipt_latency(Duration::from_millis(1)),
        &[capture_bound_violations, head_violations],
    );
}

#[test]
fn fallback_path_stays_within_the_capture_bound_for_four_hours() {
    assert_clean(
        Scenario::new(0.0, 100.0, hours(4)).on_fallback_path(),
        &[capture_bound_violations, head_violations],
    );
}

fn assert_detected_at_step(scenario: Scenario) {
    let report = simulate(scenario);
    let step = report.step.as_ref().expect("step was injected");
    assert!(
        step.detected(),
        "{:?} on {} path not detected at its block: {step:?}",
        scenario.step,
        if scenario.fallback { "fallback" } else { "hardware" }
    );
}

#[test]
fn an_inflated_delay_fails_loudly_at_its_block() {
    for scenario in [
        Scenario::new(0.0, 0.0, Duration::from_secs(60)),
        Scenario::new(0.0, 0.0, Duration::from_secs(60)).on_fallback_path(),
    ] {
        assert_detected_at_step(
            scenario.with_step(Duration::from_secs(30), StepKind::BogusDelay(Duration::from_millis(50))),
        );
    }
}

#[test]
fn capture_after_callback_is_counted_as_loss() {
    for scenario in [
        Scenario::new(0.0, 0.0, Duration::from_secs(60)),
        Scenario::new(0.0, 0.0, Duration::from_secs(60)).on_fallback_path(),
    ] {
        let scenario = scenario.with_step(Duration::from_secs(30), StepKind::InvertedDelay);
        assert_detected_at_step(scenario);
        let report = simulate(scenario);
        assert_eq!(report.capture_time_drops, 1, "{report:#?}");
    }
}

/// The first receipt is late: the anchor carries the stall, and the trigger
/// estimate drops by it two blocks later. That is not a backward step.
#[test]
#[ignore = "red: first-receipt stall splits coverage; fix pending clock-contract decision"]
fn a_late_first_receipt_does_not_split_coverage_at_stream_start() {
    // Coverage splits from 5 ms up (MAX_CAPTURE_TIME_SKEW); 1-3 ms only
    // mistimes the commit, which is the same late anchor but not a split.
    for stall_ms in [10, 20] {
        for scenario in [
            Scenario::new(0.0, 0.0, Duration::from_secs(5)),
            Scenario::new(0.0, 0.0, Duration::from_secs(5)).bluebox(),
        ] {
            assert_clean(
                scenario.with_step(Duration::ZERO, StepKind::Stall(Duration::from_millis(stall_ms))),
                &[coverage_violations, commit_violations, map_violations],
            );
        }
    }
}

// Rate model: a lower-envelope affine fit per watch, bounded to +-200 ppm.
// A late block is quarantined until the next block resolves it.

/// The mapper does not see receipt latency, so a stalled receipt is on
/// time: committed at once, with no hold and no gap.
#[test]
fn an_isolated_receipt_stall_resolves_without_a_gap() {
    // 30 ms is longer than one 21.3 ms period.
    for stall in [Duration::from_millis(10), Duration::from_millis(30)] {
        let scenario = Scenario::new(0.0, 0.0, Duration::from_secs(61))
            .with_step(Duration::from_secs(60), StepKind::Stall(stall));
        assert_clean(scenario, &[coverage_violations, map_violations, commit_violations]);
        let report = simulate(scenario);
        let step = report.step.as_ref().unwrap();
        assert!(
            step.head_after.is_some_and(|head| head > step.start_frame),
            "a {stall:?} stalled receipt must not be withheld: {step:?}"
        );
    }
}

/// Two consecutive late receipts (42.7 ms at 1024 frames) fall inside the
/// step-confirmation window, so the on-time block after them resolves both
/// as stalls.
#[test]
fn two_late_receipts_resolve_as_stalls_without_mistimed_commits() {
    for scenario in [
        Scenario::new(0.0, 0.0, Duration::from_secs(70)),
        Scenario::new(0.0, 0.0, Duration::from_secs(70)).small_periods(),
    ] {
        assert_clean(
            scenario.with_step(Duration::from_secs(60), StepKind::DoubleStall(Duration::from_millis(10))),
            &[coverage_violations, commit_violations, map_violations],
        );
    }
}

#[test]
fn device_drift_just_inside_the_fit_bound_runs_clean() {
    for ppm in [190.0, -190.0] {
        assert_clean(
            Scenario::new(ppm, 0.0, hours(1)),
            &[coverage_violations, capture_bound_violations, map_violations, clamp_violations],
        );
    }
}

#[test]
fn device_drift_just_outside_the_fit_bound_is_flagged_and_refused() {
    for ppm in [210.0, -210.0] {
        let report = simulate(Scenario::new(ppm, 0.0, Duration::from_secs(600)));
        assert!(report.clamped_at_s.is_some(), "{ppm} ppm must saturate the fit: {report:#?}");
        assert!(
            report.end_source_error.as_deref().is_some_and(|error| error.contains("200 ppm")),
            "{ppm} ppm must be reported: {report:#?}"
        );
        assert!(
            matches!(&report.keep_tail, Some(Err(error)) if error.contains("200 ppm")),
            "{ppm} ppm must refuse keep rather than export unverified timing: {report:#?}"
        );
    }
}

/// A re-anchor (here a dropped block) restarts the fit, but an
/// out-of-bound rate stays reported and refused for the generation.
#[test]
fn an_out_of_bound_rate_stays_refused_across_a_re_anchor() {
    for ppm in [210.0, -210.0] {
        let report = simulate(
            Scenario::new(ppm, 0.0, Duration::from_secs(64))
                .with_step(Duration::from_secs(60), StepKind::DroppedBlocks(1)),
        );
        assert!(
            matches!(&report.keep_tail, Some(Err(error)) if error.contains("200 ppm")),
            "{ppm} ppm: {:?} / {:?}",
            report.keep_tail,
            report.end_source_error
        );
    }
}

#[test]
fn retained_window_time_map_error_is_bounded() {
    for ppm in [0.0, 100.0, -100.0, 190.0, -190.0] {
        assert_clean(
            Scenario::new(ppm, 0.0, Duration::from_secs(600)).with_retention(Duration::from_secs(60)),
            &[coverage_violations, map_violations],
        );
    }
}

// Small periods: 64 frames at 48 kHz is 1.33 ms, shorter than 0-2 ms of
// receipt jitter, so consecutive observations can arrive out of order.

const SMALL_RUN: Duration = Duration::from_secs(120);

#[test]
fn receipt_jitter_longer_than_a_period_causes_no_false_gaps() {
    for ppm in [0.0, 100.0, -100.0] {
        assert_clean(
            Scenario::new(ppm, 0.0, SMALL_RUN).small_periods(),
            &[coverage_violations, commit_violations, map_violations],
        );
    }
}

#[test]
fn jitter_bursts_cause_no_false_gaps() {
    for scenario in [
        // 50 periods (67 ms) with up to 4 ms more latency. Longer bursts at
        // this mean latency outrun the stream: the backlog would overrun.
        Scenario::new(0.0, 0.0, Duration::from_secs(90))
            .small_periods()
            .with_step(Duration::from_secs(60), StepKind::JitterBurst { blocks: 50, max: Duration::from_millis(4) }),
        // 40 consecutive receipts 3 ms late (53 ms, past the confirmation
        // window) but below T.
        Scenario::new(0.0, 0.0, Duration::from_secs(90))
            .small_periods()
            .with_step(Duration::from_secs(60), StepKind::Stalls(40, Duration::from_millis(3))),
        Scenario::new(0.0, 0.0, Duration::from_secs(120))
            .with_step(Duration::from_secs(60), StepKind::JitterBurst { blocks: 20, max: Duration::from_millis(4) }),
    ] {
        assert_clean(scenario, &[coverage_violations, commit_violations, map_violations]);
    }
}

/// A delayed (held) block must not hide a true backward step on the next.
#[test]
fn a_true_backward_step_right_after_a_delayed_receipt_is_caught() {
    let mut missed = Vec::new();
    for small in [false, true] {
        for stall_ms in [3, 10] {
            let mut scenario = Scenario::new(0.0, 0.0, Duration::from_secs(61)).with_step(
                Duration::from_secs(60),
                StepKind::StallThenBackward(Duration::from_millis(stall_ms), STEP),
            );
            if small {
                scenario = scenario.small_periods();
            }
            let report = simulate(scenario);
            let step = report.step.as_ref().unwrap();
            let line = format!("period {}, stall {stall_ms} ms: {step:?}", scenario.period);
            if !step.detected() {
                missed.push(format!("{line}: backward step not caught at its block"));
            }
            for violation in commit_violations(&report) {
                missed.push(format!("{line}: {violation}"));
            }
        }
    }
    assert!(missed.is_empty(), "{}", missed.join("\n"));
}

#[test]
fn step_negatives_hold_at_64_frames() {
    for kind in [StepKind::DroppedBlocks(1), StepKind::SilentForward(STEP), StepKind::Backward(STEP)] {
        assert_step_detected_with(kind, true, Duration::from_secs(30), Stamps::Raw);
    }
}

#[test]
fn every_committed_block_is_timed_within_the_bound_across_gaps() {
    let mut missed = Vec::new();
    for small in [false, true] {
        for kind in [
            StepKind::DroppedBlocks(3),
            StepKind::SilentForward(STEP),
            StepKind::Backward(STEP),
            StepKind::BogusDelay(Duration::from_millis(50)),
            StepKind::InvertedDelay,
            StepKind::Stall(Duration::from_millis(30)),
        ] {
            let mut scenario =
                Scenario::new(100.0, 0.0, Duration::from_secs(70)).with_step(Duration::from_secs(60), kind);
            if small {
                scenario = scenario.small_periods();
            }
            let report = simulate(scenario);
            for violation in commit_violations(&report) {
                missed.push(format!("period {}, {kind:?}: {violation}", scenario.period));
            }
        }
    }
    assert!(missed.is_empty(), "{}", missed.join("\n"));
}

#[test]
fn window_mapping_error_p99_and_worst_stay_bounded() {
    let mut out = Vec::new();
    let mut failed = false;
    for small in [false, true] {
        for ppm in [0.0, 100.0, -100.0] {
            // Debug cost limits the 64-frame window to 5 s; mapping error
            // grows with window length, which the 60 s 1024-frame case bounds.
            let scenario = if small {
                Scenario::new(ppm, 0.0, Duration::from_secs(60))
                    .small_periods()
                    .with_retention(Duration::from_secs(5))
                    .with_map_checks_every(5.0)
            } else {
                Scenario::new(ppm, 0.0, Duration::from_secs(300))
                    .with_retention(Duration::from_secs(60))
                    .with_map_checks_every(30.0)
            };
            let report = simulate(scenario);
            let (p99, worst) = map_p99_and_worst(&report);
            failed |= worst > MAP_ERROR_BOUND.as_nanos() as f64 || p99 > 0.5e6 || report.gaps > 0;
            out.push(format!(
                "period {}, {ppm:+} ppm: p99 {} worst {} over {} samples, gaps {}",
                scenario.period,
                ms(p99),
                ms(worst),
                report.map_errors.len(),
                report.gaps
            ));
        }
    }
    assert!(!failed, "{}", out.join("\n"));
}

// Option C: each block's capture instant comes from cpal's hardware stamp,
// mapped onto MONOTONIC through the trigger instant and paired RAW and
// MONOTONIC reads, so receipt latency after the status read does not enter.

fn ms_pair((p99, worst): (f64, f64)) -> String {
    format!("p99 {} worst {}", ms(p99), ms(worst))
}

/// A sustained latency rise, below or above T, moves no committed time and
/// opens no gap. At 64 frames mean latency must stay under one period
/// (1.33 ms) or the modeled callback falls behind until it would overrun.
#[test]
fn a_sustained_latency_rise_does_not_move_capture_time() {
    let mut failed = Vec::new();
    for (scenario, rise_ms) in [
        (Scenario::new(0.0, 0.0, Duration::from_secs(400)), 3.0),
        (Scenario::new(0.0, 0.0, Duration::from_secs(400)), 8.0),
        (Scenario::new(0.0, 20.0, Duration::from_secs(400)), 8.0),
        (Scenario::new(0.0, -20.0, Duration::from_secs(400)).stamped_on(Stamps::Monotonic), 8.0),
        (
            Scenario::new(0.0, 0.0, Duration::from_secs(400))
                .small_periods()
                .with_receipt_latency(Duration::from_millis(1)),
            0.5,
        ),
    ] {
        let scenario = scenario
            .with_step(Duration::from_secs(60), StepKind::LatencyRise(Duration::from_secs_f64(rise_ms / 1e3)));
        let report = simulate(scenario);
        let violations: Vec<String> =
            [coverage_violations(&report), commit_violations(&report)].into_iter().flatten().collect();
        if !violations.is_empty() {
            failed.push(format!(
                "period {}, RAW {:+} ppm, {:?} stamps, {rise_ms} ms rise: {}; commit {}",
                scenario.period,
                scenario.raw_ppm,
                scenario.stamps,
                violations.join("; "),
                ms_pair(p99_and_worst(&report.commit_errors))
            ));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// Receipts late by more than T for longer than the 50 ms window, which
/// then drop back: phase 3 took them for a step and committed them
/// mistimed. The mapper keeps every block on time.
#[test]
fn late_receipts_held_past_the_window_then_dropping_back_commit_nothing_mistimed() {
    let mut failed = Vec::new();
    for (scenario, late_ms, count) in [
        (Scenario::new(0.0, 0.0, Duration::from_secs(70)), 10u64, 4u32),
        (Scenario::new(0.0, 0.0, Duration::from_secs(70)).small_periods(), 6, 60),
        (Scenario::new(0.0, 0.0, Duration::from_secs(70)).bluebox(), 10, 20),
    ] {
        let scenario = scenario
            .with_step(Duration::from_secs(60), StepKind::Stalls(count, Duration::from_millis(late_ms)));
        let report = simulate(scenario);
        let violations: Vec<String> =
            [coverage_violations(&report), commit_violations(&report)].into_iter().flatten().collect();
        if !violations.is_empty() {
            failed.push(format!(
                "period {}, {count} x {late_ms} ms: {}; commit {}",
                scenario.period,
                violations.join("; "),
                ms_pair(p99_and_worst(&report.commit_errors))
            ));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// RAW slewing against MONOTONIC maps exactly whichever clock the stamps
/// are on, and the stamp clock is inferred correctly and quickly.
#[test]
fn raw_slew_maps_exactly_and_the_stamp_clock_is_inferred() {
    let mut failed = Vec::new();
    let mut seen = Vec::new();
    for stamps in [Stamps::Raw, Stamps::Monotonic] {
        for raw_ppm in [20.0, -20.0, 100.0, -100.0] {
            let scenario = Scenario::new(0.0, raw_ppm, Duration::from_secs(600))
                .stamped_on(stamps)
                .with_retention(Duration::from_secs(60))
                .with_map_checks_every(30.0);
            let report = simulate(scenario);
            let expected = match stamps {
                Stamps::Raw => PcmStampClock::MonotonicRaw,
                Stamps::Monotonic => PcmStampClock::MonotonicOrFallback,
            };
            // Before the clock is decided the mapping may be off by the
            // slew times the decision time; afterwards only pointer
            // granularity (1 ms) and the smallest receipt latency remain.
            let decide_by = if raw_ppm.abs() >= 100.0 { 5.0 } else { 20.0 };
            let line = format!(
                "{stamps:?} stamps, RAW {raw_ppm:+} ppm: decided {:?}, end {:?}, capture worst {}, commit {}, map {}",
                report.first_decision,
                report.stamp_clock,
                ms(report.max_error_ns),
                ms_pair(p99_and_worst(&report.commit_errors)),
                ms_pair(map_p99_and_worst(&report))
            );
            let mut bad: Vec<String> =
                [coverage_violations(&report), map_violations(&report), commit_violations(&report)]
                    .into_iter()
                    .flatten()
                    .collect();
            if report.max_error_ns.abs() > 1.3e6 {
                bad.push("capture error beyond pointer granularity + 0.3 ms".into());
            }
            if !report.first_decision.is_some_and(|(at_s, clock)| clock == expected && at_s <= decide_by) {
                bad.push(format!("first decision not {expected:?} by {decide_by} s"));
            }
            if report.stamp_clock != expected {
                bad.push(format!("ended as {:?}", report.stamp_clock));
            }
            if !bad.is_empty() {
                failed.push(format!("{line}: {}", bad.join("; ")));
            }
            seen.push(line);
        }
    }
    // A latency step before the slew singles a clock out is common to both
    // envelopes and is taken out; it neither blocks nor misleads inference.
    for (stamps, raw_ppm) in [(Stamps::Raw, 20.0), (Stamps::Monotonic, -20.0), (Stamps::Monotonic, 20.0)] {
        let report = simulate(
            Scenario::new(0.0, raw_ppm, Duration::from_secs(120))
                .stamped_on(stamps)
                .with_step(Duration::from_secs(3), StepKind::LatencyRise(Duration::from_millis(8))),
        );
        let expected = if stamps == Stamps::Raw { PcmStampClock::MonotonicRaw } else { PcmStampClock::MonotonicOrFallback };
        let mut bad: Vec<String> = [coverage_violations(&report), commit_violations(&report)].into_iter().flatten().collect();
        if report.stamp_clock != expected || !report.first_decision.is_some_and(|(_, clock)| clock == expected) {
            bad.push(format!("decided {:?}, ended {:?}", report.first_decision, report.stamp_clock));
        }
        if !bad.is_empty() {
            failed.push(format!("{stamps:?} stamps, RAW {raw_ppm:+} ppm, 8 ms step at 3 s: {}", bad.join("; ")));
        }
    }
    assert!(failed.is_empty(), "{}\nall:\n{}", failed.join("\n"), seen.join("\n"));
}

/// With no slew both clocks' offsets are equally stable: reported
/// ambiguous, and the candidates agree, so timing stays verified.
#[test]
fn both_stamp_clocks_stable_is_reported_ambiguous() {
    let mut failed = Vec::new();
    for scenario in [
        Scenario::new(0.0, 0.0, Duration::from_secs(300)),
        Scenario::new(0.0, 0.0, Duration::from_secs(300)).stamped_on(Stamps::Monotonic),
        Scenario::new(0.0, 0.0, Duration::from_secs(120)).small_periods(),
        Scenario::new(0.0, 0.0, Duration::from_secs(300))
            .with_step(Duration::from_secs(60), StepKind::LatencyRise(Duration::from_millis(8))),
    ] {
        let report = simulate(scenario);
        let mut bad = Vec::new();
        if report.first_decision.is_some() || report.stamp_clock != PcmStampClock::Ambiguous {
            bad.push(format!("guessed {:?}, ended {:?}", report.first_decision, report.stamp_clock));
        }
        if report.unverified_seen {
            bad.push("unverified although the candidates agree".into());
        }
        bad.extend(coverage_violations(&report));
        bad.extend(commit_violations(&report));
        if !bad.is_empty() {
            failed.push(format!("period {}, {:?} stamps, {:?}: {}", scenario.period, scenario.stamps, scenario.step, bad.join("; ")));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
    let mut store = PcmHistoryStore::default();
    let format = PcmFormat { sample_rate: 48_000, channels: 1, sample_format: PcmSampleFormat::I16 };
    let now = Instant::now();
    store.watch_started(ADDRESS, format, now).unwrap();
    let json = store.inventory_json(now);
    assert_eq!(json["sources"][0]["stamp_clock"], "ambiguous", "{json}");
    store.note_stamp_state(ADDRESS, PcmStampState { clock: PcmStampClock::MonotonicOrFallback, unverified: false });
    let json = store.inventory_json(now);
    assert_eq!(json["sources"][0]["stamp_clock"], "monotonic_or_fallback", "{json}");
}

/// A latency floor ramping at half the slew, against it, moves both
/// clocks' envelopes equally: neither is stable. The clock is reported
/// ambiguous, and once the candidates disagree past 1 ms keep refuses with
/// the reason rather than export a guess.
#[test]
fn neither_stamp_clock_stable_is_reported_ambiguous_and_refuses_keep() {
    let mut failed = Vec::new();
    for (scenario, label) in [
        // RAW fast: MONOTONIC's envelope falls 20 us/s; latency rises 10,
        // so the candidates part at 10 us/s, past 1 ms after 100 s.
        (Scenario::new(0.0, 20.0, Duration::from_secs(160)), "RAW stamps, RAW +20 ppm"),
        (Scenario::new(0.0, -20.0, Duration::from_secs(160)).stamped_on(Stamps::Monotonic), "MONOTONIC stamps, RAW -20 ppm"),
    ] {
        let scenario = scenario.with_step(
            Duration::from_secs(2),
            StepKind::LatencyRamp { per_second: Duration::from_micros(10), seconds: 200 },
        );
        let report = simulate(scenario);
        let mut bad = Vec::new();
        if report.first_decision.is_some() || report.stamp_clock != PcmStampClock::Ambiguous {
            bad.push(format!("guessed {:?}, ended {:?}", report.first_decision, report.stamp_clock));
        }
        if report.gaps > 0 {
            bad.push(format!("gaps {}", report.gaps));
        }
        if !matches!(&report.keep_tail, Some(Err(error)) if error.contains("ambiguous")) {
            bad.push(format!("keep not refused as ambiguous: {:?}", report.keep_tail));
        }
        if !report.end_source_error.as_deref().is_some_and(|error| error.contains("ambiguous")) {
            bad.push(format!("inventory error {:?}", report.end_source_error));
        }
        if !bad.is_empty() {
            failed.push(format!("{label}: {}", bad.join("; ")));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// cpal's fallback stamps wakeup time on MONOTONIC, so the mapper gives
/// back receipt minus delay, phase 3's observation, and it can never claim
/// the hardware RAW path.
#[test]
fn the_fallback_path_keeps_receipt_minus_delay_and_is_labelled() {
    let mut failed = Vec::new();
    for raw_ppm in [0.0, 100.0, -100.0] {
        let report = simulate(Scenario::new(0.0, raw_ppm, Duration::from_secs(120)).on_fallback_path());
        let expected =
            if raw_ppm == 0.0 { PcmStampClock::Ambiguous } else { PcmStampClock::MonotonicOrFallback };
        let mut bad = Vec::new();
        if report.max_vs_phase3_ns > 2_000.0 {
            bad.push(format!("differs from receipt minus delay by {}", ms(report.max_vs_phase3_ns)));
        }
        if report.stamp_clock != expected {
            bad.push(format!("reported {:?}, expected {expected:?}", report.stamp_clock));
        }
        if report.first_decision.is_some_and(|(_, clock)| clock == PcmStampClock::MonotonicRaw) {
            bad.push(format!("claimed the RAW hardware path: {:?}", report.first_decision));
        }
        bad.extend(coverage_violations(&report));
        if !bad.is_empty() {
            failed.push(format!("RAW {raw_ppm:+} ppm: {}", bad.join("; ")));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[test]
fn step_negatives_hold_on_monotonic_stamps_at_64_and_1024_frames() {
    for kind in [StepKind::DroppedBlocks(1), StepKind::SilentForward(STEP), StepKind::Backward(STEP)] {
        assert_step_detected_with(kind, true, Duration::from_secs(30), Stamps::Monotonic);
        assert_step_detected_with(kind, false, Duration::from_secs(120), Stamps::Monotonic);
    }
}

/// The mapper reads cpal's absolute stamps, so a step in them is now a
/// timing step: never absorbed silently. A re-trigger (cpal re-prepares
/// the stream after an xrun) restarts `callback` and is counted as loss;
/// the timeline after it is exact again.
#[test]
fn stamp_glitches_and_retriggers_are_never_absorbed_silently() {
    let mut failed = Vec::new();
    for base in [
        Scenario::new(0.0, 0.0, Duration::from_secs(90)),
        Scenario::new(0.0, 100.0, Duration::from_secs(90)),
        Scenario::new(0.0, 100.0, Duration::from_secs(90)).stamped_on(Stamps::Monotonic),
        Scenario::new(0.0, 100.0, Duration::from_secs(90)).on_fallback_path(),
        Scenario::new(0.0, 0.0, Duration::from_secs(90)).small_periods(),
    ] {
        let label = format!("period {}, RAW {:+} ppm, {:?}, fallback {}", base.period, base.raw_ppm, base.stamps, base.fallback);
        let report = simulate(base.with_step(Duration::from_secs(60), StepKind::Retrigger));
        let step = report.step.as_ref().unwrap();
        if !step.detected() || report.capture_time_drops != 1 {
            failed.push(format!("{label}: re-trigger not counted as loss at its block: {step:?}, drops {}", report.capture_time_drops));
        }
        for violation in commit_violations(&report) {
            failed.push(format!("{label}: after re-trigger: {violation}"));
        }
        let report = simulate(base.with_step(Duration::from_secs(60), StepKind::StampGlitch(STEP)));
        if !report.step.as_ref().unwrap().detected() {
            failed.push(format!("{label}: a 10 ms backward stamp glitch was absorbed: {:?}", report.step));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// A held run must never be joined across known loss: a frame jump or an
/// explicit loss inside the run drops it, and no keep spans the loss.
#[test]
fn known_loss_inside_a_held_run_is_never_bridged() {
    let mut failed = Vec::new();
    for small in [false, true] {
        for stamps in [Stamps::Raw, Stamps::Monotonic] {
            let mut scenario = Scenario::new(0.0, 20.0, Duration::from_secs(40))
                .stamped_on(stamps)
                .with_step(Duration::from_secs(30), StepKind::ForwardThenDropped(STEP, 2));
            if small {
                scenario = scenario.small_periods();
            }
            scenario.duration = Duration::from_secs(30) + Duration::from_secs_f64(scenario.keep_seconds() / 2.0);
            let report = simulate(scenario);
            let step = report.step.as_ref().unwrap();
            let label = format!("period {}, {stamps:?}", scenario.period);
            if !step.detected_after_quarantine() {
                failed.push(format!("{label}: not a gap: {step:?}"));
            }
            if report.keep_tail.as_ref().is_some_and(|kept| kept.is_ok()) {
                failed.push(format!("{label}: a keep across the loss was accepted"));
            }
            if report.lost_frames < 2 * scenario.period {
                failed.push(format!("{label}: lost frames {} under the dropped blocks", report.lost_frames));
            }
            for violation in commit_violations(&report) {
                failed.push(format!("{label}: {violation}"));
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// The bluebox through the plug layer: 44.1 kHz stereo, 221-frame periods
/// in a 442-frame buffer, with wakeup and receipt jitter.
#[test]
fn bluebox_44k1_221_frame_stereo_runs_clean() {
    let mut failed = Vec::new();
    let mut seen = Vec::new();
    for device_ppm in [0.0, 100.0, -100.0] {
        let scenario = Scenario::new(device_ppm, 20.0, Duration::from_secs(300))
            .bluebox()
            .with_retention(Duration::from_secs(10))
            .with_map_checks_every(10.0);
        let report = simulate(scenario);
        let line = format!(
            "device {device_ppm:+} ppm: {} blocks, gaps {}, capture worst {}, commit {}, map {}, clock {:?}",
            report.blocks,
            report.gaps,
            ms(report.max_error_ns),
            ms_pair(p99_and_worst(&report.commit_errors)),
            ms_pair(map_p99_and_worst(&report)),
            report.stamp_clock
        );
        let mut bad: Vec<String> = [
            coverage_violations(&report),
            capture_bound_violations(&report),
            map_violations(&report),
            commit_violations(&report),
            head_violations(&report),
        ]
        .into_iter()
        .flatten()
        .collect();
        if report.stamp_clock != PcmStampClock::MonotonicRaw {
            bad.push(format!("stamp clock {:?}", report.stamp_clock));
        }
        if !bad.is_empty() {
            failed.push(format!("{line}: {}", bad.join("; ")));
        }
        seen.push(line);
    }
    assert!(failed.is_empty(), "{}\nall:\n{}", failed.join("\n"), seen.join("\n"));
}

/// Side-by-side evidence against phase 3 (`51385007d`), which this harness
/// reproduces by feeding the store receipt minus delay. Run with
/// `--ignored --nocapture`.
#[test]
#[ignore = "comparison probe; prints a table"]
fn probe_compare_option_c_with_phase3() {
    let mut out = Vec::new();
    let row = |label: &str, scenario: Scenario, out: &mut Vec<String>| {
        for observe in [Observe::Phase3, Observe::Mapper] {
            let report = simulate(scenario.observed_by(observe));
            let (p99, worst) = p99_and_worst(&report.commit_errors);
            let detected = report.step.as_ref().map(|step| step.detected());
            out.push(format!(
                "{label:<52} {observe:<7?} gaps {:>4} lost {:>3} step detected {:<11} commit p99 {:>9} worst {:>9}",
                report.gaps,
                report.lost,
                format!("{detected:?}"),
                ms(p99),
                ms(worst)
            ));
        }
    };
    for (latency, name) in [(Duration::from_micros(200), "quiet 0-0.2 ms"), (Duration::from_millis(2), "0-2 ms")] {
        for step_ms in [2u64, 3, 4] {
            let scenario = Scenario::new(0.0, 0.0, Duration::from_secs(60))
                .small_periods()
                .with_receipt_latency(latency)
                .with_step(Duration::from_secs(30), StepKind::Backward(Duration::from_millis(step_ms)));
            row(&format!("64 fr, {name}, {step_ms} ms backward"), scenario, &mut out);
        }
    }
    for (scenario, label) in [
        (
            Scenario::new(0.0, 0.0, Duration::from_secs(70))
                .with_step(Duration::from_secs(60), StepKind::Stalls(4, Duration::from_millis(10))),
            "1024 fr, 4 x 10 ms late, drop back",
        ),
        (
            Scenario::new(0.0, 0.0, Duration::from_secs(70))
                .small_periods()
                .with_step(Duration::from_secs(60), StepKind::Stalls(60, Duration::from_millis(6))),
            "64 fr, 60 x 6 ms late, drop back",
        ),
        (
            Scenario::new(0.0, 0.0, Duration::from_secs(70))
                .bluebox()
                .with_step(Duration::from_secs(60), StepKind::Stalls(20, Duration::from_millis(10))),
            "bluebox 221 fr, 20 x 10 ms late, drop back",
        ),
        (
            Scenario::new(0.0, 0.0, Duration::from_secs(400))
                .with_step(Duration::from_secs(60), StepKind::LatencyRise(Duration::from_millis(3))),
            "1024 fr, sustained 3 ms rise",
        ),
        (
            Scenario::new(0.0, 0.0, Duration::from_secs(400))
                .with_step(Duration::from_secs(60), StepKind::LatencyRise(Duration::from_millis(8))),
            "1024 fr, sustained 8 ms rise",
        ),
        (Scenario::new(0.0, 0.0, SMALL_RUN).small_periods(), "64 fr, 0-2 ms jitter only"),
    ] {
        row(label, scenario, &mut out);
    }
    for (label, scenario) in [
        ("1024 fr", Scenario::new(0.0, 0.0, Duration::from_secs(120))),
        ("64 fr", Scenario::new(0.0, 0.0, Duration::from_secs(60)).small_periods()),
        ("bluebox", Scenario::new(0.0, 0.0, Duration::from_secs(120)).bluebox()),
        ("1024 fr fallback", Scenario::new(0.0, 0.0, Duration::from_secs(120)).on_fallback_path()),
    ] {
        for stamps in [Stamps::Raw, Stamps::Monotonic] {
            if scenario.fallback && stamps == Stamps::Monotonic {
                continue;
            }
            for raw_ppm in [0.0, 5.0, -5.0, 20.0, -20.0, 100.0, -100.0] {
                let report = simulate(Scenario { raw_ppm, ..scenario }.stamped_on(stamps));
                out.push(format!(
                    "inference {label:<16} {stamps:<9?} RAW {raw_ppm:+6} ppm: first {:?}, end {:?}, capture worst {}, commit {}",
                    report.first_decision.map(|(at_s, clock)| (format!("{at_s:.1} s"), clock)),
                    report.stamp_clock,
                    ms(report.max_error_ns),
                    ms_pair(p99_and_worst(&report.commit_errors))
                ));
            }
        }
    }
    println!("{}", out.join("\n"));
}

/// Store ingest cost with 60 s retained, the `PcmRing` linear-chunk backlog
/// item. Run in release: `cargo test --release -- --ignored --nocapture
/// probe_ingest_cost`. Fills 60 s, then times the next 60 s of blocks.
#[test]
#[ignore = "cost probe; run in release"]
fn probe_ingest_cost_with_60_s_retained() {
    for (rate, channels, period) in [(48_000u32, 1u16, 64u64), (44_100, 2, 221), (48_000, 1, 1024)] {
        let format = PcmFormat { sample_rate: rate, channels, sample_format: PcmSampleFormat::I16 };
        let mut store = PcmHistoryStore::new(PcmHistoryLimits {
            retention: Duration::from_secs(60),
            ..PcmHistoryLimits::default()
        })
        .unwrap();
        let base = Instant::now();
        store.watch_started(ADDRESS, format, base).unwrap();
        let blocks_per_minute = 60 * u64::from(rate) / period;
        let mut times = Vec::with_capacity(blocks_per_minute as usize);
        for index in 0..2 * blocks_per_minute {
            let frame = index * period;
            let at = base + Duration::from_secs(1) + frames_to_duration(frame, rate);
            let samples = PcmSamples::I16(vec![0; (period * u64::from(channels)) as usize]);
            let started = std::time::Instant::now();
            store
                .ingest_block_at(ADDRESS, frame, EPOCH_BASE_NS + frame, at, samples, at + Duration::from_millis(5))
                .unwrap();
            if index >= blocks_per_minute {
                times.push(started.elapsed().as_nanos() as f64);
            }
        }
        let total: f64 = times.iter().sum();
        let (p99, worst) = p99_and_worst(&times);
        let status = store.inventory(base + Duration::from_secs(121)).remove(0);
        println!(
            "{rate} Hz x{channels}, {period} frames: {} pushes per 60 s, mean {:.1} us, p99 {:.1} us, worst {:.1} us, total {:.3} s CPU per 60 s of input ({:.2}% of one core); retained {:.1} s, {} bytes",
            times.len(),
            total / times.len() as f64 / 1e3,
            p99 / 1e3,
            worst / 1e3,
            total / 1e9,
            total / 1e9 / 60.0 * 100.0,
            status.covered_seconds,
            status.retained_bytes
        );
    }
}

/// One block with a bogus late `htstamp` must not move the trigger
/// estimate, or every later block would be mapped early by it. When the
/// outlier exceeds a period (64 frames) the next block's `callback` reads
/// as moving backward, a re-trigger: one block of loss, then exact again.
#[test]
fn a_one_block_stamp_outlier_does_not_move_the_timeline() {
    let mut failed = Vec::new();
    for scenario in [
        Scenario::new(0.0, 0.0, Duration::from_secs(360)),
        Scenario::new(0.0, 20.0, Duration::from_secs(360)).stamped_on(Stamps::Monotonic),
        Scenario::new(0.0, 0.0, Duration::from_secs(120)).small_periods(),
    ] {
        for outlier_ms in [3, 10] {
            let report = simulate(
                scenario.with_step(Duration::from_secs(60), StepKind::ForwardStampOutlier(Duration::from_millis(outlier_ms))),
            );
            let mut bad = commit_violations(&report);
            if scenario.period == 64 {
                if report.capture_time_drops != 1 || report.gaps != 1 {
                    bad.push(format!("expected one re-trigger loss: drops {}, gaps {}", report.capture_time_drops, report.gaps));
                }
            } else {
                bad.extend(coverage_violations(&report));
            }
            if !bad.is_empty() {
                failed.push(format!("period {}, {:?} stamps, {outlier_ms} ms: {}", scenario.period, scenario.stamps, bad.join("; ")));
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// Once a latency ramp that kept the clock ambiguous stops, the slew
/// singles out MONOTONIC. The candidates then disagree by over 1 ms, so
/// switching the mapping is a discontinuity: a gap, never a silent step,
/// and the timeline after it is exact.
#[test]
fn switching_clocks_while_candidates_disagree_is_a_gap() {
    let scenario = Scenario::new(0.0, -20.0, Duration::from_secs(400))
        .stamped_on(Stamps::Monotonic)
        .with_step(Duration::from_secs(2), StepKind::LatencyRamp { per_second: Duration::from_micros(10), seconds: 140 });
    let report = simulate(scenario);
    assert_eq!(report.stamp_clock, PcmStampClock::MonotonicOrFallback, "{:?}", report.first_decision);
    assert!(report.first_decision.is_some_and(|(at_s, _)| at_s > 140.0), "{:?}", report.first_decision);
    assert!(report.gaps >= 1, "the switch must be a gap: gaps {}", report.gaps);
    assert_eq!(report.capture_time_drops, 1, "{report:#?}");
    assert!(matches!(report.keep_tail, Some(Ok(()))), "{:?}", report.keep_tail);
    assert!(report.end_source_error.is_none(), "{:?}", report.end_source_error);
}
