//! Semantic styles for exact source text, as ranges over the source.
//!
//! The text is never rewritten: markers, table pipes and fences stay where
//! they are. Offsets are zero-based Unicode scalar (`char`) offsets, matching
//! `source_layout`.

use std::ops::Range;

/// What a stretch of Markdown source is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceTone {
    /// Level 1 to 6.
    Heading(u8),
    Emphasis,
    Strong,
    Strikethrough,
    /// Inline code, or a code block with its fences.
    Code,
    Link,
    Quote,
}

/// A styled stretch of source. Spans may nest: a later span lies inside or
/// after the ones before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSpan {
    pub source: Range<usize>,
    pub tone: SourceTone,
}
