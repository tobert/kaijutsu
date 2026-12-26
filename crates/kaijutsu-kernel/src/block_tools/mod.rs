//! Block tools for kernel-owned editing.
//!
//! This module provides the tool interface for blocks, bridging the
//! model-friendly line-based editing with the block store's character-based
//! operations.
//!
//! # Tools
//!
//! | Tool | Purpose |
//! |------|---------|
//! | `block_create` | Create a new block with role, kind, content |
//! | `block_append` | Append text to a block (streaming-optimized) |
//! | `block_edit` | Line-based editing with atomic operations and CAS |
//! | `block_splice` | Character-based editing for programmatic tools |
//! | `block_read` | Read block content with line numbers and ranges |
//! | `block_search` | Search within a block using regex |
//! | `block_list` | List blocks with filters |
//! | `block_status` | Set block status |
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────┐
//! │           Model / Human / MCP           │
//! └────────────────────┬────────────────────┘
//!                      │ Tool calls
//!                      ▼
//! ┌─────────────────────────────────────────┐
//! │         Block Tool Engines              │
//! │   (inherent methods invoked by the      │
//! │    mcp::servers::BlockToolsServer)      │
//! └────────────────────┬────────────────────┘
//!                      │ Line operations
//!                      ▼
//! ┌─────────────────────────────────────────┐
//! │         Translation Layer               │
//! │   (line ↔ byte offsets, CAS)            │
//! └────────────────────┬────────────────────┘
//!                      │ Char operations
//!                      ▼
//! ┌─────────────────────────────────────────┐
//! │              BlockStore                 │
//! └─────────────────────────────────────────┘
//! ```

pub mod edit;
pub mod error;
pub mod translate;

pub use edit::{CommitEditError, EditOp, Splice, commit_block_edit};

// Re-export error types
pub use error::{EditError, Result};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_module_exports() {
        // Ensure all exports are accessible
        let _ = std::any::type_name::<EditError>();
    }
}
