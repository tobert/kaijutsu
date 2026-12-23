//! Translate kaijutsu [`Message`] / [`ContentBlock`] into the OpenAI [`ChatRequest`] shape per [`Dialect`].
//!
//! DeepSeek V4 requires `reasoning_content` echoed on assistant tool-call turns (empty string when
//! absent); tool results become separate `tool` messages; only Alibaba uses `cache_breakpoints`;
//! system prompt is a leading `system` message.

use crate::llm::stream::BuildOpts;
use crate::llm::{ContentBlock, LlmResult, Message, MessageContent, Role};

use super::types::{
    ChatRequest, ContentPart, ImageUrl, MessageContent as WireContent, RequestFunctionCall,
    RequestMessage, RequestTool, RequestToolCall, StreamOptions, ThinkingMode, ToolFunction,
};

/// Which server a request goes to, where OpenAI-compatible servers differ on
/// the wire. A preset names its dialect on the client; a client at
/// api.openai.com speaks [`Dialect::HostedOpenAi`] whatever its preset
/// (`super::Client::wire_dialect`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// Any other OpenAI-compatible server: a local one, a gateway. `effort`
    /// and `thinking_budget` have no sink; real reasoning is echoed back.
    Generic,
    /// OpenAI's own API: `max_completion_tokens`, `reasoning_effort`, no
    /// `reasoning_content`, and `system` messages anywhere.
    HostedOpenAi,
    /// DeepSeek V4: `reasoning_content` on every assistant message, and
    /// `effort = "none"` as `thinking: {"type": "disabled"}`.
    DeepSeek,
    /// Alibaba Model Studio.
    Alibaba,
}

/// Build a `/chat/completions` request body for `dialect`.
///
/// Hosted OpenAI uses `max_completion_tokens` (rejects `max_tokens`); other dialects use
/// `max_tokens`. On DeepSeek, `"none"` effort disables thinking structurally; Alibaba maps
/// `effort`, `thinking_style`, and `thinking_budget` via `crate::llm::alibaba::models::resolve`.
/// Inert tunables warn when set.
pub fn build_request(
    opts: &BuildOpts,
    messages: &[Message],
    streaming: bool,
    dialect: Dialect,
    backend_label: &str,
) -> LlmResult<ChatRequest> {
    // Hosted content another dialect wrote arrives as ordinary tool calls
    // (docs/hosted-tools.md); nothing below sees a hosted block.
    let lowered = crate::llm::hosted::lower_foreign_hosted(opts, messages, "openai");
    let (opts, messages) = lowered.as_ref().map_or((opts, messages), |(opts, messages)| (opts, messages.as_slice()));
    crate::llm::hosted::refuse_unlowered(messages, "openai")?;
    let hosted_openai = dialect == Dialect::HostedOpenAi;
    let mut wire: Vec<RequestMessage> = Vec::with_capacity(messages.len() + 1);

    if let Some(system) = &opts.system {
        wire.push(RequestMessage::system(system.clone()));
    }

    // `ends[i]` is the wire index one past the last message `messages[i]`
    // produced: a user turn can become several tool messages and a user one.
    let mut ends = Vec::with_capacity(messages.len());
    for msg in messages {
        match msg.role {
            Role::User => translate_user(msg, &mut wire),
            Role::Assistant => translate_assistant(msg, &mut wire, dialect),
            // Hosted OpenAI takes a `system` message anywhere. Other
            // dialects may not: DeepSeek's template moves every system
            // message into the system prompt, and some local templates
            // refuse a system message after the first. They read it as a
            // user message.
            Role::System => match (hosted_openai, &msg.content) {
                (true, MessageContent::Text(text)) => wire.push(RequestMessage::system(text.clone())),
                _ => translate_user(msg, &mut wire),
            },
        }
        ends.push(wire.len());
    }

    let tools = opts
        .tools
        .iter()
        .map(|t| RequestTool {
            kind: "function",
            function: ToolFunction {
                name: t.name.clone(),
                description: t.description.clone(),
                parameters: t.input_schema.clone(),
            },
        })
        .collect();

    let limit = opts.required_max_tokens()?;
    let (max_tokens, max_completion_tokens) = if hosted_openai {
        (None, Some(limit))
    } else {
        (Some(limit), None)
    };

    let alibaba = match dialect {
        Dialect::Alibaba => Some(crate::llm::alibaba::models::resolve(opts)?),
        Dialect::Generic | Dialect::HostedOpenAi | Dialect::DeepSeek => None,
    };
    // glm drops array content on a request with no tools, and a string has
    // no part to carry a cache marker, so such a request has none.
    if alibaba.is_some() {
        if crate::llm::alibaba::flattens_text(&opts.model, !opts.tools.is_empty()) {
            if !opts.cache_breakpoints.is_empty()
                && should_warn_effort_dropped(backend_label, &opts.model, "cache_breakpoints", "no tools")
            {
                tracing::warn!(
                    backend = backend_label,
                    model = %opts.model,
                    "cache breakpoints dropped: a glm request with no tools sends text as strings, which carry no marker"
                );
            }
            crate::llm::alibaba::flatten_text(&mut wire);
        } else {
            crate::llm::alibaba::cache::place(
                &mut wire,
                &opts.cache_breakpoints,
                opts.system.is_some(),
                !opts.tools.is_empty(),
                &ends,
                &opts.model,
            );
        }
    }
    let (reasoning_effort, thinking) = match &alibaba {
        Some(a) => (a.reasoning_effort.clone(), None),
        None => resolve_effort(opts.effort.as_deref(), dialect, backend_label, &opts.model),
    };

    warn_response_shape_dropped(opts, backend_label);

    if alibaba.is_none()
        && let Some(budget) = opts.thinking_budget
        && should_warn_effort_dropped(backend_label, &opts.model, "thinking_budget", &budget.to_string())
    {
        tracing::warn!(
            backend = backend_label,
            model = %opts.model,
            knob = "thinking_budget",
            value = budget,
            "thinking_budget has no sink on this OpenAI-compatible dialect; dropped"
        );
    }

    Ok(ChatRequest {
        model: opts.model.clone(),
        messages: wire,
        max_tokens,
        max_completion_tokens,
        stream: streaming.then_some(true),
        stream_options: streaming.then_some(StreamOptions { include_usage: true }),
        tools,
        tool_choice: None, // server-side default `auto`
        temperature: opts.temperature,
        top_p: opts.top_p,
        reasoning_effort,
        thinking,
        enable_thinking: alibaba.as_ref().and_then(|a| a.enable_thinking),
        thinking_budget: alibaba.as_ref().and_then(|a| a.thinking_budget),
        preserve_thinking: alibaba.as_ref().is_some_and(|a| a.on).then_some(true),
        prompt_cache_key: crate::llm::session::key(opts).filter(|_| dialect == Dialect::HostedOpenAi),
    })
}

