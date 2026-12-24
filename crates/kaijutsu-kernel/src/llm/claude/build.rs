//! Translate kaijutsu's [`Message`] / [`ContentBlock`] into Anthropic's
//! [`MessagesRequest`], enforcing the 4-breakpoint `cache_control` cap and
//! mapping [`BuildOpts`] knobs.

use std::collections::HashSet;

use super::Dialect;
use super::types::{
    BlockBinding, CacheControl, ImageSource, MessageContent, MessageRole, MessagesRequest, OutputConfig, RequestContent,
    PrefixMismatchBehavior, RequestMessage, RequestTool, SystemBlock, SystemPrompt, Thinking,
};
use super::stream::REDACTED_THINKING_PREFIX;
use crate::llm::stream::{BuildOpts, CacheTarget, CacheTtl};
use crate::llm::{ContentBlock, LlmError, Message, MessageContent as KaiContent, Role};

/// Anthropic's hard cap on `cache_control` breakpoints per request.
const MAX_CACHE_BREAKPOINTS: usize = 4;

/// The beta header a turn-scoped system message's `clear_at` needs.
pub(crate) const CLEAR_AT_BETA: &str = "mid-conversation-system-clear-at-2026-08-21";

/// The beta header `thinking.block_binding` needs.
pub(crate) const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";

/// Whether `model` takes a `role: "system"` message mid-conversation: Fable
/// and Mythos, Opus 4.8 and later, Sonnet 5.5 and later, Haiku 5.5 and later.
/// Claude Sonnet 5 does not, and older models predate the feature.
pub(crate) fn takes_system_messages(model: &str) -> bool {
    let mut parts = model.split('-');
    if parts.next() != Some("claude") {
        return false;
    }
    let Some(family) = parts.next() else {
        return false;
    };
    if matches!(family, "fable" | "mythos") {
        return true;
    }
    let Some(major) = parts.next().and_then(|p| p.parse::<u32>().ok()) else {
        return false;
    };
    // A date suffix on a pinned id reads as minor 0, as in
    // `Thinking::default_for_model`.
    let minor = parts
        .next()
        .and_then(|p| if p.len() <= 2 { p.parse::<u32>().ok() } else { None })
        .unwrap_or(0);
    let first = match family {
        "opus" => (4, 8),
        "sonnet" | "haiku" => (5, 5),
        _ => return false,
    };
    (major, minor) >= first
}

/// Which messages go as the API's own `role: "system"`. The API takes one
/// only right after a user turn (tool results count), and only as the last
/// message or before an assistant turn; consecutive system messages are
/// judged together. Anywhere else it is a 400, so those go as user text, as
/// they do on every model and server without the feature.
fn native_system_messages(messages: &[Message], model: &str, dialect: Dialect) -> Vec<bool> {
    let mut native = vec![false; messages.len()];
    if dialect != Dialect::Anthropic || !takes_system_messages(model) {
        return native;
    }
    let mut i = 0;
    while i < messages.len() {
        if messages[i].role != Role::System {
            i += 1;
            continue;
        }
        let start = i;
        while i < messages.len() && messages[i].role == Role::System {
            i += 1;
        }
        let after_user = start > 0 && messages[start - 1].role == Role::User;
        let before_reply = messages.get(i).is_none_or(|m| m.role == Role::Assistant);
        if after_user && before_reply {
            native[start..i].fill(true);
        }
    }
    native
}

/// Map a kaijutsu TTL onto the wire-shape `cache_control` annotation.
fn cache_control_for(ttl: CacheTtl) -> CacheControl {
    match ttl {
        CacheTtl::Ephemeral => CacheControl::ephemeral(),
        CacheTtl::Extended => CacheControl::extended(),
    }
}

/// Post-scan plan derived from [`BuildOpts::cache_breakpoints`].
///
/// Encodes which targets get cached and with what TTL, after dedup and
/// 4-cap enforcement. Empty when the carrier was empty.
#[derive(Debug, Default)]
struct CachePlan {
    tools: Option<CacheTtl>,
    system: Option<CacheTtl>,
    /// `(message_index, ttl)` pairs in declaration order, deduped by
    /// index. Out-of-range indices stay in the plan and trigger a
    /// `tracing::warn!` at apply time so the populator hears about it.
    message_indices: Vec<(usize, CacheTtl)>,
}

/// Walk the breakpoint vec once, enforcing the 4-cap and deduping.
/// Drops a `tracing::warn!` for every breakpoint that doesn't make it
/// into the plan; the structured `target` field carries the variant
/// for downstream debugging.
fn plan_cache(breakpoints: &[CacheTarget]) -> CachePlan {
    let mut plan = CachePlan::default();
    let mut budget = MAX_CACHE_BREAKPOINTS;
    let mut seen_indices: HashSet<usize> = HashSet::new();

    for bp in breakpoints {
        if budget == 0 {
            tracing::warn!(
                target = ?bp,
                "cache breakpoint dropped: 4-breakpoint cap reached"
            );
            continue;
        }
        match bp {
            CacheTarget::Tools(ttl) => {
                if plan.tools.is_some() {
                    tracing::warn!(
                        target = ?bp,
                        "cache breakpoint dropped: duplicate Tools breakpoint"
                    );
                    continue;
                }
                plan.tools = Some(*ttl);
                budget -= 1;
            }
            CacheTarget::System(ttl) => {
                if plan.system.is_some() {
                    tracing::warn!(
                        target = ?bp,
                        "cache breakpoint dropped: duplicate System breakpoint"
                    );
                    continue;
                }
                plan.system = Some(*ttl);
                budget -= 1;
            }
            CacheTarget::MessageIndex(i, ttl) => {
                if !seen_indices.insert(*i) {
                    tracing::warn!(
                        target = ?bp,
                        "cache breakpoint dropped: duplicate MessageIndex"
                    );
                    continue;
                }
                plan.message_indices.push((*i, *ttl));
                budget -= 1;
            }
        }
    }

    plan
}

/// Images in one request. Past 20, every image must be 2000 pixels or less
/// on a side, and one larger screenshot would fail each turn.
const MAX_IMAGES: usize = 20;
/// Base64 image bytes in one request. Anthropic refuses a request over
/// 128 MB in all.
const MAX_IMAGE_BASE64: usize = 100_000_000;

/// Construct an Anthropic [`MessagesRequest`] (`apply_thinking` resolves thinking afterward).
pub fn build_request(
    opts: &BuildOpts,
    messages: &[Message],
    streaming: bool,
    dialect: Dialect,
) -> Result<MessagesRequest, LlmError> {
    crate::llm::openai::build::warn_response_shape_dropped(opts, "claude");
    // Hosted content another dialect wrote arrives as ordinary tool calls
    // (docs/hosted-tools.md); Anthropic's own replays as it came.
    let own = match dialect {
        Dialect::Anthropic => crate::llm::ANTHROPIC_DIALECT,
        Dialect::DeepSeek => "deepseek-anthropic",
    };
    let lowered = crate::llm::hosted::lower_foreign_hosted(opts, messages, own);
    let (opts, messages) = lowered.as_ref().map_or((opts, messages), |(opts, messages)| (opts, messages.as_slice()));
    let messages = crate::llm::media_fit::fit_newest(messages, MAX_IMAGES, MAX_IMAGE_BASE64, crate::llm::is_common_image);
    let messages = messages.as_ref();
    let plan = plan_cache(&opts.cache_breakpoints);

    // Tools: a single cache_control on the last tool covers the whole
    // array under Anthropic's prefix semantics.
    let tools = build_tools(&opts.tools, &opts.hosted, plan.tools);

    // System prompt: block list form when caching, plain string otherwise.
    let system = build_system(opts.system.as_deref(), plan.system);

    let native = native_system_messages(messages, &opts.model, dialect);
    let mut request_messages = messages
        .iter()
        .enumerate()
        .map(|(index, message)| build_message(index, message, native[index], dialect))
        .collect::<Result<Vec<_>, _>>()?;
    // The API refuses `cache_control` on a turn-scoped message, and a
    // cleared one is never part of a cache key: its breakpoint lands on the
    // message before it. The automatic tail breakpoint skips them itself.
    let message_indices: Vec<(usize, CacheTtl)> = plan
        .message_indices
        .iter()
        .map(|&(mut index, ttl)| {
            while index > 0 && request_messages.get(index).is_some_and(|m| m.clear_at.is_some()) {
                index -= 1;
            }
            (index, ttl)
        })
        .collect();
    apply_message_breakpoints(&mut request_messages, &message_indices);
    let cache_control = auto_tail_cache(&plan, request_messages.len(), dialect);
    let mut betas = Vec::new();
    if request_messages.iter().any(|m| m.clear_at.is_some()) {
        betas.push(CLEAR_AT_BETA);
    }

    Ok(MessagesRequest {
        model: opts.model.clone(),
        max_tokens: opts.required_max_tokens()?,
        messages: request_messages,
        system,
        tools,
        tool_choice: None,
        temperature: opts.temperature,
        top_p: opts.top_p,
        stream: streaming.then_some(true),
        thinking: None, // apply_thinking() fills this in after build_request
        output_config: None, // and this, when the adaptive tier carries effort
        stop_sequences: vec![],
        cache_control,
        metadata: crate::llm::session::key(opts)
            .filter(|_| dialect == Dialect::Anthropic)
            .map(|user_id| super::types::Metadata { user_id }),
        betas,
    })
}

/// Decide the top-level automatic breakpoint for the conversation tail.
///
/// The rc's explicit breakpoints cover the tools and the system prompt. The
/// conversation after them is cached only by a breakpoint near its end, so an
/// agent loop without one re-reads its whole history uncached on each request.
/// The automatic field asks the API to place that breakpoint on the last block
/// and move it forward. It applies only when the caller asked for caching, only
/// on Anthropic's API (the DeepSeek dialect is another server), only when a slot
/// is free, and never with an explicit marker on the last message (a different
/// TTL there is a 400, and the same TTL makes the field a no-op).
fn auto_tail_cache(plan: &CachePlan, messages: usize, dialect: Dialect) -> Option<CacheControl> {
    let used = usize::from(plan.tools.is_some()) + usize::from(plan.system.is_some()) + plan.message_indices.len();
    let marks_last = plan.message_indices.iter().any(|(index, _)| index + 1 == messages);
    (dialect == Dialect::Anthropic && used > 0 && used < MAX_CACHE_BREAKPOINTS && messages > 0 && !marks_last)
        .then(CacheControl::ephemeral)
}

