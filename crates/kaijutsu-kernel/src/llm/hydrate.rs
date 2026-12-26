//! Block → message translation for the LLM conversation.
//!
//! `HydrationState` accumulates blocks into alternating user/assistant messages
//! with paired `tool_use`/`tool_result` batches. Shared by full-slice bootstrap
//! (`hydrate_from_blocks`) and incremental `ConversationMailbox::catch_up`.

use std::collections::{BTreeSet, HashMap, HashSet};

use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, ContentType, Role as BlockRole};

use super::{ContentBlock, LlmError, LlmResult, Message, MessageContent, Role};

/// Project a `Diff` block for the model: full-diff diffstat followed by whole-hunk
/// truncation (`kaijutsu_diff::truncate_to_bytes`), or plain-text fallback if unparseable.
pub(crate) fn project_diff_for_hydration(content: &str) -> String {
    match kaijutsu_diff::parse(content) {
        Ok(model) => {
            // Stat describes the full diff before hunk truncation.
            let stat = model.stat();
            let projected =
                kaijutsu_diff::truncate_to_bytes(&model, kaijutsu_diff::limits::MAX_HYDRATION_BYTES);
            format!("{stat}\n{}", kaijutsu_diff::format(&projected))
        }
        Err(e) => {
            let budget = kaijutsu_types::TOOL_CONTENT_HYDRATION_BUDGET;
            let body = if content.chars().count() > budget {
                let head: String = content.chars().take(budget).collect();
                format!("{head}\n...[truncated]")
            } else {
                content.to_string()
            };
            format!("[declared as a diff but does not parse ({e}); shown as plain text]\n{body}")
        }
    }
}

/// Accumulates blocks into outgoing `Message`s (`Clone` lets `ConversationMailbox`
/// take non-destructive snapshots).
#[derive(Clone)]
pub(crate) struct HydrationState {
    messages: Vec<Message>,
    /// The reply being folded, in log order: signed reasoning, each text
    /// block, and tool calls ([`Message::assistant_reply`]).
    assistant: Vec<ContentBlock>,
    tool_results: Vec<ContentBlock>,
    /// Pending user-initiated shell commands keyed by `ToolCall` `BlockId`.
    user_shell_pending: HashMap<BlockId, String>,
    /// Messages arriving mid-batch (attached media, user shell results), emitted after batch results.
    deferred: Vec<Message>,
    form: InstructionForm,
}

/// Whether a block belongs in model-visible history (shared with distillation).
pub(crate) fn is_history_eligible(block: &BlockSnapshot) -> bool {
    // An ephemeral model tool pair stays: the model already saw it, and
    // removing it changes signed assistant content the API must get back
    // unchanged.
    let model_tool_pair = block.tool_use_id.is_some()
        && matches!(block.kind, BlockKind::ToolCall | BlockKind::ToolResult);
    if (block.ephemeral && !model_tool_pair) || block.status == kaijutsu_types::Status::Draft || block.excluded {
        return false;
    }
    if matches!(block.kind, BlockKind::File | BlockKind::Trace) {
        return false;
    }
    // A load changes the request's tool list, not the conversation.
    if crate::mcp::loaded::is_tool_load(block) {
        return false;
    }
    if block.role == BlockRole::System
        && block.kind != BlockKind::Drift
        && block.kind != BlockKind::Error
        && block.kind != BlockKind::Notification
        && block.kind != BlockKind::Resource
        && block.kind != BlockKind::Task
    {
        return false;
    }
    // Withheld or omitted thinking has no text, only the signature the next
    // request sends back.
    let signed_thinking = block.kind == BlockKind::Thinking
        && block.signature.as_deref().is_some_and(|signature| !signature.is_empty());
    !block.content.is_empty()
        || signed_thinking
        || matches!(
            block.kind,
            BlockKind::ToolCall
                | BlockKind::ToolResult
                | BlockKind::Error
                | BlockKind::Notification
                | BlockKind::Resource
                | BlockKind::Task
        )
}

/// Whether a block is a kernel instruction to the model: a payload-less
/// `(System, Notification)` block the kernel authored, such as a completion
/// notice or the notice after a text-only reply. It hydrates in the
/// context's `InstructionForm`; a broker notification carries a payload and
/// stays a user message.
pub(crate) fn is_kernel_instruction(block: &BlockSnapshot) -> bool {
    block.role == BlockRole::System
        && block.kind == BlockKind::Notification
        && block.notification.is_none()
        && block.id.principal_id == kaijutsu_types::PrincipalId::system()
}

/// Whether a block is a turn-scoped instruction: a payload-less
/// `(System, Notification)` block marked `turn_scoped`, whoever wrote it,
/// such as the reminder an rc submit script adds. It hydrates like a kernel
/// instruction, marked so a provider that can clears it at the next user
/// message.
pub(crate) fn is_turn_scoped_instruction(block: &BlockSnapshot) -> bool {
    block.role == BlockRole::System
        && block.kind == BlockKind::Notification
        && block.notification.is_none()
        && block.turn_scoped
}

/// A drift arrival as a user message: the body inside a `<drift>` element
/// that names the sending context and the drift kind. A `</drift` in the
/// body is written `&lt;/drift`, so the body cannot end the element early.
pub(crate) fn drift_envelope(block: &BlockSnapshot) -> String {
    let source = block.source_context.map_or_else(|| "unknown".to_string(), |id| id.short());
    let kind = block.drift_kind.map_or("drift", |k| k.as_str());
    let body = escape_end_tag(&block.content, "</drift");
    format!("<drift from=\"context {source}\" kind=\"{kind}\">\n{body}\n</drift>")
}

fn escape_end_tag(content: &str, closing: &str) -> String {
    let mut body = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(at) = find_ascii_ci(rest, closing) {
        body.push_str(&rest[..at]);
        body.push_str("&lt;/");
        rest = &rest[at + 2..];
    }
    body.push_str(rest);
    body
}

/// The byte index of the first match of ASCII `needle` in `haystack`, ignoring
/// ASCII case.
fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    haystack.as_bytes().windows(needle.len()).position(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

/// How a message to the model from another player reaches it: a kernel
/// instruction or a drift arrival.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum InstructionForm {
    /// A kernel instruction is a system message at the block's point, which
    /// each provider sends as system text or as user text (`Role::System`).
    /// A drift arrival is a user message wrapped in a `<drift>` element
    /// ([`drift_envelope`]): another context's text is data, not instruction.
    #[default]
    SystemText,
    /// A `get_system_messages` call joined to the reply before it, and its
    /// result `{"messages":[...]}`. Consecutive messages share one call, in
    /// log order. Only a context offered the tool uses it.
    SystemMessagesTool,
}

/// The tool whose result carries messages in the `SystemMessagesTool` form.
pub(crate) const SYSTEM_MESSAGES_TOOL: &str = "get_system_messages";

/// The id of an emulated `get_system_messages` call starts with this and
/// names the first block the call carries, so every hydration sends the
/// same id.
const SYSTEM_CALL_PREFIX: &str = "kj_system_";

/// A `get_system_messages` result: compact JSON, `{"messages":[...]}`.
pub(crate) fn system_messages_result(messages: &[serde_json::Value]) -> String {
    serde_json::json!({ "messages": messages }).to_string()
}

/// One entry of a `get_system_messages` result: who sent it, and what.
fn system_message_entry(block: &BlockSnapshot) -> serde_json::Value {
    match block.kind {
        BlockKind::Drift => {
            let from = block.source_context
                .map_or_else(|| "unknown context".to_string(), |id| format!("context {}", id.short()));
            let kind = block.drift_kind.map_or("drift", |k| k.as_str());
            serde_json::json!({ "from": from, "kind": kind, "text": block.content })
        }
        _ => serde_json::json!({ "from": "kaijutsu", "text": block.content }),
    }
}

/// The id and entries of `message` when it is the result of an emulated
/// `get_system_messages` call.
fn system_messages_of(message: &Message) -> Option<(&str, Vec<serde_json::Value>)> {
    let (Role::User, MessageContent::Blocks(blocks)) = (message.role, &message.content) else { return None };
    let [ContentBlock::ToolResult { tool_use_id, content, is_error: false }] = &blocks[..] else { return None };
    if !tool_use_id.starts_with(SYSTEM_CALL_PREFIX) {
        return None;
    }
    let body: serde_json::Value = serde_json::from_str(content).ok()?;
    Some((tool_use_id, body.get("messages")?.as_array()?.clone()))
}

