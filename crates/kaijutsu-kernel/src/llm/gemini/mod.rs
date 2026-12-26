//! Native Google Gemini API provider (`generateContent` / `streamGenerateContent`).
//!
//! Submodules:
//! - [`types`] — Gemini v1beta REST request/response types.
//! - [`models`] — per-model thinking controls (`thinkingBudget` / `thinkingLevel`).
//! - [`build`] — kaijutsu `Message` / `ContentBlock` → Gemini shapes.
//! - [`sse`] — Server-Sent Events parser (`data:` chunks).
//! - [`stream`] — SSE → kaijutsu `StreamEvent` state machine.

pub mod build;
#[cfg(test)]
mod live;
pub mod models;
pub mod sse;
pub mod stream;
pub mod types;

use crate::llm::http::Secret;
use std::collections::VecDeque;
use std::sync::Arc;

use futures::StreamExt;
use futures::stream::BoxStream;
use tokio_util::sync::CancellationToken;

use crate::llm::endpoint::{Endpoint, Slot};
use crate::llm::stream::{BuildOpts, StreamError, StreamErrorKind, StreamEvent};
use crate::llm::{DEFAULT_REQUEST_TIMEOUT_SECS, LlmError, LlmResult, Message, http_user_agent};

use self::sse::decode_event;
use self::stream::StateMachine;
use self::types::ApiErrorEnvelope;

pub const GEMINI_DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

/// Native Google Gemini API client.
#[derive(Clone, Debug)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    provider_name: String,
    request_timeout: Option<std::time::Duration>,
    endpoint: Option<Arc<Endpoint>>,
    /// Removed from every error text.
    key: Secret,
}

impl Client {
    /// Construct a Gemini client from an API key (`x-goog-api-key` header).
    pub fn new(provider_name: impl Into<String>, api_key: impl Into<String>) -> LlmResult<Self> {
        let api_key = api_key.into();
        let mut headers = reqwest::header::HeaderMap::new();
        let mut key = reqwest::header::HeaderValue::from_str(&api_key).map_err(|_| {
            LlmError::AuthError(
                "the Gemini API key is not a valid HTTP header value (it holds a control \
                 character, such as a newline)"
                    .to_string(),
            )
        })?;
        key.set_sensitive(true);
        headers.insert("x-goog-api-key", key);
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .user_agent(http_user_agent())
            .build()
            .expect("reqwest::Client::builder must succeed on healthy host");
        Ok(Self {
            http,
            base_url: GEMINI_DEFAULT_BASE_URL.to_string(),
            provider_name: provider_name.into(),
            request_timeout: None,
            endpoint: None,
            key: Secret::new(&api_key),
        })
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_request_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.request_timeout = Some(timeout);
        self
    }

    pub fn with_endpoint(mut self, endpoint: Arc<Endpoint>) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    pub fn endpoint(&self) -> Option<&Arc<Endpoint>> {
        self.endpoint.as_ref()
    }

    pub fn provider_name(&self) -> &str {
        &self.provider_name
    }

    pub fn available_models(&self) -> Vec<&'static str> {
        vec![
            "gemini-2.5-pro",
            "gemini-2.5-flash",
            "gemini-2.5-flash-lite",
        ]
    }

    pub fn one_shot_opts(&self, opts: BuildOpts) -> BuildOpts {
        models::one_shot_opts(opts)
    }

    fn slot_wait(&self) -> std::time::Duration {
        self.request_timeout
            .unwrap_or(std::time::Duration::from_secs(DEFAULT_REQUEST_TIMEOUT_SECS))
    }

    /// Start a streaming completion via `:streamGenerateContent?alt=sse`.
    pub async fn stream(&self, opts: BuildOpts, messages: Vec<Message>) -> LlmResult<Stream> {
        let body = build::build_request(&opts, &messages)?;
        let slot = crate::llm::endpoint::take_for_request(self.endpoint.as_ref(), self.slot_wait()).await?;

        let model_path = opts.model.strip_prefix("models/").unwrap_or(&opts.model);
        let url = format!("{}/models/{model_path}:streamGenerateContent?alt=sse", self.base_url);

        let mut request = self
            .http
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&body);
        request = crate::llm::session::tag(request, &opts);
        if let Some(timeout) = self.request_timeout {
            request = request.timeout(timeout);
        }
        crate::llm::request_dump::record(
            opts.trace.as_deref(),
            &self.provider_name,
            &opts.model,
            &self.base_url,
            opts.system.as_deref(),
            &messages,
            &opts.tools,
            &body,
        );

        let response = request.send().await.map_err(|e| http_error(e, &self.key))?;
        crate::llm::endpoint::observe_open(slot.as_ref(), &response);

        let response = error_for_status(response, &self.key).await?;
        Ok(Stream::from_response(response, slot, self.key.clone()))
    }
}

