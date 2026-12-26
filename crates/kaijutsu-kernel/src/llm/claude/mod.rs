//! Hand-rolled Anthropic Claude `/v1/messages` provider.

pub mod build;
#[cfg(test)]
mod live;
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

use self::sse::{ClaudeSseEvent, decode_event};
use self::stream::StateMachine;

const ANTHROPIC_DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_API_VERSION: &str = "2023-06-01";
const DEEPSEEK_MESSAGES_BASE_URL: &str = "https://api.deepseek.com/anthropic";

/// Which server speaks the Messages wire. The wire shape is the same; the
/// dialects differ in what the server accepts, so each difference is one
/// method here and one branch where it applies.
///
/// - `Anthropic`: `api.anthropic.com` and compatible gateways.
/// - `DeepSeek`: `api.deepseek.com/anthropic`. It has no `GET /v1/models`
///   (404), takes `thinking` as `enabled` or `disabled` only, ignores
///   `cache_control`, and takes sampling parameters beside thinking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    Anthropic,
    DeepSeek,
}

impl Dialect {
    /// The provider label on request dumps.
    fn provider_label(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::DeepSeek => "deepseek-messages",
        }
    }
}

/// Anthropic Claude client.
///
/// Owns a configured `reqwest::Client` with the Anthropic auth /
/// version headers baked into `default_headers` — every request the
/// client makes is properly authenticated by construction. The shared
/// `Client` lets reqwest pool TCP connections across multiple stream
/// calls within a session.
#[derive(Clone, Debug)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    /// Per-request HTTP timeout (`BackendConfig.request_timeout_secs`,
    /// resolved by `Provider::from_backend`). Applied via
    /// `RequestBuilder::timeout` at each `.send()` call — covers the whole
    /// request/response including a streamed body read, so it's a backstop
    /// for a connection that never responds at all, layered *below*
    /// kaijutsu-server's own total-deadline + idle-timeout
    /// (`llm_stream.rs`), which govern a stream that opened but stalled or
    /// ran long. `None` only in tests that construct a bare `Client::new`
    /// directly instead of going through `Provider::from_backend`.
    request_timeout: Option<std::time::Duration>,
    /// The endpoint each `/v1/messages` request takes a slot from. `None`
    /// only for a client built directly rather than by
    /// `Provider::from_backend`.
    endpoint: Option<Arc<Endpoint>>,
    dialect: Dialect,
    /// Removed from every error text.
    key: Secret,
}

impl Client {
    /// Construct a client from an API key.
    ///
    /// A key that is not a valid header value (a control character, such as
    /// the newline inside a two-line key file) is an `AuthError` that does
    /// not repeat the key. Panics if `reqwest::Client::builder()` fails,
    /// which on a healthy host means a TLS backend init failure (no system
    /// roots, for instance).
    pub fn new(api_key: impl Into<String>) -> LlmResult<Self> {
        let api_key = api_key.into();
        let mut headers = reqwest::header::HeaderMap::new();
        let mut key = reqwest::header::HeaderValue::from_str(&api_key).map_err(|_| {
            LlmError::AuthError(
                "the Anthropic API key is not a valid HTTP header value (it holds a control \
                 character, such as a newline)"
                    .to_string(),
            )
        })?;
        key.set_sensitive(true);
        headers.insert("x-api-key", key);
        headers.insert(
            "anthropic-version",
            reqwest::header::HeaderValue::from_static(ANTHROPIC_API_VERSION),
        );
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .user_agent(http_user_agent())
            .build()
            .expect("reqwest::Client::builder must succeed on healthy host");
        let base_url = ANTHROPIC_DEFAULT_BASE_URL.to_string();
        Ok(Self {
            http,
            base_url,
            request_timeout: None,
            endpoint: None,
            dialect: Dialect::Anthropic,
            key: Secret::new(&api_key),
        })
    }

    /// A client for DeepSeek's Messages endpoint,
    /// `https://api.deepseek.com/anthropic`. Auth is the same `x-api-key`
    /// header; `anthropic-version` is sent and ignored.
    pub fn deepseek(api_key: impl Into<String>) -> LlmResult<Self> {
        let mut client = Self::new(api_key)?.with_base_url(DEEPSEEK_MESSAGES_BASE_URL);
        client.dialect = Dialect::DeepSeek;
        Ok(client)
    }

    /// The dialect this client speaks.
    pub fn dialect(&self) -> Dialect {
        self.dialect
    }