/// Add `entries` to the emulated `get_system_messages` result that ends
/// `messages`, or that only user text follows, such as a person's submit.
/// Returns whether they were added. Messages that arrive together share one
/// call, and the person's text stays after it.
fn join_system_messages(messages: &mut [Message], entries: &[serde_json::Value]) -> bool {
    let at = messages.iter().rposition(|message|
        !(message.role == Role::User && matches!(message.content, MessageContent::Text(_))));
    let Some(at) = at else { return false };
    let Some((id, mut joined)) = system_messages_of(&messages[at]) else { return false };
    let id = id.to_string();
    let answered = at.checked_sub(1).is_some_and(|i| matches!(&messages[i].content,
        MessageContent::Blocks(blocks) if messages[i].role == Role::Assistant
            && matches!(blocks.last(), Some(ContentBlock::ToolUse { id: call, .. }) if *call == id)));
    if !answered {
        return false;
    }
    joined.extend(entries.iter().cloned());
    messages[at] = Message::tool_results(vec![ContentBlock::ToolResult {
        tool_use_id: id, content: system_messages_result(&joined), is_error: false,
    }]);
    true
}

/// Append the messages a live turn delivers after those it already sent,
/// joined as hydration of the same log joins them: an emulated
/// `get_system_messages` call adds its entries to an open one
/// (`join_system_messages`), and a first one joins the reply before it.
pub(crate) fn append_delivered(messages: &mut Vec<Message>, delivered: Vec<Message>) {
    let mut delivered = delivered.into_iter().peekable();
    let mut first = true;
    while let Some(message) = delivered.next() {
        let after_reply = std::mem::take(&mut first);
        if is_system_call(&message)
            && let Some(result) = delivered.next_if(|result| system_messages_of(result).is_some())
        {
            let (_, entries) = system_messages_of(&result).expect("a system messages result");
            if join_system_messages(messages, &entries) {
                continue;
            }
            match messages.last_mut() {
                Some(reply) if after_reply && reply.role == Role::Assistant => {
                    let mut blocks = blocks_of(std::mem::replace(&mut reply.content, MessageContent::Blocks(Vec::new())));
                    blocks.extend(blocks_of(message.content));
                    reply.content = MessageContent::Blocks(blocks);
                }
                _ => messages.push(message),
            }
            messages.push(result);
            continue;
        }
        messages.push(message);
    }
}

/// Whether `message` is only an emulated `get_system_messages` call.
fn is_system_call(message: &Message) -> bool {
    message.role == Role::Assistant && matches!(&message.content, MessageContent::Blocks(blocks)
        if matches!(&blocks[..], [ContentBlock::ToolUse { id, name, .. }]
            if name == SYSTEM_MESSAGES_TOOL && id.starts_with(SYSTEM_CALL_PREFIX)))
}

fn blocks_of(content: MessageContent) -> Vec<ContentBlock> {
    match content {
        MessageContent::Text(text) => vec![ContentBlock::Text { text }],
        MessageContent::Blocks(blocks) => blocks,
    }
}

/// A standalone Error block as a message. A model stream error the kernel
/// recorded is a kernel fact about the turn, so it is system text; every
/// other error stays a user message.
fn standalone_error(block: &BlockSnapshot, envelope: String) -> Message {
    let stream = block.error.as_ref().is_some_and(|e| e.category == kaijutsu_types::ErrorCategory::Stream);
    if stream && block.role == BlockRole::System && block.id.principal_id == kaijutsu_types::PrincipalId::system() {
        Message::system(envelope)
    } else {
        Message::user(envelope)
    }
}

/// The provider's record a block carries. One that is missing or does not
/// parse cannot be replayed verbatim; it is named and goes to every dialect
/// as foreign, as an ordinary call or plain text.
fn provider_raw(block: &BlockSnapshot) -> crate::llm::ProviderRaw {
    match block.provider_payload.as_deref().map(serde_json::from_str::<crate::llm::ProviderRaw>) {
        Some(Ok(raw)) => raw,
        other => {
            tracing::error!(block_id = %block.id.to_key(), parsed = ?other.map(|r| r.map(|_| ())),
                "a hosted block's provider record is missing or unreadable; it hydrates as an ordinary call");
            crate::llm::ProviderRaw { dialect: "unrecorded".into(), block: serde_json::Value::Null }
        }
    }
}

impl HydrationState {
    pub(crate) fn new() -> Self {
        Self::in_form(InstructionForm::default())
    }

    pub(crate) fn in_form(form: InstructionForm) -> Self {
        Self {
            messages: Vec::new(),
            assistant: Vec::new(),
            tool_results: Vec::new(),
            user_shell_pending: HashMap::new(),
            deferred: Vec::new(),
            form,
        }
    }

    /// A message to the model from another player, in this state's form.
    /// `text` is the system message the `SystemText` form sends.
    fn system_message(&mut self, block: &BlockSnapshot, text: String) {
        if self.form == InstructionForm::SystemText {
            self.flush_all();
            let message = Message::system(text);
            self.messages.push(if block.turn_scoped { message.turn_scoped() } else { message });
            return;
        }
        // Reasoning with no reply to carry it is dropped, as at any flush.
        if !self.has_reply() {
            self.flush_assistant();
        }
        let entry = system_message_entry(block);
        let idle = !self.has_reply() && self.tool_results.is_empty() && self.deferred.is_empty();
        if idle && join_system_messages(&mut self.messages, std::slice::from_ref(&entry)) {
            return;
        }
        self.flush_tool_results();
        if self.has_tool_uses() {
            self.flush_assistant();
        }
        let id = format!("{SYSTEM_CALL_PREFIX}{}_{}", block.id.principal_id.short(), block.id.seq);
        // The call joins a reply still being folded, as the live turn joins
        // it to the reply it replays.
        self.assistant.push(ContentBlock::ToolUse { id: id.clone(), name: SYSTEM_MESSAGES_TOOL.to_string(),
            input: serde_json::json!({}), signature: None });
        self.flush_assistant();
        self.messages.push(Message::tool_results(vec![ContentBlock::ToolResult {
            tool_use_id: id, content: system_messages_result(&[entry]), is_error: false,
        }]));
    }

