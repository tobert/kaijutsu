//! Synthetic-time evidence for the PCM input clock. Nothing here opens a
//! device or sleeps: a modeled ALSA capture stream hands one status read per
//! block to `observe()`, and the result feeds `PcmHistoryStore`.
//!
//! True time is CLOCK_MONOTONIC, the clock behind `std::time::Instant` and
//! the clock the PCM stamps with (`tstamp_type` MONOTONIC). `device_ppm > 0`
//! means the device sample clock runs fast against it. A stall before the
//! status read moves the status time (the pointer has advanced, so `delay`
//! grows with it); a stall after it moves only the receipt.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use kaijutsu_audio::{PcmFormat, PcmSampleFormat, PcmSamples};

use super::alsa_status::{observe, MonotonicNs, Origin, StatusSnapshot, Timebase, TriggerWatch};
use crate::pcm_history::{PcmHistoryLimits, PcmHistoryStore};
use alsa::pcm::{Frames, State};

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

/// What CLOCK_MONOTONIC reads at the harness's `base` instant: arbitrary and
/// large, so nothing may assume the PCM's clock starts at zero.
const MONO_AT_BASE_NS: f64 = 3_000.0 * NS;

/// CLOCK_MONOTONIC at `ns` after the harness's `base`, built the way the
/// reader will build it: from a `timespec`.
fn mono(ns: f64) -> MonotonicNs {
    let total = (MONO_AT_BASE_NS + ns).round() as i64;
    MonotonicNs::from_timespec(libc::timespec {
        tv_sec: total.div_euclid(1_000_000_000) as _,
        tv_nsec: total.rem_euclid(1_000_000_000) as _,
    })
    .expect("a positive time")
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
    /// The PCM's `htstamp` steps while true timing is unchanged.
    StampGlitch(Duration),
    /// One block reports this much more delay than it has.
    BogusDelay(Duration),
    /// One block reports `delay` below `avail`.
    InvertedDelay,
    /// One block's receipt is this late (preempted after the status read);
    /// the status, and so the capture time, is unchanged.
    Stall(Duration),
    /// One block's status read is this late (preempted before it): the
    /// stamp and `delay` both grow by it, and the capture time must not move.
    StallBeforeStatus(Duration),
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
    /// An xrun recovered in place: the stream restarts (its trigger stamp
    /// moves to this block's status) after losing this many blocks.
    Xrun(u64),
    /// A silent forward step, then this many dropped blocks on the next.
    ForwardThenDropped(Duration, u64),
    /// One block's `htstamp` reads this much later than the truth.
    ForwardStampOutlier(Duration),
    /// One block's status is taken while the stream is in XRUN: `delay` and
    /// `avail` read 0 and `htstamp` is the previous status's.
    XrunStatus,
}

#[derive(Clone, Copy, Debug)]
struct Scenario {
    rate: u32,
    channels: u16,
    period: u64,
    device_ppm: f64,
    /// Hardware pointer granularity in frames (USB audio moves about 1 ms).
    pointer_granularity: u64,
    /// Bound of deterministic callback wakeup delay after a period completes.
    max_wake: Duration,
    /// Bound of deterministic latency from the status read to receipt.
    max_receipt_latency: Duration,
    /// Frames the driver holds between the wire and the pointer, as a time:
    /// the status reports `delay = avail + in_flight` and the reader is woken
    /// that much later (snd-usb-audio: up to about 8 ms).
    in_flight: Duration,
    /// A pointer that runs ahead of the truth by up to this much (a driver
    /// that interpolates inside a period), instead of quantizing down.
    pointer_lead: Duration,
    /// Hardware buffer in periods; the status never reports more delay than
    /// the buffer plus a period.
    buffer_periods: u64,
    /// Owner worker drain delay after the callback (it sleeps 5 ms).
    drain: Duration,
    retention: Duration,
    /// Seconds between frame-map checks.
    map_check_every: f64,
    duration: Duration,
    step: Option<(Duration, StepKind)>,
}

