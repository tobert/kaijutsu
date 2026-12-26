//! `/v1/responses` SSE → kaijutsu [`StreamEvent`] state machine.
//!
//! Brackets reasoning (`ThinkingEnd{encrypted_content}` behind [`REASONING_SIGNATURE_PREFIX`])
//! and text items directly, holds tool calls until `response.completed` / `response.incomplete`,
//! ignores unknown event types, fails on an output item it cannot record, and emits nothing after
//! the first `Error`.

use serde_json::Value;

use crate::llm::stream::{OpenAiCompatUsageExtra, SpentUsage, StreamError, StreamErrorKind, StreamEvent, UsageExtra};

use super::build::REASONING_SIGNATURE_PREFIX;
use crate::llm::{ProviderRaw, RESPONSES_DIALECT};

/// Where ChatGPT plan usage and per-app limits are shown.
pub const PLAN_USAGE_URL: &str = "https://chatgpt.com/settings/usage";

/// The [`StreamErrorKind::Truncated`] reason `end_of_stream` gives a
/// response whose stream ended before `response.completed`. It names what
/// happened in the error text; the resend decision keys on the error's
/// `transport_eof` flag, which no provider reason can set.
pub const NO_RESPONSE_COMPLETED: &str = "no_response_completed";

/// Which content block is currently open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Phase {
    #[default]
    None,
    Thinking,
    Text,
}

/// A completed `function_call` item, held until the response completes.
#[derive(Debug)]
struct ToolCall {
    call_id: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Default)]
pub struct StateMachine {
    phase: Phase,
    /// The reasoning summary part the last thinking delta belonged to.
    summary_index: Option<u64>,
    tool_calls: Vec<ToolCall>,
    usage: Option<Value>,
    /// The response's `tool_usage`: hosted tool calls, by tool.
    tool_usage: Option<Value>,
    ended: bool,
    failed: bool,
    /// The backend and model the response comes from, for what the server
    /// reports about itself.
    origin: (String, String),
}

