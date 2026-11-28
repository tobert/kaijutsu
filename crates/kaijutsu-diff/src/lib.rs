//! Pure diff model, unified-diff dialect, and word-level refinement.
//!
//! No Bevy, kernel, RPC, async, or `kaijutsu-types` dependency. Uses `imara-diff`
//! for diffing, handles multi-file `diff --git` and plain `diff -u` patches
//! (normalizing line endings to LF on ingest and rejecting binary patches or
//! unrecognized constructs), and supports whole-hunk truncation marked with
//! [`TRUNCATION_MARKER_PREFIX`].
//!
//! Roundtrip contract (tested in `tests/roundtrip.rs`):
//! 1. `parse ∘ format == id` on models (word spans are recomputed on parse).
//! 2. `format ∘ parse == id` on canonical text.
//! 3. `format ∘ parse` is idempotent (canonicalizes non-canonical headers).

#[cfg(feature = "viewer")]
pub mod core;
pub mod error;
pub mod fixtures;
pub mod limits;
pub mod minimap;
pub mod model;
pub mod paths;
pub mod profile;
pub mod stat;

mod engine;
mod format;
mod parse;
mod refine;
mod tokenize;
mod truncate;

#[cfg(feature = "viewer")]
pub use core::{
    CharSpan, DiffCore, DiffIntent, DiffRow, FoldSummary, RowKind, YankKind, visible_row_indices,
};
pub use engine::{DiffAlgorithm, DiffOptions, FileSpec, diff, diff_file};
pub use error::DiffError;
pub use minimap::{MinimapBucket, MinimapClass, minimap_buckets};
pub use format::{TRUNCATION_MARKER_PREFIX, format, format_file, format_hunk, truncation_marker};
pub use model::{
    DiffLine, DiffModel, FileChange, FileDiff, FoldState, Hunk, LineKind, Truncation, WordSpan,
};
pub use parse::{parse, parse_with};
pub use profile::DiffProfile;
pub use refine::refine_hunk;
pub use stat::DiffStat;
pub use tokenize::{Words, normalize_newlines};
pub use truncate::{truncate_to_bytes, truncate_to_lines};