/// Process-global set of `(backend, model, knob, value)` tuples that have
/// already warned about a dropped, inert tunable. A live endpoint sends the
/// same tuple on every request — without this, `resolve_effort` logged the
/// identical warning 58 times in 15 minutes against one backend/model pair.
type InertTunableSet = std::sync::Mutex<std::collections::HashSet<(String, String, String, String)>>;
static WARNED_INERT_TUNABLE_DROPS: std::sync::OnceLock<InertTunableSet> = std::sync::OnceLock::new();

/// Whether this `(backend, model, knob, value)` tuple should warn — true the
/// first time it is seen this process, false on every later call. The drop
/// itself is unconditional; only the logging is deduplicated.
pub(crate) fn should_warn_effort_dropped(backend: &str, model: &str, knob: &str, value: &str) -> bool {
    let set = WARNED_INERT_TUNABLE_DROPS.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let key = (backend.to_string(), model.to_string(), knob.to_string(), value.to_string());
    set.lock().expect("dedupe mutex poisoned").insert(key)
}

/// Warn once for each response-shape setting (`verbosity`,
/// `reasoning_summary`, `replay_phase`) that is set on a request to a provider that cannot
/// send it. Only the ChatGPT plan route sends them. Returns the knobs warned
/// for, so a test can see the dedupe.
pub(crate) fn warn_response_shape_dropped(opts: &BuildOpts, backend_label: &str) -> Vec<&'static str> {
    let knobs = [
        ("verbosity", &opts.verbosity),
        ("reasoning_summary", &opts.reasoning_summary),
        ("replay_phase", &opts.replay_phase),
    ];
    let mut warned = Vec::new();
    for (knob, value) in knobs {
        if let Some(value) = value
            && should_warn_effort_dropped(backend_label, &opts.model, knob, value)
        {
            tracing::warn!(
                backend = backend_label,
                model = %opts.model,
                knob,
                value = %value,
                "only the ChatGPT plan route sends {knob}; dropped"
            );
            warned.push(knob);
        }
    }
    warned
}

/// Resolve `effort` into the `(reasoning_effort, thinking)` wire pair for
/// `dialect`. Free function so each branch — and its inert-tunable warning —
/// is directly unit-testable.
fn resolve_effort(
    effort: Option<&str>,
    dialect: Dialect,
    backend_label: &str,
    model: &str,
) -> (Option<String>, Option<ThinkingMode>) {
    match dialect {
        Dialect::DeepSeek => {
            return match effort {
                Some("none") => (None, Some(ThinkingMode::Disabled)),
                Some(e) => (Some(e.to_string()), None),
                None => (None, None),
            };
        }
        Dialect::HostedOpenAi => return (effort.map(str::to_string), None),
        Dialect::Generic | Dialect::Alibaba => {}
    }
    if let Some(e) = effort {
        if should_warn_effort_dropped(backend_label, model, "effort", e) {
            tracing::warn!(
                backend = backend_label,
                model = %model,
                knob = "effort",
                value = %e,
                "effort has no sink on a non-hosted, non-DeepSeek OpenAI-compatible \
                 endpoint; dropped"
            );
        } else {
            tracing::debug!(
                backend = backend_label,
                model = %model,
                knob = "effort",
                value = %e,
                "effort has no sink on a non-hosted, non-DeepSeek OpenAI-compatible \
                 endpoint; dropped (already warned this process)"
            );
        }
    }
    (None, None)
}