    /// Take a slot from `endpoint` before each `/v1/messages` request.
    pub fn with_endpoint(mut self, endpoint: Arc<Endpoint>) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    /// The endpoint this client takes slots from.
    pub fn endpoint(&self) -> Option<&Arc<Endpoint>> {
        self.endpoint.as_ref()
    }

    /// How long a request waits for a slot: its own request timeout.
    fn slot_wait(&self) -> std::time::Duration {
        self.request_timeout
            .unwrap_or(std::time::Duration::from_secs(DEFAULT_REQUEST_TIMEOUT_SECS))
    }

    /// Set the per-request HTTP timeout (`Provider::from_backend` calls this
    /// with `BackendConfig.request_timeout_secs`, resolved against a default
    /// when unset — see `resolve_request_timeout` in `llm/mod.rs`).
    pub fn with_request_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.request_timeout = Some(timeout);
        self
    }

    /// Override the API base URL (for proxies or local mocks).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Model IDs surfaced by this provider.
    pub fn available_models(&self) -> Vec<&'static str> {
        match self.dialect {
            Dialect::Anthropic => vec![
                "claude-opus-5-5",
                "claude-sonnet-5-5",
                "claude-haiku-5-5",
                "claude-opus-4-8",
                "claude-opus-4-7",
                "claude-sonnet-4-6",
                "claude-haiku-4-5-20251001",
            ],
            Dialect::DeepSeek => vec!["deepseek-flash", "deepseek-v4-pro"],
        }
    }

    /// The request options a one-shot prompt runs with: thinking off, since
    /// a one-shot wants the answer text and thinking tokens count against
    /// `max_tokens`. A model that thinks on every request refuses thinking
    /// off, so it keeps its default.
    pub fn one_shot_opts(&self, mut opts: BuildOpts) -> BuildOpts {
        if self.dialect == Dialect::DeepSeek || !types::Thinking::is_always_on(&opts.model) {
            opts.thinking_style = Some("off".into());
        }
        opts
    }

    /// Start a streaming completion.
    ///
    /// POSTs `MessagesRequest { stream: true, … }` and wraps the
    /// `Content-Type: text/event-stream` response in a [`Stream`].
    /// Errors before the response body opens (auth, rate limit,
    /// malformed request) surface here; mid-stream errors come out as
    /// [`StreamEvent::Error`].
    pub async fn stream(
        &self,
        opts: BuildOpts,
        messages: Vec<Message>,
    ) -> LlmResult<Stream> {
        let mut body = build::build_request(&opts, &messages, true, self.dialect)?;
        // Provider-tailored knob (the reason this client is bespoke):
        // resolves opts's thinking_style/thinking_budget/effort cascade
        // (model-gated adaptive default when unset) and strips
        // temperature/top_p when thinking ends up on — see
        // `build::apply_thinking`.
        build::apply_thinking(&mut body, &opts, self.dialect)?;

        let slot = crate::llm::endpoint::take_for_request(self.endpoint.as_ref(), self.slot_wait()).await?;
        let mut request = self
            .http
            .post(format!("{}/v1/messages", self.base_url))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&body);
        request = with_betas(request, &body);
        request = crate::llm::session::tag(request, &opts);
        if let Some(timeout) = self.request_timeout {
            request = request.timeout(timeout);
        }
        crate::llm::request_dump::record(
            opts.trace.as_deref(), self.dialect.provider_label(), &opts.model, &self.base_url,
            opts.system.as_deref(), &messages, &opts.tools, &body,
        );
        let response = request.send().await.map_err(|e| http_error(e, &self.key))?;
        observe(slot.as_ref(), &response, true);

        let response = error_for_status(response, &self.key).await?;

        Ok(Stream::from_response(response, slot, self.key.clone()))
    }
}

/// Map an Anthropic 4xx/5xx response body into [`LlmError`].
///
/// Anthropic returns JSON `{"type": "error", "error": {"type":
/// "...", "message": "..."}}` for known failure modes. We decode
/// the inner error to map onto kaijutsu-typed variants. Unparseable
/// bodies fall back to raw status text — never silently swallow.
///
/// A free function: it is pure over the response.
/// Name the beta features the body uses in the `anthropic-beta` header.
fn with_betas(request: reqwest::RequestBuilder, body: &types::MessagesRequest) -> reqwest::RequestBuilder {
    if body.betas.is_empty() {
        request
    } else {
        request.header("anthropic-beta", body.betas.join(","))
    }
}