    /// Fold one block into the in-progress session.
    ///
    /// `parent` is only consulted for `BlockKind::Error` blocks, which
    /// can fold their content into the parent `ToolResult` if it
    /// hasn't been flushed yet. Pass `None` when the parent isn't
    /// available or known — the Error block falls back to a standalone
    /// user message.
    pub(crate) fn translate_block(
        &mut self,
        block: &BlockSnapshot,
        parent: Option<&BlockSnapshot>,
    ) {
        if !is_history_eligible(block) {
            return;
        }

        // A change of effort is only that; its text is for people.
        if let Some(effort) = crate::llm::effort::changed(block) {
            self.flush_all();
            self.messages.push(Message {
                role: crate::llm::Role::User,
                content: MessageContent::Blocks(vec![ContentBlock::Effort { effort }]),
                turn_scoped: false,
            });
            return;
        }

        match (block.role, block.kind) {
            // A hosted call and its result ride inside the reply that made
            // them, in place; they open no tool batch.
            (_, BlockKind::ToolCall) if block.tool_kind == Some(kaijutsu_types::ToolKind::Hosted) => {
                self.flush_tool_results();
                let input = block.tool_input.as_deref().and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or(serde_json::Value::Null);
                self.assistant.push(ContentBlock::HostedCall {
                    id: block.tool_use_id.clone().unwrap_or_else(|| block.id.to_key()),
                    name: block.tool_name.clone().unwrap_or_default(),
                    input,
                    raw: provider_raw(block),
                });
            }
            (_, BlockKind::ToolResult) if block.tool_kind == Some(kaijutsu_types::ToolKind::Hosted) => {
                let call_id = block.tool_use_id.clone().unwrap_or_default();
                let name = self.assistant.iter().find_map(|b| match b {
                    ContentBlock::HostedCall { id, name, .. } if *id == call_id => Some(name.clone()),
                    _ => None,
                });
                // Repaired, as an orphaned tool_result is: excluding the call
                // (`kj stage exclude`) must not refuse every later turn.
                let Some(name) = name else {
                    tracing::warn!(block_id = %block.id.to_key(), call = %call_id,
                        "dropping a hosted result whose call is not in its reply from hydration");
                    return;
                };
                self.assistant.push(ContentBlock::HostedResult {
                    call_id,
                    name,
                    content: block.content.clone(),
                    is_error: block.is_error,
                    raw: provider_raw(block),
                });
            }
            (BlockRole::User, BlockKind::Text) => {
                self.flush_all();
                // Scheduled self-drives retain their plain prompt.
                let message = match block.drive_source().filter(|id| *id != block.id.context_id) {
                    Some(source) => {
                        let body = escape_end_tag(&block.content, "</drive");
                        Message::user(format!("<drive from=\"context {}\">\n{body}\n</drive>", source.short()))
                    }
                    None => Message::user(&block.content),
                };
                self.messages.push(message);
            }
            (BlockRole::User, BlockKind::ToolCall) => {
                // User-initiated shell command — extract the code and wait for
                // the paired ToolResult to emit a single user message. Nothing
                // is flushed here: a model batch still waiting for results
                // stays open.
                let code = block
                    .tool_input
                    .as_ref()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                    .and_then(|v| v.get("code").and_then(|c| c.as_str().map(String::from)))
                    .unwrap_or_else(|| block.content.clone());
                self.user_shell_pending.insert(block.id, code);
            }
            (_, BlockKind::Thinking) => {
                // Only signed Thinking blocks rehydrate (Anthropic rejects unsigned thinking).
                let Some(signature) = block.signature.clone() else {
                    tracing::warn!(
                        block_id = %block.id.to_key(),
                        bytes = block.content.len(),
                        "dropping a Thinking block with no continuity signature from hydration"
                    );
                    return;
                };
                // A new assistant turn begins — flush any pending tool results
                // from the prior turn, and if the prior assistant turn ended on
                // unanswered tool calls (e.g. interrupted before results ran),
                // flush that assistant batch first so the two turns do not merge.
                self.flush_tool_results();
                if self.has_tool_uses() {
                    self.flush_assistant();
                }
                // One entry per Thinking block, in log order, so each
                // signature stays paired with its own text.
                self.assistant.push(ContentBlock::Reasoning { text: block.content.clone(), signature: Some(signature) });
            }
            (BlockRole::Model, BlockKind::Text) => {
                // Flush pending tool results (or an unanswered tool-call batch
                // from a prior turn) before accumulating assistant text.
                self.flush_tool_results();
                if self.has_tool_uses() {
                    self.flush_assistant();
                }
                self.assistant.push(match block.provider_payload {
                    Some(_) => ContentBlock::CitedText { text: block.content.clone(), citations: provider_raw(block) },
                    None => ContentBlock::Text { text: block.content.clone() },
                });
            }
            (BlockRole::Model, BlockKind::ToolCall) => {
                // Flush pending tool results before accumulating tool uses
                self.flush_tool_results();
                let tool_use_id = block.tool_use_id.clone().unwrap_or_else(|| {
                    tracing::warn!(
                        block_id = %block.id.to_key(),
                        "ToolCall block missing tool_use_id, falling back to block ID"
                    );
                    block.id.to_key()
                });
                let name = block.tool_name.clone().unwrap_or_default();
                let input = block
                    .tool_input
                    .as_ref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or(serde_json::Value::Null);
                self.assistant.push(ContentBlock::ToolUse {
                    id: tool_use_id,
                    name,
                    input,
                    signature: block.signature.clone(),
                });
            }
            (BlockRole::Asset, BlockKind::Text) => {
                // Asset role, content_type Media, content holds the CAS hash
                // (image, audio, or video). Surface it as a Media content
                // block; the server-side path resolves the hash to bytes and
                // the CAS-recorded type before the request goes out, and each
                // provider sends what its API reads.
                if block.content_type == ContentType::Media {
                    let message = Message {
                        role: Role::User,
                        content: MessageContent::Blocks(vec![ContentBlock::Media {
                            hash: block.content.clone(),
                            media_type: ContentType::Media.as_mime().to_string(),
                            data_base64: None,
                        }]),
                        turn_scoped: false,
                    };
                    self.push_after_open_batch(message);
                }
                // Other Asset content types stay skipped (no current producer).
            }
            (BlockRole::Tool, BlockKind::Text) => {
                // Tool-authored rich content (svg_block / abc_block /
                // diff_block). Surface as a user message envelope so the
                // model can read back its own output on the next turn (A1).
                // Plain text from tools stays skipped — only typed content
                // (Svg/Abc/Diff) is worth round-tripping.
                match block.content_type {
                    // Diff gets the same envelope but its own body: a diffstat
                    // plus whole-hunk-bounded content. See
                    // [`project_diff_for_hydration`] for why the generic
                    // char-count truncation is unsafe here specifically.
                    ContentType::Diff => {
                        let body = project_diff_for_hydration(&block.content);
                        let envelope = kaijutsu_types::format_tool_content_envelope(block, &body);
                        self.flush_all();
                        self.messages.push(Message::user(envelope));
                    }
                    ContentType::Svg | ContentType::Abc => {
                        let envelope = kaijutsu_types::format_tool_content_for_llm(block);
                        self.flush_all();
                        self.messages.push(Message::user(envelope));
                    }
                    _ => {
                        // Skip — no rich content to surface.
                    }
                }
            }
            (BlockRole::Tool, BlockKind::ToolResult) => {
                // A shell command can emit typed content — `kj diff` sets the
                // ToolResult block's content_type to `text/x-diff`. That is the
                // *other* producer of diff blocks, and it enters hydration here
                // rather than through the (Tool, Text) arm above, so the same
                // projection has to be applied on both roads. Everything else
                // passes through as the command wrote it.
                // Empty content is left alone: an interrupted or still-empty
                // ToolResult is not a zero-file diff, and saying "0 files,
                // +0 −0" would invent a fact.
                let projected = (block.content_type == ContentType::Diff
                    && !block.content.is_empty())
                .then(|| project_diff_for_hydration(&block.content));
                let stdout = projected.as_deref().unwrap_or(&block.content);

                let user_code = block
                    .tool_call_id
                    .and_then(|id| self.user_shell_pending.remove(&id));
                if let Some(code) = user_code {
                    // User-initiated shell result → one user message, after
                    // any model batch that is still open.
                    let output = stdout.trim();
                    let message = if output.is_empty() {
                        Message::user(format!("[User ran `{}`]", code))
                    } else {
                        Message::user(format!("[User ran `{}`]\n{}", code, output))
                    };
                    self.push_after_open_batch(message);
                } else {
                    // Agent-initiated tool result — existing logic
                    self.flush_assistant();
                    let tool_use_id = block
                        .tool_use_id
                        .clone()
                        .or_else(|| {
                            tracing::warn!(
                                block_id = %block.id.to_key(),
                                "ToolResult block missing tool_use_id, falling back to tool_call_id"
                            );
                            block.tool_call_id.map(|id| id.to_key())
                        })
                        .unwrap_or_else(|| {
                            tracing::warn!(
                                block_id = %block.id.to_key(),
                                "ToolResult block missing both tool_use_id and tool_call_id, falling back to block ID"
                            );
                            block.id.to_key()
                        });
                    let content = model_tool_result_text(block, stdout);
                    self.tool_results.push(ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error: block.is_error,
                    });
                }
            }
            (_, BlockKind::Drift) if self.form == InstructionForm::SystemText => {
                // A drift arrival is data from a peer, so it reaches the
                // model as a user message, never at system authority. It
                // follows an open tool batch's results.
                self.push_after_open_batch(Message::user(drift_envelope(block)));
            }
            (_, BlockKind::Drift) => self.system_message(block, String::new()),
            (_, BlockKind::Error) => {
                // A result a model turn sent already carries this envelope.
                if parent.is_some_and(|p| p.kind == BlockKind::ToolResult && p.model_content.is_some()) {
                    return;
                }
                // Error blocks: fold into parent ToolResult content if possible,
                // otherwise emit as standalone user message.
                let envelope = kaijutsu_types::format_error_for_llm(block);

                let parent_is_tool_result =
                    parent.is_some_and(|p| p.kind == BlockKind::ToolResult);

                if parent_is_tool_result {
                    let parent_tool_use_id = parent.and_then(|p| p.tool_use_id.as_deref());

                    let folded = if let Some(target_id) = parent_tool_use_id {
                        self.tool_results
                            .iter_mut()
                            .find_map(|tr| {
                                if let ContentBlock::ToolResult {
                                    tool_use_id,
                                    content,
                                    ..
                                } = tr
                                {
                                    if tool_use_id == target_id {
                                        content.push_str("\n\n");
                                        content.push_str(&envelope);
                                        Some(())
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            })
                            .is_some()
                    } else {
                        false
                    };

                    if !folded {
                        // Parent's tool_result already flushed or not found — standalone
                        self.flush_all();
                        self.messages.push(standalone_error(block, envelope));
                    }
                } else {
                    self.flush_all();
                    self.messages.push(standalone_error(block, envelope));
                }
            }
            (BlockRole::Asset, BlockKind::Notification) => {
                // A dropped-media description occupies the same place as the asset:
                // after any open tool batch, never between a call and its result.
                self.push_after_open_batch(Message::user(kaijutsu_types::format_notification_for_llm(block)));
            }
            (_, BlockKind::Notification) if is_kernel_instruction(block) || is_turn_scoped_instruction(block) => {
                // A kernel instruction to the model, such as a completion
                // notice, is never a user message, and neither is a
                // turn-scoped one.
                self.system_message(block, block.content.clone());
            }
            (_, BlockKind::Notification) => {
                // Notification blocks (D-34): surface broker tool/log events to the
                // LLM as a user message so the model sees tool-world changes.
                let envelope = kaijutsu_types::format_notification_for_llm(block);
                self.flush_all();
                self.messages.push(Message::user(envelope));
            }
            (_, BlockKind::Resource) => {
                // Resource blocks (D-34, D-43): surface MCP resource contents to
                // the LLM as a user message with an XML envelope so the model sees
                // the read-through body (truncated per
                // RESOURCE_CONTENT_HYDRATION_BUDGET).
                let envelope = kaijutsu_types::format_resource_for_llm(block);
                self.flush_all();
                self.messages.push(Message::user(envelope));
            }
            (_, BlockKind::Task) => {
                // One-time appended user message (mirrors Notification); edits do not rewrite history.
                let envelope = kaijutsu_types::format_task_for_llm(block);
                self.flush_all();
                self.messages.push(Message::user(envelope));
            }
            _ => {
                // Skip unexpected role/kind combinations
            }
        }
    }

    /// Consume the state and repair tool pairing in one message-sequence walk.
    ///
    /// Each assistant call batch is closed before another message is emitted:
    /// keep adjacent results, synthesize errors for missing results, and drop
    /// orphaned results. Non-result content follows the completed result batch.
    /// Duplicate calls/results are kept for the send-time validator to refuse;
    /// choosing one could hide conflicting calls or output.
    pub(crate) fn into_messages(mut self) -> Vec<Message> {
        self.flush_all();
        let mut repaired = Vec::with_capacity(self.messages.len() + 4);
        let mut pending = Vec::new();

        for (msg_idx, mut message) in self.messages.into_iter().enumerate() {
            let required = std::mem::take(&mut pending);
            if message.role == Role::User
                && let MessageContent::Blocks(blocks) = message.content
            {
                let expected: HashSet<&str> = required.iter().map(String::as_str).collect();
                let mut results = Vec::new();
                let mut content = Vec::new();
                for block in blocks {
                    if let ContentBlock::ToolResult { tool_use_id, .. } = &block {
                        if expected.contains(tool_use_id.as_str()) {
                            results.push(block);
                        } else {
                            tracing::warn!(
                                msg_idx,
                                tool_use_id,
                                "hydration repair: dropping orphaned tool_result (late arrival)"
                            );
                        }
                    } else {
                        content.push(block);
                    }
                }
                let has_results = !results.is_empty();
                complete_tool_results(&required, &mut results, msg_idx);
                if has_results {
                    results.extend(content);
                    repaired.push(Message::tool_results(results));
                } else {
                    if !results.is_empty() {
                        repaired.push(Message::tool_results(results));
                    }
                    if !content.is_empty() {
                        message.content = MessageContent::Blocks(content);
                        repaired.push(message);
                    }
                }
                continue;
            }

            let mut results = Vec::new();
            complete_tool_results(&required, &mut results, msg_idx);
            if !results.is_empty() {
                repaired.push(Message::tool_results(results));
            }
            if message.role == Role::Assistant
                && let MessageContent::Blocks(blocks) = &message.content
            {
                pending.extend(blocks.iter().filter_map(|block| match block {
                    ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                    _ => None,
                }));
            }
            repaired.push(message);
        }

        let mut results = Vec::new();
        complete_tool_results(&pending, &mut results, repaired.len());
        if !results.is_empty() {
            repaired.push(Message::tool_results(results));
        }
        repaired
    }

    /// Flush any pending assistant reasoning + text + tool_uses into a message.
    fn flush_assistant(&mut self) {
        let content = std::mem::take(&mut self.assistant);
        let reasoning = content.iter().filter(|b| matches!(b, ContentBlock::Reasoning { .. })).count();
        match Message::assistant_reply(content) {
            Some(message) => self.messages.push(message),
            // Lone Reasoning blocks can't stand as an assistant message (the
            // API requires accompanying text or tool_use), so they're dropped.
            None if reasoning > 0 => tracing::warn!(
                blocks = reasoning,
                "dropping Thinking with no text or tool use to carry it from hydration"
            ),
            None => {}
        }
    }

    /// Whether the reply being folded has text or a tool call to stand on.
    fn has_reply(&self) -> bool {
        self.assistant.iter().any(ContentBlock::stands_as_reply)
    }

    /// Whether the reply being folded made tool calls.
    fn has_tool_uses(&self) -> bool {
        self.assistant.iter().any(|b| matches!(b, ContentBlock::ToolUse { .. }))
    }

    /// Flush any pending tool results into a user message.
    fn flush_tool_results(&mut self) {
        if !self.tool_results.is_empty() {
            let results = std::mem::take(&mut self.tool_results);
            self.messages.push(Message::tool_results(results));
        }
        self.messages.append(&mut self.deferred);
    }

    /// Push `message` now, or defer it while a model's tool batch is open
    /// (calls or results not yet flushed), so it follows the batch's results.
    fn push_after_open_batch(&mut self, message: Message) {
        if !self.has_tool_uses() && self.tool_results.is_empty() {
            self.flush_all();
            self.messages.push(message);
        } else {
            self.deferred.push(message);
        }
    }

    /// Flush everything pending (assistant then tool results).
    fn flush_all(&mut self) {
        self.flush_assistant();
        self.flush_tool_results();
    }

    /// Inject a synthetic `[N blocks outside hydration window]` user-role seam between kept runs.
    pub(crate) fn push_seam(&mut self, archived: usize) {
        self.flush_all();
        self.messages
            .push(Message::user(format!("[{archived} blocks outside hydration window]")));
    }
}

pub(crate) const ESTIMATED_TOKENS_PER_AUDIO_VIDEO: u64 = 6000;

/// Flat per-image estimate used because `ContentBlock::Media.data_base64` is `None` in `&[Message]`.
pub(crate) const ESTIMATED_TOKENS_PER_IMAGE: u64 = 1600;

/// Rough bytes-per-token ratio (undercounts dense code/JSON; caller warns at 90% of window).
const BYTES_PER_TOKEN: u64 = 4;

const PER_MESSAGE_TOKEN_OVERHEAD: u64 = 4;

fn bytes_to_tokens(bytes: usize) -> u64 {
    (bytes as u64) / BYTES_PER_TOKEN
}

fn estimate_block(block: &ContentBlock) -> u64 {
    match block {
        ContentBlock::Text { text } => bytes_to_tokens(text.len()),
        ContentBlock::Reasoning { text, .. } => bytes_to_tokens(text.len()),
        ContentBlock::ToolUse { name, input, .. } => {
            // Serialized JSON length + the tool name — a failed serialization
            // (shouldn't happen for a `serde_json::Value` we built ourselves)
            // degrades to 0 extra bytes rather than panicking; this is an
            // estimate, not a correctness-critical path.
            let input_len = serde_json::to_string(input).map(|s| s.len()).unwrap_or(0);
            bytes_to_tokens(name.len() + input_len)
        }
        ContentBlock::ToolResult { content, .. } => bytes_to_tokens(content.len()),
        // The provider bills its own record of the block, encrypted results
        // included, as input when it is replayed.
        ContentBlock::HostedCall { raw, .. } | ContentBlock::HostedResult { raw, .. } => {
            bytes_to_tokens(raw.block.to_string().len())
        }
        ContentBlock::Effort { .. } => 0,
        ContentBlock::CitedText { text, citations } => bytes_to_tokens(text.len() + citations.block.to_string().len()),
        ContentBlock::Media { media_type, .. } => {
            if media_type.starts_with("audio/") || media_type.starts_with("video/") {
                ESTIMATED_TOKENS_PER_AUDIO_VIDEO
            } else {
                ESTIMATED_TOKENS_PER_IMAGE
            }
        }
    }
}

fn estimate_message_content(content: &MessageContent) -> u64 {
    match content {
        MessageContent::Text(text) => bytes_to_tokens(text.len()),
        MessageContent::Blocks(blocks) => blocks.iter().map(estimate_block).sum(),
    }
}

/// Advisory provider-agnostic token estimate for pre-flight window warnings.
pub(crate) fn estimate_tokens(messages: &[Message]) -> u64 {
    messages
        .iter()
        .map(|m| PER_MESSAGE_TOKEN_OVERHEAD + estimate_message_content(&m.content))
        .sum()
}

/// Close a call batch with explicit errors for every missing result.
fn complete_tool_results(required: &[String], results: &mut Vec<ContentBlock>, msg_idx: usize) {
    let covered: HashSet<String> = results.iter().filter_map(|block| match block {
        ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
        _ => None,
    }).collect();
    for id in required {
        if !covered.contains(id) {
            tracing::warn!(
                msg_idx,
                tool_use_id = id,
                "hydration repair: synthesizing tool_result for orphaned tool_use"
            );
            results.push(ContentBlock::ToolResult {
                tool_use_id: id.clone(),
                content: "Tool execution was interrupted (context was forked or pruned)".into(),
                is_error: true,
            });
        }
    }
}

fn pairing_error(msg_idx: usize, detail: impl std::fmt::Display) -> LlmError {
    LlmError::InvalidRequest(format!(
        "Conversation tool pairing is invalid at message {msg_idx}: {detail}. \
         The turn was stopped before contacting the model. \
         Exclude the offending blocks and fork to rebuild conversation history."
    ))
}

/// Refuse malformed history before provider dispatch, including live appends.
///
/// Every assistant tool_use has exactly one result in the immediately next
/// user message. Results precede ordinary content; both roles and both
/// directions of the pairing are checked. This does not repair live history.
pub(crate) fn validate_tool_pairing(messages: &[Message]) -> LlmResult<()> {
    let mut pending = BTreeSet::new();
    for (msg_idx, message) in messages.iter().enumerate() {
        let mut unanswered = std::mem::take(&mut pending);
        let mut answered = HashSet::new();
        let mut saw_content = false;
        if let MessageContent::Blocks(blocks) = &message.content {
            for block in blocks {
                match block {
                    ContentBlock::ToolUse { id, .. } => {
                        if message.role != Role::Assistant {
                            return Err(pairing_error(msg_idx, format_args!("tool_use {id:?} must have assistant role")));
                        }
                        if !pending.insert(id.as_str()) {
                            return Err(pairing_error(msg_idx, format_args!("duplicate tool_use {id:?}")));
                        }
                    }
                    ContentBlock::ToolResult { tool_use_id, .. } => {
                        if message.role != Role::User {
                            return Err(pairing_error(msg_idx, format_args!("tool_result {tool_use_id:?} must have user role")));
                        }
                        if saw_content {
                            return Err(pairing_error(msg_idx, format_args!("tool_result {tool_use_id:?} must precede ordinary content")));
                        }
                        if !answered.insert(tool_use_id.as_str()) {
                            return Err(pairing_error(msg_idx, format_args!("duplicate tool_result {tool_use_id:?}")));
                        }
                        if !unanswered.remove(tool_use_id.as_str()) {
                            return Err(pairing_error(msg_idx, format_args!("tool_result {tool_use_id:?} has no tool_use in the preceding assistant message")));
                        }
                    }
                    _ => saw_content = true,
                }
            }
        }
        if !unanswered.is_empty() {
            return Err(pairing_error(msg_idx - 1, format_args!("tool_uses {unanswered:?} lack adjacent tool_results")));
        }
    }
    if !pending.is_empty() {
        return Err(pairing_error(messages.len() - 1, format_args!("tool_uses {pending:?} lack adjacent tool_results")));
    }
    Ok(())
}

/// The `tool_result` text a model reads for a settled result block. A model
/// turn stored the text it sent; replay it as sent, so a request extends the
/// one that turn made. Other results: stdout lives in `content` (`stdout`
/// here, after any diff projection), stderr in its own field, joined back
/// under a `[stderr]` line (`shell_envelope::join_streams`). A turn holding on its ask reads its settled result through
/// this too, so what it sends is what a later hydration replays.
pub(crate) fn model_tool_result_text(block: &kaijutsu_types::BlockSnapshot, stdout: &str) -> String {
    match &block.model_content {
        Some(sent) => sent.clone(),
        None => kaijutsu_types::shell_envelope::join_streams(stdout, block.stderr.as_deref().unwrap_or("")),
    }
}

#[cfg(test)]
mod pairing_repair_tests {
    use super::*;

