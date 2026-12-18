//! Synthetic-time evidence for the PCM input clock. Nothing here opens a
//! device or sleeps: a modeled ALSA capture stream on cpal 0.17.1's hardware
//! or fallback timestamp path feeds `capture_local_time` and
//! `PcmHistoryStore`.
//!
//! True time is CLOCK_MONOTONIC, the clock behind `std::time::Instant`.
//! `device_ppm > 0` means the device sample clock runs fast against it.
//! `raw_ppm > 0` means CLOCK_MONOTONIC_RAW, the clock cpal stamps with when
//! the driver accepts it, runs fast against it (NTP is slowing MONOTONIC).

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use kaijutsu_audio::{PcmFormat, PcmSampleFormat, PcmSamples};

use super::capture_local_time;
use crate::pcm_history::{PcmHistoryLimits, PcmHistoryStore};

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
}

#[derive(Clone, Copy, Debug)]
struct Scenario {
    rate: u32,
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
            period: 1024,
            device_ppm,
            raw_ppm,
            pointer_granularity: 48,
            max_wake: Duration::from_millis(2),
            max_receipt_latency: Duration::from_micros(500),
            fallback: false,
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
        period,
        device_ppm,
        raw_ppm,
        pointer_granularity,
        max_wake,
        max_receipt_latency,
        fallback,
        drain,
        retention,
        map_check_every,
        duration,
        step,
    } = scenario;
    let format = PcmFormat {
        sample_rate: rate,
        channels: 1,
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
        ..Report::default()
    };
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
    let mut then_backward: Option<Duration> = None;
    let mut burst_left = 0u32;
    let mut burst_max = Duration::ZERO;
    let mut latency_rise_ns = 0.0f64;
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
                    then_backward = Some(back);
                }
                StepKind::JitterBurst { blocks, max } => {
                    burst_left = blocks;
                    burst_max = max;
                }
                StepKind::LatencyRise(d) => latency_rise_ns = d.as_nanos() as f64,
            }
            offsets.push((app_frame, true_offset_ns));
            elapsed_ns = device_frame as f64 / rate_dev * NS + true_offset_ns;
            // A chained backward step lands on the next block.
            pending_step = then_backward.take().map(|back| (Duration::ZERO, StepKind::Backward(back)));
            is_step = true;
            confirm_at_ns = Some(elapsed_ns + 100e6);
        }
        let start_true = t0 + elapsed_ns;
        let end_true = t0 + (device_frame + period) as f64 / rate_dev * NS + true_offset_ns;
        // One callback thread: the next status read follows the last receipt.
        let status_true = (end_true + jitter(max_wake)).max(prev_receipt);
        let mut readi_done = status_true + jitter(max_receipt_latency) + latency_rise_ns;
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
        let callback_ns = if fallback {
            readi_done - creation + stamp_offset_ns
        } else {
            raw_of(status_true) + stamp_offset_ns - trigger_raw
        };
        let callback = stream_instant(callback_ns.round() as i64);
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
        let Some(observed) = capture_local_time(timestamp, receipt) else {
            // pcm_in counts the block as a queue drop; the drainer marks it.
            report.capture_time_drops += 1;
            let gaps_before = if is_step { store.inventory(wall_now)[0].gaps } else { 0 };
            store.mark_loss_with_frames(ADDRESS, wall_now, period);
            if is_step {
                report.step = Some(StepOutcome {
                    at_s: sim_s,
                    start_frame: app_frame,
                    result: Err("capture_local_time refused the block".into()),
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
        let result = store.ingest_block_at(
            ADDRESS,
            app_frame,
            epoch_ns,
            observed,
            PcmSamples::I16(vec![0; period as usize]),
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
    let mut errors = r.map_errors.clone();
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
    assert_step_detected_with(kind, false, hours(1));
}

fn assert_step_detected_with(kind: StepKind, small_periods: bool, drift: Duration) {
    let mut missed = Vec::new();
    let mut seen = Vec::new();
    for (device_ppm, raw_ppm) in DRIFTS {
        let mut scenario = Scenario::new(device_ppm, raw_ppm, drift).with_step(drift, kind);
        if small_periods {
            scenario = scenario.small_periods();
        }
        // The final keep window reaches back across the step.
        scenario.duration = drift + Duration::from_secs_f64(scenario.keep_seconds() / 2.0);
        let report = simulate(scenario);
        let step = report.step.as_ref().expect("step was injected");
        let line = format!(
            "period {}, device {device_ppm:+} ppm, RAW {raw_ppm:+} ppm: step at {:.3} s -> {:?}, gaps {} -> {} -> {:?}, joined without gap {}, head after step {:?} (step frame {})",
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

/// Only `callback - capture` is read from cpal's clock, so a step in its
/// absolute stamps (true timing unchanged) is not a discontinuity.
#[test]
fn a_stamp_clock_glitch_does_not_move_capture_time() {
    for scenario in [
        Scenario::new(0.0, 0.0, hours(1) + Duration::from_secs(1)),
        Scenario::new(0.0, 0.0, hours(1) + Duration::from_secs(1)).on_fallback_path(),
    ] {
        assert_clean(
            scenario.with_step(hours(1), StepKind::StampGlitch(STEP)),
            &[coverage_violations, capture_bound_violations, head_violations],
        );
    }
}

// Rate model: a lower-envelope affine fit per watch, bounded to +-200 ppm.
// A late block is quarantined until the next block resolves it.

#[test]
fn an_isolated_receipt_stall_resolves_without_a_gap() {
    // 30 ms is longer than one 21.3 ms period.
    for stall in [Duration::from_millis(10), Duration::from_millis(30)] {
        let scenario = Scenario::new(0.0, 0.0, Duration::from_secs(61))
            .with_step(Duration::from_secs(60), StepKind::Stall(stall));
        assert_clean(scenario, &[coverage_violations, map_violations]);
        let report = simulate(scenario);
        let step = report.step.as_ref().unwrap();
        assert!(
            step.head_after.is_some_and(|head| head <= step.start_frame),
            "a {stall:?} stalled block must be withheld until resolved: {step:?}"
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
        assert_step_detected_with(kind, true, Duration::from_secs(30));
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

/// A latency rise below T that stays is indistinguishable from a silent
/// forward step of the same size below T: no gap, and the model drifts
/// toward the raised latency, so mapped time is late by up to the rise. At
/// 64 frames the mean latency must stay under one period (1.33 ms) or the
/// callback falls behind until the stream would overrun.
#[test]
fn a_sustained_latency_rise_below_t_shifts_time_by_at_most_the_rise() {
    for (scenario, rise_ms) in [
        (Scenario::new(0.0, 0.0, Duration::from_secs(400)), 3.0),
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
        assert!(coverage_violations(&report).is_empty(), "{:?}", coverage_violations(&report));
        let limit = report.commit_bound_ns + rise_ms * 1e6;
        assert!(
            report.max_commit_error_ns.abs() <= limit,
            "period {}: committed time off by {} with a {rise_ms} ms rise",
            scenario.period,
            ms(report.max_commit_error_ns)
        );
    }
}

/// Receipts late by more than T for longer than the confirmation window
/// look exactly like a true forward step: a gap, then a timeline late by
/// the latency. This is the observation model's limit, and the mistiming is
/// bounded by the latency. When latency drops back by more than T the
/// early blocks are a backward jump and the late stretch is isolated by a
/// second gap (1024 frames, 10 ms). When it drops back by less than T plus
/// jitter it merges into later coverage (64 frames, 6 ms).
#[test]
fn late_receipts_past_the_confirmation_window_are_taken_for_a_step() {
    for (scenario, late_ms, count, isolated) in [
        (Scenario::new(0.0, 0.0, Duration::from_secs(70)), 10u64, 4u32, true),
        (Scenario::new(0.0, 0.0, Duration::from_secs(70)).small_periods(), 6, 60, false),
    ] {
        let scenario = scenario
            .with_step(Duration::from_secs(60), StepKind::Stalls(count, Duration::from_millis(late_ms)));
        let report = simulate(scenario);
        let gaps = if isolated { 2 } else { 1 };
        assert!(report.gaps >= gaps, "period {}: {report:#?}", scenario.period);
        assert!(
            report.max_commit_error_ns.abs() <= report.commit_bound_ns + late_ms as f64 * 1e6,
            "period {}: mistiming beyond the latency: {}",
            scenario.period,
            ms(report.max_commit_error_ns)
        );
    }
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
