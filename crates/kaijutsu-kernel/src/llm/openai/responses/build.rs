//! Translate kaijutsu [`Message`] / [`ContentBlock`] into a `/v1/responses`
//! request body under the ChatGPT plan contract.
//!
//! Sends `store: false`, `stream: true`, maps `system` messages to `developer`
//! items (keeping them in the cached prefix rather than `instructions`), routes
//! cache affinity via `session-id`/`prompt_cache_key`, and replays
//! `encrypted_content` reasoning items behind [`REASONING_SIGNATURE_PREFIX`]:
//! every turn's for a model that [`reads_every_turn`], else the current turn's.

use serde_json::{Value, json};

use super::audio::{self, Heard};
use crate::llm::openai::build::should_warn_effort_dropped;
use crate::llm::stream::BuildOpts;
use crate::llm::{ContentBlock, Message, MessageContent, Role};

/// The prefix on a [`crate::llm::StreamEvent::ThinkingEnd`] signature that
/// holds a Responses reasoning item's `encrypted_content`.
pub const REASONING_SIGNATURE_PREFIX: &str = "openai-responses:";

/// Build a plan-contract `/v1/responses` body. `backend_label` names the
/// backend in the warnings for knobs this route drops.
pub fn build_request(opts: &BuildOpts, messages: &[Message], backend_label: &str) -> Value {
    warn_dropped(opts, backend_label);
    let mut body = common_request(opts, messages);
    // The plan route refuses `configuration_update` from this client, so the
    // effort in force is the request's own. A change then costs one read of
    // the context without the prompt cache.
    let input = body["input"].as_array_mut().expect("input is a list");
    let in_force = input.iter().rev().find(|item| item["type"] == crate::llm::effort::UPDATE_ITEM)
        .map(|item| item["reasoning"]["effort"].clone());
    if let Some(effort) = in_force {
        input.retain(|item| item["type"] != crate::llm::effort::UPDATE_ITEM);
        body["reasoning"]["effort"] = effort;
    }
    body
}

/// A configurable Responses endpoint honors explicit output and sampling limits.
pub(in crate::llm::openai) fn api_request(opts: &BuildOpts, messages: &[Message], backend_label: &str) -> crate::llm::LlmResult<Value> {
    if opts.thinking_budget.is_some() {
        return Err(crate::llm::LlmError::InvalidRequest(format!(
            "backend '{backend_label}' cannot send a thinking budget on the Responses API"
        )));
    }
    let mut body = common_request(opts, messages);
    body["max_output_tokens"] = opts.required_max_tokens()?.into();
    if let Some(value) = opts.temperature { body["temperature"] = value.into(); }
    if let Some(value) = opts.top_p { body["top_p"] = value.into(); }
    Ok(body)
}

/// Whether `model` takes `reasoning.context: "all_turns"`: GPT-5.6 and later.
/// A name that gives no version keeps the model's default.
fn reads_every_turn(model: &str) -> bool {
    crate::llm::effort::gpt_version(model).is_some_and(|version| version >= (5, 6))
}