    fn assistant_with_tool_use(id: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::ToolUse {
                id: id.to_string(),
                name: "shell".to_string(),
                input: serde_json::json!({}),
                signature: None,
            }]),
            turn_scoped: false,
        }
    }

    fn results(ids: &[&str]) -> Message {
        Message {
            role: Role::User,
            content: MessageContent::Blocks(
                ids.iter()
                    .map(|id| ContentBlock::ToolResult {
                        tool_use_id: (*id).to_string(),
                        content: "ok".into(),
                        is_error: false,
                    })
                    .collect(),
            ),
            turn_scoped: false,
        }
    }

    /// A result a model turn sent replays verbatim: not `content` plus
    /// `stderr`, and without folding its Error child in a second time.
    #[test]
    fn a_result_with_sent_text_replays_it_verbatim() {
        use kaijutsu_types::{BlockId, BlockSnapshotBuilder, ContextId, ErrorCategory, ErrorPayload, ErrorSeverity, PrincipalId, Role as BlockRole};
        let (ctx, who) = (ContextId::new(), PrincipalId::new());
        let call = BlockSnapshotBuilder::new(BlockId::new(ctx, who, 1), BlockKind::ToolCall)
            .role(BlockRole::Model).tool_name("shell").tool_input("{}").tool_use_id("t1").build();
        let result = BlockSnapshotBuilder::new(BlockId::new(ctx, who, 2), BlockKind::ToolResult)
            .role(BlockRole::Tool).parent_id(call.id).tool_call_id(call.id).tool_use_id("t1")
            .content("people read this").stderr("and this").is_error(true)
            .model_content("{\"stdout\":\"the model read this\"}").build();
        let payload = ErrorPayload { category: ErrorCategory::Tool, severity: ErrorSeverity::Error,
            code: None, detail: Some("boom".into()), span: None, source_kind: None };
        let error = BlockSnapshotBuilder::new(BlockId::new(ctx, who, 3), BlockKind::Error)
            .role(BlockRole::System).parent_id(result.id).content("boom").error_payload(payload).build();

        let messages = crate::llm::hydrate_from_blocks(&[call, result, error]);
        let wire = serde_json::to_value(&messages).unwrap();
        assert_eq!(messages.len(), 2, "{wire:#}");
        let MessageContent::Blocks(blocks) = &messages[1].content else { panic!("{wire:#}") };
        assert!(matches!(&blocks[..], [ContentBlock::ToolResult { content, is_error: true, .. }]
            if content == "{\"stdout\":\"the model read this\"}"), "{wire:#}");
    }

    /// A tool that attaches an image appends the Asset block while its own
    /// call is still running, so the log reads call, image, result. The model
    /// must still get its real result next to the call, with the image after.
    #[test]
    fn an_image_appended_during_a_tool_call_follows_its_result() {
        use kaijutsu_types::{BlockId, BlockSnapshotBuilder, ContextId, PrincipalId, Role as BlockRole};
        let (ctx, who) = (ContextId::new(), PrincipalId::new());
        let call = BlockSnapshotBuilder::new(BlockId::new(ctx, who, 1), BlockKind::ToolCall)
            .role(BlockRole::Model).tool_name("view_image").tool_input("{}").tool_use_id("t1").build();
        let image = BlockSnapshotBuilder::new(BlockId::new(ctx, who, 2), BlockKind::Text)
            .role(BlockRole::Asset).content_type(ContentType::Media).content("deadbeef").build();
        let result = BlockSnapshotBuilder::new(BlockId::new(ctx, who, 3), BlockKind::ToolResult)
            .role(BlockRole::Tool).parent_id(call.id).tool_call_id(call.id).tool_use_id("t1")
            .content("image attached").build();

        let messages = crate::llm::hydrate_from_blocks(&[call, image, result]);
        let wire = serde_json::to_value(&messages).unwrap();
        validate_tool_pairing(&messages).unwrap_or_else(|e| panic!("{e}\n{wire:#}"));
        let MessageContent::Blocks(results) = &messages[1].content else { panic!("{wire:#}") };
        assert!(matches!(&results[..], [ContentBlock::ToolResult { content, is_error: false, .. }]
            if content == "image attached"), "the real result, not a synthesized one: {wire:#}");
        let MessageContent::Blocks(tail) = &messages[2].content else { panic!("{wire:#}") };
        assert!(matches!(&tail[..], [ContentBlock::Media { hash, .. }] if hash == "deadbeef"), "{wire:#}");
        assert_eq!(messages.len(), 3, "{wire:#}");
    }

    #[test]
    fn partial_results_precede_interleaved_content() {
        let mut calls = assistant_with_tool_use("call_a");
        let MessageContent::Blocks(ref mut blocks) = calls.content else { unreachable!() };
        let MessageContent::Blocks(extra) = assistant_with_tool_use("call_b").content else { unreachable!() };
        blocks.extend(extra);
        let mut reply = results(&["call_a", "ghost"]);
        let MessageContent::Blocks(ref mut blocks) = reply.content else { unreachable!() };
        blocks.insert(0, ContentBlock::Text { text: "peer update".into() });
        let mut state = HydrationState::new();
        state.messages = vec![calls, reply, assistant_with_tool_use("call_c"), results(&["call_c"])];

        let out = state.into_messages();
        assert_well_paired(&out);
        let MessageContent::Blocks(blocks) = &out[1].content else { panic!("expected results") };
        assert!(matches!(&blocks[0], ContentBlock::ToolResult { tool_use_id, is_error: false, .. } if tool_use_id == "call_a"));
        assert!(matches!(&blocks[1], ContentBlock::ToolResult { tool_use_id, is_error: true, .. } if tool_use_id == "call_b"));
        assert!(matches!(&blocks[2], ContentBlock::Text { text } if text == "peer update"));
        assert_eq!(blocks.len(), 3, "only the orphan is removed");
    }

    #[tokio::test]
    async fn provider_refuses_unpaired_history_before_dispatch() {
        use super::super::{BuildOpts, LlmError, MockClient, Provider};

        let mut duplicate_call = assistant_with_tool_use("duplicate_call");
        let MessageContent::Blocks(ref mut blocks) = duplicate_call.content else { unreachable!() };
        blocks.push(blocks[0].clone());
        let mut text_first = results(&["text_first"]);
        let MessageContent::Blocks(ref mut blocks) = text_first.content else { unreachable!() };
        blocks.insert(0, ContentBlock::Text { text: "peer update".into() });
        let malformed = [
            ("missing", vec![assistant_with_tool_use("missing")]),
            ("displaced", vec![assistant_with_tool_use("displaced"), Message::user("peer update"), results(&["displaced"])]),
            ("orphan", vec![results(&["orphan"])]),
            ("duplicate_result", vec![assistant_with_tool_use("duplicate_result"), results(&["duplicate_result", "duplicate_result"])]),
            ("wrong_role", vec![Message { role: Role::User, ..assistant_with_tool_use("wrong_role") }, results(&["wrong_role"])]),
            ("wrong_result_role", vec![assistant_with_tool_use("wrong_result_role"), Message { role: Role::Assistant, ..results(&["wrong_result_role"]) }]),
            ("duplicate_call", vec![duplicate_call, results(&["duplicate_call"])]),
            ("extra", vec![assistant_with_tool_use("call_a"), results(&["call_a", "extra"])]),
            ("text_first", vec![assistant_with_tool_use("text_first"), text_first]),
        ];
        for (id, messages) in malformed {
            let mock = MockClient::new("").with_scripted_stream(vec![vec![]]);
            let script = mock.scripted.as_ref().unwrap().clone();
            let provider = Provider::Mock(mock);
            let result = provider.stream(BuildOpts::new("mock", 4096), messages).await;
            match result {
                Err(LlmError::InvalidRequest(detail)) => {
                    assert!(detail.contains(id), "error must name {id}: {detail}");
                    assert!(detail.contains("message"), "error must locate the defect: {detail}");
                }
                Err(error) => panic!("unexpected error: {error}"),
                Ok(_) => panic!("provider accepted malformed pairing for {id}"),
            }
            assert_eq!(script.lock().len(), 1, "refusal must precede backend dispatch");
        }
    }

    #[tokio::test]
    async fn provider_accepts_repaired_history() {
        use super::super::{BuildOpts, MockClient, Provider};

        let mut state = HydrationState::new();
        state.messages = vec![
            Message::user("go"),
            assistant_with_tool_use("interrupted"),
            Message::user("peer update"),
            results(&["interrupted"]),
            results(&["ghost"]),
            assistant_with_tool_use("next"),
            results(&["next"]),
        ];
        let out = state.into_messages();
        assert_well_paired(&out);
        let mock = MockClient::new("").with_scripted_stream(vec![vec![]]);
        let script = mock.scripted.as_ref().unwrap().clone();
        let provider = Provider::Mock(mock);
        assert!(provider.stream(BuildOpts::new("mock", 4096), out).await.is_ok());
        assert!(script.lock().is_empty(), "valid pairing must reach the backend");
    }

    #[test]
    fn interleaved_block_fixture_matches_bootstrap_and_incremental_snapshots() {
        use kaijutsu_types::{ContextId, PrincipalId, ToolKind};
        use super::super::{ConversationMailbox, hydrate_from_blocks};

        let ctx = ContextId::new();
        let principal = PrincipalId::new();
        let id = |seq| BlockId::new(ctx, principal, seq);
        let call = |seq, tool_id: &str| BlockSnapshot::tool_call(
            id(seq), None, ToolKind::Shell, "shell", serde_json::json!({}),
            BlockRole::Model, Some(tool_id.into()),
        );
        let result = |seq, call_seq, tool_id: &str| BlockSnapshot::tool_result(
            id(seq), id(call_seq), ToolKind::Shell, "ok", false, Some(0), Some(tool_id.into()),
        );
        let blocks = vec![
            BlockSnapshot::text(id(0), None, BlockRole::User, "go"),
            call(1, "call_a"),
            call(2, "call_b"),
            result(3, 1, "call_a"),
            BlockSnapshot::text(id(4), None, BlockRole::User, "peer update"),
            result(5, 2, "call_b"),
            result(6, 99, "ghost"),
            call(7, "call_c"),
            result(8, 7, "call_c"),
        ];
        let expected = hydrate_from_blocks(&blocks);
        assert_well_paired(&expected);
        let mut mailbox = ConversationMailbox::new();
        for block in &blocks {
            mailbox.feed(block, None);
            let snapshot = mailbox.snapshot();
            assert_well_paired(&snapshot);
            assert_eq!(serde_json::to_value(&snapshot).unwrap(), serde_json::to_value(mailbox.snapshot()).unwrap());
        }
        assert_eq!(serde_json::to_value(mailbox.snapshot()).unwrap(), serde_json::to_value(&expected).unwrap());
        let answered: Vec<_> = expected.iter().flat_map(|message| match &message.content {
            MessageContent::Blocks(blocks) => blocks.iter().filter_map(|block| match block {
                ContentBlock::ToolResult { tool_use_id, is_error, .. } => Some((tool_use_id.as_str(), *is_error)),
                _ => None,
            }).collect::<Vec<_>>(),
            _ => vec![],
        }).collect();
        assert_eq!(answered, vec![("call_a", false), ("call_b", true), ("call_c", false)]);
        assert!(expected.iter().any(|message| message.as_text() == Some("peer update")));
    }

    fn call_ids(message: &Message) -> Vec<&str> {
        let MessageContent::Blocks(blocks) = &message.content else { return vec![] };
        blocks.iter().filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. } => Some(id.as_str()),
            _ => None,
        }).collect()
    }

    fn result_ids(message: &Message) -> Vec<&str> {
        let MessageContent::Blocks(blocks) = &message.content else { return vec![] };
        blocks.iter().filter_map(|block| match block {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        }).collect()
    }

    /// Check both directions independently of the production validator.
    fn assert_well_paired(messages: &[Message]) {
        for (idx, message) in messages.iter().enumerate() {
            let mut calls = call_ids(message);
            let mut results = result_ids(message);
            match message.role {
                Role::Assistant => {
                    assert!(results.is_empty(), "assistant results at {idx}");
                    if calls.is_empty() { continue; }
                    let next = messages.get(idx + 1).expect("a call batch must have a reply");
                    assert_eq!(next.role, Role::User);
                    let mut answers = result_ids(next);
                    calls.sort();
                    answers.sort();
                    assert_eq!(calls, answers, "call batch at {idx} must be answered exactly");
                    calls.dedup();
                    assert_eq!(calls.len(), answers.len(), "duplicate call ids at {idx}");
                }
                Role::User => {
                    assert!(calls.is_empty(), "user tool calls at {idx}");
                    if results.is_empty() { continue; }
                    assert!(idx > 0, "orphan results at start");
                    assert_eq!(messages[idx - 1].role, Role::Assistant);
                    let mut expected = call_ids(&messages[idx - 1]);
                    results.sort();
                    expected.sort();
                    assert_eq!(results, expected, "orphan results at {idx}");
                    let MessageContent::Blocks(blocks) = &message.content else { unreachable!() };
                    assert!(blocks[..results.len()].iter().all(|b| matches!(b, ContentBlock::ToolResult { .. })), "results must lead at {idx}");
                }
                Role::System => assert!(calls.is_empty() && results.is_empty(), "system tool blocks at {idx}"),
            }
        }
    }

    #[test]
    fn repair_is_idempotent_for_short_interleavings() {
        let choices = [
            Message::user("peer update"), Message::assistant("thinking"),
            assistant_with_tool_use("a"), assistant_with_tool_use("b"),
            results(&["a"]), results(&["b"]), results(&["ghost"]),
        ];
        for mut shape in 0..choices.len().pow(4) {
            let mut state = HydrationState::new();
            for _ in 0..4 {
                state.messages.push(choices[shape % choices.len()].clone());
                shape /= choices.len();
            }
            let repaired = state.into_messages();
            assert_well_paired(&repaired);
            assert!(validate_tool_pairing(&repaired).is_ok());
            let mut again = HydrationState::new();
            again.messages = repaired.clone();
            assert_eq!(serde_json::to_value(again.into_messages()).unwrap(), serde_json::to_value(repaired).unwrap());
        }
    }

    #[test]
    fn repair_preserves_ambiguous_duplicates_for_refusal() {
        let mut duplicate_calls = assistant_with_tool_use("duplicate");
        let MessageContent::Blocks(ref mut blocks) = duplicate_calls.content else { unreachable!() };
        blocks.push(ContentBlock::ToolUse {
            id: "duplicate".into(), name: "different_tool".into(), input: serde_json::json!({}), signature: None,
        });
        let mut duplicate_results = results(&["duplicate"]);
        let MessageContent::Blocks(ref mut blocks) = duplicate_results.content else { unreachable!() };
        blocks.push(ContentBlock::ToolResult {
            tool_use_id: "duplicate".into(), content: "conflicting output".into(), is_error: true,
        });
        for messages in [
            vec![duplicate_calls, results(&["duplicate"])],
            vec![assistant_with_tool_use("duplicate"), duplicate_results],
        ] {
            let expected = serde_json::to_value(&messages).unwrap();
            let mut state = HydrationState::new();
            state.messages = messages;
            let repaired = state.into_messages();
            assert_eq!(serde_json::to_value(&repaired).unwrap(), expected, "repair must not choose a winner");
            assert!(matches!(validate_tool_pairing(&repaired), Err(LlmError::InvalidRequest(_))));
        }
    }

    #[test]
    fn a_dropped_orphan_does_not_desync_the_pairs_after_it() {
        let mut state = HydrationState::new();
        state.messages = vec![
            Message::user("go"),
            assistant_with_tool_use("call_a"),
            results(&["call_a"]),
            // A late result for a call that is nowhere in this conversation:
            // the whole message is orphaned and gets dropped.
            results(&["call_vanished"]),
            // Everything after here was collateral damage.
            assistant_with_tool_use("call_b"),
            results(&["call_b"]),
            assistant_with_tool_use("call_c"),
            results(&["call_c"]),
        ];

        let out = state.into_messages();

        assert_well_paired(&out);
        let ids: Vec<&str> = out
            .iter()
            .flat_map(|m| match &m.content {
                MessageContent::Blocks(bs) => bs
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>(),
                _ => vec![],
            })
            .collect();
        assert!(
            ids.contains(&"call_b") && ids.contains(&"call_c"),
            "results after a dropped orphan must survive; got {ids:?}"
        );
        assert!(
            !ids.contains(&"call_vanished"),
            "the genuinely orphaned result must still be dropped; got {ids:?}"
        );
    }

    #[test]
    fn several_dropped_orphans_still_leave_later_pairs_intact() {
        let mut state = HydrationState::new();
        state.messages = vec![
            Message::user("go"),
            results(&["ghost_one"]),
            results(&["ghost_two"]),
            assistant_with_tool_use("call_real"),
            results(&["call_real"]),
        ];

        let out = state.into_messages();
        assert_well_paired(&out);
    }

    /// Local OpenAI-compatible servers (`llama.cpp`, `vLLM`, `ollama`) often
    /// synthesize `call_0` on every inference. When an assistant turn is
    /// interrupted after emitting `(Model, ToolCall, id="call_0")` (leaving no
    /// `ToolResult`) and a subsequent turn emits `(Model, Thinking)` or
    /// `(Model, Text)` followed by another `(Model, ToolCall, id="call_0")` and
    /// its `ToolResult`, `HydrationState` must flush the first assistant turn
    /// before accumulating the second turn's reasoning/text. Merging both turns
    /// into one assistant message puts two `call_0` `ToolUse` blocks in the
    /// same batch, which `validate_tool_pairing` then refuses every turn.
    #[test]
    fn unanswered_tool_call_flushes_before_next_assistant_thinking_or_text() {
        let ctx = kaijutsu_types::ContextId::new();
        let model = kaijutsu_types::PrincipalId::new();
        let user = kaijutsu_types::PrincipalId::new();
        let id = |p, seq| BlockId::new(ctx, p, seq);

        for start_with_thinking in [false, true] {
            let mut blocks = vec![
                kaijutsu_types::BlockSnapshot::text(
                    id(user, 1),
                    None,
                    BlockRole::User,
                    "run check",
                ),
                {
                    let mut tc = kaijutsu_types::BlockSnapshot::tool_call(
                        id(model, 1),
                        None,
                        kaijutsu_types::ToolKind::Shell,
                        "bash",
                        serde_json::json!({"command": "first"}),
                        BlockRole::Model,
                        Some("call_0".into()),
                    );
                    tc.status = kaijutsu_types::Status::Error;
                    tc
                },
            ];
            if start_with_thinking {
                let mut th = kaijutsu_types::BlockSnapshot::thinking(
                    id(model, 2),
                    None,
                    "retrying after interrupt",
                );
                th.signature = Some("openai-compat-reasoning-v1".into());
                blocks.push(th);
            }
            blocks.push(kaijutsu_types::BlockSnapshot::text(
                id(model, 3),
                None,
                BlockRole::Model,
                "let me try again",
            ));
            blocks.push(kaijutsu_types::BlockSnapshot::tool_call(
                id(model, 4),
                None,
                kaijutsu_types::ToolKind::Shell,
                "bash",
                serde_json::json!({"command": "second"}),
                BlockRole::Model,
                Some("call_0".into()),
            ));
            blocks.push(kaijutsu_types::BlockSnapshot::tool_result(
                id(user, 2),
                id(model, 4),
                kaijutsu_types::ToolKind::Shell,
                "ok",
                false,
                Some(0),
                Some("call_0".into()),
            ));

            let hydrated = crate::hydrate_from_blocks(&blocks);
            assert_well_paired(&hydrated);
            assert!(
                validate_tool_pairing(&hydrated).is_ok(),
                "start_with_thinking={start_with_thinking}: hydrated messages must pass tool pairing validation: {hydrated:?}"
            );
        }
    }
}

