//! Pure `BlockSnapshot` → ACP `session/update` translation.
//!
//! Diffs incoming block snapshots against per-block high-water marks so
//! re-observing unchanged blocks is idempotent across history replay and
//! mirror rehydration.
//!
//! ACP `tool_call` / `tool_call_update` maps onto create-then-patch: `ToolCall`
//! announces once and patches thereafter; `ToolResult` patches the `ToolCall`
//! it references via `tool_call_id`.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

use agent_client_protocol::v1::schema::{
    ContentBlock, ContentChunk, Plan, PlanEntry, PlanEntryPriority, PlanEntryStatus, SessionId,
    SessionUpdate, StopReason, TextContent, ToolCall, ToolCallContent, ToolCallId,
    ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind as AcpToolKind, UsageUpdate,
};
use kaijutsu_client::{ContextInfo, TurnCompletedStopReason};
use kaijutsu_types::{
    BlockId, BlockKind, BlockSnapshot, KernelId, Role, Status, TaskStatus, ToolKind as KjToolKind,
};

/// Map a kaijutsu turn outcome onto ACP's `stopReason`.
///
/// `subscriptions.rs` says this is 1:1 by construction — the kernel-side enum
/// was designed against ACP v1. Both cancel flavours collapse to `cancelled`
/// because ACP does not distinguish soft from hard; the distinction survives
/// in the kernel (soft leaves a complete phrase, hard leaves a fragment).
pub fn acp_stop_reason(reason: TurnCompletedStopReason) -> StopReason {
    match reason {
        TurnCompletedStopReason::EndTurn => StopReason::EndTurn,
        TurnCompletedStopReason::CancelledSoft | TurnCompletedStopReason::CancelledImmediate => {
            StopReason::Cancelled
        }
        TurnCompletedStopReason::MaxTokens => StopReason::MaxTokens,
        TurnCompletedStopReason::MaxIterations => StopReason::MaxTurnRequests,
    }
}

/// Map kaijutsu block status onto ACP tool-call status. A clean 1:1 over the
/// statuses a tool block can hold — the two enums were arrived at independently
/// and happen to agree.
pub fn acp_tool_status(status: Status) -> ToolCallStatus {
    match status {
        Status::Pending => ToolCallStatus::Pending,
        Status::Running => ToolCallStatus::InProgress,
        Status::Done => ToolCallStatus::Completed,
        Status::Error => ToolCallStatus::Failed,
        // A compose draft is never a tool call — the status exists for the
        // block someone is typing into. Mapped for totality only; if this arm
        // is ever reached, a draft has been handed to the tool renderer.
        Status::Draft => ToolCallStatus::Pending,
        // ACP has four tool-call states and none of them is "stopped on an
        // open question", so this mapping loses information. `Pending` is the
        // honest half of it — nothing ran — where `Failed` would tell an ACP
        // client the call was refused, which is the one reading this status
        // exists to prevent.
        Status::Waiting => ToolCallStatus::Pending,
    }
}

/// Classify a tool for ACP's icon/affordance hint.
///
/// kaijutsu's `ToolKind` says which *engine* ran the tool (shell / MCP /
/// builtin); ACP's `ToolKind` says what the tool *did* (read / edit / search
/// …). They are different axes, so the tool name is the better signal and is
/// consulted first. The engine is the fallback: a shell command is an
/// `execute`, and an unknown MCP or builtin tool is honestly `other`.
pub fn acp_tool_kind(kind: Option<KjToolKind>, name: Option<&str>) -> AcpToolKind {
    if let Some(name) = name {
        // Kaijutsu's own tools by their whole name, first: `shell_write`
        // runs a command, though its last word is `write`.
        let bare = name.rsplit([':', '.', '/']).next().unwrap_or(name);
        match bare {
            "shell" | "shell_readonly" | "shell_write" => return AcpToolKind::Execute,
            "read_shell_operation" => return AcpToolKind::Read,
            _ => {}
        }
        // Match on the last path-ish segment so `builtin.file.read`,
        // `kaijutsu:read` and `read` all land the same way.
        let leaf = name
            .rsplit(['.', ':', '/', '_'])
            .next()
            .unwrap_or(name)
            .to_ascii_lowercase();
        let by_name = match leaf.as_str() {
            "read" | "cat" | "view" => Some(AcpToolKind::Read),
            "edit" | "write" | "patch" | "apply" => Some(AcpToolKind::Edit),
            "delete" | "rm" | "unlink" => Some(AcpToolKind::Delete),
            "move" | "mv" | "rename" => Some(AcpToolKind::Move),
            "search" | "grep" | "glob" | "find" | "index" => Some(AcpToolKind::Search),
            "fetch" | "curl" | "get" | "download" => Some(AcpToolKind::Fetch),
            "think" | "thinking" | "reason" => Some(AcpToolKind::Think),
            "exec" | "execute" | "bash" | "sh" | "shell" | "run" | "kaish" => {
                Some(AcpToolKind::Execute)
            }
            _ => None,
        };
        if let Some(k) = by_name {
            return k;
        }
    }
    match kind {
        Some(KjToolKind::Shell) => AcpToolKind::Execute,
        // MCP, builtin, and hosted tools are too varied to guess an
        // affordance for.
        Some(KjToolKind::Mcp) | Some(KjToolKind::Builtin) | Some(KjToolKind::Hosted) | None => AcpToolKind::Other,
    }
}

/// The ACP tool-call identity for a kj block. `BlockId::to_key()` is the hex
/// form the rest of kaijutsu uses to name a block, so a client that echoes the
/// id back (a permission response, say) hands us something we can parse.
pub fn tool_call_id(block: BlockId) -> ToolCallId {
    ToolCallId::new(block.to_key())
}

/// Per-session translation state: the high-water marks of what this ACP client
/// has already been shown.
#[derive(Debug)]
pub struct UpdateMapper {
    session_id: SessionId,
    /// Kernel identity stamped onto emitted `ToolCall` / `ToolCallUpdate`
    /// `_meta` so bidirectional sidecars can distinguish callback shells
    /// without `--no-mcp`.
    kernel_id: Option<KernelId>,
    /// High-water mark of emitted content per block (char length + prefix hash).
    /// The hash detects mid-block splices/rewrites at or before the mark so
    /// [`Self::take_delta`] refuses to emit a corrupted suffix.
    emitted: HashMap<BlockId, EmitMark>,
    announced: HashSet<BlockId>,
    tool_status: HashMap<BlockId, ToolCallStatus>,
    /// Tracks whether an announced ToolCall originated from this kernel's own
    /// kaijutsu surface (rather than an external/peer MCP server) so follow-up
    /// ToolResult / Error updates preserve honest `_meta.server` provenance.
    tool_is_kaijutsu: HashMap<BlockId, bool>,
    /// Blocks authored by this bridge (echo suppressed; sibling writes still stream).
    suppressed: HashSet<BlockId>,
    /// Armed before `submit_input` and disarmed by the next unseen user block,
    /// closing the race where the pump streams the echo before `submit_input` returns.
    armed: bool,
    /// Per-Task-block `(content, task_status)` high-water mark.
    task_marks: HashMap<BlockId, (String, TaskStatus)>,
    /// Last emitted (or baselined) plan entries for dedup.
    last_plan: Option<Vec<PlanEntry>>,
    /// Last emitted (or baselined) `(used, size)` for dedup.
    last_usage: Option<(u64, u64)>,
}

/// Streaming high-water mark: emitted char count and SipHash of that prefix.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct EmitMark {
    len: usize,
    hash: u64,
}

/// Hash of the first `n` chars of `content` (fewer if `content` is shorter).
fn prefix_hash(content: &str, n: usize) -> u64 {
    let mut hasher = DefaultHasher::new();
    for c in content.chars().take(n) {
        c.hash(&mut hasher);
    }
    hasher.finish()
}

/// The mark for treating all of `content` as emitted.
fn mark_for(content: &str) -> EmitMark {
    let mut hasher = DefaultHasher::new();
    let mut len = 0usize;
    for c in content.chars() {
        c.hash(&mut hasher);
        len += 1;
    }
    EmitMark { len, hash: hasher.finish() }
}

impl UpdateMapper {
    pub fn new(session_id: SessionId) -> Self {
        Self {
            session_id,
            kernel_id: None,
            emitted: HashMap::new(),
            announced: HashSet::new(),
            tool_status: HashMap::new(),
            tool_is_kaijutsu: HashMap::new(),
            suppressed: HashSet::new(),
            armed: false,
            task_marks: HashMap::new(),
            last_plan: None,
            last_usage: None,
        }
    }

    /// Attach the bound kernel id so every `ToolCall` / `ToolCallUpdate`
    /// carries `_meta.server = "kaijutsu"` and `_meta.kernel_id`.
    pub fn with_kernel_id(mut self, kernel_id: KernelId) -> Self {
        self.kernel_id = Some(kernel_id);
        self
    }

    /// True when `block` originates from this kernel's own native shell,
    /// builtin, or kaijutsu surface — false for external/peer MCP server calls
    /// (such as `external_peer_b__shell` or `kaibo__consult`).
    fn is_kaijutsu_origin(block: &BlockSnapshot) -> bool {
        if let Some(name) = block.tool_name.as_deref() {
            if name.starts_with("external_") || name.starts_with("client_") {
                return false;
            }
            if matches!(name, "shell" | "shell_readonly" | "shell_write" | "kj")
                || name.starts_with("builtin.")
                || name.starts_with("kaijutsu")
                || name.starts_with("mcp__kaijutsu__")
            {
                return true;
            }
        }
        matches!(block.tool_kind, Some(KjToolKind::Shell | KjToolKind::Builtin))
    }