impl StateMachine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Name the backend and model this response comes from.
    pub fn observed_as(mut self, backend: &str, model: &str) -> Self {
        self.origin = (backend.to_string(), model.to_string());
        self
    }

    /// Whether this is the first `value` of `what` this process has seen from
    /// the backend and model, so a log line about it appears once. Each
    /// category (`what`) is capped on its own, so one noisy category cannot
    /// crowd out another.
    fn first_sight(&self, what: &'static str, value: &str) -> bool {
        static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<&'static str, std::collections::HashSet<FirstSightKey>>>> =
            std::sync::OnceLock::new();
        let key = (self.origin.0.clone(), self.origin.1.clone(), value.to_string());
        let mut seen = SEEN.get_or_init(Default::default).lock().expect("log dedupe mutex poisoned");
        remember_first_sight(seen.entry(what).or_default(), key)
    }

    /// Log a `phase` the server put on a message, once per backend, model
    /// and value.
    fn note_server_phase(&self, phase: &str) {
        if self.first_sight("phase", phase) {
            tracing::info!(
                target: "llm.server_phase",
                backend = %self.origin.0,
                model = %self.origin.1,
                phase,
                "the server put a phase on a message"
            );
        }
    }

    /// Whether the response ended in an error.
    pub fn failed(&self) -> bool {
        self.failed
    }

    /// Whether a terminal event has been seen.
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// Take one decoded SSE `data` payload.
    pub fn step(&mut self, event: Value) -> Vec<StreamEvent> {
        if self.ended {
            return Vec::new();
        }
        let mut out = self.dispatch(&event);
        if let Some(position) = out.iter().position(|e| matches!(e, StreamEvent::Error(_))) {
            out.truncate(position + 1);
            self.failed = true;
            self.ended = true;
            if let Some(StreamEvent::Error(error)) = out.last_mut()
                && error.usage.is_none()
            {
                error.usage = self.spent();
            }
        }
        out
    }

    /// The stream closed. A response that never reached a terminal event may
    /// have been cut anywhere: its open text is kept, its tool calls are not
    /// run. `closed` says how the transport ended, when it said (a
    /// WebSocket close code and reason), so the error tells a server close
    /// from a dropped socket.
    pub fn end_of_stream(&mut self, closed: Option<&str>) -> Vec<StreamEvent> {
        if self.ended {
            return Vec::new();
        }
        let mut out = Vec::new();
        self.close_open(&mut out);
        self.tool_calls.clear();
        self.ended = true;
        self.failed = true;
        let message = match closed {
            Some(how) => format!("the stream ended before response.completed ({how})"),
            None => "the stream ended before response.completed".to_string(),
        };
        let error = StreamError::new(
            StreamErrorKind::Truncated(NO_RESPONSE_COMPLETED.into()),
            message,
        )
        .with_transport_eof();
        out.push(StreamEvent::Error(match self.spent() {
            Some(spent) => error.with_usage(spent),
            None => error,
        }));
        out
    }

    /// What the call has spent, once a usage object has arrived.
    pub fn spent(&self) -> Option<SpentUsage> {
        let (input_tokens, output_tokens, extra) = self.usage_counts()?;
        Some(SpentUsage { input_tokens, output_tokens, extra })
    }

    /// Hosted tool calls by tool, from `tool_usage` (`web_search.num_requests`).
    fn hosted_tool_uses(&self) -> std::collections::BTreeMap<String, u64> {
        let Some(tools) = self.tool_usage.as_ref().and_then(Value::as_object) else { return Default::default() };
        tools
            .iter()
            .filter_map(|(tool, usage)| Some((tool.clone(), usage.get("num_requests")?.as_u64()?)))
            .filter(|(_, n)| *n > 0)
            .collect()
    }

    fn usage_counts(&self) -> Option<(Option<u64>, Option<u64>, Option<UsageExtra>)> {
        let usage = self.usage.as_ref()?;
        let input = usage.get("input_tokens").and_then(Value::as_u64);
        let output = usage.get("output_tokens").and_then(Value::as_u64);
        let cached = usage.pointer("/input_tokens_details/cached_tokens").and_then(Value::as_u64).unwrap_or(0);
        let written = usage.pointer("/input_tokens_details/cache_write_tokens").and_then(Value::as_u64).unwrap_or(0);
        let reasoning = usage.pointer("/output_tokens_details/reasoning_tokens").and_then(Value::as_u64).unwrap_or(0);
        // `input_tokens` holds reads and writes; the miss is the rest.
        let extra = UsageExtra::OpenAiCompat(OpenAiCompatUsageExtra {
            prompt_cache_hit_tokens: cached,
            prompt_cache_miss_tokens: input.unwrap_or(0).saturating_sub(cached).saturating_sub(written),
            reasoning_tokens: reasoning,
            prompt_cache_write_tokens: written,
            hosted_tool_uses: self.hosted_tool_uses(),
        });
        Some((input, output, Some(extra)))
    }

    fn dispatch(&mut self, event: &Value) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(kind, "response.completed" | "response.incomplete" | "response.failed") {
            let removed = removed_reasoning(&event["response"]);
            if !removed.is_empty() {
                tracing::warn!(
                    target: "llm.reasoning_removed",
                    backend = %self.origin.0,
                    model = %self.origin.1,
                    ?removed,
                    "the API removed reasoning from the request; the model may redo that work"
                );
            }
            if let Some(context) = event.pointer("/response/reasoning/context").and_then(Value::as_str)
                && self.first_sight("reasoning context", context)
            {
                tracing::info!(
                    target: "llm.reasoning_context",
                    backend = %self.origin.0,
                    model = %self.origin.1,
                    context,
                    "the turns whose reasoning the model reads"
                );
            }
        }
        match kind {
            "response.output_item.added" => match item_type(event) {
                "reasoning" => self.open(Phase::Thinking, &mut out),
                "message" => self.open(Phase::Text, &mut out),
                _ => self.close_open(&mut out),
            },
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let index = event.get("summary_index").and_then(Value::as_u64);
                if self.phase != Phase::Thinking {
                    self.open(Phase::Thinking, &mut out);
                } else if index.is_some() && self.summary_index.is_some() && index != self.summary_index {
                    out.push(StreamEvent::ThinkingDelta("\n\n".into()));
                }
                if index.is_some() {
                    self.summary_index = index;
                }
                out.push(StreamEvent::ThinkingDelta(delta(event)));
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                if self.phase != Phase::Text {
                    self.open(Phase::Text, &mut out);
                }
                out.push(StreamEvent::TextDelta(delta(event)));
            }
            "response.output_item.done" => self.item_done(event, &mut out),
            "response.completed" => {
                self.usage = event.pointer("/response/usage").cloned();
                self.tool_usage = event.pointer("/response/tool_usage").cloned();
                self.close_open(&mut out);
                let stop_reason = if self.tool_calls.is_empty() { "completed" } else { "tool_calls" };
                self.finish(stop_reason, &mut out);
            }
            "response.incomplete" => {
                self.usage = event.pointer("/response/usage").cloned();
                self.tool_usage = event.pointer("/response/tool_usage").cloned();
                self.close_open(&mut out);
                let reason = event
                    .pointer("/response/incomplete_details/reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                match reason {
                    "max_output_tokens" => self.finish("max_tokens", &mut out),
                    "content_filter" => out.push(StreamEvent::Error(StreamError::new(
                        StreamErrorKind::ContentFilter,
                        "the provider's content filter ended the response",
                    ))),
                    other => out.push(StreamEvent::Error(StreamError::new(
                        StreamErrorKind::Truncated(other.to_string()),
                        format!("the response is incomplete: {other}"),
                    ))),
                }
            }
            "response.failed" => {
                self.usage = event.pointer("/response/usage").cloned();
                self.tool_usage = event.pointer("/response/tool_usage").cloned();
                self.close_open(&mut out);
                let error = event.pointer("/response/error").cloned().unwrap_or(Value::Null);
                out.push(StreamEvent::Error(error_from(&error)));
            }
            "error" => {
                self.close_open(&mut out);
                let error = event.get("error").filter(|e| e.is_object()).unwrap_or(event);
                out.push(StreamEvent::Error(error_from(error)));
            }
            // The server may say here what it saw in the request (moderation,
            // a verification recommendation). An empty event, which every
            // response opens with, says nothing.
            "response.metadata" | "codex.response.metadata" => {
                if let Some(metadata) = event.get("metadata").filter(|m| m.as_object().is_some_and(|o| !o.is_empty())) {
                    tracing::info!(target: "llm.server_metadata", %metadata, "server metadata on the response");
                }
            }
            // An event type this client does not handle is ignored, but a
            // terminal event under an unfamiliar name would otherwise show up
            // only as `no_response_completed` with nothing in the log saying
            // what arrived. Say once per backend, model, and type, with the
            // type bounded and escaped and only while a WARN is wanted.
            other => {
                if !other.is_empty()
                    && tracing::enabled!(target: "llm.stream_event_unknown", tracing::Level::WARN)
                {
                    let shown = sanitized_event_type(other);
                    if self.first_sight("event type", &shown) {
                        tracing::warn!(
                            target: "llm.stream_event_unknown",
                            backend = %self.origin.0,
                            model = %self.origin.1,
                            event_type = %shown,
                            "the stream carried an event type this client does not handle"
                        );
                    }
                }
            }
        }
        out
    }

    fn item_done(&mut self, event: &Value, out: &mut Vec<StreamEvent>) {
        let item = event.get("item").unwrap_or(&Value::Null);
        match item_type(event) {
            "reasoning" => {
                // A reasoning item with no summary still carries the content
                // the next request needs.
                if self.phase != Phase::Thinking {
                    self.open(Phase::Thinking, out);
                }
                let signature = item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|enc| format!("{REASONING_SIGNATURE_PREFIX}{enc}"));
                out.push(StreamEvent::ThinkingEnd { signature });
                self.phase = Phase::None;
                self.summary_index = None;
            }
            "message" => {
                let phase = item.get("phase").and_then(Value::as_str);
                if let Some(phase) = phase {
                    self.note_server_phase(phase);
                }
                let annotations: Vec<Value> = item
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|part| part.get("annotations").and_then(Value::as_array))
                    .flatten()
                    .cloned()
                    .collect();
                if self.phase == Phase::Text && (phase.is_some() || !annotations.is_empty()) {
                    let mut record = serde_json::json!({ "annotations": annotations });
                    if let Some(phase) = phase {
                        record["phase"] = Value::String(phase.into());
                    }
                    out.push(StreamEvent::TextCitations(ProviderRaw { dialect: RESPONSES_DIALECT.into(), block: record }));
                }
                self.close_open(out)
            }
            "web_search_call" => {
                self.close_open(out);
                web_search_call(item, out);
            }
            "function_call" => {
                self.close_open(out);
                let field = |name| item.get(name).and_then(Value::as_str).unwrap_or("").to_string();
                self.tool_calls.push(ToolCall {
                    call_id: field("call_id"),
                    name: field("name"),
                    arguments: field("arguments"),
                });
            }
            // An item nothing records would vanish from the block log and the
            // next request; see docs/hosted-tools.md.
            other => out.push(StreamEvent::Error(StreamError::new(
                StreamErrorKind::Protocol,
                format!("the response carried a `{other}` output item, which this client cannot record"),
            ))),
        }
    }

    /// Emit the held tool calls and `Done`. A call without a name or call id
    /// fails the response instead.
    fn finish(&mut self, stop_reason: &str, out: &mut Vec<StreamEvent>) {
        let calls = std::mem::take(&mut self.tool_calls);
        if let Some(bad) = calls.iter().find(|c| c.name.is_empty() || c.call_id.is_empty()) {
            out.push(StreamEvent::Error(StreamError::new(
                StreamErrorKind::Protocol,
                format!("a function_call arrived without a name or call_id: {bad:?}"),
            )));
            return;
        }
        for call in calls {
            let input = if call.arguments.trim().is_empty() {
                Ok(Value::Object(serde_json::Map::new()))
            } else {
                serde_json::from_str(&call.arguments)
            };
            out.push(match input {
                Ok(input) => StreamEvent::ToolUse { id: call.call_id, name: call.name, input, signature: None },
                Err(e) => StreamEvent::ToolUseInvalid {
                    id: call.call_id,
                    name: call.name,
                    arguments: call.arguments,
                    error: e.to_string(),
                },
            });
        }
        let (input_tokens, output_tokens, extra) = self.usage_counts().unwrap_or((None, None, None));
        out.push(StreamEvent::Done { stop_reason: Some(stop_reason.to_string()), input_tokens, output_tokens, extra });
        self.ended = true;
    }

    fn open(&mut self, phase: Phase, out: &mut Vec<StreamEvent>) {
        self.close_open(out);
        out.push(match phase {
            Phase::Thinking => StreamEvent::ThinkingStart,
            Phase::Text => StreamEvent::TextStart,
            Phase::None => return,
        });
        self.phase = phase;
    }

    fn close_open(&mut self, out: &mut Vec<StreamEvent>) {
        match std::mem::take(&mut self.phase) {
            Phase::Thinking => out.push(StreamEvent::ThinkingEnd { signature: None }),
            Phase::Text => out.push(StreamEvent::TextEnd),
            Phase::None => {}
        }
        self.summary_index = None;
    }
}