#[cfg(test)]
mod estimate_tokens_tests {
    use super::*;

    #[test]
    fn empty_messages_is_zero() {
        assert_eq!(estimate_tokens(&[]), 0);
    }

    #[test]
    fn text_message_counts_overhead_plus_bytes_over_four() {
        // "hello" = 5 bytes -> 5/4 = 1 token (integer division), plus the
        // fixed per-message overhead.
        let messages = vec![Message::user("hello")];
        assert_eq!(
            estimate_tokens(&messages),
            PER_MESSAGE_TOKEN_OVERHEAD + 1,
            "5-byte text should contribute 5/4=1 token plus per-message overhead"
        );
    }

    #[test]
    fn longer_text_scales_with_byte_count() {
        let text: String = "x".repeat(400); // 400 bytes -> 100 tokens
        let messages = vec![Message::user(text)];
        assert_eq!(estimate_tokens(&messages), PER_MESSAGE_TOKEN_OVERHEAD + 100);
    }

    #[test]
    fn image_block_uses_flat_constant_regardless_of_resolution() {
        let messages = vec![Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![ContentBlock::Media {
                hash: "deadbeef".to_string(),
                media_type: "image/png".to_string(),
                data_base64: None, // unresolved, as it always is at hydration time
            }]),
            turn_scoped: false,
        }];
        assert_eq!(
            estimate_tokens(&messages),
            PER_MESSAGE_TOKEN_OVERHEAD + ESTIMATED_TOKENS_PER_IMAGE
        );
    }

    #[test]
    fn audio_and_video_blocks_use_their_own_flat_constant() {
        for media_type in ["audio/wav", "video/mp4"] {
            let messages = vec![Message {
                role: Role::User,
                content: MessageContent::Blocks(vec![ContentBlock::Media {
                    hash: "deadbeef".to_string(),
                    media_type: media_type.to_string(),
                    data_base64: None,
                }]),
                turn_scoped: false,
            }];
            assert_eq!(
                estimate_tokens(&messages),
                PER_MESSAGE_TOKEN_OVERHEAD + ESTIMATED_TOKENS_PER_AUDIO_VIDEO,
                "{media_type}"
            );
        }
    }

    #[test]
    fn blocks_mix_sums_text_tool_use_tool_result_and_image() {
        let tool_input = serde_json::json!({"path": "/tmp/foo.txt"});
        let input_str = serde_json::to_string(&tool_input).unwrap();
        let expected_tool_use = bytes_to_tokens("read_file".len() + input_str.len());
        let expected_text = bytes_to_tokens("some assistant text".len());
        let expected_tool_result = bytes_to_tokens("file contents here".len());

        let messages = vec![Message {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![
                ContentBlock::Text {
                    text: "some assistant text".to_string(),
                },
                ContentBlock::ToolUse {
                    id: "tool_1".to_string(),
                    name: "read_file".to_string(),
                    input: tool_input,
                    signature: None,
                },
                ContentBlock::Media {
                    hash: "abc123".to_string(),
                    media_type: "image/jpeg".to_string(),
                    data_base64: None,
                },
                ContentBlock::ToolResult {
                    tool_use_id: "tool_1".to_string(),
                    content: "file contents here".to_string(),
                    is_error: false,
                },
            ]),
            turn_scoped: false,
        }];

        let expected = PER_MESSAGE_TOKEN_OVERHEAD
            + expected_text
            + expected_tool_use
            + ESTIMATED_TOKENS_PER_IMAGE
            + expected_tool_result;
        assert_eq!(estimate_tokens(&messages), expected);
    }

    #[test]
    fn reasoning_block_counts_text_bytes() {
        let text = "x".repeat(40); // 40 bytes -> 10 tokens
        let messages = vec![Message {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![ContentBlock::Reasoning {
                text,
                signature: Some("sig".to_string()),
            }]),
            turn_scoped: false,
        }];
        assert_eq!(estimate_tokens(&messages), PER_MESSAGE_TOKEN_OVERHEAD + 10);
    }

    #[test]
    fn multiple_messages_sum_independently() {
        let messages = vec![
            Message::user("x".repeat(40)), // 10 tokens + overhead
            Message::assistant("y".repeat(80)), // 20 tokens + overhead
        ];
        assert_eq!(
            estimate_tokens(&messages),
            2 * PER_MESSAGE_TOKEN_OVERHEAD + 10 + 20
        );
    }
}

