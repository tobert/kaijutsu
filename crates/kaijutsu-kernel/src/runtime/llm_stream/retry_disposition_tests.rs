use super::*;

/// A bad or missing key will not start working mid-turn: exactly one
/// attempt, no backoff spent on it.
#[test]
fn auth_error_is_permanent() {
    assert_eq!(
        retry_disposition(&LlmError::AuthError("bad key".into())),
        RetryDisposition::Permanent
    );
}

/// Retrying an invalid request reproduces the same rejection.
#[test]
fn invalid_request_is_permanent() {
    assert_eq!(
        retry_disposition(&LlmError::InvalidRequest("bad shape".into())),
        RetryDisposition::Permanent
    );
}

/// `Unavailable` is a static configuration gap, not an outage that heals
/// on retry.
#[test]
fn unavailable_is_permanent() {
    assert_eq!(
        retry_disposition(&LlmError::Unavailable("no provider configured".into())),
        RetryDisposition::Permanent
    );
}

/// A network blip is exactly what the bounded backoff exists for.
#[test]
fn network_error_is_transient() {
    assert_eq!(
        retry_disposition(&LlmError::NetworkError("connection reset".into())),
        RetryDisposition::Transient
    );
}

#[test]
fn rate_limited_is_transient() {
    assert_eq!(
        retry_disposition(&LlmError::RateLimited("slow down".into())),
        RetryDisposition::Transient
    );
}

#[test]
fn api_error_is_transient() {
    assert_eq!(
        retry_disposition(&LlmError::ApiError("500".into())),
        RetryDisposition::Transient
    );
}

#[test]
fn insufficient_balance_is_permanent() {
    assert_eq!(
        retry_disposition(&LlmError::InsufficientBalance("top up".into())),
        RetryDisposition::Permanent
    );
}

#[test]
fn completion_error_is_transient() {
    assert_eq!(
        retry_disposition(&LlmError::CompletionError("malformed completion".into())),
        RetryDisposition::Transient
    );
}

/// A reply the provider sent in a shape this client cannot read is read the
/// same way on every attempt.
#[test]
fn protocol_error_is_permanent() {
    assert_eq!(
        retry_disposition(&LlmError::Protocol("undecodable body".into())),
        RetryDisposition::Permanent
    );
}
