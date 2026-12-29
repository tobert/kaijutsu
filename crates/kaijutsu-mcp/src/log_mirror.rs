//! Mirroring a session from its log: read what is new, write it in order.
//!
//! A hook only queues a [`LogMirror::catch_up`]. The log is read whole each
//! time and the cursor picks out what is new, so a lost hook costs delay and
//! the next one recovers. The kernel holds one block per log position, so a
//! second reader, or this one after a restart, writes nothing twice.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use kaijutsu_client::{ActorHandle, AuthorBlock, Mirrored};
use kaijutsu_kernel::SharedBlockStore;
use kaijutsu_types::{BlockId, BlockKind, ContentType, ContextId, PrincipalId, Role, SourcePos, Status};

use crate::session_log::{Body, Entry, SessionLog};

/// The most one block's text and tool input may hold. A UI-subsystem message
/// is refused above 16 MiB (`kaijutsu_wire::ui_reader_options`); the rest of
/// that is left for the message around them.
const MAX_BLOCK_BYTES: usize = 15 * 1024 * 1024;

/// The cursor to read from, or why the log must not be mirrored.
pub(crate) fn cursor_of(mirrored: Mirrored) -> Result<Option<SourcePos>, String> {
    match mirrored {
        Mirrored::UpTo(at) => Ok(at),
        Mirrored::Unsupported => Err("this kernel keeps no session log positions, so nothing was mirrored; \
             deploy a kernel that does"
            .to_string()),
    }
}

/// Where mirrored blocks go.
#[derive(Clone)]
pub(crate) enum Sink {
    Remote(ActorHandle),
    Local(SharedBlockStore),
}

impl Sink {
    async fn write(&self, block: AuthorBlock) -> Result<BlockId, String> {
        match self {
            Self::Remote(actor) => actor.author_block(block).await.map_err(|e| e.to_string()),
            // A local store keeps no positions: the cursor in this process is
            // all that stops a second write.
            Self::Local(store) => {
                let written = match block.kind {
                    BlockKind::ToolCall => store.insert_tool_call_as(
                        block.context_id, None, None, block.tool_name.unwrap_or_default(),
                        block.tool_input.unwrap_or_default(), block.tool_kind, Some(block.principal_id), None,
                        Some(block.role),
                    ),
                    BlockKind::ToolResult => store.insert_tool_result_as(
                        block.context_id, &block.parent_id.ok_or("a tool result with no call")?, None,
                        block.content, block.status, None, block.tool_kind, Some(block.principal_id), None,
                    ),
                    kind => store.insert_block_as(
                        block.context_id, None, None, block.role, kind, block.content, block.status,
                        ContentType::Plain, Some(block.principal_id),
                    ),
                };
                let id = written.map_err(|e| e.to_string())?;
                // A tool call is inserted running.
                if block.kind == BlockKind::ToolCall {
                    store.set_status(block.context_id, &id, block.status).map_err(|e| e.to_string())?;
                }
                Ok(id)
            }
        }
    }
}

/// What this process knows of the logs it mirrors.
#[derive(Clone, Default)]
pub(crate) struct LogMirror {
    cursors: Arc<Mutex<HashMap<ContextId, SourcePos>>>,
    /// The blocks written here: a late row is offered again, and a result
    /// needs its call's block.
    written: Arc<Mutex<HashMap<(ContextId, SourcePos), BlockId>>>,
    /// Problems no hook reply of their context has reported yet.
    notes: Arc<Mutex<HashMap<ContextId, Vec<String>>>>,
    /// The latest read asked for, per context.
    targets: Arc<Mutex<HashMap<ContextId, (Sink, Target)>>>,
}

/// One session log and the context it is mirrored into.
#[derive(Clone)]
pub(crate) struct Target {
    pub context: ContextId,
    pub author: PrincipalId,
    pub path: PathBuf,
    /// What the kernel said the context had mirrored when it was bound.
    pub mirrored: Option<SourcePos>,
}

impl LogMirror {
    pub(crate) fn take_notes(&self, context: ContextId) -> Vec<String> {
        self.notes.lock().unwrap_or_else(|e| e.into_inner()).remove(&context).unwrap_or_default()
    }

    fn note(&self, context: ContextId, note: String) {
        tracing::error!(context = %context.short(), "session log mirror: {note}");
        let mut notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
        let notes = notes.entry(context).or_default();
        if !notes.contains(&note) {
            notes.push(note);
        }
    }

    /// Remember where `target`'s log is, for [`Self::known`].
    pub(crate) fn remember(&self, sink: &Sink, target: &Target) {
        let mut targets = self.targets.lock().unwrap_or_else(|e| e.into_inner());
        targets.insert(target.context, (sink.clone(), target.clone()));
    }