/// Hydration ignores `style_spans` and `provenance`.
#[cfg(test)]
mod hydration_blindness_tests {
    use super::*;
    use kaijutsu_types::{
        BlockSnapshotBuilder, ProvenanceTag, StyleAttrs, StyleColor, StyleSpan,
    };

    fn spans() -> Vec<StyleSpan> {
        vec![
            StyleSpan {
                start: 0,
                end: 5,
                fg: Some(StyleColor::Indexed(9)),
                bg: None,
                attrs: StyleAttrs::BOLD | StyleAttrs::UNDERLINE,
            },
            StyleSpan {
                start: 5,
                end: 11,
                fg: Some(StyleColor::Rgb(0x33, 0xFF, 0x99)),
                bg: Some(StyleColor::Indexed(0)),
                attrs: StyleAttrs::default(),
            },
        ]
    }

    fn hydrate(block: &BlockSnapshot) -> String {
        let mut state = HydrationState::new();
        state.translate_block(block, None);
        serde_json::to_string(&state.into_messages()).expect("messages serialize")
    }

    #[test]
    fn spans_and_provenance_never_reach_the_model() {
        let ctx = kaijutsu_types::ContextId::new();
        let principal = kaijutsu_types::PrincipalId::new();
        let id = BlockId {
            context_id: ctx,
            principal_id: principal,
            seq: 1,
        };

        for kind in [BlockKind::Text, BlockKind::ToolResult] {
            let plain = BlockSnapshotBuilder::new(id, kind)
                .role(BlockRole::User)
                .content("hello world")
                .build();
            let styled = BlockSnapshotBuilder::new(id, kind)
                .role(BlockRole::User)
                .content("hello world")
                .style_spans(spans())
                .provenance(ProvenanceTag {
                    transform: "ansi-strip".into(),
                    version: 1,
                })
                .build();

            assert_eq!(
                hydrate(&styled),
                hydrate(&plain),
                "{kind:?}: a spanned block must hydrate to exactly the same \
                 messages as the same block without spans"
            );
        }
    }
}

