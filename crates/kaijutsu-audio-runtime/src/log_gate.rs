//! Bounded logging for failure paths that can fire thousands of times a
//! second. Device callbacks only count ([`ErrorTally`]); the owning thread
//! decides when to speak ([`RateGate`]).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Interval between repeat lines for a failure that keeps happening.
pub(crate) const REPEAT_INTERVAL: Duration = Duration::from_secs(5);

/// Counts events and keeps the first one, for use from a device callback.
/// `record` never blocks, allocates or formats: the event is moved into the
/// slot only when the slot lock is free and the slot is empty.
pub(crate) struct ErrorTally<E> {
    count: AtomicU64,
    first: Mutex<Option<E>>,
}

impl<E> ErrorTally<E> {
    pub(crate) fn new() -> Self {
        Self { count: AtomicU64::new(0), first: Mutex::new(None) }
    }

    pub(crate) fn record(&self, event: E) {
        // Slot before count: an owner that sees the count also sees the slot.
        if let Ok(mut first) = self.first.try_lock()
            && first.is_none()
        {
            *first = Some(event);
        }
        self.count.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn count(&self) -> u64 {
        self.count.load(Ordering::Acquire)
    }

    /// The first event recorded since the last take; owner side only.
    pub(crate) fn take_first(&self) -> Option<E> {
        self.first.lock().ok()?.take()
    }
}

/// Lets the first event through, then at most one line per `interval`,
/// carrying how many events were held back since the last line.
pub(crate) struct RateGate {
    interval: Duration,
    last: Option<Instant>,
    suppressed: u64,
}

impl RateGate {
    pub(crate) fn new(interval: Duration) -> Self {
        Self { interval, last: None, suppressed: 0 }
    }

    /// `n` new events at `now`. `Some(held_back)` means log now.
    pub(crate) fn hit_n(&mut self, now: Instant, n: u64) -> Option<u64> {
        if n == 0 {
            return None;
        }
        let due = self.last.is_none_or(|last| now.saturating_duration_since(last) >= self.interval);
        if !due {
            self.suppressed += n;
            return None;
        }
        self.last = Some(now);
        Some(std::mem::take(&mut self.suppressed) + n - 1)
    }

    pub(crate) fn hit(&mut self, now: Instant) -> Option<u64> {
        self.hit_n(now, 1)
    }

    /// Events held back and not yet reported; for a final line at exit.
    pub(crate) fn take_suppressed(&mut self) -> u64 {
        std::mem::take(&mut self.suppressed)
    }
}

/// Owner-side reporter for an [`ErrorTally`] fed by a device's error
/// callback: one ERROR line with the first error's text, then at most one
/// WARN count line per interval while errors keep arriving, and a final
/// count from [`Self::finish`].
pub(crate) struct TallyReporter<E> {
    what: &'static str,
    tally: std::sync::Arc<ErrorTally<E>>,
    gate: RateGate,
    seen: u64,
    first: Option<String>,
}

impl<E: std::fmt::Display> TallyReporter<E> {
    pub(crate) fn new(what: &'static str, tally: std::sync::Arc<ErrorTally<E>>) -> Self {
        Self { what, tally, gate: RateGate::new(REPEAT_INTERVAL), seen: 0, first: None }
    }

    /// Sees errors the callback counted since the last poll.
    pub(crate) fn poll(&mut self, now: Instant) {
        let count = self.tally.count();
        let new = count.saturating_sub(self.seen);
        self.seen = count;
        if self.gate.hit_n(now, new).is_none() {
            return;
        }
        match &self.first {
            None => {
                let first = self.tally.take_first().map_or_else(|| "unknown error".to_string(), |e| e.to_string());
                tracing::error!(errors = count, "{} failed: {first}", self.what);
                self.first = Some(first);
            }
            Some(first) => tracing::warn!(
                errors = count,
                "{} still failing, {count} errors so far; first was: {first}",
                self.what
            ),
        }
    }