/// Resolve `thinking_style` (`auto` | `adaptive` | `budget` | `off`), `thinking_budget`, and `effort`.
/// Warns on explicit inert knobs; refuses invalid combinations with [`LlmError::InvalidRequest`].
pub fn resolve_thinking(opts: &BuildOpts, dialect: Dialect) -> Result<Option<Thinking>, LlmError> {
    if dialect == Dialect::DeepSeek {
        return resolve_thinking_deepseek(opts);
    }
    let thinking = match opts.thinking_style.as_deref() {
        Some("off") if Thinking::is_always_on(&opts.model) => {
            return Err(LlmError::InvalidRequest(format!(
                "thinking_style=off is not available for model {}: it thinks on every request \
                 and rejects thinking disabled (use adaptive, with a lower effort to think less)",
                opts.model
            )));
        }
        Some("off")
            if matches!(opts.effort.as_deref(), Some("xhigh" | "max"))
                && Thinking::disables_only_at_high_effort(&opts.model) =>
        {
            return Err(LlmError::InvalidRequest(format!(
                "thinking_style=off is not available for model {} at effort {}: it takes thinking \
                 disabled only at effort high or below (lower the effort, or leave thinking on)",
                opts.model,
                opts.effort.as_deref().unwrap_or_default(),
            )));
        }
        Some("off") => Some(Thinking::Disabled),
        None | Some("auto") => Thinking::default_for_model(&opts.model)
            .map(|_| Thinking::adaptive_summarized()),
        Some("adaptive") => Some(Thinking::adaptive_summarized()),
        Some("budget") => {
            let budget = opts.thinking_budget.ok_or_else(|| {
                LlmError::InvalidRequest(format!(
                    "thinking_style=budget requires thinking_budget to be set (model {}); \
                     Anthropic 400s on a missing budget — refusing earlier with this message",
                    opts.model
                ))
            })?;
            let max_tokens = opts.required_max_tokens()?;
            if max_tokens <= budget {
                return Err(LlmError::InvalidRequest(format!(
                    "thinking_budget ({budget}) must be less than max_tokens ({max_tokens}) for model {} \
                     — Anthropic 400s on an inverted budget/max_tokens pair",
                    opts.model
                )));
            }
            Some(Thinking::Enabled {
                budget_tokens: budget,
            })
        }
        Some(other) => {
            return Err(LlmError::InvalidRequest(format!(
                "unknown thinking_style '{other}' for model {} (expected auto, adaptive, budget, or off)",
                opts.model
            )));
        }
    };

    if let Some(effort) = &opts.effort
        && !matches!(thinking, Some(Thinking::Adaptive { .. }))
    {
        tracing::warn!(
            backend = "anthropic",
            model = %opts.model,
            knob = "effort",
            value = %effort,
            "effort has no field to land on for this thinking configuration \
             (output_config.effort rides only with the adaptive tier); dropped"
        );
    }
    if opts.thinking_budget.is_some() && !matches!(thinking, Some(Thinking::Enabled { .. })) {
        tracing::warn!(
            backend = "anthropic",
            model = %opts.model,
            knob = "thinking_budget",
            "thinking_budget has no sink outside thinking_style=budget; dropped"
        );
    }

    Ok(thinking)
}

/// The DeepSeek dialect's thinking config. The endpoint takes `type:
/// "enabled" | "disabled"` and ignores `budget_tokens`, so the budget tier is
/// refused here, and `effort` (`low`, `high`, `max`) rides on `output_config`
/// when thinking is on. Effort `none` turns thinking off, as it does for the
/// OpenAI-compatible client: asking for zero effort with thinking left on
/// still bills reasoning tokens. With no style and no effort the field is
/// omitted and the server default (thinking on) applies.
fn resolve_thinking_deepseek(opts: &BuildOpts) -> Result<Option<Thinking>, LlmError> {
    let no_effort = opts.effort.as_deref() == Some("none");
    let thinking = match opts.thinking_style.as_deref() {
        None | Some("auto" | "adaptive") if no_effort => Some(Thinking::Disabled),
        None | Some("auto") => opts.effort.as_ref().map(|_| Thinking::On),
        Some("adaptive") => Some(Thinking::On),
        Some("off") => Some(Thinking::Disabled),
        Some("budget") => {
            return Err(LlmError::InvalidRequest(format!(
                "thinking_style=budget has no effect on model {}: the DeepSeek endpoint ignores \
                 budget_tokens (use effort low, high, or max)",
                opts.model
            )));
        }
        Some(other) => {
            return Err(LlmError::InvalidRequest(format!(
                "unknown thinking_style '{other}' for model {} (expected auto, adaptive, or off)",
                opts.model
            )));
        }
    };
    if let (Some(effort), Some(Thinking::Disabled), false) = (&opts.effort, &thinking, no_effort) {
        tracing::warn!(
            backend = "deepseek-messages",
            model = %opts.model,
            knob = "effort",
            value = %effort,
            "effort has no field to land on while thinking is off; dropped"
        );
    }
    if opts.thinking_budget.is_some() {
        tracing::warn!(
            backend = "deepseek-messages",
            model = %opts.model,
            knob = "thinking_budget",
            "the DeepSeek endpoint ignores budget_tokens; dropped"
        );
    }
    Ok(thinking)
}

/// Resolve `opts`'s thinking config onto `body.thinking`, then enforce
/// Anthropic's hard incompatibility: `temperature`/`top_p` may ride ONLY
/// when thinking ends up off — the Messages API 400s if either is present
/// alongside any thinking tier. Kept a free function (not inlined in
/// `Client::stream`) so it's unit-testable without a live HTTP round-trip.
///
/// Dropping an explicitly-set `temperature`/`top_p` here is exactly the
/// silent-failure shape this project refuses, so each drop is a
/// `tracing::warn!` naming the model and the knob — same discipline as
/// [`resolve_thinking`]'s effort/thinking_budget warnings.
pub fn apply_thinking(
    body: &mut MessagesRequest,
    opts: &BuildOpts,
    dialect: Dialect,
) -> Result<(), LlmError> {
    body.thinking = resolve_thinking(opts, dialect)?;
    // Kaijutsu edits history on purpose: a filtered fork, a sliding hydration
    // window. The API then drops the thinking blocks that follow the change
    // instead of failing the request (which it does by default for accounts
    // created on or after 2026-08-31), and reports each drop.
    if dialect == Dialect::Anthropic
        && let Some(Thinking::Adaptive { block_binding, .. }) = &mut body.thinking
    {
        *block_binding = Some(BlockBinding { prefix_mismatch_behavior: PrefixMismatchBehavior::DropBlock });
        body.betas.push(THINKING_BINDING_BETA);
    }
    body.output_config = match (&body.thinking, &opts.effort) {
        (Some(Thinking::Adaptive { .. } | Thinking::On), Some(effort)) => Some(OutputConfig {
            effort: Some(effort.clone()),
        }),
        _ => None,
    };
    // DeepSeek takes sampling parameters beside thinking, so only the
    // Anthropic dialect strips them.
    let strips_sampling = dialect == Dialect::Anthropic
        && !matches!(body.thinking, None | Some(Thinking::Disabled));
    if strips_sampling {
        if body.temperature.take().is_some() {
            tracing::warn!(
                backend = "anthropic",
                model = %opts.model,
                knob = "temperature",
                "dropped: Anthropic rejects temperature alongside extended thinking"
            );
        }
        if body.top_p.take().is_some() {
            tracing::warn!(
                backend = "anthropic",
                model = %opts.model,
                knob = "top_p",
                "dropped: Anthropic rejects top_p alongside extended thinking"
            );
        }
    }
    Ok(())
}

/// Apply `cache_control` to messages at each `(index, ttl)` in the plan.
///
/// `cache_control` rides on a content block, not a message — so when the
/// message content is the bare-string form ([`MessageContent::Text`]),
/// we promote it to a single-element [`MessageContent::Blocks`] first.
/// The annotation lands on the **last cache-eligible block** in the
/// message; under Anthropic's prefix semantics, that caches the entire
/// prefix through the message.
///
/// [`RequestContent::Thinking`] is not cache-eligible (the wire shape
/// has no `cache_control` field). If the last block is a Thinking block,
/// we walk backward to find the nearest cache-eligible block. If no
/// such block exists, we log a warning and skip — the breakpoint is
/// dropped rather than silently no-op.
///
/// Out-of-range indices are logged and skipped.
fn apply_message_breakpoints(
    messages: &mut [RequestMessage],
    breakpoints: &[(usize, CacheTtl)],
) {
    for &(idx, ttl) in breakpoints {
        let Some(msg) = messages.get_mut(idx) else {
            tracing::warn!(
                index = idx,
                len = messages.len(),
                "MessageIndex cache breakpoint dropped: index out of range"
            );
            continue;
        };

        // Promote Text content to single-block form so cache_control has
        // something to ride on.
        if let MessageContent::Text(text) = &msg.content {
            msg.content = MessageContent::Blocks(vec![RequestContent::Text {
                text: text.clone(),
                cache_control: None,
            }]);
        }

        let MessageContent::Blocks(blocks) = &mut msg.content else {
            unreachable!("content promoted to Blocks above");
        };

        if !apply_cache_to_last_eligible(blocks, ttl) {
            tracing::warn!(
                index = idx,
                "MessageIndex cache breakpoint dropped: no cache-eligible content block \
                 (message contains only Thinking blocks)"
            );
        }
    }
}

/// Set `cache_control` on the last cache-eligible block in `blocks`.
/// Returns `true` if a block accepted the annotation.
fn apply_cache_to_last_eligible(blocks: &mut [RequestContent], ttl: CacheTtl) -> bool {
    let cc = cache_control_for(ttl);
    for block in blocks.iter_mut().rev() {
        match block {
            RequestContent::Text { cache_control, .. }
            | RequestContent::CitedText { cache_control, .. }
            | RequestContent::Image { cache_control, .. }
            | RequestContent::ToolUse { cache_control, .. }
            | RequestContent::ToolResult { cache_control, .. } => {
                *cache_control = Some(cc);
                return true;
            }
            // Moving a cache marker is not a history edit, so the API's own
            // block may carry one.
            RequestContent::Raw(serde_json::Value::Object(block)) => {
                block.insert("cache_control".into(), serde_json::to_value(cc).expect("cache_control serializes"));
                return true;
            }
            RequestContent::Raw(_) => continue,
            RequestContent::Thinking { .. } | RequestContent::RedactedThinking { .. } => continue,
        }
    }
    false
}

fn build_tools(
    tools: &[crate::llm::ToolDefinition],
    hosted: &[crate::llm::stream::HostedToolSpec],
    cache_ttl: Option<CacheTtl>,
) -> Vec<RequestTool> {
    if tools.is_empty() && hosted.is_empty() {
        if cache_ttl.is_some() {
            tracing::warn!(
                "Tools cache breakpoint dropped: tools array is empty"
            );
        }
        return Vec::new();
    }
    let client = tools.iter().map(|td| RequestTool {
        kind: None,
        name: td.name.clone(),
        description: Some(td.description.clone()),
        input_schema: Some(td.input_schema.clone()),
        options: serde_json::Map::new(),
        cache_control: None,
    });
    let hosted = hosted.iter().map(|spec| {
        let mut options = serde_json::Map::new();
        if let Some(max) = spec.max_uses {
            options.insert("max_uses".into(), max.into());
        }
        if !spec.allowed_domains.is_empty() {
            options.insert("allowed_domains".into(), spec.allowed_domains.clone().into());
        }
        if !spec.blocked_domains.is_empty() {
            options.insert("blocked_domains".into(), spec.blocked_domains.clone().into());
        }
        RequestTool {
            kind: Some(spec.wire_type.clone()),
            name: spec.name.clone(),
            description: None,
            input_schema: None,
            options,
            cache_control: None,
        }
    });
    let mut out: Vec<RequestTool> = client.chain(hosted).collect();
    // One marker on the last entry caches the whole array.
    if let Some(last) = out.last_mut() {
        last.cache_control = cache_ttl.map(cache_control_for);
    }
    out
}