async fn error_for_status(response: reqwest::Response, key: &Secret) -> LlmResult<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response
        .text()
        .await
        .unwrap_or_else(|e| format!("(failed to read body: {e})"));
    let detail = serde_json::from_str::<ApiErrorEnvelope>(&body)
        .map(|e| match e.error.status {
            Some(s) => format!("{s}: {}", e.error.message),
            None => e.error.message,
        })
        .unwrap_or(body);
    Err(map_status(status, key.redact(detail)))
}

/// Map a failing HTTP status onto [`LlmError`]. Gemini has no code for a full
/// context: it is a 400 whose message says "The input token count (N) exceeds
/// the maximum number of tokens allowed (M)."
fn map_status(status: reqwest::StatusCode, detail: String) -> LlmError {
    let full = || {
        let said = detail.to_ascii_lowercase();
        said.contains("input token count") && said.contains("exceeds the maximum number of tokens")
    };
    if status.as_u16() == 400 && full() {
        return LlmError::ContextFull(detail);
    }
    LlmError::from_http_status(status.as_u16(), detail)
}

fn busy_status(kind: &StreamErrorKind) -> Option<u16> {
    match kind {
        StreamErrorKind::RateLimited => Some(429),
        StreamErrorKind::Overloaded => Some(503),
        _ => None,
    }
}

fn http_error(err: reqwest::Error, key: &Secret) -> LlmError {
    let text = if err.is_timeout() {
        format!("timeout: {err}")
    } else if err.is_connect() {
        format!("connect: {err}")
    } else {
        err.to_string()
    };
    LlmError::NetworkError(key.redact(text))
}

/// Streaming Gemini response, emitting kaijutsu [`StreamEvent`]s.
pub struct Stream {
    inner: Option<
        eventsource_stream::EventStream<BoxStream<'static, Result<bytes::Bytes, reqwest::Error>>>,
    >,
    state: StateMachine,
    pending: VecDeque<StreamEvent>,
    cancel: CancellationToken,
    finished: bool,
    slot: Option<Slot>,
    /// Removed from every error this stream emits.
    key: Secret,
}

impl Stream {
    fn from_response(response: reqwest::Response, slot: Option<Slot>, key: Secret) -> Self {
        use eventsource_stream::Eventsource;
        let bytes: BoxStream<'static, Result<bytes::Bytes, reqwest::Error>> =
            response.bytes_stream().boxed();
        Self {
            inner: Some(bytes.eventsource()),
            state: StateMachine::new(),
            pending: VecDeque::new(),
            cancel: CancellationToken::new(),
            finished: false,
            slot,
            key,
        }
    }

    pub async fn next_event(&mut self) -> Option<StreamEvent> {
        let mut event = self.next_decoded().await?;
        if let StreamEvent::Error(error) = &mut event {
            self.key.redact_error(error);
        }
        Some(event)
    }

