//! Retry only the model call. Evidence gathering, verdicts and command execution stay outside.

use std::time::Duration;
use tokio::time::{Instant, sleep, timeout_at};

use crate::kj::gate_policy::GuardianConfig;

pub(super) async fn infer<T, F: Future<Output = T>>(
    config: &GuardianConfig,
    attempts: &mut u32,
    endpoint: Option<&crate::llm::endpoint::Endpoint>,
    call: impl FnMut(Duration) -> F,
    retryable: impl Fn(&T) -> bool,
) -> Result<T, String> {
    let deadline = Instant::now() + Duration::from_millis(config.deadline_ms);
    infer_until(config, deadline, attempts, endpoint, call, retryable).await
}

pub(super) async fn infer_until<T, F: Future<Output = T>>(
    config: &GuardianConfig,
    deadline: Instant,
    attempts: &mut u32,
    endpoint: Option<&crate::llm::endpoint::Endpoint>,
    mut call: impl FnMut(Duration) -> F,
    retryable: impl Fn(&T) -> bool,
) -> Result<T, String> {
    let expired = || format!("no answer within the {} ms deadline", config.deadline_ms);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(expired());
        }
        *attempts += 1;
        let reply = timeout_at(deadline, call(left)).await.map_err(|_| expired())?;
        if *attempts >= config.max_attempts || !retryable(&reply) {
            return Ok(reply);
        }
        // Stagger callers after a shared cooldown. Slot acquisition still
        // checks for any extension while we sleep.
        let cooldown = endpoint.and_then(|e| e.status().cooldown).map_or(Duration::ZERO, |(left, _)| left);
        let delay = cooldown.saturating_add(crate::runtime::llm_stream::retry_delay(*attempts));
        if delay >= deadline.saturating_duration_since(Instant::now()) {
            return Ok(reply);
        }
        tracing::debug!(target: "kaijutsu::council", attempt = *attempts, ?delay, "retrying a transient guardian failure");
        sleep(delay).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_slow_retry_gets_only_the_time_left_after_backoff() {
        let config = GuardianConfig { deadline_ms: 2000, ..Default::default() };
        let start = Instant::now();
        let mut attempts = 0;
        let mut budgets = Vec::new();
        let result = infer(&config, &mut attempts, None, |left| {
            budgets.push(left);
            let first = budgets.len() == 1;
            async move {
                if !first {
                    sleep(Duration::from_secs(4)).await;
                }
            }
        }, |_| true).await;
        assert!(result.unwrap_err().contains("2000 ms"));
        assert_eq!(attempts, 2);
        assert_eq!(budgets[0], Duration::from_secs(2));
        assert!((1000..=1500).contains(&budgets[1].as_millis()));
        assert_eq!(start.elapsed(), Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_that_cannot_fit_preserves_the_failure() {
        let config = GuardianConfig { deadline_ms: 100, ..Default::default() };
        let mut attempts = 0;
        let result = infer(&config, &mut attempts, None, |_| async { 503 }, |_| true).await;
        assert_eq!(result.unwrap(), 503);
        assert_eq!(attempts, 1);
    }
}
