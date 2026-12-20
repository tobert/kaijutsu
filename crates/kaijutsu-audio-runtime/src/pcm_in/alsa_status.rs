//! One ALSA status read, turned into the capture time of one frame.
//!
//! The kernel stamps `htstamp` and updates the hardware pointer under one
//! lock inside the status ioctl, so a single `snd_pcm_status` gives a
//! consistent pair: `htstamp` is when the pointer was read and `delay` is how
//! many frames lie between the capture instant and the application pointer.
//! The frame at the application pointer was therefore captured at
//! `htstamp - delay / rate`, whenever userspace got to run. A status read
//! that is late only makes `delay` larger, so the answer does not move. No
//! trigger time or receipt time is rebuilt, which is what cpal's mapping had
//! to do and why a late first receipt split coverage there.
//!
//! `observe` is pure: it takes the values from one status call and the
//! stream's fixed parameters, so it is tested without a device.

use std::time::{Duration, Instant};

use alsa::pcm::{Frames, State};

/// How far past the caller's `now` an `htstamp` may sit. The reader takes
/// `now` right after the status, so a stamp ahead of it by more than the
/// clock read's own cost (microseconds) is not from this clock; 1 ms is
/// slack for coarse clocks.
pub(crate) const MAX_FUTURE_STAMP_NS: u64 = 1_000_000;
/// How far behind `now` an `htstamp` may sit: the gap between the status
/// ioctl and the clock read. On an RT reader that is microseconds, unless
/// the thread is preempted in between; the harness stalls it for 30 ms, and
/// the store holds a late block for 50 ms, so 50 ms is the most a gap can
/// be without the store already calling it a stall. The bound catches a PCM
/// that claims MONOTONIC but stamps MONOTONIC_RAW (or wall time) once the
/// two differ by more than this: they differ by the slew accumulated since
/// boot, e.g. 20 ppm for 40 minutes. Below that offset the two clocks agree
/// to within what the store tolerates anyway (T = 5 ms early or late).
pub(crate) const MAX_STAMP_BEHIND_NS: u64 = 50_000_000;
/// The most `delay - avail` a status may carry: frames the driver holds
/// between the wire and the pointer. snd-usb-audio can hold about 8 URBs, 8
/// ms of full-speed audio; 20 ms is 2.5 times that. It is a time, not a
/// number of periods, so it does not shrink with a small period.
pub(crate) const MAX_IN_FLIGHT_NS: u64 = 20_000_000;

/// An absolute CLOCK_MONOTONIC reading in nanoseconds: what the kernel stamps
/// and what `clock_gettime` returns, never a time since the capture's origin.
/// Passing an origin-relative time where this is expected would make every
/// stamp look ahead of `now`, so the only ways in are a `timespec` and the
/// clock itself (tests may build one from a number).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct MonotonicNs(u64);

impl MonotonicNs {
    /// The clock's zero: what a missing or negative stamp reads as, so
    /// `observe` refuses it as "no timestamp".
    pub(crate) const ZERO: Self = Self(0);

    /// A `timespec` from the kernel or `clock_gettime`; `None` if negative
    /// or out of range.
    pub(crate) fn from_timespec(ts: libc::timespec) -> Option<Self> {
        let nsec = u64::try_from(ts.tv_nsec).ok().filter(|nsec| *nsec < 1_000_000_000)?;
        u64::try_from(ts.tv_sec).ok()?.checked_mul(1_000_000_000)?.checked_add(nsec).map(Self)
    }

    /// This time `ns` nanoseconds later; saturates.
    pub(crate) fn plus_ns(self, ns: u64) -> Self {
        Self(self.0.saturating_add(ns))
    }

    /// CLOCK_MONOTONIC now. Like `Instant::now()` this is served from the
    /// vDSO: no allocation or syscall.
    #[allow(clippy::useless_conversion)] // `time_t` is 32-bit on some targets
    pub(crate) fn now() -> Option<Self> {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // Safety: `ts` is a valid out-pointer for the call.
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
            return None;
        }
        Self::from_timespec(ts)
    }

    pub(crate) fn as_nanos(self) -> u64 {
        self.0
    }

    #[cfg(test)]
    pub(crate) fn from_nanos(ns: u64) -> Self {
        Self(ns)
    }
}

