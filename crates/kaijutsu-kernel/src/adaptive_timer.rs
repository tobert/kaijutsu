//! One adaptive follow-up per owner. The scheduler supplies monotonic times and
//! carries the ticket from `deadline` through `poll` to `acknowledge`. Keep the
//! same timer across rotations and call `restart` to invalidate old callbacks.
//! Tickets are local to this timer; check the context epoch before routing one.
//!
//! Busy contexts retain one wake, not a result payload. The caller records
//! results through durable notices independently of wake admission and polls
//! `pending` on the idle edge. This policy neither reads nor emits tool output.

use std::time::Duration;
use tokio::time::Instant;

const MINUTES: [u64; 5] = [1, 1, 4, 4, 40];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ticket(u64);

/// `Useful` names a monotonically increasing revision of the evidence itself.
/// Re-reading a result, logging a check or updating a counter is not progress.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Evidence {
    Bookkeeping,
    #[cfg_attr(not(test), expect(dead_code, reason = "no caller reports new evidence yet"))]
    Useful(u64),
}

#[derive(Clone, Copy, Debug)]
enum Phase {
    Waiting(Instant),
    Pending,
    InFlight,
    Inert,
}

#[derive(Debug)]
pub(crate) struct AdaptiveTimer {
    generation: Ticket,
    phase: Phase,
    quiet: usize,
    latest: Option<u64>,
}

impl AdaptiveTimer {
    pub(crate) fn new(now: Instant) -> Self {
        let mut timer = Self { generation: Ticket(0), phase: Phase::Inert, quiet: 0, latest: None };
        timer.arm(now);
        timer
    }

    fn arm(&mut self, now: Instant) {
        self.stop();
        self.phase = match MINUTES.get(self.quiet) {
            Some(&minutes) => Phase::Waiting(now + Duration::from_secs(minutes * 60)),
            None => Phase::Inert,
        };
    }