    fn tool_call_meta_for(&self, is_kaijutsu: bool) -> agent_client_protocol::v1::schema::Meta {
        let mut meta = serde_json::Map::new();
        if is_kaijutsu {
            meta.insert(
                "server".to_string(),
                serde_json::Value::String("kaijutsu".to_string()),
            );
        }
        if let Some(kernel_id) = self.kernel_id {
            meta.insert(
                "kernel_id".to_string(),
                serde_json::Value::String(kernel_id.to_hex()),
            );
        }
        meta
    }

    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Mark a block as locally authored — it will not be echoed back to the
    /// client that authored it.
    pub fn suppress(&mut self, block: BlockId) {
        self.suppressed.insert(block);
    }

    /// Arm echo suppression for the next user block we have not seen before.
    /// Call this immediately *before* writing the input doc, not after
    /// `submit_input` returns — see the `armed` field docs.
    pub fn arm_echo_suppression(&mut self) {
        self.armed = true;
    }

    /// Bring the high-water marks up to a block's current state **without
    /// emitting anything**.
    ///
    /// Used when binding a `session/new` to a context whose existing blocks
    /// the client should NOT have narrated at it (rc-seeded bootstrap). Not
    /// used for resync — a resync keeps its marks and re-observes, so the
    /// client receives exactly the gap (see `session.rs::resync`).
    pub fn mark_seen(&mut self, block: &BlockSnapshot) {
        self.emitted.insert(block.id, mark_for(&block.content));
        if matches!(block.kind, BlockKind::ToolCall) {
            self.announced.insert(block.id);
            self.tool_status.insert(block.id, acp_tool_status(block.status));
        }
        if matches!(block.kind, BlockKind::ToolResult)
            && let Some(target) = block.tool_call_id
        {
            self.announced.insert(target);
            self.tool_status.insert(target, acp_tool_status(block.status));
        }
        if matches!(block.kind, BlockKind::Task) {
            self.task_marks.insert(block.id, task_mark(block));
        }
    }

    /// Forget a block entirely (it was deleted).
    pub fn forget(&mut self, block: BlockId) {
        self.emitted.remove(&block);
        self.announced.remove(&block);
        self.tool_status.remove(&block);
        self.tool_is_kaijutsu.remove(&block);
        self.task_marks.remove(&block);
    }

    /// Drop state for blocks not in `live` — resync hygiene, so marks for
    /// blocks deleted during a desync gap don't accumulate. The surviving
    /// marks are the point: they are what lets a post-resync
    /// [`observe`](Self::observe) sweep emit only the gap instead of the
    /// whole transcript.
    pub fn retain_marks<F: Fn(&BlockId) -> bool>(&mut self, live: F) {
        self.emitted.retain(|id, _| live(id));
        self.announced.retain(|id| live(id));
        self.tool_status.retain(|id, _| live(id));
        self.tool_is_kaijutsu.retain(|id, _| live(id));
        self.suppressed.retain(|id| live(id));
        self.task_marks.retain(|id, _| live(id));
    }

    /// Update this Task block's high-water mark; `true` when it's new or its
    /// `(content, task_status)` moved since the last mark, `false` for any
    /// non-`Task` block (harmless no-op, so the pump can call this
    /// unconditionally per event rather than gating on kind itself) or an
    /// unchanged Task block.
    ///
    /// This is the mapper's half of the plan story: "did a Task block change
    /// in a way the client hasn't seen." The pump uses a `true` result to
    /// decide a full plan rebuild ([`task_plan_entries`] via
    /// [`Self::build_plan`]) is worth attempting on the live per-event path.
    /// `session/load` replay and the resync sweep skip this gate — they
    /// already walk every block, so they rebuild unconditionally and let
    /// [`Self::build_plan`]'s own diff against the last emitted plan be the
    /// idempotence guarantee those paths need.
    pub fn note_task(&mut self, block: &BlockSnapshot) -> bool {
        if block.kind != BlockKind::Task {
            return false;
        }
        let mark = task_mark(block);
        let changed = self.task_marks.get(&block.id) != Some(&mark);
        self.task_marks.insert(block.id, mark);
        changed
    }

    /// Rebuild the whole-context task plan from `blocks` (must be document
    /// order — see [`task_plan_entries`]) and return the `plan` update to
    /// send, or `None` when it is identical to the plan already emitted (or
    /// baselined by [`Self::baseline_plan`]).
    ///
    /// This is the ONE rebuild-and-emit path: the live pump (gated by
    /// [`Self::note_task`]), `session/load` replay, and the resync sweep all
    /// call it, so a client always receives the CURRENT full task list —
    /// never a partial patch, never a duplicate.
    pub fn build_plan(&mut self, blocks: &[BlockSnapshot]) -> Option<SessionUpdate> {
        let entries = task_plan_entries(blocks);
        if self.last_plan.as_ref() == Some(&entries) {
            return None;
        }
        self.last_plan = Some(entries.clone());
        Some(SessionUpdate::Plan(Plan::new(entries)))
    }

    /// Establish the plan baseline without emitting — `session/new`
    /// bootstrap, mirroring [`Self::mark_seen`]: rc-seeded Task blocks
    /// should not be narrated at a client that just opened the session.
    pub fn baseline_plan(&mut self, blocks: &[BlockSnapshot]) {
        self.last_plan = Some(task_plan_entries(blocks));
    }

    /// Rebuild the context-window usage gauge from `info`, returning `None` if
    /// the window is unknown/zero or `(used, window)` is unchanged.
    /// `UsageUpdate.cost` is omitted (no cumulative dollar counter exists).
    pub fn build_usage(&mut self, info: &ContextInfo) -> Option<SessionUpdate> {
        let window = info.context_window.filter(|&w| w > 0)?;
        let used = info.context_used_tokens.unwrap_or(0);
        if self.last_usage == Some((used, window)) {
            return None;
        }
        self.last_usage = Some((used, window));
        Some(SessionUpdate::UsageUpdate(UsageUpdate::new(used, window)))
    }

    /// Establish the usage baseline without emitting — `session/new` and
    /// `session/resume` bootstrap, mirroring [`Self::baseline_plan`]: a
    /// client that just opened or resumed a session should not be narrated
    /// a usage figure out of nowhere mid-attachment; it sees one at the next
    /// turn boundary, from [`Self::build_usage`]. A `None`/zero window
    /// leaves `last_usage` untouched (there is nothing honest to baseline).
    pub fn baseline_usage(&mut self, info: &ContextInfo) {
        if let Some(window) = info.context_window.filter(|&w| w > 0) {
            let used = info.context_used_tokens.unwrap_or(0);
            self.last_usage = Some((used, window));
        }
    }

    /// Translate the current state of `block` into the updates not yet sent.
    ///
    /// Returns an empty vec when nothing changed, so it is safe (and cheap) to
    /// call on every event that touches a block.
    pub fn observe(&mut self, block: &BlockSnapshot) -> Vec<SessionUpdate> {
        match block.kind {
            BlockKind::Text | BlockKind::Notification | BlockKind::Drift => {
                self.observe_message(block)
            }
            BlockKind::Thinking => self
                .take_delta(block)
                .map(|d| vec![SessionUpdate::AgentThoughtChunk(text_chunk(&d))])
                .unwrap_or_default(),
            BlockKind::ToolCall => self.observe_tool_call(block),
            BlockKind::ToolResult => self.observe_tool_result(block),
            BlockKind::Error => self.observe_error(block),
            // Task DOES have an honest ACP v1 shape (`plan`) but it's
            // whole-context, not per-block — this pure single-block method
            // can't build it. See `note_task`/`build_plan`/
            // `task_plan_entries` and `session::run_pump`, which rebuild and
            // emit the full plan whenever a Task block changes.
            BlockKind::Task => Vec::new(),
            // Trace is model-hidden rc plumbing; File/Resource have no
            // honest ACP v1 shape yet.
            BlockKind::Trace | BlockKind::File | BlockKind::Resource => Vec::new(),
        }
    }

    fn observe_message(&mut self, block: &BlockSnapshot) -> Vec<SessionUpdate> {
        // Claim the armed suppression for the first unseen user block.
        if self.armed
            && block.role == Role::User
            && block.kind == BlockKind::Text
            && !self.emitted.contains_key(&block.id)
        {
            self.armed = false;
            self.suppressed.insert(block.id);
        }
        if self.suppressed.contains(&block.id) {
            // Still advance the mark so un-suppressing later does not replay
            // the whole block.
            self.emitted.insert(block.id, mark_for(&block.content));
            return Vec::new();
        }
        let Some(delta) = self.take_delta(block) else {
            return Vec::new();
        };
        let chunk = text_chunk(&delta);
        match block.role {
            Role::Model | Role::System => vec![SessionUpdate::AgentMessageChunk(chunk)],
            Role::User => vec![SessionUpdate::UserMessageChunk(chunk)],
            // Tool/Asset text outside a ToolResult has no message lane.
            Role::Tool | Role::Asset => Vec::new(),
        }
    }

    fn observe_tool_call(&mut self, block: &BlockSnapshot) -> Vec<SessionUpdate> {
        let id = tool_call_id(block.id);
        let status = acp_tool_status(block.status);
        let raw_input = block
            .tool_input
            .as_deref()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());

        let is_kaijutsu = Self::is_kaijutsu_origin(block);
        self.tool_is_kaijutsu.insert(block.id, is_kaijutsu);
        let meta = self.tool_call_meta_for(is_kaijutsu);
        if self.announced.insert(block.id) {
            self.tool_status.insert(block.id, status);
            let mut call = ToolCall::new(id, tool_title(block))
                .kind(acp_tool_kind(block.tool_kind, block.tool_name.as_deref()))
                .status(status);
            if !meta.is_empty() {
                call = call.meta(meta);
            }
            if let Some(input) = raw_input {
                call = call.raw_input(input);
            }
            return vec![SessionUpdate::ToolCall(call)];
        }

