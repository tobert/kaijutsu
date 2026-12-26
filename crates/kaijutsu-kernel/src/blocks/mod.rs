//! Block/document model: one context's blocks, their plain-`String` content,
//! fractional order keys, and tombstones.

pub mod block_store;
pub(crate) mod content;
mod error;
pub mod selection;
pub mod slim;

pub use block_store::{BlockDocument, ForkBlockFilter, StoreSnapshot, SyncPayload, TextEdit};
pub use content::BlockContent;
pub use slim::{DropReport, DropSpec};
pub use error::BlockDocumentError;
pub use selection::{
    IntervalSet, RangeError, SelectionError, parse_range, resolve_keep_set, window_base,
};

/// Metadata set atomically before the new block is published.
#[derive(Default)]
pub(crate) struct InsertMark {
    /// The system notification serves only the turn it precedes.
    pub turn_scoped: bool,
    /// A screen-only block clients render for people, never for models.
    pub ephemeral: bool,
    /// The drive source context of a prompted turn.
    pub drive: Option<kaijutsu_types::ContextId>,
    /// The input source of a person's message.
    pub input_source: Option<String>,
}

/// Result type for block-document operations.
pub type Result<T> = std::result::Result<T, BlockDocumentError>;

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::{BlockKind, ContentType, ContextId, PrincipalId, Role, Status};

    fn test_store() -> BlockDocument {
        BlockDocument::new(ContextId::new(), PrincipalId::new())
    }

    #[test]
    fn test_store_basic_operations() {
        let mut store = test_store();

        let block_id = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "Hello, world!",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        assert_eq!(store.full_text(), "Hello, world!");

        store.append_text(&block_id, " How are you?").unwrap();
        assert_eq!(store.full_text(), "Hello, world! How are you?");

        store.edit_text(&block_id, 7, "text", 5).unwrap();
        assert_eq!(store.full_text(), "Hello, text! How are you?");
    }

    #[test]
    fn test_store_delete_block() {
        let mut store = test_store();

        let id1 = store
            .insert_block(
                None,
                None,
                Role::User,
                BlockKind::Text,
                "First",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let id2 = store
            .insert_block(
                None,
                Some(&id1),
                Role::User,
                BlockKind::Text,
                "Second",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let _id3 = store
            .insert_block(
                None,
                Some(&id2),
                Role::User,
                BlockKind::Text,
                "Third",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        assert_eq!(store.block_count(), 3);

        store.delete_block(&id2).unwrap();

        assert_eq!(store.block_count(), 2);
        assert!(!store.full_text().contains("Second"));
    }
}
