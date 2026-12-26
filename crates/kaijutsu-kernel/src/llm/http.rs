//! What the Claude, chat-completions and Gemini clients share about a failed
//! request: keeping the API key out of its text, and which [`LlmError`] a
//! refusal is.

use std::sync::Arc;

use super::stream::{StreamError, StreamErrorKind};
use super::{LlmError, LlmResult};

/// The shortest key treated as a secret.
const SHORTEST_SECRET: usize = 8;

/// An API key, held so it can be removed from error text. A server or proxy
/// may echo the request's headers back in a body or an error event. `Debug`
/// does not show it.
#[derive(Clone, Default)]
pub(crate) struct Secret(Arc<str>);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

impl Secret {
    pub(crate) fn new(key: &str) -> Self {
        Self(key.into())
    }

    /// The key itself, for the request's auth header.
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }

    /// `text` with every copy of the key replaced. A key shorter than
    /// [`SHORTEST_SECRET`] is a placeholder for a server that checks none,
    /// and replacing it would cut words out of the error.
    pub(crate) fn redact(&self, text: String) -> String {
        if self.0.len() < SHORTEST_SECRET || !text.contains(&*self.0) {
            text
        } else {
            text.replace(&*self.0, "[redacted]")
        }
    }

    /// Remove the key from every string a stream error carries.
    pub(crate) fn redact_error(&self, error: &mut StreamError) {
        error.message = self.redact(std::mem::take(&mut error.message));
        error.request_id = error.request_id.take().map(|id| self.redact(id));
        if let StreamErrorKind::Truncated(reason) | StreamErrorKind::Unknown(reason) = &mut error.kind {
            *reason = self.redact(std::mem::take(reason));
        }
    }
}

/// The status that tells an endpoint it is busy, for the stream error kinds
/// that mean "too much load": the limiter cools down on 429 and 503 only.
pub(crate) fn busy_status(kind: &StreamErrorKind) -> Option<u16> {
    match kind {
        StreamErrorKind::RateLimited => Some(429),
        StreamErrorKind::Overloaded => Some(503),
        _ => None,
    }
}

/// A request that failed before any response arrived.
pub(crate) fn transport_error(err: reqwest::Error, key: &Secret) -> LlmError {
    let text = if err.is_timeout() {
        format!("timeout: {err}")
    } else if err.is_connect() {
        format!("connect: {err}")
    } else {
        err.to_string()
    };
    LlmError::NetworkError(key.redact(text))
}

/// The body of a response that is not a success, with the key removed, or the
/// response when it is one.
pub(crate) async fn refusal(
    response: reqwest::Response,
    key: &Secret,
) -> Result<reqwest::Response, (u16, String)> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response
        .text()
        .await
        .unwrap_or_else(|e| format!("(failed to read body: {e})"));
    Err((status.as_u16(), key.redact(body)))
}

/// `response` when it succeeded. Otherwise the [`LlmError`] for it, where
/// `read` takes the provider's message and error codes out of the body.
pub(crate) async fn error_for_status(
    response: reqwest::Response,
    key: &Secret,
    read: impl FnOnce(String) -> (String, Vec<String>),
) -> LlmResult<reqwest::Response> {
    match refusal(response, key).await {
        Ok(response) => Ok(response),
        Err((status, body)) => {
            let (detail, codes) = read(body);
            // A message read out of JSON is unescaped, so look again.
            Err(status_error(status, key.redact(detail), &codes))
        }
    }
}

/// Whether a provider's message says the prompt fills the context window, for
/// the providers that name it only there.
pub(crate) fn says_context_full(message: &str) -> bool {
    let said = message.to_ascii_lowercase();
    said.contains("prompt is too long")
        || (said.contains("input token count") && said.contains("exceeds the maximum number of tokens"))
}

/// The [`LlmError`] for a refused request. `codes` are the error's `code` and
/// `type` where the provider names them.
///
/// A spent balance is permanent whatever status carries it (OpenAI sends it
/// as a 429). A full context, which no retry fixes, is named by
/// `context_length_exceeded` on chat-completions and only by the message of a
/// 400 on Anthropic ("prompt is too long") and Gemini ("The input token count
/// (N) exceeds the maximum number of tokens allowed (M).").
fn status_error(status: u16, detail: String, codes: &[String]) -> LlmError {
    let names = |wanted: &[&str]| codes.iter().any(|c| wanted.contains(&c.as_str()));
    if names(&["insufficient_quota", "billing_error"]) {
        LlmError::InsufficientBalance(detail)
    } else if names(&["context_length_exceeded"]) || (status == 400 && says_context_full(&detail)) {
        LlmError::ContextFull(detail)
    } else {
        LlmError::from_http_status(status, detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A local server's placeholder key leaves the error readable.
    #[test]
    fn a_placeholder_key_is_not_cut_out_of_the_text() {
        let text = "the input token count is too high".to_string();
        assert_eq!(Secret::new("k").redact(text.clone()), text);
        assert_eq!(Secret::new("").redact(text.clone()), text);
        assert_eq!(Secret::new("sk-12345678").redact("bad sk-12345678".into()), "bad [redacted]");
    }

    fn error(status: u16, detail: &str, codes: &[&str]) -> LlmError {
        status_error(status, detail.into(), &codes.iter().map(|c| c.to_string()).collect::<Vec<_>>())
    }

    /// Statuses map to errors the runtime tells apart, so a permanent client
    /// error is not retried and a transient one is.
    #[test]
    fn statuses_map_to_distinguishable_errors() {
        assert!(matches!(error(401, "x", &[]), LlmError::AuthError(_)));
        assert!(matches!(error(403, "x", &[]), LlmError::AuthError(_)));
        assert!(matches!(error(402, "x", &[]), LlmError::InsufficientBalance(_)));
        assert!(matches!(error(429, "x", &[]), LlmError::RateLimited(_)));
        for invalid in [400, 404, 413, 422] {
            assert!(matches!(error(invalid, "x", &[]), LlmError::InvalidRequest(_)), "{invalid}");
        }
        for transient in [408, 409, 425, 500, 503, 504, 529] {
            assert!(matches!(error(transient, "x", &[]), LlmError::ApiError(_)), "{transient}");
        }
        assert!(matches!(error(302, "x", &[]), LlmError::Protocol(_)));
        assert!(matches!(
            error(400, "invalid_request_error: prompt is too long: 250000 tokens > 200000 maximum", &[]),
            LlmError::ContextFull(_)
        ));
    }

    #[test]
    fn a_spent_quota_is_a_balance_error_even_as_a_429() {
        assert!(matches!(error(429, "x", &["insufficient_quota"]), LlmError::InsufficientBalance(_)));
        assert!(matches!(error(429, "x", &["rate_limit_exceeded"]), LlmError::RateLimited(_)));
    }
}