    async fn next_decoded(&mut self) -> Option<StreamEvent> {
        loop {
            if self.finished {
                self.slot = None;
            }
            if let Some(ev) = self.pending.pop_front() {
                return Some(ev);
            }
            if self.finished {
                return None;
            }
            let Some(inner) = self.inner.as_mut() else {
                self.finished = true;
                return None;
            };

            let cancel = self.cancel.clone();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    self.finished = true;
                    self.inner = None;
                    return Some(StreamEvent::Done {
                        stop_reason: None,
                        input_tokens: None,
                        output_tokens: None,
                        extra: None,
                    });
                }
                item = inner.next() => {
                    match item {
                        Some(Ok(event)) => match decode_event(&event) {
                            Ok(Some(typed)) => {
                                let events = self.state.step(typed);
                                self.take(events);
                            }
                            Ok(None) => {}
                            Err(e) => {
                                self.finished = true;
                                return Some(self.failure(StreamErrorKind::Protocol, format!("SSE decode: {e}")));
                            }
                        },
                        Some(Err(e)) => {
                            self.finished = true;
                            return Some(self.failure(StreamErrorKind::Transport, format!("SSE transport: {e}")));
                        }
                        None => {
                            self.inner = None;
                            let tail = self.state.finish();
                            self.take(tail);
                            self.finished = true;
                        }
                    }
                }
            }
        }
    }

    fn take(&mut self, events: Vec<StreamEvent>) {
        for ev in events {
            match &ev {
                StreamEvent::Done { .. } => {
                    if let Some(slot) = &self.slot {
                        slot.completed();
                    }
                    self.finished = true;
                }
                StreamEvent::Error(e) => {
                    if let (Some(slot), Some(status)) = (&self.slot, busy_status(&e.kind)) {
                        slot.answered_with(status, None);
                    }
                    self.finished = true;
                }
                _ => {}
            }
            self.pending.push_back(ev);
        }
    }

    fn failure(&mut self, kind: StreamErrorKind, message: String) -> StreamEvent {
        let mut err = StreamError::new(kind, message);
        if let Some(spent) = self.state.spent_usage() {
            err = err.with_usage(spent);
        }
        if let (Some(slot), Some(status)) = (&self.slot, busy_status(&err.kind)) {
            slot.answered_with(status, None);
        }
        StreamEvent::Error(err)
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{Provider, http_user_agent};
    use kaijutsu_council::test_server::{serve, sse};

    #[test]
    fn a_permanent_client_error_is_not_retried_and_a_transient_one_is() {
        let code = |n: u16| reqwest::StatusCode::from_u16(n).unwrap();
        for n in [404, 422] {
            assert!(matches!(map_status(code(n), "x".into()), LlmError::InvalidRequest(_)), "{n}");
        }
        for n in [408, 409, 425, 503] {
            assert!(matches!(map_status(code(n), "x".into()), LlmError::ApiError(_)), "{n}");
        }
        assert!(matches!(map_status(code(402), "x".into()), LlmError::InsufficientBalance(_)));
        assert!(matches!(map_status(code(302), "x".into()), LlmError::Protocol(_)));
    }

    /// A turn's request labels its context (`labels.kaijutsu_context`) and
    /// carries the context and turn headers; a one-shot request has neither;
    /// a one-shot made for a context carries the headers but no label.
    ///
    /// Falsified by a turn request missing either, a one-shot request
    /// sending an empty `labels` the API would have to accept, or an origin
    /// that labels the request.
    #[tokio::test]
    async fn a_turn_request_labels_its_context() {
        use crate::llm::request_dump::RequestTrace;
        use kaijutsu_types::{ContextId, TurnId};
        let body = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
        let (base, seen) = serve(vec![sse(body), sse(body), sse(body)]).await;
        let client = Client::new("gemini", "k").unwrap().with_base_url(&base);
        let (context, turn) = (ContextId::new(), TurnId::new());
        let opts = BuildOpts::new("gemini-2.5-flash", 1024).with_trace(RequestTrace::new(context, turn, 1, None));
        let one_shot = BuildOpts::new("gemini-2.5-flash", 1024).with_origin(crate::llm::session::Origin::context(context));
        for opts in [opts, BuildOpts::new("gemini-2.5-flash", 1024), one_shot] {
            let mut stream = client.stream(opts, vec![Message::user("hi")]).await.unwrap();
            while stream.next_event().await.is_some() {}
        }
        let seen = seen.lock().unwrap();
        let wire: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
        assert_eq!(wire["labels"]["kaijutsu_context"], context.to_string(), "{wire}");
        assert_eq!(seen[0].header("x-kaijutsu-context"), Some(context.to_string().as_str()));
        assert_eq!(seen[0].header("x-session-id"), Some(context.to_string().as_str()));
        assert_eq!(seen[0].header("x-kaijutsu-turn"), Some(turn.to_string().as_str()));
        let wire: serde_json::Value = serde_json::from_str(&seen[1].body).unwrap();
        assert!(wire.get("labels").is_none(), "{wire}");
        assert_eq!(seen[1].header("x-kaijutsu-context"), None);
        let wire: serde_json::Value = serde_json::from_str(&seen[2].body).unwrap();
        assert!(wire.get("labels").is_none(), "{wire}");
        assert_eq!(seen[2].header("x-session-id"), Some(context.to_string().as_str()));
    }

    #[tokio::test]
    async fn streams_from_loopback_and_sends_key_and_ua() {
        let body = concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hello from gemini\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":12,\"candidatesTokenCount\":3}}\n\n",
        );
        let (base, seen) = serve(vec![sse(body)]).await;
        let client = Client::new("gemini", "test-key-123").unwrap().with_base_url(&base);
        let mut stream = client
            .stream(BuildOpts::new("gemini-2.5-flash", 1024), vec![Message::user("hi")])
            .await
            .unwrap();

        let mut events = Vec::new();
        while let Some(ev) = stream.next_event().await {
            events.push(ev);
        }
        assert!(matches!(events.as_slice(), [
            StreamEvent::TextStart,
            StreamEvent::TextDelta(t),
            StreamEvent::TextEnd,
            StreamEvent::Done { stop_reason: Some(r), .. },
        ] if t == "hello from gemini" && r == "end_turn"), "{events:?}");

        let req = &seen.lock().unwrap()[0];
        assert_eq!(req.header("x-goog-api-key"), Some("test-key-123"));
        assert_eq!(req.header("user-agent"), Some(http_user_agent()));
        assert!(
            req.path
                .ends_with("/models/gemini-2.5-flash:streamGenerateContent?alt=sse"),
            "unexpected path: {}",
            req.path
        );
    }

    #[tokio::test]
    async fn provider_gemini_one_shot_round_trips() {
        let body = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"OK\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":1}}\n\n";
        let (base, _) = serve(vec![sse(body)]).await;
        let provider = Provider::Gemini(Client::new("gemini", "k").unwrap().with_base_url(&base));
        let reply = provider
            .prompt_with_system(BuildOpts::new("gemini-2.5-flash", 256), "ping")
            .await
            .unwrap();
        assert_eq!(reply.text, "OK");
    }

    #[tokio::test]
    #[ignore = "requires GEMINI_API_KEY; run with `cargo test --ignored gemini_live`"]
    async fn gemini_live_smoke_streams_real_response() {
        let key = std::env::var("GEMINI_API_KEY").expect("GEMINI_API_KEY");
        let client = Client::new("gemini", key).unwrap();
        let mut stream = client
            .stream(
                BuildOpts::new("gemini-2.5-flash", 256),
                vec![Message::user("Say hi in three words.")],
            )
            .await
            .unwrap();
        let mut got_done = false;
        while let Some(ev) = stream.next_event().await {
            if matches!(ev, StreamEvent::Done { .. }) {
                got_done = true;
            }
        }
        assert!(got_done);
    }

    /// An API key that a server echoes back stays out of every error: a
    /// refused request, an error envelope in the stream, a chunk that does
    /// not decode, and a finish message.
    ///
    /// Falsified by the key appearing in any of those error texts.
    #[tokio::test]
    async fn an_echoed_api_key_is_redacted() {
        use kaijutsu_council::test_server::reply;
        const KEY: &str = "AIza-echoed-4411";
        let refused = reply(401, format!(r#"{{"error": {{"code": 401, "status": "UNAUTHENTICATED", "message": "bad key {KEY}"}}}}"#));
        let plain = reply(403, format!("proxy refused {KEY}"));
        let event = sse(format!("data: {{\"error\":{{\"code\":500,\"message\":\"echo {KEY}\"}}}}\n\n"));
        let undecodable = sse(format!("data: not json {KEY}\n\n"));
        let finished = sse(format!("data: {{\"candidates\":[{{\"finishReason\":\"SAFETY\",\"finishMessage\":\"echo {KEY}\"}}]}}\n\n"));
        let (base, _) = serve(vec![refused, plain, event, undecodable, finished]).await;
        let client = Client::new("gemini", KEY).unwrap().with_base_url(&base);
        assert!(!format!("{client:?}").contains(KEY), "Debug shows the key");
        let open = || client.stream(BuildOpts::new("gemini-2.5-flash", 1024), vec![Message::user("hi")]);
        for _ in 0..2 {
            let text = open().await.err().expect("refused").to_string();
            assert!(!text.contains(KEY) && text.contains("[redacted]"), "{text}");
        }
        for what in ["error event", "decode error", "finish message"] {
            let mut stream = open().await.unwrap();
            let Some(StreamEvent::Error(error)) = stream.next_event().await else { panic!("{what}") };
            assert!(!error.to_string().contains(KEY) && error.message.contains("[redacted]"), "{what}: {error}");
        }
    }


    /// Gemini answers a full context with a 400 whose message says the input
    /// token count exceeds the maximum.
    ///
    /// Falsified by `InvalidRequest` for that message, or `ContextFull` for
    /// another 400 or for a rate limit that counts tokens.
    #[tokio::test]
    async fn a_full_context_is_told_from_an_invalid_request() {
        use kaijutsu_council::test_server::reply;
        let message = "The input token count (35868) exceeds the maximum number of tokens allowed (32768).";
        let refused = |code: u16, status: &str, message: &str| {
            reply(code, format!(r#"{{"error": {{"code": {code}, "status": "{status}", "message": "{message}"}}}}"#))
        };
        let (base, _) = serve(vec![
            refused(400, "INVALID_ARGUMENT", message),
            refused(400, "INVALID_ARGUMENT", "bad tool schema"),
            refused(429, "RESOURCE_EXHAUSTED", message),
        ])
        .await;
        let client = Client::new("gemini", "k").unwrap().with_base_url(&base);
        let open = || client.stream(BuildOpts::new("gemini-2.5-flash", 1024), vec![Message::user("hi")]);
        let err = open().await.err().expect("refused");
        assert!(matches!(&err, LlmError::ContextFull(m) if m.contains("35868")), "{err:?}");
        let err = open().await.err().expect("refused");
        assert!(matches!(err, LlmError::InvalidRequest(_)), "{err:?}");
        let err = open().await.err().expect("refused");
        assert!(matches!(err, LlmError::RateLimited(_)), "{err:?}");
    }


    /// A connection that closes before the reply does ends in an error that
    /// keeps the usage reported so far. A body that stops short of its
    /// framing is a transport failure; a clean close with no terminal event
    /// is marked as a transport end.
    ///
    /// Falsified by a stream that just stops, a `Done`, an unmarked end, or
    /// an error without the usage.
    #[tokio::test]
    async fn an_early_close_is_a_transport_end_that_keeps_its_usage() {
        use kaijutsu_council::test_server::{serve, sse};
        let payload = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hi\"}]}}],\"usageMetadata\":{\"promptTokenCount\":12,\"candidatesTokenCount\":3}}\n\n";
        let mut broken = sse(payload);
        broken.headers.push(("content-length", "100000".into()));
        let (base, _) = serve(vec![sse(payload), broken]).await;
        let client = Client::new("gemini", "k").unwrap().with_base_url(&base);
        for clean in [true, false] {
            let mut stream = client.stream(BuildOpts::new("gemini-2.5-flash", 1024), vec![Message::user("hi")]).await.unwrap();
            let mut events = Vec::new();
            while let Some(ev) = stream.next_event().await {
                events.push(ev);
            }
            assert!(!events.iter().any(|e| matches!(e, StreamEvent::Done { .. })), "{events:?}");
            let Some(StreamEvent::Error(error)) = events.last() else { panic!("clean={clean}: {events:?}") };
            assert_eq!(error.transport_eof, clean, "{error:?}");
            assert_eq!(error.kind.retry_disposition() == crate::llm::RetryDisposition::Transient, !clean, "{error:?}");
            assert_eq!(error.usage.as_ref().and_then(|u| u.input_tokens), Some(12), "clean={clean}: {error:?}");
        }
    }

}
