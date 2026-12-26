//! MCP block and content-creation tools over the kernel block store, VFS, and CAS.

use crate::file_tools::{WorkspaceGuard, path::resolve_str};
use std::sync::Arc;

use async_trait::async_trait;
use kaijutsu_cas::FileStore;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::block_store::SharedBlockStore;
// Block edits use character offsets; byte offsets would split multibyte text.
use crate::block_tools::translate::{
    byte_to_char_offset, content_with_line_numbers, extract_lines_with_numbers, line_count,
    line_range_to_char_range, line_to_byte_offset, line_to_char_offset, splice_chars,
    validate_expected_text,
};
use kaijutsu_types::{BlockId, BlockKind, ContentType, Role, Status, KIND_NAMES, ROLE_NAMES, STATUS_NAMES};
use kaijutsu_types::ContextId;
use kaijutsu_cas::ContentStore;
use crate::execution::ExecResult;
use crate::vfs::{MountTable, VfsOps};

use super::super::context::CallContext;
use super::super::error::{McpError, McpResult};
use super::super::schema::tool_input_schema;
use super::super::server_like::{McpServerLike, ServerNotification};
use super::super::types::{InstanceId, KernelCallParams, KernelTool, KernelToolResult};
use super::adapter::from_exec_result;

// ── Typed Params (schemars-derived) ────────────────────────────────────────

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BlockCreateParams {
    /// Parent block ID for DAG relationship (omit for root).
    pub parent_id: Option<String>,
    /// Block role: user, model, system, tool, or asset.
    pub role: String,
    /// Block kind: text, thinking, tool_call, tool_result, drift, file, error, notification, resource, trace, or task.
    pub kind: String,
    /// Initial content.
    #[serde(default)]
    pub content: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BlockAppendParams {
    /// Block ID to append to.
    pub block_id: String,
    /// Content to append.
    pub content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BlockEditParams {
    /// Block ID to edit.
    pub block_id: String,
    /// List of edit operations to apply atomically.
    pub operations: Vec<EditOp>,
}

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

// `offset` and `delete_count` are char-indexed (`String::chars()`), not
// UTF-8 byte offsets.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct BlockSpliceParams {
    /// Block ID to edit.
    pub block_id: String,
    /// Zero-based char offset (Unicode scalar values, not UTF-8 bytes) where the edit begins.
    pub offset: usize,
    /// Number of chars to delete starting at `offset`.
    pub delete_count: usize,
    /// Text to insert at `offset`.
    pub insert: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BlockReadParams {
    /// Block ID to read.
    pub block_id: String,
    /// Prepend 1-indexed `N→ ` line numbers (default: true).
    #[serde(default = "default_true")]
    pub line_numbers: bool,
    /// Optional 1-indexed inclusive `[start_line, end_line]` range matching `block_read` line numbers.
    #[serde(default)]
    pub range: Option<(u32, u32)>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BlockSearchParams {
    /// Block ID to search.
    pub block_id: String,
    /// Regex or literal pattern.
    pub query: String,
    /// Lines of context before/after match.
    #[serde(default = "default_context_lines")]
    pub context_lines: u32,
    /// Maximum matches to return.
    #[serde(default = "default_max_matches")]
    pub max_matches: u32,
}

fn default_context_lines() -> u32 {
    2
}

fn default_max_matches() -> u32 {
    20
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BlockListParams {
    /// Filter by parent block ID. A malformed id is an error, not an
    /// unfiltered result.
    pub parent_id: Option<String>,
    /// Filter by block kind: text, thinking, tool_call, tool_result, drift,
    /// file, error, notification, resource, trace, task.
    pub kind: Option<String>,
    /// Filter by status: pending, running, waiting, done, error, draft.
    pub status: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BlockStatusParams {
    /// Block ID to update.
    pub block_id: String,
    /// New status: pending, running, waiting, done, or error (draft is reserved for client compose).
    pub status: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KernelSearchParams {
    /// Regex pattern to search for.
    pub query: String,
    /// Limit the search to one document. A malformed or unknown id is an
    /// error, not an empty result.
    pub document_id: Option<String>,
    /// Filter by block kind: text, thinking, tool_call, tool_result, drift,
    /// file, error, notification, resource, trace, task.
    pub kind: Option<String>,
    /// Filter by role: user, model, system, tool, asset.
    pub role: Option<String>,
    /// Number of context lines around matches.
    #[serde(default)]
    pub context_lines: u32,
    /// Maximum number of matches to return.
    pub max_matches: Option<usize>,
    /// Search all documents instead of just the current context.
    #[serde(default)]
    pub all_documents: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SvgBlockParams {
    /// SVG content (`<svg>...</svg>`).
    pub content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AbcBlockParams {
    /// ABC music notation text.
    pub content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DiffBlockParams {
    /// Unified diff text (`diff --git` / `---` / `+++` / `@@` sections).
    pub content: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ImgBlockParams {
    /// Hex-encoded CAS hash of an image already stored in the CAS.
    pub hash: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ImgBlockFromPathParams {
    /// Absolute path to an image in the mounted filesystem (e.g. /config/rc/cover.png).
    pub path: String,
}

#[derive(Debug, Serialize)]
pub struct SearchMatch {
    pub line: u32,
    pub content: String,
    /// The regex match's start, as a BYTE offset within `line`'s own text —
    /// not a block-relative offset, and not the CHARACTER offset
    /// `block_splice`'s `offset` and `block_edit`'s line-range CAS check
    /// both use. Kept for callers that already parse `line`'s text
    /// themselves; a caller composing straight into `block_splice` should
    /// use `block_char_start`/`block_char_end` instead of converting this.
    pub match_start: u32,
    /// Same units and the same caveat as `match_start` (byte offset within
    /// `line`, exclusive end).
    pub match_end: u32,
    /// The regex match's start as a block-relative CHARACTER offset — the
    /// exact unit and origin `block_splice`'s `offset` takes. Feed this
    /// straight in; no conversion needed.
    pub block_char_start: usize,
    /// The match's exclusive end in the same units. The difference between
    /// the two is `block_splice`'s `delete_count` for replacing the match
    /// in place.
    pub block_char_end: usize,
}

#[derive(Debug, Serialize)]
pub struct KernelSearchMatch {
    pub document_id: String,
    pub block_id: String,
    pub line: u32,
    pub content: String,
    pub before: Vec<String>,
    pub after: Vec<String>,
}

// ── Server ─────────────────────────────────────────────────────────────────

pub struct BlockToolsServer {
    instance_id: InstanceId,
    documents: SharedBlockStore,
    cas: Arc<FileStore>,
    vfs: Arc<MountTable>,
    /// Workspace scope for the tools that read a path.
    guard: Option<WorkspaceGuard>,
    notif_tx: broadcast::Sender<ServerNotification>,
}

impl BlockToolsServer {
    pub const INSTANCE: &'static str = "builtin.block";

    pub fn new(documents: SharedBlockStore, cas: Arc<FileStore>, vfs: Arc<MountTable>) -> Self {
        let (notif_tx, _) = broadcast::channel(16);
        let guard = documents.db().cloned().map(WorkspaceGuard::new);
        Self {
            guard,
            instance_id: InstanceId::new(Self::INSTANCE),
            documents,
            cas,
            vfs,
            notif_tx,
        }
    }
}

/// Append a finished text block at the end of the calling context's log and
/// return its key. `view_image` shares this with the block tools.
pub(super) fn append_to_context(
    documents: &SharedBlockStore,
    ctx: &CallContext,
    role: Role,
    content: &str,
    content_type: ContentType,
) -> McpResult<String> {
    let context = ctx.require_context()?;
    append_to(documents, context, ctx.inv.actor_id, role, content, content_type).map(|id| id.to_key())
}

/// The image types a tool attaches for a model: the raster formats vision
/// providers take.
pub(crate) const ATTACHABLE_IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

/// Largest image a tool attaches. Providers reject larger images.
pub(crate) const MAX_ATTACHED_IMAGE_BYTES: usize = 5 * 1024 * 1024;

/// Where a tool attaches images for the model: the CAS for the bytes, the
/// block store for the Asset image block, and the turns that deliver it
/// (`Kernel::image_store`).
#[derive(Clone)]
pub struct ImageStore {
    pub documents: SharedBlockStore,
    pub cas: Arc<FileStore>,
    pub turns: Arc<crate::runtime::turn_state::TurnState>,
}

impl ImageStore {
    /// Attach `data`, an image of type `mime`, for the model: store it in
    /// the CAS, append it to `context_id`'s log as an Asset image block
    /// performed by `actor_id`, and offer the block to the context's running
    /// turn, which delivers it after the tool's round
    /// (`docs/conversation-session.md`, "Input during a turn"). With no turn
    /// running it waits in the log for the next one. Returns the CAS hash.
    /// `Err` is why the image was refused, worded for the tool result.
    pub fn attach(
        &self,
        context_id: ContextId,
        actor_id: kaijutsu_types::PrincipalId,
        mime: &str,
        data: &[u8],
    ) -> Result<String, String> {
        if !ATTACHABLE_IMAGE_TYPES.contains(&mime) {
            return Err(format!("{mime} is not one of png, jpeg, webp, or gif"));
        }
        if data.len() > MAX_ATTACHED_IMAGE_BYTES {
            return Err(format!("{} bytes is over the {MAX_ATTACHED_IMAGE_BYTES} byte image limit", data.len()));
        }
        crate::kj::cas::validate_image_bytes(mime, data)?;
        let hash = self.cas.store(data, mime).map_err(|e| format!("CAS error: {e}"))?.to_string();
        let block = append_to(&self.documents, context_id, actor_id, Role::Asset, &hash, ContentType::Media)
            .map_err(|e| e.to_string())?;
        let input = crate::runtime::turn_state::LiveInput { block, wake: crate::runtime::turn_state::Wake::Attachment };
        self.turns.offer_input(context_id, input);
        Ok(hash)
    }
}

fn append_to(
    documents: &SharedBlockStore,
    context_id: ContextId,
    actor_id: kaijutsu_types::PrincipalId,
    role: Role,
    content: &str,
    content_type: ContentType,
) -> McpResult<BlockId> {
    if !documents.contains(context_id) {
        return Err(McpError::Protocol(format!("no document for context {}", context_id.short())));
    }

    let last_block_id = {
        let entry = documents.get(context_id);
        entry.and_then(|doc| doc.doc.blocks_ordered().last().map(|b| b.id))
    };

    documents
        .insert_block_as(
            context_id,
            None,
            last_block_id.as_ref(),
            role,
            BlockKind::Text,
            content,
            Status::Done,
            content_type,
            Some(actor_id),
        )
        .map_err(|e| McpError::Protocol(e.to_string()))
}

fn tool_def<P: JsonSchema + 'static>(
    instance: &InstanceId,
    name: &str,
    description: &str,
) -> McpResult<KernelTool> {
    Ok(KernelTool {
        instance: instance.clone(),
        name: name.to_string(),
        description: Some(description.to_string()),
        input_schema: tool_input_schema::<P>(),
    })
}

#[async_trait]
impl McpServerLike for BlockToolsServer {
    fn instance_id(&self) -> &InstanceId {
        &self.instance_id
    }

    /// The tools this instance actually offers.
    ///
    /// **Not the capability registry.** `kj block`'s write gate
    /// (`kj/block.rs`) builds a `Capability::Tool { instance: "builtin.block",
    /// tool }` and hands it to `require_cap`, which resolves it through
    /// `ContextToolBinding::allows` — a pure name match against the grants in
    /// the loadout. Neither that path nor `kj binding allow`'s
    /// `parse_capability` ever consults this list, so a gated kj verb needs
    /// its tool *name*, not a tool.
    ///
    /// `kj block reproject` is the deliberate case: it is gated on
    /// `builtin.block:block_reproject` and there is **no** `block_reproject`
    /// entry below. Reprojection re-derives a block's style spans from stored
    /// provenance (docs/ansi-and-beyond.md) — occasional, deliberate, done
    /// after a parser upgrade — which is the "kj is good enough for admin-like
    /// stuff" side of the line in CLAUDE.md, not a chatty path a model drives.
    /// Adding a tool here would mean a second implementation of the
    /// content-diverged guard, and two copies of a rule is how it drifts. If a
    /// model surface for it is ever wanted, factor the kj implementation into
    /// a shared helper first; do not re-derive it.
    async fn list_tools(&self, _ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
        Ok(vec![
            tool_def::<BlockCreateParams>(&self.instance_id, "block_create", "Create a new block in the current context with role, kind, and optional content.")?,
            tool_def::<BlockAppendParams>(&self.instance_id, "block_append", "Append text to an existing block.")?,
            tool_def::<BlockEditParams>(&self.instance_id, "block_edit", "Edit block content atomically with 1-indexed line operations (`insert`, `delete`, `replace`). Ranges are inclusive (`start_line..=end_line`).")?,
            tool_def::<BlockSpliceParams>(&self.instance_id, "block_splice", "Edit a block by 0-based whole-block `char` (Unicode scalar) offsets (`offset`, `delete_count`), not the line-relative byte offsets `block_search` reports.")?,
            tool_def::<BlockReadParams>(&self.instance_id, "block_read", "Read block content with 1-indexed line numbers and optional 1-indexed inclusive `range` (`[start_line, end_line]`).")?,
            tool_def::<BlockSearchParams>(&self.instance_id, "block_search", "Search within a block using regex or literal patterns. Returns 1-indexed `line`, line-relative byte offsets (`match_start`/`match_end`), and whole-block 0-based `char` offsets (`block_char_start`/`block_char_end`) for `block_splice`.")?,
            tool_def::<BlockListParams>(&self.instance_id, "block_list", "List non-draft blocks across loaded kernel documents with optional `parent_id`, `kind`, and `status` filters.")?,
            tool_def::<BlockStatusParams>(&self.instance_id, "block_status", "Set a block's status (`pending`, `running`, `waiting`, `done`, or `error`).")?,
            tool_def::<KernelSearchParams>(&self.instance_id, "kernel_search", "Search across blocks using regex with optional document, kind, and role filters. Returns 1-indexed `line` numbers.")?,
            tool_def::<SvgBlockParams>(&self.instance_id, "svg_block", "Append an SVG block to the current context. Renders as vector graphics inline.")?,
            tool_def::<AbcBlockParams>(&self.instance_id, "abc_block", "Append an ABC music notation block. Validates parse; renders as sheet music inline.")?,
            tool_def::<DiffBlockParams>(&self.instance_id, "diff_block", "Append a unified-diff block to the current context. Validates the diff parses strictly; renders as a diff view inline.")?,
            tool_def::<ImgBlockParams>(&self.instance_id, "img_block", "Append an image block referencing content already in the CAS by hash. Refuses a hash that is missing from the CAS or whose recorded type is not a raster image.")?,
            tool_def::<ImgBlockFromPathParams>(&self.instance_id, "img_block_from_path", "Read an image from the mounted filesystem, store it in the CAS, and append an image block. A relative path resolves against the working directory.")?,
        ])
    }

    async fn call_tool(
        &self,
        params: KernelCallParams,
        ctx: &CallContext,
        _cancel: CancellationToken,
    ) -> McpResult<KernelToolResult> {
        let tool_ctx = ctx.clone();

        let exec = match params.tool.as_str() {
            "block_create" => {
                let p: BlockCreateParams = serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                let role = self.parse_role(&p.role)?;
                let kind = self.parse_kind(&p.kind)?;
                let content = p.content.unwrap_or_default();
                let parent_id = p.parent_id.as_ref().map(|s| self.parse_block_id(s)).transpose()?;
                let context_id = tool_ctx.require_context()?;

                if !self.documents.contains(context_id) {
                    return Err(McpError::Protocol(format!("no document for context {}", context_id.short())));
                }

                let block_id = self.documents
                    .insert_block_as(
                        context_id,
                        parent_id.as_ref(),
                        None,
                        role,
                        kind,
                        &content,
                        Status::Done,
                        ContentType::Plain,
                        Some(tool_ctx.inv.actor_id),
                    )
                    .map_err(|e| McpError::Protocol(e.to_string()))?;

                let version = self.documents.get(context_id).map(|c| c.version()).unwrap_or(0);
                let res_json = serde_json::json!({
                    "block_id": block_id.to_key(),
                    "version": version
                });
                ExecResult::success(res_json.to_string())
            }
            "block_append" => {
                let p: BlockAppendParams = serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                let block_id = self.parse_block_id(&p.block_id)?;
                let context_id = tool_ctx.require_context()?;

                if !self.documents.contains(context_id) {
                    return Err(McpError::Protocol(format!("no document for context {}", context_id.short())));
                }

                let char_offset = {
                    let entry = self.documents
                        .get(context_id)
                        .ok_or_else(|| McpError::Protocol(format!("document not found for context {}", context_id.short())))?;

                    let snapshot = entry
                        .doc
                        .get_block_snapshot(&block_id)
                        .ok_or_else(|| McpError::Protocol(format!("block not found: {}", p.block_id)))?;

                    snapshot.content.chars().count()
                };

                self.documents
                    .edit_text_as(context_id, &block_id, char_offset, &p.content, 0, Some(tool_ctx.inv.actor_id))
                    .map_err(|e| McpError::Protocol(e.to_string()))?;

                let version = self.documents.get(context_id).map(|c| c.version()).unwrap_or(0);
                let res_json = serde_json::json!({
                    "block_id": p.block_id,
                    "version": version
                });
                ExecResult::success(res_json.to_string())
            }
            "block_edit" => {
                let p: BlockEditParams = serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                let (context_id, block_id) = self.find_block(&p.block_id)?;

                let original = self.documents
                    .get(context_id)
                    .and_then(|entry| {
                        entry
                            .doc
                            .get_block_snapshot(&block_id)
                            .map(|s| s.content.clone())
                    })
                    .ok_or_else(|| McpError::Protocol(format!("block not found: {}", p.block_id)))?;

                // Validate and fold the whole batch against progressively
                // updated text, in memory, before touching the store: op N's
                // line numbers and CAS check apply to the text as ops
                // 0..N-1 would leave it, and a failure here must not have
                // mutated anything, since nothing has been written yet.
                let mut working = original.clone();
                for (idx, op) in p.operations.iter().enumerate() {
                    working = Self::simulate_edit_op(&working, op)
                        .map_err(|e| McpError::Protocol(format!("edit error at op {}: {}", idx, e)))?;
                }

                // Commit the whole batch as one mutation and one event. The
                // store compares against `original` inside that mutation, so
                // text written since the snapshot is never overwritten.
                if working != original {
                    self.documents
                        .replace_text_if_unchanged_as(context_id, &block_id, &original, &working, Some(tool_ctx.inv.actor_id))
                        .map_err(|e| McpError::Protocol(e.to_string()))?;
                }

                let version = self.documents.get(context_id).map(|c| c.version()).unwrap_or(0);
                let res_json = serde_json::json!({
                    "version": version
                });
                ExecResult::success(res_json.to_string())
            }
            "block_splice" => {
                let p: BlockSpliceParams = serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                let (context_id, block_id) = self.find_block(&p.block_id)?;
                let insert = p.insert.unwrap_or_default();

                self.documents
                    .edit_text_as(
                        context_id,
                        &block_id,
                        p.offset,
                        &insert,
                        p.delete_count,
                        Some(tool_ctx.inv.actor_id),
                    )
                    .map_err(|e| McpError::Protocol(e.to_string()))?;

                let version = self.documents.get(context_id).map(|c| c.version()).unwrap_or(0);
                let res_json = serde_json::json!({
                    "version": version
                });
                ExecResult::success(res_json.to_string())
            }
            "block_read" => {
                let p: BlockReadParams = serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                let (context_id, block_id) = self.find_block(&p.block_id)?;

                let entry = self.documents
                    .get(context_id)
                    .ok_or_else(|| McpError::Protocol("document not found".into()))?;

                let snapshot = entry
                    .doc
                    .get_block_snapshot(&block_id)
                    .ok_or_else(|| McpError::Protocol(format!("block not found: {}", p.block_id)))?;

                let content = &snapshot.content;
                let total_lines = line_count(content);

                let formatted_content = if let Some((start, end)) = p.range {
                    if start == 0 || end == 0 {
                        return Err(McpError::Protocol(
                            "block_read: line numbers are 1-indexed (got 0)".to_string(),
                        ));
                    }
                    if end < start {
                        return Err(McpError::Protocol(format!(
                            "block_read: range end ({end}) must be >= start ({start})"
                        )));
                    }
                    if p.line_numbers {
                        extract_lines_with_numbers(content, start, end)
                    } else {
                        let start_idx = (start - 1) as usize;
                        let count = (end - start + 1) as usize;
                        content
                            .lines()
                            .skip(start_idx)
                            .take(count)
                            .collect::<Vec<_>>()
                            .join("\n")
                    }
                } else if p.line_numbers {
                    content_with_line_numbers(content)
                } else {
                    content.clone()
                };

                let res_json = serde_json::json!({
                    "content": formatted_content,
                    "role": format!("{:?}", snapshot.role).to_lowercase(),
                    "kind": format!("{:?}", snapshot.kind).to_lowercase(),
                    "status": format!("{:?}", snapshot.status).to_lowercase(),
                    "version": entry.version(),
                    "line_count": total_lines,
                    "metadata": {
                        "tool_name": snapshot.tool_name,
                        "tool_call_id": snapshot.tool_call_id,
                        "is_error": snapshot.is_error,
                    }
                });
                ExecResult::success(res_json.to_string())
            }
            "block_search" => {
                let p: BlockSearchParams = serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                let (context_id, block_id) = self.find_block(&p.block_id)?;

                let entry = self.documents
                    .get(context_id)
                    .ok_or_else(|| McpError::Protocol("document not found".into()))?;

                let snapshot = entry
                    .doc
                    .get_block_snapshot(&block_id)
                    .ok_or_else(|| McpError::Protocol(format!("block not found: {}", p.block_id)))?;

                let content = &snapshot.content;
                let lines: Vec<&str> = content.lines().collect();

                let regex = regex::Regex::new(&p.query)
                    .or_else(|_| regex::Regex::new(&regex::escape(&p.query)))
                    .map_err(|e| McpError::Protocol(format!("Invalid regex: {}", e)))?;

                let mut search_matches = Vec::new();
                let total_lines = lines.len() as u32;

                for (line_num, line) in lines.iter().enumerate() {
                    if search_matches.len() >= p.max_matches as usize {
                        break;
                    }

                    let one_based_line = line_num as u32 + 1;
                    let line_byte_start = line_to_byte_offset(content, one_based_line)
                        .map_err(|e| McpError::Protocol(format!("block_search: {e}")))?;

                    for cap in regex.find_iter(line) {
                        if search_matches.len() >= p.max_matches as usize {
                            break;
                        }

                        let ctx_start = one_based_line.saturating_sub(p.context_lines).max(1);
                        let ctx_end = (one_based_line + p.context_lines).min(total_lines);

                        let context_content = extract_lines_with_numbers(content, ctx_start, ctx_end);

                        // Project the line-relative BYTE match range into a
                        // whole-block char range: multibyte text earlier
                        // in the block (or earlier in this same line) makes
                        // byte and char counts diverge, and `block_splice`
                        // only accepts chars.
                        let block_char_start =
                            byte_to_char_offset(content, line_byte_start + cap.start());
                        let block_char_end =
                            byte_to_char_offset(content, line_byte_start + cap.end());

                        search_matches.push(SearchMatch {
                            line: one_based_line,
                            content: context_content,
                            match_start: cap.start() as u32,
                            match_end: cap.end() as u32,
                            block_char_start,
                            block_char_end,
                        });
                    }
                }

                let res_json = serde_json::json!({
                    "matches": search_matches,
                    "total_matches": search_matches.len()
                });
                ExecResult::success(res_json.to_string())
            }
            "block_list" => {
                let p: BlockListParams = serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                // `.transpose()?`, not `.ok()`: an unparseable filter is an
                // error, never a silently dropped filter. Dropping one fails
                // in the worst direction — the caller gets MORE blocks than it
                // asked for, with no signal that its filter did nothing.
                let kind_filter = p.kind.as_ref().map(|k| self.parse_kind(k)).transpose()?;
                let status_filter = p
                    .status
                    .as_ref()
                    .map(|s| self.parse_status(s))
                    .transpose()?;
                let parent_id_filter = p
                    .parent_id
                    .as_ref()
                    .map(|s| self.parse_block_id(s))
                    .transpose()?;

                let mut blocks = Vec::new();
                let context_ids = self.documents.list_ids();
                for context_id in context_ids {
                    if let Ok(visible) = self.documents.non_draft_snapshots(context_id) {
                        for snapshot in visible {
                            if let Some(ref parent_id) = parent_id_filter
                                && snapshot.parent_id.as_ref() != Some(parent_id)
                            {
                                continue;
                            }
                            if let Some(kind) = kind_filter
                                && snapshot.kind != kind
                            {
                                continue;
                            }
                            if let Some(status) = status_filter
                                && snapshot.status != status
                            {
                                continue;
                            }

                            // `preview` is a content truncation; `summary` is
                            // the kernel-derived line a settled Thinking
                            // block carries, null when there is none.
                            let preview = if snapshot.content.chars().count() > 100 {
                                let truncated: String = snapshot.content.chars().take(100).collect();
                                format!("{}... ({} lines)", truncated, line_count(&snapshot.content))
                            } else {
                                snapshot.content.clone()
                            };

                            blocks.push(serde_json::json!({
                                "block_id": snapshot.id.to_key(),
                                "parent_id": snapshot.parent_id.as_ref().map(|id| id.to_key()),
                                "role": format!("{:?}", snapshot.role).to_lowercase(),
                                "kind": format!("{:?}", snapshot.kind).to_lowercase(),
                                "status": format!("{:?}", snapshot.status).to_lowercase(),
                                "preview": preview,
                                "summary": snapshot.summary,
                                "version": self.documents.version(context_id).unwrap_or_default(),
                            }));
                        }
                    }
                }

                let res_json = serde_json::json!({
                    "blocks": blocks,
                    "count": blocks.len()
                });
                ExecResult::success(res_json.to_string())
            }
            "block_status" => {
                let p: BlockStatusParams = serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                let (context_id, block_id) = self.find_block(&p.block_id)?;
                let status = self.parse_status(&p.status)?;
                if status == Status::Draft {
                    return Err(McpError::Protocol("draft is reserved for client compose".into()));
                }

                self.documents
                    .set_status(context_id, &block_id, status)
                    .map_err(|e| McpError::Protocol(e.to_string()))?;

                let version = self.documents.get(context_id).map(|c| c.version()).unwrap_or(0);
                let res_json = serde_json::json!({
                    "version": version
                });
                ExecResult::success(res_json.to_string())
            }
            "kernel_search" => {
                let p: KernelSearchParams = serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                let regex = regex::Regex::new(&p.query)
                    .map_err(|e| McpError::Protocol(format!("Invalid regex: {}", e)))?;

                let kind_filter = p.kind.as_ref().map(|k| self.parse_kind(k)).transpose()?;
                let role_filter = p.role.as_ref().map(|r| self.parse_role(r)).transpose()?;

                let max_matches = p.max_matches.unwrap_or(100);
                let mut search_matches = Vec::new();

                // A named document that cannot be searched is an error, not
                // an empty result. Collapsing it to `vec![]` reported "no
                // matches" for a document the caller never actually searched,
                // and the two facts stay separate here because a caller acts
                // on them differently: a malformed id is the caller's typo, a
                // missing document is a context that is gone.
                let context_ids: Vec<ContextId> = if let Some(ref doc_id_str) = p.document_id {
                    let ctx = ContextId::parse(doc_id_str).map_err(|_| {
                        McpError::Protocol(format!(
                            "document_id `{doc_id_str}` is not a valid context id; nothing was searched"
                        ))
                    })?;
                    if !self.documents.contains(ctx) {
                        return Err(McpError::Protocol(format!(
                            "no document {doc_id_str}; nothing was searched"
                        )));
                    }
                    vec![ctx]
                } else if p.all_documents {
                    self.documents.list_ids()
                } else {
                    vec![tool_ctx.require_context()?]
                };

                // A document that cannot be read is reported, never dropped
                // in silence: "no matches" and "no matches, and two documents
                // could not be read" are different answers. Loud but not
                // fatal during search: one unreadable document must not hide
                // every other hit.
                // A single named `document_id` never reaches this, having
                // already been resolved to an error above.
                let mut unreadable: Vec<String> = Vec::new();
                'outer: for context_id in context_ids {
                    let snapshots = match self.documents.non_draft_snapshots(context_id) {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::warn!(
                                context_id = %context_id.to_hex(),
                                error = %e,
                                "kernel_search: could not read a document; \
                                 reporting it as unreadable rather than skipping it"
                            );
                            unreadable.push(context_id.to_hex());
                            continue;
                        }
                    };

                    for snapshot in snapshots {
                        if let Some(ref kind) = kind_filter
                            && snapshot.kind != *kind
                        {
                            continue;
                        }
                        if let Some(ref role) = role_filter
                            && snapshot.role != *role
                        {
                            continue;
                        }

                        let lines: Vec<&str> = snapshot.content.lines().collect();
                        for (line_idx, line) in lines.iter().enumerate() {
                            if regex.is_match(line) {
                                let before: Vec<String> = (0..p.context_lines as usize)
                                    .filter_map(|i| {
                                        if line_idx > i {
                                            Some(lines[line_idx - i - 1].to_string())
                                        } else {
                                            None
                                        }
                                    })
                                    .collect::<Vec<_>>()
                                    .into_iter()
                                    .rev()
                                    .collect();

                                let after: Vec<String> = (1..=p.context_lines as usize)
                                    .filter_map(|i| lines.get(line_idx + i).map(|s| s.to_string()))
                                    .collect();

                                search_matches.push(KernelSearchMatch {
                                    document_id: context_id.to_hex(),
                                    block_id: snapshot.id.to_key(),
                                    line: line_idx as u32 + 1,
                                    content: line.to_string(),
                                    before,
                                    after,
                                });

                                if search_matches.len() >= max_matches {
                                    break 'outer;
                                }
                            }
                        }
                    }
                }

                let res_json = serde_json::json!({
                    "matches": search_matches,
                    "total": search_matches.len(),
                    "truncated": search_matches.len() >= max_matches,
                    "unreadable": unreadable
                });
                ExecResult::success(res_json.to_string())
            }
            "svg_block" => {
                let p: SvgBlockParams = serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                let key = self.append_block(&tool_ctx, Role::Tool, &p.content, ContentType::Svg)?;
                let res_json = serde_json::json!({ "block_id": key });
                ExecResult::success(res_json.to_string())
            }
            "abc_block" => {
                let p: AbcBlockParams = serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;

                let parse = kaijutsu_abc::parse_with_mode(&p.content, kaijutsu_abc::ParseMode::Strict);
                if parse.has_errors() {
                    let errs: Vec<_> = parse.errors().map(|e| e.message.clone()).collect();
                    return Ok(from_exec_result(ExecResult::failure(
                        1,
                        format!("ABC parse error: {}", errs.join("; ")),
                    )));
                }

                let key = self.append_block(&tool_ctx, Role::Tool, &p.content, ContentType::Abc)?;
                let res_json = serde_json::json!({ "block_id": key });
                ExecResult::success(res_json.to_string())
            }
            "diff_block" => {
                let p: DiffBlockParams = serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;

                // Validate before storing, the abc_block pattern. A block that
                // *declares* itself a diff but holds text the dialect rejects
                // is worse than no block: the viewer has to render an error
                // state and a model reads a patch that cannot be applied. The
                // parser is strict on purpose and never silently skips a
                // section, so a failure here is real.
                if let Err(e) = kaijutsu_diff::parse(&p.content) {
                    return Ok(from_exec_result(ExecResult::failure(
                        1,
                        format!("diff parse error: {e}"),
                    )));
                }

                let key = self.append_block(&tool_ctx, Role::Tool, &p.content, ContentType::Diff)?;
                let res_json = serde_json::json!({ "block_id": key });
                ExecResult::success(res_json.to_string())
            }
            "img_block" => {
                let p: ImgBlockParams = serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;

                let hash = match p.hash.parse::<kaijutsu_cas::ContentHash>() {
                    Ok(h) => h,
                    Err(_) => {
                        return Ok(from_exec_result(ExecResult::failure(1, format!("invalid hash: {}", p.hash))));
                    }
                };

                // A well-formed hash says nothing about what the CAS actually
                // holds under it. Read back the type recorded at store time
                // (`ContentStore::inspect`, the same lookup `kj cas info`
                // uses) and refuse anything that is not a raster image
                // rather than label arbitrary bytes `ContentType::Media`.
                let reference = self
                    .cas
                    .inspect(&hash)
                    .map_err(|e| McpError::Protocol(format!("CAS error: {e}")))?;
                let reference = match reference {
                    Some(r) => r,
                    None => {
                        return Ok(from_exec_result(ExecResult::failure(
                            1,
                            format!("not found in CAS: {}", p.hash),
                        )));
                    }
                };
                if ContentType::from_mime(&reference.mime_type) != ContentType::Media
                    || !reference.mime_type.starts_with("image/")
                {
                    return Ok(from_exec_result(ExecResult::failure(
                        1,
                        format!(
                            "{} is recorded in the CAS as '{}', not an image",
                            p.hash, reference.mime_type
                        ),
                    )));
                }

                let key = self.append_block(&tool_ctx, Role::Asset, &p.hash, ContentType::Media)?;
                let res_json = serde_json::json!({ "block_id": key });
                ExecResult::success(res_json.to_string())
            }
            "img_block_from_path" => {
                let p: ImgBlockFromPathParams = serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;

                let Some(cwd) = tool_ctx.cwd.as_deref() else {
                    return Ok(from_exec_result(super::file::refuse_missing_cwd(&params.tool)));
                };
                let path = resolve_str(cwd, &p.path).map_err(|e| McpError::Protocol(e.to_string()))?;
                if let Some(ref guard) = self.guard
                    && let Err(denied) = guard.check_read(&tool_ctx, &path)
                {
                    return Ok(from_exec_result(denied));
                }

                let data = match self.vfs.read_all(std::path::Path::new(&path)).await {
                    Ok(d) => d,
                    Err(e) => {
                        return Ok(from_exec_result(ExecResult::failure(
                            1,
                            format!("read error {}: {}", path, e),
                        )));
                    }
                };

                let mime = crate::kj::cas::mime_from_extension(&path);
                if let Err(e) = crate::kj::cas::validate_image_bytes(mime, &data) {
                    return Ok(from_exec_result(ExecResult::failure(1, format!("{}: {}", path, e))));
                }
                let hash = self.cas.store(&data, mime).map_err(|e| McpError::Protocol(format!("CAS error: {e}")))?;
                let hash_str = hash.to_string();

                let key = self.append_block(&tool_ctx, Role::Asset, &hash_str, ContentType::Media)?;
                let res_json = serde_json::json!({ "block_id": key });
                ExecResult::success(res_json.to_string())
            }
            other => {
                return Err(McpError::ToolNotFound {
                    instance: self.instance_id.clone(),
                    tool: other.to_string(),
                });
            }
        };

        Ok(from_exec_result(exec))
    }

    fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
        self.notif_tx.subscribe()
    }
}

impl BlockToolsServer {
    fn parse_block_id(&self, s: &str) -> McpResult<BlockId> {
        BlockId::from_key(s)
            .ok_or_else(|| McpError::Protocol(format!("invalid block_id format: {}", s)))
    }

    /// Delegates to `Role::from_str`, for the reason `parse_status` gives:
    /// a second table accepts a different set of names than `kj` does for the
    /// same field. It also already accepted `asset`, which the table here did
    /// not — so an MCP client could not filter for a role `kj` could.
    fn parse_role(&self, s: &str) -> McpResult<Role> {
        Role::from_str(s).ok_or_else(|| {
            McpError::Protocol(format!("invalid role: {s} (expected {ROLE_NAMES})"))
        })
    }

    /// Delegates to `BlockKind::from_str`, which knows all eleven kinds. The
    /// table this replaced knew four, so `drift`, `file`, `error`,
    /// `notification`, `resource`, `trace` and `task` were unfilterable from
    /// MCP while `kj block list` filtered them fine.
    fn parse_kind(&self, s: &str) -> McpResult<BlockKind> {
        BlockKind::from_str(s).ok_or_else(|| {
            McpError::Protocol(format!("invalid kind: {s} (expected {KIND_NAMES})"))
        })
    }

    /// Delegates to `Status::from_str`, which owns the synonym set
    /// (active→running, complete/completed→done) and is case-insensitive.
    /// A second hand-written table here would accept a different set of
    /// names than `kj block status` does, for the same field.
    fn parse_status(&self, s: &str) -> McpResult<Status> {
        Status::from_str(s).ok_or_else(|| {
            McpError::Protocol(format!(
                "invalid status: {s} (expected {STATUS_NAMES})"
            ))
        })
    }

    fn find_block(&self, block_id_str: &str) -> McpResult<(ContextId, BlockId)> {
        let block_id = self.parse_block_id(block_id_str)?;
        let context_id = block_id.context_id;

        // A draft, and a held console drift's body, read as a block that is not there.
        if self.documents.get_non_draft_snapshot(context_id, &block_id).ok().flatten().is_some() {
            return Ok((context_id, block_id));
        }
        Err(McpError::Protocol(format!("block not found: {}", block_id_str)))
    }

    fn append_block(
        &self,
        ctx: &CallContext,
        role: Role,
        content: &str,
        content_type: ContentType,
    ) -> McpResult<String> {
        append_to_context(&self.documents, ctx, role, content, content_type)
    }

    /// Applies one line-based edit operation to `content` in memory,
    /// returning the resulting text. `block_edit` folds a whole batch
    /// through this, op by op, before any operation touches the store: each
    /// op's line numbers and CAS check (`expected_text`) are checked against
    /// the text as the PRECEDING ops in the same batch would leave it, never
    /// against a stale snapshot from before the batch started.
    fn simulate_edit_op(content: &str, op: &EditOp) -> crate::block_tools::Result<String> {
        match op {
            EditOp::Insert {
                line,
                content: text,
            } => {
                let pos = line_to_char_offset(content, *line)?;
                let text_with_newline = if text.ends_with('\n') || content.is_empty() {
                    text.clone()
                } else {
                    format!("{}\n", text)
                };
                Ok(splice_chars(content, pos, &text_with_newline, 0))
            }
            EditOp::Delete {
                start_line,
                end_line,
            } => {
                let (start, end) = line_range_to_char_range(content, *start_line, *end_line)?;
                if start < end {
                    Ok(splice_chars(content, start, "", end - start))
                } else {
                    Ok(content.to_string())
                }
            }
            EditOp::Replace {
                start_line,
                end_line,
                content: text,
                expected_text,
            } => {
                if let Some(expected) = expected_text {
                    validate_expected_text(content, *start_line, *end_line, expected)?;
                }

                let (start, end) = line_range_to_char_range(content, *start_line, *end_line)?;
                let text_with_newline = if text.ends_with('\n') || text.is_empty() {
                    text.clone()
                } else {
                    format!("{}\n", text)
                };
                Ok(splice_chars(content, start, &text_with_newline, end - start))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block_store::{shared_block_store_with_db, DocumentKind};
    use crate::kernel_db::{DocumentRow, KernelDb};
    use crate::mcp::{Broker, InstancePolicy, ToolContent};
    use crate::vfs::{MountTable, VfsOps};
    use crate::vfs::backends::MemoryBackend;
    use kaijutsu_cas::FileStore;
    use kaijutsu_types::{now_millis, PrincipalId};

    async fn setup() -> (Arc<Broker>, CallContext, Arc<parking_lot::Mutex<KernelDb>>, SharedBlockStore) {
        let db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
        let creator = PrincipalId::new();
        let ws_id = {
            let g = db.lock();
            g.get_or_create_default_workspace(creator).unwrap()
        };
        let store = shared_block_store_with_db(db.clone(), ws_id, creator);

        let mut ctx = CallContext::test().with_cwd("/");
        ctx.inv.principal_id = creator;
        {
            let g = db.lock();
            g.insert_document(&DocumentRow {
                document_id: ctx.inv.context_id.unwrap(),
                workspace_id: ws_id,
                doc_kind: DocumentKind::File,
                language: None,
                path: None,
                created_at: now_millis() as i64,
                created_by: creator,
            })
            .unwrap();
        }
        store
            .create_document(ctx.inv.context_id.unwrap(), DocumentKind::File, None)
            .unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let cas = Arc::new(FileStore::at_path(tmp.path().join("cas")));
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/images", MemoryBackend::new()).await;
        vfs.write_all(std::path::Path::new("/images/pixel.png"), MOUNTED_PNG)
            .await
            .unwrap();
        for path in ["/images/fake.png", "/images/notes.txt"] {
            vfs.write_all(std::path::Path::new(path), b"plain text").await.unwrap();
        }
        let server = Arc::new(BlockToolsServer::new(store.clone(), cas, vfs));
        let broker = Arc::new(Broker::new());
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();
        std::mem::forget(tmp);
        (broker, ctx, db, store)
    }

    async fn call(broker: &Broker, ctx: &CallContext, tool: &str, args: serde_json::Value) -> KernelToolResult {
        broker
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new(BlockToolsServer::INSTANCE),
                    tool: tool.to_string(),
                    arguments: args,
                },
                ctx,
                CancellationToken::new(),
            )
            .await
            .unwrap()
    }

    async fn call_res(broker: &Broker, ctx: &CallContext, tool: &str, args: serde_json::Value) -> McpResult<KernelToolResult> {
        broker
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new(BlockToolsServer::INSTANCE),
                    tool: tool.to_string(),
                    arguments: args,
                },
                ctx,
                CancellationToken::new(),
            )
            .await
    }

    fn text_of(r: &KernelToolResult) -> String {
        match r.content.first() {
            Some(ToolContent::Text(s)) => s.clone(),
            other => panic!("expected text content, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn generic_tools_cannot_reach_compose_drafts() {
        let (broker, ctx, _db, store) = setup().await;
        let draft = store.edit_draft(ctx.inv.context_id.unwrap(), ctx.inv.principal_id, 0, "unfinished-secret", 0).unwrap();
        for (tool, args) in [
            ("block_read", serde_json::json!({"block_id": draft.to_key()})),
            ("block_status", serde_json::json!({"block_id": draft.to_key(), "status": "done"})),
            ("block_splice", serde_json::json!({"block_id": draft.to_key(), "offset": 0, "delete_count": 1, "insert": "x"})),
        ] {
            let result = call_res(&broker, &ctx, tool, args).await;
            assert!(result.is_err() || result.as_ref().unwrap().is_error, "{tool}: {result:?}");
        }
        for (tool, args) in [
            ("block_list", serde_json::json!({})),
            ("kernel_search", serde_json::json!({"query": "unfinished-secret"})),
        ] {
            let result = call(&broker, &ctx, tool, args).await;
            assert!(!text_of(&result).contains("unfinished-secret"), "{tool}: {result:?}");
            assert!(!text_of(&result).contains(&draft.to_key()), "{tool}: {result:?}");
        }
        assert_eq!(store.draft_block(ctx.inv.context_id.unwrap(), ctx.inv.principal_id).unwrap().unwrap().content, "unfinished-secret");
        store.submit_draft(ctx.inv.context_id.unwrap(), ctx.inv.principal_id, None).unwrap();
        let result = call_res(&broker, &ctx, "block_status", serde_json::json!({
            "block_id": draft.to_key(), "status": "draft"
        })).await;
        assert!(result.is_err() || result.as_ref().unwrap().is_error);
        let tmp = tempfile::tempdir().unwrap();
        let server = BlockToolsServer::new(
            store,
            Arc::new(FileStore::at_path(tmp.path().join("cas"))),
            Arc::new(MountTable::new()),
        );
        let tools = server.list_tools(&ctx).await.unwrap();
        let status = tools.iter().find(|tool| tool.name == "block_status").unwrap();
        println!("{status:?}");
    }

    #[tokio::test]
    async fn block_create_via_broker() {
        let (broker, ctx, _db, _store) = setup().await;
        let result = call(
            &broker,
            &ctx,
            "block_create",
            serde_json::json!({
                "role": "user",
                "kind": "text",
                "content": "hello from mcp broker",
            }),
        )
        .await;

        assert!(!result.is_error, "unexpected error: {:?}", result.content);
        assert!(matches!(result.content.first(), Some(ToolContent::Text(_))));
    }

    #[tokio::test]
    async fn list_tools_exposes_all_fourteen() {
        let (broker, ctx, _db, _store) = setup().await;
        let visible = {
            let mut binding = crate::mcp::ContextToolBinding::new();
            binding.allow(InstanceId::new(BlockToolsServer::INSTANCE));
            broker.set_binding(ctx.inv.context_id.unwrap(), binding).await.unwrap();
            broker.list_visible_tools(ctx.inv.context_id.unwrap(), &ctx).await.unwrap()
        };
        let names: Vec<_> = visible.iter().map(|(n, _)| n.as_str()).collect();
        for expected in [
            "block_create",
            "block_append",
            "block_edit",
            "block_splice",
            "block_read",
            "block_search",
            "block_list",
            "block_status",
            "kernel_search",
            "svg_block",
            "abc_block",
            "diff_block",
            "img_block",
            "img_block_from_path",
        ] {
            assert!(names.contains(&expected), "missing {}", expected);
        }
    }

    #[tokio::test]
    async fn test_block_append_persists_to_db() {
        let (broker, ctx, db, store) = setup().await;

        // Create a block (this journals ops via insert_block_as)
        let create_res = call(
            &broker,
            &ctx,
            "block_create",
            serde_json::json!({
                "role": "user",
                "kind": "text",
                "content": "hello",
            }),
        )
        .await;
        assert!(!create_res.is_error);

        // Verify creation was persisted (journal_op writes to oplog)
        {
            let db_guard = db.lock();
            let entries = db_guard.load_oplog_since(ctx.inv.context_id.unwrap(), 0).unwrap();
            assert!(
                !entries.is_empty(),
                "block_create should journal ops to the oplog"
            );
        }

        let response: serde_json::Value = serde_json::from_str(&text_of(&create_res)).unwrap();
        let block_key = response["block_id"].as_str().unwrap();

        let append_res = call(
            &broker,
            &ctx,
            "block_append",
            serde_json::json!({
                "block_id": block_key,
                "content": " world",
            }),
        )
        .await;
        assert!(!append_res.is_error, "append failed: {}", text_of(&append_res));

        // In-memory store has the append
        assert_eq!(store.get_content(ctx.inv.context_id.unwrap()).unwrap(), "hello world");

        // append should journal each op, so the oplog should have more entries.
        let db_guard = db.lock();
        let entries = db_guard.load_oplog_since(ctx.inv.context_id.unwrap(), 0).unwrap();
        assert!(
            entries.len() >= 2,
            "block_append should journal ops to the oplog, got {} entries",
            entries.len(),
        );
    }

    #[tokio::test]
    async fn test_block_create() {
        let (broker, ctx, _db, _store) = setup().await;
        let res = call(
            &broker,
            &ctx,
            "block_create",
            serde_json::json!({
                "role": "user",
                "kind": "text",
                "content": "hello world",
            }),
        )
        .await;
        assert!(!res.is_error);
        let response: serde_json::Value = serde_json::from_str(&text_of(&res)).unwrap();
        assert!(response["block_id"].is_string());
        assert!(response["version"].is_u64());
    }

    /// The PNG signature followed by filler: enough for header sniffing.
    const MOUNTED_PNG: &[u8] = b"\x89PNG\r\n\x1a\nmounted-image";

    #[tokio::test]
    async fn img_block_from_path_refuses_bytes_that_are_not_the_named_image_type() {
        let (broker, ctx, _db, store) = setup().await;
        let before = store.block_snapshots(ctx.inv.context_id.unwrap()).unwrap().len();

        for path in ["/images/fake.png", "/images/notes.txt"] {
            let result = call(&broker, &ctx, "img_block_from_path", serde_json::json!({ "path": path })).await;
            assert!(result.is_error, "{path} must be refused: {}", text_of(&result));
        }
        assert_eq!(store.block_snapshots(ctx.inv.context_id.unwrap()).unwrap().len(), before, "a refused import appends no block");
    }

    #[tokio::test]
    async fn img_block_from_path_reads_a_mounted_image_not_the_host() {
        let (broker, ctx, _db, store) = setup().await;

        let result = call(
            &broker,
            &ctx,
            "img_block_from_path",
            serde_json::json!({ "path": "/images/pixel.png" }),
        )
        .await;

        assert!(!result.is_error, "mounted image failed: {}", text_of(&result));
        let response: serde_json::Value = serde_json::from_str(&text_of(&result)).unwrap();
        let block = kaijutsu_types::BlockId::from_key(response["block_id"].as_str().unwrap()).unwrap();
        let snapshot = store.get_block_snapshot(ctx.inv.context_id.unwrap(), &block).unwrap().unwrap();
        assert_eq!(snapshot.role, Role::Asset);
        assert_eq!(snapshot.content_type, ContentType::Media);
        assert_eq!(
            snapshot.content,
            kaijutsu_cas::ContentHash::from_data(MOUNTED_PNG).to_string(),
            "the asset must hold the mounted bytes' CAS hash"
        );
    }

    /// The image import reads a path, so the workspace guard covers it and a
    /// relative path resolves against the working directory.
    #[tokio::test]
    async fn img_block_from_path_resolves_cwd_and_honors_the_workspace() {
        let (broker, ctx, db, store) = setup().await;
        let context = ctx.inv.context_id.unwrap();
        let in_images = ctx.clone().with_cwd("/images");

        let relative = call(&broker, &in_images, "img_block_from_path", serde_json::json!({ "path": "pixel.png" })).await;
        assert!(!relative.is_error, "{}", text_of(&relative));
        let before = store.block_snapshots(context).unwrap().len();

        {
            let g = db.lock();
            let workspace_id = g.get_or_create_default_workspace(PrincipalId::system()).unwrap();
            g.insert_context(&crate::kernel_db::ContextRow {
                context_id: context,
                label: None,
                system_prompt: None,
                context_state: kaijutsu_types::ContextState::Live,
                created_at: 0,
                created_by: PrincipalId::system(),
                forked_from: None,
                fork_kind: None,
                archived_at: None,
                workspace_id: Some(workspace_id),
                preset_id: None,
                concluded_at: None,
                last_activity_at: None,
                promoted_at: None,
                demoted_at: None,
                paused_at: None,
                origin_host: None,
                performer: None,
                supervisor_ctx: None,
                persona: None,
                board_id: None,
            })
            .unwrap();
            g.insert_workspace_path(&crate::kernel_db::WorkspacePathRow {
                workspace_id,
                path: "/elsewhere".into(),
                read_only: false,
                created_at: 0,
            })
            .unwrap();
        }
        let outside = call(&broker, &in_images, "img_block_from_path", serde_json::json!({ "path": "/images/pixel.png" })).await;
        assert!(outside.is_error, "{}", text_of(&outside));
        assert!(text_of(&outside).contains("outside workspace scope"), "{}", text_of(&outside));
        assert_eq!(store.block_snapshots(context).unwrap().len(), before, "a refused import appends no block");
    }

    #[tokio::test]
    async fn test_block_append() {
        let (broker, ctx, _db, store) = setup().await;

        // Create a block first
        let block_id = store
            .insert_block(
                ctx.inv.context_id.unwrap(),
                None,
                None,
                Role::User,
                BlockKind::Text,
                "hello",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let res = call(
            &broker,
            &ctx,
            "block_append",
            serde_json::json!({
                "block_id": block_id.to_key(),
                "content": " world",
            }),
        )
        .await;
        assert!(!res.is_error, "append failed: {}", text_of(&res));

        // Verify content
        let content = store.get_content(ctx.inv.context_id.unwrap()).unwrap();
        assert_eq!(content, "hello world");
    }

    #[tokio::test]
    async fn test_block_edit_insert() {
        let (broker, ctx, _db, store) = setup().await;

        let block_id = store
            .insert_block(
                ctx.inv.context_id.unwrap(),
                None,
                None,
                Role::User,
                BlockKind::Text,
                "line1\nline3\n",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let res = call(
            &broker,
            &ctx,
            "block_edit",
            serde_json::json!({
                "block_id": block_id.to_key(),
                "operations": [{"op": "insert", "line": 2, "content": "line2"}],
            }),
        )
        .await;
        assert!(!res.is_error, "edit insert failed: {}", text_of(&res));

        // Verify content
        let entry = store.get(ctx.inv.context_id.unwrap()).unwrap();
        let snapshot = entry.doc.get_block_snapshot(&block_id).unwrap();
        assert_eq!(snapshot.content, "line1\nline2\nline3\n");
    }

    #[tokio::test]
    async fn test_block_edit_replace_with_cas() {
        let (broker, ctx, _db, store) = setup().await;

        let block_id = store
            .insert_block(
                ctx.inv.context_id.unwrap(),
                None,
                None,
                Role::User,
                BlockKind::Text,
                "hello\nworld\n",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        // Valid CAS should succeed
        let res1 = call(
            &broker,
            &ctx,
            "block_edit",
            serde_json::json!({
                "block_id": block_id.to_key(),
                "operations": [{"op": "replace", "start_line": 2, "end_line": 2, "content": "rust", "expected_text": "world"}],
            }),
        )
        .await;
        assert!(!res1.is_error, "CAS should succeed: {}", text_of(&res1));

        // Invalid CAS should fail
        let res2 = call_res(
            &broker,
            &ctx,
            "block_edit",
            serde_json::json!({
                "block_id": block_id.to_key(),
                "operations": [{"op": "replace", "start_line": 1, "end_line": 1, "content": "goodbye", "expected_text": "wrong"}],
            }),
        )
        .await;
        let err = res2.unwrap_err();
        assert!(err.to_string().contains("content mismatch"), "got: {}", err);
    }

    #[tokio::test]
    async fn test_block_read() {
        let (broker, ctx, _db, store) = setup().await;

        let block_id = store
            .insert_block(
                ctx.inv.context_id.unwrap(),
                None,
                None,
                Role::User,
                BlockKind::Text,
                "fn main() {\n    println!(\"Hi\");\n}",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let res = call(
            &broker,
            &ctx,
            "block_read",
            serde_json::json!({
                "block_id": block_id.to_key(),
            }),
        )
        .await;
        assert!(!res.is_error, "read failed: {}", text_of(&res));
        let response: serde_json::Value = serde_json::from_str(&text_of(&res)).unwrap();
        assert!(response["content"].as_str().unwrap().contains("1→"));
        assert_eq!(response["line_count"], 3);
    }

    /// The tool definition is the only place `block_char_start`/
    /// `block_char_end`'s existence and units reach a client — `SearchMatch`
    /// carries no separate output schema (`KernelTool` has `input_schema`
    /// only), so the description is what "the emitted schema shows the new
    /// fields" means here.
    #[tokio::test]
    async fn block_search_tool_description_documents_the_new_char_offset_fields() {
        let (_broker, ctx, _db, _store) = setup().await;
        let tmp = tempfile::tempdir().unwrap();
        let server = BlockToolsServer::new(
            _store,
            Arc::new(FileStore::at_path(tmp.path().join("cas"))),
            Arc::new(MountTable::new()),
        );
        let tools = server.list_tools(&ctx).await.unwrap();
        let block_search = tools.iter().find(|t| t.name == "block_search").unwrap();
        let desc = block_search.description.as_ref().unwrap();
        assert!(desc.contains("block_char_start"), "description: {desc}");
        assert!(desc.contains("block_char_end"), "description: {desc}");
    }

    #[tokio::test]
    async fn test_block_search() {
        let (broker, ctx, _db, store) = setup().await;

        let block_id = store
            .insert_block(
                ctx.inv.context_id.unwrap(),
                None,
                None,
                Role::User,
                BlockKind::Text,
                "apple\nbanana\napricot\ncherry\n",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let res = call(
            &broker,
            &ctx,
            "block_search",
            serde_json::json!({
                "block_id": block_id.to_key(),
                "query": "ap",
                "context_lines": 1,
            }),
        )
        .await;
        assert!(!res.is_error, "search failed: {}", text_of(&res));
        let response: serde_json::Value = serde_json::from_str(&text_of(&res)).unwrap();
        let matches = response["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 2); // apple and apricot
        assert_eq!(matches[0]["line"], 1);
        assert_eq!(matches[1]["line"], 3);
    }

    /// No matches is an answer: a success payload with an empty `matches`
    /// array, the same convention as `kernel_search`.
    #[tokio::test]
    async fn block_search_with_no_matches_succeeds_with_an_empty_list() {
        let (broker, ctx, _db, store) = setup().await;
        let block_id = store
            .insert_block(ctx.inv.context_id.unwrap(), None, None, Role::User, BlockKind::Text, "apple\n", Status::Done, ContentType::Plain)
            .unwrap();

        let res = call(&broker, &ctx, "block_search",
            serde_json::json!({ "block_id": block_id.to_key(), "query": "zebra" })).await;
        assert!(!res.is_error, "an empty search is not an error: {}", text_of(&res));
        let response: serde_json::Value = serde_json::from_str(&text_of(&res)).unwrap();
        assert_eq!(response["matches"], serde_json::json!([]));
        assert_eq!(response["total_matches"], 0);
    }

    /// `block_char_start`/`block_char_end` are block-relative even in plain
    /// ASCII, where byte and char counts agree: a match on line 1 must not
    /// report the same offset as `match_start` (which is line-relative and
    /// reports 0 for a match at the start of its line).
    #[tokio::test]
    async fn block_search_char_offsets_are_block_relative_not_line_relative() {
        let (broker, ctx, _db, store) = setup().await;
        let block_id = store
            .insert_block(ctx.inv.context_id.unwrap(), None, None, Role::User, BlockKind::Text, "one\ntwo\nthree\n", Status::Done, ContentType::Plain)
            .unwrap();

        let res = call(&broker, &ctx, "block_search",
            serde_json::json!({ "block_id": block_id.to_key(), "query": "two", "context_lines": 0 })).await;
        assert!(!res.is_error, "search failed: {}", text_of(&res));
        let response: serde_json::Value = serde_json::from_str(&text_of(&res)).unwrap();
        let matches = response["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 1);
        let m = &matches[0];
        assert_eq!(m["match_start"], 0, "line-relative: \"two\" starts its own line");
        assert_eq!(m["match_end"], 3);
        // Block-relative: "one\n" is 4 chars/bytes, so "two" starts at 4.
        assert_eq!(m["block_char_start"], 4, "block-relative start must differ from the line-relative one");
        assert_eq!(m["block_char_end"], 7);
    }

    /// Multibyte content before the matched line, and within it, must make
    /// `block_char_start`/`block_char_end` diverge from a byte count over
    /// the same text — the exact corruption class `block_edit`'s multibyte
    /// tests below guard on the write side. "改善 first line\n" is 14 chars
    /// but 18 bytes (改/善 are 3 bytes each); "café" is 4 chars but 5 bytes
    /// (é is 2 bytes).
    #[tokio::test]
    async fn block_search_char_offsets_diverge_from_bytes_with_multibyte_content() {
        let (broker, ctx, _db, store) = setup().await;
        let content = "改善 first line\ncafé is here\n";
        let block_id = insert_multibyte_block(&store, &ctx, content);

        let res = call(&broker, &ctx, "block_search",
            serde_json::json!({ "block_id": block_id.to_key(), "query": "café", "context_lines": 0 })).await;
        assert!(!res.is_error, "search failed: {}", text_of(&res));
        let response: serde_json::Value = serde_json::from_str(&text_of(&res)).unwrap();
        let matches = response["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 1);
        let m = &matches[0];

        // Line-relative byte offsets are unaffected: "café" opens line 1.
        assert_eq!(m["match_start"], 0);
        assert_eq!(m["match_end"], 5, "'café' is 5 BYTES (é is 2)");

        // Block-relative CHARACTER offsets: line 0 ("改善 first line\n")
        // is 14 chars, so line 1 starts at char 14, not byte 18.
        assert_eq!(m["block_char_start"], 14, "must be a CHAR offset, not the byte offset 18");
        assert_eq!(m["block_char_end"], 18, "'café' is 4 CHARS, so end = 14 + 4");

        // A client feeding this straight into block_splice must land on
        // exactly "café", nothing more and nothing less.
        assert_eq!(
            content.chars().skip(14).take(4).collect::<String>(),
            "café",
            "block_char_start/end must bracket exactly the matched text"
        );
    }

    /// `summary` is the kernel-derived line a settled Thinking block carries
    /// (`BlockSnapshot::summary`), or null before one exists; the content
    /// truncation is `preview`. The two must not share a name: a model that
    /// reads `summary` should get the same line every other surface shows.
    #[tokio::test]
    async fn test_block_list() {
        let (broker, ctx, _db, store) = setup().await;

        let long = "The first sentence carries the point. ".repeat(6);
        let block_id = store
            .insert_block(
                ctx.inv.context_id.unwrap(),
                None,
                None,
                Role::Model,
                BlockKind::Thinking,
                &long,
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        store
            .set_summary(ctx.inv.context_id.unwrap(), &block_id, "The first sentence carries the point.".into())
            .unwrap();

        let res = call(
            &broker,
            &ctx,
            "block_list",
            serde_json::json!({
                "kind": "thinking",
            }),
        )
        .await;
        assert!(!res.is_error);
        let response: serde_json::Value = serde_json::from_str(&text_of(&res)).unwrap();
        assert_eq!(response["count"], 1);
        let block = &response["blocks"][0];
        assert_eq!(block["summary"], "The first sentence carries the point.");
        let preview = block["preview"].as_str().expect("preview is the content truncation");
        assert!(preview.starts_with("The first sentence carries the point. The first"));
        assert!(preview.ends_with("... (1 lines)"), "preview: {preview}");
    }

    /// A block with no kernel summary lists `summary` as null, never as a
    /// truncation standing in for one.
    #[tokio::test]
    async fn block_list_summary_is_null_without_a_kernel_summary() {
        let (broker, ctx, _db, store) = setup().await;

        store
            .insert_block(
                ctx.inv.context_id.unwrap(),
                None,
                None,
                Role::User,
                BlockKind::Text,
                "hello",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let res = call(&broker, &ctx, "block_list", serde_json::json!({ "kind": "text" })).await;
        assert!(!res.is_error);
        let response: serde_json::Value = serde_json::from_str(&text_of(&res)).unwrap();
        assert_eq!(response["count"], 1);
        assert!(response["blocks"][0]["summary"].is_null());
        assert_eq!(response["blocks"][0]["preview"], "hello");
    }

    /// A filter this tool cannot parse must fail the call, never widen the
    /// result. The old code reached `.ok()` on a real `McpError` and turned
    /// it into "no filter", so a client asking for one kind was handed every
    /// block in every context with nothing to tell it apart from a genuine
    /// match. The `count` assertions are the teeth — an error surfacing
    /// alongside a full result set would still be the bug.
    /// A named document that cannot be searched is an error. Reporting zero
    /// matches for a document nobody searched is the same lie as listing
    /// everything for a filter nobody applied, told the other direction:
    /// the caller reads "your query is not in there" and it was never asked.
    /// The two cases stay distinct because a caller acts on them differently.
    #[tokio::test]
    async fn kernel_search_refuses_a_document_id_it_cannot_search() {
        let (broker, ctx, _db, store) = setup().await;
        store
            .insert_block(
                ctx.inv.context_id.unwrap(),
                None,
                None,
                Role::Model,
                BlockKind::Text,
                "findme",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let search = |doc: String| {
            let broker = &broker;
            let ctx = &ctx;
            async move {
                broker
                    .call_tool(
                        KernelCallParams {
                            instance: InstanceId::new(BlockToolsServer::INSTANCE),
                            tool: "kernel_search".to_string(),
                            arguments: serde_json::json!({
                                "query": "findme",
                                "document_id": doc,
                            }),
                        },
                        ctx,
                        CancellationToken::new(),
                    )
                    .await
            }
        };

        let malformed = search("not-a-context-id".to_string()).await;
        let msg = format!("{:?}", malformed.as_ref().err());
        assert!(malformed.is_err(), "a malformed document_id must not report zero matches");
        assert!(
            msg.contains("not a valid context id"),
            "a malformed id and a missing document are different facts: {msg}"
        );
        // Published text a model reads: a lost line-continuation backslash
        // bakes a run of source indentation into the message, and it compiles
        // and passes a `contains` check either way. Caught in the live kernel
        // rather than here, the first time.
        assert!(
            !msg.contains("  "),
            "the message carries a run of source indentation: {msg}"
        );

        let absent = search(ContextId::new().to_hex()).await;
        let msg = format!("{:?}", absent.as_ref().err());
        assert!(absent.is_err(), "an unknown document must not report zero matches");
        assert!(
            msg.contains("no document"),
            "a missing document says so: {msg}"
        );

        // And the searchable case still searches, so "refuse the bad ones"
        // cannot pass by refusing all of them.
        let res = call(
            &broker,
            &ctx,
            "kernel_search",
            serde_json::json!({"query": "findme", "document_id": ctx.inv.context_id.unwrap().to_hex()}),
        )
        .await;
        let response: serde_json::Value = serde_json::from_str(&text_of(&res)).unwrap();
        assert_eq!(response["total"], 1);
        assert_eq!(
            response["unreadable"].as_array().map(|a| a.len()),
            Some(0),
            "a healthy search reports nothing unreadable"
        );
    }

    /// A document that cannot be read is reported, not dropped in silence.
    /// A caller cannot tell "your query is not in there" from "I never looked"
    /// unless the second one says so, and the failure the old `Err(_) =>
    /// continue` swallowed is reachable: searching a context that has no
    /// document is `DocumentNotFound`.
    #[tokio::test]
    async fn kernel_search_reports_a_document_it_could_not_read() {
        let (broker, ctx, _db, _store) = setup().await;

        // A context with no document at all — the default branch searches
        // `tool_ctx.context_id`, and reading it fails.
        let mut empty = ctx.clone();
        empty.inv.context_id = Some(ContextId::new());

        let res = call(&broker, &empty, "kernel_search", serde_json::json!({"query": "findme"})).await;
        let response: serde_json::Value = serde_json::from_str(&text_of(&res)).unwrap();
        assert_eq!(response["total"], 0);
        assert_eq!(
            response["unreadable"]
                .as_array()
                .expect("unreadable is always present")
                .len(),
            1,
            "zero matches from a document nobody could read must say so: {response}"
        );
        assert_eq!(
            response["unreadable"][0],
            empty.inv.context_id.unwrap().to_hex(),
            "the report names which document"
        );
    }

    /// `kernel_search` now accepts every kind and role the type does. The
    /// hand-written table it replaced knew four kinds, so an MCP client could
    /// not filter for `drift` or `task` while `kj block list` could — and
    /// once an unparseable filter became an error rather than a silent
    /// no-op, that gap turned from invisible into a refusal.
    #[tokio::test]
    async fn kernel_search_accepts_every_kind_and_role_kj_does() {
        let (broker, ctx, _db, _store) = setup().await;

        for name in KIND_NAMES.split('|') {
            let res = call(
                &broker,
                &ctx,
                "kernel_search",
                serde_json::json!({"query": "x", "kind": name}),
            )
            .await;
            assert!(!res.is_error, "kind `{name}` was rejected: {}", text_of(&res));
        }
        for name in ROLE_NAMES.split('|') {
            let res = call(
                &broker,
                &ctx,
                "kernel_search",
                serde_json::json!({"query": "x", "role": name}),
            )
            .await;
            assert!(!res.is_error, "role `{name}` was rejected: {}", text_of(&res));
        }
    }

    #[tokio::test]
    async fn block_list_rejects_a_filter_it_cannot_parse() {
        let (broker, ctx, _db, store) = setup().await;
        store
            .insert_block(
                ctx.inv.context_id.unwrap(),
                None,
                None,
                Role::Model,
                BlockKind::Thinking,
                "thinking...",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        for (field, bad) in [
            ("kind", "explosion"),
            ("status", "explosion"),
            ("parent_id", "not-a-block-id"),
        ] {
            let err = broker
                .call_tool(
                    KernelCallParams {
                        instance: InstanceId::new(BlockToolsServer::INSTANCE),
                        tool: "block_list".to_string(),
                        arguments: serde_json::json!({ field: bad }),
                    },
                    &ctx,
                    CancellationToken::new(),
                )
                .await;
            assert!(
                err.is_err(),
                "`{field}={bad}` must fail the call, not list everything"
            );
        }

        // The other half: a parseable filter still filters, so "reject the
        // unparseable" cannot pass by rejecting everything.
        let res = call(&broker, &ctx, "block_list", serde_json::json!({"kind": "thinking"})).await;
        let response: serde_json::Value = serde_json::from_str(&text_of(&res)).unwrap();
        assert_eq!(response["count"], 1);
    }

    #[tokio::test]
    async fn test_block_status() {
        let (broker, ctx, _db, store) = setup().await;

        let block_id = store
            .insert_block(
                ctx.inv.context_id.unwrap(),
                None,
                None,
                Role::Model,
                BlockKind::ToolCall,
                "{}",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let res = call(
            &broker,
            &ctx,
            "block_status",
            serde_json::json!({
                "block_id": block_id.to_key(),
                "status": "running",
            }),
        )
        .await;
        assert!(!res.is_error, "status update failed: {}", text_of(&res));

        // Verify status
        let entry = store.get(ctx.inv.context_id.unwrap()).unwrap();
        let snapshot = entry.doc.get_block_snapshot(&block_id).unwrap();
        assert_eq!(snapshot.status, Status::Running);
    }

    #[tokio::test]
    async fn test_kernel_search() {
        let (broker, ctx, _db, store) = setup().await;

        // Create blocks in different documents
        let ctx2 = ContextId::new();
        store
            .create_document(ctx2, DocumentKind::File, Some("rust".into()))
            .unwrap();

        store
            .insert_block(
                ctx.inv.context_id.unwrap(),
                None,
                None,
                Role::User,
                BlockKind::Text,
                "hello world\nfoo bar\nbaz",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        store
            .insert_block(
                ctx.inv.context_id.unwrap(),
                None,
                None,
                Role::Model,
                BlockKind::Text,
                "hello rust\nfoo qux",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        store
            .insert_block(
                ctx2,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "hello python\nbar baz",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        // Default: search current context only
        let res1 = call(
            &broker,
            &ctx,
            "kernel_search",
            serde_json::json!({
                "query": "hello",
            }),
        )
        .await;
        assert!(!res1.is_error, "search failed: {}", text_of(&res1));
        let response: serde_json::Value = serde_json::from_str(&text_of(&res1)).unwrap();
        assert_eq!(
            response["total"], 2,
            "should find 2 matches in current context"
        );

        // Search across all documents with all_documents flag
        let res2 = call(
            &broker,
            &ctx,
            "kernel_search",
            serde_json::json!({
                "query": "hello",
                "all_documents": true,
            }),
        )
        .await;
        assert!(!res2.is_error);
        let response: serde_json::Value = serde_json::from_str(&text_of(&res2)).unwrap();
        assert_eq!(
            response["total"], 3,
            "should find 3 matches across all docs"
        );

        // Search with document filter (using hex ContextId)
        let res3 = call(
            &broker,
            &ctx,
            "kernel_search",
            serde_json::json!({
                "query": "hello",
                "document_id": ctx.inv.context_id.unwrap().to_hex(),
            }),
        )
        .await;
        assert!(!res3.is_error);
        let response: serde_json::Value = serde_json::from_str(&text_of(&res3)).unwrap();
        assert_eq!(response["total"], 2, "should find 2 matches in ctx");

        // Search with role filter (current context only)
        let res4 = call(
            &broker,
            &ctx,
            "kernel_search",
            serde_json::json!({
                "query": "hello",
                "role": "model",
            }),
        )
        .await;
        assert!(!res4.is_error);
        let response: serde_json::Value = serde_json::from_str(&text_of(&res4)).unwrap();
        assert_eq!(response["total"], 1, "should find 1 match from model");

        // Search with context lines
        let res5 = call(
            &broker,
            &ctx,
            "kernel_search",
            serde_json::json!({
                "query": "foo",
                "context_lines": 1,
                "max_matches": 1,
            }),
        )
        .await;
        assert!(!res5.is_error);
        let response: serde_json::Value = serde_json::from_str(&text_of(&res5)).unwrap();
        let matches = response["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 1);
        assert!(
            !matches[0]["before"].as_array().unwrap().is_empty()
                || !matches[0]["after"].as_array().unwrap().is_empty()
        );
    }

    #[tokio::test]
    async fn test_batch_edit_cas_pre_validation_rejects_whole_batch() {
        let (broker, ctx, _db, store) = setup().await;
        let block_id = store
            .insert_block(
                ctx.inv.context_id.unwrap(),
                None,
                None,
                Role::User,
                BlockKind::Text,
                "aaa\nbbb\nccc\n",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        // Batch: first op is valid replace, second has wrong CAS expected_text.
        // Pre-validation should reject the entire batch — no ops applied.
        let res1 = call_res(
            &broker,
            &ctx,
            "block_edit",
            serde_json::json!({
                "block_id": block_id.to_key(),
                "operations": [
                    {"op": "replace", "start_line": 1, "end_line": 1, "content": "AAA", "expected_text": "aaa"},
                    {"op": "replace", "start_line": 2, "end_line": 2, "content": "BBB", "expected_text": "WRONG"}
                ]
            }),
        )
        .await;
        let err = res1.unwrap_err();
        assert!(
            err.to_string().contains("content mismatch"),
            "error: {}",
            err
        );

        // Verify no operations were applied — content unchanged
        {
            let entry = store.get(ctx.inv.context_id.unwrap()).unwrap();
            let snapshot = entry.doc.get_block_snapshot(&block_id).unwrap();
            assert_eq!(
                snapshot.content, "aaa\nbbb\nccc\n",
                "content must be unchanged after rejected batch"
            );
        }

        // Now submit a fully valid batch — both ops should apply
        let res2 = call(
            &broker,
            &ctx,
            "block_edit",
            serde_json::json!({
                "block_id": block_id.to_key(),
                "operations": [
                    {"op": "replace", "start_line": 1, "end_line": 1, "content": "AAA", "expected_text": "aaa"},
                    {"op": "replace", "start_line": 2, "end_line": 2, "content": "BBB", "expected_text": "bbb"}
                ]
            }),
        )
        .await;
        assert!(
            !res2.is_error,
            "valid batch should succeed: {}",
            text_of(&res2)
        );

        let entry = store.get(ctx.inv.context_id.unwrap()).unwrap();
        let snapshot = entry.doc.get_block_snapshot(&block_id).unwrap();
        assert!(
            snapshot.content.contains("AAA"),
            "first replace should be applied"
        );
        assert!(
            snapshot.content.contains("BBB"),
            "second replace should be applied"
        );
    }

    /// The adapter review's atomicity finding (docs/issues.md, "Turn
    /// execution and shell settlement"): a later operation must be checked
    /// against the text as the preceding operations in the same batch would
    /// leave it, and a failing operation must leave the block unchanged with
    /// no event. The CAS-only pre-validation loop this guards against
    /// checked `expected_text` against the ORIGINAL snapshot and missed a
    /// non-CAS failure (an out-of-range line) that only exists because an
    /// earlier op in the same batch already committed.
    #[tokio::test]
    async fn test_block_edit_batch_leaves_block_unchanged_when_a_later_op_fails() {
        let (broker, ctx, _db, store) = setup().await;
        let block_id = store
            .insert_block(
                ctx.inv.context_id.unwrap(),
                None,
                None,
                Role::User,
                BlockKind::Text,
                "aaa\nbbb\n",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();

        let version_before = store.get(ctx.inv.context_id.unwrap()).unwrap().version();

        // Op 0 deletes line 0, leaving one line ("bbb\n"). Op 1 then
        // addresses start_line=1/end_line=2 as if two lines still existed —
        // valid against the ORIGINAL text, out of range against the text as
        // op 0 leaves it. Neither op carries expected_text, so a CAS-only
        // pre-check lets this batch through and op 0 commits before op 1's
        // failure surfaces.
        let res = call_res(
            &broker,
            &ctx,
            "block_edit",
            serde_json::json!({
                "block_id": block_id.to_key(),
                "operations": [
                    {"op": "delete", "start_line": 1, "end_line": 1},
                    {"op": "replace", "start_line": 2, "end_line": 2, "content": "ZZZ"}
                ]
            }),
        )
        .await;
        assert!(
            res.is_err(),
            "op 1's out-of-range line must fail the whole batch"
        );

        let entry = store.get(ctx.inv.context_id.unwrap()).unwrap();
        let snapshot = entry.doc.get_block_snapshot(&block_id).unwrap();
        assert_eq!(
            snapshot.content, "aaa\nbbb\n",
            "a failing operation must leave the block unchanged"
        );
        assert_eq!(
            entry.version(),
            version_before,
            "a failing operation must produce no event/mutation"
        );
    }

    #[tokio::test]
    async fn test_svg_block_inserts_svg_content_type() {
        let (broker, ctx, _db, store) = setup().await;

        let res = call(
            &broker,
            &ctx,
            "svg_block",
            serde_json::json!({
                "content": "<svg viewBox='0 0 10 10'><circle cx='5' cy='5' r='3'/></svg>"
            }),
        )
        .await;
        assert!(!res.is_error);

        // Verify the block exists with ContentType::Svg
        let doc = store.get(ctx.inv.context_id.unwrap()).unwrap();
        let ordered = doc.doc.blocks_ordered();
        let last = ordered.last().unwrap();
        assert_eq!(last.content_type, ContentType::Svg);
        assert!(last.content.contains("<svg"));
    }

    #[tokio::test]
    async fn test_abc_block_validates_parse() {
        let (broker, ctx, _db, store) = setup().await;

        // Valid ABC
        let res1 = call(
            &broker,
            &ctx,
            "abc_block",
            serde_json::json!({
                "content": "X:1\nT:Test\nK:C\nCDEF GABc"
            }),
        )
        .await;
        assert!(!res1.is_error, "expected success, got: {}", text_of(&res1));

        {
            let doc = store.get(ctx.inv.context_id.unwrap()).unwrap();
            let ordered = doc.doc.blocks_ordered();
            let last = ordered.last().unwrap();
            assert_eq!(last.content_type, ContentType::Abc);
        }

        // Invalid ABC
        let res2 = call(
            &broker,
            &ctx,
            "abc_block",
            serde_json::json!({
                "content": "invalid"
            }),
        )
        .await;
        assert!(res2.is_error, "expected failure for invalid ABC");
        assert!(text_of(&res2).contains("ABC parse error"), "got: {}", text_of(&res2));
    }

    #[tokio::test]
    async fn test_diff_block_validates_parse() {
        let (broker, ctx, _db, store) = setup().await;

        let patch = "diff --git a/a.txt b/a.txt\n\
                     --- a/a.txt\n\
                     +++ b/a.txt\n\
                     @@ -1,2 +1,2 @@\n\
                     \x20one\n\
                     -two\n\
                     +2\n";
        let res1 = call(
            &broker,
            &ctx,
            "diff_block",
            serde_json::json!({ "content": patch }),
        )
        .await;
        assert!(!res1.is_error, "expected success, got: {}", text_of(&res1));

        {
            let doc = store.get(ctx.inv.context_id.unwrap()).unwrap();
            let ordered = doc.doc.blocks_ordered();
            let last = ordered.last().unwrap();
            assert_eq!(last.content_type, ContentType::Diff);
            assert_eq!(last.content, patch, "the block keeps the diff verbatim");
        }

        // Garbage must not become a block. A block that declares itself a diff
        // and holds text the dialect rejects forces every consumer into an
        // error state it can do nothing about — validate first (abc_block's
        // pattern) so the bad block is never created.
        let res2 = call(
            &broker,
            &ctx,
            "diff_block",
            serde_json::json!({ "content": "@@ this is not a diff @@" }),
        )
        .await;
        assert!(res2.is_error, "expected failure for garbage");
        assert!(
            text_of(&res2).contains("diff parse error"),
            "got: {}",
            text_of(&res2)
        );

        // …and nothing was appended by the failed call.
        let doc = store.get(ctx.inv.context_id.unwrap()).unwrap();
        let ordered = doc.doc.blocks_ordered();
        assert_eq!(
            ordered
                .iter()
                .filter(|b| b.content_type == ContentType::Diff)
                .count(),
            1,
            "the rejected diff must not have been stored"
        );
    }

    #[tokio::test]
    async fn test_img_block_rejects_invalid_hash() {
        let (broker, ctx, _db, _store) = setup().await;

        let res = call(
            &broker,
            &ctx,
            "img_block",
            serde_json::json!({ "hash": "not-a-hash" }),
        )
        .await;
        assert!(res.is_error);
        assert!(text_of(&res).contains("invalid hash"), "got: {}", text_of(&res));
    }

    /// `img_block` takes a hash, not bytes, so a well-formed hash can still
    /// point at anything already in the CAS. Storing `text/plain` under a
    /// hash and asking `img_block` to label it `ContentType::Media` must be
    /// refused, naming the recorded type it actually found.
    #[tokio::test]
    async fn img_block_refuses_a_cas_object_whose_recorded_type_is_not_an_image() {
        let (_broker, ctx, _db, store) = setup().await;
        let tmp = tempfile::tempdir().unwrap();
        let cas = Arc::new(FileStore::at_path(tmp.path().join("cas")));
        let hash = cas.store(b"just plain text, not an image", "text/plain").unwrap();
        let before = store.block_snapshots(ctx.inv.context_id.unwrap()).unwrap().len();

        let server = BlockToolsServer::new(store.clone(), cas, Arc::new(MountTable::new()));
        let result = server
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new(BlockToolsServer::INSTANCE),
                    tool: "img_block".to_string(),
                    arguments: serde_json::json!({ "hash": hash.to_string() }),
                },
                &ctx,
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(result.is_error, "a text/plain object must be refused: {result:?}");
        let msg = text_of(&result);
        assert!(msg.contains("text/plain"), "must name what it found: {msg}");
        assert_eq!(
            store.block_snapshots(ctx.inv.context_id.unwrap()).unwrap().len(),
            before,
            "a refused import appends no block"
        );
    }

    /// `img_block` attaches images only: an audio object under the hash is
    /// refused, though its block type would be `Media`.
    #[tokio::test]
    async fn img_block_refuses_a_cas_object_recorded_as_audio() {
        let (_broker, ctx, _db, store) = setup().await;
        let tmp = tempfile::tempdir().unwrap();
        let cas = Arc::new(FileStore::at_path(tmp.path().join("cas")));
        let hash = cas.store(b"RIFFfakewav", "audio/wav").unwrap();
        let server = BlockToolsServer::new(store.clone(), cas, Arc::new(MountTable::new()));
        let result = server
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new(BlockToolsServer::INSTANCE),
                    tool: "img_block".to_string(),
                    arguments: serde_json::json!({ "hash": hash.to_string() }),
                },
                &ctx,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(result.is_error, "{result:?}");
        assert!(text_of(&result).contains("audio/wav"));
    }

    /// The CAS-recorded-type check must also refuse a hash the CAS has
    /// never seen at all, rather than silently treating "not found" as
    /// "not an image" or, worse, appending a block that references nothing.
    #[tokio::test]
    async fn img_block_refuses_a_hash_absent_from_the_cas() {
        let (_broker, ctx, _db, store) = setup().await;
        let tmp = tempfile::tempdir().unwrap();
        let cas = Arc::new(FileStore::at_path(tmp.path().join("cas")));
        let absent = kaijutsu_cas::ContentHash::from_data(b"never stored");

        let server = BlockToolsServer::new(store, cas, Arc::new(MountTable::new()));
        let result = server
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new(BlockToolsServer::INSTANCE),
                    tool: "img_block".to_string(),
                    arguments: serde_json::json!({ "hash": absent.to_string() }),
                },
                &ctx,
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(result.is_error, "an absent hash must be refused: {result:?}");
        assert!(text_of(&result).contains("not found"), "got: {}", text_of(&result));
    }

    /// The refusal above must not be so broad that it refuses a real image
    /// too: a hash recorded with an `image/png` type still works.
    #[tokio::test]
    async fn img_block_accepts_a_cas_object_recorded_as_an_image() {
        let (_broker, ctx, _db, store) = setup().await;
        let tmp = tempfile::tempdir().unwrap();
        let cas = Arc::new(FileStore::at_path(tmp.path().join("cas")));
        let hash = cas.store(MOUNTED_PNG, "image/png").unwrap();

        let server = BlockToolsServer::new(store.clone(), cas, Arc::new(MountTable::new()));
        let result = server
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new(BlockToolsServer::INSTANCE),
                    tool: "img_block".to_string(),
                    arguments: serde_json::json!({ "hash": hash.to_string() }),
                },
                &ctx,
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(!result.is_error, "a real image object must be accepted: {}", text_of(&result));
        let response: serde_json::Value = serde_json::from_str(&text_of(&result)).unwrap();
        let block = kaijutsu_types::BlockId::from_key(response["block_id"].as_str().unwrap()).unwrap();
        let snapshot = store.get_block_snapshot(ctx.inv.context_id.unwrap(), &block).unwrap().unwrap();
        assert_eq!(snapshot.content_type, ContentType::Media);
        assert_eq!(snapshot.content, hash.to_string());
    }

    // ── block_edit × multibyte content (byte-vs-char offset regression) ──
    //
    // Same disease as the kj `block edit` fix (kj/block.rs): block text
    // is CHAR-indexed (`BlockStore::edit_text` bounds-checks against
    // `chars().count()` and splices at char positions), so byte offsets from
    // the translate helpers corrupt any block with multibyte UTF-8 before the
    // edit site — silent wrong-splice or spurious PositionOutOfBounds.

    fn insert_multibyte_block(
        store: &SharedBlockStore,
        ctx: &CallContext,
        content: &str,
    ) -> kaijutsu_types::BlockId {
        store
            .insert_block(
                ctx.inv.context_id.unwrap(),
                None,
                None,
                Role::User,
                BlockKind::Text,
                content,
                Status::Done,
                ContentType::Plain,
            )
            .unwrap()
    }

    fn content_of(
        store: &SharedBlockStore,
        ctx: &CallContext,
        id: &kaijutsu_types::BlockId,
    ) -> String {
        store
            .get(ctx.inv.context_id.unwrap())
            .unwrap()
            .doc
            .get_block_snapshot(id)
            .unwrap()
            .content
    }

    #[tokio::test]
    async fn test_block_edit_insert_after_multibyte_line_splices_at_line_start() {
        let (broker, ctx, _db, store) = setup().await;
        // Line 0 is 10 chars / 16 bytes; whole content is 16 chars — the
        // buggy byte offset (16) passes the char bounds check and appends at
        // the END instead of inserting before "second". Silent corruption.
        let block_id = insert_multibyte_block(&store, &ctx, "改善 → done\nsecond");

        let res = call(
            &broker,
            &ctx,
            "block_edit",
            serde_json::json!({
                "block_id": block_id.to_key(),
                "operations": [
                    {"op": "insert", "line": 2, "content": "INSERTED"}
                ]
            }),
        )
        .await;
        assert!(!res.is_error, "insert failed: {}", text_of(&res));
        assert_eq!(
            content_of(&store, &ctx, &block_id),
            "改善 → done\nINSERTED\nsecond",
            "insert must land at the START of line 1"
        );
    }

    #[tokio::test]
    async fn test_block_edit_delete_with_multibyte_before_range() {
        let (broker, ctx, _db, store) = setup().await;
        // Content is 24 chars; the buggy byte range for line 1 is 16..26 —
        // 26 > 24 trips PositionOutOfBounds on a perfectly valid delete.
        let block_id = insert_multibyte_block(&store, &ctx, "改善 → done\nDELETE ME\nkeep");

        let res = call_res(
            &broker,
            &ctx,
            "block_edit",
            serde_json::json!({
                "block_id": block_id.to_key(),
                "operations": [
                    {"op": "delete", "start_line": 2, "end_line": 2}
                ]
            }),
        )
        .await;
        let res = res.expect("valid delete after a multibyte line must not trip bounds");
        assert!(!res.is_error, "delete failed: {}", text_of(&res));
        assert_eq!(content_of(&store, &ctx, &block_id), "改善 → done\nkeep");
    }

    #[tokio::test]
    async fn test_block_edit_replace_with_multibyte_before_range() {
        let (broker, ctx, _db, store) = setup().await;
        // Line 0 is 11 chars / 15 bytes; the buggy byte range 15..19 passes
        // the char bounds check (len 19) but deletes chars 15..19 — "tail",
        // not "old\n". Silent wrong-splice.
        let block_id = insert_multibyte_block(&store, &ctx, "→ arrows ✅\nold\ntail");

        let res = call(
            &broker,
            &ctx,
            "block_edit",
            serde_json::json!({
                "block_id": block_id.to_key(),
                "operations": [
                    {"op": "replace", "start_line": 2, "end_line": 2, "content": "new"}
                ]
            }),
        )
        .await;
        assert!(!res.is_error, "replace failed: {}", text_of(&res));
        assert_eq!(
            content_of(&store, &ctx, &block_id),
            "→ arrows ✅\nnew\ntail",
            "replace must swap line 1, not splice into 'tail'"
        );
    }

    /// CAS (`expected_text`) validates on LINES — unaffected by the offset
    /// units — but the splice after a CAS pass must still land on char
    /// boundaries. Guards the interplay.
    #[tokio::test]
    async fn test_block_edit_replace_cas_with_multibyte_prefix() {
        let (broker, ctx, _db, store) = setup().await;
        let block_id = insert_multibyte_block(&store, &ctx, "改善 ✅\nstale\nkeep");

        let res = call_res(
            &broker,
            &ctx,
            "block_edit",
            serde_json::json!({
                "block_id": block_id.to_key(),
                "operations": [
                    {"op": "replace", "start_line": 2, "end_line": 2,
                     "content": "fresh", "expected_text": "stale"}
                ]
            }),
        )
        .await;
        let res = res.expect("CAS replace after a multibyte line must not trip bounds");
        assert!(!res.is_error, "CAS replace failed: {}", text_of(&res));
        assert_eq!(content_of(&store, &ctx, &block_id), "改善 ✅\nfresh\nkeep");
    }
}