        // Already announced — patch only what moved.
        if self.tool_status.get(&block.id) == Some(&status) {
            return Vec::new();
        }
        self.tool_status.insert(block.id, status);
        let mut update = ToolCallUpdate::new(id, ToolCallUpdateFields::new().status(status));
        if !meta.is_empty() {
            update = update.meta(meta);
        }
        vec![SessionUpdate::ToolCallUpdate(update)]
    }

    fn observe_tool_result(&mut self, block: &BlockSnapshot) -> Vec<SessionUpdate> {
        // A result patches the call it points at. Without the link we have
        // nothing to patch, so the result stands alone as its own ACP tool
        // call — better a duplicate entry than a silently dropped result.
        let target = block.tool_call_id.unwrap_or(block.id);
        let id = tool_call_id(target);

        let status = if block.is_error {
            ToolCallStatus::Failed
        } else {
            acp_tool_status(block.status)
        };

        // Result text is a full replace, not a delta: ACP's `content` field on
        // tool_call_update replaces the array wholesale. Streaming shell output
        // therefore re-sends the accumulated text on each op — chatty, but
        // correct, and it is what the ACP shape actually offers.
        let body = kaijutsu_types::shell_envelope::join_streams(&block.content, block.stderr.as_deref().unwrap_or(""));

        let changed_status = self.tool_status.get(&target) != Some(&status);
        let changed_body = self.emitted.get(&block.id).map(|m| m.len).unwrap_or(0)
            != block.content.chars().count()
            || (changed_status && !body.is_empty());
        if !changed_status && !changed_body {
            return Vec::new();
        }
        self.tool_status.insert(target, status);
        self.emitted.insert(block.id, mark_for(&block.content));

        let mut fields = ToolCallUpdateFields::new().status(status);
        if !body.is_empty() {
            fields = fields.content(vec![ToolCallContent::from(body)]);
        }
        if let Some(code) = block.exit_code {
            fields = fields.raw_output(serde_json::json!({ "exit_code": code }));
        }
        // The target may never have been announced (a result whose call block
        // we missed). ACP tolerates an update for an unknown id less well than
        // a create, so announce first.
        let is_kaijutsu = self
            .tool_is_kaijutsu
            .get(&target)
            .copied()
            .unwrap_or_else(|| Self::is_kaijutsu_origin(block));
        let meta = self.tool_call_meta_for(is_kaijutsu);
        let mut out = Vec::new();
        if self.announced.insert(target) {
            let mut call = ToolCall::new(tool_call_id(target), tool_title(block)).status(status);
            if !meta.is_empty() {
                call = call.meta(meta.clone());
            }
            out.push(SessionUpdate::ToolCall(call));
        }
        let mut update = ToolCallUpdate::new(id, fields);
        if !meta.is_empty() {
            update = update.meta(meta);
        }
        out.push(SessionUpdate::ToolCallUpdate(update));
        out
    }

    fn observe_error(&mut self, block: &BlockSnapshot) -> Vec<SessionUpdate> {
        // An Error block attached to a tool call is that call failing. A free
        // Error block is something the human needs to see, and ACP v1 has no
        // error lane — an agent message is the honest place for it.
        if let Some(target) = block.tool_call_id {
            let Some(delta) = self.take_delta(block) else {
                return Vec::new();
            };
            self.tool_status.insert(target, ToolCallStatus::Failed);
            let is_kaijutsu = self
                .tool_is_kaijutsu
                .get(&target)
                .copied()
                .unwrap_or(false);
            let meta = self.tool_call_meta_for(is_kaijutsu);
            let mut update = ToolCallUpdate::new(
                tool_call_id(target),
                ToolCallUpdateFields::new()
                    .status(ToolCallStatus::Failed)
                    .content(vec![ToolCallContent::from(delta)]),
            );
            if !meta.is_empty() {
                update = update.meta(meta);
            }
            return vec![SessionUpdate::ToolCallUpdate(update)];
        }
        self.take_delta(block)
            .map(|d| vec![SessionUpdate::AgentMessageChunk(text_chunk(&d))])
            .unwrap_or_default()
    }

    /// Whether every message-lane block and tool call/result in `blocks` has
    /// been emitted to this client (used to avoid resolving `session/prompt`
    /// while `TurnCompleted` has outrun block-lane chunks).
    pub fn caught_up_with(&self, blocks: &[BlockSnapshot]) -> bool {
        self.first_undelivered(blocks).is_none()
    }

    /// The first block [`Self::caught_up_with`] still waits on.
    pub fn first_undelivered<'a>(&self, blocks: &'a [BlockSnapshot]) -> Option<&'a BlockSnapshot> {
        let tail_delivered =
            |b: &BlockSnapshot| self.emitted.get(&b.id).map(|m| m.len).unwrap_or(0) >= b.content.chars().count();
        blocks.iter().find(|b| !match b.kind {
            BlockKind::Text | BlockKind::Thinking | BlockKind::Notification | BlockKind::Drift => {
                self.suppressed.contains(&b.id) || tail_delivered(b)
            }
            // A call settles when announced; its result when its body and
            // status reached the client. The turn's end rides another lane
            // than its blocks, so without these the response can beat the
            // last call (docs/issues.md, H4).
            BlockKind::ToolCall => self.announced.contains(&b.id),
            // A result still running (a background job) settles once
            // announced: the response does not wait on the job.
            BlockKind::ToolResult => {
                let status = if b.is_error { ToolCallStatus::Failed } else { acp_tool_status(b.status) };
                let target = b.tool_call_id.unwrap_or(b.id);
                match status {
                    ToolCallStatus::Completed | ToolCallStatus::Failed => {
                        tail_delivered(b) && self.tool_status.get(&target) == Some(&status)
                    }
                    _ => self.announced.contains(&target),
                }
            }
            _ => true,
        })
    }

    /// Whether this mapper has emitted the `tool_call` that announces `call`.
    pub fn has_announced(&self, call: BlockId) -> bool {
        self.announced.contains(&call)
    }

    /// Whether the result linked to a tool call has reached the ACP mapper.
    /// Unlike message tails, tool output is a replace-style patch and needs
    /// its own delivery fence before a command prompt may finish.
    pub fn delivered_tool_result(&self, blocks: &[BlockSnapshot], call_id: BlockId) -> bool {
        blocks.iter().any(|block| {
            block.kind == BlockKind::ToolResult
                && block.tool_call_id == Some(call_id)
                && self.emitted.contains_key(&block.id)
        })
    }

    /// Return the not-yet-emitted suffix of `block.content` and advance the mark.
    ///
    /// ACP message-chunk streams are append-only, whereas kaijutsu blocks can be
    /// edited anywhere. We verify `prefix_hash(content, mark.len) == mark.hash`
    /// before emitting; if the block shrank or diverged before the mark, we log
    /// loudly and return `None` rather than emitting a corrupted suffix.
    fn take_delta(&mut self, block: &BlockSnapshot) -> Option<String> {
        match self.classify_delta(block) {
            DeltaOutcome::Delta(d) => Some(d),
            DeltaOutcome::Unchanged | DeltaOutcome::Shrank | DeltaOutcome::Diverged => None,
        }
    }

    /// Pure classification of `take_delta`'s three non-append outcomes,
    /// split out so tests can assert on a returned value instead of
    /// scraping `tracing` log output for the words "shrank"/"diverged" —
    /// the latter depends on a thread-local `tracing` dispatch that a
    /// contended `cargo test --workspace` run can drop an event from.
    /// `take_delta` still emits the loud `tracing::warn!` for production
    /// diagnostics; this just makes the *outcome* observable without it.
    fn classify_delta(&mut self, block: &BlockSnapshot) -> DeltaOutcome {
        let Some(mark) = self.emitted.get(&block.id).copied() else {
            // Never observed before: the whole thing is new.
            let fresh = mark_for(&block.content);
            self.emitted.insert(block.id, fresh);
            return if fresh.len > 0 {
                DeltaOutcome::Delta(block.content.clone())
            } else {
                DeltaOutcome::Unchanged
            };
        };

        let total = block.content.chars().count();

        if total < mark.len {
            // Content shrank (an edit, a delete, a resync rebuild). ACP
            // cannot un-send text, so the client keeps the stale tail — but
            // it hears about it, rather than the mark silently re-pegging as
            // if nothing had happened.
            tracing::warn!(
                block = %block.id.to_key(),
                was_chars = mark.len,
                now_chars = total,
                "ACP: block content shrank mid-stream; client keeps the \
                 stale tail — message-chunk updates cannot be un-sent"
            );
            self.emitted.insert(block.id, mark_for(&block.content));
            return DeltaOutcome::Shrank;
        }

        // total >= mark.len: only safe to treat as an append if the chars
        // already emitted are still exactly there.
        if prefix_hash(&block.content, mark.len) != mark.hash {
            tracing::warn!(
                block = %block.id.to_key(),
                was_chars = mark.len,
                now_chars = total,
                "ACP: block content diverged mid-stream (text at or before \
                 the already-emitted mark changed, not just appended after \
                 it); refusing to emit a suffix delta — it would corrupt the \
                 client's copy. Client keeps its stale text until a full \
                 resync/reload"
            );
            self.emitted.insert(block.id, mark_for(&block.content));
            return DeltaOutcome::Diverged;
        }

        if total == mark.len {
            return DeltaOutcome::Unchanged;
        }

        let delta: String = block.content.chars().skip(mark.len).collect();
        self.emitted.insert(block.id, mark_for(&block.content));
        DeltaOutcome::Delta(delta)
    }
}

/// Outcome of [`UpdateMapper::classify_delta`] — the three non-append cases
/// carried as data, not just as a log line, so a test (or a future caller)
/// can tell them apart without depending on global `tracing` dispatch state.
#[derive(Debug, PartialEq, Eq)]
enum DeltaOutcome {
    /// Nothing new since the last mark (exact repeat, or an empty fresh
    /// block).
    Unchanged,
    /// The already-emitted prefix is still a prefix of the current content;
    /// carries the new suffix.
    Delta(String),
    /// Current content is shorter than what was already emitted.
    Shrank,
    /// Current content changed at or before the already-emitted mark, not
    /// purely after it.
    Diverged,
}