/// The most distinct first-sight keys kept per category for the life of the
/// process. Once a category is full, a new key in it is neither remembered
/// nor logged, so a wire that sends unbounded distinct values cannot grow
/// the store without bound. Categories (`what`) are the fixed string
/// literals the call sites pass, and each holds its own bounded set, so one
/// noisy category cannot silence another.
const FIRST_SIGHT_LIMIT: usize = 64;

/// One first-sight key: backend, model, and the value seen.
type FirstSightKey = (String, String, String);

/// Remember `key` in `seen` and say whether this call is its first sight. A
/// known key is never a first sight; a full set drops a new key quietly.
fn remember_first_sight(seen: &mut std::collections::HashSet<FirstSightKey>, key: FirstSightKey) -> bool {
    if seen.contains(&key) {
        return false;
    }
    if seen.len() >= FIRST_SIGHT_LIMIT {
        return false;
    }
    seen.insert(key)
}

/// An event type as the log shows it. The wire chooses the string, so cap it
/// and escape control characters before logging or deduping on it.
fn sanitized_event_type(kind: &str) -> String {
    const LIMIT: usize = 64;
    let mut bounded = String::new();
    for (n, ch) in kind.chars().enumerate() {
        if n >= LIMIT {
            bounded.push_str("...");
            break;
        }
        bounded.extend(ch.escape_default());
    }
    bounded
}