    /// The first error's text, once a poll has taken it from the tally.
    pub(crate) fn first(&self) -> Option<&str> {
        self.first.as_deref()
    }

    /// The owner is about to act on the failure (or exit): report the total
    /// if errors were counted since the last line.
    pub(crate) fn finish(&mut self, now: Instant) {
        self.poll(now);
        if self.gate.take_suppressed() > 0 {
            tracing::warn!(errors = self.seen, "{}: {} errors in total", self.what, self.seen);
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Capture;
        fn make_writer(&'a self) -> Capture {
            self.clone()
        }
    }

    pub(crate) fn captured_lines(run: impl FnOnce()) -> Vec<String> {
        let capture = Capture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(capture.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, run);
        let text = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        text.lines().map(str::to_string).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use super::test_support::captured_lines;

    #[test]
    fn a_20k_error_burst_is_one_error_line_then_a_final_count() {
        let t0 = Instant::now();
        let tally = Arc::new(ErrorTally::new());
        let mut reporter = TallyReporter::new("audio output", tally.clone());
        let lines = captured_lines(|| {
            for i in 0..20_000u32 {
                tally.record(format!("poll() returned POLLERR {i}"));
                if i % 100 == 0 {
                    reporter.poll(t0 + Duration::from_micros(u64::from(i) * 50));
                }
            }
            reporter.finish(t0 + Duration::from_secs(1));
        });
        assert_eq!(lines.len(), 2, "{lines:#?}");
        assert!(lines[0].contains("ERROR") && lines[0].contains("POLLERR 0"), "{}", lines[0]);
        assert!(lines[1].contains("WARN") && lines[1].contains("20000"), "{}", lines[1]);
    }

    #[test]
    fn a_failure_that_persists_repeats_once_per_interval() {
        let t0 = Instant::now();
        let tally = Arc::new(ErrorTally::new());
        let mut reporter = TallyReporter::new("audio output", tally.clone());
        let lines = captured_lines(|| {
            for second in 0..12u64 {
                for _ in 0..1000 {
                    tally.record("gone".to_string());
                }
                reporter.poll(t0 + Duration::from_secs(second));
            }
        });
        assert_eq!(lines.len(), 3, "t=0 error, t=5 and t=10 counts: {lines:#?}");
    }

    #[test]
    fn tally_counts_all_and_keeps_only_the_first() {
        let tally = ErrorTally::new();
        for i in 0..20_000u32 {
            tally.record(format!("poll error {i}"));
        }
        assert_eq!(tally.count(), 20_000);
        assert_eq!(tally.take_first().as_deref(), Some("poll error 0"));
        assert_eq!(tally.take_first(), None);
    }

    #[test]
    fn tally_record_does_not_block_while_the_slot_is_held() {
        let tally = ErrorTally::new();
        let guard = tally.first.lock().unwrap();
        tally.record(1u8);
        drop(guard);
        assert_eq!(tally.count(), 1);
    }

    #[test]
    fn gate_logs_first_then_one_summary_per_interval() {
        let t0 = Instant::now();
        let mut gate = RateGate::new(Duration::from_secs(5));
        assert_eq!(gate.hit(t0), Some(0));
        let mut logged = 0;
        for i in 1..=20_000u64 {
            if gate.hit(t0 + Duration::from_micros(i * 50)).is_some() {
                logged += 1;
            }
        }
        assert_eq!(logged, 0, "a 1 s burst stays inside the first interval");
        assert_eq!(gate.hit(t0 + Duration::from_secs(5)), Some(20_000));
        assert_eq!(gate.hit(t0 + Duration::from_secs(6)), None);
        assert_eq!(gate.take_suppressed(), 1);
        assert_eq!(gate.take_suppressed(), 0);
    }

    #[test]
    fn gate_zero_events_never_logs() {
        let t0 = Instant::now();
        let mut gate = RateGate::new(Duration::from_secs(5));
        assert_eq!(gate.hit_n(t0, 0), None);
        assert_eq!(gate.hit_n(t0, 3), Some(2));
    }
}