fn common_request(opts: &BuildOpts, messages: &[Message]) -> Value {
    // Hosted content another dialect wrote arrives as ordinary tool calls
    // (docs/hosted-tools.md); nothing below sees a hosted block.
    let lowered = crate::llm::hosted::lower_foreign_hosted(opts, messages, crate::llm::RESPONSES_DIALECT);
    let (opts, messages) = lowered.as_ref().map_or((opts, messages), |(opts, messages)| (opts, messages.as_slice()));
    let every_turn = reads_every_turn(&opts.model);
    // A drift arrives as a user message even during a tool round.
    let reasoning_start = if every_turn { 0 } else {
        opts.history_len.unwrap_or_else(|| messages.iter().rposition(opens_a_turn).unwrap_or(0) + 1)
    };
    let recorded_phases = opts.replay_phase.as_deref() != Some("off");
    let mut input = Vec::with_capacity(messages.len() + 1);
    if let Some(system) = &opts.system {
        input.push(text_message("developer", "input_text", system));
    }
    let heard = Heard::plan(&opts.model, messages);
    let mut plain = Vec::new();
    for (i, msg) in messages.iter().enumerate() {
        match msg.role {
            Role::User => translate_user(i, msg, &heard, &mut input),
            Role::Assistant => {
                if matches!(msg.content, MessageContent::Text(_)) {
                    plain.push(input.len());
                }
                translate_assistant(msg, &mut input, i >= reasoning_start, recorded_phases)
            }
            Role::System => input.push(text_message("developer", "input_text", &plain_text(&msg.content))),
        }
    }

    // Changes from before a move to another model: one that takes none gets
    // none, and one without the persistent mode gets its own effort instead.
    let is_update = |item: &Value| item["type"] == crate::llm::effort::UPDATE_ITEM;
    match &opts.effort {
        Some(effort) if crate::llm::effort::model_takes_updates(&opts.model) => {
            if !crate::llm::effort::model_persists(&opts.model) {
                let unknown = crate::llm::effort::update_item(crate::llm::effort::PERSISTENT);
                for item in input.iter_mut().filter(|item| **item == unknown) {
                    *item = crate::llm::effort::update_item(effort);
                }
            }
            // Of adjacent changes only the last counts, as Codex sends them.
            input.dedup_by(|next, previous| {
                let adjacent = is_update(next) && is_update(previous);
                if adjacent {
                    std::mem::swap(next, previous);
                }
                adjacent
            });
        }
        _ => input.retain(|item| !is_update(item)),
    }

    if opts.replay_phase.as_deref() == Some("on") {
        tag_phases(&mut input, &plain);
    }

    let mut body = json!({
        "model": opts.model,
        "input": input,
        "store": false,
        "stream": true,
        "include": ["reasoning.encrypted_content"],
        "reasoning": {},
    });
    // `none` leaves the summary out, as Codex does; unset asks for `auto`.
    match opts.reasoning_summary.as_deref().unwrap_or("auto") {
        "none" => {}
        summary => body["reasoning"]["summary"] = Value::String(summary.into()),
    }
    if every_turn {
        body["reasoning"]["context"] = json!("all_turns");
    }
    if let Some(verbosity) = &opts.verbosity {
        body["text"] = json!({ "verbosity": verbosity });
    }
    if let Some(session) = crate::llm::session::key(opts) {
        body["prompt_cache_key"] = Value::String(session);
    }
    if let Some(effort) = &opts.effort {
        body["reasoning"]["effort"] = Value::String(crate::llm::effort::wire(effort).into());
    }
    if opts.hosted.iter().any(|tool| tool.name == "web_search") {
        body["include"].as_array_mut().expect("include is a list").push(json!("web_search_call.action.sources"));
    }
    if !opts.tools.is_empty() || !opts.hosted.is_empty() {
        let mut tools: Vec<Value> = opts
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.input_schema,
                    "strict": false,
                })
            })
            .collect();
        tools.extend(opts.hosted.iter().map(|tool| {
            let mut entry = json!({ "type": tool.wire_type });
            if !tool.allowed_domains.is_empty() {
                entry["filters"] = json!({ "allowed_domains": tool.allowed_domains });
            }
            entry
        }));
        body["tools"] = Value::Array(tools);
        body["tool_choice"] = Value::String("auto".into());
        body["parallel_tool_calls"] = Value::Bool(true);
    }
    body
}

/// Set `phase` on assistant message items whose own the server did not record,
/// derived from position. A turn is
/// the items from one user message to the next. A message with a
/// `function_call` after it in its turn is `commentary`. The last message of
/// a turn that a later user message closed, with no `function_call` after
/// it, is `final_answer`. Any other message keeps no `phase`: a turn still
/// open at the end of the input has no known final answer. Items listed in
/// `plain` (text-only history, which has no structure to read) are skipped.
fn tag_phases(input: &mut [Value], plain: &[usize]) {
    let is_user = |item: &Value| item["type"] == "message" && item["role"] == "user";
    let mut start = 0;
    while start < input.len() {
        let end = input[start + 1..].iter().position(is_user).map_or(input.len(), |p| start + 1 + p);
        let closed = end < input.len();
        let turn = &mut input[start..end];
        let tagged = |i: usize, item: &Value| {
            item["type"] == "message" && item["role"] == "assistant" && !plain.contains(&(start + i))
        };
        let last_call = turn.iter().rposition(|item| item["type"] == "function_call");
        let last_message = turn.iter().enumerate().rposition(|(i, item)| tagged(i, item));
        for (i, item) in turn.iter_mut().enumerate() {
            if !tagged(i, item) || item.get("phase").is_some() {
                continue;
            }
            if last_call.is_some_and(|call| i < call) {
                item["phase"] = Value::String("commentary".into());
            } else if closed && Some(i) == last_message {
                item["phase"] = Value::String("final_answer".into());
            }
        }
        start = end;
    }
}

/// Whether `msg` starts a turn: a user message with more than tool results.
fn opens_a_turn(msg: &Message) -> bool {
    msg.role == Role::User
        && match &msg.content {
            MessageContent::Text(_) => true,
            MessageContent::Blocks(blocks) => blocks.iter().any(|b| !matches!(b, ContentBlock::ToolResult { .. })),
        }
}

/// Warn once for each knob the binding set that this route cannot send.
fn warn_dropped(opts: &BuildOpts, backend_label: &str) {
    let knobs = [
        ("temperature", opts.temperature.map(|v| v.to_string())),
        ("top_p", opts.top_p.map(|v| v.to_string())),
        ("thinking_budget", opts.thinking_budget.map(|v| v.to_string())),
    ];
    for (knob, value) in knobs {
        if let Some(value) = value
            && should_warn_effort_dropped(backend_label, &opts.model, knob, &value)
        {
            tracing::warn!(
                backend = backend_label,
                model = %opts.model,
                knob,
                value = %value,
                "the ChatGPT plan route takes no {knob}; dropped"
            );
        }
    }
}