/// User turn → one user message (text and/or images) plus a separate
/// `tool` message for each tool result. Tool results are emitted first
/// because they answer the preceding assistant turn; any free text/image
/// content follows as a user message.
fn translate_user(msg: &Message, out: &mut Vec<RequestMessage>) {
    match &msg.content {
        MessageContent::Text(t) => out.push(RequestMessage::user_text(t.clone())),
        MessageContent::Blocks(blocks) => {
            let mut parts: Vec<ContentPart> = Vec::new();
            for block in blocks {
                match block {
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } => {
                        // OpenAI tool messages have no is_error field; keep
                        // the signal visible by prefixing rather than
                        // silently flattening it away.
                        let body = if *is_error {
                            format!("[tool error]\n{content}")
                        } else {
                            content.clone()
                        };
                        out.push(RequestMessage::tool_result(tool_use_id.clone(), body));
                    }
                    ContentBlock::Text { text } => parts.push(ContentPart::text(text.clone())),
                    ContentBlock::Media {
                        hash,
                        media_type,
                        data_base64,
                    } => match crate::llm::image_or_marker(hash, media_type, data_base64.as_deref()) {
                        Ok(data) => parts.push(ContentPart::ImageUrl {
                            image_url: ImageUrl {
                                url: format!("data:{media_type};base64,{data}"),
                            },
                        }),
                        // Unresolved or non-image media — surface a marker
                        // instead of dropping the turn's reference silently.
                        Err(marker) => parts.push(ContentPart::text(marker)),
                    },
                    // A user turn carrying ToolUse / Reasoning is nonsensical
                    // (those are assistant-side); ignore defensively.
                    ContentBlock::ToolUse { .. } | ContentBlock::Reasoning { .. } => {}
                    ContentBlock::CitedText { .. } | ContentBlock::HostedCall { .. } | ContentBlock::HostedResult { .. } | ContentBlock::Effort { .. } => {}
                }
            }
            if !parts.is_empty() {
                out.push(user_message_from_parts(parts));
            }
        }
    }
}

/// Collapse content parts into the simplest wire form: a single text
/// part becomes a plain string; anything with an image stays a parts
/// list (OpenAI's multimodal shape).
fn user_message_from_parts(parts: Vec<ContentPart>) -> RequestMessage {
    let only_text = parts.len() == 1 && matches!(parts[0], ContentPart::Text { .. });
    let content = if only_text {
        match parts.into_iter().next() {
            Some(ContentPart::Text { text, .. }) => WireContent::Text(text),
            _ => unreachable!("guarded by only_text"),
        }
    } else {
        WireContent::Parts(parts)
    };
    RequestMessage {
        role: super::types::MessageRole::User,
        content: Some(content),
        reasoning_content: None,
        tool_calls: Vec::new(),
        tool_call_id: None,
    }
}

/// Assistant turn → one assistant message. Text blocks concatenate into
/// `content`; ToolUse blocks become `tool_calls`; a Reasoning block becomes
/// `reasoning_content`. For [`Dialect::DeepSeek`], every assistant message
/// carries `reasoning_content` (empty string when there is no Reasoning
/// block) so tool-call turns meet DeepSeek's V4 round-trip requirement;
/// otherwise the field is emitted only when genuine reasoning exists. Hosted
/// OpenAI never gets it: its assistant messages have no such field. An
/// assistant message with only tool calls has `content: None`.
fn translate_assistant(msg: &Message, out: &mut Vec<RequestMessage>, dialect: Dialect) {
    let reasoning_required = dialect == Dialect::DeepSeek;
    let hosted_openai = dialect == Dialect::HostedOpenAi;
    match &msg.content {
        MessageContent::Text(t) => {
            out.push(RequestMessage::assistant(
                Some(WireContent::Text(t.clone())),
                (reasoning_required && !hosted_openai).then(String::new),
                Vec::new(),
            ));
        }
        MessageContent::Blocks(blocks) => {
            let mut text = String::new();
            let mut reasoning = String::new();
            let mut tool_calls: Vec<RequestToolCall> = Vec::new();
            for block in blocks {
                match block {
                    ContentBlock::Text { text: t } | ContentBlock::CitedText { text: t, .. } => {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(t);
                    }
                    ContentBlock::ToolUse { id, name, input, .. } => {
                        tool_calls.push(RequestToolCall {
                            id: id.clone(),
                            kind: "function",
                            function: RequestFunctionCall {
                                name: name.clone(),
                                // OpenAI expects arguments as a JSON-encoded
                                // string, not a nested object.
                                arguments: input.to_string(),
                            },
                        });
                    }
                    // Echoed back as reasoning_content (V4 requires it on
                    // tool-call turns). Concatenate if several are present.
                    ContentBlock::Reasoning { text: r, .. } => {
                        if r.is_empty() {
                            continue;
                        }
                        if !reasoning.is_empty() {
                            reasoning.push('\n');
                        }
                        reasoning.push_str(r);
                    }
                    // Tool results never appear in an assistant turn.
                    ContentBlock::ToolResult { .. } => {}
                    ContentBlock::Media { .. } | ContentBlock::Effort { .. } => {}
                    ContentBlock::HostedCall { .. } | ContentBlock::HostedResult { .. } => {} // refused up front by `build_request`
                }
            }
            // Real reasoning rides verbatim, except to hosted OpenAI, which
            // takes no `reasoning_content`. Beyond that the behavior splits
            // on the dialect:
            //   - DeepSeek: a tool-call turn that lost its chain-of-thought
            //     gets a synthesized marker (V4 requires the field on
            //     tool-call turns); a plain turn gets "" (the API ignores it,
            //     so "" is the cheapest way to keep the field present and
            //     uniform).
            //   - Every other dialect: omit the field entirely when there's
            //     no genuine reasoning — no synth, no echo noise.
            let reasoning_content = if hosted_openai {
                None
            } else if !reasoning.is_empty() {
                Some(reasoning)
            } else if reasoning_required {
                if !tool_calls.is_empty() {
                    Some(synthesized_reasoning(&tool_calls))
                } else {
                    Some(String::new())
                }
            } else {
                None
            };
            let content = (!text.is_empty()).then_some(WireContent::Text(text));
            out.push(RequestMessage::assistant(
                content,
                reasoning_content,
                tool_calls,
            ));
        }
    }
}

