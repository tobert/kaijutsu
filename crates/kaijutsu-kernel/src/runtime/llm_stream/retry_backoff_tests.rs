use super::*;
use std::time::Duration;

#[test]
fn the_ceiling_doubles_from_one_second_and_stops_at_thirty() {
    let ceilings: Vec<_> = (1..=7).map(|n| retry_backoff(n, 0).max(retry_backoff(n, u64::MAX))).collect();
    let secs: Vec<_> = ceilings.iter().map(Duration::as_secs).collect();
    assert_eq!(secs, [1, 2, 4, 8, 16, 30, 30]);
}

#[test]
fn jitter_takes_up_to_half_of_the_ceiling() {
    for n in 1..=7 {
        let longest = retry_backoff(n, u64::MAX);
        let shortest = retry_backoff(n, 0);
        assert_eq!(shortest, longest / 2, "attempt {n}");
        let middle = retry_backoff(n, u64::MAX / 2);
        assert!(shortest < middle && middle < longest, "attempt {n}: {middle:?}");
    }
}

#[test]
fn a_huge_attempt_number_does_not_overflow() {
    assert_eq!(retry_backoff(u32::MAX, u64::MAX), Duration::from_secs(30));
}