#[cfg(test)]
mod withheld_thinking_tests {
    use super::*;
    use crate::llm::{ContentBlock, MessageContent};
    use kaijutsu_types::{BlockSnapshot, ContextId, PrincipalId};

    fn thinking(seq: u64, signature: Option<&str>) -> BlockSnapshot {
        let id = BlockId::new(ContextId::new(), PrincipalId::new(), seq);
        let mut block = BlockSnapshot::thinking(id, None, "");
        block.signature = signature.map(str::to_string);
        block.status = kaijutsu_types::Status::Done;
        block
    }

    fn model_text(text: &str) -> BlockSnapshot {
        let id = BlockId::new(ContextId::new(), PrincipalId::new(), 9);
        BlockSnapshot::text(id, None, BlockRole::Model, text)
    }

    fn hydrate(blocks: &[BlockSnapshot]) -> Vec<Message> {
        let mut state = HydrationState::new();
        for block in blocks {
            state.translate_block(block, None);
        }
        state.into_messages()
    }

    /// Thinking the API withheld has empty text and a signature the next
    /// request must send back.
    #[test]
    fn a_signed_thinking_block_with_no_text_is_eligible_and_replays() {
        let blocks = [thinking(1, Some("sig")), model_text("done")];
        assert!(is_history_eligible(&blocks[0]));
        let messages = hydrate(&blocks);
        let MessageContent::Blocks(parts) = &messages[0].content else {
            panic!("expected blocks: {messages:?}");
        };
        assert!(
            matches!(parts.first(), Some(ContentBlock::Reasoning { text, signature })
                if text.is_empty() && signature.as_deref() == Some("sig")),
            "{parts:?}"
        );
    }