/// A `message` input item with one content part of `part_type`.
fn text_message(role: &str, part_type: &str, text: &str) -> Value {
    json!({
        "type": "message",
        "role": role,
        "content": [{ "type": part_type, "text": text }],
    })
}

/// The text of a message, with blocks other than text left out.
fn plain_text(content: &MessageContent) -> String {
    match content {
        MessageContent::Text(text) => text.clone(),
        MessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// User turn → a `function_call_output` item per tool result, then one user
/// message with the turn's text, images and audio. `heard` says which clips
/// of message `index` stay out.
fn translate_user(index: usize, msg: &Message, heard: &Heard, out: &mut Vec<Value>) {
    let blocks = match &msg.content {
        MessageContent::Text(text) => {
            out.push(text_message("user", "input_text", text));
            return;
        }
        MessageContent::Blocks(blocks) => blocks,
    };
    let mut parts = Vec::new();
    for (b, block) in blocks.iter().enumerate() {
        match block {
            ContentBlock::ToolResult { tool_use_id, content, is_error } => {
                // A function call output has no error flag, so the error is
                // stated in the text.
                let output = if *is_error { format!("[tool error]\n{content}") } else { content.clone() };
                out.push(json!({ "type": "function_call_output", "call_id": tool_use_id, "output": output }));
            }
            ContentBlock::Text { text } => parts.push(json!({ "type": "input_text", "text": text })),
            ContentBlock::Media { hash, media_type, data_base64: Some(data) }
                if !data.is_empty() && media_type.starts_with("audio/") =>
            {
                parts.push(match (heard.omitted(index, b), audio::wire_type(media_type)) {
                    (None, Some(wire)) => json!({
                        "type": "input_audio",
                        "audio_url": format!("data:{wire};base64,{data}"),
                    }),
                    (why, _) => json!({
                        "type": "input_text",
                        "text": format!("[media {hash} ({media_type}) omitted: {}]", why.unwrap_or("this model cannot read it")),
                    }),
                });
            }
            ContentBlock::Media { hash, media_type, data_base64 } => {
                match crate::llm::image_or_marker(hash, media_type, data_base64.as_deref()) {
                    Ok(data) => parts.push(json!({
                        "type": "input_image",
                        "image_url": format!("data:{media_type};base64,{data}"),
                    })),
                    Err(marker) => parts.push(json!({ "type": "input_text", "text": marker })),
                }
            }
            ContentBlock::Effort { effort } => out.push(crate::llm::effort::update_item(effort)),
            ContentBlock::ToolUse { .. } | ContentBlock::Reasoning { .. } => {}
            ContentBlock::CitedText { .. } | ContentBlock::HostedCall { .. } | ContentBlock::HostedResult { .. } => {}
        }
    }
    if !parts.is_empty() {
        out.push(json!({ "type": "message", "role": "user", "content": parts }));
    }
}

/// Assistant turn → reasoning, message and `function_call` items in block
/// order. With `keep_phase`, a text block with a recorded `phase` is its own
/// message item and carries it; other adjacent text blocks share one item.
/// Reasoning goes only when `keep_reasoning`.
fn translate_assistant(msg: &Message, out: &mut Vec<Value>, keep_reasoning: bool, keep_phase: bool) {
    let blocks = match &msg.content {
        MessageContent::Text(text) => {
            out.push(text_message("assistant", "output_text", text));
            return;
        }
        MessageContent::Blocks(blocks) => blocks,
    };
    let mut text: Vec<Value> = Vec::new();
    let mut phase: Option<&str> = None;
    let flush = |text: &mut Vec<Value>, phase: Option<&str>, out: &mut Vec<Value>| {
        if !text.is_empty() {
            let mut item = json!({ "type": "message", "role": "assistant", "content": std::mem::take(text) });
            if let Some(phase) = phase {
                item["phase"] = Value::String(phase.into());
            }
            out.push(item);
        }
    };
    for block in blocks {
        match block {
            ContentBlock::Text { text: t } | ContentBlock::CitedText { text: t, .. } => {
                let recorded = match block {
                    // Lowering left only this dialect's own record.
                    ContentBlock::CitedText { citations, .. } if keep_phase => citations.block.get("phase").and_then(Value::as_str),
                    _ => None,
                };
                // A message with a recorded phase is one the server sent
                // whole; joining two would change the history it checks.
                if recorded.is_some() || recorded != phase {
                    flush(&mut text, phase, out);
                    phase = recorded;
                }
                text.push(json!({ "type": "output_text", "text": t }))
            }
            ContentBlock::Reasoning { text: summary, signature } => {
                let Some(encrypted) = signature.as_deref().and_then(|s| s.strip_prefix(REASONING_SIGNATURE_PREFIX))
                else {
                    continue;
                };
                if !keep_reasoning {
                    continue;
                }
                flush(&mut text, phase, out);
                let summary: Vec<Value> = if summary.is_empty() {
                    Vec::new()
                } else {
                    vec![json!({ "type": "summary_text", "text": summary })]
                };
                out.push(json!({ "type": "reasoning", "summary": summary, "encrypted_content": encrypted }));
            }
            ContentBlock::ToolUse { id, name, input, .. } => {
                flush(&mut text, phase, out);
                out.push(json!({
                    "type": "function_call",
                    "call_id": id,
                    "name": name,
                    "arguments": input.to_string(),
                }));
            }
            ContentBlock::ToolResult { .. } | ContentBlock::Media { .. } | ContentBlock::Effort { .. } => {}
            // Lowering left only this dialect's own: the item is the call
            // and its answer, so it goes back once, as written.
            ContentBlock::HostedCall { raw, .. } => {
                flush(&mut text, phase, out);
                out.push(raw.block.clone());
            }
            ContentBlock::HostedResult { .. } => {}
        }
    }
    flush(&mut text, phase, out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ToolDefinition;

    fn body(opts: BuildOpts, messages: &[Message]) -> Value {
        build_request(&opts, messages, "test")
    }

    /// Hosted web search: the request offers it with its domain filter and
    /// asks for the search sources; a reply this dialect wrote replays its
    /// `web_search_call` item once, verbatim, then its text; a reply Claude
    /// wrote reads as an ordinary call and output.
    ///
    /// Falsified by a missing tool, filter, or include; an item replayed
    /// twice, changed, or dropped; or a Claude block reaching the request.
    #[test]
    fn hosted_web_search_is_offered_replayed_and_lowered() {
        use crate::llm::{ProviderRaw, RESPONSES_DIALECT, ANTHROPIC_DIALECT};
        let mut opts = BuildOpts::new("gpt-6-luna", 4096);
        opts.hosted = vec![crate::llm::stream::HostedToolSpec {
            name: "web_search".into(),
            wire_type: "web_search".into(),
            max_uses: None,
            allowed_domains: vec!["rust-lang.org".into()],
            blocked_domains: Vec::new(),
        }];
        let item = json!({ "id": "ws_1", "type": "web_search_call", "status": "completed",
            "action": { "type": "search", "query": "rust", "sources": [{ "type": "url", "url": "https://rust-lang.org" }] } });
        let raw = ProviderRaw { dialect: RESPONSES_DIALECT.into(), block: item.clone() };
        let own = Message::assistant_reply(vec![
            ContentBlock::HostedCall { id: "ws_1".into(), name: "web_search".into(), input: item["action"].clone(), raw: raw.clone() },
            ContentBlock::HostedResult { call_id: "ws_1".into(), name: "web_search".into(), content: "searched: rust".into(), is_error: false, raw },
            ContentBlock::CitedText { text: "Rust 1.100".into(), citations: ProviderRaw { dialect: RESPONSES_DIALECT.into(), block: json!([]) } },
        ]).unwrap();
        let claude = Message::assistant_reply(vec![
            ContentBlock::HostedCall { id: "srvtoolu_1".into(), name: "web_search".into(), input: json!({ "query": "q" }),
                raw: ProviderRaw { dialect: ANTHROPIC_DIALECT.into(), block: json!({ "type": "server_tool_use" }) } },
            ContentBlock::HostedResult { call_id: "srvtoolu_1".into(), name: "web_search".into(), content: "A <https://a>".into(), is_error: false,
                raw: ProviderRaw { dialect: ANTHROPIC_DIALECT.into(), block: json!({ "type": "web_search_tool_result" }) } },
            ContentBlock::Text { text: "done".into() },
        ]).unwrap();
        let b = body(opts, &[Message::user("q"), own, Message::user("again"), claude, Message::user("more")]);

        assert_eq!(b["tools"], json!([{ "type": "web_search", "filters": { "allowed_domains": ["rust-lang.org"] } }]));
        assert!(b["include"].as_array().unwrap().contains(&json!("web_search_call.action.sources")), "{}", b["include"]);
        let input = b["input"].as_array().unwrap();
        assert_eq!(input.iter().filter(|i| **i == item).count(), 1, "{input:#?}");
        let at = input.iter().position(|i| *i == item).unwrap();
        assert_eq!(input[at + 1]["content"][0]["text"], "Rust 1.100", "{input:#?}");
        assert!(input.iter().any(|i| i["type"] == "function_call" && i["call_id"] == "srvtoolu_1"), "{input:#?}");
        assert!(input.iter().any(|i| i["type"] == "function_call_output" && i["call_id"] == "srvtoolu_1" && i["output"] == "A <https://a>"), "{input:#?}");
        assert!(!b.to_string().contains("server_tool_use"), "{b}");
    }

    /// The plan contract's fixed fields ride on every request, and the system
    /// prompt is the first input item, a `developer` message: never a
    /// `system` item, and never `instructions`, which GPT-6.2 bills uncached.
    ///
    /// Falsified by a missing `store: false`, a `system` role in `input`, an
    /// `instructions` field, or
    /// any field the plan route refuses.
    #[test]
    fn a_request_carries_the_plan_contract() {
        let opts = BuildOpts::new("gpt-6.1-sol", 4096)
            .with_system("be brief")
            .with_temperature(0.3)
            .with_top_p(0.9)
            .with_effort("high");
        let v = body(opts, &[Message::user("hi")]);
        assert_eq!(v["store"], false);
        assert_eq!(v["stream"], true);
        assert!(v.get("instructions").is_none(), "{v}");
        assert_eq!(v["input"][0], json!({ "type": "message", "role": "developer", "content": [{ "type": "input_text", "text": "be brief" }] }));
        assert_eq!(v["reasoning"], json!({ "summary": "auto", "effort": "high", "context": "all_turns" }));
        assert_eq!(v["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(v["input"][1], json!({ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hi" }] }));
        for refused in [
            "max_output_tokens", "temperature", "top_p", "previous_response_id", "metadata",
            "truncation", "user", "prompt_cache_retention", "max_tokens",
        ] {
            assert!(v.get(refused).is_none(), "{refused} must not be sent: {v}");
        }
    }

    /// A system message after the first becomes a developer message.
    #[test]
    fn a_later_system_message_is_a_developer_message() {
        let v = body(BuildOpts::new("m", 1), &[Message::user("a"), Message::system("note")]);
        assert_eq!(v["input"][1], json!({ "type": "message", "role": "developer", "content": [{ "type": "input_text", "text": "note" }] }));
    }

    /// A tool round trip: the call becomes a `function_call` with string
    /// arguments, its result a `function_call_output` carrying the error in
    /// its text, and our own reasoning goes back with its encrypted content
    /// while another provider's is left out.
    #[test]
    fn tool_calls_results_and_reasoning_round_trip() {
        let assistant = Message {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![
                ContentBlock::Reasoning { text: "think".into(), signature: Some(format!("{REASONING_SIGNATURE_PREFIX}ENC")) },
                ContentBlock::Reasoning { text: "claude's".into(), signature: Some("sig".into()) },
                ContentBlock::Text { text: "looking".into() },
                ContentBlock::ToolUse { id: "call_1".into(), name: "ls".into(), input: json!({ "path": "/" }), signature: None },
            ]),
            turn_scoped: false,
        };
        let results = Message::tool_results(vec![ContentBlock::ToolResult {
            tool_use_id: "call_1".into(),
            content: "denied".into(),
            is_error: true,
        }]);
        let v = body(BuildOpts::new("m", 1).with_replay_phase("on"), &[Message::user("go"), assistant, results]);
        let input = v["input"].as_array().unwrap();
        assert_eq!(input.len(), 5, "{v}");
        assert_eq!(input[1], json!({ "type": "reasoning", "summary": [{ "type": "summary_text", "text": "think" }], "encrypted_content": "ENC" }));
        assert_eq!(input[2], json!({ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "looking" }], "phase": "commentary" }));
        assert_eq!(input[3], json!({ "type": "function_call", "call_id": "call_1", "name": "ls", "arguments": "{\"path\":\"/\"}" }));
        assert_eq!(input[4], json!({ "type": "function_call_output", "call_id": "call_1", "output": "[tool error]\ndenied" }));
    }

    /// Our reasoning goes back only within the current turn; an earlier
    /// turn's is left out.
    ///
    /// Falsified by a reasoning item from before the last user message.
    #[test]
    fn reasoning_goes_back_only_within_the_turn() {
        let thought = |enc: &str| Message {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![
                ContentBlock::Reasoning { text: String::new(), signature: Some(format!("{REASONING_SIGNATURE_PREFIX}{enc}")) },
                ContentBlock::ToolUse { id: format!("c-{enc}"), name: "ls".into(), input: json!({}), signature: None },
            ]),
            turn_scoped: false,
        };
        let result = |enc: &str| Message::tool_results(vec![ContentBlock::ToolResult { tool_use_id: format!("c-{enc}"), content: "ok".into(), is_error: false }]);
        let history = [Message::user("one"), thought("OLD"), result("OLD"), Message::assistant("done"), Message::user("two"), thought("NEW"), result("NEW")];
        let v = body(BuildOpts::new("m", 1), &history);
        let kept: Vec<&str> = v["input"].as_array().unwrap().iter().filter_map(|i| i["encrypted_content"].as_str()).collect();
        assert_eq!(kept, ["NEW"], "{v}");
    }

    /// A model that reads every turn's reasoning gets all of ours back and is
    /// asked to use it. A model that does not, or whose name says nothing,
    /// gets the current turn's and its own default.
    ///
    /// Falsified by an earlier turn's reasoning missing, or `all_turns` sent
    /// to a model that refuses it.
    #[test]
    fn a_model_that_reads_every_turn_gets_all_its_reasoning() {
        let thought = |enc: &str| Message {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![
                ContentBlock::Reasoning { text: String::new(), signature: Some(format!("{REASONING_SIGNATURE_PREFIX}{enc}")) },
                ContentBlock::Text { text: "ok".into() },
            ]),
            turn_scoped: false,
        };
        let history = [Message::user("one"), thought("OLD"), Message::user("two"), thought("NEW")];
        for (model, all) in [("gpt-6.3-astra", true), ("gpt-6-luna", true), ("gpt-5.6-sol", true), ("gpt-5.5", false), ("local-model", false)] {
            let mut opts = BuildOpts::new(model, 1);
            opts.history_len = Some(3);
            let v = body(opts, &history);
            let kept: Vec<&str> = v["input"].as_array().unwrap().iter().filter_map(|i| i["encrypted_content"].as_str()).collect();
            assert_eq!(kept, if all { vec!["OLD", "NEW"] } else { vec!["NEW"] }, "{model}");
            assert_eq!(v["reasoning"].get("context").and_then(Value::as_str), all.then_some("all_turns"), "{model}");
        }
    }

    /// The `phase` the server put on a message goes back on that message,
    /// with no setting needed. Each such message stays its own item, as the
    /// server sent it, and `replay_phase = off` sends no phase.
    ///
    /// Falsified by a missing, moved or merged phase.
    #[test]
    fn a_recorded_phase_is_replayed_as_the_server_wrote_it() {
        let said = |text: &str, phase: &str| ContentBlock::CitedText {
            text: text.into(),
            citations: crate::llm::ProviderRaw { dialect: crate::llm::RESPONSES_DIALECT.into(), block: json!({ "phase": phase, "annotations": [] }) },
        };
        let reply = Message {
            role: Role::Assistant,
            content: MessageContent::Blocks(vec![said("looking", "commentary"), said("still looking", "commentary"), said("found it", "final_answer")]),
            turn_scoped: false,
        };
        let history = [Message::user("go"), reply];
        let v = body(BuildOpts::new("m", 1), &history);
        assert_eq!(phases(&v), [Some("commentary".into()), Some("commentary".into()), Some("final_answer".into())], "{v}");
        let off = body(BuildOpts::new("m", 1).with_replay_phase("off"), &history);
        assert!(!off.to_string().contains("\"phase\""), "{off}");

        // Citations stored before the phase was kept are a bare array.
        let old = ContentBlock::CitedText {
            text: "cited".into(),
            citations: crate::llm::ProviderRaw { dialect: crate::llm::RESPONSES_DIALECT.into(), block: json!([{ "type": "url_citation" }]) },
        };
        let old = Message { role: Role::Assistant, content: MessageContent::Blocks(vec![old]), turn_scoped: false };
        let v = body(BuildOpts::new("m", 1), &[Message::user("go"), old]);
        assert_eq!(v["input"][1], json!({ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "cited" }] }));
    }

    /// An effort change goes just before the message it applies from, and the
    /// request's own effort stays; a model that refuses the item gets none.
    ///
    /// Falsified by a moved item, a changed request effort, or the item on a
    /// model without support.
    #[test]
    fn an_effort_change_keeps_its_place() {
        let api = |opts: BuildOpts, messages: &[Message]| api_request(&opts, messages, "test").unwrap();
        let to = |effort: &str| Message { role: Role::User, content: MessageContent::Blocks(vec![ContentBlock::Effort { effort: effort.into() }]), turn_scoped: false };
        let history = [Message::user("one"), Message::assistant("ok"), to("low"), to("max"), Message::user("two")];
        let v = api(BuildOpts::new("gpt-6.3-astra", 1).with_effort("medium"), &history);
        assert_eq!(v["input"][2], json!({ "type": "configuration_update", "reasoning": { "effort": "max" } }));
        assert_eq!(v["input"][3]["content"][0]["text"], "two");
        assert_eq!(v["reasoning"]["effort"], "medium");
        let paced = api(BuildOpts::new("gpt-6.3-astra", 1).with_effort("persistent"), &history);
        assert_eq!(paced["reasoning"]["effort"], "disabled");
        let moved = [Message::user("one"), to("persistent"), Message::user("two")];
        let v = api(BuildOpts::new("gpt-6.1-sol", 1).with_effort("medium"), &moved);
        assert_eq!(v["input"][1]["reasoning"]["effort"], "medium");
        assert_eq!(api(BuildOpts::new("gpt-6.3-astra", 1), &moved)["input"].as_array().unwrap().len(), 2, "no effort of its own to go back to");
        let old = api(BuildOpts::new("gpt-5.5", 1).with_effort("medium"), &history);
        assert_eq!(old["input"].as_array().unwrap().len(), 3, "{old}");
    }

    /// The plan route refuses the item a change is made with, so there the
    /// effort in force is the request's own.
    ///
    /// Falsified by an item on this route, or an effort other than the last.
    #[test]
    fn the_plan_route_takes_a_change_as_the_request_effort() {
        let to = |effort: &str| Message {
            role: Role::User, content: MessageContent::Blocks(vec![ContentBlock::Effort { effort: effort.into() }]), turn_scoped: false,
        };
        let opts = || BuildOpts::new("gpt-6.3-astra", 1).with_effort("medium");
        let mut history = vec![Message::user("one"), to("max"), Message::assistant("ok"), Message::user("two"), to("persistent")];
        let v = body(opts(), &history);
        assert_eq!(v["reasoning"]["effort"], "disabled");
        assert_eq!(v["input"].as_array().unwrap().len(), 3, "{v}");
        history.push(to("medium"));
        assert_eq!(body(opts(), &history)["reasoning"]["effort"], "medium");
        assert_eq!(body(opts(), &history[..1])["reasoning"]["effort"], "medium");
    }

    /// Tools are function tools; a request without tools names none.
    #[test]
    fn tools_are_function_tools() {
        let tool = ToolDefinition { name: "ls".into(), description: "list".into(), input_schema: json!({ "type": "object" }) };
        let v = body(BuildOpts::new("m", 1).with_tools(vec![tool]), &[Message::user("a")]);
        assert_eq!(v["tools"], json!([{ "type": "function", "name": "ls", "description": "list", "parameters": { "type": "object" }, "strict": false }]));
        assert_eq!(v["tool_choice"], "auto");
        let bare = body(BuildOpts::new("m", 1), &[Message::user("a")]);
        assert!(bare.get("tools").is_none() && bare.get("tool_choice").is_none(), "{bare}");
    }

    /// An image goes as a data URL; media without bytes leaves a marker.
    #[test]
    fn images_are_data_urls_and_missing_media_is_a_marker() {
        let msg = Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![
                ContentBlock::Media { hash: "h1".into(), media_type: "image/png".into(), data_base64: Some("AAAA".into()) },
                ContentBlock::Media { hash: "h2".into(), media_type: "image/png".into(), data_base64: None },
            ]),
            turn_scoped: false,
        };
        let v = body(BuildOpts::new("m", 1), &[msg]);
        let parts = &v["input"][0]["content"];
        assert_eq!(parts[0], json!({ "type": "input_image", "image_url": "data:image/png;base64,AAAA" }));
        assert!(parts[1]["text"].as_str().unwrap().contains("bytes were not found"), "{v}");
    }

    /// A clip goes as a data URL under the API's own name for its type, on
    /// both routes, to a model that hears; another model gets a marker.
    #[test]
    fn audio_is_a_data_url_for_a_model_that_hears_and_a_marker_for_others() {
        use crate::llm::openai::responses::audio::tests::{clip, wav};
        let data = wav(8_000, 1, None);
        let history = [clip("h1", "audio/x-wav", &data)];
        for (model, sent) in [("gpt-6.3-astra", true), ("gpt-6.2-sol", false)] {
            let opts = BuildOpts::new(model, 64);
            for v in [build_request(&opts, &history, "plan"), api_request(&opts, &history, "api").unwrap()] {
                let part = &v["input"][0]["content"][0];
                if sent {
                    assert_eq!(*part, json!({ "type": "input_audio", "audio_url": format!("data:audio/wav;base64,{data}") }));
                } else {
                    assert!(part["type"] == "input_text" && part["text"].as_str().unwrap().contains("images only"), "{part}");
                }
            }
        }
        let none = Message { content: MessageContent::Blocks(vec![ContentBlock::Media { hash: "h2".into(), media_type: "audio/wav".into(), data_base64: None }]), ..clip("h2", "audio/wav", "") };
        assert!(body(BuildOpts::new("gpt-6.3-astra", 1), &[none])["input"][0]["content"][0]["text"].as_str().unwrap().contains("bytes were not found"));
    }

    fn phases(v: &Value) -> Vec<Option<String>> {
        v["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["type"] == "message" && i["role"] == "assistant")
            .map(|i| i.get("phase").and_then(Value::as_str).map(str::to_string))
            .collect()
    }

    fn calls(id: &str, lead_in: &str) -> [Message; 2] {
        [
            Message {
                role: Role::Assistant,
                content: MessageContent::Blocks(vec![
                    ContentBlock::Text { text: lead_in.into() },
                    ContentBlock::ToolUse { id: id.into(), name: "ls".into(), input: json!({}), signature: None },
                ]),
                turn_scoped: false,
            },
            Message::tool_results(vec![ContentBlock::ToolResult { tool_use_id: id.into(), content: "ok".into(), is_error: false }]),
        ]
    }

    fn blocks_message(text: &str) -> Message {
        Message { role: Role::Assistant, content: MessageContent::Blocks(vec![ContentBlock::Text { text: text.into() }]), turn_scoped: false }
    }

    /// Narration before a tool call is `commentary`, and the last message of a
    /// finished turn is `final_answer`, in this turn and in earlier ones.
    ///
    /// Falsified by a message with no `phase`, or with the wrong one.
    #[test]
    fn replayed_assistant_messages_carry_a_derived_phase() {
        let [call, result] = calls("c1", "looking");
        let [call2, result2] = calls("c2", "again");
        let history = [
            Message::user("one"), call, result, blocks_message("done"),
            Message::user("two"), call2, result2,
        ];
        let v = body(BuildOpts::new("m", 1).with_replay_phase("on"), &history);
        assert_eq!(
            phases(&v),
            [Some("commentary".into()), Some("final_answer".into()), Some("commentary".into())],
            "{v}"
        );
        let first = v["input"].as_array().unwrap().iter().find(|i| i["type"] == "message" && i["role"] == "assistant").unwrap();
        assert_eq!(first["phase"], "commentary");
        assert!(first["content"][0].get("phase").is_none(), "phase sits on the item, not the part: {first}");
    }

    /// Unless a character turns `replay_phase` on, no `phase` is derived for a
    /// message the server recorded none on.
    ///
    /// Falsified by a `phase` on any message when the setting is unset or off.
    #[test]
    fn no_phase_is_derived_unless_replay_phase_is_on() {
        let [call, result] = calls("c1", "looking");
        let history = [Message::user("one"), call, result, blocks_message("done"), Message::user("two")];
        for opts in [BuildOpts::new("m", 1), BuildOpts::new("m", 1).with_replay_phase("off")] {
            let v = body(opts, &history);
            assert_eq!(phases(&v), [None, None], "{v}");
            assert!(!v.to_string().contains("\"phase\""), "{v}");
        }
    }

    /// A message that does not clearly fit goes without a phase: a second
    /// message in a turn with no tool call after it, a message still open at
    /// the end of the input, and legacy text-only messages. User and
    /// developer messages never carry one.
    ///
    /// Falsified by a `phase` on any of them.
    #[test]
    fn an_unclear_message_goes_without_a_phase() {
        let two = [Message::user("q"), blocks_message("first"), blocks_message("second"), Message::user("next")];
        let v = body(BuildOpts::new("m", 1).with_system("sys").with_replay_phase("on"), &two);
        assert_eq!(phases(&v), [None, Some("final_answer".into())], "{v}");

        let open = body(BuildOpts::new("m", 1).with_replay_phase("on"), &[Message::user("q"), blocks_message("so far")]);
        assert_eq!(phases(&open), [None], "{open}");

        let legacy = body(BuildOpts::new("m", 1).with_replay_phase("on"), &[Message::user("q"), Message::assistant("plain"), Message::user("n")]);
        assert_eq!(phases(&legacy), [None], "{legacy}");
        assert_eq!(legacy["input"][1], json!({ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "plain" }] }));

        for item in v["input"].as_array().unwrap() {
            if item["role"] != "assistant" {
                assert!(item.get("phase").is_none(), "{item}");
            }
        }
    }

    /// With neither setting, the request is as it always was: summary `auto`
    /// and no `text` field. A verbosity rides as `text.verbosity`; a summary
    /// replaces `auto`, and `none` leaves the field out, as Codex does.
    ///
    /// Falsified by a `text` field with nothing set, an ignored setting, or
    /// `"summary": "none"` on the wire.
    #[test]
    fn verbosity_and_reasoning_summary_shape_the_request() {
        let plain = body(BuildOpts::new("m", 1), &[Message::user("a")]);
        assert_eq!(plain["reasoning"], json!({ "summary": "auto" }));
        assert!(plain.get("text").is_none(), "{plain}");

        let v = body(BuildOpts::new("m", 1).with_verbosity("medium").with_reasoning_summary("detailed").with_effort("low"), &[Message::user("a")]);
        assert_eq!(v["text"], json!({ "verbosity": "medium" }));
        assert_eq!(v["reasoning"], json!({ "summary": "detailed", "effort": "low" }));

        let quiet = body(BuildOpts::new("m", 1).with_reasoning_summary("none").with_effort("low"), &[Message::user("a")]);
        assert_eq!(quiet["reasoning"], json!({ "effort": "low" }), "{quiet}");
        assert!(quiet.get("text").is_none(), "{quiet}");
    }
}