/// Reasoning items the API took out of the request, counted by its reason
/// (`prefix_mismatch`, `model_mismatch`, `turn_boundary`, ...).
fn removed_reasoning(response: &Value) -> std::collections::BTreeMap<String, usize> {
    let mut counts = std::collections::BTreeMap::new();
    for change in response.get("input_transformations").and_then(Value::as_array).into_iter().flatten() {
        if change["type"] == "reasoning" && change["action"] == "removed" {
            *counts.entry(change["reason"].as_str().unwrap_or("unstated").to_string()).or_default() += 1;
        }
    }
    counts
}

fn item_type(event: &Value) -> &str {
    event.pointer("/item/type").and_then(Value::as_str).unwrap_or("")
}

fn delta(event: &Value) -> String {
    event.get("delta").and_then(Value::as_str).unwrap_or("").to_string()
}

/// The [`StreamErrorKind`] for a Responses error `code` (or `type`).
///
/// A spent ChatGPT plan is [`StreamErrorKind::Billing`] so it is not retried;
/// plan capacity that is briefly unavailable is
/// [`StreamErrorKind::Overloaded`] so it is.
pub fn error_kind(code: &str) -> StreamErrorKind {
    match code {
        "subscription_sharing_usage_limit_exceeded" | "insufficient_quota" | "billing_error" => StreamErrorKind::Billing,
        "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable" | "server_is_overloaded"
        | "overloaded_error" => StreamErrorKind::Overloaded,
        "subscription_sharing_user_not_eligible"
        | "subscription_sharing_invalid_user"
        | "chatpass_v2_scope_not_authorized"
        | "chatpass_v2_invalid_authorization_context"
        | "invalid_api_key"
        | "authentication_error"
        | "permission_error" => StreamErrorKind::Auth,
        "subscription_sharing_unsupported_capability"
        | "subscription_sharing_route_not_supported"
        | "invalid_request_error"
        | "invalid_prompt" => StreamErrorKind::InvalidRequest,
        "context_length_exceeded" => StreamErrorKind::ContextFull,
        "rate_limit_exceeded" | "rate_limit_error" => StreamErrorKind::RateLimited,
        "server_error" | "internal_error" => StreamErrorKind::ServerError,
        other => StreamErrorKind::Unknown(other.to_string()),
    }
}

/// A [`StreamError`] from a Responses error object `{code, message, param}`.
pub fn error_from(error: &Value) -> StreamError {
    let field = |name| error.get(name).and_then(Value::as_str);
    let code = field("code").or_else(|| field("type")).unwrap_or("error");
    let mut message = match field("message") {
        Some(message) => message.to_string(),
        None if error.is_null() => "the response failed without saying why".to_string(),
        None => error.to_string(),
    };
    if let Some(param) = field("param") {
        message = format!("{message} (param: {param})");
    }
    StreamError::new(error_kind(code), with_guidance(code, message))
}

/// `message` with the next step a player can take for a plan error.
pub fn with_guidance(code: &str, message: String) -> String {
    match code {
        "subscription_sharing_usage_limit_exceeded" => {
            format!("{message}; the ChatGPT plan's usage limit is reached, see {PLAN_USAGE_URL}")
        }
        "subscription_sharing_user_not_eligible" => {
            format!("{message}; plan usage needs a ChatGPT Plus or Pro subscription")
        }
        _ => message,
    }
}

