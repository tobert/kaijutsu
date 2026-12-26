//! Gemini SSE → kaijutsu [`StreamEvent`] state machine.

use super::build::GEMINI_SIG_PREFIX;
use super::sse::GeminiSseEvent;
use super::types::{GenerateContentResponse, UsageMetadata};
use crate::llm::stream::{
    FinishReason, GeminiUsageExtra, SpentUsage, StreamError, StreamErrorKind, StreamEvent,
    UsageExtra,
};
use crate::llm::{ProviderRaw, GEMINI_DIALECT};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenBlock {
    Thinking,
    Text,
}

/// State machine converting [`GeminiSseEvent`]s into [`StreamEvent`]s.
#[derive(Debug, Default)]
pub struct StateMachine {
    open: Option<OpenBlock>,
    pending_thinking_signature: Option<String>,
    /// A signature an empty text part sent after its text, emitted once the
    /// text (and the citations that arrive with it) closes.
    trailing_text_signature: Option<String>,
    usage: UsageMetadata,
    finish_reason: Option<String>,
    finish_message: Option<String>,
    next_call_seq: u64,
    terminated: bool,
    /// Each search call's queries, by call id, for its result's summary.
    searches: std::collections::HashMap<String, Vec<String>>,
    /// Calls each hosted tool made, for billing.
    hosted_uses: std::collections::BTreeMap<String, u64>,
    /// The last call no response has answered: a response without a wire
    /// id answers it.
    unanswered: Option<String>,
}

/// The kaijutsu name of a server-side tool type this client records.
fn hosted_name(tool_type: &str) -> Option<&'static str> {
    match tool_type {
        "GOOGLE_SEARCH_WEB" => Some("web_search"),
        _ => None,
    }
}

/// A server-side tool part as the next request sends it back: the part's
/// own field and its signature, unprefixed.
fn hosted_part(field: &str, value: &Value, signature: Option<&str>) -> ProviderRaw {
    let mut block = json!({ field: value });
    if let Some(signature) = signature {
        block["thoughtSignature"] = Value::String(signature.to_string());
    }
    ProviderRaw { dialect: GEMINI_DIALECT.into(), block }
}

impl StateMachine {
    pub fn new() -> Self {
        Self::default()
    }

    fn close_open(&mut self, out: &mut Vec<StreamEvent>) {
        match self.open.take() {
            Some(OpenBlock::Thinking) => {
                out.push(StreamEvent::ThinkingEnd {
                    signature: self.pending_thinking_signature.take(),
                });
            }
            Some(OpenBlock::Text) => {
                out.push(StreamEvent::TextEnd);
                if let Some(signature) = self.trailing_text_signature.take() {
                    out.push(StreamEvent::ThinkingStart);
                    out.push(StreamEvent::ThinkingEnd { signature: Some(signature) });
                }
            }
            None => {}
        }
    }

    fn ensure_thinking(&mut self, out: &mut Vec<StreamEvent>) {
        if self.open == Some(OpenBlock::Thinking) {
            return;
        }
        self.close_open(out);
        out.push(StreamEvent::ThinkingStart);
        self.open = Some(OpenBlock::Thinking);
    }

    fn ensure_text(&mut self, out: &mut Vec<StreamEvent>) {
        if self.open == Some(OpenBlock::Text) {
            return;
        }
        self.close_open(out);
        out.push(StreamEvent::TextStart);
        self.open = Some(OpenBlock::Text);
    }

    fn usage_extra(&self) -> Option<UsageExtra> {
        Some(UsageExtra::Gemini(GeminiUsageExtra {
            hosted_tool_uses: self.hosted_uses.clone(),
            cached_content_tokens: self.usage.cached_content_token_count.unwrap_or(0),
            thoughts_tokens: self.usage.thoughts_token_count.unwrap_or(0),
            tool_use_prompt_tokens: self.usage.tool_use_prompt_token_count.unwrap_or(0),
        }))
    }

    pub(super) fn spent_usage(&self) -> Option<SpentUsage> {
        if self.usage.prompt_token_count.is_none() && self.usage.candidates_token_count.is_none() {
            return None;
        }
        Some(SpentUsage {
            input_tokens: self.usage.prompt_token_count,
            output_tokens: self.usage.candidates_token_count,
            extra: self.usage_extra(),
        })
    }

    fn alloc_call_id(&mut self, wire_id: Option<String>) -> String {
        if let Some(id) = wire_id.filter(|s| !s.is_empty()) {
            return id;
        }
        self.next_call_seq += 1;
        format!("gemini_call_{}", self.next_call_seq)
    }