    pub(crate) fn deadline(&self) -> Option<(Instant, Ticket)> {
        match self.phase {
            Phase::Waiting(at) => Some((at, self.generation)),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn pending(&self) -> Option<Ticket> {
        matches!(self.phase, Phase::Pending).then_some(self.generation)
    }

    /// True claims one check. A busy poll removes the overdue deadline so
    /// the scheduler can wait for idle instead of spinning on an expired sleep.
    #[must_use]
    pub(crate) fn poll(&mut self, now: Instant, ticket: Ticket, busy: bool) -> bool {
        if ticket != self.generation { return false; }
        match self.phase {
            Phase::Waiting(at) if now >= at => {}
            Phase::Pending => {}
            _ => return false,
        }
        self.phase = if busy { Phase::Pending } else { Phase::InFlight };
        !busy
    }

    /// Only the claimed check can advance the schedule. Anchor the next wait
    /// at acknowledgment, never at the old deadline, even after a long stall.
    pub(crate) fn acknowledge(&mut self, now: Instant, ticket: Ticket, evidence: Evidence) -> bool {
        if ticket != self.generation || !matches!(self.phase, Phase::InFlight) { return false; }
        match evidence {
            Evidence::Useful(revision) if self.latest.is_none_or(|seen| revision > seen) => {
                self.latest = Some(revision);
                self.quiet = 0;
            }
            _ => self.quiet += 1,
        }
        self.arm(now);
        true
    }

    pub(crate) fn stop(&mut self) {
        self.generation = Ticket(self.generation.0.checked_add(1).expect("timer generation exhausted"));
        self.phase = Phase::Inert;
    }

    #[cfg(test)]
    /// Start a new observation epoch, including a fresh evidence watermark.
    pub(crate) fn restart(&mut self, now: Instant) {
        self.quiet = 0;
        self.latest = None;
        self.arm(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::advance;

    const MINUTE: Duration = Duration::from_secs(60);

    async fn claim(timer: &mut AdaptiveTimer, minutes: u32) -> Ticket {
        let (at, ticket) = timer.deadline().expect("armed");
        assert_eq!(at, Instant::now() + MINUTE * minutes);
        assert!(!timer.poll(Instant::now(), ticket, false));
        advance(MINUTE * minutes).await;
        assert!(timer.poll(Instant::now(), ticket, false));
        assert!(timer.deadline().is_none());
        ticket
    }

    #[tokio::test(start_paused = true)]
    async fn five_quiet_checks_then_inert() {
        let mut timer = AdaptiveTimer::new(Instant::now());
        for minutes in [1, 1, 4, 4, 40] {
            let ticket = claim(&mut timer, minutes).await;
            assert!(timer.acknowledge(Instant::now(), ticket, Evidence::Bookkeeping));
            assert!(!timer.acknowledge(Instant::now(), ticket, Evidence::Useful(1)));
        }
        advance(MINUTE * 100).await;
        assert!(timer.deadline().is_none());
        assert!(timer.pending().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn only_new_useful_evidence_resets_the_delays() {
        let mut timer = AdaptiveTimer::new(Instant::now());
        for (minutes, evidence) in [
            (1, Evidence::Bookkeeping), (1, Evidence::Bookkeeping),
            (4, Evidence::Useful(8)), (1, Evidence::Useful(8)),
            (1, Evidence::Useful(7)), (4, Evidence::Bookkeeping),
            (4, Evidence::Bookkeeping), (40, Evidence::Useful(9)),
        ] {
            let ticket = claim(&mut timer, minutes).await;
            assert!(timer.acknowledge(Instant::now(), ticket, evidence));
        }
        assert_eq!(timer.deadline().unwrap().0, Instant::now() + MINUTE);
    }

    #[tokio::test(start_paused = true)]
    async fn late_wake_and_delayed_ack_do_not_replay_missed_checks() {
        let mut timer = AdaptiveTimer::new(Instant::now());
        let (_, ticket) = timer.deadline().unwrap();
        advance(MINUTE * 60).await;
        assert!(timer.poll(Instant::now(), ticket, false));
        advance(MINUTE * 60).await;
        assert!(timer.deadline().is_none());
        assert!(!timer.poll(Instant::now(), ticket, false));
        assert!(timer.acknowledge(Instant::now(), ticket, Evidence::Bookkeeping));
        assert_eq!(timer.deadline().unwrap().0, Instant::now() + MINUTE);
    }

    #[tokio::test(start_paused = true)]
    async fn busy_coalesces_one_wake_until_idle() {
        let mut timer = AdaptiveTimer::new(Instant::now());
        let (_, ticket) = timer.deadline().unwrap();
        for _ in 0..3 {
            advance(MINUTE * 10).await;
            assert!(!timer.poll(Instant::now(), ticket, true));
            assert_eq!(timer.pending(), Some(ticket));
            assert!(timer.deadline().is_none());
        }
        assert!(!timer.acknowledge(Instant::now(), ticket, Evidence::Bookkeeping));
        assert!(timer.poll(Instant::now(), ticket, false));
        assert!(timer.pending().is_none());
        assert!(!timer.poll(Instant::now(), ticket, false));
        assert!(timer.acknowledge(Instant::now(), ticket, Evidence::Useful(3)));
    }

    #[tokio::test(start_paused = true)]
    async fn stop_and_rotation_reject_old_callbacks_and_results() {
        let mut timer = AdaptiveTimer::new(Instant::now());
        let (_, old) = timer.deadline().unwrap();
        advance(MINUTE).await;
        assert!(!timer.poll(Instant::now(), old, true));
        timer.stop();
        assert!(timer.pending().is_none());
        assert!(!timer.poll(Instant::now(), old, false));
        timer.restart(Instant::now());
        let first = claim(&mut timer, 1).await;
        timer.restart(Instant::now());
        let (_, next) = timer.deadline().unwrap();
        advance(MINUTE).await;
        assert!(!timer.poll(Instant::now(), old, false));
        assert!(timer.poll(Instant::now(), next, false));
        assert!(!timer.acknowledge(Instant::now(), first, Evidence::Useful(99)));
        timer.stop();
        assert!(!timer.acknowledge(Instant::now(), next, Evidence::Useful(100)));
        assert!(timer.deadline().is_none());
    }
}