/// One instant read both ways: where CLOCK_MONOTONIC stood when `Instant`
/// read `instant`. `Instant` is CLOCK_MONOTONIC on Linux, so this fixes a
/// constant offset and no rate.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Origin {
    instant: Instant,
    mono: MonotonicNs,
}

impl Origin {
    pub(crate) fn new(instant: Instant, mono: MonotonicNs) -> Self {
        Self { instant, mono }
    }

    /// The `Instant` at which the clock read `at`.
    pub(crate) fn instant_at(&self, at: MonotonicNs) -> Option<Instant> {
        if at >= self.mono {
            self.instant.checked_add(Duration::from_nanos(at.0 - self.mono.0))
        } else {
            self.instant.checked_sub(Duration::from_nanos(self.mono.0 - at.0))
        }
    }
}

impl Origin {
    /// Kernel-epoch nanoseconds of the clock reading `at`, given the epoch
    /// reading taken with this origin; saturates at zero.
    pub(crate) fn epoch_ns(&self, at: MonotonicNs, epoch_origin_ns: u64) -> u64 {
        if at >= self.mono {
            epoch_origin_ns.saturating_add(at.0 - self.mono.0)
        } else {
            epoch_origin_ns.saturating_sub(self.mono.0 - at.0)
        }
    }
}

/// The kernel's `snd_pcm_state_t` as a `State`, or `None` for a value this
/// build does not know. alsa-rs panics on such a value; the RT reader must
/// not, so it reads the integer and maps it here.
pub(crate) fn state_from_raw(raw: i32) -> Option<State> {
    Some(match raw {
        0 => State::Open,
        1 => State::Setup,
        2 => State::Prepared,
        3 => State::Running,
        4 => State::XRun,
        5 => State::Draining,
        6 => State::Paused,
        7 => State::Suspended,
        8 => State::Disconnected,
        _ => return None,
    })
}

/// Remembers the trigger stamp of the stream we started. The first stamp it
/// sees is taken as ours; a later one that differs means the stream restarted
/// without us, reported once and then taken as the new expectation, so a
/// caller cannot forget to update it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TriggerWatch(Option<MonotonicNs>);

impl TriggerWatch {
    pub(crate) fn new() -> Self {
        Self(None)
    }

    #[cfg(test)]
    pub(crate) fn expecting(trigger: MonotonicNs) -> Self {
        Self(Some(trigger))
    }

    fn changed(&mut self, trigger: MonotonicNs) -> bool {
        let changed = self.0.is_some_and(|expected| expected != trigger);
        self.0 = Some(trigger);
        changed
    }
}

/// The fields of one `snd_pcm_status` that `observe` reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StatusSnapshot {
    pub state: State,
    /// When the pointer was read, on the PCM's timestamp clock.
    pub htstamp: MonotonicNs,
    /// When the stream last started or stopped, same clock.
    pub trigger: MonotonicNs,
    /// Frames ready to read.
    pub avail: Frames,
    /// Frames between capture and the application pointer.
    pub delay: Frames,
}

/// Stream parameters and the caller's clock reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Timebase {
    pub rate: u32,
    /// Hardware buffer in frames, as read back after setup.
    pub buffer: Frames,
    /// CLOCK_MONOTONIC read right after the status.
    pub now: MonotonicNs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Observation {
    /// When the frame at the application pointer was captured, on the PCM's
    /// timestamp clock (MONOTONIC).
    pub capture: MonotonicNs,
    /// The trigger stamp moved without our asking: the stream restarted, so
    /// frames were lost. The capture time is still valid; the caller counts
    /// the loss and resyncs, as for an xrun.
    pub trigger_changed: bool,
}

