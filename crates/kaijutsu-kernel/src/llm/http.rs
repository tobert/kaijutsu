//! What the HTTP providers share about a failed request: keeping the API key
//! out of its text.

use std::sync::Arc;

use super::stream::{StreamError, StreamErrorKind};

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

    /// `text` with every copy of the key replaced. An empty key changes
    /// nothing.
    pub(crate) fn redact(&self, text: String) -> String {
        if self.0.is_empty() || !text.contains(&*self.0) {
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