fn build_system(
    text: Option<&str>,
    cache_ttl: Option<CacheTtl>,
) -> Option<SystemPrompt> {
    let text = text?;
    if text.is_empty() {
        if cache_ttl.is_some() {
            tracing::warn!(
                "System cache breakpoint dropped: system prompt is empty"
            );
        }
        return None;
    }
    match cache_ttl {
        Some(ttl) => Some(SystemPrompt::Blocks(vec![
            SystemBlock::text(text).with_cache_control(cache_control_for(ttl))
        ])),
        None => Some(SystemPrompt::Text(text.to_string())),
    }
}

fn build_message(index: usize, msg: &Message, native_system: bool, dialect: Dialect) -> Result<RequestMessage, LlmError> {
    // A system message the API cannot take at this point goes as user text
    // (`native_system_messages`).
    let role = match msg.role {
        Role::System if native_system => MessageRole::System,
        Role::User | Role::System => MessageRole::User,
        Role::Assistant => MessageRole::Assistant,
    };
    let content = match &msg.content {
        KaiContent::Text(t) if !t.is_empty() => MessageContent::Text(t.clone()),
        KaiContent::Text(_) => MessageContent::Blocks(Vec::new()),
        KaiContent::Blocks(blocks) => {
            MessageContent::Blocks(blocks.iter().filter_map(|b| build_block(b, dialect)).collect())
        }
    };
    if matches!(&content, MessageContent::Blocks(blocks) if blocks.is_empty()) {
        return Err(LlmError::InvalidRequest(format!(
            "message {index} has no content to send to the Messages API after empty text and \
             unusable reasoning were dropped; the API rejects an empty message"
        )));
    }
    // A turn-scoped message clears only as a system message; as user text
    // it stays, like any other.
    let clear_at = (role == MessageRole::System && msg.turn_scoped).then_some("next_user_message");
    Ok(RequestMessage { role, content, clear_at })
}

/// Whether `signature` is one a stream of this dialect produced. Anthropic's
/// signatures are base64; DeepSeek's Messages endpoint signs with a UUID.
/// Every other provider's marker (`openai-compat-reasoning`, `council-reasoning`)
/// fits neither, and the redacted-thinking marker holds `:`.
fn is_own_signature(signature: &str, dialect: Dialect) -> bool {
    match dialect {
        Dialect::Anthropic => {
            !signature.is_empty()
                && signature
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
        }
        Dialect::DeepSeek => uuid::Uuid::parse_str(signature).is_ok(),
    }
}

/// Translate one kaijutsu [`ContentBlock`] into an Anthropic
/// [`RequestContent`]. Returns `None` for a block that must not be sent:
/// empty text, which the API rejects, and reasoning the server cannot verify
/// (no signature, another provider's signature, or a redacted block for a
/// server that does not take one), each with a warning.
fn build_block(block: &ContentBlock, dialect: Dialect) -> Option<RequestContent> {
    match block {
        ContentBlock::Text { text } if text.is_empty() => {
            tracing::warn!("dropping an empty text block from the request: the Messages API rejects it");
            None
        }
        ContentBlock::Text { text } => Some(RequestContent::Text {
            text: text.clone(),
            cache_control: None,
        }),
        ContentBlock::ToolUse { id, name, input, .. } => Some(RequestContent::ToolUse {
            id: id.clone(),
            name: name.clone(),
            input: input.clone(),
            cache_control: None,
        }),
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => Some(RequestContent::ToolResult {
            tool_use_id: tool_use_id.clone(),
            content: content.clone(),
            is_error: is_error.then_some(true),
            cache_control: None,
        }),
        ContentBlock::Media {
            hash,
            media_type,
            data_base64,
        } => match crate::llm::image_or_marker(hash, media_type, data_base64.as_deref()) {
            Ok(data) => Some(RequestContent::Image {
                source: ImageSource {
                    kind: "base64",
                    media_type: media_type.clone(),
                    data: data.to_string(),
                },
                cache_control: None,
            }),
            // Not sent — a text marker tells the model that media existed at
            // this turn and why it is not here.
            Err(marker) => Some(RequestContent::Text { text: marker, cache_control: None }),
        },
        ContentBlock::Reasoning { text, signature } => build_reasoning(text, signature.as_deref(), dialect),
        // build_request lowered every hosted block another dialect wrote, so
        // these are Anthropic's own.
        ContentBlock::CitedText { text, citations } => Some(RequestContent::CitedText {
            text: text.clone(),
            citations: citations.block.clone(),
            cache_control: None,
        }),
        ContentBlock::HostedCall { raw, .. } | ContentBlock::HostedResult { raw, .. } => {
            Some(RequestContent::Raw(raw.block.clone()))
        }
        ContentBlock::Effort { .. } => None,
    }
}