pub(crate) async fn error_for_status(response: reqwest::Response, key: &Secret) -> LlmResult<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response
        .text()
        .await
        .unwrap_or_else(|e| format!("(failed to read body: {e})"));
    // Parse the error JSON if we can; otherwise pass through.
    let detail = serde_json::from_str::<sse::SseError>(&body)
        .map(|e| match e.request_id {
            Some(id) => format!("{}: {} (request_id: {id})", e.error.kind, e.error.message),
            None => format!("{}: {}", e.error.kind, e.error.message),
        })
        .unwrap_or(body);
    Err(map_status(status.as_u16(), key.redact(detail)))
}

/// Map a failing HTTP status onto [`LlmError`]. 529 is Anthropic's
/// `overloaded_error` and 504 its `timeout_error`; both are transient server
/// failures. A 400 that says the prompt is too long is a full context, which
/// no retry fixes.
fn map_status(status: u16, detail: String) -> LlmError {
    match status {
        400 if detail.contains("prompt is too long") => LlmError::ContextFull(detail),
        _ => LlmError::from_http_status(status, detail),
    }
}

/// Tells `slot`'s endpoint how it answered `response`. A 529 is told as a
/// 503 so the limiter cools down on it. `opening` is a stream open: a 2xx
/// there waits for the stream's end event before it counts as an answer.
fn observe(slot: Option<&Slot>, response: &reqwest::Response, opening: bool) {
    let status = response.status();
    if status.as_u16() == 529 {
        if let Some(slot) = slot {
            slot.answered_with(503, crate::llm::endpoint::retry_after(response.headers()));
        }
    } else if opening {
        crate::llm::endpoint::observe_open(slot, response);
    } else {
        crate::llm::endpoint::observe(slot, response);
    }
}

pub(crate) fn http_error(e: reqwest::Error, key: &Secret) -> LlmError {
    let text = if e.is_timeout() {
        format!("timeout: {e}")
    } else if e.is_connect() {
        format!("connect: {e}")
    } else {
        format!("{e}")
    };
    LlmError::NetworkError(key.redact(text))
}

/// Streaming response from Claude.
///
/// Wraps the reqwest byte-stream in an `eventsource-stream` parser,
/// decodes each SSE event into a [`ClaudeSseEvent`], and drives the
/// [`StateMachine`] to produce kaijutsu [`StreamEvent`]s. Multiple
/// kaijutsu events per SSE event are buffered in `pending`.
///
/// Cancellation: [`Self::cancel`] fires a [`CancellationToken`] that
/// the next [`Self::next_event`] poll observes via `tokio::select!`,
/// dropping the inner stream and emitting a `Done { stop_reason: None }`
/// — matching the rig-era contract the server's cancel-confirm path
/// expects.
pub struct Stream {
    inner: Option<eventsource_stream::EventStream<BoxStream<'static, Result<bytes::Bytes, reqwest::Error>>>>,
    state: StateMachine,
    pending: VecDeque<StreamEvent>,
    cancel: CancellationToken,
    finished: bool,
    /// Released once the stream finishes. `message_stop` tells it the reply
    /// completed.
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

