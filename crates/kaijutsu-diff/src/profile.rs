//! Content-shaped diff profiles (mapped from `ContentType` by callers).

/// How to tokenize and refine a particular kind of content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum DiffProfile {
    /// Line-primary diff with intra-line word refinement.
    #[default]
    LineWord,
    // Deferred: `Paragraph` (markdown/prose) and `AbcBars` (ABC music notation).
}

impl DiffProfile {
    /// Whether this profile performs word-level refinement inside changed
    /// regions.
    pub fn refines_words(&self) -> bool {
        match self {
            DiffProfile::LineWord => true,
        }
    }
}
