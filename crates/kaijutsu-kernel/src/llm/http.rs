//! What the HTTP providers share about a failed request: keeping the API key
//! out of its text.

use std::sync::Arc;

use super::stream::{StreamError, StreamErrorKind};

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
}