/// This block's plan-relevant identity: the fields whose change makes the
/// whole-context plan worth rebuilding.
fn task_mark(block: &BlockSnapshot) -> (String, TaskStatus) {
    (block.content.clone(), block.task_status)
}

/// `TaskStatus` → ACP `PlanEntryStatus`. `None` for `Cancelled` — see
/// [`task_plan_entries`]'s doc comment for why it's omitted rather than
/// mapped onto one of the three ACP states.
fn task_status_to_plan_status(status: TaskStatus) -> Option<PlanEntryStatus> {
    match status {
        TaskStatus::Open => Some(PlanEntryStatus::Pending),
        TaskStatus::InProgress => Some(PlanEntryStatus::InProgress),
        TaskStatus::Done => Some(PlanEntryStatus::Completed),
        TaskStatus::Cancelled => None,
    }
}

/// The nesting prefix for a flattened subtask, repeated once per ancestor
/// level. ACP's `PlanEntry` has no hierarchy field, so nesting rides along
/// on `content` instead of being dropped.
const SUBTASK_PREFIX: &str = "↳ ";

/// Build ACP plan entries from `blocks` (must be in document order).
///
/// Cancelled tasks are omitted; subtasks flatten via pre-order DFS over
/// `parent_id` with [`SUBTASK_PREFIX`] per nesting level; priority defaults
/// to `Medium` since kaijutsu Task blocks carry no priority field.
fn task_plan_entries(blocks: &[BlockSnapshot]) -> Vec<PlanEntry> {
    let task_ids: HashSet<BlockId> = blocks
        .iter()
        .filter(|b| b.kind == BlockKind::Task)
        .map(|b| b.id)
        .collect();

    // children[parent] = that parent's direct Task children, document order.
    // `None` is the root bucket (including tasks whose parent_id isn't a
    // Task in this set).
    let mut children: HashMap<Option<BlockId>, Vec<&BlockSnapshot>> = HashMap::new();
    for task in blocks.iter().filter(|b| b.kind == BlockKind::Task) {
        let parent = task.parent_id.filter(|p| task_ids.contains(p));
        children.entry(parent).or_default().push(task);
    }

    fn walk(
        parent: Option<BlockId>,
        depth: usize,
        children: &HashMap<Option<BlockId>, Vec<&BlockSnapshot>>,
        entries: &mut Vec<PlanEntry>,
    ) {
        let Some(kids) = children.get(&parent) else {
            return;
        };
        for task in kids {
            if let Some(status) = task_status_to_plan_status(task.task_status) {
                let content = if depth == 0 {
                    task.content.clone()
                } else {
                    format!("{}{}", SUBTASK_PREFIX.repeat(depth), task.content)
                };
                entries.push(PlanEntry::new(content, PlanEntryPriority::Medium, status));
            }
            walk(Some(task.id), depth + 1, children, entries);
        }
    }

    let mut entries = Vec::new();
    walk(None, 0, &children, &mut entries);
    entries
}

pub(crate) fn text_chunk(text: &str) -> ContentChunk {
    ContentChunk::new(ContentBlock::Text(TextContent::new(text)))
}

