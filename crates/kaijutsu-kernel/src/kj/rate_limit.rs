//! Sliding-window rate limiter shared by `kj board` and `kj ping`.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

/// A refused attempt: the key already used its `limit` slots within the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RateExceeded {
    pub(crate) limit: usize,
    /// The window length in whole seconds, at least 1.
    pub(crate) window_secs: i64,
}

/// At most `limit` attempts per key within a sliding `window_ms`.
pub(crate) struct RateLimiter<K> {
    inner: parking_lot::Mutex<RateState<K>>,
}

struct RateState<K> {
    limit: usize,
    window_ms: i64,
    history: HashMap<K, VecDeque<i64>>,
}

impl<K: Hash + Eq> RateLimiter<K> {
    pub(crate) fn new(limit: usize, window_ms: i64) -> Self {
        Self {
            inner: parking_lot::Mutex::new(RateState {
                limit,
                window_ms,
                history: HashMap::new(),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn configure(&self, limit: usize, window_ms: i64) {
        let mut state = self.inner.lock();
        state.limit = limit;
        state.window_ms = window_ms;
        state.history.clear();
    }

    /// Count an attempt for `key` at `now_ms`, or refuse it when the window is full.
    pub(crate) fn check_and_record(&self, key: K, now_ms: i64) -> Result<(), RateExceeded> {
        let mut state = self.inner.lock();
        let limit = state.limit;
        let window_ms = state.window_ms;
        let cutoff = now_ms.saturating_sub(window_ms);
        // Keys whose whole window expired leave the map, so it holds only
        // keys with recent attempts.
        state
            .history
            .retain(|_, entries| entries.back().is_some_and(|&ts| ts >= cutoff));
        let entries = state.history.entry(key).or_default();
        while entries.front().is_some_and(|&ts| ts < cutoff) {
            entries.pop_front();
        }
        if entries.len() >= limit {
            return Err(RateExceeded {
                limit,
                window_secs: (window_ms / 1000).max(1),
            });
        }
        entries.push_back(now_ms);
        Ok(())
    }

    #[cfg(test)]
    fn tracked_keys(&self) -> usize {
        self.inner.lock().history.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_past_the_limit_and_recovers_when_the_window_slides() {
        let l = RateLimiter::new(2, 1_000);
        assert!(l.check_and_record("a", 0).is_ok());
        assert!(l.check_and_record("a", 500).is_ok());
        let err = l.check_and_record("a", 900).unwrap_err();
        assert_eq!(err, RateExceeded { limit: 2, window_secs: 1 });
        // The first attempt (t=0) leaves the window at t=1_001.
        assert!(l.check_and_record("a", 1_001).is_ok());
        assert!(l.check_and_record("a", 1_002).is_err());
    }

    #[test]
    fn keys_are_counted_independently() {
        let l = RateLimiter::new(1, 1_000);
        assert!(l.check_and_record("a", 0).is_ok());
        assert!(l.check_and_record("b", 0).is_ok());
        assert!(l.check_and_record("a", 1).is_err());
    }

    #[test]
    fn idle_keys_are_dropped() {
        let l = RateLimiter::new(5, 1_000);
        for k in 0..10 {
            l.check_and_record(k, 0).unwrap();
        }
        assert_eq!(l.tracked_keys(), 10);
        l.check_and_record(99, 5_000).unwrap();
        assert_eq!(l.tracked_keys(), 1, "keys idle for a whole window leave the map");
    }

    #[test]
    fn window_shorter_than_a_second_reports_one_second() {
        let l = RateLimiter::new(0, 200);
        assert_eq!(l.check_and_record("a", 0).unwrap_err().window_secs, 1);
    }
}