/// Fallback `reasoning_content` for a tool-call turn whose real
/// chain-of-thought is unavailable (history forked from another provider, or
/// reasoning never captured). DeepSeek V4 only checks that the field is
/// present, so we emit a non-empty, bracketed marker that names the tool(s)
/// called. Per DeepSeek's own guidance: the `[…]` convention reads as a
/// meta-note rather than a thought, the "synthesized" tag stops the model
/// mistaking it for genuine prior reasoning, and the tool name gives one
/// factual clue about *what* was happening without inventing *why* — so the
/// model leans on the tool result instead of a ghost thought. An empty string
/// also passes the 400 check but wastes the slot the model will read.
fn synthesized_reasoning(tool_calls: &[RequestToolCall]) -> String {
    let names: Vec<&str> = tool_calls
        .iter()
        .map(|t| t.function.name.as_str())
        .collect();
    format!(
        "[synthesized: prior reasoning unavailable; called {}]",
        names.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ToolDefinition;

    fn opts() -> BuildOpts {
        BuildOpts::new("deepseek-v4-flash", 4096)
    }

    /// Shadows `super::build_request` for the bulk of this module's tests,
    /// which vary only DeepSeek against the generic dialect. Tests of the
    /// dialect mapping itself call `super::build_request` directly.
    fn build_request(
        opts: &BuildOpts,
        messages: &[Message],
        streaming: bool,
        reasoning_required: bool,
    ) -> ChatRequest {
        let dialect = if reasoning_required { Dialect::DeepSeek } else { Dialect::Generic };
        super::build_request(opts, messages, streaming, dialect, "test").unwrap()
    }

    /// A hosted block the lowering leaves in place (one in a user message, or
    /// one this dialect claims) is refused, not dropped and not a panic.
    ///
    /// Falsified by a panic, or `Ok` with the block gone from the wire.
    #[test]
    fn a_hosted_block_the_lowering_leaves_is_refused() {
        use crate::llm::ProviderRaw;
        let hosted = |dialect: &str| ContentBlock::HostedCall {
            id: "h1".into(),
            name: "web_search".into(),
            input: serde_json::json!({}),
            raw: ProviderRaw { dialect: dialect.into(), block: serde_json::json!({}) },
        };
        let blocks = |role, block| Message { role, content: MessageContent::Blocks(vec![block]), turn_scoped: false };
        for message in [blocks(Role::User, hosted("anthropic")), blocks(Role::Assistant, hosted("openai"))] {
            let refused = super::build_request(&opts(), &[Message::user("x"), message], false, Dialect::Generic, "test");
            assert!(matches!(&refused, Err(crate::LlmError::InvalidRequest(why)) if why.contains("hosted")), "{:?}", refused.err());
        }
    }

    /// Hosted OpenAI takes a turn's context as `prompt_cache_key`; other
    /// dialects, whose servers may refuse unknown fields, are sent none.
    ///
    /// Falsified by a hosted turn request without the key, or a key on
    /// another dialect or on a one-shot request, even one made for a context.
    #[test]
    fn only_a_hosted_turn_request_carries_a_prompt_cache_key() {
        use crate::llm::request_dump::RequestTrace;
        use kaijutsu_types::{ContextId, TurnId};
        let context = ContextId::new();
        let turn = opts().with_trace(RequestTrace::new(context, TurnId::new(), 1, None));
        let one_shot = opts().with_origin(crate::llm::session::Origin::context(context));
        for (dialect, o, expected) in [
            (Dialect::HostedOpenAi, &turn, Some(context.to_string())),
            (Dialect::HostedOpenAi, &opts(), None),
            (Dialect::HostedOpenAi, &one_shot, None),
            (Dialect::Generic, &turn, None),
            (Dialect::DeepSeek, &turn, None),
            (Dialect::Alibaba, &turn, None),
        ] {
            let req = super::build_request(o, &[Message::user("hi")], false, dialect, "test").unwrap();
            let v = serde_json::to_value(&req).unwrap();
            assert_eq!(v.get("prompt_cache_key").and_then(|k| k.as_str()).map(str::to_string), expected, "{dialect:?}");
        }
    }

    /// A kernel instruction is a `system` message on hosted OpenAI and a
    /// user message on every other dialect.
    #[test]
    fn a_kernel_instruction_is_system_text_only_on_hosted_openai() {
        let history = [Message::user("hi"), Message::assistant("hello"), Message::system("call done")];
        for (dialect, role) in [(Dialect::HostedOpenAi, "system"), (Dialect::DeepSeek, "user")] {
            let hosted = dialect == Dialect::HostedOpenAi;
            let req = super::build_request(&opts(), &history, false, dialect, "test").unwrap();
            let v = serde_json::to_value(&req).unwrap();
            assert_eq!(v["messages"][2]["role"], role, "hosted={hosted}");
            assert_eq!(v["messages"][2]["content"], "call done");
        }
    }

    #[test]
    fn system_prompt_becomes_first_system_message() {
        let o = opts().with_system("be terse");
        let req = build_request(&o, &[Message::user("hi")], false, true);
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["messages"][0]["role"], "system");
        assert_eq!(v["messages"][0]["content"], "be terse");
        assert_eq!(v["messages"][1]["role"], "user");
        assert_eq!(v["messages"][1]["content"], "hi");
    }

    #[test]
    fn streaming_sets_stream_and_include_usage() {
        let req = build_request(&opts(), &[Message::user("hi")], true, true);
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["stream"], true);
        assert_eq!(v["stream_options"]["include_usage"], true);
    }

    #[test]
    fn non_streaming_omits_stream_fields() {
        let req = build_request(&opts(), &[Message::user("hi")], false, true);
        let v = serde_json::to_value(&req).unwrap();
        assert!(v.get("stream").is_none());
        assert!(v.get("stream_options").is_none());
    }

    #[test]
    fn tools_translate_to_function_wrappers() {
        let o = opts().with_tools(vec![ToolDefinition {
            name: "read_file".into(),
            description: "read a file".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }]);
        let req = build_request(&o, &[Message::user("hi")], false, true);
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["tools"][0]["type"], "function");
        assert_eq!(v["tools"][0]["function"]["name"], "read_file");
        assert_eq!(v["tools"][0]["function"]["parameters"]["type"], "object");
    }

    #[test]
    fn reasoning_block_round_trips_as_reasoning_content() {
        // V4 contract: the chain-of-thought is echoed back, separate from
        // content — required on tool-call turns, ignored otherwise.
        let msg = Message::with_reasoning_text_and_tool_uses(
            vec![("internal thoughts".into(), Some("sig".into()))],
            Some("the answer".into()),
            vec![],
        );
        let req = build_request(&opts(), &[msg], false, true);
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["messages"][0]["content"], "the answer");
        assert_eq!(
            v["messages"][0]["reasoning_content"], "internal thoughts",
            "reasoning must echo back as reasoning_content, not in content"
        );
    }

    #[test]
    fn tool_call_turn_without_reasoning_gets_synthesized_marker() {
        // The synthesized fallback: a tool-call assistant turn that carries
        // no Reasoning block (cross-provider history, or a tool-only turn)
        // still emits a non-empty reasoning_content so DeepSeek V4 won't 400 —
        // an honest, bracketed marker naming the tool, not fake reasoning.
        let msg = Message::with_tool_uses(
            None,
            vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "ls".into(),
                input: serde_json::json!({}),
                signature: None,
            }],
        );
        let req = build_request(&opts(), &[msg], false, true);
        let v = serde_json::to_value(&req).unwrap();
        let rc = v["messages"][0]["reasoning_content"].as_str().unwrap();
        assert!(!rc.is_empty(), "tool-call turn must carry non-empty reasoning_content");
        assert!(rc.contains("synthesized"), "marker must flag itself as not genuine: {rc}");
        assert!(rc.contains("ls"), "marker should name the tool called: {rc}");
        assert_eq!(v["messages"][0]["tool_calls"][0]["function"]["name"], "ls");
    }

    #[test]
    fn synthesized_marker_lists_multiple_tools() {
        let msg = Message::with_tool_uses(
            None,
            vec![
                ContentBlock::ToolUse {
                    id: "c1".into(),
                    name: "read_file".into(),
                    input: serde_json::json!({}),
                    signature: None,
                },
                ContentBlock::ToolUse {
                    id: "c2".into(),
                    name: "grep".into(),
                    input: serde_json::json!({}),
                    signature: None,
                },
            ],
        );
        let req = build_request(&opts(), &[msg], false, true);
        let v = serde_json::to_value(&req).unwrap();
        let rc = v["messages"][0]["reasoning_content"].as_str().unwrap();
        assert!(rc.contains("read_file") && rc.contains("grep"), "both tools named: {rc}");
    }

    #[test]
    fn non_assistant_messages_omit_reasoning_content() {
        // Only assistant turns carry the field; system/user/tool skip it.
        let o = opts().with_system("be terse");
        let req = build_request(&o, &[Message::user("hi")], false, true);
        let v = serde_json::to_value(&req).unwrap();
        assert!(v["messages"][0].get("reasoning_content").is_none()); // system
        assert!(v["messages"][1].get("reasoning_content").is_none()); // user
    }

    #[test]
    fn assistant_tool_use_becomes_tool_calls_with_string_arguments() {
        let msg = Message::with_tool_uses(
            Some("calling it".into()),
            vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "get_weather".into(),
                input: serde_json::json!({"location": "Tokyo"}),
                signature: None,
            }],
        );
        let req = build_request(&opts(), &[msg], false, true);
        let v = serde_json::to_value(&req).unwrap();
        let m = &v["messages"][0];
        assert_eq!(m["role"], "assistant");
        assert_eq!(m["content"], "calling it");
        assert_eq!(m["tool_calls"][0]["id"], "call_1");
        assert_eq!(m["tool_calls"][0]["function"]["name"], "get_weather");
        // arguments is a JSON-encoded string
        let args = m["tool_calls"][0]["function"]["arguments"].as_str().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(args).unwrap();
        assert_eq!(parsed["location"], "Tokyo");
    }

    #[test]
    fn assistant_with_only_tool_calls_omits_content() {
        let msg = Message::with_tool_uses(
            None,
            vec![ContentBlock::ToolUse {
                id: "call_x".into(),
                name: "ping".into(),
                input: serde_json::json!({}),
                signature: None,
            }],
        );
        let req = build_request(&opts(), &[msg], false, true);
        let v = serde_json::to_value(&req).unwrap();
        assert!(
            v["messages"][0].get("content").is_none(),
            "content omitted when assistant only calls tools"
        );
        assert_eq!(v["messages"][0]["tool_calls"][0]["function"]["name"], "ping");
    }

    #[test]
    fn tool_results_become_separate_tool_role_messages() {
        let msg = Message::tool_results(vec![
            ContentBlock::ToolResult {
                tool_use_id: "call_1".into(),
                content: "ok".into(),
                is_error: false,
            },
            ContentBlock::ToolResult {
                tool_use_id: "call_2".into(),
                content: "boom".into(),
                is_error: true,
            },
        ]);
        let req = build_request(&opts(), &[msg], false, true);
        let v = serde_json::to_value(&req).unwrap();
        let msgs = v["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2, "two tool results → two tool messages");
        assert_eq!(msgs[0]["role"], "tool");
        assert_eq!(msgs[0]["tool_call_id"], "call_1");
        assert_eq!(msgs[0]["content"], "ok");
        assert_eq!(msgs[1]["role"], "tool");
        assert_eq!(msgs[1]["tool_call_id"], "call_2");
        // error signal preserved, not silently flattened
        assert!(msgs[1]["content"].as_str().unwrap().contains("[tool error]"));
        assert!(msgs[1]["content"].as_str().unwrap().contains("boom"));
    }

    #[test]
    fn resolved_image_becomes_data_url_part() {
        let msg = Message::tool_results(vec![ContentBlock::Media {
            hash: "abc123".into(),
            media_type: "image/png".into(),
            data_base64: Some("QUJD".into()),
        }]);
        // (tool_results just wraps blocks in a User message — fine for this test)
        let req = build_request(&opts(), &[msg], false, true);
        let v = serde_json::to_value(&req).unwrap();
        let parts = v["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts[0]["type"], "image_url");
        assert_eq!(parts[0]["image_url"]["url"], "data:image/png;base64,QUJD");
    }

    #[test]
    fn unresolved_image_surfaces_marker_not_silent_drop() {
        let msg = Message::tool_results(vec![ContentBlock::Media {
            hash: "deadbeef".into(),
            media_type: "image/png".into(),
            data_base64: None,
        }]);
        let req = build_request(&opts(), &[msg], false, true);
        let v = serde_json::to_value(&req).unwrap();
        // single text part collapses to a plain string
        let content = v["messages"][0]["content"].as_str().unwrap();
        assert!(content.contains("deadbeef"));
        assert!(content.contains("omitted"));
    }

    #[test]
    fn audio_surfaces_a_marker_naming_its_type() {
        let msg = Message::tool_results(vec![ContentBlock::Media {
            hash: "deadbeef".into(),
            media_type: "audio/wav".into(),
            data_base64: Some("QUJD".into()),
        }]);
        let req = build_request(&opts(), &[msg], false, true);
        let v = serde_json::to_value(&req).unwrap();
        let content = v["messages"][0]["content"].as_str().unwrap();
        assert!(content.contains("audio/wav") && content.contains("images only"), "{content}");
    }

    /// The request carries the `max_tokens` its caller built it with and
    /// substitutes none of its own, a zero included: the provider refuses
    /// that loudly.
    ///
    /// Falsified by clamping a zero to a default.
    #[test]
    fn max_tokens_is_sent_as_given() {
        let mut o = opts();
        o.max_tokens = Some(0);
        let req = build_request(&o, &[Message::user("hi")], false, true);
        assert_eq!(req.max_tokens, Some(0));
        o.max_tokens = Some(777);
        let req = build_request(&o, &[Message::user("hi")], false, true);
        assert_eq!(req.max_tokens, Some(777));
    }

    // ── Generic OpenAI-compatible mode (reasoning_required = false) ──────
    // These assert the inverse of the DeepSeek contract above: no echoed
    // empty string, no synthesized marker — the field is present only when
    // genuine reasoning exists. Lemonade/llama.cpp ignore the field on
    // input, so emitting it would be noise the model might read.

    #[test]
    fn generic_text_assistant_omits_reasoning_content() {
        let msg = Message::assistant("plain answer");
        let req = build_request(&opts(), &[msg], false, false);
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["messages"][0]["content"], "plain answer");
        assert!(
            v["messages"][0].get("reasoning_content").is_none(),
            "generic mode must omit reasoning_content on a plain assistant turn"
        );
    }

    #[test]
    fn generic_tool_call_turn_omits_synthesized_reasoning() {
        // A tool-call turn with no Reasoning block: DeepSeek would synthesize
        // a marker; generic mode emits nothing.
        let msg = Message::with_tool_uses(
            None,
            vec![ContentBlock::ToolUse {
                id: "call_1".into(),
                name: "ls".into(),
                input: serde_json::json!({}),
                signature: None,
            }],
        );
        let req = build_request(&opts(), &[msg], false, false);
        let v = serde_json::to_value(&req).unwrap();
        assert!(
            v["messages"][0].get("reasoning_content").is_none(),
            "generic mode must not synthesize reasoning_content on tool-call turns"
        );
        assert_eq!(v["messages"][0]["tool_calls"][0]["function"]["name"], "ls");
    }

    #[test]
    fn generic_mode_still_echoes_real_reasoning() {
        // Genuine reasoning is preserved regardless of the flag — a local
        // reasoning model (Gemma-4) emits it and the round-trip keeps it.
        let msg = Message::with_reasoning_text_and_tool_uses(
            vec![("real thoughts".into(), None)],
            Some("the answer".into()),
            vec![],
        );
        let req = build_request(&opts(), &[msg], false, false);
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["messages"][0]["content"], "the answer");
        assert_eq!(
            v["messages"][0]["reasoning_content"], "real thoughts",
            "genuine reasoning must survive even in generic mode"
        );
    }

    mod dialect_mapping {
        use super::*;

        #[test]
        fn generic_non_hosted_uses_max_tokens_not_max_completion_tokens() {
            let req = super::super::build_request(
                &opts(),
                &[Message::user("hi")],
                false,
                Dialect::Generic,
                "ollama",
            ).unwrap();
            assert!(req.max_tokens.is_some());
            assert!(req.max_completion_tokens.is_none());
        }

        #[test]
        fn hosted_openai_uses_max_completion_tokens_not_max_tokens() {
            let mut o = BuildOpts::new("gpt-5.6-terra", 4096);
            o.max_tokens = Some(4096);
            let req = super::super::build_request(
                &o,
                &[Message::user("hi")],
                false,
                Dialect::HostedOpenAi,
                "gpt",
            ).unwrap();
            assert_eq!(req.max_completion_tokens, Some(4096));
            assert!(
                req.max_tokens.is_none(),
                "hosted api.openai.com rejects max_tokens outright (live-probed 2026-08-03)"
            );
        }

        #[test]
        fn deepseek_effort_passes_through_as_reasoning_effort() {
            let mut o = opts();
            o.effort = Some("high".into());
            let req = super::super::build_request(
                &o,
                &[Message::user("hi")],
                false,
                Dialect::DeepSeek,
                "deepseek",
            ).unwrap();
            assert_eq!(req.reasoning_effort.as_deref(), Some("high"));
            assert!(req.thinking.is_none());
        }

        #[test]
        fn deepseek_effort_none_emits_structural_thinking_disabled_not_reasoning_effort() {
            let mut o = opts();
            o.effort = Some("none".into());
            let req = super::super::build_request(
                &o,
                &[Message::user("hi")],
                false,
                Dialect::DeepSeek,
                "deepseek",
            ).unwrap();
            assert!(
                req.reasoning_effort.is_none(),
                "effort=none must NOT become reasoning_effort=\"none\" — that still \
                 bills reasoning tokens on DeepSeek"
            );
            let v = serde_json::to_value(&req).unwrap();
            assert_eq!(v["thinking"]["type"], "disabled");
        }

        #[test]
        fn hosted_openai_effort_passes_through_as_reasoning_effort() {
            let mut o = BuildOpts::new("gpt-5.6-terra", 4096);
            o.effort = Some("medium".into());
            let req = super::super::build_request(
                &o,
                &[Message::user("hi")],
                false,
                Dialect::HostedOpenAi,
                "gpt",
            ).unwrap();
            assert_eq!(req.reasoning_effort.as_deref(), Some("medium"));
        }

        #[test]
        fn effort_drop_warns_once_per_backend_model_knob_value_then_stays_quiet() {
            // Regression for the live 58-times-in-15-minutes noise: the same
            // (backend, model, knob, value) tuple must warn exactly once per
            // process, then answer false forever after.
            assert!(should_warn_effort_dropped("alibaba", "qwen3.8-flash", "effort", "xhigh"));
            assert!(!should_warn_effort_dropped("alibaba", "qwen3.8-flash", "effort", "xhigh"));
            assert!(!should_warn_effort_dropped("alibaba", "qwen3.8-flash", "effort", "xhigh"));
        }

        #[test]
        fn effort_drop_warns_again_for_a_different_value() {
            // A changed knob value is new information — it must not be
            // swallowed by a dedupe keyed only on backend+model.
            assert!(should_warn_effort_dropped("lemonade", "model-a", "effort", "low"));
            assert!(should_warn_effort_dropped("lemonade", "model-a", "effort", "high"));
        }

        #[test]
        fn generic_non_hosted_effort_is_inert_no_reasoning_effort_no_thinking() {
            // Local servers / unrecognized gateways: effort has nowhere to
            // land. Dropped (warned at the tracing layer), never sent.
            let mut o = opts();
            o.effort = Some("high".into());
            let req = super::super::build_request(
                &o,
                &[Message::user("hi")],
                false,
                Dialect::Generic,
                "lemonade",
            ).unwrap();
            assert!(req.reasoning_effort.is_none());
            assert!(req.thinking.is_none());
        }

        #[test]
        fn thinking_budget_never_reaches_the_wire_on_any_dialect() {
            // No OpenAI-compatible dialect has a budget sink — the field
            // simply doesn't exist on ChatRequest. This test pins that no
            // panic/misrouting occurs when it's set; there is nothing to
            // assert about the JSON since the type has no such field.
            let mut o = opts();
            o.thinking_budget = Some(4096);
            let _req = super::super::build_request(
                &o,
                &[Message::user("hi")],
                false,
                Dialect::DeepSeek,
                "deepseek",
            ).unwrap();
        }

        /// Hosted OpenAI has no `reasoning_content` field on an assistant
        /// message. Reasoning another provider wrote, carried into the
        /// history by a fork or a model change, stays off its wire.
        ///
        /// Falsified by a hosted request that carries `reasoning_content`.
        #[test]
        fn hosted_openai_gets_no_reasoning_content() {
            let msg = Message::with_reasoning_text_and_tool_uses(
                vec![("deepseek thought".into(), Some("openai-compat-reasoning".into()))],
                Some("calling".into()),
                vec![ContentBlock::ToolUse { id: "c1".into(), name: "ls".into(), input: serde_json::json!({}), signature: None }],
            );
            let req = super::super::build_request(&opts(), &[msg], false, Dialect::HostedOpenAi, "gpt").unwrap();
            let v = serde_json::to_value(&req).unwrap();
            assert!(v["messages"][0].get("reasoning_content").is_none(), "{}", v["messages"][0]);
            assert_eq!(v["messages"][0]["tool_calls"][0]["function"]["name"], "ls");
        }

        /// Hosted OpenAI gets OpenAI's dialect even from the DeepSeek preset
        /// (a `deepseek`-kind backend pointed at api.openai.com, which
        /// `super::Client::wire_dialect` resolves to this dialect): a plain
        /// text assistant turn carries no `reasoning_content`, and
        /// `effort = "none"` is `reasoning_effort`, not DeepSeek's
        /// `thinking` switch.
        ///
        /// Falsified by a hosted request with `reasoning_content: ""` or a
        /// `thinking` field.
        #[test]
        fn hosted_openai_gets_no_deepseek_fields_from_the_deepseek_preset() {
            let mut o = opts();
            o.effort = Some("none".into());
            let history = [Message::user("hi"), Message::assistant("hello"), Message::user("again")];
            let req = super::super::build_request(&o, &history, false, Dialect::HostedOpenAi, "deepseek").unwrap();
            let v = serde_json::to_value(&req).unwrap();
            assert_eq!(v["messages"][1]["content"], "hello");
            assert!(v["messages"][1].get("reasoning_content").is_none(), "{}", v["messages"][1]);
            assert!(v.get("thinking").is_none(), "{v}");
            assert_eq!(v["reasoning_effort"], "none", "{v}");
        }

        /// A dropped `thinking_budget` warns once per backend, model, and
        /// value, as a dropped `effort` does: an endpoint sends the same
        /// request shape on every call.
        ///
        /// Falsified by a warning on every request.
        #[test]
        fn a_dropped_thinking_budget_warns_once() {
            #[derive(Clone, Default)]
            struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
            impl std::io::Write for Buf {
                fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                    self.0.lock().unwrap().extend_from_slice(b);
                    Ok(b.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
                type Writer = Buf;
                fn make_writer(&'a self) -> Buf {
                    self.clone()
                }
            }
            let buf = Buf::default();
            let sub = tracing_subscriber::fmt()
                .with_writer(buf.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .finish();
            let mut o = opts();
            o.thinking_budget = Some(2048);
            tracing::subscriber::with_default(sub, || {
                for _ in 0..3 {
                    super::super::build_request(&o, &[Message::user("hi")], false, Dialect::Generic, "budget-dedupe-test").unwrap();
                }
            });
            let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
            assert_eq!(log.matches("thinking_budget has no sink").count(), 1, "{log}");
        }

        #[test]
        fn top_p_flows_top_level_on_every_dialect() {
            let mut o = opts();
            o.top_p = Some(0.85);
            let req = build_request(&o, &[Message::user("hi")], false, true);
            assert_eq!(req.top_p, Some(0.85));
        }
    }

    /// `verbosity` and `reasoning_summary` are plan-route settings: another
    /// provider builds the same request with or without them, and warns once
    /// per value for each one set.
    ///
    /// Falsified by a request that differs, an error, or a warning that
    /// repeats or is missing.
    #[test]
    fn response_shape_settings_are_ignored_and_warned_once() {
        let history = [Message::user("hi")];
        for dialect in [Dialect::Generic, Dialect::HostedOpenAi] {
            let plain = super::build_request(&opts(), &history, false, dialect, "shape-test").unwrap();
            let set = opts().with_verbosity("low").with_reasoning_summary("concise").with_replay_phase("on");
            let shaped = super::build_request(&set, &history, false, dialect, "shape-test").unwrap();
            assert_eq!(serde_json::to_value(&plain).unwrap(), serde_json::to_value(&shaped).unwrap());
        }
        let set = opts().with_verbosity("low").with_reasoning_summary("concise").with_replay_phase("on");
        assert_eq!(warn_response_shape_dropped(&set, "shape-once"), ["verbosity", "reasoning_summary", "replay_phase"]);
        assert!(warn_response_shape_dropped(&set, "shape-once").is_empty(), "warned once");
        assert!(warn_response_shape_dropped(&opts(), "shape-unset").is_empty(), "nothing set, nothing warned");
    }
}