fn build_reasoning(text: &str, signature: Option<&str>, dialect: Dialect) -> Option<RequestContent> {
    // The API rejects a thinking block with no signature. It cannot have come
    // from this client's own stream, so it is reasoning from another source.
    let Some(signature) = signature.filter(|s| !s.is_empty()) else {
        tracing::warn!(
            "dropping a reasoning block with no signature from the request: \
             the Messages API rejects an unsigned thinking block"
        );
        return None;
    };
    if let Some(data) = signature.strip_prefix(REDACTED_THINKING_PREFIX) {
        return match dialect {
            Dialect::Anthropic => Some(RequestContent::RedactedThinking { data: data.to_string() }),
            Dialect::DeepSeek => {
                tracing::warn!("dropping a redacted thinking block: only the Anthropic dialect takes one");
                None
            }
        };
    }
    if !is_own_signature(signature, dialect) {
        tracing::warn!(
            ?dialect,
            "dropping a reasoning block with a signature this dialect's streams do not produce: \
             the server rejects or ignores thinking it did not sign"
        );
        return None;
    }
    Some(RequestContent::Thinking {
        thinking: text.to_string(),
        signature: Some(signature.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ToolDefinition;

    fn opts(model: &str) -> BuildOpts {
        BuildOpts::new(model, 4096)
    }

    /// Shadows `super::build_request` for the Anthropic dialect.
    fn build_request(opts: &BuildOpts, messages: &[Message], streaming: bool) -> MessagesRequest {
        super::build_request(opts, messages, streaming, Dialect::Anthropic).unwrap()
    }

    const SIGNATURE: &str = "EqQBCgIYAhIMc2lnbmF0dXJl+/==";

    /// A turn's context rides as `metadata.user_id` on Anthropic's API only;
    /// the DeepSeek dialect is another server.
    ///
    /// Falsified by `metadata` on a DeepSeek request.
    #[test]
    fn only_the_anthropic_dialect_carries_metadata() {
        use crate::llm::request_dump::RequestTrace;
        use kaijutsu_types::{ContextId, TurnId};
        let context = ContextId::new();
        let o = opts("m").with_trace(RequestTrace::new(context, TurnId::new(), 1, None));
        let messages = [Message::user("hi")];
        let anthropic = super::build_request(&o, &messages, true, Dialect::Anthropic).unwrap();
        assert_eq!(anthropic.metadata.map(|m| m.user_id), Some(context.to_string()));
        assert_eq!(super::build_request(&o, &messages, true, Dialect::DeepSeek).unwrap().metadata, None);
    }

    #[test]
    fn minimal_user_message_round_trips() {
        let messages = vec![Message::user("hello")];
        let req = build_request(&opts("claude-haiku-4-5"), &messages, false);
        assert_eq!(req.model, "claude-haiku-4-5");
        assert_eq!(req.messages.len(), 1);
        match req.messages[0].role {
            MessageRole::User => {}
            other => panic!("expected user, got {other:?}"),
        }
        match &req.messages[0].content {
            MessageContent::Text(t) => assert_eq!(t, "hello"),
            other => panic!("expected text content, got {other:?}"),
        }
        assert!(req.stream.is_none(), "non-streaming omits stream field");
    }

    /// A model without mid-conversation system messages takes a kernel
    /// instruction as user text.
    #[test]
    fn a_kernel_instruction_is_user_text() {
        let messages = vec![Message::user("hi"), Message::assistant("hello"), Message::system("call done")];
        let req = build_request(&opts("claude-haiku-4-5"), &messages, false);
        assert!(matches!(req.messages[2].role, MessageRole::User));
        assert!(matches!(&req.messages[2].content, MessageContent::Text(t) if t == "call done"));
    }

    fn roles(req: &MessagesRequest) -> Vec<&'static str> {
        req.messages
            .iter()
            .map(|m| match m.role {
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
                MessageRole::System => "system",
            })
            .collect()
    }

    /// After a user turn, at the end or before a reply, a system message is
    /// the API's own `role: "system"`, so the model never reads it as the
    /// person's words.
    #[test]
    fn a_system_message_after_a_user_turn_is_native_where_the_model_takes_it() {
        for model in ["claude-haiku-5-5", "claude-opus-5-5", "claude-sonnet-5-5", "claude-opus-4-8", "claude-fable-5-1"] {
            let last = build_request(&opts(model), &[Message::user("hi"), Message::system("note")], false);
            assert_eq!(roles(&last), ["user", "system"], "{model}");
            let before_reply = build_request(
                &opts(model),
                &[Message::user("hi"), Message::system("a"), Message::system("b"), Message::assistant("ok")],
                false,
            );
            assert_eq!(roles(&before_reply), ["user", "system", "system", "assistant"], "{model}");
        }
        let v = serde_json::to_value(build_request(
            &opts("claude-haiku-5-5"),
            &[Message::user("hi"), Message::system("note")],
            false,
        ))
        .unwrap();
        assert_eq!(v["messages"][1]["role"], "system", "{v}");
    }

    /// The API takes a system message only right after a user turn, and only
    /// at the end or before an assistant turn; anywhere else it is a 400, so
    /// the message goes as user text.
    #[test]
    fn a_system_message_the_api_would_refuse_there_is_user_text() {
        let after_reply = build_request(
            &opts("claude-haiku-5-5"),
            &[Message::user("hi"), Message::assistant("hello"), Message::system("note")],
            false,
        );
        assert_eq!(roles(&after_reply), ["user", "assistant", "user"]);
        let before_user = build_request(
            &opts("claude-haiku-5-5"),
            &[Message::user("hi"), Message::system("note"), Message::user("again")],
            false,
        );
        assert_eq!(roles(&before_user), ["user", "user", "user"]);
        let first = build_request(&opts("claude-haiku-5-5"), &[Message::system("note"), Message::user("hi")], false);
        assert_eq!(roles(&first), ["user", "user"]);
    }

    /// A turn-scoped system message the API can take goes with
    /// `clear_at: "next_user_message"` and its beta header: it renders for
    /// the turn it precedes, then stays in the history cleared, costing no
    /// input tokens and changing nothing before later thinking blocks.
    /// Cleared copies are sent again as they were.
    #[test]
    fn a_turn_scoped_system_message_clears_at_the_next_user_message() {
        let messages = [
            Message::user("I sit."),
            Message::system("Stay in the scene.").turn_scoped(),
            Message::assistant("Clack, clack."),
            Message::user("I wave."),
            Message::system("Stay in the scene.").turn_scoped(),
        ];
        let req = build_request(&opts("claude-haiku-5-5"), &messages, false);
        assert_eq!(roles(&req), ["user", "system", "assistant", "user", "system"]);
        assert_eq!(req.betas, vec![CLEAR_AT_BETA]);
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["messages"][1]["clear_at"], "next_user_message", "{v}");
        assert_eq!(v["messages"][4]["clear_at"], "next_user_message", "{v}");
        assert!(v["messages"][0].get("clear_at").is_none(), "{v}");

        let plain = build_request(&opts("claude-haiku-5-5"), &[Message::user("hi"), Message::system("note")], false);
        assert!(plain.betas.is_empty());
        assert!(serde_json::to_value(&plain).unwrap()["messages"][1].get("clear_at").is_none());
    }

    /// Where the API cannot take the message as a system message, or the
    /// model has no turn-scoped messages, it is plain user text: it stays,
    /// and no header names a feature the body does not use.
    #[test]
    fn a_turn_scoped_message_without_a_system_place_is_kept_user_text() {
        let before_user = build_request(
            &opts("claude-haiku-5-5"),
            &[Message::user("hi"), Message::system("note").turn_scoped(), Message::user("again")],
            false,
        );
        assert_eq!(roles(&before_user), ["user", "user", "user"]);
        assert!(before_user.betas.is_empty());
        assert!(serde_json::to_value(&before_user).unwrap()["messages"][1].get("clear_at").is_none());

        let old = build_request(&opts("claude-haiku-4-5"), &[Message::user("hi"), Message::system("note").turn_scoped()], false);
        assert_eq!(roles(&old), ["user", "user"]);
        assert!(old.betas.is_empty());
    }

    /// The API refuses `cache_control` on a turn-scoped message, and a
    /// cleared one is never part of a cache key, so a breakpoint asked for
    /// there lands on the message before it.
    #[test]
    fn a_cache_breakpoint_on_a_turn_scoped_message_lands_on_the_turn_before_it() {
        let mut o = opts("claude-haiku-5-5");
        o.cache_breakpoints = vec![CacheTarget::MessageIndex(1, CacheTtl::Ephemeral)];
        let req = build_request(&o, &[Message::user("I sit."), Message::system("Stay.").turn_scoped()], false);
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["messages"][0]["content"][0]["cache_control"]["type"], "ephemeral", "{v}");
        assert_eq!(v["messages"][1]["content"], "Stay.", "the turn-scoped message keeps plain text: {v}");
    }

    /// Claude Sonnet 5, models before the feature, and DeepSeek's endpoint
    /// keep user text.
    #[test]
    fn a_system_message_is_user_text_where_the_model_or_server_lacks_the_feature() {
        let messages = [Message::user("hi"), Message::system("note")];
        for model in ["claude-sonnet-5", "claude-opus-4-7", "claude-haiku-4-5", "claude-sonnet-4-6"] {
            assert_eq!(roles(&build_request(&opts(model), &messages, false)), ["user", "user"], "{model}");
        }
        let deepseek = super::build_request(&opts("claude-haiku-5-5"), &messages, false, Dialect::DeepSeek).unwrap();
        assert_eq!(roles(&deepseek), ["user", "user"]);
    }

    #[test]
    fn streaming_flag_emits_stream_true() {
        let messages = vec![Message::user("hi")];
        let req = build_request(&opts("claude-haiku-4-5"), &messages, true);
        assert_eq!(req.stream, Some(true));
    }

    #[test]
    fn tool_use_round_trip_in_assistant_message() {
        let messages = vec![Message::with_tool_uses(
            Some("Let me check".into()),
            vec![ContentBlock::ToolUse {
                id: "toolu_01ABC".into(),
                name: "get_weather".into(),
                input: serde_json::json!({"location": "Tokyo"}),
                signature: None,
            }],
        )];
        let req = build_request(&opts("claude-haiku-4-5"), &messages, false);
        let blocks = match &req.messages[0].content {
            MessageContent::Blocks(b) => b,
            other => panic!("expected blocks, got {other:?}"),
        };
        assert_eq!(blocks.len(), 2, "text + tool_use");
        match &blocks[1] {
            RequestContent::ToolUse { id, name, input, .. } => {
                assert_eq!(id, "toolu_01ABC");
                assert_eq!(name, "get_weather");
                assert_eq!(input["location"], "Tokyo");
            }
            other => panic!("expected tool_use second, got {other:?}"),
        }
    }

    #[test]
    fn tool_result_round_trip_with_is_error() {
        let messages = vec![Message::tool_results(vec![ContentBlock::ToolResult {
            tool_use_id: "toolu_01ABC".into(),
            content: "boom".into(),
            is_error: true,
        }])];
        let req = build_request(&opts("claude-haiku-4-5"), &messages, false);
        let blocks = match &req.messages[0].content {
            MessageContent::Blocks(b) => b,
            other => panic!("expected blocks, got {other:?}"),
        };
        match &blocks[0] {
            RequestContent::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } => {
                assert_eq!(tool_use_id, "toolu_01ABC");
                assert_eq!(content, "boom");
                assert_eq!(*is_error, Some(true), "is_error: true must serialize");
            }
            other => panic!("expected tool_result, got {other:?}"),
        }
    }

    #[test]
    fn tool_result_success_omits_is_error() {
        // Anthropic treats omitted is_error as false. Round-trip: kaijutsu
        // is_error=false → Anthropic field omitted.
        let messages = vec![Message::tool_results(vec![ContentBlock::ToolResult {
            tool_use_id: "toolu_01ABC".into(),
            content: "ok".into(),
            is_error: false,
        }])];
        let req = build_request(&opts("claude-haiku-4-5"), &messages, false);
        let blocks = match &req.messages[0].content {
            MessageContent::Blocks(b) => b,
            other => panic!("expected blocks, got {other:?}"),
        };
        match &blocks[0] {
            RequestContent::ToolResult { is_error, .. } => {
                assert_eq!(*is_error, None, "is_error: false → omit from wire");
            }
            other => panic!("expected tool_result, got {other:?}"),
        }
    }

    #[test]
    fn image_with_data_serializes_as_base64_source() {
        let messages = vec![Message {
            role: Role::User,
            content: KaiContent::Blocks(vec![ContentBlock::Media {
                hash: "abc".into(),
                media_type: "image/png".into(),
                data_base64: Some("AAAA".into()),
            }]),
            turn_scoped: false,
        }];
        let req = build_request(&opts("claude-haiku-4-5"), &messages, false);
        let blocks = match &req.messages[0].content {
            MessageContent::Blocks(b) => b,
            other => panic!("expected blocks, got {other:?}"),
        };
        match &blocks[0] {
            RequestContent::Image { source, .. } => {
                assert_eq!(source.kind, "base64");
                assert_eq!(source.media_type, "image/png");
                assert_eq!(source.data, "AAAA");
            }
            other => panic!("expected image, got {other:?}"),
        }
    }

    #[test]
    fn image_without_data_falls_back_to_text_marker() {
        let messages = vec![Message {
            role: Role::User,
            content: KaiContent::Blocks(vec![ContentBlock::Media {
                hash: "abc".into(),
                media_type: "image/png".into(),
                data_base64: None,
            }]),
            turn_scoped: false,
        }];
        let req = build_request(&opts("claude-haiku-4-5"), &messages, false);
        let blocks = match &req.messages[0].content {
            MessageContent::Blocks(b) => b,
            other => panic!("expected blocks, got {other:?}"),
        };
        match &blocks[0] {
            RequestContent::Text { text, .. } => {
                assert!(text.contains("abc"), "marker must include hash");
                assert!(text.contains("image/png"));
                assert!(text.contains("omitted"));
            }
            other => panic!("expected text marker, got {other:?}"),
        }
    }

    #[test]
    fn audio_becomes_a_marker_naming_its_type() {
        let messages = vec![Message {
            role: Role::User,
            content: KaiContent::Blocks(vec![ContentBlock::Media {
                hash: "abc".into(),
                media_type: "audio/wav".into(),
                data_base64: Some("AAAA".into()),
            }]),
            turn_scoped: false,
        }];
        let req = build_request(&opts("claude-haiku-4-5"), &messages, false);
        let blocks = match &req.messages[0].content {
            MessageContent::Blocks(b) => b,
            other => panic!("expected blocks, got {other:?}"),
        };
        match &blocks[0] {
            RequestContent::Text { text, .. } => {
                assert!(text.contains("audio/wav") && text.contains("images only"), "{text}");
            }
            other => panic!("expected text marker, got {other:?}"),
        }
    }

    #[test]
    fn reasoning_block_round_trips_with_signature() {
        let messages = vec![Message::with_reasoning_text_and_tool_uses(
            vec![("let me think".into(), Some(SIGNATURE.into()))],
            Some("answer".into()),
            vec![],
        )];
        let req = build_request(&opts("claude-haiku-4-5"), &messages, false);
        let blocks = match &req.messages[0].content {
            MessageContent::Blocks(b) => b,
            other => panic!("expected blocks, got {other:?}"),
        };
        // Reasoning must come before text per kaijutsu order.
        match &blocks[0] {
            RequestContent::Thinking { thinking, signature } => {
                assert_eq!(thinking, "let me think");
                assert_eq!(signature.as_deref(), Some(SIGNATURE));
            }
            other => panic!("expected thinking first, got {other:?}"),
        }
        match &blocks[1] {
            RequestContent::Text { text, .. } => assert_eq!(text, "answer"),
            other => panic!("expected text second, got {other:?}"),
        }
    }

    fn tool(name: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.into(),
            description: "".into(),
            input_schema: serde_json::json!({}),
        }
    }

    #[test]
    fn cache_breakpoint_tools_applies_to_last_tool_only() {
        let mut o = opts("claude-haiku-4-5");
        o.tools = vec![tool("first"), tool("second"), tool("third")];
        o.cache_breakpoints = vec![CacheTarget::Tools(CacheTtl::Ephemeral)];

        let req = build_request(&o, &[Message::user("hi")], false);
        assert!(req.tools[0].cache_control.is_none());
        assert!(req.tools[1].cache_control.is_none());
        assert_eq!(
            req.tools[2].cache_control,
            Some(CacheControl::ephemeral()),
            "cache_control lands on the last tool — covers the whole array under Anthropic prefix semantics"
        );
    }

    #[test]
    fn cache_breakpoint_tools_with_extended_ttl_serializes_1h() {
        let mut o = opts("claude-haiku-4-5");
        o.tools = vec![tool("only")];
        o.cache_breakpoints = vec![CacheTarget::Tools(CacheTtl::Extended)];

        let req = build_request(&o, &[Message::user("hi")], false);
        assert_eq!(
            req.tools[0].cache_control,
            Some(CacheControl::extended()),
            "Extended TTL must produce the 1h-flavored cache_control"
        );
        let cc = serde_json::to_value(req.tools[0].cache_control).unwrap();
        assert_eq!(cc["ttl"], "1h");
    }

    #[test]
    fn cache_breakpoint_system_promotes_to_block_list() {
        let mut o = opts("claude-haiku-4-5").with_system("You are helpful.");
        o.cache_breakpoints = vec![CacheTarget::System(CacheTtl::Ephemeral)];

        let req = build_request(&o, &[Message::user("hi")], false);
        match req.system {
            Some(SystemPrompt::Blocks(blocks)) => {
                assert_eq!(blocks.len(), 1);
                assert_eq!(blocks[0].cache_control, Some(CacheControl::ephemeral()));
            }
            other => panic!("system must promote to block list when cached, got {other:?}"),
        }
    }

    #[test]
    fn cache_breakpoint_system_with_extended_ttl_serializes_1h() {
        let mut o = opts("claude-haiku-4-5").with_system("hi");
        o.cache_breakpoints = vec![CacheTarget::System(CacheTtl::Extended)];

        let req = build_request(&o, &[Message::user("x")], false);
        match req.system {
            Some(SystemPrompt::Blocks(blocks)) => {
                assert_eq!(blocks[0].cache_control, Some(CacheControl::extended()));
            }
            other => panic!("expected Blocks, got {other:?}"),
        }
    }

    #[test]
    fn no_cache_breakpoints_uses_plain_string_system() {
        let o = opts("claude-haiku-4-5").with_system("You are helpful.");
        let req = build_request(&o, &[Message::user("hi")], false);
        match req.system {
            Some(SystemPrompt::Text(t)) => assert_eq!(t, "You are helpful."),
            other => panic!("system must stay plain string when uncached, got {other:?}"),
        }
    }

    #[test]
    fn empty_system_omits_from_request() {
        let o = opts("claude-haiku-4-5").with_system("");
        let req = build_request(&o, &[Message::user("hi")], false);
        assert!(req.system.is_none(), "empty system must skip-serialize");
    }

    fn tools_and_system(o: BuildOpts) -> BuildOpts {
        let mut o = o.with_system("sys").with_tools(vec![tool("t")]);
        o.cache_breakpoints = vec![
            CacheTarget::Tools(CacheTtl::Extended),
            CacheTarget::System(CacheTtl::Ephemeral),
        ];
        o
    }

    /// The default rc places tools and system breakpoints only, so without
    /// the top-level field a long agent loop re-reads its whole history
    /// uncached on every request.
    #[test]
    fn a_cached_anthropic_request_auto_caches_the_tail() {
        let o = tools_and_system(opts("claude-haiku-5-5"));
        let msgs = [Message::user("a"), Message::assistant("b"), Message::user("c")];
        let req = build_request(&o, &msgs, true);
        assert_eq!(req.cache_control, Some(CacheControl::ephemeral()));
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["cache_control"], serde_json::json!({"type": "ephemeral"}));
    }

    #[test]
    fn a_request_without_breakpoints_does_not_auto_cache() {
        let req = build_request(&opts("claude-haiku-5-5"), &[Message::user("a")], true);
        assert!(req.cache_control.is_none());
        let json = serde_json::to_value(&req).unwrap();
        assert!(json.get("cache_control").is_none(), "the field is omitted: {json}");
    }

    /// DeepSeek speaks the Messages dialect but is not Anthropic's API.
    #[test]
    fn the_deepseek_dialect_does_not_auto_cache() {
        let o = tools_and_system(opts("deepseek-flash"));
        let req = super::build_request(&o, &[Message::user("a")], true, Dialect::DeepSeek).unwrap();
        assert!(req.cache_control.is_none());
    }

    /// The automatic breakpoint takes a slot; with all 4 taken the API 400s.
    #[test]
    fn four_explicit_breakpoints_leave_no_slot_for_auto() {
        let mut o = opts("claude-haiku-5-5").with_system("sys").with_tools(vec![tool("t")]);
        o.cache_breakpoints = vec![
            CacheTarget::Tools(CacheTtl::Ephemeral),
            CacheTarget::System(CacheTtl::Ephemeral),
            CacheTarget::MessageIndex(0, CacheTtl::Ephemeral),
            CacheTarget::MessageIndex(1, CacheTtl::Ephemeral),
        ];
        let msgs = [Message::user("a"), Message::assistant("b"), Message::user("c")];
        assert!(build_request(&o, &msgs, true).cache_control.is_none());
    }

    /// An explicit marker on the last message with another TTL is a 400, and
    /// one with the same TTL makes the automatic field a no-op.
    #[test]
    fn an_explicit_marker_on_the_last_message_leaves_auto_off() {
        let mut o = tools_and_system(opts("claude-haiku-5-5"));
        o.cache_breakpoints.push(CacheTarget::MessageIndex(2, CacheTtl::Extended));
        let msgs = [Message::user("a"), Message::assistant("b"), Message::user("c")];
        assert!(build_request(&o, &msgs, true).cache_control.is_none());
    }

    // ==================================================================
    #[test]
    fn no_breakpoints_means_zero_cache_control_on_anything() {
        let o = opts("claude-haiku-4-5")
            .with_system("sys")
            .with_tools(vec![ToolDefinition {
                name: "t".into(),
                description: "".into(),
                input_schema: serde_json::json!({}),
            }]);
        let req = build_request(&o, &[Message::user("hi")], false);
        assert!(req.tools[0].cache_control.is_none());
        match req.system {
            Some(SystemPrompt::Text(_)) => {}
            other => panic!("empty breakpoints → string system, got {other:?}"),
        }
    }

    /// Pull `cache_control` off the last block of the message at `idx`.
    fn last_block_cc(req: &MessagesRequest, idx: usize) -> Option<CacheControl> {
        let msg = req
            .messages
            .get(idx)
            .unwrap_or_else(|| panic!("no message at index {idx}"));
        let blocks = match &msg.content {
            MessageContent::Blocks(b) => b,
            other => panic!("expected Blocks at index {idx}, got {other:?}"),
        };
        let last = blocks.last().expect("message has no blocks");
        match last {
            RequestContent::Text { cache_control, .. }
            | RequestContent::Image { cache_control, .. }
            | RequestContent::ToolUse { cache_control, .. }
            | RequestContent::ToolResult { cache_control, .. }
            | RequestContent::CitedText { cache_control, .. } => *cache_control,
            RequestContent::Raw(block) => block.get("cache_control").map(|_| cache_control_for(CacheTtl::Ephemeral)),
            RequestContent::Thinking { .. } | RequestContent::RedactedThinking { .. } => {
                panic!("last block is Thinking — not cache-eligible")
            }
        }
    }

    #[test]
    fn cache_breakpoint_message_index_applies_cache_control_to_correct_message() {
        let mut o = opts("claude-haiku-4-5");
        o.cache_breakpoints = vec![CacheTarget::MessageIndex(1, CacheTtl::Ephemeral)];

        let messages = vec![
            Message::user("first"),
            Message::user("second"),
            Message::user("third"),
        ];
        let req = build_request(&o, &messages, false);

        // Message 0 and 2 unmodified — Text content stays as bare-string form.
        match &req.messages[0].content {
            MessageContent::Text(t) => assert_eq!(t, "first"),
            other => panic!("message 0 must stay bare-string, got {other:?}"),
        }
        match &req.messages[2].content {
            MessageContent::Text(t) => assert_eq!(t, "third"),
            other => panic!("message 2 must stay bare-string, got {other:?}"),
        }
        // Message 1 promoted with cache_control.
        assert_eq!(last_block_cc(&req, 1), Some(CacheControl::ephemeral()));
    }

    #[test]
    fn cache_breakpoint_message_index_promotes_text_content_to_blocks() {
        let mut o = opts("claude-haiku-4-5");
        o.cache_breakpoints = vec![CacheTarget::MessageIndex(0, CacheTtl::Ephemeral)];

        let req = build_request(&o, &[Message::user("hello")], false);

        // cache_control can't ride on bare-string content, so the target
        // message must have been promoted to a single-element Blocks form.
        match &req.messages[0].content {
            MessageContent::Blocks(blocks) => {
                assert_eq!(blocks.len(), 1);
                match &blocks[0] {
                    RequestContent::Text { text, cache_control } => {
                        assert_eq!(text, "hello");
                        assert_eq!(*cache_control, Some(CacheControl::ephemeral()));
                    }
                    other => panic!("expected Text block, got {other:?}"),
                }
            }
            other => panic!("Text content must promote to Blocks when breakpointed, got {other:?}"),
        }
    }

    #[test]
    fn cache_breakpoint_message_index_lands_on_last_block_of_multi_block_message() {
        let mut o = opts("claude-haiku-4-5");
        o.cache_breakpoints = vec![CacheTarget::MessageIndex(0, CacheTtl::Ephemeral)];

        // Assistant message with text + tool_use; cache_control must
        // land on the tool_use (the last block) under prefix semantics.
        let messages = vec![Message::with_tool_uses(
            Some("Let me check".into()),
            vec![ContentBlock::ToolUse {
                id: "toolu_01".into(),
                name: "get_weather".into(),
                input: serde_json::json!({"city": "Tokyo"}),
                signature: None,
            }],
        )];
        let req = build_request(&o, &messages, false);

        let blocks = match &req.messages[0].content {
            MessageContent::Blocks(b) => b,
            other => panic!("expected Blocks, got {other:?}"),
        };
        assert_eq!(blocks.len(), 2, "text + tool_use");
        match &blocks[0] {
            RequestContent::Text { cache_control, .. } => {
                assert!(cache_control.is_none(), "first block must not be cached");
            }
            other => panic!("expected Text first, got {other:?}"),
        }
        match &blocks[1] {
            RequestContent::ToolUse { cache_control, .. } => {
                assert_eq!(
                    *cache_control,
                    Some(CacheControl::ephemeral()),
                    "cache_control lands on the last block of the target message"
                );
            }
            other => panic!("expected ToolUse last, got {other:?}"),
        }
    }

    #[test]
    fn cache_breakpoint_message_index_skips_trailing_thinking_blocks() {
        // Thinking blocks have no cache_control wire field. The breakpoint
        // must walk past them and land on the previous cache-eligible
        // block (the answer text in this case).
        let mut o = opts("claude-haiku-4-5");
        o.cache_breakpoints = vec![CacheTarget::MessageIndex(0, CacheTtl::Extended)];

        // Use the kaijutsu builder that produces Reasoning → Text order
        // — then manually flip in the assistant message to simulate a
        // message whose last block is Thinking.
        let messages = vec![Message {
            role: Role::Assistant,
            content: KaiContent::Blocks(vec![
                ContentBlock::Text {
                    text: "answer".into(),
                },
                ContentBlock::Reasoning {
                    text: "trailing thought".into(),
                    signature: Some("sig".into()),
                },
            ]),
            turn_scoped: false,
        }];
        let req = build_request(&o, &messages, false);

        let blocks = match &req.messages[0].content {
            MessageContent::Blocks(b) => b,
            other => panic!("expected Blocks, got {other:?}"),
        };
        assert_eq!(blocks.len(), 2);
        match &blocks[0] {
            RequestContent::Text { text, cache_control } => {
                assert_eq!(text, "answer");
                assert_eq!(
                    *cache_control,
                    Some(CacheControl::extended()),
                    "cache_control walks past the trailing Thinking block onto the prior Text"
                );
            }
            other => panic!("expected Text first, got {other:?}"),
        }
        assert!(matches!(&blocks[1], RequestContent::Thinking { .. }));
    }

    #[test]
    fn cache_breakpoint_message_index_drops_when_only_thinking_blocks() {
        // No cache-eligible block exists in the target message — the
        // breakpoint must be dropped (logged via tracing::warn) rather
        // than silently applied to nothing.
        let mut o = opts("claude-haiku-4-5");
        o.cache_breakpoints = vec![CacheTarget::MessageIndex(0, CacheTtl::Ephemeral)];

        let messages = vec![Message {
            role: Role::Assistant,
            content: KaiContent::Blocks(vec![ContentBlock::Reasoning {
                text: "only thinking".into(),
                signature: Some("sig".into()),
            }]),
            turn_scoped: false,
        }];
        let req = build_request(&o, &messages, false);

        let blocks = match &req.messages[0].content {
            MessageContent::Blocks(b) => b,
            other => panic!("expected Blocks, got {other:?}"),
        };
        match &blocks[0] {
            RequestContent::Thinking { .. } => {} // expected, no cache_control field exists
            other => panic!("expected Thinking, got {other:?}"),
        }
    }

    #[test]
    fn cache_breakpoint_message_index_out_of_range_drops_silently() {
        // Out-of-range index emits a warn log and skips. No panic, no
        // accidental cache_control on adjacent messages.
        let mut o = opts("claude-haiku-4-5");
        o.cache_breakpoints = vec![CacheTarget::MessageIndex(7, CacheTtl::Ephemeral)];

        let req = build_request(&o, &[Message::user("only")], false);

        // Single message stays in bare-string form (no breakpoint applied).
        match &req.messages[0].content {
            MessageContent::Text(t) => assert_eq!(t, "only"),
            other => panic!("out-of-range breakpoint must not promote any message, got {other:?}"),
        }
    }

    #[test]
    fn cache_breakpoint_message_index_with_extended_ttl_serializes_1h() {
        let mut o = opts("claude-haiku-4-5");
        o.cache_breakpoints = vec![CacheTarget::MessageIndex(0, CacheTtl::Extended)];

        let req = build_request(&o, &[Message::user("hi")], false);
        assert_eq!(last_block_cc(&req, 0), Some(CacheControl::extended()));
    }

    #[test]
    fn cache_breakpoints_combined_tools_system_message_with_mixed_ttls() {
        let mut o = opts("claude-haiku-4-5")
            .with_system("sys")
            .with_tools(vec![tool("t1"), tool("t2")]);
        o.cache_breakpoints = vec![
            CacheTarget::Tools(CacheTtl::Extended),
            CacheTarget::System(CacheTtl::Ephemeral),
            CacheTarget::MessageIndex(1, CacheTtl::Extended),
        ];

        let req = build_request(
            &o,
            &[
                Message::user("first"),
                Message::user("fork point"),
                Message::user("third"),
            ],
            false,
        );

        // Tools breakpoint on last tool with extended TTL.
        assert_eq!(req.tools[1].cache_control, Some(CacheControl::extended()));
        // System promoted to Blocks with ephemeral TTL.
        match req.system {
            Some(SystemPrompt::Blocks(ref b)) => {
                assert_eq!(b[0].cache_control, Some(CacheControl::ephemeral()));
            }
            ref other => panic!("expected Blocks, got {other:?}"),
        }
        // Message at index 1 has extended TTL on its (sole) block.
        assert_eq!(last_block_cc(&req, 1), Some(CacheControl::extended()));
        // Other messages stay bare-string.
        assert!(matches!(req.messages[0].content, MessageContent::Text(_)));
        assert!(matches!(req.messages[2].content, MessageContent::Text(_)));
    }

    #[test]
    fn cache_breakpoints_exceeding_4_cap_drops_extras_in_declaration_order() {
        // 5 unique breakpoints; the 4-cap means exactly one is dropped.
        // First-come-first-applied: the 5th breakpoint (MessageIndex(3))
        // is the one dropped.
        let mut o = opts("claude-haiku-4-5")
            .with_system("sys")
            .with_tools(vec![tool("t")]);
        o.cache_breakpoints = vec![
            CacheTarget::Tools(CacheTtl::Ephemeral),
            CacheTarget::System(CacheTtl::Ephemeral),
            CacheTarget::MessageIndex(0, CacheTtl::Ephemeral),
            CacheTarget::MessageIndex(1, CacheTtl::Ephemeral),
            CacheTarget::MessageIndex(2, CacheTtl::Ephemeral), // dropped
        ];

        let req = build_request(
            &o,
            &[
                Message::user("a"),
                Message::user("b"),
                Message::user("c"),
            ],
            false,
        );

        assert!(req.tools[0].cache_control.is_some());
        assert!(matches!(req.system, Some(SystemPrompt::Blocks(_))));
        assert!(last_block_cc(&req, 0).is_some());
        assert!(last_block_cc(&req, 1).is_some());
        // Message 2 stays in bare-string form — its breakpoint was over the cap.
        match &req.messages[2].content {
            MessageContent::Text(t) => assert_eq!(t, "c"),
            other => panic!("breakpoint past the 4-cap must not promote, got {other:?}"),
        }
    }

    #[test]
    fn cache_breakpoint_duplicate_message_index_dedupes_first_wins() {
        // Two breakpoints on the same index with different TTLs — the
        // first one applies; the second is dropped without consuming a
        // budget slot (verified by the 4-cap test elsewhere).
        let mut o = opts("claude-haiku-4-5");
        o.cache_breakpoints = vec![
            CacheTarget::MessageIndex(0, CacheTtl::Ephemeral),
            CacheTarget::MessageIndex(0, CacheTtl::Extended),
        ];

        let req = build_request(&o, &[Message::user("hi")], false);
        assert_eq!(
            last_block_cc(&req, 0),
            Some(CacheControl::ephemeral()),
            "first-write-wins: Ephemeral applies, Extended is dropped"
        );
    }

    #[test]
    fn cache_breakpoint_duplicate_tools_drops_second() {
        let mut o = opts("claude-haiku-4-5").with_tools(vec![tool("t")]);
        o.cache_breakpoints = vec![
            CacheTarget::Tools(CacheTtl::Ephemeral),
            CacheTarget::Tools(CacheTtl::Extended), // dropped
        ];
        let req = build_request(&o, &[Message::user("hi")], false);
        assert_eq!(req.tools[0].cache_control, Some(CacheControl::ephemeral()));
    }

    #[test]
    fn cache_breakpoint_tools_dropped_when_tools_empty() {
        // Tools breakpoint with no tools array is meaningless. Drop with
        // a warn log; don't accidentally consume a budget slot.
        let mut o = opts("claude-haiku-4-5");
        o.cache_breakpoints = vec![CacheTarget::Tools(CacheTtl::Ephemeral)];
        let req = build_request(&o, &[Message::user("hi")], false);
        assert!(req.tools.is_empty());
    }

    mod thinking_tunables {
        use super::*;
        use crate::llm::LlmError;

        #[test]
        fn auto_style_unset_matches_prior_default_for_model_behavior() {
            let o = opts("claude-opus-4-8"); // thinking_style unset -> "auto"
            let t = resolve_thinking(&o, Dialect::Anthropic).expect("auto must not error");
            assert!(matches!(t, Some(Thinking::Adaptive { .. })), "opus 4.8 defaults to adaptive");

            let o2 = opts("claude-haiku-4-5"); // pre-adaptive-generation model
            let t2 = resolve_thinking(&o2, Dialect::Anthropic).expect("auto must not error");
            assert!(t2.is_none(), "haiku has no adaptive support, same as before this change");
        }

        #[test]
        fn auto_style_with_effort_lands_on_output_config_when_adaptive_applies() {
            let mut o = opts("claude-opus-4-8");
            o.effort = Some("high".into());
            let mut req = build_request(&o, &[Message::user("hi")], true);
            apply_thinking(&mut req, &o, Dialect::Anthropic).unwrap();
            assert!(matches!(req.thinking, Some(Thinking::Adaptive { .. })), "opus defaults to adaptive");
            assert_eq!(req.output_config.unwrap().effort.as_deref(), Some("high"));
        }

        #[test]
        fn explicit_adaptive_style_forces_adaptive_with_effort() {
            let mut o = opts("claude-opus-4-8");
            o.thinking_style = Some("adaptive".into());
            o.effort = Some("max".into());
            let mut req = build_request(&o, &[Message::user("hi")], true);
            apply_thinking(&mut req, &o, Dialect::Anthropic).unwrap();
            assert!(matches!(req.thinking, Some(Thinking::Adaptive { .. })), "adaptive forced on");
            assert_eq!(req.output_config.unwrap().effort.as_deref(), Some("max"));
        }

        #[test]
        fn budget_style_without_thinking_budget_is_a_loud_error() {
            let mut o = opts("claude-opus-4-8");
            o.thinking_style = Some("budget".into());
            let err = resolve_thinking(&o, Dialect::Anthropic).unwrap_err();
            assert!(matches!(err, LlmError::InvalidRequest(_)));
            assert!(err.to_string().contains("thinking_budget"), "{err}");
            assert!(err.to_string().contains("claude-opus-4-8"), "{err}");
        }

        #[test]
        fn budget_style_with_budget_gte_max_tokens_is_a_loud_error() {
            let mut o = opts("claude-opus-4-8");
            o.max_tokens = Some(1000);
            o.thinking_style = Some("budget".into());
            o.thinking_budget = Some(1000); // inverted: budget == max_tokens
            let err = resolve_thinking(&o, Dialect::Anthropic).unwrap_err();
            assert!(err.to_string().contains("must be less than max_tokens"), "{err}");
        }

        #[test]
        fn budget_style_with_valid_budget_produces_enabled() {
            let mut o = opts("claude-opus-4-8");
            o.max_tokens = Some(8192);
            o.thinking_style = Some("budget".into());
            o.thinking_budget = Some(4096);
            let t = resolve_thinking(&o, Dialect::Anthropic).unwrap();
            match t {
                Some(Thinking::Enabled { budget_tokens }) => assert_eq!(budget_tokens, 4096),
                other => panic!("expected Enabled, got {other:?}"),
            }
        }

        #[test]
        fn effort_on_budget_tier_is_inert_but_does_not_error() {
            // effort has no field on the Enabled shape — it's dropped (and
            // warned at the tracing layer), never an error.
            let mut o = opts("claude-opus-4-8");
            o.max_tokens = Some(8192);
            o.thinking_style = Some("budget".into());
            o.thinking_budget = Some(4096);
            o.effort = Some("high".into());
            let t = resolve_thinking(&o, Dialect::Anthropic).unwrap();
            assert!(matches!(t, Some(Thinking::Enabled { .. })));
            // No panic, no field to inspect — Enabled has no effort slot.
        }

        #[test]
        fn thinking_budget_on_adaptive_style_is_inert_but_does_not_error() {
            let mut o = opts("claude-opus-4-8");
            o.thinking_style = Some("adaptive".into());
            o.thinking_budget = Some(4096); // no sink on the adaptive tier
            let t = resolve_thinking(&o, Dialect::Anthropic).unwrap();
            assert!(matches!(t, Some(Thinking::Adaptive { .. })));
        }

        #[test]
        fn unknown_thinking_style_is_a_loud_error() {
            let mut o = opts("claude-opus-4-8");
            o.thinking_style = Some("bogus".into());
            let err = resolve_thinking(&o, Dialect::Anthropic).unwrap_err();
            assert!(err.to_string().contains("bogus"), "{err}");
            assert!(err.to_string().contains("auto"), "{err}");
        }

        /// Adaptive thinking on Anthropic asks the API to drop thinking
        /// blocks whose earlier conversation changed (a filtered fork, a
        /// sliding window) instead of failing the request, and sends the
        /// beta header that field needs.
        #[test]
        fn adaptive_thinking_drops_mismatched_thinking_blocks() {
            let o = opts("claude-haiku-5-5");
            let mut req = build_request(&o, &[Message::user("hi")], true);
            apply_thinking(&mut req, &o, Dialect::Anthropic).unwrap();
            let v = serde_json::to_value(&req).unwrap();
            assert_eq!(v["thinking"]["block_binding"]["prefix_mismatch_behavior"], "drop_block", "{v}");
            assert_eq!(req.betas, vec![THINKING_BINDING_BETA]);
            assert!(v.get("betas").is_none(), "the beta list is a header, not a body field: {v}");
        }

        /// Budget thinking, no thinking, and DeepSeek's endpoint take no
        /// `block_binding`, and so no header.
        #[test]
        fn block_binding_only_rides_with_adaptive_thinking_on_anthropic() {
            let o = opts("claude-haiku-4-5");
            let mut req = build_request(&o, &[Message::user("hi")], true);
            apply_thinking(&mut req, &o, Dialect::Anthropic).unwrap();
            assert!(req.betas.is_empty());

            let mut o = opts("claude-opus-4-8");
            o.thinking_style = Some("off".into());
            let mut req = build_request(&o, &[Message::user("hi")], true);
            apply_thinking(&mut req, &o, Dialect::Anthropic).unwrap();
            assert!(req.betas.is_empty());

            let o = opts("deepseek-v4-pro");
            let mut req = super::super::build_request(&o, &[Message::user("hi")], true, Dialect::DeepSeek).unwrap();
            apply_thinking(&mut req, &o, Dialect::DeepSeek).unwrap();
            let v = serde_json::to_value(&req).unwrap();
            assert!(v["thinking"].get("block_binding").is_none(), "{v}");
            assert!(req.betas.is_empty());
        }

        /// Effort rides on the request's top-level `output_config`, beside
        /// `thinking`. Inside `thinking` the Messages API 400s with
        /// "thinking.adaptive.output_config: Extra inputs are not permitted".
        #[test]
        fn effort_serializes_as_top_level_output_config() {
            let mut o = opts("claude-sonnet-5-5"); // defaults to adaptive
            o.effort = Some("high".into());
            let mut req = build_request(&o, &[Message::user("hi")], true);
            apply_thinking(&mut req, &o, Dialect::Anthropic).expect("adaptive default must not error");
            let v = serde_json::to_value(&req).unwrap();
            assert_eq!(v["thinking"]["type"], "adaptive", "{v}");
            assert!(v["thinking"].get("output_config").is_none(), "{v}");
            assert_eq!(v["output_config"]["effort"], "high", "{v}");
        }

        #[test]
        fn effort_is_absent_when_thinking_is_off() {
            let mut o = opts("claude-haiku-4-5"); // no adaptive tier
            o.effort = Some("high".into());
            let mut req = build_request(&o, &[Message::user("hi")], true);
            apply_thinking(&mut req, &o, Dialect::Anthropic).expect("no thinking must not error");
            let v = serde_json::to_value(&req).unwrap();
            assert!(v.get("output_config").is_none(), "haiku 4.5 rejects effort: {v}");
        }

        #[test]
        fn apply_thinking_strips_temperature_and_top_p_when_thinking_on() {
            let mut o = opts("claude-opus-4-8"); // defaults to adaptive
            o.temperature = Some(0.7);
            o.top_p = Some(0.9);
            let mut req = build_request(&o, &[Message::user("hi")], true);
            apply_thinking(&mut req, &o, Dialect::Anthropic).expect("adaptive default must not error");
            assert!(req.thinking.is_some());
            assert!(
                req.temperature.is_none(),
                "temperature must be dropped when thinking is enabled"
            );
            assert!(
                req.top_p.is_none(),
                "top_p must be dropped when thinking is enabled"
            );
        }

        #[test]
        fn apply_thinking_keeps_temperature_and_top_p_when_thinking_off() {
            let mut o = opts("claude-haiku-4-5"); // no adaptive support -> thinking off
            o.temperature = Some(0.7);
            o.top_p = Some(0.9);
            let mut req = build_request(&o, &[Message::user("hi")], true);
            apply_thinking(&mut req, &o, Dialect::Anthropic).expect("no thinking on this model must not error");
            assert!(req.thinking.is_none());
            assert_eq!(req.temperature, Some(0.7), "sampling params flow when thinking is off");
            assert_eq!(req.top_p, Some(0.9), "sampling params flow when thinking is off");
        }

        #[test]
        fn apply_thinking_propagates_the_budget_validation_error() {
            let mut o = opts("claude-opus-4-8");
            o.thinking_style = Some("budget".into());
            // thinking_budget left unset -> error
            let mut req = build_request(&o, &[Message::user("hi")], true);
            let err = apply_thinking(&mut req, &o, Dialect::Anthropic).unwrap_err();
            assert!(matches!(err, LlmError::InvalidRequest(_)));
        }
    }

    fn assistant_with(blocks: Vec<ContentBlock>) -> Vec<Message> {
        vec![Message { role: Role::Assistant, content: KaiContent::Blocks(blocks), turn_scoped: false }]
    }

    fn built_blocks(messages: &[Message]) -> Vec<RequestContent> {
        let req = build_request(&opts("claude-haiku-5-5"), messages, false);
        match req.messages.into_iter().next().unwrap().content {
            MessageContent::Blocks(b) => b,
            other => panic!("expected blocks, got {other:?}"),
        }
    }

    /// The marker a redacted block carries on `ThinkingEnd` turns back into
    /// a `redacted_thinking` block with the same data, and no thinking text.
    #[test]
    fn a_redacted_thinking_marker_replays_as_a_redacted_block() {
        let blocks = built_blocks(&assistant_with(vec![
            ContentBlock::Reasoning {
                text: String::new(),
                signature: Some(format!("{REDACTED_THINKING_PREFIX}EmwKAhgB")),
            },
            ContentBlock::Text { text: "answer".into() },
        ]));
        match &blocks[0] {
            RequestContent::RedactedThinking { data } => assert_eq!(data, "EmwKAhgB"),
            other => panic!("expected redacted_thinking, got {other:?}"),
        }
        assert_eq!(blocks.len(), 2);
    }

    /// An unsigned thinking block is a 400 from the API, so it is not sent.
    #[test]
    fn an_unsigned_reasoning_block_is_not_sent() {
        let blocks = built_blocks(&assistant_with(vec![
            ContentBlock::Reasoning { text: "foreign".into(), signature: None },
            ContentBlock::Text { text: "answer".into() },
        ]));
        assert_eq!(blocks.len(), 1, "{blocks:?}");
        assert!(matches!(&blocks[0], RequestContent::Text { .. }));
    }

    fn built_with(dialect: Dialect, messages: &[Message]) -> Result<Vec<RequestMessage>, LlmError> {
        super::build_request(&opts("claude-haiku-5-5"), messages, false, dialect).map(|r| r.messages)
    }

    /// Withheld or omitted thinking has no text; the shared message builder
    /// keeps it and the Claude build sends it with its signature.
    #[test]
    fn a_signed_block_with_no_text_replays_through_the_shared_builder() {
        let message = Message::with_reasoning_text_and_tool_uses(
            vec![(String::new(), Some(SIGNATURE.into()))],
            Some("answer".into()),
            vec![],
        );
        let blocks = built_blocks(&[message]);
        assert!(
            matches!(&blocks[0], RequestContent::Thinking { thinking, signature }
                if thinking.is_empty() && signature.as_deref() == Some(SIGNATURE)),
            "{blocks:?}"
        );
        assert_eq!(blocks.len(), 2);
    }

    /// Anthropic rejects thinking it did not sign, so a signature another
    /// provider's stream produced never reaches it.
    #[test]
    fn another_providers_signature_is_not_sent() {
        for foreign in ["openai-compat-reasoning", "council-reasoning", "sig_with_underscore", "a b"] {
            let blocks = built_blocks(&assistant_with(vec![
                ContentBlock::Reasoning { text: "thoughts".into(), signature: Some(foreign.into()) },
                ContentBlock::Text { text: "answer".into() },
            ]));
            assert_eq!(blocks.len(), 1, "{foreign}: {blocks:?}");
            assert!(matches!(&blocks[0], RequestContent::Text { .. }), "{foreign}");
        }
    }

    /// Each dialect sends back the signatures its own streams produce: base64
    /// for Anthropic, a UUID for DeepSeek's Messages endpoint.
    #[test]
    fn each_dialect_keeps_only_its_own_signature() {
        let uuid = "4d287220-754e-4c3b-95a0-5d1231e5d989";
        let reasoning = |signature: &str| assistant_with(vec![
            ContentBlock::Reasoning { text: "thoughts".into(), signature: Some(signature.into()) },
            ContentBlock::Text { text: "answer".into() },
        ]);
        let count = |dialect, signature: &str| match &built_with(dialect, &reasoning(signature)).unwrap()[0].content {
            MessageContent::Blocks(b) => b.len(),
            other => panic!("expected blocks, got {other:?}"),
        };
        assert_eq!(count(Dialect::DeepSeek, uuid), 2, "DeepSeek keeps its UUID signature");
        assert_eq!(count(Dialect::Anthropic, uuid), 1, "Anthropic drops it");
        assert_eq!(count(Dialect::Anthropic, SIGNATURE), 2);
        assert_eq!(count(Dialect::DeepSeek, SIGNATURE), 1, "DeepSeek drops Anthropic's");
        assert_eq!(count(Dialect::DeepSeek, "openai-compat-reasoning"), 1);
    }

    /// Only the Anthropic dialect takes `redacted_thinking`.
    #[test]
    fn a_redacted_block_goes_to_the_anthropic_dialect_only() {
        let message = assistant_with(vec![
            ContentBlock::Reasoning {
                text: String::new(),
                signature: Some(format!("{REDACTED_THINKING_PREFIX}EmwK")),
            },
            ContentBlock::Text { text: "answer".into() },
        ]);
        let anthropic = built_with(Dialect::Anthropic, &message).unwrap();
        assert!(matches!(&anthropic[0].content, MessageContent::Blocks(b)
            if matches!(b[0], RequestContent::RedactedThinking { .. }) && b.len() == 2));
        let deepseek = built_with(Dialect::DeepSeek, &message).unwrap();
        assert!(matches!(&deepseek[0].content, MessageContent::Blocks(b)
            if matches!(b[0], RequestContent::Text { .. }) && b.len() == 1));
    }

    /// A message the filters empty is refused before the wire, not sent as
    /// `content: []` and not skipped.
    #[test]
    fn a_message_with_nothing_left_to_send_fails_locally() {
        let only_foreign = assistant_with(vec![ContentBlock::Reasoning {
            text: "thoughts".into(),
            signature: Some("openai-compat-reasoning".into()),
        }]);
        let only_empty_text = assistant_with(vec![ContentBlock::Text { text: String::new() }]);
        for message in [only_foreign, only_empty_text, vec![Message::user("")]] {
            let err = built_with(Dialect::Anthropic, &message).unwrap_err();
            assert!(matches!(&err, LlmError::InvalidRequest(m) if m.contains("message 0")), "{err:?}");
        }
    }

    #[test]
    fn an_empty_text_block_beside_other_content_is_dropped() {
        let blocks = built_blocks(&assistant_with(vec![
            ContentBlock::Text { text: String::new() },
            ContentBlock::ToolUse { id: "t".into(), name: "f".into(), input: serde_json::json!({}), signature: None },
        ]));
        assert_eq!(blocks.len(), 1, "{blocks:?}");
        assert!(matches!(&blocks[0], RequestContent::ToolUse { .. }));
    }

    /// A model that thinks on every request rejects `disabled`; the request
    /// fails before the wire and names the model.
    #[test]
    fn thinking_off_fails_locally_for_an_always_on_model() {
        for model in [
            "claude-fable-5", "claude-mythos-5", "claude-sonnet-5-5", "claude-sonnet-5-6", "claude-sonnet-6",
            "claude-opus-5-5", "claude-opus-5-5-20261101", "claude-opus-6",
        ] {
            let mut o = opts(model);
            o.thinking_style = Some("off".into());
            let err = resolve_thinking(&o, Dialect::Anthropic).unwrap_err();
            assert!(matches!(&err, LlmError::InvalidRequest(m) if m.contains(model)), "{model}: {err:?}");
        }
    }

    /// Claude Opus 5 and Claude Haiku 5.5 take thinking disabled only at
    /// effort high or below. `off` with effort `xhigh` or `max` fails before
    /// the wire and names the model and the effort, as `off` does on a model
    /// that always thinks; other models keep `off` at any effort.
    ///
    /// Falsified by an `off` that quietly drops an explicit `xhigh` or `max`.
    #[test]
    fn thinking_off_at_xhigh_or_max_fails_locally_where_the_model_refuses_it() {
        for model in ["claude-opus-5", "claude-opus-5-20260203", "claude-haiku-5-5", "claude-haiku-6"] {
            for effort in ["xhigh", "max"] {
                let mut o = opts(model);
                o.thinking_style = Some("off".into());
                o.effort = Some(effort.into());
                let err = resolve_thinking(&o, Dialect::Anthropic).unwrap_err();
                assert!(
                    matches!(&err, LlmError::InvalidRequest(m) if m.contains(model) && m.contains(effort)),
                    "{model} at {effort}: {err:?}"
                );
            }
            for effort in [None, Some("high"), Some("low")] {
                let mut o = opts(model);
                o.thinking_style = Some("off".into());
                o.effort = effort.map(str::to_string);
                assert!(matches!(resolve_thinking(&o, Dialect::Anthropic), Ok(Some(Thinking::Disabled))), "{model} at {effort:?}");
            }
        }
        for model in ["claude-opus-4-8", "claude-haiku-4-5", "claude-sonnet-5-4"] {
            let mut o = opts(model);
            o.thinking_style = Some("off".into());
            o.effort = Some("max".into());
            assert!(matches!(resolve_thinking(&o, Dialect::Anthropic), Ok(Some(Thinking::Disabled))), "{model}");
        }
    }

    #[test]
    fn thinking_off_is_sent_to_a_model_that_allows_it() {
        for model in ["claude-haiku-4-5", "claude-haiku-5-5", "claude-sonnet-5-4", "claude-sonnet-4-6", "claude-opus-4-8", "claude-opus-5", "claude-opus-5-4"] {
            let mut o = opts(model);
            o.thinking_style = Some("off".into());
            assert!(matches!(resolve_thinking(&o, Dialect::Anthropic), Ok(Some(Thinking::Disabled))), "{model}");
        }
        let mut o = opts("deepseek-flash");
        o.thinking_style = Some("off".into());
        assert!(matches!(resolve_thinking(&o, Dialect::DeepSeek), Ok(Some(Thinking::Disabled))));
    }

    /// Effort `none` asks for no reasoning, which for DeepSeek means thinking
    /// disabled and no `output_config`.
    #[test]
    fn deepseek_effort_none_disables_thinking() {
        for style in [None, Some("auto"), Some("adaptive")] {
            let mut o = opts("deepseek-flash");
            o.effort = Some("none".into());
            o.thinking_style = style.map(str::to_string);
            let mut req = build_request(&o, &[Message::user("hi")], true);
            apply_thinking(&mut req, &o, Dialect::DeepSeek).unwrap();
            let v = serde_json::to_value(&req).unwrap();
            assert_eq!(v["thinking"], serde_json::json!({"type": "disabled"}), "{style:?}");
            assert!(v.get("output_config").is_none(), "{style:?}: {v}");
        }
    }

    /// A reply that searched, in history.
    fn searched_reply() -> Vec<Message> {
        use crate::llm::{ANTHROPIC_DIALECT, ProviderRaw};
        let raw = |block: serde_json::Value| ProviderRaw { dialect: ANTHROPIC_DIALECT.into(), block };
        vec![
            Message::user("what is rust?"),
            Message {
                role: crate::llm::Role::Assistant,
                content: KaiContent::Blocks(vec![
                    ContentBlock::Text { text: "Searching.".into() },
                    ContentBlock::HostedCall {
                        id: "srvtoolu_1".into(),
                        name: "web_search".into(),
                        input: serde_json::json!({ "query": "rust" }),
                        raw: raw(serde_json::json!({ "type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": { "query": "rust" } })),
                    },
                    ContentBlock::HostedResult {
                        call_id: "srvtoolu_1".into(),
                        name: "web_search".into(),
                        content: "Rust <https://rust-lang.org>".into(),
                        is_error: false,
                        raw: raw(serde_json::json!({ "type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": [{ "type": "web_search_result", "url": "https://rust-lang.org", "encrypted_content": "ENC" }] })),
                    },
                    ContentBlock::CitedText {
                        text: "A language.".into(),
                        citations: raw(serde_json::json!([{ "type": "web_search_result_location", "encrypted_index": "EI" }])),
                    },
                ]),
                turn_scoped: false,
            },
            Message::user("thanks"),
        ]
    }

    /// Anthropic gets its own hosted blocks and citations back verbatim,
    /// and the hosted tool is offered after the client tools.
    ///
    /// Falsified by a hosted block rebuilt or dropped, citations lost, or a
    /// hosted tool missing its type or options.
    #[test]
    fn anthropic_replays_its_hosted_blocks_and_offers_its_hosted_tools() {
        let mut o = opts("claude-haiku-5-5");
        o.tools = vec![tool("ls")];
        o.hosted = vec![crate::llm::stream::HostedToolSpec {
            name: "web_search".into(),
            wire_type: "web_search_20260209".into(),
            max_uses: Some(3),
            allowed_domains: vec!["rust-lang.org".into()],
            blocked_domains: Vec::new(),
        }];
        let req = crate::llm::claude::build::build_request(&o, &searched_reply(), false, Dialect::Anthropic).unwrap();
        let body = serde_json::to_value(&req).unwrap();
        assert_eq!(body["tools"][1], serde_json::json!({
            "type": "web_search_20260209", "name": "web_search", "max_uses": 3, "allowed_domains": ["rust-lang.org"],
        }));
        assert_eq!(body["messages"][1]["content"], serde_json::json!([
            { "type": "text", "text": "Searching." },
            { "type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": { "query": "rust" } },
            { "type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": [{ "type": "web_search_result", "url": "https://rust-lang.org", "encrypted_content": "ENC" }] },
            { "type": "text", "text": "A language.", "citations": [{ "type": "web_search_result_location", "encrypted_index": "EI" }] },
        ]));
    }

    /// DeepSeek's Anthropic dialect did not write those blocks: it reads the
    /// search as an ordinary call answered by a tool result.
    #[test]
    fn deepseek_reads_a_hosted_search_as_an_ordinary_call() {
        let req = crate::llm::claude::build::build_request(&deepseek_opts(), &searched_reply(), false, Dialect::DeepSeek).unwrap();
        let body = serde_json::to_value(&req).unwrap();
        let types: Vec<Vec<&str>> = body["messages"].as_array().unwrap().iter().map(|m| match &m["content"] {
            serde_json::Value::Array(blocks) => blocks.iter().map(|b| b["type"].as_str().unwrap()).collect(),
            _ => vec!["string"],
        }).collect();
        assert_eq!(types, vec![vec!["string"], vec!["text", "tool_use"], vec!["tool_result"], vec!["string"], vec!["string"]]);
    }

    fn deepseek_opts() -> BuildOpts {
        opts("deepseek-flash")
    }

    #[test]
    fn deepseek_default_sends_no_thinking_field() {
        let mut req = build_request(&deepseek_opts(), &[Message::user("hi")], true);
        apply_thinking(&mut req, &deepseek_opts(), Dialect::DeepSeek).unwrap();
        let v = serde_json::to_value(&req).unwrap();
        assert!(v.get("thinking").is_none(), "{v}");
        assert!(v.get("output_config").is_none(), "{v}");
    }

    #[test]
    fn deepseek_effort_sends_enabled_thinking_and_output_config() {
        let mut o = deepseek_opts();
        o.effort = Some("high".into());
        let mut req = build_request(&o, &[Message::user("hi")], true);
        apply_thinking(&mut req, &o, Dialect::DeepSeek).unwrap();
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["thinking"], serde_json::json!({"type": "enabled"}));
        assert_eq!(v["output_config"], serde_json::json!({"effort": "high"}));
    }

    #[test]
    fn deepseek_off_sends_disabled_thinking() {
        let mut o = deepseek_opts();
        o.thinking_style = Some("off".into());
        let mut req = build_request(&o, &[Message::user("hi")], true);
        apply_thinking(&mut req, &o, Dialect::DeepSeek).unwrap();
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["thinking"], serde_json::json!({"type": "disabled"}));
    }

    /// DeepSeek ignores `budget_tokens`, so asking for the budget tier is a
    /// loud error, not a request that silently thinks without a budget.
    #[test]
    fn deepseek_budget_style_is_refused() {
        let mut o = deepseek_opts();
        o.thinking_style = Some("budget".into());
        o.thinking_budget = Some(2000);
        let err = resolve_thinking(&o, Dialect::DeepSeek).unwrap_err();
        assert!(err.to_string().contains("budget_tokens"), "{err}");
    }

    /// The DeepSeek endpoint takes sampling parameters beside thinking; the
    /// Anthropic one 400s on them.
    #[test]
    fn deepseek_keeps_sampling_parameters_beside_thinking() {
        let mut o = deepseek_opts();
        o.effort = Some("max".into());
        o.temperature = Some(0.5);
        o.top_p = Some(0.95);
        let mut req = build_request(&o, &[Message::user("hi")], true);
        apply_thinking(&mut req, &o, Dialect::DeepSeek).unwrap();
        assert_eq!(req.temperature, Some(0.5));
        assert_eq!(req.top_p, Some(0.95));
    }

    #[test]
    fn anthropic_off_sends_disabled_and_keeps_sampling() {
        let mut o = opts("claude-haiku-5-5");
        o.thinking_style = Some("off".into());
        o.temperature = Some(0.5);
        let mut req = build_request(&o, &[Message::user("hi")], true);
        apply_thinking(&mut req, &o, Dialect::Anthropic).unwrap();
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["thinking"], serde_json::json!({"type": "disabled"}));
        assert_eq!(v["temperature"], 0.5);
    }
}
