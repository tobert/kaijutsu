//! Line edits on a block, shared by the `block_edit` tool and `kj block edit`.

use kaijutsu_types::{BlockId, ContextId, PrincipalId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::error::EditError;
use super::translate::{
    line_range_to_char_range, line_to_char_offset, splice_chars, validate_expected_text,
};
use crate::block_store::{BlockStore, BlockStoreError};

/// Edit operation on a block (1-indexed line numbers, inclusive ranges).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EditOp {
    /// Insert text before 1-indexed line `line` (`1` inserts at start; `line_count + 1` appends at end).
    Insert { line: u32, content: String },
    /// Delete 1-indexed lines `start_line..=end_line` (inclusive).
    Delete { start_line: u32, end_line: u32 },
    /// Replace 1-indexed lines `start_line..=end_line` (inclusive) with `content`.
    Replace {
        start_line: u32,
        end_line: u32,
        content: String,
        /// Optional: expected text for compare-and-set validation.
        #[serde(default)]
        expected_text: Option<String>,
    },
}

/// One op as a splice of the text it was read against. Positions and lengths
/// are in chars.
#[derive(Debug)]
pub struct Splice {
    pub pos: usize,
    pub insert: String,
    pub delete: usize,
}

impl EditOp {
    /// The splice this op makes on `content`, after its `expected_text` check.
    fn splice(&self, content: &str) -> super::Result<Splice> {
        /// Inserted text ends its own line.
        fn as_lines(text: &str, keep: bool) -> String {
            if keep || text.ends_with('\n') { text.to_string() } else { format!("{text}\n") }
        }
        Ok(match self {
            EditOp::Insert { line, content: text } => Splice {
                pos: line_to_char_offset(content, *line)?,
                insert: as_lines(text, content.is_empty()),
                delete: 0,
            },
            EditOp::Delete { start_line, end_line } => {
                let (start, end) = line_range_to_char_range(content, *start_line, *end_line)?;
                Splice { pos: start, insert: String::new(), delete: end.saturating_sub(start) }
            }
            EditOp::Replace { start_line, end_line, content: text, expected_text } => {
                if let Some(expected) = expected_text {
                    validate_expected_text(content, *start_line, *end_line, expected)?;
                }
                let (start, end) = line_range_to_char_range(content, *start_line, *end_line)?;
                Splice { pos: start, insert: as_lines(text, text.is_empty()), delete: end - start }
            }
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CommitEditError {
    /// Also a draft or a held drift's body, which no edit reaches.
    #[error("block not found: {0}")]
    NotFound(String),
    #[error("edit error at op {index}: {source}")]
    Op { index: usize, source: EditError },
    #[error(transparent)]
    Store(#[from] BlockStoreError),
}

/// Apply `ops` in order and commit them as one mutation and one event, returning
/// each op's splice. Each op's line numbers and `expected_text` apply to the
/// text the ops before it leave. A failing op writes nothing, and so does a
/// block whose text changed after it was read here.
pub fn commit_block_edit(
    store: &BlockStore,
    context_id: ContextId,
    block_id: &BlockId,
    ops: &[EditOp],
    actor: PrincipalId,
) -> Result<Vec<Splice>, CommitEditError> {
    let original = store
        .get_non_draft_snapshot(context_id, block_id)?
        .ok_or_else(|| CommitEditError::NotFound(block_id.to_key()))?
        .content;
    let mut working = original.clone();
    let mut splices = Vec::with_capacity(ops.len());
    for (index, op) in ops.iter().enumerate() {
        let splice = op.splice(&working).map_err(|source| CommitEditError::Op { index, source })?;
        working = splice_chars(&working, splice.pos, &splice.insert, splice.delete);
        splices.push(splice);
    }
    if working != original {
        store.replace_text_if_unchanged_as(context_id, block_id, &original, &working, Some(actor))?;
    }
    Ok(splices)
}
