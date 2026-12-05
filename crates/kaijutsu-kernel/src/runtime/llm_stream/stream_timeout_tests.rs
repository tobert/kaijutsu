use super::*;

/// A backend's own timeouts win; the policy fills what it leaves unset.
#[test]
fn stream_timeouts_take_the_backends_own_values_over_the_policy() {
    use std::time::Duration;
    let policy = kaijutsu_types::TimeoutPolicy::default();
    let none = StreamTimeouts::from_policy(&policy);
    assert_eq!(none.idle, policy.llm_idle_timeout);
    assert_eq!(none.request, policy.llm_request_timeout);
    let mut slow = crate::BackendConfig::new("tenchi", crate::BackendKind::OpenAi);
    slow.idle_timeout_secs = Some(600);
    let t = StreamTimeouts::resolve(&policy, Some(&slow));
    assert_eq!(t.idle, Duration::from_secs(600), "the backend's idle limit");
    assert_eq!(t.request, policy.llm_request_timeout, "request stays the policy's when unset");
    slow.request_timeout_secs = Some(1200);
    let t = StreamTimeouts::resolve(&policy, Some(&slow));
    assert_eq!(t.request, Duration::from_secs(1200));
}
