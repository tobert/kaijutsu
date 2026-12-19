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
//!
//! Wired in by the capture reader; until then only tests call it.
#![allow(dead_code)]

use alsa::pcm::{Frames, State};

use super::MAX_CAPTURE_DELAY;

/// How far past the caller's `now` an `htstamp` may sit before the stamp is
/// taken to be on another clock.
pub(crate) const MAX_FUTURE_STAMP_NS: u64 = 1_000_000;
/// The longest a status may report between capture and the application
/// pointer. Past this the driver is lying: the store would call it stale.
pub(crate) const MAX_DELAY_NS: u64 = 1_000_000_000;

/// The fields of one `snd_pcm_status` that `observe` reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StatusSnapshot {
    pub state: State,
    /// When the pointer was read, on the PCM's timestamp clock, in ns.
    pub htstamp_ns: u64,
    /// When the stream last started or stopped, same clock, in ns.
    pub trigger_ns: u64,
    /// Frames ready to read.
    pub avail: Frames,
    /// Frames between capture and the application pointer.
    pub delay: Frames,
}

/// Stream parameters and the caller's clock reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Timebase {
    pub rate: u32,
    /// Hardware buffer and period, in frames, as read back after setup.
    pub buffer: Frames,
    pub period: Frames,
    /// CLOCK_MONOTONIC now, in ns, read after the status.
    pub now_ns: u64,
    /// The trigger stamp of the stream we started, once known.
    pub expected_trigger_ns: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Observation {
    /// When the frame at the application pointer was captured, on the PCM's
    /// timestamp clock (MONOTONIC), in ns.
    pub capture_ns: u64,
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
    /// `htstamp` is ahead of `now`: the stamp is on another clock.
    WrongClock { ahead_ns: u64 },
    /// `htstamp` is older than `MAX_CAPTURE_DELAY`.
    Stale { age_ns: u64 },
    /// `delay` is below `avail`, or negative: not a possible pointer pair.
    DelayBelowAvail { delay: Frames, avail: Frames },
    /// `delay` is beyond the buffer plus a period.
    DelayBeyondBuffer { delay: Frames, limit: Frames },
    /// `delay` is longer than `MAX_DELAY_NS` at this rate.
    DelayTooLong { delay: Frames },
    /// The rate is zero, or the capture time falls before the clock's zero.
    Unrepresentable,
}

pub(crate) fn observe(snapshot: StatusSnapshot, timebase: Timebase) -> Result<Observation, ObserveError> {
    if snapshot.htstamp_ns == 0 {
        return Err(ObserveError::NoTimestamp);
    }
    if snapshot.htstamp_ns > timebase.now_ns {
        let ahead_ns = snapshot.htstamp_ns - timebase.now_ns;
        if ahead_ns > MAX_FUTURE_STAMP_NS {
            return Err(ObserveError::WrongClock { ahead_ns });
        }
    } else {
        let age_ns = timebase.now_ns - snapshot.htstamp_ns;
        if age_ns > MAX_CAPTURE_DELAY.as_nanos() as u64 {
            return Err(ObserveError::Stale { age_ns });
        }
    }
    let StatusSnapshot { avail, delay, .. } = snapshot;
    if delay < avail || delay < 0 {
        return Err(ObserveError::DelayBelowAvail { delay, avail });
    }
    let limit = timebase.buffer.saturating_add(timebase.period);
    if delay > limit {
        return Err(ObserveError::DelayBeyondBuffer { delay, limit });
    }
    if timebase.rate == 0 {
        return Err(ObserveError::Unrepresentable);
    }
    let delay_ns = delay as u128 * 1_000_000_000 / u128::from(timebase.rate);
    if delay_ns > u128::from(MAX_DELAY_NS) {
        return Err(ObserveError::DelayTooLong { delay });
    }
    let capture_ns = snapshot
        .htstamp_ns
        .checked_sub(delay_ns as u64)
        .ok_or(ObserveError::Unrepresentable)?;
    let trigger_changed = timebase
        .expected_trigger_ns
        .is_some_and(|expected| expected != snapshot.trigger_ns);
    Ok(Observation { capture_ns, trigger_changed })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const NOW: u64 = 5_000_000_000;

    fn snapshot(htstamp_ns: u64, avail: Frames, delay: Frames) -> StatusSnapshot {
        StatusSnapshot { state: State::Running, htstamp_ns, trigger_ns: 1_000, avail, delay }
    }

    fn base(now_ns: u64) -> Timebase {
        Timebase { rate: RATE, buffer: 9_600, period: 240, now_ns, expected_trigger_ns: Some(1_000) }
    }

    #[test]
    fn capture_is_the_status_stamp_less_the_delay() {
        // 480 frames at 48 kHz is exactly 10 ms.
        let seen = observe(snapshot(NOW - 2_000_000, 240, 480), base(NOW)).unwrap();
        assert_eq!(seen.capture_ns, NOW - 12_000_000);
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
            assert_eq!(later.capture_ns, on_time.capture_ns, "{late_ms} ms late");
        }
    }

    #[test]
    fn a_stamp_ahead_of_now_is_the_wrong_clock() {
        // Within 1 ms ahead is a stamp taken just before `now` was read.
        assert!(observe(snapshot(NOW + 1_000_000, 0, 0), base(NOW)).is_ok());
        assert_eq!(
            observe(snapshot(NOW + 1_000_001, 0, 0), base(NOW)),
            Err(ObserveError::WrongClock { ahead_ns: 1_000_001 })
        );
    }

    #[test]
    fn a_stamp_older_than_the_delay_bound_is_stale() {
        let stamp = NOW - MAX_CAPTURE_DELAY.as_nanos() as u64;
        assert!(observe(snapshot(stamp, 0, 0), base(NOW)).is_ok());
        assert_eq!(
            observe(snapshot(stamp - 1, 0, 0), base(NOW)),
            Err(ObserveError::Stale { age_ns: MAX_CAPTURE_DELAY.as_nanos() as u64 + 1 })
        );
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
        // buffer + period = 9840 is the most a status can honestly report.
        assert!(observe(snapshot(at, 240, 9_840), base(NOW)).is_ok());
        assert_eq!(
            observe(snapshot(at, 240, 9_841), base(NOW)),
            Err(ObserveError::DelayBeyondBuffer { delay: 9_841, limit: 9_840 })
        );
        // A buffer past 1 s makes the time bound bite before the buffer one.
        let huge = Timebase { buffer: 200_000, ..base(NOW) };
        assert!(observe(snapshot(at, 0, 48_000), huge).is_ok());
        assert_eq!(
            observe(snapshot(at, 0, 48_001), huge),
            Err(ObserveError::DelayTooLong { delay: 48_001 })
        );
    }

    #[test]
    fn an_unexpected_trigger_change_is_reported_apart() {
        let mut moved = snapshot(NOW, 240, 240);
        moved.trigger_ns = 2_000;
        let seen = observe(moved, base(NOW)).unwrap();
        assert!(seen.trigger_changed);
        assert_eq!(seen.capture_ns, NOW - 5_000_000);
        // Before the first status there is nothing to compare with.
        let first = observe(moved, Timebase { expected_trigger_ns: None, ..base(NOW) }).unwrap();
        assert!(!first.trigger_changed);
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