impl Scenario {
    fn new(device_ppm: f64, duration: Duration) -> Self {
        Self {
            rate: 48_000,
            channels: 1,
            period: 1024,
            device_ppm,
            pointer_granularity: 48,
            max_wake: Duration::from_millis(2),
            max_receipt_latency: Duration::from_micros(500),
            buffer_periods: 40,
            in_flight: Duration::ZERO,
            pointer_lead: Duration::ZERO,
            drain: Duration::from_millis(5),
            retention: RETENTION,
            map_check_every: 60.0,
            duration,
            step: None,
        }
    }

    fn with_in_flight(mut self, in_flight: Duration) -> Self {
        self.in_flight = in_flight;
        self
    }

    fn with_pointer_lead(mut self, lead: Duration) -> Self {
        self.pointer_lead = lead;
        self
    }

    fn with_buffer_periods(mut self, periods: u64) -> Self {
        self.buffer_periods = periods;
        self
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
        // The modeled callback thread falls behind during receipt bursts,
        // and the backlog (up to ~300 ms here) must fit in the buffer or the
        // device would overrun; 400 periods is 533 ms.
        self.buffer_periods = 400;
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

    /// The shape audiod asks of a device: 48 kHz stereo, 240-frame periods
    /// (5 ms) in a 40-period buffer (200 ms), USB pointer moves of 1 ms.
    /// Retention is short so a debug run stays cheap at 200 blocks a second.
    fn production(mut self) -> Self {
        self.rate = 48_000;
        self.channels = 2;
        self.period = 240;
        self.pointer_granularity = 48;
        self.buffer_periods = 40;
        self.retention = Duration::from_secs(5);
        self.map_check_every = 10.0;
        self
    }

    /// The bluebox as seen through ALSA's plug layer: 44.1 kHz stereo,
    /// 221-frame periods (5 ms) in the 40-period buffer audiod asks for,
    /// USB pointer moves of 1 ms.
    fn bluebox(mut self) -> Self {
        self.rate = 44_100;
        self.channels = 2;
        self.period = 221;
        self.pointer_granularity = 44;
        self.max_wake = Duration::from_millis(2);
        self.max_receipt_latency = Duration::from_micros(500);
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

/// The duration of `frames` at the nominal rate.
fn frames_to_duration(frames: u64, rate: u32) -> Duration {
    let secsf = frames as f64 / f64::from(rate);
    let secs = secsf as u64;
    let nanos = ((secsf - secs as f64) * 1_000_000_000.0) as u32;
    Duration::new(secs, nanos)
}

fn simulate(scenario: Scenario) -> Report {
    let Scenario {
        rate,
        channels,
        period,
        device_ppm,
        pointer_granularity,
        max_wake,
        max_receipt_latency,
        in_flight,
        pointer_lead,
        buffer_periods,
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
    let t0 = NS;
    // The PCM's trigger stamp, and the one the reader expects: both on
    // MONOTONIC, an arbitrary distance from `base`.
    let mut trigger = mono(t0);
    let mut watch = TriggerWatch::new();
    let origin = Origin::new(base, mono(0.0));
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
    let mut status_late_by_ns = 0.0f64;
    let mut xrun_blocks = 0u64;
    let mut xrun_status = false;
    let mut last_status_ns = 0.0f64;
    let mut then: Option<StepKind> = None;
    let mut burst_left = 0u32;
    let mut burst_max = Duration::ZERO;
    let mut latency_rise_ns = 0.0f64;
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
                StepKind::StallBeforeStatus(d) => status_late_by_ns = d.as_nanos() as f64,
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
                StepKind::Xrun(blocks) => {
                    device_frame += blocks * period;
                    app_frame += blocks * period;
                    xrun_blocks = blocks;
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
                StepKind::XrunStatus => xrun_status = true,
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
        // The reader is woken when a period is readable, in_flight after the
        // device captured it.
        let in_flight_ns = in_flight.as_nanos() as f64;
        let status_true = (end_true + in_flight_ns + jitter(max_wake) + std::mem::take(&mut status_late_by_ns))
            .max(prev_receipt);
        // `now` is read after the status and receipt latency and stalls are
        // all counted before it: the worst case for the status-to-now bound.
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
        // The pointer read at status time. By default it is quantized down
        // like a coarse driver, so a block is never stamped early; with a
        // lead it runs ahead of the truth. The status reports the pointer
        // as `avail` and the frames still in the driver as `delay - avail`.
        let in_flight_frames = (in_flight_ns / NS * rate_dev).round() as u64;
        let captured = ((status_true - t0 - true_offset_ns) / NS * rate_dev).floor() as u64;
        let visible = captured.saturating_sub(in_flight_frames);
        let hw_ptr = if pointer_lead.is_zero() {
            visible / pointer_granularity * pointer_granularity
        } else {
            visible + (jitter(pointer_lead) / NS * rate_dev).round() as u64
        }
        .max(device_frame + period);
        let avail_frames = (hw_ptr - device_frame) as Frames;
        let mut delay_frames = avail_frames + in_flight_frames as Frames;
        delay_frames += (extra_delay_ns / NS * f64::from(rate)).round() as Frames;
        if inverted {
            delay_frames = avail_frames - 1;
        }
        // A restart stamps the trigger at this status read.
        if xrun_blocks > 0 {
            trigger = mono(status_true);
        }
        let mut snapshot = StatusSnapshot {
            state: State::Running,
            htstamp: mono(status_true + stamp_offset_ns + std::mem::take(&mut outlier_ns)),
            trigger,
            avail: avail_frames,
            delay: delay_frames,
        };
        if std::mem::take(&mut xrun_status) {
            // The kernel stops updating the pointer in XRUN: delay reads 0.
            snapshot.state = State::XRun;
            snapshot.avail = 0;
            snapshot.delay = 0;
            snapshot.htstamp = mono(last_status_ns);
        }
        last_status_ns = status_true;
        let timebase = Timebase {
            rate,
            buffer: (buffer_periods * period) as Frames,
            now: mono(readi_done),
        };
        let receipt = at(base, readi_done);
        wall_now = receipt + drain;
        let sim_s = elapsed_ns / NS;
        let observation = observe(snapshot, timebase, &mut watch).ok();
        let mapped = observation.and_then(|seen| origin.instant_at(seen.capture));
        let Some(observed) = mapped else {
            // The reader counts the block as a queue drop; the drainer marks
            // it. `detected()` is then true by construction: assert the drop.
            report.capture_time_drops += 1;
            let gaps_before = if is_step { store.inventory(wall_now)[0].gaps } else { 0 };
            store.mark_loss_with_frames(ADDRESS, wall_now, period);
            if is_step {
                report.step = Some(StepOutcome {
                    at_s: sim_s,
                    start_frame: app_frame,
                    result: Err("observe refused the block".into()),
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
                if observation.is_some_and(|seen| seen.trigger_changed) {
            // The reader counts the frames the restart lost, as the drainer
            // does for a queue drop; the watch has taken the new trigger.
            store.mark_loss_with_frames(ADDRESS, wall_now, xrun_blocks * period);
            xrun_blocks = 0;
        }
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
/// Blind spot: `capture_time_at_frame` returns the store's model time, so a
/// block committed out of a held run (pcm_history.rs, `ingest_block_at`'s
/// late-run path) is reported at the model's time, not at the mistimed time
/// it was observed at. A mistimed held-run commit shows up in
/// `capture_bound_violations` (observed time against truth) and in the map
/// checks, not here.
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
        "device {:+} ppm vs MONOTONIC, {:.1} h, {} blocks: ",
        scenario.device_ppm,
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
    assert_clean(Scenario::new(-20.0, hours(1)), &[coverage_violations, capture_bound_violations, map_violations]);
}

#[test]
fn device_fast_20ppm_against_host_keeps_coverage_for_an_hour() {
    assert_clean(Scenario::new(20.0, hours(1)), &[coverage_violations, capture_bound_violations, map_violations]);
}

#[test]
fn device_slow_100ppm_against_host_keeps_coverage_for_an_hour() {
    assert_clean(Scenario::new(-100.0, hours(1)), &[coverage_violations, capture_bound_violations, map_violations]);
}

#[test]
fn device_fast_100ppm_against_host_keeps_coverage_for_an_hour() {
    assert_clean(Scenario::new(100.0, hours(1)), &[coverage_violations, capture_bound_violations, map_violations]);
}

/// Control: exact clocks with wakeup jitter and pointer granularity must run
/// clean for hours, or the harness itself is wrong.
#[test]
fn exact_clocks_with_jitter_stay_clean_for_four_hours() {
    assert_clean(
        Scenario::new(0.0, hours(4)),
        &[coverage_violations, capture_bound_violations, head_violations],
    );
}

// Negatives: real discontinuities stay discontinuities after an hour of
// drift. A fix that absorbs drift by widening the tolerance fails these.

const DRIFTS: [f64; 3] = [0.0, 100.0, -100.0];

fn assert_step_detected(kind: StepKind) {
    assert_step_detected_with(kind, false, hours(1));
}

fn assert_step_detected_with(kind: StepKind, small_periods: bool, drift: Duration) {
    assert_step_detected_shaped(kind, if small_periods { Scenario::small_periods } else { |s| s }, drift);
}

fn assert_step_detected_shaped(kind: StepKind, shape: fn(Scenario) -> Scenario, drift: Duration) {
    let mut missed = Vec::new();
    let mut seen = Vec::new();
    for device_ppm in DRIFTS {
        let mut scenario = shape(Scenario::new(device_ppm, drift)).with_step(drift, kind);
        // The final keep window reaches back across the step.
        scenario.duration = drift + Duration::from_secs_f64(scenario.keep_seconds() / 2.0);
        let report = simulate(scenario);
        let step = report.step.as_ref().expect("step was injected");
        let line = format!(
            "period {}, device {device_ppm:+} ppm: step at {:.3} s -> {:?}, gaps {} -> {} -> {:?}, joined without gap {}, head after step {:?} (step frame {})",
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

// Observation: each block's capture time is one status read's htstamp less
// its delay, so receipt latency never enters.

#[test]
fn receipt_jitter_up_to_1ms_stays_within_the_capture_bound_for_four_hours() {
    assert_clean(
        Scenario::new(0.0, hours(4)).with_receipt_latency(Duration::from_millis(1)),
        &[capture_bound_violations, head_violations],
    );
}

fn assert_detected_at_step(scenario: Scenario) {
    let report = simulate(scenario);
    let step = report.step.as_ref().expect("step was injected");
    assert!(
        step.detected(),
        "{:?} not detected at its block: {step:?}",
        scenario.step
    );
}

#[test]
fn an_inflated_delay_fails_loudly_at_its_block() {
    assert_detected_at_step(
        Scenario::new(0.0, Duration::from_secs(60))
            .with_step(Duration::from_secs(30), StepKind::BogusDelay(Duration::from_millis(50))),
    );
}

#[test]
fn a_delay_below_avail_is_counted_as_loss() {
    let scenario = Scenario::new(0.0, Duration::from_secs(60))
        .with_step(Duration::from_secs(30), StepKind::InvertedDelay);
    assert_detected_at_step(scenario);
    let report = simulate(scenario);
    assert_eq!(report.capture_time_drops, 1, "{report:#?}");
}

/// The first block is late, whether the stall comes before the status read
/// (the stamp and the delay both grow) or after it (only the receipt does).
/// The capture time does not depend on either, so nothing splits.
///
/// Red before this commit (ba588c967, against `StampMapper`, 10 ms stall,
/// default scenario): "coverage split: gaps=1 lost=1 first gap by 1.0 s; 1
/// blocks rejected as 'capture time moved backward relative to sample
/// position', first at 0.0 s; committed block mistimed by 10.398 ms at
/// 0.000 s (bound 2.000 ms)". There 1-3 ms stalls were not rejected but
/// mistimed the commit past its bound, and 20 ms on the bluebox rejected a
/// second block as "PCM observation time moved backward".
#[test]
fn a_late_first_receipt_does_not_split_coverage_at_stream_start() {
    for stall_ms in [1, 2, 3, 5, 10, 20] {
        for scenario in [
            Scenario::new(0.0, Duration::from_secs(5)),
            Scenario::new(0.0, Duration::from_secs(5)).bluebox(),
        ] {
            for stall in [
                StepKind::Stall(Duration::from_millis(stall_ms)),
                StepKind::StallBeforeStatus(Duration::from_millis(stall_ms)),
            ] {
                assert_clean(
                    scenario.with_step(Duration::ZERO, stall),
                    &[coverage_violations, commit_violations, map_violations],
                );
            }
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
        let scenario = Scenario::new(0.0, Duration::from_secs(61))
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
        Scenario::new(0.0, Duration::from_secs(70)),
        Scenario::new(0.0, Duration::from_secs(70)).small_periods(),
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
            Scenario::new(ppm, hours(1)),
            &[coverage_violations, capture_bound_violations, map_violations, clamp_violations],
        );
    }
}

#[test]
fn device_drift_just_outside_the_fit_bound_is_flagged_and_refused() {
    for ppm in [210.0, -210.0] {
        let report = simulate(Scenario::new(ppm, Duration::from_secs(600)));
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
            Scenario::new(ppm, Duration::from_secs(64))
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
            Scenario::new(ppm, Duration::from_secs(600)).with_retention(Duration::from_secs(60)),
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
            Scenario::new(ppm, SMALL_RUN).small_periods(),
            &[coverage_violations, commit_violations, map_violations],
        );
    }
}

#[test]
fn jitter_bursts_cause_no_false_gaps() {
    for scenario in [
        // 50 periods (67 ms) with up to 4 ms more latency. Longer bursts at
        // this mean latency outrun the stream: the backlog would overrun.
        Scenario::new(0.0, Duration::from_secs(90))
            .small_periods()
            .with_step(Duration::from_secs(60), StepKind::JitterBurst { blocks: 50, max: Duration::from_millis(4) }),
        // 40 consecutive receipts 3 ms late (53 ms, past the confirmation
        // window) but below T.
        Scenario::new(0.0, Duration::from_secs(90))
            .small_periods()
            .with_step(Duration::from_secs(60), StepKind::Stalls(40, Duration::from_millis(3))),
        Scenario::new(0.0, Duration::from_secs(120))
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
            let mut scenario = Scenario::new(0.0, Duration::from_secs(61)).with_step(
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
                Scenario::new(100.0, Duration::from_secs(70)).with_step(Duration::from_secs(60), kind);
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
                Scenario::new(ppm, Duration::from_secs(60))
                    .small_periods()
                    .with_retention(Duration::from_secs(5))
                    .with_map_checks_every(5.0)
            } else {
                Scenario::new(ppm, Duration::from_secs(300))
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

// Each block's capture instant is one status read's htstamp less its delay,
// so receipt latency after the status read does not enter.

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
        (Scenario::new(0.0, Duration::from_secs(400)), 3.0),
        (Scenario::new(0.0, Duration::from_secs(400)), 8.0),
        (
            Scenario::new(0.0, Duration::from_secs(400))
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
                "period {}, {rise_ms} ms rise: {}; commit {}",
                scenario.period,
                violations.join("; "),
                ms_pair(p99_and_worst(&report.commit_errors))
            ));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// Receipts late by more than T for longer than the 50 ms window, which
/// then drop back: receipt-based timing took them for a step and committed
/// them mistimed. The status stamp keeps every block on time.
#[test]
fn late_receipts_held_past_the_window_then_dropping_back_commit_nothing_mistimed() {
    let mut failed = Vec::new();
    for (scenario, late_ms, count) in [
        (Scenario::new(0.0, Duration::from_secs(70)), 10u64, 4u32),
        (Scenario::new(0.0, Duration::from_secs(70)).small_periods(), 6, 60),
        (Scenario::new(0.0, Duration::from_secs(70)).bluebox(), 10, 20),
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

#[test]
fn step_negatives_hold_at_64_and_1024_frames_over_longer_drift() {
    for kind in [StepKind::DroppedBlocks(1), StepKind::SilentForward(STEP), StepKind::Backward(STEP)] {
        assert_step_detected_with(kind, true, Duration::from_secs(30));
        assert_step_detected_with(kind, false, Duration::from_secs(120));
    }
}

/// `htstamp` is read absolutely, so a step in it is a timing step: never
/// absorbed silently. A restart we did not cause (the trigger stamp moves)
/// is counted as loss and the timeline after it is exact again.
#[test]
fn stamp_glitches_and_xruns_are_never_absorbed_silently() {
    let mut failed = Vec::new();
    for base in [
        Scenario::new(0.0, Duration::from_secs(90)),
        Scenario::new(100.0, Duration::from_secs(90)),
        Scenario::new(0.0, Duration::from_secs(90)).bluebox(),
        Scenario::new(0.0, Duration::from_secs(90)).small_periods(),
    ] {
        let label = format!("period {}, device {:+} ppm", base.period, base.device_ppm);
        let report = simulate(base.with_step(Duration::from_secs(60), StepKind::Xrun(2)));
        let step = report.step.as_ref().unwrap();
        if !step.detected() || report.gaps != 1 || report.lost_frames < 2 * base.period {
            failed.push(format!(
                "{label}: xrun not counted as loss at its block: {step:?}, gaps {}, lost frames {}",
                report.gaps, report.lost_frames
            ));
        }
        for violation in commit_violations(&report) {
            failed.push(format!("{label}: after xrun: {violation}"));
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
        {
            let mut scenario = Scenario::new(0.0, Duration::from_secs(40))
                .with_step(Duration::from_secs(30), StepKind::ForwardThenDropped(STEP, 2));
            if small {
                scenario = scenario.small_periods();
            }
            scenario.duration = Duration::from_secs(30) + Duration::from_secs_f64(scenario.keep_seconds() / 2.0);
            let report = simulate(scenario);
            let step = report.step.as_ref().unwrap();
            let label = format!("period {}", scenario.period);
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

/// The bluebox through the plug layer: 44.1 kHz stereo, 221-frame periods,
/// with wakeup and receipt jitter.
#[test]
fn bluebox_44k1_221_frame_stereo_runs_clean() {
    let mut failed = Vec::new();
    let mut seen = Vec::new();
    for device_ppm in [0.0, 100.0, -100.0] {
        let scenario = Scenario::new(device_ppm, Duration::from_secs(300))
            .bluebox()
            .with_retention(Duration::from_secs(10))
            .with_map_checks_every(10.0);
        let report = simulate(scenario);
        let line = format!(
            "device {device_ppm:+} ppm: {} blocks, gaps {}, capture worst {}, commit {}, map {}",
            report.blocks,
            report.gaps,
            ms(report.max_error_ns),
            ms_pair(p99_and_worst(&report.commit_errors)),
            ms_pair(map_p99_and_worst(&report))
        );
        let bad: Vec<String> = [
            coverage_violations(&report),
            capture_bound_violations(&report),
            map_violations(&report),
            commit_violations(&report),
            head_violations(&report),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !bad.is_empty() {
            failed.push(format!("{line}: {}", bad.join("; ")));
        }
        seen.push(line);
    }
    assert!(failed.is_empty(), "{}\nall:\n{}", failed.join("\n"), seen.join("\n"));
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

/// One block with a late `htstamp` moves only that block. Within the
/// future bound (1 ms past the receipt's clock reading) it is a late block
/// and commits cleanly; beyond it the stamp is on the wrong clock and the
/// block is refused and counted as loss, one gap, then exact again.
#[test]
fn a_one_block_stamp_outlier_does_not_move_the_timeline() {
    let mut failed = Vec::new();
    for (scenario, outlier, refused) in [
        (Scenario::new(0.0, Duration::from_secs(360)), Duration::from_micros(500), false),
        (Scenario::new(0.0, Duration::from_secs(360)), Duration::from_millis(3), true),
        (Scenario::new(0.0, Duration::from_secs(360)), Duration::from_millis(10), true),
        (Scenario::new(20.0, Duration::from_secs(360)).bluebox(), Duration::from_millis(10), true),
        (Scenario::new(0.0, Duration::from_secs(120)).small_periods(), Duration::from_millis(10), true),
    ] {
        let report = simulate(scenario.with_step(Duration::from_secs(60), StepKind::ForwardStampOutlier(outlier)));
        let mut bad = commit_violations(&report);
        if refused {
            if report.capture_time_drops != 1 || report.gaps != 1 {
                bad.push(format!("expected one refused block: drops {}, gaps {}", report.capture_time_drops, report.gaps));
            }
        } else {
            bad.extend(coverage_violations(&report));
        }
        if !bad.is_empty() {
            failed.push(format!("period {}, {outlier:?}: {}", scenario.period, bad.join("; ")));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// A stall before the status read leaves the pointer further on, so the
/// stamp and the delay grow together and the capture time does not move,
/// at any point in the stream. 1-3 ms stalls failed `commit_violations`
/// before the status stamp was used.
#[test]
fn a_stall_before_the_status_read_does_not_move_capture_time() {
    let mut failed = Vec::new();
    for scenario in [
        Scenario::new(100.0, Duration::from_secs(70)),
        Scenario::new(0.0, Duration::from_secs(70)).bluebox(),
        Scenario::new(0.0, Duration::from_secs(70)).small_periods(),
    ] {
        for stall_ms in [1, 3, 10, 20] {
            let report = simulate(
                scenario.with_step(Duration::from_secs(60), StepKind::StallBeforeStatus(Duration::from_millis(stall_ms))),
            );
            let bad: Vec<String> =
                [coverage_violations(&report), commit_violations(&report), capture_bound_violations(&report)]
                    .into_iter()
                    .flatten()
                    .collect();
            if !bad.is_empty() {
                failed.push(format!("period {}, {stall_ms} ms: {}", scenario.period, bad.join("; ")));
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// A status taken in XRUN has `delay` 0 and the last pointer update as its
/// stamp, which looks like a fresh block with no delay. `observe` refuses
/// it, so it is one counted loss and one gap, and the stream after it is
/// exact.
#[test]
fn a_status_taken_during_an_xrun_is_one_loss_not_a_late_block() {
    let mut failed = Vec::new();
    for scenario in [
        Scenario::new(0.0, Duration::from_secs(90)),
        Scenario::new(0.0, Duration::from_secs(90)).bluebox(),
    ] {
        let report = simulate(scenario.with_step(Duration::from_secs(60), StepKind::XrunStatus));
        let step = report.step.as_ref().unwrap();
        let mut bad = commit_violations(&report);
        if !step.detected() || report.capture_time_drops != 1 || report.gaps != 1 {
            bad.push(format!("not one loss: {step:?}, drops {}, gaps {}", report.capture_time_drops, report.gaps));
        }
        if !bad.is_empty() {
            failed.push(format!("period {}: {}", scenario.period, bad.join("; ")));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// snd-usb-audio holds frames between the wire and the pointer, so `delay`
/// exceeds `avail` by about 8 ms even when the ring is nearly full. With a
/// 5-period buffer and a 16 ms stall before the status the ring reaches 84%
/// full and `delay` passes buffer + period, which a `delay <= buffer + period`
/// check would have refused.
#[test]
fn driver_in_flight_delay_with_a_nearly_full_ring_is_accepted() {
    let scenario = Scenario::new(0.0, Duration::from_secs(70))
        .bluebox()
        .with_buffer_periods(5)
        .with_in_flight(Duration::from_millis(10))
        .with_step(Duration::from_secs(60), StepKind::StallBeforeStatus(Duration::from_millis(16)));
    assert_clean(scenario, &[coverage_violations, commit_violations, capture_bound_violations, map_violations]);
    let steady = Scenario::new(100.0, Duration::from_secs(600)).with_in_flight(Duration::from_millis(8));
    assert_clean(steady, &[coverage_violations, commit_violations, capture_bound_violations, map_violations]);
}

/// The shape audiod asks of a device: 5 ms periods in a 200 ms buffer. Every
/// stall, burst, drift and step case here must run against the real buffer,
/// not a larger one, so a refusal at 200 ms shows up as a failure.
#[test]
fn production_shape_stalls_bursts_and_drift_stay_clean() {
    let mut failed = Vec::new();
    let at = Duration::from_secs(60);
    let stalls = [
        StepKind::Stall(Duration::from_millis(10)),
        StepKind::Stall(Duration::from_millis(30)),
        StepKind::StallBeforeStatus(Duration::from_millis(10)),
        StepKind::StallBeforeStatus(Duration::from_millis(30)),
        StepKind::StallBeforeStatus(Duration::from_millis(100)),
        StepKind::DoubleStall(Duration::from_millis(10)),
        StepKind::Stalls(40, Duration::from_millis(3)),
        StepKind::JitterBurst { blocks: 50, max: Duration::from_millis(4) },
        StepKind::LatencyRise(Duration::from_millis(3)),
    ];
    for kind in stalls {
        let report = simulate(Scenario::new(100.0, Duration::from_secs(70)).production().with_step(at, kind));
        let bad: Vec<String> = [coverage_violations(&report), commit_violations(&report), capture_bound_violations(&report)]
            .into_iter()
            .flatten()
            .collect();
        if !bad.is_empty() {
            failed.push(format!("{kind:?}: {}", bad.join("; ")));
        }
    }
    for ppm in DRIFTS {
        let report = simulate(Scenario::new(ppm, Duration::from_secs(300)).production());
        let bad: Vec<String> = [coverage_violations(&report), commit_violations(&report), map_violations(&report)]
            .into_iter()
            .flatten()
            .collect();
        if !bad.is_empty() {
            failed.push(format!("drift {ppm:+} ppm: {}", bad.join("; ")));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[test]
fn production_shape_step_negatives_hold() {
    for kind in [StepKind::DroppedBlocks(1), StepKind::SilentForward(STEP), StepKind::Backward(STEP)] {
        assert_step_detected_shaped(kind, Scenario::production, Duration::from_secs(30));
    }
}

/// A driver that interpolates its pointer inside a period reports it ahead of
/// the truth, so blocks are stamped early (the other cases only round down).
/// Within 1 ms the store takes the spread as it does any jitter: no gap, no
/// rejection, the model sits about 1 ms early (commit error 1.0 ms against
/// the 2 ms bound; the early check is 5 ms, so 4 ms of margin).
#[test]
fn a_pointer_leading_by_a_millisecond_is_absorbed() {
    for scenario in [
        Scenario::new(100.0, Duration::from_secs(600)),
        Scenario::new(-100.0, Duration::from_secs(300)).bluebox(),
        Scenario::new(0.0, Duration::from_secs(300)).production(),
        Scenario::new(0.0, Duration::from_secs(120)).small_periods(),
    ] {
        assert_clean(
            scenario.with_pointer_lead(Duration::from_millis(1)),
            &[coverage_violations, capture_bound_violations, commit_violations, map_violations],
        );
    }
}

/// The edge of that margin: a 6 ms lead spreads blocks past the store's 5 ms
/// early check and splits coverage (observed on 1024-frame periods: about 155
/// gaps in 600 s). A real lead near this would need the pointer corrected, not
/// the bound raised.
#[test]
fn a_pointer_leading_past_the_early_check_splits_coverage() {
    let report = simulate(Scenario::new(0.0, Duration::from_secs(600)).with_pointer_lead(Duration::from_millis(6)));
    assert!(report.gaps > 0 && report.backward_rejections > 0, "{report:#?}");
}