    /// Test constructor: drive a fixed byte payload through the same
    /// pipeline as the live wire path. Useful for end-to-end tests
    /// that exercise both the SSE parser and the state machine
    /// together with explicit chunk boundaries.
    #[cfg(test)]
    pub(crate) fn for_test_bytes(payload: &'static str) -> Self {
        use eventsource_stream::Eventsource;
        let bytes: BoxStream<'static, Result<bytes::Bytes, reqwest::Error>> = futures::stream::iter(
            std::iter::once(Ok::<_, std::convert::Infallible>(bytes::Bytes::from(payload))),
        )
        // Map Infallible → reqwest::Error via never-occurring conversion.
        .map(|r| r.map_err(|_: std::convert::Infallible| unreachable!()))
        .boxed();
        Self {
            inner: Some(bytes.eventsource()),
            state: StateMachine::new(),
            pending: VecDeque::new(),
            cancel: CancellationToken::new(),
            finished: false,
            slot: None,
            key: Secret::default(),
        }
    }

    /// Poll for the next event. Returns `None` once the stream is
    /// exhausted, after a `Done` or `Error` event.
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

            // Bias the select toward cancel so a hard-interrupt is
            // observed even when the upstream is mid-burst.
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
                            Ok(typed) => {
                                let ends = matches!(&typed, ClaudeSseEvent::MessageStop);
                                let busy = match &typed {
                                    ClaudeSseEvent::Error(e) => e.error.class().busy_status(),
                                    _ => None,
                                };
                                let emitted = self.state.step(typed);
                                // Any error ends the stream, and no completed
                                // answer follows it. An error that means "too
                                // much load" cools the endpoint as the same
                                // answer on the HTTP status would.
                                if self.state.failed() {
                                    self.finished = true;
                                    if let (Some(slot), Some(status)) = (&self.slot, busy) {
                                        slot.answered_with(status, None);
                                    }
                                } else if ends {
                                    self.finished = true;
                                    if let Some(slot) = &self.slot {
                                        slot.completed();
                                    }
                                }
                                for ev in emitted {
                                    self.pending.push_back(ev);
                                }
                            }
                            Err(e) => {
                                self.finished = true;
                                return Some(self.failure(StreamError::new(StreamErrorKind::Protocol, format!("SSE decode: {e}"))));
                            }
                        },
                        Some(Err(e)) => {
                            self.finished = true;
                            return Some(self.failure(StreamError::new(StreamErrorKind::Transport, format!("SSE transport: {e}"))));
                        }
                        None => {
                            // The source closed without `message_stop`: the
                            // reply may be cut anywhere, so it is no `Done`.
                            self.finished = true;
                            self.inner = None;
                            return Some(self.failure(
                                StreamError::new(
                                    StreamErrorKind::Truncated("no_message_stop".into()),
                                    "the stream ended before message_stop",
                                )
                                .with_transport_eof(),
                            ));
                        }
                    }
                }
            }
        }
    }

    /// The error for a stream that broke below the state machine, carrying
    /// what the call had spent.
    fn failure(&self, error: StreamError) -> StreamEvent {
        StreamEvent::Error(match self.state.spent() {
            Some(spent) => error.with_usage(spent),
            None => error,
        })
    }

    /// Abort the underlying HTTP stream.
    ///
    /// Idempotent. Multiple callers can share a `Stream` reference via
    /// `&Stream`; the [`CancellationToken`] handles concurrent cancel
    /// safely.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIMPLE_COMPLETION: &str = "\
event: message_start
data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_01\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-haiku-4-5\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}

event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}