fn tool_title(block: &BlockSnapshot) -> String {
    block
        .tool_name
        .clone()
        .unwrap_or_else(|| match block.tool_kind {
            Some(KjToolKind::Shell) => "shell".to_string(),
            Some(KjToolKind::Mcp) => "mcp tool".to_string(),
            Some(KjToolKind::Builtin) => "builtin".to_string(),
            Some(KjToolKind::Hosted) => "hosted tool".to_string(),
            None => "tool".to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::{ContextId, PrincipalId, Status};

    fn block(kind: BlockKind, role: Role, content: &str, seq: u64) -> BlockSnapshot {
        kaijutsu_types::BlockSnapshotBuilder::new(
            BlockId::new(ContextId::new(), PrincipalId::new(), seq),
            kind,
        )
        .role(role)
        .content(content)
        .build()
    }

    fn mapper() -> UpdateMapper {
        UpdateMapper::new(SessionId::new("test-session"))
    }

    /// A `BlockKind::Task` snapshot. `ctx` is shared across a test's tasks so
    /// `parent_id` can name a sibling by `BlockId` (subtask blocks live in
    /// the same context as their parent).
    fn task(
        ctx: ContextId,
        seq: u64,
        content: &str,
        status: TaskStatus,
        parent: Option<BlockId>,
    ) -> BlockSnapshot {
        let mut builder = kaijutsu_types::BlockSnapshotBuilder::new(
            BlockId::new(ctx, PrincipalId::new(), seq),
            BlockKind::Task,
        )
        .role(Role::Tool)
        .content(content)
        .task_status(status);
        if let Some(p) = parent {
            builder = builder.parent_id(p);
        }
        builder.build()
    }

    fn plan_entries(update: &SessionUpdate) -> Vec<PlanEntry> {
        match update {
            SessionUpdate::Plan(plan) => plan.entries.clone(),
            other => panic!("not a plan: {other:?}"),
        }
    }

    /// A task that disappears from the block list must produce a NEW plan.
    ///
    /// The live pump's `BlockDeleted` arm used to `continue` before
    /// `doc.apply_event`, so a deleted block survived in the mirror and the
    /// plan kept listing it until a resync rebuilt the document. The pump now
    /// applies the delete and rebuilds; this pins the half that decides
    /// whether anything is sent — `build_plan` must notice the shorter list
    /// rather than dedupe it away against the previous plan.
    #[test]
    fn build_plan_re_emits_when_a_task_disappears() {
        let ctx = ContextId::new();
        let mut m = mapper();
        let t1 = task(ctx, 1, "first", TaskStatus::Open, None);
        let t2 = task(ctx, 2, "second", TaskStatus::Open, None);

        let both = m
            .build_plan(&[t1.clone(), t2.clone()])
            .expect("first plan must emit");
        assert_eq!(plan_entries(&both).len(), 2);

        // Same list again: nothing changed, so nothing is sent.
        assert!(
            m.build_plan(&[t1.clone(), t2.clone()]).is_none(),
            "an unchanged plan must not be re-sent"
        );

        // t2 deleted — the plan is now shorter and MUST be re-emitted.
        let after = m
            .build_plan(std::slice::from_ref(&t1))
            .expect("a deleted task must produce a new plan");
        let entries = plan_entries(&after);
        assert_eq!(entries.len(), 1, "deleted task must leave the plan");
        assert!(
            entries.iter().all(|e| e.content != "second"),
            "the deleted task must not still be listed: {entries:?}"
        );
    }

    /// Deleting something that was never a task must NOT churn the plan —
    /// the pump calls `build_plan` after every deletion and relies on this
    /// dedupe to stay quiet for ordinary blocks.
    #[test]
    fn build_plan_stays_quiet_when_a_non_task_disappears() {
        let ctx = ContextId::new();
        let mut m = mapper();
        let t1 = task(ctx, 1, "only", TaskStatus::Open, None);
        let chatter = block(BlockKind::Text, Role::Model, "hello", 9);

        assert!(m.build_plan(&[t1.clone(), chatter.clone()]).is_some());
        assert!(
            m.build_plan(std::slice::from_ref(&t1)).is_none(),
            "removing a non-Task block leaves the plan identical, so the pump \
             must send nothing"
        );
    }

    /// A `ContextInfo` carrying only the two usage fields `build_usage`/
    /// `baseline_usage` read; every other field is a harmless default —
    /// same fixture shape as `bridge.rs`/`rank.rs`'s test-only `ContextInfo`
    /// builders.
    fn context_info_with_usage(window: Option<u64>, used_tokens: Option<u64>) -> ContextInfo {
        ContextInfo {
            id: ContextId::new(),
            label: String::new(),
            forked_from: None,
            provider: String::new(),
            model: String::new(),
            created_at: 0,
            trace_id: [0; 16],
            fork_kind: None,
            archived: false,
            concluded_at: None,
            keywords: Vec::new(),
            top_block_preview: None,
            live_status: Status::Pending,
            last_activity_at: None,
            track_id: None,
            promoted_at: None,
            pinned_slot: None,
            demoted_at: None,
            paused_at: None,
            context_window: window,
            context_used_tokens: used_tokens,
            last_call_at: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_ttl_secs: None,
            input_tokens: None,
            cost: None,
            side_costs: Vec::new(),
            performer: None,
            performed_by_person: false,
            is_root_console: false,
            is_console: false,
            is_mcp_session: false,
            hud: Default::default(),
            context_used_pct: None,
            background_running_count: 0,
            background_oldest_running_started_at: None,
            background_last_finished_at: None,
            background_last_finished_status: None,
            background_last_exit_code: None,
            origin_host: None,
            cwd: None,
        }
    }

    fn usage_update(update: &SessionUpdate) -> &UsageUpdate {
        match update {
            SessionUpdate::UsageUpdate(u) => u,
            other => panic!("not a usage update: {other:?}"),
        }
    }

    /// An unknown context window emits no `UsageUpdate` (never a fabricated denominator).
    #[test]
    fn build_usage_emits_nothing_when_the_context_window_is_unknown() {
        let mut m = mapper();
        let info = context_info_with_usage(None, Some(12_345));
        assert!(
            m.build_usage(&info).is_none(),
            "an unknown window must never be papered over with a fabricated \
             denominator"
        );
    }

    /// A `Some(0)` window is a config error, not a measurement — dividing by
    /// it would yield `NaN`/`+Inf`, and the kernel's own
    /// `context_used_pct` treats it as unknown for exactly that reason. This
    /// mapper must agree, not silently ship a `size: 0` that a client would
    /// render as a confident (and wrong) 0-token window.
    #[test]
    fn build_usage_treats_a_zero_window_as_unknown() {
        let mut m = mapper();
        let info = context_info_with_usage(Some(0), Some(10));
        assert!(m.build_usage(&info).is_none());
    }

    /// A known window with no completed call yet is a genuine, honest zero —
    /// not the same "unknown" as a missing window. `used` must come through
    /// as `0`, not be swallowed into silence.
    #[test]
    fn build_usage_reports_a_real_zero_when_the_window_is_known_but_nothing_ran_yet() {
        let mut m = mapper();
        let info = context_info_with_usage(Some(8_192), None);
        let update = m.build_usage(&info).expect("a known window must always emit");
        let u = usage_update(&update);
        assert_eq!(u.used, 0);
        assert_eq!(u.size, 8_192);
    }

    /// ACP's `UsageUpdate.cost` is a cumulative dollar figure we do not
    /// track (the kernel keeps a last-call snapshot, never a running spend
    /// counter). Leaving it unset is the honest choice — setting it to
    /// anything would be inventing a number, which is the one thing this
    /// hunk exists to refuse.
    #[test]
    fn build_usage_never_fabricates_a_cost() {
        let mut m = mapper();
        let info = context_info_with_usage(Some(4_096), Some(200));
        let update = m.build_usage(&info).unwrap();
        assert_eq!(usage_update(&update).cost, None);
    }

    /// Same dedup contract `build_plan` gives the plan: an identical repeat
    /// must not re-fire, so the live pump can call `build_usage` on every
    /// turn boundary without a firehose of no-op updates.
    #[test]
    fn build_usage_stays_quiet_on_an_identical_repeat() {
        let mut m = mapper();
        let info = context_info_with_usage(Some(4_096), Some(200));
        assert!(m.build_usage(&info).is_some(), "first observation must emit");
        assert!(
            m.build_usage(&info).is_none(),
            "an unchanged usage figure must not be re-sent"
        );

        let grown = context_info_with_usage(Some(4_096), Some(512));
        assert!(
            m.build_usage(&grown).is_some(),
            "a moved figure must emit again"
        );
    }

    /// `baseline_usage` seeds state silently (`session/new`/`session/resume`
    /// bootstrap) — a client that just attached should not be narrated a
    /// usage figure out of nowhere. A subsequent `build_usage` call for the
    /// SAME figure must stay quiet, exactly like `baseline_plan`.
    #[test]
    fn baseline_usage_seeds_state_without_emitting() {
        let mut m = mapper();
        let info = context_info_with_usage(Some(2_048), Some(100));
        m.baseline_usage(&info);
        assert!(
            m.build_usage(&info).is_none(),
            "baseline already covered this exact figure; build_usage must stay silent"
        );

        let moved = context_info_with_usage(Some(2_048), Some(150));
        assert!(
            m.build_usage(&moved).is_some(),
            "usage that moves past the baseline must still emit"
        );
    }

    /// An unknown window at bootstrap must leave the baseline untouched —
    /// there is nothing honest to seed, and `build_usage` must still refuse
    /// to emit for the same info afterward.
    #[test]
    fn baseline_usage_is_a_no_op_when_the_window_is_unknown() {
        let mut m = mapper();
        let info = context_info_with_usage(None, Some(10));
        m.baseline_usage(&info);
        assert!(m.build_usage(&info).is_none());
    }

    fn chunk_text(u: &SessionUpdate) -> String {
        let c = match u {
            SessionUpdate::AgentMessageChunk(c)
            | SessionUpdate::AgentThoughtChunk(c)
            | SessionUpdate::UserMessageChunk(c) => c,
            other => panic!("not a chunk: {other:?}"),
        };
        match &c.content {
            ContentBlock::Text(t) => t.text.clone(),
            other => panic!("not text: {other:?}"),
        }
    }

    // ── stop reasons ────────────────────────────────────────────────────────

    #[test]
    fn stop_reasons_map_one_to_one() {
        assert_eq!(
            acp_stop_reason(TurnCompletedStopReason::EndTurn),
            StopReason::EndTurn
        );
        assert_eq!(
            acp_stop_reason(TurnCompletedStopReason::MaxTokens),
            StopReason::MaxTokens
        );
        assert_eq!(
            acp_stop_reason(TurnCompletedStopReason::MaxIterations),
            StopReason::MaxTurnRequests
        );
    }

    #[test]
    fn both_cancel_flavours_collapse_to_cancelled() {
        assert_eq!(
            acp_stop_reason(TurnCompletedStopReason::CancelledSoft),
            StopReason::Cancelled
        );
        assert_eq!(
            acp_stop_reason(TurnCompletedStopReason::CancelledImmediate),
            StopReason::Cancelled
        );
    }

    #[test]
    fn block_status_maps_to_tool_status() {
        assert_eq!(acp_tool_status(Status::Pending), ToolCallStatus::Pending);
        assert_eq!(acp_tool_status(Status::Running), ToolCallStatus::InProgress);
        assert_eq!(acp_tool_status(Status::Done), ToolCallStatus::Completed);
        assert_eq!(acp_tool_status(Status::Error), ToolCallStatus::Failed);
    }

    /// ACP has no state for "stopped on an unanswered question", so this
    /// mapping is lossy either way. It must lose toward `Pending` (nothing
    /// ran) and never toward `Failed` — an ACP client told a gated call
    /// failed learns the one thing the pending-gate path exists to prevent.
    #[test]
    fn a_waiting_block_is_not_reported_to_acp_as_failed() {
        assert_eq!(acp_tool_status(Status::Waiting), ToolCallStatus::Pending);
        assert_ne!(acp_tool_status(Status::Waiting), ToolCallStatus::Failed);
    }

    // ── tool kind classification ────────────────────────────────────────────

    #[test]
    fn tool_name_beats_engine_for_affordance() {
        // A builtin named `read` is a Read, not an Other.
        assert_eq!(
            acp_tool_kind(Some(KjToolKind::Builtin), Some("builtin.file.read")),
            AcpToolKind::Read
        );
        assert_eq!(
            acp_tool_kind(Some(KjToolKind::Mcp), Some("kaijutsu:edit")),
            AcpToolKind::Edit
        );
        assert_eq!(
            acp_tool_kind(Some(KjToolKind::Mcp), Some("ripgrep_search")),
            AcpToolKind::Search
        );
    }

    /// Kaijutsu's own tools are named whole: `shell_write` runs a command,
    /// it does not edit a file, and `read_shell_operation` reads.
    #[test]
    fn kaijutsu_tools_are_matched_by_their_whole_name() {
        for name in ["shell", "shell_write", "kaijutsu:shell_write"] {
            assert_eq!(acp_tool_kind(Some(KjToolKind::Builtin), Some(name)), AcpToolKind::Execute, "{name}");
        }
        assert_eq!(
            acp_tool_kind(Some(KjToolKind::Builtin), Some("read_shell_operation")),
            AcpToolKind::Read
        );
    }

    #[test]
    fn engine_is_the_fallback_when_the_name_says_nothing() {
        assert_eq!(
            acp_tool_kind(Some(KjToolKind::Shell), None),
            AcpToolKind::Execute
        );
        assert_eq!(
            acp_tool_kind(Some(KjToolKind::Mcp), Some("consult")),
            AcpToolKind::Other
        );
        assert_eq!(acp_tool_kind(None, None), AcpToolKind::Other);
    }

    // ── text streaming ──────────────────────────────────────────────────────

    #[test]
    fn assistant_text_streams_as_deltas_not_repeats() {
        let mut m = mapper();
        let mut b = block(BlockKind::Text, Role::Model, "Hel", 1);
        let first = m.observe(&b);
        assert_eq!(chunk_text(&first[0]), "Hel");

        b.content = "Hello there".to_string();
        let second = m.observe(&b);
        assert_eq!(second.len(), 1);
        assert_eq!(chunk_text(&second[0]), "lo there");
    }

    #[test]
    fn observing_an_unchanged_block_emits_nothing() {
        let mut m = mapper();
        let b = block(BlockKind::Text, Role::Model, "done", 1);
        assert_eq!(m.observe(&b).len(), 1);
        assert!(m.observe(&b).is_empty());
    }

    #[test]
    fn deltas_are_char_wise_not_byte_wise() {
        // A byte-indexed delta would slice this mid-codepoint and hand the
        // client a broken frame.
        let mut m = mapper();
        let mut b = block(BlockKind::Text, Role::Model, "日本", 1);
        assert_eq!(chunk_text(&m.observe(&b)[0]), "日本");
        b.content = "日本語".to_string();
        assert_eq!(chunk_text(&m.observe(&b)[0]), "語");
    }

    // ── take_delta divergence (mid-content mutation, not a tail append) ────

    #[test]
    fn pure_append_still_emits_only_the_suffix() {
        // Regression guard for the hot path: LLM streaming is many small
        // appends in a row, and each one must emit only its own new text —
        // re-sending the whole growing block on every op would be a
        // performance disaster.
        let mut m = mapper();
        let mut b = block(BlockKind::Text, Role::Model, "T", 1);
        assert_eq!(chunk_text(&m.observe(&b)[0]), "T");
        for suffix in ["h", "e", " quick", " brown fox"] {
            b.content.push_str(suffix);
            let out = m.observe(&b);
            assert_eq!(out.len(), 1, "each append is exactly one chunk: {out:?}");
            assert_eq!(chunk_text(&out[0]), suffix);
        }
        assert_eq!(b.content, "The quick brown fox");
    }

    #[test]
    fn mid_content_insertion_does_not_corrupt_the_tail() {
        // Local text "abcdef" (seen=6). Kernel splices "X" at offset 0 →
        // "Xabcdef" (total=7). The old count-only mark did `skip(6)`,
        // handing back "f" — appended to the client's stale "abcdef" that
        // renders "abcdeff". Silent corruption, not cosmetic drift.
        let mut m = mapper();
        let mut b = block(BlockKind::Text, Role::Model, "abcdef", 1);
        assert_eq!(chunk_text(&m.observe(&b)[0]), "abcdef");

        b.content = "Xabcdef".to_string();
        let out = m.observe(&b);
        assert!(
            out.is_empty(),
            "a non-append mutation must not fabricate a bogus suffix: {out:?}"
        );

        // The mark must have caught up to the CURRENT content — not stayed
        // pinned at the old length — so a subsequent genuine append streams
        // correctly again instead of re-triggering divergence forever.
        b.content = "Xabcdef more".to_string();
        let out2 = m.observe(&b);
        assert_eq!(
            chunk_text(&out2[0]),
            " more",
            "once re-pegged to the corrected content, real appends resume streaming"
        );
    }

    #[test]
    fn shrink_signals_instead_of_silently_re_pegging() {
        let mut m = mapper();
        let mut b = block(BlockKind::Text, Role::Model, "abcdef", 1);
        m.observe(&b);

        b.content = "abc".to_string();
        assert!(
            m.observe(&b).is_empty(),
            "ACP message-chunk lanes cannot un-send text, so a shrink cannot emit a delta"
        );

        // The mark re-pegs to the shrunk content so a later genuine append
        // is diffed against the truth, not treated as another divergence.
        b.content = "abcXYZ".to_string();
        let out = m.observe(&b);
        assert_eq!(chunk_text(&out[0]), "XYZ");
    }

    #[test]
    fn same_length_replacement_is_never_mistaken_for_no_change() {
        // "abcdef" -> "abcXef": the char count is unchanged, so the old
        // count-only mark thought nothing happened and emitted nothing —
        // the client's copy silently stopped matching the kernel's. There is
        // nothing ACP lets us send that would correct already-delivered
        // text, so the fix must still emit nothing here — but it must be
        // because a real replacement was detected and refused, not because
        // the mark never noticed.
        let mut m = mapper();
        let mut b = block(BlockKind::Text, Role::Model, "abcdef", 1);
        m.observe(&b);

        b.content = "abcXef".to_string();
        assert!(
            m.observe(&b).is_empty(),
            "same-length replace: nothing safe to emit over an append-only lane"
        );

        // Confirm the mark caught up to "abcXef" (not left pinned on the
        // stale "abcdef") by checking the next real append diffs correctly.
        b.content = "abcXef!!".to_string();
        let out = m.observe(&b);
        assert_eq!(chunk_text(&out[0]), "!!");
    }

    #[test]
    fn non_ascii_mid_content_splice_is_char_correct_not_byte_correct() {
        let mut m = mapper();
        let mut b = block(BlockKind::Text, Role::Model, "日本語", 1);
        assert_eq!(chunk_text(&m.observe(&b)[0]), "日本語");

        // Insert a multi-byte char in the middle — byte-indexed divergence
        // detection would slice mid-codepoint or misalign the comparison
        // entirely instead of cleanly detecting the splice.
        b.content = "日本ご語".to_string();
        assert!(
            m.observe(&b).is_empty(),
            "a mid-content multi-byte splice must not emit a corrupted suffix"
        );

        b.content = "日本ご語です".to_string();
        let out = m.observe(&b);
        assert_eq!(chunk_text(&out[0]), "です", "recovers to incremental streaming after re-pegging");
    }

    #[test]
    fn shrink_and_divergence_are_classified_not_silently_re_pegged() {
        // The whole point of this fix: silence-and-stale is a lesser sin than
        // silent corruption, but it is still a sin. Both non-append cases
        // must be distinguishable from a quiet no-op, not just re-peg and
        // move on. `take_delta`/`observe` still fold both into `None` (ACP
        // has nothing safe to send), so assert on `classify_delta`'s
        // returned outcome directly — a `DeltaOutcome::Shrank`/`Diverged`
        // value, not a scrape of `tracing` log text. Log-text assertion
        // depends on a thread-local `tracing` dispatch that a contended
        // `cargo test --workspace` run can drop an event from — asserting
        // on the return value removes that global-state dependency
        // entirely.
        let mut m = mapper();

        let mut shrinking = block(BlockKind::Text, Role::Model, "abcdef", 1);
        m.observe(&shrinking);
        shrinking.content = "abc".to_string();
        assert_eq!(m.classify_delta(&shrinking), DeltaOutcome::Shrank);

        let mut diverging = block(BlockKind::Text, Role::Model, "abcdef", 2);
        m.observe(&diverging);
        diverging.content = "Xabcdef".to_string();
        assert_eq!(m.classify_delta(&diverging), DeltaOutcome::Diverged);
    }

    #[test]
    fn thinking_rides_the_thought_lane() {
        let mut m = mapper();
        let b = block(BlockKind::Thinking, Role::Model, "hmm", 1);
        let out = m.observe(&b);
        assert!(matches!(out[0], SessionUpdate::AgentThoughtChunk(_)));
    }

    #[test]
    fn a_sibling_humans_message_reaches_the_client() {
        // Crosstalk is a feature: a human typing in the desktop app shows up
        // in the phone's transcript.
        let mut m = mapper();
        let b = block(BlockKind::Text, Role::User, "over here", 1);
        let out = m.observe(&b);
        assert!(matches!(out[0], SessionUpdate::UserMessageChunk(_)));
    }

    #[test]
    fn our_own_prompt_is_not_echoed_back() {
        let mut m = mapper();
        let b = block(BlockKind::Text, Role::User, "what we just sent", 1);
        m.suppress(b.id);
        assert!(m.observe(&b).is_empty());
    }

    #[test]
    fn trace_blocks_stay_hidden() {
        let mut m = mapper();
        let b = block(BlockKind::Trace, Role::System, "rc stdout", 1);
        assert!(m.observe(&b).is_empty());
    }

    // ── tool call create + patch ────────────────────────────────────────────

    #[test]
    fn tool_call_announces_once_then_patches() {
        let mut m = mapper();
        let mut b = block(BlockKind::ToolCall, Role::Model, "", 1);
        b.tool_name = Some("grep".into());
        b.tool_kind = Some(KjToolKind::Builtin);
        b.tool_input = Some(r#"{"pattern":"fn main"}"#.into());
        b.status = Status::Running;

        let created = m.observe(&b);
        assert_eq!(created.len(), 1);
        let SessionUpdate::ToolCall(call) = &created[0] else {
            panic!("expected a create, got {:?}", created[0]);
        };
        assert_eq!(call.title, "grep");
        assert_eq!(call.kind, AcpToolKind::Search);
        assert_eq!(call.status, ToolCallStatus::InProgress);
        assert!(call.raw_input.is_some());

        // Same status again: nothing to say.
        assert!(m.observe(&b).is_empty());

        b.status = Status::Done;
        let patched = m.observe(&b);
        assert_eq!(patched.len(), 1);
        let SessionUpdate::ToolCallUpdate(up) = &patched[0] else {
            panic!("expected a patch, got {:?}", patched[0]);
        };
        assert_eq!(up.tool_call_id, tool_call_id(b.id));
        assert_eq!(up.fields.status, Some(ToolCallStatus::Completed));
    }

    #[test]
    fn tool_result_patches_the_call_it_points_at() {
        let mut m = mapper();
        let mut call = block(BlockKind::ToolCall, Role::Model, "", 1);
        call.tool_name = Some("bash".into());
        call.status = Status::Running;
        m.observe(&call);

        let mut result = block(BlockKind::ToolResult, Role::Tool, "ok\n", 2);
        result.tool_call_id = Some(call.id);
        result.status = Status::Done;
        result.exit_code = Some(0);

        let out = m.observe(&result);
        // One patch, addressed to the CALL's id — not a second tool call.
        assert_eq!(out.len(), 1);
        let SessionUpdate::ToolCallUpdate(up) = &out[0] else {
            panic!("expected a patch, got {:?}", out[0]);
        };
        assert_eq!(up.tool_call_id, tool_call_id(call.id));
        assert_eq!(up.fields.status, Some(ToolCallStatus::Completed));
        assert!(up.fields.content.is_some());
    }

    #[test]
    fn an_orphan_tool_result_still_announces_itself() {
        // No `tool_call_id` link — better a standalone entry than a dropped
        // result.
        let mut m = mapper();
        let mut result = block(BlockKind::ToolResult, Role::Tool, "output", 1);
        result.status = Status::Done;
        let out = m.observe(&result);
        assert_eq!(out.len(), 2);
        assert!(matches!(out[0], SessionUpdate::ToolCall(_)));
        assert!(matches!(out[1], SessionUpdate::ToolCallUpdate(_)));
    }

    #[test]
    fn is_error_forces_failed_even_when_status_says_done() {
        let mut m = mapper();
        let mut result = block(BlockKind::ToolResult, Role::Tool, "boom", 1);
        result.status = Status::Done;
        result.is_error = true;
        let out = m.observe(&result);
        let SessionUpdate::ToolCallUpdate(up) = out.last().unwrap() else {
            panic!("expected a patch");
        };
        assert_eq!(up.fields.status, Some(ToolCallStatus::Failed));
    }

    #[test]
    fn stderr_rides_along_with_stdout() {
        let mut m = mapper();
        let mut result = block(BlockKind::ToolResult, Role::Tool, "out", 1);
        result.stderr = Some("warn".into());
        result.status = Status::Done;
        let out = m.observe(&result);
        let SessionUpdate::ToolCallUpdate(up) = out.last().unwrap() else {
            panic!("expected a patch");
        };
        let content = up.fields.content.as_ref().unwrap();
        let ToolCallContent::Content(c) = &content[0] else {
            panic!("expected inline content");
        };
        let ContentBlock::Text(t) = &c.content else {
            panic!("expected text");
        };
        assert_eq!(t.text, "out\n[stderr]\nwarn", "stderr is marked as the model reads it");
    }

    #[test]
    fn a_linked_error_block_fails_the_tool_call() {
        let mut m = mapper();
        let call = block(BlockKind::ToolCall, Role::Model, "", 1);
        let mut err = block(BlockKind::Error, Role::System, "permission denied", 2);
        err.tool_call_id = Some(call.id);
        let out = m.observe(&err);
        let SessionUpdate::ToolCallUpdate(up) = &out[0] else {
            panic!("expected a patch, got {:?}", out[0]);
        };
        assert_eq!(up.tool_call_id, tool_call_id(call.id));
        assert_eq!(up.fields.status, Some(ToolCallStatus::Failed));
    }

    #[test]
    fn a_free_error_block_reaches_the_human_as_a_message() {
        let mut m = mapper();
        let err = block(BlockKind::Error, Role::System, "kernel said no", 1);
        let out = m.observe(&err);
        assert_eq!(chunk_text(&out[0]), "kernel said no");
    }

    #[test]
    fn arming_before_the_write_wins_the_race_against_the_pump() {
        // The realistic order: we arm, submit, and the echo arrives before
        // `submit_input` has even returned us a block id.
        let mut m = mapper();
        m.arm_echo_suppression();
        let b = block(BlockKind::Text, Role::User, "our prompt", 1);
        assert!(m.observe(&b).is_empty(), "our own prompt must not echo");
        // Disarmed: the next user block is somebody else's and must come
        // through.
        let other = block(BlockKind::Text, Role::User, "a sibling typed", 2);
        assert_eq!(chunk_text(&m.observe(&other)[0]), "a sibling typed");
    }

    #[test]
    fn arming_does_not_swallow_assistant_text() {
        let mut m = mapper();
        m.arm_echo_suppression();
        let b = block(BlockKind::Text, Role::Model, "thinking out loud", 1);
        assert_eq!(chunk_text(&m.observe(&b)[0]), "thinking out loud");
    }

    #[test]
    fn mark_seen_catches_up_silently_after_a_resync() {
        let mut m = mapper();
        let mut b = block(BlockKind::Text, Role::Model, "already delivered", 1);
        m.mark_seen(&b);
        assert!(
            m.observe(&b).is_empty(),
            "resync must not replay the transcript"
        );
        b.content.push_str(" plus more");
        assert_eq!(chunk_text(&m.observe(&b)[0]), " plus more");
    }

    #[test]
    fn a_tool_call_counts_as_announced_once_its_create_is_emitted() {
        let mut m = mapper();
        let mut call = block(BlockKind::ToolCall, Role::Model, "", 1);
        call.tool_name = Some("shell_write".into());
        assert!(!m.has_announced(call.id));
        assert!(matches!(m.observe(&call)[0], SessionUpdate::ToolCall(_)));
        assert!(m.has_announced(call.id));
    }

    #[test]
    fn mark_seen_remembers_an_announced_tool_call() {
        let mut m = mapper();
        let mut call = block(BlockKind::ToolCall, Role::Model, "", 1);
        call.status = Status::Running;
        call.tool_name = Some("bash".into());
        m.mark_seen(&call);
        assert!(m.observe(&call).is_empty(), "no duplicate create");
        call.status = Status::Done;
        let out = m.observe(&call);
        assert!(matches!(out[0], SessionUpdate::ToolCallUpdate(_)));
    }

    /// Marks survive mirror resync so a full `observe()` sweep emits only unseen tails.
    #[test]
    fn resync_sweep_emits_exactly_the_gap() {
        let mut m = mapper();
        let mut b = block(BlockKind::Text, Role::Model, "seen before the lag", 1);
        assert_eq!(m.observe(&b).len(), 1, "delivered pre-gap");
        let mut call = block(BlockKind::ToolCall, Role::Model, "", 2);
        call.status = Status::Running;
        call.tool_name = Some("bash".into());
        assert!(!m.observe(&call).is_empty(), "announced pre-gap");

        // The gap: text grew, the tool call finished, a brand-new block
        // appeared. Then the pump resyncs and sweeps.
        b.content.push_str(" — and the part the gap swallowed");
        call.status = Status::Done;
        let fresh = block(BlockKind::Text, Role::Model, "the final report", 3);

        let mut swept = Vec::new();
        for blk in [&b, &call, &fresh] {
            swept.extend(m.observe(blk));
        }
        assert_eq!(swept.len(), 3, "one tail + one patch + one new block: {swept:?}");
        assert_eq!(chunk_text(&swept[0]), " — and the part the gap swallowed");
        assert!(matches!(swept[1], SessionUpdate::ToolCallUpdate(_)));
        assert_eq!(chunk_text(&swept[2]), "the final report");

        // Idempotent: a second sweep over unchanged state emits nothing.
        let mut again = Vec::new();
        for blk in [&b, &call, &fresh] {
            again.extend(m.observe(blk));
        }
        assert!(again.is_empty(), "second sweep must be silent: {again:?}");
    }

    /// The turn-end settle check: fully-emitted and suppressed message
    /// blocks count as caught up; a block with an undelivered tail does
    /// not; tool calls and results gate until delivered; other kinds never
    /// gate it. This is what `run_turn` polls
    /// before answering `session/prompt`, so `TurnCompleted` beating the
    /// last text chunks across lanes can no longer truncate the final
    /// answer at the client.
    #[test]
    fn caught_up_requires_every_message_tail_delivered() {
        let mut m = mapper();
        let mut b = block(BlockKind::Text, Role::Model, "the final report", 1);
        assert!(!m.caught_up_with(std::slice::from_ref(&b)), "nothing delivered yet");
        m.observe(&b);
        assert!(m.caught_up_with(std::slice::from_ref(&b)), "fully delivered");
        b.content.push_str(" — plus a tail still in flight");
        assert!(!m.caught_up_with(std::slice::from_ref(&b)), "undelivered tail must gate");

        // Suppressed (our own prompt echo) counts as caught up unseen.
        let prompt = block(BlockKind::Text, Role::User, "prompt", 2);
        m.suppress(prompt.id);
        assert!(m.caught_up_with(&[prompt]));

        // A tool call gates until it is announced, and its result until the
        // result's body and status are delivered: a prompt response that
        // beats them leaves Harbor a call that never settles (H4).
        let call = block(BlockKind::ToolCall, Role::Model, "{}", 3);
        assert!(!m.caught_up_with(std::slice::from_ref(&call)), "an unannounced call must gate");
        m.observe(&call);
        assert!(m.caught_up_with(std::slice::from_ref(&call)), "announced");
        let mut result = block(BlockKind::ToolResult, Role::Tool, "done", 4);
        result.tool_call_id = Some(call.id);
        assert!(!m.caught_up_with(&[call.clone(), result.clone()]), "an undelivered result must gate");
        m.observe(&result);
        assert!(m.caught_up_with(&[call.clone(), result.clone()]), "result delivered");
        result.content.push_str(" and more");
        assert!(!m.caught_up_with(&[call.clone(), result]), "an undelivered result tail must gate");

        // A result still running settles once announced: a background job
        // does not hold the response.
        let job = block(BlockKind::ToolCall, Role::Model, "{}", 6);
        let mut running = block(BlockKind::ToolResult, Role::Tool, "", 7);
        running.tool_call_id = Some(job.id);
        running.status = kaijutsu_types::Status::Running;
        assert!(!m.caught_up_with(std::slice::from_ref(&running)), "a running result of an unannounced call gates");
        m.observe(&job);
        m.observe(&running);
        assert!(m.caught_up_with(std::slice::from_ref(&running)), "an empty running result is settled");
        running.content.push_str("still going");
        assert!(m.caught_up_with(&[running]), "a running result does not wait for its tail");

        // Other non-message kinds never gate the settle.
        let task = block(BlockKind::Task, Role::Model, "unobserved", 5);
        assert!(m.caught_up_with(&[task]));
    }

    #[test]
    fn retain_marks_prunes_only_dead_blocks() {
        let mut m = mapper();
        let kept = block(BlockKind::Text, Role::Model, "kept", 1);
        let dead = block(BlockKind::Text, Role::Model, "dead", 2);
        m.observe(&kept);
        m.observe(&dead);
        m.retain_marks(|id| *id == kept.id);
        assert!(m.observe(&kept).is_empty(), "kept block's mark must survive");
        assert_eq!(
            chunk_text(&m.observe(&dead)[0]),
            "dead",
            "a pruned block observed again replays from zero (it is new again)"
        );
    }

    // ── task blocks → plan ──────────────────────────────────────────────────

    #[test]
    fn observe_never_emits_a_per_block_update_for_a_task() {
        // Task's shape (`plan`) is whole-context, not per-block — observe()
        // must stay silent for it no matter what changes; the pump builds
        // the plan separately via note_task/build_plan.
        let mut m = mapper();
        let t = task(ContextId::new(), 1, "buy milk", TaskStatus::Open, None);
        assert!(m.observe(&t).is_empty());
    }

    #[test]
    fn task_create_emits_a_plan_containing_it() {
        let ctx = ContextId::new();
        let mut m = mapper();
        let t = task(ctx, 1, "buy milk", TaskStatus::Open, None);

        assert!(m.note_task(&t), "a brand-new task is a change");
        let update = m.build_plan(std::slice::from_ref(&t)).expect("plan emitted");
        let entries = plan_entries(&update);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "buy milk");
        assert_eq!(entries[0].status, PlanEntryStatus::Pending);
        assert_eq!(entries[0].priority, PlanEntryPriority::Medium);
    }

    #[test]
    fn status_change_re_emits_with_the_new_status() {
        let ctx = ContextId::new();
        let mut m = mapper();
        let mut t = task(ctx, 1, "buy milk", TaskStatus::Open, None);
        m.note_task(&t);
        m.build_plan(&[t.clone()]).expect("first plan emitted");

        t.task_status = TaskStatus::InProgress;
        assert!(m.note_task(&t), "status flip is a change");
        let update = m.build_plan(&[t.clone()]).expect("re-emitted");
        assert_eq!(plan_entries(&update)[0].status, PlanEntryStatus::InProgress);

        t.task_status = TaskStatus::Done;
        assert!(m.note_task(&t));
        let update = m.build_plan(&[t]).expect("re-emitted again");
        assert_eq!(plan_entries(&update)[0].status, PlanEntryStatus::Completed);
    }

    #[test]
    fn a_non_task_change_emits_no_plan() {
        // note_task is the pump's gate: it must be a harmless no-op for any
        // other block kind, so a Text/ToolCall/whatever event never triggers
        // a plan rebuild.
        let mut m = mapper();
        let text = block(BlockKind::Text, Role::Model, "hello", 1);
        assert!(!m.note_task(&text));
        let tool_call = block(BlockKind::ToolCall, Role::Model, "", 2);
        assert!(!m.note_task(&tool_call));
    }

    #[test]
    fn identical_reobservation_emits_no_duplicate_plan() {
        // The resync sweep's contract: rebuilding from unchanged task state
        // must be silent, same as observe()'s idempotence for every other
        // kind.
        let ctx = ContextId::new();
        let mut m = mapper();
        let t = task(ctx, 1, "buy milk", TaskStatus::Open, None);
        m.note_task(&t);
        assert!(m.build_plan(std::slice::from_ref(&t)).is_some(), "first build emits");
        assert!(
            m.build_plan(&[t]).is_none(),
            "second build over unchanged state must be silent"
        );
    }

    #[test]
    fn load_replay_emits_exactly_one_plan_at_the_end() {
        // Mirrors run_pump's replay loop: observe() every block first (Task
        // never emits per-block), THEN one build_plan call over the whole
        // set — not one per task touched during replay.
        let ctx = ContextId::new();
        let mut m = mapper();
        let blocks = vec![
            task(ctx, 1, "buy milk", TaskStatus::Open, None),
            task(ctx, 2, "walk the dog", TaskStatus::Done, None),
        ];

        let mut replayed = Vec::new();
        for b in &blocks {
            replayed.extend(m.observe(b));
        }
        assert!(replayed.is_empty(), "no per-block updates during replay");

        let plan = m.build_plan(&blocks).expect("exactly one plan at the end");
        let entries = plan_entries(&plan);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].content, "buy milk");
        assert_eq!(entries[1].content, "walk the dog");

        // A second identical rebuild (e.g. a resync sweep immediately after
        // load with no task activity) must not duplicate it.
        assert!(m.build_plan(&blocks).is_none());
    }

    #[test]
    fn cancelled_tasks_are_omitted_from_the_plan() {
        let ctx = ContextId::new();
        let blocks = vec![
            task(ctx, 1, "buy milk", TaskStatus::Open, None),
            task(ctx, 2, "cancelled errand", TaskStatus::Cancelled, None),
        ];
        let entries = task_plan_entries(&blocks);
        assert_eq!(entries.len(), 1, "the cancelled task must not appear: {entries:?}");
        assert_eq!(entries[0].content, "buy milk");
    }

    #[test]
    fn a_task_cancelled_after_being_shown_disappears_on_the_next_plan() {
        // Cancelling isn't a delete — it's a status write like any other, so
        // it must round-trip through the normal note_task/build_plan path
        // and the entry must vanish from the rebuilt plan.
        let ctx = ContextId::new();
        let mut m = mapper();
        let mut t = task(ctx, 1, "buy milk", TaskStatus::Open, None);
        m.note_task(&t);
        let first = m.build_plan(&[t.clone()]).unwrap();
        assert_eq!(plan_entries(&first).len(), 1);

        t.task_status = TaskStatus::Cancelled;
        assert!(m.note_task(&t), "cancelling is a status change");
        let second = m.build_plan(&[t]).expect("plan changed — the entry dropped");
        assert!(plan_entries(&second).is_empty());
    }

    #[test]
    fn subtasks_flatten_in_dag_order_with_a_nesting_prefix() {
        let ctx = ContextId::new();
        let parent = task(ctx, 1, "plan the trip", TaskStatus::Open, None);
        let child_a = task(ctx, 2, "book flights", TaskStatus::Open, Some(parent.id));
        let grandchild = task(ctx, 3, "pick seats", TaskStatus::Open, Some(child_a.id));
        let child_b = task(ctx, 4, "book hotel", TaskStatus::Open, Some(parent.id));
        let other_root = task(ctx, 5, "unrelated errand", TaskStatus::Open, None);

        // Deliberately out of document order relative to the DAG to prove
        // flattening follows parent_id, not insertion position.
        let blocks = vec![
            parent.clone(),
            other_root,
            child_a.clone(),
            grandchild,
            child_b,
        ];
        let entries = task_plan_entries(&blocks);
        let contents: Vec<&str> = entries.iter().map(|e| e.content.as_str()).collect();
        assert_eq!(
            contents,
            vec![
                "plan the trip",
                "↳ book flights",
                "↳ ↳ pick seats",
                "↳ book hotel",
                "unrelated errand",
            ],
            "parent, then its subtree depth-first, then the next root"
        );
    }

    #[test]
    fn an_orphaned_parent_id_falls_back_to_root() {
        // A task whose parent_id points at a non-Task block (or a Task not
        // in this snapshot) must not be silently dropped from the plan.
        let ctx = ContextId::new();
        let stray_parent = BlockId::new(ctx, PrincipalId::new(), 99);
        let t = task(ctx, 1, "orphan", TaskStatus::Open, Some(stray_parent));
        let entries = task_plan_entries(std::slice::from_ref(&t));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].content, "orphan", "no nesting prefix — treated as root");
    }

    #[test]
    fn session_new_bootstrap_baselines_silently() {
        // mark_seen + baseline_plan (the session/new path) must not treat a
        // pre-existing rc-seeded task as new; the client should not be
        // narrated at for state that predates its connection.
        let ctx = ContextId::new();
        let mut m = mapper();
        let t = task(ctx, 1, "pre-seeded", TaskStatus::Open, None);
        m.mark_seen(&t);
        m.baseline_plan(std::slice::from_ref(&t));

        assert!(
            m.build_plan(&[t]).is_none(),
            "no drift from the baseline — nothing to emit"
        );
    }

    #[test]
    fn tool_call_notifications_stamp_kaijutsu_server_and_kernel_id() {
        let kid = KernelId::new();
        let mut m = mapper().with_kernel_id(kid);
        let ctx = ContextId::new();
        let call_id = BlockId::new(ctx, PrincipalId::new(), 1);
        let call_block = kaijutsu_types::BlockSnapshotBuilder::new(call_id, BlockKind::ToolCall)
            .role(Role::Model)
            .status(Status::Running)
            .tool_name("shell")
            .tool_kind(KjToolKind::Shell)
            .tool_input(r#"{"command":"kj whoami"}"#)
            .build();

        let updates = m.observe(&call_block);
        assert_eq!(updates.len(), 1);
        match &updates[0] {
            SessionUpdate::ToolCall(call) => {
                let meta = call.meta.as_ref().expect("ToolCall must carry _meta");
                assert_eq!(meta.get("server").and_then(|v| v.as_str()), Some("kaijutsu"));
                assert_eq!(
                    meta.get("kernel_id").and_then(|v| v.as_str()),
                    Some(kid.to_hex().as_str())
                );
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }

        let mut done_block = call_block.clone();
        done_block.status = Status::Done;
        let patch = m.observe(&done_block);
        assert_eq!(patch.len(), 1);
        match &patch[0] {
            SessionUpdate::ToolCallUpdate(update) => {
                let meta = update.meta.as_ref().expect("ToolCallUpdate must carry _meta");
                assert_eq!(meta.get("server").and_then(|v| v.as_str()), Some("kaijutsu"));
                assert_eq!(
                    meta.get("kernel_id").and_then(|v| v.as_str()),
                    Some(kid.to_hex().as_str())
                );
            }
            other => panic!("expected ToolCallUpdate, got {other:?}"),
        }

        // Error update attached to the same call preserves `_meta.server` + `kernel_id`.
        let err_block = kaijutsu_types::BlockSnapshotBuilder::new(
            BlockId::new(ctx, PrincipalId::new(), 2),
            BlockKind::Error,
        )
        .role(Role::System)
        .content("command failed")
        .tool_call_id(call_id)
        .build();
        let err_updates = m.observe(&err_block);
        assert_eq!(err_updates.len(), 1);
        match &err_updates[0] {
            SessionUpdate::ToolCallUpdate(update) => {
                let meta = update.meta.as_ref().expect("Error ToolCallUpdate must carry _meta");
                assert_eq!(meta.get("server").and_then(|v| v.as_str()), Some("kaijutsu"));
                assert_eq!(
                    meta.get("kernel_id").and_then(|v| v.as_str()),
                    Some(kid.to_hex().as_str())
                );
            }
            other => panic!("expected ToolCallUpdate, got {other:?}"),
        }

        // External/non-kaijutsu MCP tool must NOT falsely claim `_meta.server = "kaijutsu"`.
        let ext_id = BlockId::new(ctx, PrincipalId::new(), 3);
        let ext_block = kaijutsu_types::BlockSnapshotBuilder::new(ext_id, BlockKind::ToolCall)
            .role(Role::Model)
            .status(Status::Running)
            .tool_name("external_peer_b__shell")
            .tool_kind(KjToolKind::Mcp)
            .build();
        let ext_updates = m.observe(&ext_block);
        match &ext_updates[0] {
            SessionUpdate::ToolCall(call) => {
                let meta = call.meta.as_ref().expect("external call still carries kernel_id");
                assert!(
                    meta.get("server").is_none(),
                    "external MCP tool must not stamp server=kaijutsu: {meta:?}"
                );
                assert_eq!(
                    meta.get("kernel_id").and_then(|v| v.as_str()),
                    Some(kid.to_hex().as_str())
                );
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }
}