/// The events for a `web_search_call` item, the call and its answer at
/// once: a hosted call carrying the item, which the next request replays,
/// then a result naming the query and each source for people and other
/// dialects. A call that did not complete is an error result.
fn web_search_call(item: &Value, out: &mut Vec<StreamEvent>) {
    let id = item.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
    let action = item.get("action").cloned().unwrap_or_else(|| Value::Object(Default::default()));
    let raw = ProviderRaw { dialect: RESPONSES_DIALECT.into(), block: item.clone() };
    let status = item.get("status").and_then(Value::as_str).unwrap_or("unknown");
    let (content, is_error) = if status == "completed" {
        let query = action.get("query").and_then(Value::as_str).unwrap_or_default();
        let mut lines = vec![format!("searched: {query}")];
        for source in action.get("sources").and_then(Value::as_array).into_iter().flatten() {
            if let Some(url) = source.get("url").and_then(Value::as_str) {
                lines.push(format!("<{url}>"));
            }
        }
        (lines.join("\n"), false)
    } else {
        (format!("web_search error: the search ended {status}"), true)
    };
    out.push(StreamEvent::HostedCall { id: id.clone(), name: "web_search".into(), input: action, raw: raw.clone() });
    out.push(StreamEvent::HostedResult { call_id: id, name: "web_search".into(), content, is_error, raw });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(events: Vec<Value>) -> Vec<StreamEvent> {
        let mut machine = StateMachine::new();
        let mut out: Vec<StreamEvent> = events.into_iter().flat_map(|e| machine.step(e)).collect();
        out.extend(machine.end_of_stream(None));
        out
    }

    fn usage() -> Value {
        json!({
            "input_tokens": 100,
            "input_tokens_details": { "cached_tokens": 60 },
            "output_tokens": 20,
            "output_tokens_details": { "reasoning_tokens": 8 },
        })
    }

    fn completed() -> Value {
        json!({ "type": "response.completed", "response": { "status": "completed", "usage": usage() } })
    }


    /// A `web_search_call` item is the call and its answer at once: it
    /// decodes to a hosted call carrying the item, then a result whose
    /// summary names the query and each source. A message's `url_citation`
    /// annotations ride on its text, and `tool_usage` bills the searches.
    ///
    /// Falsified by the item failing the response, the sources missing from
    /// the summary, the citations dropped, or the count not reaching usage.
    #[test]
    fn a_web_search_call_decodes_to_a_hosted_call_and_its_result() {
        let item = json!({
            "id": "ws_1", "type": "web_search_call", "status": "completed",
            "action": { "type": "search", "query": "latest rust", "sources": [
                { "type": "url", "url": "https://blog.rust-lang.org/a" },
                { "type": "url", "url": "https://blog.rust-lang.org/b" },
            ] },
        });
        let annotation = json!({ "type": "url_citation", "start_index": 0, "end_index": 4, "title": "A", "url": "https://blog.rust-lang.org/a" });
        let events = run(vec![
            json!({ "type": "response.output_item.added", "item": { "id": "ws_1", "type": "web_search_call", "status": "in_progress" } }),
            json!({ "type": "response.output_item.done", "item": item }),
            json!({ "type": "response.output_item.added", "item": { "type": "message", "role": "assistant", "content": [] } }),
            json!({ "type": "response.output_text.delta", "delta": "Rust" }),
            json!({ "type": "response.output_item.done", "item": { "type": "message", "role": "assistant",
                "content": [{ "type": "output_text", "text": "Rust", "annotations": [annotation] }] } }),
            json!({ "type": "response.completed", "response": { "status": "completed", "usage": usage(),
                "tool_usage": { "web_search": { "num_requests": 1 }, "image_gen": { "total_tokens": 0 } } } }),
        ]);
        let call = events.iter().position(|e| matches!(e, StreamEvent::HostedCall { id, name, input, raw }
            if id == "ws_1" && name == "web_search" && input["query"] == "latest rust" && raw.block == item && raw.dialect == RESPONSES_DIALECT));
        let result = events.iter().position(|e| matches!(e, StreamEvent::HostedResult { call_id, is_error: false, content, .. }
            if call_id == "ws_1" && content.contains("latest rust") && content.contains("https://blog.rust-lang.org/b")));
        let cited = events.iter().position(|e| matches!(e, StreamEvent::TextCitations(raw) if raw.block == json!({ "annotations": [annotation] })));
        let text_end = events.iter().position(|e| matches!(e, StreamEvent::TextEnd));
        assert!(call < result && result.is_some() && cited.is_some() && cited < text_end, "{events:?}");
        let Some(StreamEvent::Done { extra: Some(extra), .. }) = events.iter().find(|e| matches!(e, StreamEvent::Done { .. })) else { panic!("{events:?}") };
        assert_eq!(extra.hosted_tool_uses(), vec![("web_search", 1)], "{extra:?}");
    }

    /// The `phase` on a message rides on its text, so the next request can
    /// put it back. A message with neither phase nor citations records nothing.
    #[test]
    fn a_message_phase_rides_on_its_text() {
        let message = |phase: Option<&str>| {
            let mut item = json!({ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "hi", "annotations": [] }] });
            if let Some(phase) = phase { item["phase"] = json!(phase) }
            run(vec![
                json!({ "type": "response.output_item.added", "item": { "type": "message" } }),
                json!({ "type": "response.output_text.delta", "delta": "hi" }),
                json!({ "type": "response.output_item.done", "item": item }),
                completed(),
            ])
        };
        let noted = message(Some("commentary"));
        assert!(matches!(&noted[2], StreamEvent::TextCitations(raw)
            if raw.block == json!({ "phase": "commentary", "annotations": [] }) && raw.dialect == RESPONSES_DIALECT), "{noted:?}");
        assert_eq!(noted[3], StreamEvent::TextEnd);
        assert!(!message(None).iter().any(|e| matches!(e, StreamEvent::TextCitations(_))));
    }

    /// Reasoning the API took out of the request is counted by its reason.
    #[test]
    fn removed_reasoning_is_counted_by_reason() {
        let response = json!({ "input_transformations": [
            { "type": "reasoning", "action": "removed", "reason": "prefix_mismatch", "id": "rs_1" },
            { "type": "reasoning", "action": "removed", "reason": "prefix_mismatch", "id": "rs_2" },
            { "type": "reasoning", "action": "removed", "reason": "model_mismatch", "id": "rs_3" },
            { "type": "image", "action": "compressed" },
        ] });
        assert_eq!(removed_reasoning(&response), [("model_mismatch".to_string(), 1), ("prefix_mismatch".to_string(), 2)].into());
        assert!(removed_reasoning(&json!({})).is_empty());
    }

    /// A search the provider could not finish is an error result.
    #[test]
    fn a_failed_web_search_call_is_an_error_result() {
        let events = run(vec![
            json!({ "type": "response.output_item.done", "item": { "id": "ws_2", "type": "web_search_call", "status": "failed", "action": { "type": "search", "query": "q" } } }),
            completed(),
        ]);
        assert!(events.iter().any(|e| matches!(e, StreamEvent::HostedResult { is_error: true, content, .. } if content.contains("failed"))), "{events:?}");
    }
    /// A `phase` the server puts on a message item is logged once per
    /// backend, model and value, under `llm.server_phase`, with no message
    /// text. It tells whether the route emits `phase` at all.
    ///
    /// Falsified by no log for a message with a phase, a repeat that logs
    /// again, text in the log, or a log for a message without one.
    #[test]
    fn a_server_phase_is_logged_once_per_value() {
        let (log, _guard) = crate::test_logs::capture_logs();
        let message = |phase: Option<&str>| {
            let mut item = json!({ "type": "message", "content": [{ "type": "output_text", "text": "SECRET-WORDS" }] });
            if let Some(phase) = phase {
                item["phase"] = json!(phase);
            }
            json!({ "type": "response.output_item.done", "item": item })
        };
        let drive = |backend: &str, model: &str, phase: Option<&str>| {
            let mut machine = StateMachine::new().observed_as(backend, model);
            machine.step(message(phase));
        };
        drive("phase-b", "phase-m", None);
        assert!(!log.text().contains("llm.server_phase"), "no phase, no log: {}", log.text());
        drive("phase-b", "phase-m", Some("commentary"));
        let first = log.text();
        assert_eq!(first.matches("llm.server_phase").count(), 1, "{first}");
        for expected in ["commentary", "phase-b", "phase-m"] {
            assert!(first.contains(expected), "{expected} missing from: {first}");
        }
        assert!(!first.contains("SECRET-WORDS"), "no message text: {first}");
        drive("phase-b", "phase-m", Some("commentary"));
        assert_eq!(log.text().matches("llm.server_phase").count(), 1, "a repeat is not logged again");
        drive("phase-b", "phase-m", Some("final_answer"));
        drive("phase-b", "phase-other", Some("commentary"));
        assert_eq!(log.text().matches("llm.server_phase").count(), 3, "a new value or model logs");
    }

    /// A metadata event with content is logged, since the server may say what
    /// it saw there; an empty one, which every response opens with, is not.
    #[test]
    fn server_metadata_with_content_is_logged_and_an_empty_one_is_not() {
        let (log, _guard) = crate::test_logs::capture_logs();
        run(vec![json!({ "type": "codex.response.metadata", "metadata": {} }), completed()]);
        assert!(!log.text().contains("server metadata"), "an empty event logs nothing");

        run(vec![
            json!({ "type": "response.metadata", "metadata": {
                "openai_chatgpt_moderation_metadata": { "presentation": "inline" },
                "openai_verification_recommendation": ["trusted_access_for_cyber"] } }),
            completed(),
        ]);
        let logged = log.text();
        for expected in ["server metadata", "openai_chatgpt_moderation_metadata", "trusted_access_for_cyber"] {
            assert!(logged.contains(expected), "{expected} missing from: {logged}");
        }
    }

    /// Reasoning, then text, then a tool call: each item is bracketed, the
    /// reasoning keeps its encrypted content, the summary parts are joined,
    /// and the tool call follows the closed blocks with the usage on `Done`.
    ///
    /// Falsified by a missing bracket, a lost signature, or a tool call
    /// emitted before the response completed.
    #[test]
    fn a_full_response_maps_to_bracketed_events() {
        let events = vec![
            json!({ "type": "response.created", "response": {} }),
            json!({ "type": "response.output_item.added", "item": { "type": "reasoning", "id": "rs_1" } }),
            json!({ "type": "response.reasoning_summary_text.delta", "summary_index": 0, "delta": "plan" }),
            json!({ "type": "response.reasoning_summary_text.delta", "summary_index": 1, "delta": "more" }),
            json!({ "type": "response.output_item.done", "item": { "type": "reasoning", "id": "rs_1", "encrypted_content": "ENC" } }),
            json!({ "type": "response.output_item.added", "item": { "type": "message", "id": "msg_1" } }),
            json!({ "type": "response.output_text.delta", "delta": "Hello" }),
            json!({ "type": "response.output_item.done", "item": { "type": "message", "id": "msg_1" } }),
            json!({ "type": "response.output_item.added", "item": { "type": "function_call", "id": "fc_1" } }),
            json!({ "type": "response.function_call_arguments.delta", "delta": "{\"a\"" }),
            json!({ "type": "response.output_item.done", "item": { "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "ls", "arguments": "{\"a\":1}" } }),
            json!({ "type": "response.metadata" }),
            completed(),
        ];
        assert_eq!(
            run(events),
            vec![
                StreamEvent::ThinkingStart,
                StreamEvent::ThinkingDelta("plan".into()),
                StreamEvent::ThinkingDelta("\n\n".into()),
                StreamEvent::ThinkingDelta("more".into()),
                StreamEvent::ThinkingEnd { signature: Some(format!("{REASONING_SIGNATURE_PREFIX}ENC")) },
                StreamEvent::TextStart,
                StreamEvent::TextDelta("Hello".into()),
                StreamEvent::TextEnd,
                StreamEvent::ToolUse { id: "call_1".into(), name: "ls".into(), input: json!({ "a": 1 }), signature: None },
                StreamEvent::Done {
                    stop_reason: Some("tool_calls".into()),
                    input_tokens: Some(100),
                    output_tokens: Some(20),
                    extra: Some(UsageExtra::OpenAiCompat(OpenAiCompatUsageExtra {
                        prompt_cache_hit_tokens: 60,
                        prompt_cache_miss_tokens: 40,
                        reasoning_tokens: 8,
                        prompt_cache_write_tokens: 0, ..Default::default()
                    })),
                },
            ]
        );
    }

    /// A cache write is counted, and the miss is what was neither read nor
    /// written: OpenAI's ordinary input is `input - cached - write`.
    ///
    /// Falsified by a write left at 0, or a miss that still holds the write.
    #[test]
    fn cache_writes_are_counted_apart_from_misses() {
        let usage = json!({
            "input_tokens": 1000,
            "input_tokens_details": { "cached_tokens": 600, "cache_write_tokens": 300 },
            "output_tokens": 5,
        });
        let out = run(vec![json!({ "type": "response.completed", "response": { "usage": usage } })]);
        let Some(StreamEvent::Done { extra: Some(UsageExtra::OpenAiCompat(extra)), .. }) = out.last() else { panic!("{out:?}") };
        assert_eq!(
            (extra.prompt_cache_hit_tokens, extra.prompt_cache_write_tokens, extra.prompt_cache_miss_tokens),
            (600, 300, 100)
        );
    }

    /// A reasoning item with no summary still yields a block carrying its
    /// encrypted content.
    #[test]
    fn a_silent_reasoning_item_keeps_its_signature() {
        let out = run(vec![
            json!({ "type": "response.output_item.done", "item": { "type": "reasoning", "encrypted_content": "E" } }),
            completed(),
        ]);
        assert_eq!(out[..2], [
            StreamEvent::ThinkingStart,
            StreamEvent::ThinkingEnd { signature: Some(format!("{REASONING_SIGNATURE_PREFIX}E")) },
        ]);
    }

    /// A spent plan fails the response as billing, so it is not retried, and
    /// the message says where to look. Tool calls before it do not run.
    #[test]
    fn a_spent_plan_is_a_billing_error_with_guidance() {
        let out = run(vec![
            json!({ "type": "response.output_item.done", "item": { "type": "function_call", "call_id": "c", "name": "n", "arguments": "{}" } }),
            json!({ "type": "response.failed", "response": { "error": { "code": "subscription_sharing_usage_limit_exceeded", "message": "limit" } } }),
        ]);
        let [StreamEvent::Error(error)] = out.as_slice() else { panic!("{out:?}") };
        assert_eq!(error.kind, StreamErrorKind::Billing);
        assert!(error.message.contains(PLAN_USAGE_URL), "{}", error.message);
    }

    /// A stream that closes before a terminal event is truncated and runs no
    /// tool calls; an open text block is closed first.
    #[test]
    fn end_of_stream_without_completion_is_truncated() {
        let out = run(vec![
            json!({ "type": "response.output_item.added", "item": { "type": "message" } }),
            json!({ "type": "response.output_text.delta", "delta": "par" }),
        ]);
        assert_eq!(out[..3], [StreamEvent::TextStart, StreamEvent::TextDelta("par".into()), StreamEvent::TextEnd]);
        assert!(matches!(&out[3], StreamEvent::Error(e) if e.kind == StreamErrorKind::Truncated("no_response_completed".into())), "{out:?}");
    }

    /// A transport close detail rides in the truncation message, so a server
    /// close frame is told from a dropped socket in the log and the error
    /// block.
    ///
    /// Falsified by a message that drops the detail or changes the kind.
    #[test]
    fn a_close_detail_rides_in_the_truncation_message() {
        let mut machine = StateMachine::new();
        let out = machine.end_of_stream(Some("WebSocket closed with code 1011 (internal error)"));
        let [StreamEvent::Error(error)] = out.as_slice() else { panic!("{out:?}") };
        assert_eq!(error.kind, StreamErrorKind::Truncated("no_response_completed".into()));
        assert_eq!(
            error.message,
            "the stream ended before response.completed (WebSocket closed with code 1011 (internal error))"
        );
        assert!(error.transport_eof, "a close before completion is a transport end");
    }

    /// A provider's own `response.incomplete` reason is not transport
    /// provenance, even when its text is `no_response_completed`: only
    /// `end_of_stream` sets `transport_eof`, so the runtime will not resend
    /// a reply the provider itself declared incomplete.
    ///
    /// Falsified by an incomplete reason carrying `transport_eof`.
    #[test]
    fn an_explicit_incomplete_reason_is_not_a_transport_eof() {
        let out = run(vec![json!({
            "type": "response.incomplete",
            "response": { "incomplete_details": { "reason": "no_response_completed" } }
        })]);
        let [StreamEvent::Error(error)] = out.as_slice() else { panic!("{out:?}") };
        assert_eq!(error.kind, StreamErrorKind::Truncated("no_response_completed".into()));
        assert!(!error.transport_eof, "a provider reason never claims transport provenance");
    }

    /// An event type on the wire is bounded and escaped before it is logged
    /// or deduped on: control characters cannot forge log lines and a huge
    /// type cannot grow the log or the key.
    ///
    /// Falsified by an unescaped control character or an unbounded type.
    #[test]
    fn an_unknown_event_type_is_sanitized_before_logging() {
        let (log, _guard) = crate::test_logs::capture_logs();
        let mut machine = StateMachine::new().observed_as("backend-under-test", "sanitized-event-model");
        let hostile = format!("evil\nforged\u{7}{}", "x".repeat(128));
        assert!(machine.step(json!({ "type": hostile })).is_empty());
        let text = log.text();
        assert!(!text.contains("evil\nforged"), "a newline must be escaped: {text}");
        assert!(text.contains("evil\\nforged\\u{7}"), "{text}");
        assert!(text.contains("..."), "a long type is capped: {text}");
        assert!(!text.contains(&"x".repeat(80)), "the capped type is bounded: {text}");
    }

    /// The first-sight dedup set is capped per category: past the limit no
    /// new key is remembered or reported, and another category starts with
    /// its own fresh budget.
    ///
    /// Falsified by the set taking more than the limit or reporting new keys
    /// after it is full.
    #[test]
    fn the_first_sight_set_stays_bounded() {
        let mut seen = std::collections::HashSet::new();
        let mut first_sights = 0;
        for i in 0..FIRST_SIGHT_LIMIT + 32 {
            let key = (String::new(), String::new(), format!("type-{i}"));
            if remember_first_sight(&mut seen, key) {
                first_sights += 1;
            }
        }
        assert_eq!(first_sights, FIRST_SIGHT_LIMIT, "only the first limit-many keys are new");
        assert_eq!(seen.len(), FIRST_SIGHT_LIMIT, "the set never grows past the limit");
        assert!(!remember_first_sight(&mut seen, (String::new(), String::new(), "type-0".into())), "a known key is never new again");
        assert!(!remember_first_sight(&mut seen, (String::new(), String::new(), "late-key".into())), "a new key is dropped once full");
        // A second category holds its own set, so a full first one cannot
        // silence it.
        let mut other = std::collections::HashSet::new();
        assert!(remember_first_sight(&mut other, (String::new(), String::new(), "late-key".into())));
    }

    /// An event type this client does not handle is named in the log, once,
    /// so a terminal event under an unfamiliar name is not confused with a
    /// dropped connection.
    ///
    /// Falsified by an unknown type logged twice or not at all.
    #[test]
    fn an_unknown_event_type_is_named_in_the_log_once() {
        let (log, _guard) = crate::test_logs::capture_logs();
        let mut machine = StateMachine::new().observed_as("backend-under-test", "unknown-event-model");
        let event = json!({ "type": "response.some_unhandled_event" });
        assert!(machine.step(event.clone()).is_empty());
        assert!(machine.step(event).is_empty());
        let text = log.text();
        assert_eq!(text.matches("response.some_unhandled_event").count(), 1, "{text}");
        assert!(text.contains("llm.stream_event_unknown"), "{text}");
    }

    /// The output limit completes the response as `max_tokens`; a content
    /// filter fails it.
    #[test]
    fn incomplete_responses_map_by_reason() {
        let out = run(vec![json!({ "type": "response.incomplete", "response": { "incomplete_details": { "reason": "max_output_tokens" } } })]);
        assert!(matches!(&out[0], StreamEvent::Done { stop_reason: Some(r), .. } if r == "max_tokens"), "{out:?}");
        let out = run(vec![json!({ "type": "response.incomplete", "response": { "incomplete_details": { "reason": "content_filter" } } })]);
        assert!(matches!(&out[0], StreamEvent::Error(e) if e.kind == StreamErrorKind::ContentFilter), "{out:?}");
    }

    /// Arguments that do not parse become `ToolUseInvalid`.
    #[test]
    fn unparseable_arguments_are_an_invalid_tool_use() {
        let out = run(vec![
            json!({ "type": "response.output_item.done", "item": { "type": "function_call", "call_id": "c", "name": "n", "arguments": "{\"a\":" } }),
            completed(),
        ]);
        assert!(matches!(&out[0], StreamEvent::ToolUseInvalid { id, .. } if id == "c"), "{out:?}");
    }

    /// An output item this decoder cannot record (a provider-run
    /// `image_generation_call`) fails the response as a protocol error naming the
    /// item type, and the tool calls before it do not run.
    ///
    /// Falsified by a `Done` after the item, a non-protocol kind, or a
    /// message that does not name the type.
    #[test]
    fn an_unrecorded_output_item_fails_the_response() {
        let out = run(vec![
            json!({ "type": "response.output_item.done", "item": { "type": "function_call", "call_id": "c", "name": "n", "arguments": "{}" } }),
            json!({ "type": "response.output_item.added", "item": { "type": "image_generation_call", "id": "ig_1" } }),
            json!({ "type": "response.output_item.done", "item": { "type": "image_generation_call", "id": "ig_1", "status": "completed" } }),
            completed(),
        ]);
        let [StreamEvent::Error(error)] = out.as_slice() else { panic!("{out:?}") };
        assert_eq!(error.kind, StreamErrorKind::Protocol);
        assert!(error.message.contains("image_generation_call"), "{}", error.message);
    }

    /// A failure with no error object still says something readable.
    #[test]
    fn a_bare_failure_has_a_message() {
        let out = run(vec![json!({ "type": "response.failed", "response": {} })]);
        assert!(matches!(&out[0], StreamEvent::Error(e) if e.message == "the response failed without saying why"), "{out:?}");
    }

    /// A top-level `error` event fails the stream with its code's kind.
    #[test]
    fn an_error_event_fails_the_stream() {
        let out = run(vec![json!({ "type": "error", "code": "subscription_sharing_usage_unavailable", "message": "busy" })]);
        assert!(matches!(&out[0], StreamEvent::Error(e) if e.kind == StreamErrorKind::Overloaded), "{out:?}");
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn a_full_context_failure_is_context_full() {
        let out = run(vec![json!({ "type": "response.failed", "response": { "error": { "code": "context_length_exceeded", "message": "too long" } } })]);
        let Some(StreamEvent::Error(error)) = out.first() else { panic!("{out:?}") };
        let error = crate::llm::LlmError::from(error.clone());
        assert!(matches!(error, crate::llm::LlmError::ContextFull(_)), "{error:?}");
    }
}