    #[test]
    fn an_unsigned_empty_thinking_block_is_not_eligible() {
        assert!(!is_history_eligible(&thinking(1, None)));
    }

    /// An ephemeral `kj` result (such as `kj help`) marks its call and result
    /// ephemeral. When a model made the call, the pair stays in its history:
    /// dropping it would join the thinking on either side into one assistant
    /// message, which the Messages API refuses as modified thinking.
    #[test]
    fn a_model_tool_pair_marked_ephemeral_keeps_its_place_between_thinking_blocks() {
        use kaijutsu_types::ToolKind;
        let ctx = ContextId::new();
        let model = PrincipalId::new();
        let id = |seq| BlockId::new(ctx, model, seq);
        let signed = |seq, signature: &str| {
            let mut block = BlockSnapshot::thinking(id(seq), None, "why");
            block.signature = Some(signature.into());
            block
        };
        let call = |seq, tool_id: &str| BlockSnapshot::tool_call(
            id(seq), None, ToolKind::Builtin, "shell_write", serde_json::json!({}),
            BlockRole::Model, Some(tool_id.into()),
        );
        let result = |seq, call_seq, tool_id: &str| BlockSnapshot::tool_result(
            id(seq), id(call_seq), ToolKind::Builtin, "help text", false, Some(0), Some(tool_id.into()),
        );
        let mut help_call = call(2, "call_help");
        let mut help_result = result(3, 2, "call_help");
        help_call.ephemeral = true;
        help_result.ephemeral = true;
        let blocks = [
            BlockSnapshot::text(id(0), None, BlockRole::User, "what types are there?"),
            signed(1, "sig1"),
            help_call,
            help_result,
            signed(4, "sig2"),
            call(5, "call_list"),
            result(6, 5, "call_list"),
            model_text("twelve"),
        ];
        let shapes: Vec<Vec<&str>> = hydrate(&blocks).iter().map(|message| match &message.content {
            MessageContent::Text(_) => vec!["text"],
            MessageContent::Blocks(parts) => parts.iter().map(|part| match part {
                ContentBlock::Reasoning { .. } => "thinking",
                ContentBlock::ToolUse { .. } => "tool_use",
                ContentBlock::ToolResult { .. } => "tool_result",
                ContentBlock::Text { .. } => "text",
                ContentBlock::Media { .. } => "image",
                ContentBlock::HostedCall { .. } => "hosted_call",
                ContentBlock::HostedResult { .. } => "hosted_result",
                ContentBlock::Effort { .. } => "effort",
                ContentBlock::CitedText { .. } => "cited_text",
            }).collect(),
        }).collect();
        assert_eq!(shapes, vec![
            vec!["text"],
            vec!["thinking", "tool_use"],
            vec!["tool_result"],
            vec!["thinking", "tool_use"],
            vec!["tool_result"],
            vec!["text"],
        ]);
    }

    /// A human's ephemeral shell command stays out of model history.
    #[test]
    fn a_user_shell_pair_marked_ephemeral_stays_out_of_history() {
        use kaijutsu_types::ToolKind;
        let ctx = ContextId::new();
        let ann = PrincipalId::new();
        let id = |seq| BlockId::new(ctx, ann, seq);
        let mut call = BlockSnapshot::tool_call(
            id(1), None, ToolKind::Shell, "shell", serde_json::json!({"code": "kj help"}), BlockRole::User, None,
        );
        let mut result = BlockSnapshot::tool_result(id(2), id(1), ToolKind::Shell, "help text", false, Some(0), None);
        call.ephemeral = true;
        result.ephemeral = true;
        assert!(!is_history_eligible(&call));
        assert!(!is_history_eligible(&result));
    }
}

#[cfg(test)]
mod stderr_marker_tests {
    use super::*;
    use kaijutsu_types::{ContextId, PrincipalId, ToolKind};

    fn result(stdout: &str, stderr: Option<&str>) -> kaijutsu_types::BlockSnapshot {
        let ctx = ContextId::new();
        let principal = PrincipalId::new();
        let mut block = kaijutsu_types::BlockSnapshot::tool_result(BlockId::new(ctx, principal, 1),
            BlockId::new(ctx, principal, 0), ToolKind::Shell, stdout, true, Some(1), Some("t".into()));
        block.stderr = stderr.map(str::to_owned);
        block
    }

    /// A result with no stored model text marks stderr the way a turn does
    /// (`ShellEnvelope::readable_output`), so the model can tell the streams apart.
    #[test]
    fn a_result_without_model_text_marks_its_stderr() {
        let both = result("hi\n", Some("ls: nope: not found"));
        assert_eq!(model_tool_result_text(&both, "hi\n"), "hi\n[stderr]\nls: nope: not found");
        let err_only = result("", Some("boom"));
        assert_eq!(model_tool_result_text(&err_only, ""), "[stderr]\nboom");
        let out_only = result("fine\n", None);
        assert_eq!(model_tool_result_text(&out_only, "fine\n"), "fine\n");
        let mut sent = result("hi\n", Some("err"));
        sent.model_content = Some("as sent".into());
        assert_eq!(model_tool_result_text(&sent, "hi\n"), "as sent", "stored model text replays verbatim");
    }
}