event: content_block_stop
data: {\"type\":\"content_block_stop\",\"index\":0}

event: message_delta
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":2}}

event: message_stop
data: {\"type\":\"message_stop\"}

";

    #[tokio::test]
    async fn stream_drains_bytes_through_state_machine_to_done() {
        let mut s = Stream::for_test_bytes(SIMPLE_COMPLETION);
        let mut events = Vec::new();
        while let Some(ev) = s.next_event().await {
            events.push(ev);
        }
        // After Done, further polls must return None.
        assert!(s.next_event().await.is_none());
        assert_eq!(events.len(), 4, "TextStart, TextDelta, TextEnd, Done");
        assert!(matches!(events[0], StreamEvent::TextStart));
        match &events[1] {
            StreamEvent::TextDelta(t) => assert_eq!(t, "Hi"),
            other => panic!("expected TextDelta, got {other:?}"),
        }
        assert!(matches!(events[2], StreamEvent::TextEnd));
        match &events[3] {
            StreamEvent::Done {
                stop_reason,
                input_tokens,
                output_tokens,
                ..
            } => {
                assert_eq!(stop_reason.as_deref(), Some("end_turn"));
                assert_eq!(*input_tokens, Some(10));
                assert_eq!(*output_tokens, Some(2));
            }
            other => panic!("expected Done, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn cancel_emits_done_with_none_stop_reason() {
        // Hard-interrupt confirmation contract: cancelling the stream
        // yields a Done event whose stop_reason is None — the server
        // distinguishes this from a natural end_turn close.
        let mut s = Stream::for_test_bytes(SIMPLE_COMPLETION);
        s.cancel();
        let ev = s.next_event().await.expect("must emit cancel-Done");
        match ev {
            StreamEvent::Done {
                stop_reason,
                input_tokens,
                output_tokens,
                ..
            } => {
                assert!(stop_reason.is_none(), "cancel Done.stop_reason must be None");
                assert!(input_tokens.is_none());
                assert!(output_tokens.is_none());
            }
            other => panic!("expected Done, got {other:?}"),
        }
        assert!(
            s.next_event().await.is_none(),
            "stream is finished after cancel-Done"
        );
    }

    /// The UA rides the real wire path: reqwest applies client defaults at
    /// `execute()`, so a built request isn't proof — a captured request is.
    /// Mirrors `openai::tests::outbound_requests_carry_the_kaijutsu_user_agent`.
    #[tokio::test]
    async fn outbound_requests_carry_the_kaijutsu_user_agent() {
        use kaijutsu_council::test_server::{serve, sse};
        let (base, seen) = serve(vec![sse(SIMPLE_COMPLETION)]).await;
        let mut stream = Client::new("fake-key").unwrap()
            .with_base_url(&base)
            .stream(BuildOpts::new("claude-haiku-4-5", 4096), vec![Message::user("hi")])
            .await
            .expect("stream round-trip against loopback");
        while stream.next_event().await.is_some() {}
        assert_eq!(
            seen.lock().unwrap()[0].header("user-agent"),
            Some(http_user_agent()),
            "UA must be exactly the kaijutsu identity, not reqwest/none"
        );
    }

    /// A turn's request names its context as `metadata.user_id` (the field
    /// Aperture groups sessions by) and carries the context and turn
    /// headers; a one-shot request carries neither; a one-shot made for a
    /// context carries its session and context headers but no
    /// `metadata.user_id`, which would share the turn's cache routing.
    ///
    /// Falsified by a turn request without the context in either place, a
    /// one-shot request that invents one, or an origin that sets the
    /// provider field or drops the headers.
    #[tokio::test]
    async fn a_turn_request_names_its_context_as_the_session() {
        use crate::llm::request_dump::RequestTrace;
        use crate::llm::session::Origin;
        use kaijutsu_council::test_server::{serve, sse};
        use kaijutsu_types::{ContextId, TurnId};
        let (base, seen) = serve(vec![sse(SIMPLE_COMPLETION), sse(SIMPLE_COMPLETION), sse(SIMPLE_COMPLETION)]).await;
        let client = Client::new("k").unwrap().with_base_url(&base);
        let (context, turn) = (ContextId::new(), TurnId::new());
        let opts = BuildOpts::new("m", 4096).with_trace(RequestTrace::new(context, turn, 1, None));
        let one_shot = BuildOpts::new("m", 4096).with_origin(Origin::context(context));
        for opts in [opts, BuildOpts::new("m", 4096), one_shot] {
            let mut stream = client.stream(opts, vec![Message::user("hi")]).await.unwrap();
            while stream.next_event().await.is_some() {}
        }
        let seen = seen.lock().unwrap();
        let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
        assert_eq!(body["metadata"]["user_id"], context.to_string(), "{body}");
        assert_eq!(seen[0].header("x-kaijutsu-context"), Some(context.to_string().as_str()));
        assert_eq!(seen[0].header("x-session-id"), Some(context.to_string().as_str()));
        assert_eq!(seen[0].header("x-kaijutsu-turn"), Some(turn.to_string().as_str()));
        let body: serde_json::Value = serde_json::from_str(&seen[1].body).unwrap();
        assert!(body.get("metadata").is_none(), "{body}");
        assert_eq!(seen[1].header("x-kaijutsu-context"), None);
        assert_eq!(seen[1].header("x-session-id"), None);
        let body: serde_json::Value = serde_json::from_str(&seen[2].body).unwrap();
        assert!(body.get("metadata").is_none(), "{body}");
        assert_eq!(seen[2].header("x-session-id"), Some(context.to_string().as_str()));
        assert_eq!(seen[2].header("x-kaijutsu-context"), Some(context.to_string().as_str()));
        assert_eq!(seen[2].header("x-kaijutsu-turn"), None);
    }

    /// A request made inside a traced span carries its W3C `traceparent`;
    /// one made outside any carries none. The OpenAI and Gemini clients add
    /// the same headers through the same `session::tag`.
    ///
    /// Falsified by `session::tag` dropping the trace headers.
    #[tokio::test]
    async fn a_request_carries_its_callers_trace() {
        use crate::llm::session::testing::{trace_id, traced};
        use kaijutsu_council::test_server::{serve, sse};
        let (base, seen) = serve(vec![sse(SIMPLE_COMPLETION), sse(SIMPLE_COMPLETION)]).await;
        let client = Client::new("k").unwrap().with_base_url(&base);
        let (_, trace) = traced(async {
            let mut stream = client.stream(BuildOpts::new("m", 4096), vec![Message::user("hi")]).await.unwrap();
            while stream.next_event().await.is_some() {}
        })
        .await;
        let mut stream = client.stream(BuildOpts::new("m", 4096), vec![Message::user("hi")]).await.unwrap();
        while stream.next_event().await.is_some() {}
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].header("traceparent").map(trace_id), Some(trace.as_str()));
        assert_eq!(seen[1].header("traceparent"), None);
    }

    /// A 503 cools the endpoint for the first backoff step, and a later
    /// request waits it out.
    #[tokio::test]
    async fn a_503_cools_the_endpoint() {
        use kaijutsu_council::test_server::{reply, serve};
        let (base, _) = serve(vec![reply(503, r#"{"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}"#)]).await;
        let endpoint = crate::llm::endpoint::Endpoints::default().for_url(&base).unwrap();
        let client = Client::new("k").unwrap().with_base_url(&base).with_endpoint(endpoint.clone());
        let err = client.stream(BuildOpts::new("m", 4096), vec![Message::user("hi")]).await.err().unwrap();
        assert!(matches!(err, LlmError::ApiError(_)), "{err:?}");
        let (left, status) = endpoint.status().cooldown.expect("cooling down");
        assert_eq!(status, 503);
        assert!(left > std::time::Duration::from_secs(4), "{left:?}");
        assert_eq!(endpoint.status().in_flight, 0);
    }

    /// The Anthropic stream path dumps the body the server received.
    #[tokio::test]
    async fn a_stream_dumps_the_body_the_server_received() {
        use crate::llm::request_dump::{RequestTrace, wait_for_files};
        use kaijutsu_council::test_server::{reply, serve};
        use kaijutsu_types::{ContextId, TurnId};
        let (base, seen) = serve(vec![reply(500, r#"{"type": "error", "error": {"type": "api_error", "message": "x"}}"#)]).await;
        let tmp = tempfile::tempdir().unwrap();
        let trace = RequestTrace::new(ContextId::new(), TurnId::new(), 1, Some(tmp.path().to_path_buf()));
        let opts = BuildOpts::new("claude-sonnet-4-6", 4096).with_system("sys").with_trace(trace);
        let _ = Client::new("k").unwrap().with_base_url(&base).stream(opts, vec![Message::user("let's do a thing")]).await;
        let files = wait_for_files(tmp.path(), 1).await;
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
        let wire: serde_json::Value = serde_json::from_str(&seen.lock().unwrap()[0].body).unwrap();
        assert_eq!(v["body"], wire);
        assert_eq!(v["header"]["provider"], "anthropic");
    }

    /// A 429 cools the endpoint for its `Retry-After` and fails as
    /// `RateLimited`.
    #[tokio::test]
    async fn a_429_cools_the_endpoint_for_its_retry_after() {
        use kaijutsu_council::test_server::{reply, serve};
        let mut busy = reply(429, r#"{"type": "error", "error": {"type": "rate_limit_error", "message": "slow down"}}"#);
        busy.headers.push(("retry-after", "3".into()));
        let (base, _) = serve(vec![busy]).await;
        let endpoint = crate::llm::endpoint::Endpoints::default().for_url(&base).unwrap();
        let client = Client::new("k").unwrap().with_base_url(&base).with_endpoint(endpoint.clone());
        let err = client.stream(BuildOpts::new("m", 4096), vec![Message::user("hi")]).await.err().unwrap();
        assert!(matches!(err, LlmError::RateLimited(_)), "{err:?}");
        let (left, status) = endpoint.status().cooldown.expect("cooling down");
        assert_eq!(status, 429);
        assert!(left > std::time::Duration::from_secs(2) && left <= std::time::Duration::from_secs(3), "{left:?}");
        assert_eq!(endpoint.status().in_flight, 0);
    }

    /// A stream that reaches `message_stop` resets the doubling; opening
    /// it does not.
    ///
    /// Falsified by a stream whose end leaves a busy answer counted.
    #[tokio::test]
    async fn a_stream_that_ends_whole_resets_the_doubling() {
        use kaijutsu_council::test_server::{serve, sse};
        let (base, _) = serve(vec![sse(SIMPLE_COMPLETION)]).await;
        let endpoint = crate::llm::endpoint::Endpoints::default().for_url(&base).unwrap();
        let client = Client::new("k").unwrap().with_base_url(&base).with_endpoint(endpoint.clone());
        let mut stream = client.stream(BuildOpts::new("m", 4096), vec![Message::user("hi")]).await.unwrap();
        let far = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        endpoint.acquire(far).await.unwrap().answered_with(503, Some(std::time::Duration::ZERO));
        assert_eq!(endpoint.busy_in_a_row(), 1);
        while stream.next_event().await.is_some() {}
        assert_eq!(endpoint.busy_in_a_row(), 0);
    }

    /// A stream that fails does not count as a completed answer: a
    /// `message_stop` that ends in an error leaves the doubling as it was.
    ///
    /// Falsified by a failed stream that still calls `completed`.
    #[tokio::test]
    async fn a_stream_that_ends_in_an_error_keeps_the_doubling() {
        use kaijutsu_council::test_server::{serve, sse};
        let cut = SIMPLE_COMPLETION.replace("end_turn", "model_context_window_exceeded");
        let (base, _) = serve(vec![sse(&cut)]).await;
        let endpoint = crate::llm::endpoint::Endpoints::default().for_url(&base).unwrap();
        let client = Client::new("k").unwrap().with_base_url(&base).with_endpoint(endpoint.clone());
        let mut stream = client.stream(BuildOpts::new("m", 4096), vec![Message::user("hi")]).await.unwrap();
        let far = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        endpoint.acquire(far).await.unwrap().answered_with(503, Some(std::time::Duration::ZERO));
        assert_eq!(endpoint.busy_in_a_row(), 1);
        let mut events = Vec::new();
        while let Some(ev) = stream.next_event().await {
            events.push(ev);
        }
        assert!(matches!(events.last(), Some(StreamEvent::Error(e)) if matches!(e.kind, StreamErrorKind::Truncated(_))), "{events:?}");
        assert!(!events.iter().any(|e| matches!(e, StreamEvent::Done { .. })), "{events:?}");
        assert_eq!(endpoint.busy_in_a_row(), 1, "a failed stream is not a completed answer");
    }

    /// A model that thinks on every request rejects `thinking: disabled`, so
    /// the request fails before it is sent.
    #[tokio::test]
    async fn thinking_off_for_an_always_on_model_never_reaches_the_wire() {
        use kaijutsu_council::test_server::serve;
        let (base, seen) = serve(vec![]).await;
        let mut opts = BuildOpts::new("claude-sonnet-5-5", 4096);
        opts.thinking_style = Some("off".into());
        let err = Client::new("k").unwrap().with_base_url(&base).stream(opts, vec![Message::user("hi")]).await.err().unwrap();
        assert!(matches!(&err, LlmError::InvalidRequest(m) if m.contains("claude-sonnet-5-5")), "{err:?}");
        assert!(seen.lock().unwrap().is_empty(), "nothing was sent");
    }

    /// A 529 is Anthropic's `overloaded_error`: transient, and the endpoint
    /// cools as it does for a 503.
    ///
    /// Falsified by a 529 the limiter never hears about.
    #[tokio::test]
    async fn a_529_cools_the_endpoint_as_a_503() {
        use kaijutsu_council::test_server::{reply, serve};
        let (base, _) = serve(vec![reply(529, r#"{"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}, "request_id": "req_1"}"#)]).await;
        let endpoint = crate::llm::endpoint::Endpoints::default().for_url(&base).unwrap();
        let client = Client::new("k").unwrap().with_base_url(&base).with_endpoint(endpoint.clone());
        let err = client.stream(BuildOpts::new("m", 4096), vec![Message::user("hi")]).await.err().unwrap();
        assert!(matches!(&err, LlmError::ApiError(m) if m.contains("overloaded_error") && m.contains("req_1")), "{err:?}");
        let (_, status) = endpoint.status().cooldown.expect("cooling down");
        assert_eq!(status, 503);
    }

    #[test]
    fn http_statuses_map_to_distinguishable_errors() {
        assert!(matches!(map_status(402, "x".into()), LlmError::InsufficientBalance(_)));
        assert!(matches!(map_status(401, "x".into()), LlmError::AuthError(_)));
        assert!(matches!(map_status(403, "x".into()), LlmError::AuthError(_)));
        assert!(matches!(map_status(413, "x".into()), LlmError::InvalidRequest(_)));
        assert!(matches!(map_status(429, "x".into()), LlmError::RateLimited(_)));
        assert!(matches!(map_status(500, "x".into()), LlmError::ApiError(_)));
        assert!(matches!(map_status(504, "x".into()), LlmError::ApiError(_)));
        assert!(matches!(map_status(529, "x".into()), LlmError::ApiError(_)));
        assert!(matches!(
            map_status(400, "invalid_request_error: prompt is too long: 250000 tokens > 200000 maximum".into()),
            LlmError::ContextFull(_)
        ));
        assert!(matches!(map_status(400, "other".into()), LlmError::InvalidRequest(_)));
        assert!(matches!(map_status(422, "x".into()), LlmError::InvalidRequest(_)));
        for transient in [408, 409, 425] {
            assert!(matches!(map_status(transient, "x".into()), LlmError::ApiError(_)), "{transient}");
        }
        assert!(matches!(map_status(302, "x".into()), LlmError::Protocol(_)));
    }

    /// A mid-stream `overloaded_error` ends the stream with an error that
    /// names its type, and cools the endpoint.
    ///
    /// Falsified by an error event that never reaches the limiter, or one
    /// that leaves the stream open.
    #[tokio::test]
    async fn a_mid_stream_overloaded_error_cools_the_endpoint_and_ends_the_stream() {
        use kaijutsu_council::test_server::{serve, sse};
        let cut = &SIMPLE_COMPLETION[..SIMPLE_COMPLETION.find("event: content_block_stop").unwrap()];
        let failed = format!(
            "{cut}event: error\ndata: {}\n\n{}",
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        );
        let (base, _) = serve(vec![sse(&failed)]).await;
        let endpoint = crate::llm::endpoint::Endpoints::default().for_url(&base).unwrap();
        let client = Client::new("k").unwrap().with_base_url(&base).with_endpoint(endpoint.clone());
        let mut stream = client.stream(BuildOpts::new("m", 4096), vec![Message::user("hi")]).await.unwrap();
        let mut events = Vec::new();
        while let Some(ev) = stream.next_event().await {
            events.push(ev);
        }
        assert!(matches!(events.last(), Some(StreamEvent::Error(e)) if e.kind == StreamErrorKind::Overloaded), "{events:?}");
        assert!(!events.iter().any(|e| matches!(e, StreamEvent::TextEnd)), "the stream stopped at the error: {events:?}");
        let (_, status) = endpoint.status().cooldown.expect("cooling down");
        assert_eq!(status, 503);
    }

    #[tokio::test]
    async fn the_deepseek_preset_points_at_the_messages_endpoint() {
        let client = Client::deepseek("k").unwrap();
        assert_eq!(client.base_url, "https://api.deepseek.com/anthropic");
        assert_eq!(client.dialect(), Dialect::DeepSeek);
        assert_eq!(client.available_models(), vec!["deepseek-flash", "deepseek-v4-pro"]);
        assert_eq!(Client::new("k").unwrap().dialect(), Dialect::Anthropic);
    }

    /// An API key that a server echoes back stays out of every error: a
    /// refused request, an error event in the stream, and an event that does
    /// not decode.
    ///
    /// Falsified by the key appearing in any of the three error texts.
    #[tokio::test]
    async fn an_echoed_api_key_is_redacted() {
        use kaijutsu_council::test_server::{reply, serve, sse};
        const KEY: &str = "sk-ant-echoed-4411";
        let refused = reply(401, format!(r#"{{"type": "error", "error": {{"type": "authentication_error", "message": "bad key {KEY}"}}}}"#));
        let plain = reply(403, format!("proxy refused {KEY}"));
        let event = sse(format!("event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"api_error\",\"message\":\"echo {KEY}\"}}}}\n\n"));
        let undecodable = sse(format!("event: message_start\ndata: {{\"type\":\"message_start\",\"message\":\"{KEY}\"}}\n\n"));
        let (base, _) = serve(vec![refused, plain, event, undecodable]).await;
        let client = Client::new(KEY).unwrap().with_base_url(&base);
        assert!(!format!("{client:?}").contains(KEY), "Debug shows the key");
        let open = || client.stream(BuildOpts::new("claude-sonnet-4-6", 1024), vec![Message::user("hi")]);
        for _ in 0..2 {
            let text = open().await.err().expect("refused").to_string();
            assert!(!text.contains(KEY) && text.contains("[redacted]"), "{text}");
        }
        for what in ["error event", "decode error"] {
            let mut stream = open().await.unwrap();
            let Some(StreamEvent::Error(error)) = stream.next_event().await else { panic!("{what}") };
            assert!(!error.to_string().contains(KEY) && error.message.contains("[redacted]"), "{what}: {error}");
        }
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
        let payload = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_01\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"m\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":12,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n\n",
        );
        let mut broken = sse(payload);
        broken.headers.push(("content-length", "100000".into()));
        let (base, _) = serve(vec![sse(payload), broken]).await;
        let client = Client::new("k").unwrap().with_base_url(&base);
        for clean in [true, false] {
            let mut stream = client.stream(BuildOpts::new("claude-sonnet-4-6", 1024), vec![Message::user("hi")]).await.unwrap();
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