/// Why a status gives no capture time. Each of these is a stamp or a stream
/// the reader must not trust.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ObserveError {
    /// `htstamp` is zero: the driver or plug layer gives no timestamps.
    NoTimestamp,
    /// `delay` is below `avail`, or negative: not a possible pointer pair.
    DelayBelowAvail { delay: Frames, avail: Frames },
    /// The stream is in XRUN: `delay` reads 0 and `htstamp` is the last
    /// pointer update, so no capture time can be taken. The reader recovers
    /// the stream in place.
    Xrun,
    /// The stream is in some state other than Running or XRun.
    NotRunning { state: State },
    /// `htstamp` is ahead of `now` by more than `MAX_FUTURE_STAMP_NS`.
    /// One such block is a glitch: the reader drops it and counts one loss
    /// and one gap. A run of them (the policy is the reader's) means the PCM
    /// stamps on another clock and the stream must stop with an error.
    StampAheadOfNow { ahead_ns: u64 },
    /// `htstamp` is behind `now` by more than `MAX_STAMP_BEHIND_NS`. Same
    /// contract as `StampAheadOfNow`: drop one, stop on a run.
    StampBehindNow { behind_ns: u64 },
    /// `avail` is beyond the hardware buffer.
    AvailBeyondBuffer { avail: Frames, buffer: Frames },
    /// `delay - avail` (the driver's in-flight frames) is beyond bound.
    InFlightBeyondBound { in_flight: Frames, limit: Frames },
    /// The rate is zero, or the capture time falls before the clock's zero.
    Unrepresentable,
}

