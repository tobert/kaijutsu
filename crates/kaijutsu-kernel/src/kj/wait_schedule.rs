//! Cheap reconciliation deadlines for one scoped wait. Notifications still
//! wake the reader immediately. No timer task survives the operation.
use tokio::time::Instant;
use crate::adaptive_timer::{AdaptiveTimer, Evidence};

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn irrelevant_notifications_neither_reset_nor_spend_checks() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut schedule = Schedule::new(start, at(3600), true);
        for s in [0, 2, 17, 59] {
            assert_eq!(schedule.next(at(s)), Some(at(60)));
        }
        for (due, next) in [(60, 120), (120, 360), (360, 600), (600, 3000)] {
            assert_eq!(schedule.next(at(due)), Some(at(next)));
        }
        assert_eq!(schedule.next(at(3000)), None);
        assert_eq!(schedule.next(at(3001)), None);
    }

    #[test]
    fn earlier_deadline_wins_and_delayed_checks_do_not_catch_up() {
        let now = Instant::now();
        let end = now + Duration::from_secs(200);
        let mut schedule = Schedule::new(now, end, true);
        assert_eq!(schedule.next(now + Duration::from_secs(150)), Some(end));
        assert_eq!(schedule.next(end), None);
        assert_eq!(Schedule::new(now, end, false).next(now), Some(end));
    }
}

pub(super) struct Schedule {
    end: Instant,
    adaptive: Option<AdaptiveTimer>,
}

impl Schedule {
    pub(super) fn new(now: Instant, end: Instant, adaptive: bool) -> Self {
        Self { end, adaptive: adaptive.then(|| AdaptiveTimer::new(now)) }
    }

    /// Call after rereading the authorized source. A useful edge completes
    /// this operation instead; only a new explicit wait starts another burst.
    pub(super) fn next(&mut self, now: Instant) -> Option<Instant> {
        if now >= self.end { return None; }
        let Some(timer) = self.adaptive.as_mut() else { return Some(self.end) };
        let (due, ticket) = timer.deadline()?;
        if now >= due && timer.poll(now, ticket, false) {
            timer.acknowledge(now, ticket, Evidence::Bookkeeping);
        }
        timer.deadline().map(|(next, _)| next.min(self.end))
    }
}