    /// End the response with `error`, closing what is open.
    fn fail(&mut self, mut error: StreamError, out: &mut Vec<StreamEvent>) {
        self.close_open(out);
        if let Some(spent) = self.spent_usage() {
            error = error.with_usage(spent);
        }
        self.terminated = true;
        out.push(StreamEvent::Error(error));
    }

    #[allow(clippy::result_large_err)] // StreamError is the shared LLM stream error type
    fn tool_type(part: &Value) -> Result<&'static str, StreamError> {
        let tool_type = part.get("toolType").and_then(Value::as_str).unwrap_or("");
        hosted_name(tool_type).ok_or_else(|| {
            StreamError::new(StreamErrorKind::Protocol, format!("the response ran the server-side tool `{tool_type}`, which this client cannot record"))
        })
    }

    /// A `toolCall` part: a hosted call, its queries kept for the result and
    /// counted for billing (one search per query).
    #[allow(clippy::result_large_err)] // StreamError is the shared LLM stream error type
    fn hosted_call(&mut self, call: &Value, signature: Option<&str>, out: &mut Vec<StreamEvent>) -> Result<(), StreamError> {
        let name = Self::tool_type(call)?;
        self.close_open(out);
        let id = self.alloc_call_id(call.get("id").and_then(Value::as_str).map(str::to_string));
        let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
        let queries: Vec<String> = args
            .get("queries")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|q| q.as_str().map(str::to_string))
            .collect();
        *self.hosted_uses.entry(name.to_string()).or_default() += queries.len().max(1) as u64;
        self.searches.insert(id.clone(), queries);
        self.unanswered = Some(id.clone());
        out.push(StreamEvent::HostedCall { id, name: name.into(), input: args, raw: hosted_part("toolCall", call, signature) });
        Ok(())
    }

    /// A `toolResponse` part: the result of the call with its id, summarized
    /// by the queries it ran; the sources arrive later as grounding.
    #[allow(clippy::result_large_err)] // StreamError is the shared LLM stream error type
    fn hosted_response(&mut self, response: &Value, signature: Option<&str>, out: &mut Vec<StreamEvent>) -> Result<(), StreamError> {
        let name = Self::tool_type(response)?;
        self.close_open(out);
        let id = match response.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()) {
            Some(id) => id.to_string(),
            None => self.unanswered.clone().unwrap_or_default(),
        };
        if self.unanswered.as_deref() == Some(id.as_str()) {
            self.unanswered = None;
        }
        let Some(queries) = self.searches.get(&id) else {
            return Err(StreamError::new(StreamErrorKind::Protocol, format!("a `toolResponse` answers call `{id}`, which this response did not make")));
        };
        let error = response.pointer("/response/error").filter(|e| !e.is_null());
        let (content, is_error) = match error {
            Some(error) => (format!("{name} error: {error}"), true),
            None => (format!("searched: {}", queries.join("; ")), false),
        };
        out.push(StreamEvent::HostedResult { call_id: id, name: name.into(), content, is_error, raw: hosted_part("toolResponse", response, signature) });
        Ok(())
    }

    /// Process one decoded SSE event.
    pub fn step(&mut self, event: GeminiSseEvent) -> Vec<StreamEvent> {
        if self.terminated {
            return Vec::new();
        }
        let mut out = Vec::new();
        match event {
            GeminiSseEvent::Error(mut err) => {
                self.close_open(&mut out);
                if err.usage.is_none()
                    && let Some(spent) = self.spent_usage()
                {
                    err = err.with_usage(spent);
                }
                self.terminated = true;
                out.push(StreamEvent::Error(err));
            }
            GeminiSseEvent::Chunk(chunk) => {
                self.handle_chunk(chunk, &mut out);
            }
        }
        out
    }

    fn handle_chunk(&mut self, chunk: GenerateContentResponse, out: &mut Vec<StreamEvent>) {
        if let Some(u) = chunk.usage_metadata {
            self.usage = u;
        }

        if let Some(fb) = chunk.prompt_feedback
            && let Some(reason) = fb.block_reason
        {
            self.close_open(out);
            self.terminated = true;
            let msg = fb
                .block_reason_message
                .unwrap_or_else(|| format!("prompt blocked: {reason}"));
            let mut err = StreamError::new(StreamErrorKind::ContentFilter, msg);
            if let Some(spent) = self.spent_usage() {
                err = err.with_usage(spent);
            }
            out.push(StreamEvent::Error(err));
            return;
        }

        let Some(candidate) = chunk.candidates.into_iter().next() else {
            return;
        };

        if let Some(content) = candidate.content {
            for part in content.parts {
                if let Some(field) = part.unknown.keys().next() {
                    self.fail(StreamError::new(
                        StreamErrorKind::Protocol,
                        format!("the response carried a `{field}` part, which this client cannot record"),
                    ), out);
                    return;
                }
                if let Some(call) = &part.tool_call {
                    if let Err(error) = self.hosted_call(call, part.thought_signature.as_deref(), out) {
                        self.fail(error, out);
                        return;
                    }
                    continue;
                }
                if let Some(response) = &part.tool_response {
                    if let Err(error) = self.hosted_response(response, part.thought_signature.as_deref(), out) {
                        self.fail(error, out);
                        return;
                    }
                    continue;
                }
                let sig = part
                    .thought_signature
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("{GEMINI_SIG_PREFIX}{s}"));

                if part.thought == Some(true) {
                    self.ensure_thinking(out);
                    if let Some(text) = part.text
                        && !text.is_empty()
                    {
                        out.push(StreamEvent::ThinkingDelta(text));
                    }
                    if let Some(s) = sig {
                        self.pending_thinking_signature = Some(s);
                    }
                } else if let Some(fc) = part.function_call {
                    self.close_open(out);
                    let id = self.alloc_call_id(fc.id);
                    let input = if fc.args.is_null() {
                        serde_json::json!({})
                    } else {
                        fc.args
                    };
                    out.push(StreamEvent::ToolUse {
                        id,
                        name: fc.name,
                        input,
                        signature: sig,
                    });
                } else if let Some(text) = part.text {
                    if !text.is_empty() {
                        self.ensure_text(out);
                        out.push(StreamEvent::TextDelta(text));
                    } else if let Some(s) = sig {
                        match self.open {
                            Some(OpenBlock::Thinking) => self.pending_thinking_signature = Some(s),
                            Some(OpenBlock::Text) => self.trailing_text_signature = Some(s),
                            None => {
                                out.push(StreamEvent::ThinkingStart);
                                out.push(StreamEvent::ThinkingEnd { signature: Some(s) });
                            }
                        }
                    }
                }
            }
        }

        if let Some(mut grounding) = candidate.grounding_metadata {
            // The rendered suggestions widget also rides on the search's
            // response part; the citations keep the sources and supports.
            if let Some(object) = grounding.as_object_mut() {
                object.remove("searchEntryPoint");
            }
            if self.open == Some(OpenBlock::Text) {
                out.push(StreamEvent::TextCitations(ProviderRaw { dialect: GEMINI_DIALECT.into(), block: grounding }));
            } else {
                tracing::warn!(%grounding, "search grounding arrived with no text open to cite it; not recorded");
            }
        }

        if let Some(reason) = candidate.finish_reason {
            self.finish_reason = Some(reason);
            self.finish_message = candidate.finish_message;
        }
    }

    /// Finalize when the SSE byte stream reaches EOF.
    pub fn finish(&mut self) -> Vec<StreamEvent> {
        if self.terminated {
            return Vec::new();
        }
        self.terminated = true;
        let mut out = Vec::new();
        self.close_open(&mut out);

        match self.finish_reason.as_deref() {
            Some("STOP") => {
                out.push(StreamEvent::Done {
                    stop_reason: Some(FinishReason::EndTurn.as_str().to_string()),
                    input_tokens: self.usage.prompt_token_count,
                    output_tokens: self.usage.candidates_token_count,
                    extra: self.usage_extra(),
                });
            }
            Some("MAX_TOKENS") => {
                out.push(StreamEvent::Done {
                    stop_reason: Some(FinishReason::MaxTokens.as_str().to_string()),
                    input_tokens: self.usage.prompt_token_count,
                    output_tokens: self.usage.candidates_token_count,
                    extra: self.usage_extra(),
                });
            }
            Some(r @ ("SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY")) => {
                let msg = self
                    .finish_message
                    .clone()
                    .unwrap_or_else(|| format!("response blocked by Gemini ({r})"));
                let mut err = StreamError::new(StreamErrorKind::ContentFilter, msg);
                if let Some(spent) = self.spent_usage() {
                    err = err.with_usage(spent);
                }
                out.push(StreamEvent::Error(err));
            }
            Some(other) => {
                let msg = self
                    .finish_message
                    .clone()
                    .unwrap_or_else(|| format!("Gemini stream stopped with reason: {other}"));
                let mut err = StreamError::new(StreamErrorKind::Truncated(other.to_string()), msg);
                if let Some(spent) = self.spent_usage() {
                    err = err.with_usage(spent);
                }
                out.push(StreamEvent::Error(err));
            }
            None => {
                let mut err = StreamError::new(
                    StreamErrorKind::Truncated("no_finish_reason".to_string()),
                    "Gemini stream ended without finishReason",
                )
                .with_transport_eof();
                if let Some(spent) = self.spent_usage() {
                    err = err.with_usage(spent);
                }
                out.push(StreamEvent::Error(err));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::gemini::sse::decode_event;

    fn chunk_event(json: &str) -> GeminiSseEvent {
        let ev = eventsource_stream::Event {
            event: String::new(),
            data: json.to_string(),
            id: String::new(),
            retry: None,
        };
        decode_event(&ev).unwrap().unwrap()
    }

    /// With server-side tool invocations on, a search arrives as signed
    /// `toolCall` and `toolResponse` parts: a hosted call keeping its part
    /// for replay, then a result naming the queries. The grounding on the
    /// last chunk becomes the text's citations, and each query is billed.
    ///
    /// Falsified by a part dropped, a signature missing from the kept part,
    /// the grounding lost, or the queries not counted.
    #[test]
    fn a_google_search_decodes_to_hosted_blocks_and_cited_text() {
        let mut sm = StateMachine::new();
        let mut events = Vec::new();
        events.extend(sm.step(chunk_event(
            r#"{"candidates":[{"content":{"role":"model","parts":[{"toolCall":{"toolType":"GOOGLE_SEARCH_WEB","args":{"queries":["latest rust","rust 1.100"]},"id":"call_1"},"thoughtSignature":"cSig"}]}}]}"#,
        )));
        events.extend(sm.step(chunk_event(
            r#"{"candidates":[{"content":{"role":"model","parts":[{"toolResponse":{"toolType":"GOOGLE_SEARCH_WEB","response":{"search_suggestions":"<div/>"},"id":"call_1"},"thoughtSignature":"rSig"}]}}]}"#,
        )));
        events.extend(sm.step(chunk_event(
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Rust 1.100.1."}]}}]}"#,
        )));
        events.extend(sm.step(chunk_event(
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"","thoughtSignature":"tSig"}]},"finishReason":"STOP","groundingMetadata":{"searchEntryPoint":{"renderedContent":"<div/>"},"groundingChunks":[{"web":{"uri":"https://redirect/1","title":"rust-lang.org"}}],"webSearchQueries":["latest rust"]}}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":5}}"#,
        )));
        events.extend(sm.finish());

        let call = events.iter().position(|e| matches!(e, StreamEvent::HostedCall { id, name, input, raw }
            if id == "call_1" && name == "web_search" && input["queries"][1] == "rust 1.100"
                && raw.dialect == GEMINI_DIALECT && raw.block["thoughtSignature"] == "cSig" && raw.block["toolCall"]["id"] == "call_1"));
        let result = events.iter().position(|e| matches!(e, StreamEvent::HostedResult { call_id, is_error: false, content, raw, .. }
            if call_id == "call_1" && content.contains("latest rust") && content.contains("rust 1.100") && raw.block["thoughtSignature"] == "rSig"));
        let cited = events.iter().position(|e| matches!(e, StreamEvent::TextCitations(raw)
            if raw.block["groundingChunks"][0]["web"]["title"] == "rust-lang.org" && raw.block.get("searchEntryPoint").is_none()));
        let text_end = events.iter().position(|e| matches!(e, StreamEvent::TextEnd));
        assert!(call.is_some() && call < result && cited.is_some() && cited < text_end, "{events:?}");
        let Some(StreamEvent::Done { extra: Some(extra), .. }) = events.last() else { panic!("{events:?}") };
        assert_eq!(extra.hosted_tool_uses(), vec![("web_search", 2)], "{extra:?}");
    }

    /// A call and response without wire ids pair by order: the response
    /// answers the call it follows, under the id the call was given.
    ///
    /// Falsified by the response failing, or answering another id.
    #[test]
    fn a_search_without_ids_pairs_by_order() {
        let mut sm = StateMachine::new();
        let mut events = sm.step(chunk_event(
            r#"{"candidates":[{"content":{"role":"model","parts":[{"toolCall":{"toolType":"GOOGLE_SEARCH_WEB","args":{"queries":["q"]}}},{"toolResponse":{"toolType":"GOOGLE_SEARCH_WEB","response":{}}}]}}]}"#,
        ));
        events.extend(sm.finish());
        let call = events.iter().find_map(|e| match e { StreamEvent::HostedCall { id, .. } => Some(id.clone()), _ => None }).expect("a call");
        assert!(events.iter().any(|e| matches!(e, StreamEvent::HostedResult { call_id, is_error: false, .. } if *call_id == call)), "{events:?}");
    }

    /// A part this client does not know fails the response, naming it,
    /// instead of vanishing from the record and the next request.
    #[test]
    fn an_unknown_part_fails_the_response() {
        let mut sm = StateMachine::new();
        let events = sm.step(chunk_event(
            r#"{"candidates":[{"content":{"role":"model","parts":[{"executableCode":{"language":"PYTHON","code":"print(1)"}}]}}]}"#,
        ));
        assert!(matches!(events.last(), Some(StreamEvent::Error(e)) if e.message.contains("executableCode")), "{events:?}");
    }

    /// After its text, Gemini ends a reply with an empty text part carrying a
    /// `thoughtSignature`. It is kept, after the text and its citations, as an
    /// empty signed block the next request sends back.
    ///
    /// Falsified by the signature dropped, or the block ahead of the text end.
    #[test]
    fn a_trailing_empty_signed_text_part_is_kept_after_the_text() {
        let mut sm = StateMachine::new();
        let mut events = Vec::new();
        events.extend(sm.step(chunk_event(
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Hello."}]}}]}"#,
        )));
        events.extend(sm.step(chunk_event(
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"","thoughtSignature":"tSig"}]},"finishReason":"STOP"}]}"#,
        )));
        events.extend(sm.finish());
        assert!(matches!(events[0], StreamEvent::TextStart), "{events:?}");
        assert!(matches!(&events[1], StreamEvent::TextDelta(t) if t == "Hello."), "{events:?}");
        assert!(matches!(events[2], StreamEvent::TextEnd), "{events:?}");
        assert!(matches!(events[3], StreamEvent::ThinkingStart), "{events:?}");
        assert!(matches!(&events[4], StreamEvent::ThinkingEnd { signature: Some(s) } if s == "gemini:tSig"), "{events:?}");
        assert!(matches!(events[5], StreamEvent::Done { .. }), "{events:?}");
    }

    #[test]
    fn streams_thinking_text_and_signed_tool_call() {
        let mut sm = StateMachine::new();
        let mut events = Vec::new();
        events.extend(sm.step(chunk_event(
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"let me check","thought":true,"thoughtSignature":"tSig1"}]}}]}"#,
        )));
        events.extend(sm.step(chunk_event(
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Running ls."}]}}]}"#,
        )));
        events.extend(sm.step(chunk_event(
            r#"{"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"ls","args":{"path":"."}},"thoughtSignature":"cSig1"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":100,"candidatesTokenCount":20,"cachedContentTokenCount":40,"thoughtsTokenCount":10}}"#,
        )));
        events.extend(sm.finish());

        assert_eq!(events.len(), 8, "{events:?}");
        assert!(matches!(events[0], StreamEvent::ThinkingStart));
        assert!(matches!(&events[1], StreamEvent::ThinkingDelta(t) if t == "let me check"));
        assert!(matches!(&events[2], StreamEvent::ThinkingEnd { signature: Some(s) } if s == "gemini:tSig1"));
        assert!(matches!(events[3], StreamEvent::TextStart));
        assert!(matches!(&events[4], StreamEvent::TextDelta(t) if t == "Running ls."));
        assert!(matches!(events[5], StreamEvent::TextEnd));
        assert!(matches!(
            &events[6],
            StreamEvent::ToolUse { name, signature: Some(s), .. } if name == "ls" && s == "gemini:cSig1"
        ));
        assert!(matches!(
            &events[7],
            StreamEvent::Done {
                stop_reason: Some(r),
                input_tokens: Some(100),
                output_tokens: Some(20),
                extra: Some(UsageExtra::Gemini(g)),
            } if r == "end_turn" && g.cached_content_tokens == 40 && g.thoughts_tokens == 10
        ));
    }

    #[test]
    fn maps_safety_finish_reason_to_content_filter_with_spent_usage() {
        let mut sm = StateMachine::new();
        let mut events = sm.step(chunk_event(
            r#"{"candidates":[{"finishReason":"SAFETY"}],"usageMetadata":{"promptTokenCount":50,"candidatesTokenCount":0}}"#,
        ));
        events.extend(sm.finish());
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Error(e)] if e.kind == StreamErrorKind::ContentFilter
                && e.usage.as_ref().and_then(|u| u.input_tokens) == Some(50)
        ));
    }
}