pub(crate) fn observe(
    snapshot: StatusSnapshot,
    timebase: Timebase,
    trigger: &mut TriggerWatch,
) -> Result<Observation, ObserveError> {
    // Only a Running stream has a pointer and a stamp that belong together.
    // In XRUN `delay` is 0 and `htstamp` the last pointer update, which
    // would pass every check below as a late block.
    match snapshot.state {
        State::Running => {}
        State::XRun => return Err(ObserveError::Xrun),
        state => return Err(ObserveError::NotRunning { state }),
    }
    let (htstamp_ns, now_ns) = (snapshot.htstamp.0, timebase.now.0);
    if htstamp_ns == 0 {
        return Err(ObserveError::NoTimestamp);
    }
    if htstamp_ns > now_ns {
        let ahead_ns = htstamp_ns - now_ns;
        if ahead_ns > MAX_FUTURE_STAMP_NS {
            return Err(ObserveError::StampAheadOfNow { ahead_ns });
        }
    } else {
        let behind_ns = now_ns - htstamp_ns;
        if behind_ns > MAX_STAMP_BEHIND_NS {
            return Err(ObserveError::StampBehindNow { behind_ns });
        }
    }
    let StatusSnapshot { avail, delay, .. } = snapshot;
    if delay < avail || delay < 0 {
        return Err(ObserveError::DelayBelowAvail { delay, avail });
    }
    if avail > timebase.buffer {
        return Err(ObserveError::AvailBeyondBuffer { avail, buffer: timebase.buffer });
    }
    if timebase.rate == 0 {
        return Err(ObserveError::Unrepresentable);
    }
    let limit = (u128::from(timebase.rate) * u128::from(MAX_IN_FLIGHT_NS) / 1_000_000_000) as Frames;
    let in_flight = delay - avail;
    if in_flight > limit {
        return Err(ObserveError::InFlightBeyondBound { in_flight, limit });
    }
    let delay_ns = delay as u128 * 1_000_000_000 / u128::from(timebase.rate);
    let capture = u64::try_from(delay_ns)
        .ok()
        .and_then(|delay_ns| htstamp_ns.checked_sub(delay_ns))
        .ok_or(ObserveError::Unrepresentable)?;
    // Only a status that passed every check moves the expectation.
    let trigger_changed = trigger.changed(snapshot.trigger);
    Ok(Observation { capture: MonotonicNs(capture), trigger_changed })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const NOW: u64 = 5_000_000_000;

    fn ns(ns: u64) -> MonotonicNs {
        MonotonicNs::from_nanos(ns)
    }

    fn snapshot(htstamp_ns: u64, avail: Frames, delay: Frames) -> StatusSnapshot {
        StatusSnapshot { state: State::Running, htstamp: ns(htstamp_ns), trigger: ns(1_000), avail, delay }
    }

    fn base(now_ns: u64) -> Timebase {
        Timebase { rate: RATE, buffer: 9_600, now: ns(now_ns) }
    }

    /// `observe` against a stream whose trigger stamp is 1000 ns.
    fn observe(
        snapshot: StatusSnapshot,
        timebase: Timebase,
    ) -> Result<Observation, ObserveError> {
        super::observe(snapshot, timebase, &mut TriggerWatch::expecting(ns(1_000)))
    }

    #[test]
    fn capture_is_the_status_stamp_less_the_delay() {
        // 480 frames at 48 kHz is exactly 10 ms.
        let seen = observe(snapshot(NOW - 2_000_000, 240, 480), base(NOW)).unwrap();
        assert_eq!(seen.capture, ns(NOW - 12_000_000));
        assert!(!seen.trigger_changed);
    }

    #[test]
    fn a_late_status_gives_the_same_capture_time() {
        // The same frame, read 1 ms and 20 ms later: the stamp and the delay
        // both grow by the lateness, so the capture time cannot move.
        let on_time = observe(snapshot(NOW, 240, 240), base(NOW)).unwrap();
        for late_ms in [1u64, 20] {
            let late_ns = late_ms * 1_000_000;
            let late_frames = (late_ms * 48) as Frames;
            let later = observe(
                snapshot(NOW + late_ns, 240 + late_frames, 240 + late_frames),
                base(NOW + late_ns),
            )
            .unwrap();
            assert_eq!(later.capture, on_time.capture, "{late_ms} ms late");
        }
    }

    #[test]
    fn a_stamp_ahead_of_now_is_refused_past_one_millisecond() {
        // Within 1 ms ahead is a stamp taken just before `now` was read.
        assert!(observe(snapshot(NOW + 1_000_000, 0, 0), base(NOW)).is_ok());
        assert_eq!(
            observe(snapshot(NOW + 1_000_001, 0, 0), base(NOW)),
            Err(ObserveError::StampAheadOfNow { ahead_ns: 1_000_001 })
        );
    }

    #[test]
    fn a_stamp_far_behind_now_is_refused() {
        // A stamp on MONOTONIC_RAW sits at a constant offset behind
        // MONOTONIC; `now` is read right after the status, so a stamp this
        // far behind is not one status-to-clock gap.
        let edge = NOW - MAX_STAMP_BEHIND_NS;
        assert!(observe(snapshot(edge, 0, 0), base(NOW)).is_ok());
        assert_eq!(
            observe(snapshot(edge - 1, 0, 0), base(NOW)),
            Err(ObserveError::StampBehindNow { behind_ns: MAX_STAMP_BEHIND_NS + 1 })
        );
        assert!(matches!(
            observe(snapshot(NOW - 400_000_000, 0, 0), base(NOW)),
            Err(ObserveError::StampBehindNow { .. })
        ));
    }

    #[test]
    fn an_xrun_status_is_refused_not_accepted_as_late() {
        // In XRUN the kernel reports delay 0 and the last pointer update as
        // htstamp: a fresh-looking stamp with no delay, so a wrong capture
        // time that looks like a late block.
        let mut status = snapshot(NOW - 3_000_000, 0, 0);
        status.state = State::XRun;
        assert_eq!(observe(status, base(NOW)), Err(ObserveError::Xrun));
    }

    #[test]
    fn any_other_state_than_running_is_refused() {
        for state in [State::Open, State::Setup, State::Prepared, State::Draining, State::Paused, State::Suspended, State::Disconnected] {
            let mut status = snapshot(NOW - 1_000_000, 240, 240);
            status.state = state;
            assert_eq!(observe(status, base(NOW)), Err(ObserveError::NotRunning { state }));
        }
    }

    #[test]
    fn a_zero_stamp_is_no_timestamp() {
        assert_eq!(observe(snapshot(0, 240, 240), base(NOW)), Err(ObserveError::NoTimestamp));
    }

    #[test]
    fn a_bogus_delay_is_refused() {
        let at = NOW - 1_000_000;
        assert_eq!(
            observe(snapshot(at, 240, 239), base(NOW)),
            Err(ObserveError::DelayBelowAvail { delay: 239, avail: 240 })
        );
        assert_eq!(
            observe(snapshot(at, 0, -1), base(NOW)),
            Err(ObserveError::DelayBelowAvail { delay: -1, avail: 0 })
        );
        // The ring is the buffer: more available than that is an overrun.
        assert!(observe(snapshot(at, 9_600, 9_600), base(NOW)).is_ok());
        assert_eq!(
            observe(snapshot(at, 9_601, 9_601), base(NOW)),
            Err(ObserveError::AvailBeyondBuffer { avail: 9_601, buffer: 9_600 })
        );
        // The driver's in-flight frames are bounded in time: 20 ms is 960.
        assert!(observe(snapshot(at, 240, 240 + 960), base(NOW)).is_ok());
        assert_eq!(
            observe(snapshot(at, 240, 240 + 961), base(NOW)),
            Err(ObserveError::InFlightBeyondBound { in_flight: 961, limit: 960 })
        );
    }

    #[test]
    fn a_full_ring_with_the_usb_driver_in_flight_delay_passes() {
        // snd-usb-audio can hold about 8 URBs (384 frames at 48 kHz) between
        // the wire and the pointer. A reader that fell behind with the ring
        // nearly full reports avail at the buffer and delay above it.
        let seen = observe(snapshot(NOW - 1_000_000, 9_600, 9_600 + 384), base(NOW)).unwrap();
        assert_eq!(seen.capture, ns(NOW - 1_000_000 - 208_000_000));
    }

    #[test]
    fn an_unexpected_trigger_change_is_reported_once() {
        let mut moved = snapshot(NOW, 240, 240);
        moved.trigger = ns(2_000);
        let mut watch = TriggerWatch::expecting(ns(1_000));
        let seen = super::observe(moved, base(NOW), &mut watch).unwrap();
        assert!(seen.trigger_changed);
        assert_eq!(seen.capture, ns(NOW - 5_000_000));
        // The watch took the new stamp: the next block is not a change, and
        // the caller has nothing to remember.
        let again = super::observe(moved, base(NOW), &mut watch).unwrap();
        assert!(!again.trigger_changed);
        // Before the first status there is nothing to compare with.
        let first = super::observe(moved, base(NOW), &mut TriggerWatch::new()).unwrap();
        assert!(!first.trigger_changed);
    }

    #[test]
    fn a_refused_status_does_not_move_the_expectation() {
        let mut moved = snapshot(NOW + 5_000_000, 240, 240);
        moved.trigger = ns(2_000);
        let mut watch = TriggerWatch::expecting(ns(1_000));
        assert!(super::observe(moved, base(NOW), &mut watch).is_err());
        moved.htstamp = ns(NOW);
        assert!(super::observe(moved, base(NOW), &mut watch).unwrap().trigger_changed);
    }

    #[test]
    fn the_kernel_states_map_and_unknown_values_do_not() {
        let known = [State::Open, State::Setup, State::Prepared, State::Running, State::XRun, State::Draining, State::Paused, State::Suspended, State::Disconnected];
        for (raw, state) in known.into_iter().enumerate() {
            assert_eq!(state_from_raw(raw as i32), Some(state), "{raw}");
        }
        for raw in [-1, 9, 10, 1024, i32::MAX] {
            assert_eq!(state_from_raw(raw), None, "{raw}");
        }
    }

    #[test]
    fn a_timespec_is_absolute_monotonic_time_or_nothing() {
        let ts = |tv_sec, tv_nsec| libc::timespec { tv_sec, tv_nsec };
        assert_eq!(MonotonicNs::from_timespec(ts(5, 250)), Some(ns(5_000_000_250)));
        assert_eq!(MonotonicNs::from_timespec(ts(-1, 0)), None);
        assert_eq!(MonotonicNs::from_timespec(ts(1, -1)), None);
        assert_eq!(MonotonicNs::from_timespec(ts(1, 1_000_000_000)), None);
        let now = MonotonicNs::now().unwrap();
        assert!(now.as_nanos() > 0 && MonotonicNs::now().unwrap() >= now);
    }

    #[test]
    fn an_origin_maps_monotonic_time_onto_instants_both_ways() {
        let instant = Instant::now();
        let origin = Origin::new(instant, ns(10_000_000_000));
        assert_eq!(origin.instant_at(ns(10_000_000_000)), Some(instant));
        assert_eq!(origin.instant_at(ns(10_002_000_000)), Some(instant + Duration::from_millis(2)));
        assert_eq!(origin.instant_at(ns(9_998_000_000)), instant.checked_sub(Duration::from_millis(2)));
    }

    #[test]
    fn a_zero_rate_or_a_capture_before_zero_is_unrepresentable() {
        assert_eq!(
            observe(snapshot(NOW, 0, 0), Timebase { rate: 0, ..base(NOW) }),
            Err(ObserveError::Unrepresentable)
        );
        assert_eq!(observe(snapshot(1_000, 480, 480), base(2_000)), Err(ObserveError::Unrepresentable));
    }
}
