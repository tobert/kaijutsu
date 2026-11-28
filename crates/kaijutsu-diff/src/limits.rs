//! Size ceilings for diff generation, parsing, rendering, and hydration.
//!
//! Render and hydration ceilings are enforced by callers via
//! [`crate::truncate_to_bytes`] rather than inside this crate.

/// Largest single-file content (per side) [`crate::diff_file`] will diff.
pub const MAX_INPUT_FILE_BYTES: usize = 8 * 1024 * 1024;

/// Largest unified-diff text [`crate::parse`] will accept.
pub const MAX_PARSE_BYTES: usize = 16 * 1024 * 1024;

/// Advisory ceiling on generated diff output before a caller should truncate.
pub const MAX_GENERATED_BYTES: usize = 4 * 1024 * 1024;

/// Ceiling on diff text laid out and rendered at once.
pub const MAX_RENDER_BYTES: usize = 1024 * 1024;

/// Ceiling on diff text placed in a model-facing hydration envelope.
pub const MAX_HYDRATION_BYTES: usize = 32 * 1024;

/// Largest changed region (removed + added bytes) that gets word-level refinement.
pub const MAX_REFINE_REGION_BYTES: usize = 64 * 1024;

/// Default number of unchanged context lines around each hunk.
pub const DEFAULT_CONTEXT_LINES: usize = 3;

/// Unchanged gap (in bytes) swallowed during semantic cleanup so intra-line
/// highlights stay word-shaped rather than letter-shaped. See [`crate::refine`].
pub const SEMANTIC_MERGE_GAP_BYTES: usize = 4;

/// Default number of diff lines shown in an inline preview before expanding.
pub const DEFAULT_PREVIEW_LINES: usize = 20;
