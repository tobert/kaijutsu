//! Error types for block tools.
//!
//! These errors provide rich feedback to models, helping them understand
//! what went wrong and how to fix it.

use thiserror::Error;

/// Errors that can occur during block editing operations.
#[derive(Debug, Error, PartialEq)]
pub enum EditError {
    /// The requested line number is out of range.
    #[error("line {requested} is out of range (block has {max} lines)")]
    LineOutOfRange {
        /// The 1-indexed line number that was requested.
        requested: u32,
        /// The maximum valid 1-indexed line position.
        max: u32,
    },

    /// Content mismatch during compare-and-set validation.
    #[error(
        "content mismatch at lines {start_line}..={end_line}\nexpected:\n{expected}\nactual:\n{actual}"
    )]
    ContentMismatch {
        /// The expected content.
        expected: String,
        /// The actual content found.
        actual: String,
        /// 1-indexed start line of the range.
        start_line: u32,
        /// 1-indexed end line of the range (inclusive).
        end_line: u32,
    },

    /// Invalid operation parameters.
    #[error("invalid parameters: {0}")]
    InvalidParams(String),

}

impl EditError {
    /// Create a ContentMismatch error with context.
    pub fn content_mismatch(
        expected: impl Into<String>,
        actual: impl Into<String>,
        start_line: u32,
        end_line: u32,
    ) -> Self {
        Self::ContentMismatch {
            expected: expected.into(),
            actual: actual.into(),
            start_line,
            end_line,
        }
    }

    /// Create a LineOutOfRange error.
    pub fn line_out_of_range(requested: u32, max: u32) -> Self {
        Self::LineOutOfRange { requested, max }
    }
}

/// Result type for block operations.
pub type Result<T> = std::result::Result<T, EditError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_messages() {
        let err = EditError::line_out_of_range(10, 5);
        assert!(err.to_string().contains("10"));
        assert!(err.to_string().contains("5"));

        let err = EditError::content_mismatch("expected", "actual", 0, 1);
        let msg = err.to_string();
        assert!(msg.contains("expected"));
        assert!(msg.contains("actual"));
    }
}
