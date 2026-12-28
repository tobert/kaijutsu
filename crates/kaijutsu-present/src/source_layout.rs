//! Exact source text laid out into display rows, for an editor viewport.
//!
//! Layout is paint only: it never changes the text. Every offset is a
//! zero-based Unicode scalar (`char`) offset into the whole source, the unit
//! `EditorState.cursor` and `EditorSelection` use. Widths and columns are
//! terminal display cells.

use std::ops::Range;

/// How to lay out a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutOptions {
    /// Cells available to text, with any gutter already taken off. At least 1.
    pub width: usize,
    /// Distance between tab stops, measured from the start of the source line.
    pub tab_width: usize,
    /// Break long lines into continuation rows instead of leaving them long.
    pub wrap: bool,
}

/// One grapheme cluster as painted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cluster {
    /// The source chars this cluster covers.
    pub source: Range<usize>,
    /// First cell, counted from the start of the row.
    pub col: usize,
    /// Cells taken.
    pub width: usize,
    /// What to paint. Never holds a control character: a tab becomes spaces
    /// and any other control character a visible stand-in.
    pub text: String,
}

/// One display row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// One-based source line.
    pub line: usize,
    /// Whether this row continues the source line of the row above.
    pub continuation: bool,
    /// The source chars on this row, without the line's newline.
    pub source: Range<usize>,
    pub clusters: Vec<Cluster>,
}