    /// Every log read so far, to read once more before its context closes.
    pub(crate) fn known(&self) -> Vec<(Sink, Target)> {
        self.targets.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect()
    }

    /// Write every entry of the log after the cursor, stopping at the first
    /// that fails so the cursor never passes a block that is not there.
    pub(crate) async fn catch_up(self, log: impl SessionLog, sink: Sink, target: Target) {
        let text = match tokio::fs::read(&target.path).await {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) => return self.note(target.context, format!("could not read the session log {}: {e}", target.path.display())),
        };
        let held = self.cursors.lock().unwrap_or_else(|e| e.into_inner()).get(&target.context).copied();
        let read = match log.entries_after(&text, held.max(target.mirrored)) {
            Ok(read) => read,
            Err(e) => return self.note(target.context, e.to_string()),
        };
        for warning in &read.warnings {
            tracing::warn!("{}: {warning}", target.path.display());
        }
        for entry in read.entries {
            if let Err(e) = self.write(&sink, &target, &entry).await {
                return self.note(target.context, format!("could not mirror step {} of the session log: {e}", entry.pos.step));
            }
            let mut cursors = self.cursors.lock().unwrap_or_else(|e| e.into_inner());
            let held = cursors.entry(target.context).or_insert(entry.pos);
            *held = entry.pos.max(*held);
        }
    }

    async fn write(&self, sink: &Sink, target: &Target, entry: &Entry) -> Result<(), String> {
        let key = (target.context, entry.pos);
        if self.written.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&key) {
            return Ok(());
        }
        let block = match &entry.body {
            Body::ToolResult { call, content, is_error } => {
                let key = (target.context, call.pos);
                let known = self.written.lock().unwrap_or_else(|e| e.into_inner()).get(&key).copied();
                let call_id = match known {
                    Some(id) => id,
                    // Mirrored by an earlier process: writing the call again
                    // returns its block.
                    None => sink.write(self.block(target, call)).await?,
                };
                AuthorBlock {
                    source: Some(entry.pos),
                    ..AuthorBlock::tool_result(
                        target.context, target.author, call_id,
                        self.fitting(target.context, entry.pos, content), *is_error, None,
                    )
                }
            }
            _ => self.block(target, entry),
        };
        let id = sink.write(block).await?;
        self.written.lock().unwrap_or_else(|e| e.into_inner()).insert(key, id);
        Ok(())
    }

    /// The block for any entry but a result.
    fn block(&self, target: &Target, entry: &Entry) -> AuthorBlock {
        let (context, author) = (target.context, target.author);
        let mut block = match &entry.body {
            Body::Text { role, content } => {
                AuthorBlock::text(context, author, *role, self.fitting(context, entry.pos, content))
            }
            Body::Thinking(content) => AuthorBlock {
                kind: BlockKind::Thinking,
                ..AuthorBlock::text(context, author, Role::Model, self.fitting(context, entry.pos, content))
            },
            Body::ToolCall { name, input } => {
                let size = input.to_string().len();
                let input = if size > MAX_BLOCK_BYTES {
                    serde_json::json!({"not_mirrored": self.too_large(context, entry.pos, size)})
                } else {
                    input.clone()
                };
                // The log is read after the fact: a call is not left running.
                AuthorBlock {
                    status: Status::Done,
                    ..AuthorBlock::tool_call(context, author, name.clone(), input, None)
                }
            }
            Body::ToolResult { .. } => unreachable!("a result is written with its call's block id"),
        };
        block.source = Some(entry.pos);
        block
    }

    fn fitting(&self, context: ContextId, at: SourcePos, content: &str) -> String {
        if content.len() > MAX_BLOCK_BYTES {
            self.too_large(context, at, content.len())
        } else {
            content.to_string()
        }
    }

    /// What stands where a block too large to send would be, said aloud.
    fn too_large(&self, context: ContextId, at: SourcePos, size: usize) -> String {
        let notice = format!(
            "Not mirrored: step {} of the session log holds {size} bytes, over the {MAX_BLOCK_BYTES} byte block limit.",
            at.step
        );
        self.note(context, notice.clone());
        notice
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_problem_is_reported_only_to_the_context_it_belongs_to() {
        let mirror = LogMirror::default();
        let (mine, theirs) = (ContextId::new(), ContextId::new());
        mirror.note(theirs, "theirs".into());
        assert_eq!(mirror.take_notes(mine), Vec::<String>::new());
        assert_eq!(mirror.take_notes(theirs), ["theirs"]);
    }

    #[test]
    fn a_kernel_without_log_positions_is_not_imported_into() {
        assert_eq!(cursor_of(Mirrored::UpTo(None)), Ok(None));
        let refused = cursor_of(Mirrored::Unsupported).unwrap_err();
        assert!(refused.contains("nothing was mirrored"), "{refused}");
    }
}
