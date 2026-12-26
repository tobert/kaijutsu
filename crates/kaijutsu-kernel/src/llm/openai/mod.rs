//! Generic OpenAI-compatible `/chat/completions` provider.
//!
//! Covers OpenAI, local llama.cpp/Ollama servers, DeepSeek ([`crate::llm::deepseek`]), Alibaba
//! ([`crate::llm::alibaba`]), and ChatGPT `/v1/responses` via [`responses`].

pub mod build;
pub mod responses;
pub mod sse;
pub mod stream;
pub mod types;

use std::collections::VecDeque;
use std::sync::Arc;

use futures::StreamExt;
use futures::stream::BoxStream;
use tokio_util::sync::CancellationToken;

use crate::llm::endpoint::{Endpoint, Slot};
use crate::llm::stream::{BuildOpts, StreamError, StreamErrorKind, StreamEvent};
use crate::llm::{DEFAULT_REQUEST_TIMEOUT_SECS, LlmError, LlmResult, Message, http_user_agent};

use self::build::Dialect;
use self::sse::{OpenAiSseEvent, decode_event};
use self::stream::StateMachine;
use self::types::ApiError;

/// Fallback endpoint when no `base_url` is configured — OpenAI's own API.
/// Local providers (lemonade, Ollama) always set `base_url` in config.
const OPENAI_DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

/// Generic OpenAI-compatible chat-completions client.
///
/// One `reqwest::Client` pools connections across calls; the optional
/// bearer key is attached per request (so a keyless local server works).
/// `provider_name` is the stable identifier reported to telemetry / theming
/// (e.g. "deepseek", "lemonade", "ollama"); `dialect` is the one its preset
/// names ([`build::Dialect`]), `Generic` for a plain OpenAI-compatible server.
#[derive(Clone, Debug)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
    provider_name: String,
    dialect: Dialect,
    /// Fixed headers sent on every request, beside auth and content type.
    headers: Vec<(&'static str, &'static str)>,
    /// Per-request HTTP timeout (`BackendConfig.request_timeout_secs`,
    /// resolved by `Provider::from_backend`). See the field doc on
    /// `claude::Client::request_timeout` for the same rationale — applied
    /// via `RequestBuilder::timeout` at each `.send()`, layered below
    /// kaijutsu-server's own total-deadline + idle-timeout.
    request_timeout: Option<std::time::Duration>,
    /// The endpoint each `/chat/completions` request takes a slot from.
    /// `None` only for a client built directly rather than by
    /// `Provider::from_backend`.
    endpoint: Option<Arc<Endpoint>>,
}

/// Whether `base_url` points at hosted `api.openai.com` (requires `max_completion_tokens` instead
/// of `max_tokens`, and supports `reasoning_effort`).
pub(crate) fn is_hosted_openai(base_url: &str) -> bool {
    let without_scheme = base_url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(base_url);
    let host = without_scheme.split(['/', ':']).next().unwrap_or("");
    host.eq_ignore_ascii_case("api.openai.com")
}

impl Client {
    /// Construct a keyless client identified by `provider_name`, pointed at
    /// the OpenAI default base URL. Use the builders to add a key, override
    /// the base URL, or name a preset's dialect.
    pub fn new(provider_name: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(http_user_agent())
            .build()
            .expect("reqwest::Client::builder must succeed on healthy host");
        Self {
            http,
            base_url: OPENAI_DEFAULT_BASE_URL.to_string(),
            api_key: None,
            provider_name: provider_name.into(),
            dialect: Dialect::Generic,
            headers: Vec::new(),
            request_timeout: None,
            endpoint: None,
        }
    }

    /// Take a slot from `endpoint` before each `/chat/completions` request.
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

    /// Attach a bearer API key. Validity is checked at send time (an
    /// invalid key surfaces as an auth error, not a panic).
    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Override the API base URL (for the DeepSeek endpoint, proxies, or
    /// local OpenAI-compatible servers).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Speak `dialect`'s wire rules ([`build::Dialect`]). A preset names its
    /// own; plain OpenAI-compatible servers keep `Generic`.
    pub fn with_dialect(mut self, dialect: Dialect) -> Self {
        self.dialect = dialect;
        self
    }

    /// Send `name: value` on every request.
    pub fn with_header(mut self, name: &'static str, value: &'static str) -> Self {
        self.headers.push((name, value));
        self
    }

    /// The dialect a request is built in: [`Dialect::HostedOpenAi`] at
    /// api.openai.com whatever the preset, else the preset's own.
    pub fn wire_dialect(&self) -> Dialect {
        if is_hosted_openai(&self.base_url) {
            Dialect::HostedOpenAi
        } else {
            self.dialect
        }
    }

    /// Stable provider identifier reported to telemetry / theming.
    pub fn provider_name(&self) -> &str {
        &self.provider_name
    }

    /// Models surfaced by default. Config-driven for generic OpenAI-compatible
    /// servers (the registry sources models from `default_model` + aliases),
    /// so the base client advertises none; presets like DeepSeek override.
    pub fn available_models(&self) -> Vec<&'static str> {
        Vec::new()
    }

    /// Attach the bearer header to a request builder when a key is set.
    fn auth(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(key) => rb.bearer_auth(key),
            None => rb,
        }
    }

    /// The request options a one-shot prompt runs with. The DeepSeek and
    /// Alibaba presets think by default, and thinking tokens count against
    /// `max_tokens`, so a one-shot turns it off, except on an Alibaba model
    /// that thinks on every request; hosted OpenAI takes OpenAI's dialect.
    pub fn one_shot_opts(&self, opts: BuildOpts) -> BuildOpts {
        match self.wire_dialect() {
            Dialect::DeepSeek => opts.with_effort("none"),
            Dialect::Alibaba if crate::llm::alibaba::models::can_turn_thinking_off(&opts.model) => {
                opts.with_effort("none")
            }
            Dialect::Alibaba | Dialect::Generic | Dialect::HostedOpenAi => opts,
        }
    }

    /// Start a streaming completion. POSTs `stream: true` and wraps the
    /// `text/event-stream` response in a [`Stream`].
    pub async fn stream(&self, opts: BuildOpts, messages: Vec<Message>) -> LlmResult<Stream> {
        if self.wire_dialect() == Dialect::HostedOpenAi {
            Self::check_effort(&opts, false)?;
        }
        let body = build::build_request(&opts, &messages, true, self.wire_dialect(), &self.provider_name)?;
        let slot = crate::llm::endpoint::take_for_request(self.endpoint.as_ref(), self.slot_wait()).await?;
        let mut request = self
            .auth(self.http.post(format!("{}/chat/completions", self.base_url)))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&body);
        for (name, value) in &self.headers {
            request = request.header(*name, *value);
        }
        request = crate::llm::session::tag(request, &opts);
        if let Some(timeout) = self.request_timeout {
            request = request.timeout(timeout);
        }
        crate::llm::request_dump::record(
            opts.trace.as_deref(), &self.provider_name, &opts.model, &self.base_url,
            opts.system.as_deref(), &messages, &opts.tools, &body,
        );
        let response = request.send().await.map_err(http_error)?;
        crate::llm::endpoint::observe_open(slot.as_ref(), &response);

        let response = self.error_for_status(response).await?;

        Ok(Stream::from_response(response, slot))
    }

    /// Refuse an effort name the request cannot carry. `persistent` needs the
    /// Responses API and a model that has it.
    fn check_effort(opts: &BuildOpts, responses: bool) -> LlmResult<()> {
        use crate::llm::effort::{PERSISTENT, model_persists};
        match opts.effort.as_deref() {
            Some("ultra") => Err(LlmError::InvalidRequest(
                "'ultra' is a Codex execution mode, not an OpenAI reasoning effort".into(),
            )),
            Some(PERSISTENT) if !responses || !model_persists(&opts.model) => Err(LlmError::InvalidRequest(format!(
                "{} cannot run at effort 'persistent' here; gpt-6.3-astra on the Responses API can", opts.model
            ))),
            _ => Ok(()),
        }
    }

    pub(super) async fn stream_api_responses(&self, opts: BuildOpts, messages: Vec<Message>) -> LlmResult<responses::Stream> {
        let model = opts.model.clone();
        self.open_responses(opts, messages, None, None).await
            .map(|stream| stream.observed_as(self.provider_name(), &model))
            .map_err(responses::OpenError::into_llm)
    }

    /// Start a streaming `/v1/responses` request under the ChatGPT plan
    /// contract, authorized by `bearer` rather than this client's key.
    ///
    /// With `websockets`, a request inside a turn goes on its context's
    /// WebSocket ([`responses::ws`]) and over HTTP when that fails; without,
    /// or outside a turn, it goes over HTTP. The dump records the full body
    /// either way.
    pub async fn stream_responses(
        &self,
        opts: BuildOpts,
        messages: Vec<Message>,
        bearer: &str,
        websockets: Option<&Arc<responses::ws::Pool>>,
    ) -> Result<responses::Stream, responses::OpenError> {
        self.open_responses(opts, messages, Some(bearer), websockets).await
    }

    async fn open_responses(
        &self, opts: BuildOpts, messages: Vec<Message>, plan_token: Option<&str>, websockets: Option<&Arc<responses::ws::Pool>>,
    ) -> Result<responses::Stream, responses::OpenError> {
        use responses::OpenError;
        Self::check_effort(&opts, true).map_err(OpenError::Other)?;
        let body = if plan_token.is_some() {
            responses::build::build_request(&opts, &messages, &self.provider_name)
        } else {
            responses::build::api_request(&opts, &messages, &self.provider_name).map_err(OpenError::Other)?
        };
        let bearer = plan_token.or(self.api_key.as_deref()).unwrap_or_default();
        let slot = crate::llm::endpoint::take_for_request(self.endpoint.as_ref(), self.slot_wait())
            .await
            .map_err(OpenError::Other)?;
        crate::llm::request_dump::record(
            opts.trace.as_deref(), &self.provider_name, &opts.model, &self.base_url,
            opts.system.as_deref(), &messages, &opts.tools, &body,
        );
        let session = crate::llm::session::key(&opts);
        let slot = match (websockets.filter(|pool| !pool.refused()), session.as_deref()) {
            (Some(pool), Some(session)) => {
                let target = responses::ws::Target { url: responses::ws::Target::url(&self.base_url), headers: &self.headers };
                let request = responses::ws::Request { session, body: &body, bearer, wait: self.slot_wait() };
                match responses::ws::open(pool, &target, request, slot).await? {
                    responses::ws::Opened::Stream(stream) => return Ok(*stream),
                    responses::ws::Opened::Http(slot) => slot,
                }
            }
            _ => slot,
        };
        let mut request = self
            .http
            .post(format!("{}/responses", self.base_url))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&body);
        request = match plan_token {
            Some(token) => request.bearer_auth(token),
            None => self.auth(request),
        };
        for (name, value) in &self.headers {
            request = request.header(*name, *value);
        }
        if let Some(session) = session {
            request = request.header("session-id", session);
        }
        request = crate::llm::session::tag(request, &opts);
        if let Some(timeout) = self.request_timeout {
            request = request.timeout(timeout);
        }
        let response = request.send().await.map_err(|e| OpenError::Other(http_error(e)))?;
        crate::llm::endpoint::observe_open(slot.as_ref(), &response);
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_else(|e| format!("(failed to read body: {e})"));
            return Err(responses::open_error(status, &body, bearer));
        }
        Ok(responses::Stream::from_response(response, slot, bearer))
    }

    /// Map an OpenAI-compatible 4xx/5xx response body into [`LlmError`].
    ///
    /// These servers return OpenAI-shaped `{"error": {"message": …, "type":
    /// …}}`. We decode the inner error to map onto kaijutsu-typed
    /// variants; unparseable bodies pass through raw — never swallowed.
    async fn error_for_status(
        &self,
        response: reqwest::Response,
    ) -> LlmResult<reqwest::Response> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body = response
            .text()
            .await
            .unwrap_or_else(|e| format!("(failed to read body: {e})"));
        let body = match self.api_key.as_deref() {
            Some(key) => responses::redact(&body, key),
            None => body,
        };
        Err(error_from_body(status, body))
    }
}

/// Map a failing response's status and body to [`LlmError`]. A spent balance
/// is permanent whatever status carries it (OpenAI sends it as a 429).
fn error_from_body(status: reqwest::StatusCode, body: String) -> LlmError {
    let parsed = serde_json::from_str::<ApiError>(&body).ok();
    let detail = match &parsed {
        // A body with no message still names its code; keep it readable.
        Some(e) if e.error.message.is_empty() => body.clone(),
        Some(e) => match &e.error.kind {
            Some(k) => format!("{k}: {}", e.error.message),
            None => e.error.message.clone(),
        },
        None => body,
    };
    let names = |codes: &[&str]| {
        parsed.as_ref().is_some_and(|e| {
            [&e.error.code, &e.error.kind].into_iter().flatten().any(|c| codes.contains(&c.as_str()))
        })
    };
    if names(&["insufficient_quota", "billing_error"]) {
        return LlmError::InsufficientBalance(detail);
    }
    if names(&["context_length_exceeded"]) {
        return LlmError::ContextFull(detail);
    }
    map_status(status, detail)
}

/// Map a failing HTTP status and its decoded detail onto [`LlmError`].
fn map_status(status: reqwest::StatusCode, detail: String) -> LlmError {
    LlmError::from_http_status(status.as_u16(), detail)
}

/// The status that tells an endpoint it is busy, for the stream error kinds
/// that mean "too much load": the limiter cools down on 429 and 503 only.
fn busy_status(kind: &StreamErrorKind) -> Option<u16> {
    match kind {
        StreamErrorKind::RateLimited => Some(429),
        StreamErrorKind::Overloaded => Some(503),
        _ => None,
    }
}

fn http_error(e: reqwest::Error) -> LlmError {
    if e.is_timeout() {
        LlmError::NetworkError(format!("timeout: {e}"))
    } else if e.is_connect() {
        LlmError::NetworkError(format!("connect: {e}"))
    } else {
        LlmError::NetworkError(format!("{e}"))
    }
}

/// Streaming response from an OpenAI-compatible server.
///
/// Wraps the reqwest byte-stream in an `eventsource-stream` parser,
/// decodes each `data:` payload into a [`OpenAiSseEvent`], and drives
/// the [`StateMachine`] to produce kaijutsu [`StreamEvent`]s. Multiple
/// kaijutsu events per chunk are buffered in `pending`.
///
/// Cancellation mirrors the Claude path: [`Self::cancel`] fires a
/// [`CancellationToken`] observed by the next [`Self::next_event`] poll,
/// dropping the inner stream and emitting `Done { stop_reason: None }` —
/// the cancel-confirm contract the server expects.
pub struct Stream {
    inner: Option<
        eventsource_stream::EventStream<BoxStream<'static, Result<bytes::Bytes, reqwest::Error>>>,
    >,
    state: StateMachine,
    pending: VecDeque<StreamEvent>,
    cancel: CancellationToken,
    finished: bool,
    /// Released once the stream finishes. A `[DONE]` that ends the reply
    /// whole tells it the reply completed; one the state machine turns into
    /// an error does not.
    slot: Option<Slot>,
}

impl Stream {
    fn from_response(response: reqwest::Response, slot: Option<Slot>) -> Self {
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
        }
    }

    /// Test constructor: drive a fixed byte payload through the same
    /// pipeline as the live wire path.
    #[cfg(test)]
    pub(crate) fn for_test_bytes(payload: &'static str) -> Self {
        use eventsource_stream::Eventsource;
        let bytes: BoxStream<'static, Result<bytes::Bytes, reqwest::Error>> =
            futures::stream::iter(std::iter::once(Ok::<_, std::convert::Infallible>(
                bytes::Bytes::from(payload),
            )))
            .map(|r| r.map_err(|_: std::convert::Infallible| unreachable!()))
            .boxed();
        Self {
            inner: Some(bytes.eventsource()),
            state: StateMachine::new(),
            pending: VecDeque::new(),
            cancel: CancellationToken::new(),
            finished: false,
            slot: None,
        }
    }

    /// Poll for the next event. Returns `None` once exhausted.
    pub async fn next_event(&mut self) -> Option<StreamEvent> {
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
                            Ok(typed) => self.take(typed),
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
                            // The source closed without `[DONE]`. It ends the
                            // reply as `[DONE]` would: a seen `finish_reason`
                            // ends it whole, a failing one in its error, and a
                            // reply that never said it finished is truncated.
                            // The SSE parser also drops a final `data: [DONE]`
                            // that lacks its blank line, which lands here.
                            self.inner = None;
                            let unfinished = self.state.unfinished();
                            self.take(OpenAiSseEvent::Done);
                            if unfinished {
                                for event in &mut self.pending {
                                    if let StreamEvent::Error(error) = event {
                                        error.transport_eof = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Step the state machine with `typed`, tell the slot how the answer
    /// went, and queue what it emits.
    fn take(&mut self, typed: OpenAiSseEvent) {
        let ends = matches!(&typed, OpenAiSseEvent::Done | OpenAiSseEvent::Error(_));
        let busy = match &typed {
            OpenAiSseEvent::Error(e) => busy_status(&e.kind),
            _ => None,
        };
        let completes = matches!(&typed, OpenAiSseEvent::Done);
        let emitted = self.state.step(typed);
        if ends {
            self.finished = true;
        }
        // Only a `[DONE]` the state machine did not turn into an error
        // completes the answer.
        if completes
            && !self.state.failed()
            && let Some(slot) = &self.slot
        {
            slot.completed();
        }
        // An error that means "too much load" cools the endpoint as the same
        // answer on the HTTP status would.
        if let (Some(slot), Some(status)) = (&self.slot, busy) {
            slot.answered_with(status, None);
        }
        self.cut_on_capacity(&emitted);
        self.pending.extend(emitted);
    }

    /// The error for a stream that broke below the state machine, carrying
    /// what the call had spent.
    fn failure(&self, kind: StreamErrorKind, message: String) -> StreamEvent {
        let error = StreamError::new(kind, message);
        StreamEvent::Error(match self.state.spent() {
            Some(spent) => error.with_usage(spent),
            None => error,
        })
    }

    /// A capacity cut tells the endpoint it is overloaded, so other callers
    /// wait with this one.
    fn cut_on_capacity(&self, emitted: &[StreamEvent]) {
        let cut = emitted
            .iter()
            .any(|ev| matches!(ev, StreamEvent::Error(e) if e.kind == StreamErrorKind::CapacityCut));
        if let (true, Some(slot)) = (cut, &self.slot) {
            slot.cut();
        }
    }

    /// Abort the underlying HTTP stream. Idempotent.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::stream::{OpenAiCompatUsageExtra, UsageExtra};

    mod map_status_tests {
        use super::*;

        #[test]
        fn a_permanent_client_error_is_not_retried_and_a_transient_one_is() {
            let code = |n: u16| reqwest::StatusCode::from_u16(n).unwrap();
            for n in [404, 422] {
                assert!(matches!(map_status(code(n), "x".into()), LlmError::InvalidRequest(_)), "{n}");
            }
            for n in [408, 409, 425, 503] {
                assert!(matches!(map_status(code(n), "x".into()), LlmError::ApiError(_)), "{n}");
            }
            assert!(matches!(map_status(code(302), "x".into()), LlmError::Protocol(_)));
        }

        #[test]
        fn a_spent_quota_is_a_balance_error_even_as_a_429() {
            let body = r#"{"error":{"message":"You exceeded your current quota","type":"insufficient_quota","code":"insufficient_quota"}}"#;
            let err = error_from_body(reqwest::StatusCode::TOO_MANY_REQUESTS, body.into());
            assert!(matches!(&err, LlmError::InsufficientBalance(m) if m.contains("exceeded your current quota")), "{err:?}");
            let busy = r#"{"error":{"message":"slow down","type":"rate_limit_error","code":"rate_limit_exceeded"}}"#;
            let err = error_from_body(reqwest::StatusCode::TOO_MANY_REQUESTS, busy.into());
            assert!(matches!(err, LlmError::RateLimited(_)), "{err:?}");
            // A server that names the code but sends no message is still spent.
            let terse = r#"{"error":{"code":"insufficient_quota"}}"#;
            let err = error_from_body(reqwest::StatusCode::TOO_MANY_REQUESTS, terse.into());
            assert!(matches!(&err, LlmError::InsufficientBalance(m) if m.contains("insufficient_quota")), "{err:?}");
        }

        #[test]
        fn payment_required_is_an_insufficient_balance_error() {
            let err = map_status(reqwest::StatusCode::PAYMENT_REQUIRED, "Insufficient Balance".into());
            assert!(matches!(&err, LlmError::InsufficientBalance(m) if m == "Insufficient Balance"), "{err:?}");
        }
    }

    mod is_hosted_openai_tests {
        use super::*;

        #[test]
        fn matches_the_plain_hosted_url() {
            assert!(is_hosted_openai("https://api.openai.com/v1"));
        }

        #[test]
        fn matches_without_a_path_suffix() {
            assert!(is_hosted_openai("https://api.openai.com"));
        }

        #[test]
        fn is_case_insensitive() {
            assert!(is_hosted_openai("https://API.OpenAI.COM/v1"));
        }

        #[test]
        fn local_server_is_not_hosted() {
            assert!(!is_hosted_openai("http://localhost:11434/v1"));
        }

        #[test]
        fn deepseek_endpoint_is_not_hosted() {
            assert!(!is_hosted_openai("https://api.deepseek.com"));
        }

        #[test]
        fn lookalike_subdomain_suffix_is_not_hosted() {
            // A host that merely CONTAINS the string must not match — only
            // an exact host-segment equality counts.
            assert!(!is_hosted_openai("https://api.openai.com.evil.example/v1"));
        }

        #[test]
        fn lookalike_path_segment_is_not_hosted() {
            assert!(!is_hosted_openai("https://evil.example/api.openai.com"));
        }

        #[test]
        fn scheme_with_port_is_still_matched_on_host_only() {
            assert!(is_hosted_openai("https://api.openai.com:443/v1"));
        }
    }

    /// Alibaba's fields and header ride only on the Alibaba dialect: a
    /// generic or DeepSeek request with cache breakpoints, an effort and a
    /// thinking budget carries none of them.
    ///
    /// Falsified by an Alibaba field, even a null one, in another dialect's
    /// body.
    #[tokio::test]
    async fn other_dialects_carry_no_alibaba_fields() {
        use crate::llm::stream::{CacheTarget, CacheTtl};
        use kaijutsu_council::test_server::{serve, sse};
        for dialect in [Dialect::Generic, Dialect::DeepSeek] {
            let (base, seen) = serve(vec![sse(SIMPLE)]).await;
            let opts = BuildOpts::new("m", 4096)
                .with_system("sys")
                .with_effort("high")
                .with_thinking_budget(1024)
                .with_cache_breakpoints(vec![CacheTarget::System(CacheTtl::Ephemeral), CacheTarget::MessageIndex(0, CacheTtl::Ephemeral)]);
            let history = vec![Message::user("hi"), Message::assistant("hello"), Message::user("again")];
            let mut stream = Client::new("t").with_base_url(&base).with_dialect(dialect).stream(opts, history).await.unwrap();
            while stream.next_event().await.is_some() {}
            let seen = seen.lock().unwrap();
            for field in ["cache_control", "enable_thinking", "preserve_thinking", "thinking_budget"] {
                assert!(!seen[0].body.contains(field), "{dialect:?} {field}: {}", seen[0].body);
            }
            assert_eq!(seen[0].header("x-dashscope-cachecontrol"), None, "{dialect:?}");
        }
    }

    /// A client at api.openai.com speaks hosted OpenAI's dialect whatever its
    /// preset names; anywhere else it speaks the preset's own.
    ///
    /// Falsified by a DeepSeek preset that sends DeepSeek's fields to
    /// api.openai.com.
    #[test]
    fn hosted_openai_wins_over_the_preset_dialect() {
        for preset in [Dialect::Generic, Dialect::DeepSeek, Dialect::Alibaba] {
            let client = Client::new("t").with_dialect(preset);
            assert_eq!(client.clone().with_base_url("https://api.openai.com/v1").wire_dialect(), Dialect::HostedOpenAi);
            assert_eq!(client.with_base_url("http://localhost:11434/v1").wire_dialect(), preset);
        }
    }

    /// The UA rides the real wire path: reqwest applies client defaults at
    /// `execute()`, so a built request isn't proof — a captured request is.
    #[tokio::test]
    async fn outbound_requests_carry_the_kaijutsu_user_agent() {
        use kaijutsu_council::test_server::{serve, sse};
        // The wire check compares against `http_user_agent()`, so pin its
        // content here — a shared-const regression to some other string
        // can't pass this test unnoticed.
        assert!(
            http_user_agent().starts_with("kaijutsu/"),
            "UA must name the product: {}",
            http_user_agent()
        );
        let (base, seen) = serve(vec![sse(SIMPLE)]).await;
        let mut stream = Client::new("test-backend")
            .with_base_url(&base)
            .stream(BuildOpts::new("m", 4096), vec![Message::user("hi")])
            .await
            .expect("stream round-trip against loopback");
        while stream.next_event().await.is_some() {}
        assert_eq!(
            seen.lock().unwrap()[0].header("user-agent"),
            Some(http_user_agent()),
            "UA must be exactly the kaijutsu identity, not reqwest/none"
        );
    }

    /// A turn's chat request carries the context and turn headers a gateway
    /// can index; a one-shot request carries none; a one-shot made for a
    /// context carries its session and context headers and no turn.
    #[tokio::test]
    async fn a_turn_chat_request_carries_the_context_headers() {
        use crate::llm::request_dump::RequestTrace;
        use crate::llm::session::Origin;
        use kaijutsu_council::test_server::{serve, sse};
        use kaijutsu_types::{ContextId, TurnId};
        let (base, seen) = serve(vec![sse(SIMPLE), sse(SIMPLE), sse(SIMPLE)]).await;
        let client = Client::new("local").with_base_url(&base);
        let (context, turn) = (ContextId::new(), TurnId::new());
        let opts = BuildOpts::new("m", 4096).with_trace(RequestTrace::new(context, turn, 1, None));
        let one_shot = BuildOpts::new("m", 4096).with_origin(Origin::context(context));
        for opts in [opts, BuildOpts::new("m", 4096), one_shot] {
            let mut stream = client.stream(opts, vec![Message::user("hi")]).await.unwrap();
            while stream.next_event().await.is_some() {}
        }
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].header("x-kaijutsu-context"), Some(context.to_string().as_str()));
        assert_eq!(seen[0].header("x-session-id"), Some(context.to_string().as_str()));
        assert_eq!(seen[0].header("x-kaijutsu-turn"), Some(turn.to_string().as_str()));
        assert_eq!(seen[1].header("x-kaijutsu-context"), None);
        assert_eq!(seen[2].header("x-session-id"), Some(context.to_string().as_str()));
        assert_eq!(seen[2].header("x-kaijutsu-context"), Some(context.to_string().as_str()));
        assert_eq!(seen[2].header("x-kaijutsu-turn"), None);
    }

    #[tokio::test]
    async fn astra_gateway_uses_the_selected_api_without_plan_credentials() {
        use crate::llm::{BackendConfig, BackendKind, Provider, endpoint::Endpoints, test_credentials};
        use kaijutsu_council::test_server::{serve, sse};
        let completed = "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n";
        for (kind, path, response) in [
            ("openai-responses", "/v1/responses", completed),
            ("openai-chat", "/v1/chat/completions", SIMPLE),
        ] {
            let (base, seen) = serve(vec![sse(response)]).await;
            let config = BackendConfig::new("gateway", BackendKind::parse(kind).unwrap())
                .with_base_url(format!("{base}/v1")).with_key_optional(true);
            config.validate().unwrap();
            let provider = Provider::from_backend(&config, &Endpoints::default(), &test_credentials()).unwrap();
            assert_eq!(provider.kind().as_str(), kind);
            let opts = BuildOpts::new("gpt-6.3-astra", 1024).with_effort("medium")
                .with_reasoning_summary("none").with_verbosity("medium");
            let mut stream = provider.stream(opts, vec![Message::user("hello")]).await.unwrap();
            loop {
                match stream.next_event().await {
                    Some(StreamEvent::Done { .. }) => break,
                    Some(StreamEvent::Error(e)) => panic!("{e:?}"),
                    None => panic!("missing Done"),
                    _ => {}
                }
            }
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].path, path);
            assert_eq!(seen[0].header("authorization"), None);
            let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
            assert_eq!(body["model"], "gpt-6.3-astra");
            assert!(body.get("max_tokens").is_none());
            if kind == "openai-responses" {
                assert_eq!(body["store"], false);
                assert_eq!(body["reasoning"], serde_json::json!({"effort": "medium", "context": "all_turns"}));
                assert_eq!(body["text"]["verbosity"], "medium");
                assert_eq!(body["max_output_tokens"], 1024);
            } else {
                assert_eq!(body["max_completion_tokens"], 1024);
                assert_eq!(body["reasoning_effort"], "medium");
            }
        }
    }

    #[tokio::test]
    async fn astra_gateway_redacts_echoed_keys_and_honors_explicit_sampling_settings() {
        use crate::llm::{BackendConfig, BackendKind, Provider, endpoint::Endpoints, test_credentials};
        use kaijutsu_council::test_server::{serve, reply};
        let key = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(key.path(), "synthetic-bearer").unwrap();
        for kind in [BackendKind::OpenAiChat, BackendKind::OpenAiResponses] {
            let (base, seen) = serve(vec![reply(403, r#"{"error":{"message":"denied synthetic-bearer"}}"#)]).await;
            let config = BackendConfig::new("gateway", kind).with_base_url(format!("{base}/v1/"))
                .with_api_key_file(key.path().to_str().unwrap());
            let provider = Provider::from_backend(&config, &Endpoints::default(), &test_credentials()).unwrap();
            let opts = BuildOpts::new("sample", 1024).with_temperature(0.5).with_top_p(0.75);
            let error = provider.stream(opts, vec![Message::user("hello")]).await.err().unwrap().to_string();
            assert!(error.contains("denied") && !error.contains("synthetic-bearer"), "{error}");
            let requests = seen.lock().unwrap();
            assert_eq!(requests[0].header("authorization"), Some("Bearer synthetic-bearer"));
            if kind == BackendKind::OpenAiResponses {
                let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
                assert_eq!(body["temperature"], 0.5);
                assert_eq!(body["top_p"], 0.75);
            }
        }
    }

    #[test]
    fn astra_gateway_generic_rejects_remote_cleartext_with_a_key() {
        use crate::llm::{BackendConfig, BackendKind};
        let config = BackendConfig::new("legacy", BackendKind::OpenAi).with_base_url("http://gateway.example/v1");
        config.validate().unwrap();
        assert!(config.with_api_key_env("EXAMPLE_KEY").validate().is_err());
    }

    #[test]
    fn astra_gateway_requires_explicit_keyless_access_and_keeps_keys_off_remote_http() {
        use crate::llm::{BackendConfig, BackendKind, Provider, endpoint::Endpoints, test_credentials};
        for kind in [BackendKind::OpenAiChat, BackendKind::OpenAiResponses] {
            let gateway = BackendConfig::new("gateway", kind).with_base_url("http://gateway.example/v1");
            assert!(gateway.validate().is_err());
            let keyless = gateway.with_key_optional(true);
            keyless.validate().unwrap();
            assert!(keyless.clone().with_api_key_env("EXAMPLE_KEY").validate().is_err());
            assert!(keyless.clone().with_api_key_file("/example/key").validate().is_err());
            assert!(keyless.clone().with_base_url("http://api.openai.com/v1").validate().is_err());
            let missing = keyless.with_base_url("https://gateway.example/v1").with_key_optional(false);
            let result = Provider::from_backend(&missing, &Endpoints::default(), &test_credentials());
            assert!(matches!(result, Err(LlmError::AuthError(_))));
        }
    }

    #[tokio::test]
    async fn unsupported_efforts_are_rejected_before_contacting_the_server() {
        let client = Client::new("test").with_base_url("http://127.0.0.1:0/v1");
        for (model, mode) in [("gpt-6.2-astra", "persistent"), ("gpt-6.3-astra", "ultra")] {
            let opts = BuildOpts::new(model, 1024).with_effort(mode);
            let chat = client.clone().with_dialect(Dialect::HostedOpenAi);
            let err = chat.stream(opts.clone(), vec![]).await.err().unwrap();
            assert!(matches!(err, LlmError::InvalidRequest(ref message) if message.contains(mode)), "{err}");
            let err = client.stream_responses(opts, vec![], "fake", None).await.err().unwrap().into_llm();
            assert!(matches!(err, LlmError::InvalidRequest(ref message) if message.contains(mode)), "{err}");
        }
    }

    const SIMPLE: &str = "\
data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"},\"finish_reason\":null}]}

data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}

data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":1,\"total_tokens\":8,\"prompt_cache_hit_tokens\":0,\"prompt_cache_miss_tokens\":7}}

data: [DONE]

";

    #[tokio::test]
    async fn stream_drains_bytes_through_state_machine_to_done() {
        let mut s = Stream::for_test_bytes(SIMPLE);
        let mut events = Vec::new();
        while let Some(ev) = s.next_event().await {
            events.push(ev);
        }
        assert!(s.next_event().await.is_none(), "None after exhaustion");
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
                extra,
            } => {
                assert_eq!(stop_reason.as_deref(), Some("stop"));
                assert_eq!(*input_tokens, Some(7));
                assert_eq!(*output_tokens, Some(1));
                assert_eq!(
                    *extra,
                    Some(UsageExtra::OpenAiCompat(OpenAiCompatUsageExtra {
                        prompt_cache_hit_tokens: 0,
                        prompt_cache_miss_tokens: 7,
                        reasoning_tokens: 0,
                        prompt_cache_write_tokens: 0, ..Default::default()
                    }))
                );
            }
            other => panic!("expected Done, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn cancel_emits_done_with_none_stop_reason() {
        let mut s = Stream::for_test_bytes(SIMPLE);
        s.cancel();
        let ev = s.next_event().await.expect("must emit cancel-Done");
        match ev {
            StreamEvent::Done {
                stop_reason,
                extra,
                ..
            } => {
                assert!(stop_reason.is_none(), "cancel Done.stop_reason must be None");
                assert!(extra.is_none());
            }
            other => panic!("expected Done, got {other:?}"),
        }
        assert!(s.next_event().await.is_none());
    }

    /// Live smoke test against a local OpenAI-compatible server (lemonade /
    /// llama.cpp / Ollama). Gated behind `OPENAI_COMPAT_BASE_URL` so CI and
    /// casual `cargo test` skip it; reads no API key (local servers need
    /// none). The model defaults to a small lemonade Gemma but is
    /// overridable.
    ///
    /// ```sh
    /// OPENAI_COMPAT_BASE_URL=http://localhost:13305/v1 \
    ///   cargo test -p kaijutsu-kernel --lib openai_live \
    ///   -- --ignored --nocapture
    /// ```
    ///
    /// Gemma-4 puts its chain-of-thought in `reasoning_content` and the
    /// answer in `content`, so the state machine surfaces a Thinking block
    /// then a Text block — give it `max_tokens` headroom or the thinking
    /// eats the budget before the answer lands.
    #[tokio::test]
    #[ignore = "requires a local OpenAI-compatible server; run with `cargo test --ignored openai_live`"]
    async fn openai_live_smoke_streams_real_response() {
        let base_url = match std::env::var("OPENAI_COMPAT_BASE_URL") {
            Ok(u) if !u.is_empty() => u,
            _ => return,
        };
        let model = std::env::var("OPENAI_COMPAT_MODEL")
            .unwrap_or_else(|_| "Gemma-4-E4B-it-GGUF".to_string());
        let client = Client::new("lemonade").with_base_url(base_url);
        let opts = BuildOpts::new(model, 4096)
            .with_max_tokens(512)
            .with_system("You are friendly. Respond briefly.");
        let mut stream = client
            .stream(opts, vec![Message::user("hi there")])
            .await
            .expect("stream open must succeed against a healthy local server");
        let mut text = String::new();
        let mut thinking = String::new();
        let mut saw_done = false;
        let mut input_tokens = 0u64;
        let mut output_tokens = 0u64;
        while let Some(ev) = stream.next_event().await {
            match ev {
                StreamEvent::TextDelta(t) => text.push_str(&t),
                StreamEvent::ThinkingDelta(t) => thinking.push_str(&t),
                StreamEvent::Done {
                    input_tokens: it,
                    output_tokens: ot,
                    ..
                } => {
                    saw_done = true;
                    input_tokens = it.unwrap_or(0);
                    output_tokens = ot.unwrap_or(0);
                }
                StreamEvent::Error(e) => panic!("live stream error: {e}"),
                _ => {}
            }
        }
        println!("\n--- server said ---\n{text}\n--- thinking ---\n{thinking}\n--- meta ---");
        println!("tokens: in={input_tokens} out={output_tokens}\n");
        assert!(!text.is_empty(), "live response must include some answer text");
        assert!(saw_done, "live response must terminate with Done");
        assert!(input_tokens > 0, "usage must be captured from trailing chunk");
    }

    /// With a dump directory on the turn's trace, the stream path writes the
    /// body it put on the wire: the file's `body` equals what the server
    /// received, and the header names the request.
    #[tokio::test]
    async fn a_stream_dumps_the_body_the_server_received() {
        use crate::llm::request_dump::{RequestTrace, wait_for_files};
        use kaijutsu_council::test_server::{serve, sse};
        use kaijutsu_types::{ContextId, TurnId};
        let (base, seen) = serve(vec![sse(SIMPLE)]).await;
        let tmp = tempfile::tempdir().unwrap();
        let trace = RequestTrace::new(ContextId::new(), TurnId::new(), 2, Some(tmp.path().to_path_buf()));
        let opts = BuildOpts::new("qwen3.8-flash", 4096).with_system("be brief").with_trace(trace);
        let _stream = Client::new("alibaba")
            .with_base_url(&base)
            .stream(opts, vec![Message::user("let's do a thing")])
            .await
            .unwrap();
        let files = wait_for_files(tmp.path(), 1).await;
        assert_eq!(files.len(), 1);
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
        let wire: serde_json::Value = serde_json::from_str(&seen.lock().unwrap()[0].body).unwrap();
        assert_eq!(v["body"], wire);
        assert_eq!(v["header"]["provider"], "alibaba");
        assert_eq!(v["header"]["step"], 2);
        assert_eq!(v["header"]["attempt"], 1);
        assert_eq!(v["body"]["model"], "qwen3.8-flash");
    }

    /// A request that gets no slot is never sent and leaves no dump.
    #[tokio::test]
    async fn a_request_with_no_slot_leaves_no_dump() {
        use crate::llm::request_dump::{RequestTrace, wait_for_files};
        use kaijutsu_council::test_server::{reply, serve};
        use kaijutsu_types::{ContextId, TurnId};
        let mut busy = reply(429, r#"{"error": {"message": "slow down", "type": "rate_limit"}}"#);
        busy.headers.push(("retry-after", "30".into()));
        let (base, _) = serve(vec![busy]).await;
        let (client, _endpoint) = limited(&base);
        let client = client.with_request_timeout(std::time::Duration::from_millis(100));
        let tmp = tempfile::tempdir().unwrap();
        let trace = RequestTrace::new(ContextId::new(), TurnId::new(), 1, Some(tmp.path().to_path_buf()));
        let opts = || BuildOpts::new("m", 4096).with_trace(trace.clone());
        // The first request is sent (and cools the endpoint): one dump.
        assert!(client.stream(opts(), vec![Message::user("a")]).await.is_err());
        wait_for_files(tmp.path(), 1).await;
        // The second waits for a slot that does not come: no new dump.
        let err = client.stream(opts(), vec![Message::user("b")]).await.err().unwrap();
        assert!(matches!(err, LlmError::RateLimited(_)), "{err:?}");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    fn limited(base: &str) -> (Client, Arc<Endpoint>) {
        let endpoint = crate::llm::endpoint::Endpoints::default().for_url(base).unwrap();
        let client = Client::new("local").with_base_url(base).with_endpoint(endpoint.clone());
        (client, endpoint)
    }

    /// A streamed reply holds its slot until the stream finishes.
    #[tokio::test]
    async fn a_stream_holds_its_slot_until_it_finishes() {
        use kaijutsu_council::test_server::{serve, sse};
        let (base, _) = serve(vec![sse(SIMPLE)]).await;
        let (client, endpoint) = limited(&base);
        let mut stream = client.stream(BuildOpts::new("m", 4096), vec![Message::user("hi")]).await.unwrap();
        assert_eq!(endpoint.status().in_flight, 1);
        let mut first = true;
        while let Some(ev) = stream.next_event().await {
            if first {
                assert_eq!(endpoint.status().in_flight, 1, "held while content arrives: {ev:?}");
                first = false;
            }
            if matches!(ev, StreamEvent::Done { .. }) {
                assert_eq!(endpoint.status().in_flight, 0, "released by the time Done arrives");
            }
        }
        assert!(!first, "the stream delivered events");
        assert_eq!(endpoint.status().in_flight, 0);
    }

    /// A 429 cools the endpoint for its `Retry-After` and fails as
    /// `RateLimited`.
    #[tokio::test]
    async fn a_429_cools_the_endpoint_for_its_retry_after() {
        use kaijutsu_council::test_server::{reply, serve};
        let mut busy = reply(429, r#"{"error": {"message": "slow down", "type": "rate_limit"}}"#);
        busy.headers.push(("retry-after", "3".into()));
        let (base, _) = serve(vec![busy]).await;
        let (client, endpoint) = limited(&base);
        let err = client.stream(BuildOpts::new("m", 4096), vec![Message::user("hi")]).await.err().unwrap();
        assert!(matches!(err, LlmError::RateLimited(_)), "{err:?}");
        let (left, status) = endpoint.status().cooldown.expect("cooling down");
        assert_eq!(status, 429);
        assert!(left > std::time::Duration::from_secs(2) && left <= std::time::Duration::from_secs(3), "{left:?}");
        assert_eq!(endpoint.status().in_flight, 0);
    }

    /// A capacity cut cools the endpoint and the `[DONE]` after it does not
    /// reset the doubling, so parallel callers wait with the one that was cut.
    /// The cut follows an earlier busy round, so it doubles the cooldown.
    ///
    /// Falsified by a cut that leaves the endpoint open for the next request,
    /// or by a `[DONE]` that resets the doubling before the cut counts.
    #[tokio::test]
    async fn a_capacity_cut_cools_the_endpoint() {
        use kaijutsu_council::test_server::{serve, sse};
        let cut = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"insufficient_system_resource\"}]}\n\ndata: [DONE]\n\n";
        let (base, _) = serve(vec![sse(cut)]).await;
        let (client, endpoint) = limited(&base);
        let far = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        endpoint.acquire(far).await.unwrap().answered_with(503, Some(std::time::Duration::ZERO));
        assert_eq!(endpoint.busy_in_a_row(), 1);
        // The earlier round's cooldown ends, so the cut starts a new round.
        tokio::time::sleep(crate::llm::endpoint::MIN_COOLDOWN + std::time::Duration::from_millis(100)).await;
        let mut stream = client.stream(BuildOpts::new("m", 4096), vec![Message::user("hi")]).await.unwrap();
        let mut events = Vec::new();
        while let Some(ev) = stream.next_event().await {
            events.push(ev);
        }
        assert!(matches!(events.as_slice(), [StreamEvent::Error(e)] if e.kind == StreamErrorKind::CapacityCut), "{events:?}");
        let (left, status) = endpoint.status().cooldown.expect("cooling down after a cut");
        assert_eq!(status, 503);
        assert_eq!(endpoint.busy_in_a_row(), 2, "the [DONE] after a cut completes nothing");
        assert!(left > crate::llm::endpoint::FIRST_COOLDOWN, "a second round doubles: {left:?}");
    }

    /// A cut whose connection closes before `[DONE]` cools the endpoint as a
    /// cut with `[DONE]` does.
    ///
    /// Falsified by a failure reported at the source end that skips the slot.
    #[tokio::test]
    async fn a_capacity_cut_without_done_cools_the_endpoint() {
        use kaijutsu_council::test_server::{serve, sse};
        let cut = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"insufficient_system_resource\"}]}\n\n";
        let (base, _) = serve(vec![sse(cut)]).await;
        let (client, endpoint) = limited(&base);
        let mut stream = client.stream(BuildOpts::new("m", 4096), vec![Message::user("hi")]).await.unwrap();
        let mut events = Vec::new();
        while let Some(ev) = stream.next_event().await {
            events.push(ev);
        }
        assert!(matches!(events.as_slice(), [StreamEvent::Error(e)] if e.kind == StreamErrorKind::CapacityCut), "{events:?}");
        let (_, status) = endpoint.status().cooldown.expect("cooling down after a cut");
        assert_eq!(status, 503);
    }

    /// A stream that ends in an error is not a completed answer: a bare
    /// `[DONE]` that ends the reply as truncated leaves the doubling as it was.
    ///
    /// Falsified by a `[DONE]` that resets the doubling before the state
    /// machine says the reply failed.
    #[tokio::test]
    async fn a_stream_that_ends_in_an_error_keeps_the_doubling() {
        use kaijutsu_council::test_server::{serve, sse};
        let bare = "data: {\"choices\":[{\"delta\":{\"content\":\"part\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n";
        let (base, _) = serve(vec![sse(bare)]).await;
        let (client, endpoint) = limited(&base);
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

    /// An error event that means "too much load" cools the endpoint as the
    /// same answer on the HTTP status does: a rate limit as a 429, an
    /// overload as a 503.
    ///
    /// Falsified by an in-stream busy error that leaves the endpoint open.
    #[tokio::test]
    async fn an_in_stream_busy_error_cools_the_endpoint() {
        use kaijutsu_council::test_server::{serve, sse};
        for (kind, status) in [("rate_limit_error", 429), ("overloaded_error", 503)] {
            let body = format!("data: {{\"error\":{{\"message\":\"busy\",\"type\":\"{kind}\"}}}}\n\n");
            let (base, _) = serve(vec![sse(body)]).await;
            let (client, endpoint) = limited(&base);
            let mut stream = client.stream(BuildOpts::new("m", 4096), vec![Message::user("hi")]).await.unwrap();
            let mut events = Vec::new();
            while let Some(ev) = stream.next_event().await {
                events.push(ev);
            }
            assert!(matches!(events.as_slice(), [StreamEvent::Error(_)]), "{kind}: {events:?}");
            let (_, cooled) = endpoint.status().cooldown.unwrap_or_else(|| panic!("{kind}: cooling down"));
            assert_eq!(cooled, status, "{kind}");
        }
    }

    /// A server error event does not mean the endpoint is busy.
    #[tokio::test]
    async fn an_in_stream_server_error_leaves_the_endpoint_open() {
        use kaijutsu_council::test_server::{serve, sse};
        let (base, _) = serve(vec![sse("data: {\"error\":{\"message\":\"boom\",\"type\":\"server_error\"}}\n\n")]).await;
        let (client, endpoint) = limited(&base);
        let mut stream = client.stream(BuildOpts::new("m", 4096), vec![Message::user("hi")]).await.unwrap();
        while stream.next_event().await.is_some() {}
        assert!(endpoint.status().cooldown.is_none());
    }

    /// Drain a stream served from `body`, with the endpoint primed by one busy
    /// answer, and return its events and the doubling left after it.
    async fn close_after(body: &str) -> (Vec<StreamEvent>, u32) {
        use kaijutsu_council::test_server::{serve, sse};
        let (base, _) = serve(vec![sse(body)]).await;
        let (client, endpoint) = limited(&base);
        let mut stream = client.stream(BuildOpts::new("m", 4096), vec![Message::user("hi")]).await.unwrap();
        let far = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        endpoint.acquire(far).await.unwrap().answered_with(503, Some(std::time::Duration::ZERO));
        let mut events = Vec::new();
        while let Some(ev) = stream.next_event().await {
            events.push(ev);
        }
        (events, endpoint.busy_in_a_row())
    }

    /// A seen `finish_reason` ends the reply: a connection that closes before
    /// `[DONE]` ends it with the `Done` `[DONE]` would have brought, and the
    /// answer counts as completed.
    ///
    /// Falsified by a finished reply that fails as a stream that "ended
    /// before Done".
    #[tokio::test]
    async fn a_finished_reply_whose_connection_closes_before_done_ends_with_done() {
        let stop = "data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"},\"finish_reason\":\"stop\"}]}\n\n";
        let (events, busy) = close_after(stop).await;
        assert!(
            matches!(events.last(), Some(StreamEvent::Done { stop_reason: Some(r), .. }) if r == "stop"),
            "{events:?}"
        );
        assert_eq!(busy, 0, "a finished reply completes the answer");
    }

    /// Tool calls a finished reply made run when the connection closes before
    /// `[DONE]`.
    #[tokio::test]
    async fn a_tool_call_reply_whose_connection_closes_before_done_runs_its_calls() {
        let calls = "\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"function\":{\"name\":\"ls\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}

data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}

";
        let (events, _) = close_after(calls).await;
        assert!(
            matches!(events.as_slice(), [StreamEvent::ToolUse { id, .. }, StreamEvent::Done { stop_reason: Some(r), .. }]
                if id == "call_a" && r == "tool_calls"),
            "{events:?}"
        );
    }

    /// Usage that arrives after the `finish_reason` rides on the `Done`, and a
    /// final `data: [DONE]` without its blank line (which the SSE parser drops
    /// at the source end) still ends the reply.
    #[tokio::test]
    async fn usage_after_the_finish_reason_rides_on_the_done_at_close() {
        let body = "\
data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"},\"finish_reason\":\"stop\"}]}

data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":2,\"total_tokens\":9}}

data: [DONE]
";
        let (events, _) = close_after(body).await;
        match events.last() {
            Some(StreamEvent::Done { input_tokens, output_tokens, .. }) => {
                assert_eq!((*input_tokens, *output_tokens), (Some(7), Some(2)));
            }
            other => panic!("expected Done last, got {other:?}"),
        }
    }

    /// A reply that never reached a `finish_reason` is still an error when its
    /// connection closes: it is truncated, as at a bare `[DONE]`, and the
    /// answer is not completed.
    #[tokio::test]
    async fn an_unfinished_reply_whose_connection_closes_is_truncated() {
        let partial = "data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"},\"finish_reason\":null}]}\n\n";
        let (events, busy) = close_after(partial).await;
        assert!(
            matches!(events.last(), Some(StreamEvent::Error(e)) if e.kind == StreamErrorKind::Truncated("no_finish_reason".into())),
            "{events:?}"
        );
        assert!(!events.iter().any(|e| matches!(e, StreamEvent::Done { .. })), "{events:?}");
        assert_eq!(busy, 1, "a truncated reply is not a completed answer");
    }

    /// A reply cut by its provider still reports the cut when the connection
    /// closes before `[DONE]`.
    ///
    /// Falsified by a source end that drops the failure and leaves the turn
    /// to report a stream that "ended before Done".
    #[tokio::test]
    async fn a_failed_finish_without_done_still_reports_the_failure() {
        use kaijutsu_council::test_server::{serve, sse};
        let cut = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"content_filter\"}]}\n\n";
        let (base, _) = serve(vec![sse(cut)]).await;
        let (client, _endpoint) = limited(&base);
        let mut stream = client.stream(BuildOpts::new("m", 4096), vec![Message::user("hi")]).await.unwrap();
        let mut events = Vec::new();
        while let Some(ev) = stream.next_event().await {
            events.push(ev);
        }
        assert!(
            matches!(events.as_slice(), [StreamEvent::Error(e)] if e.kind == StreamErrorKind::ContentFilter),
            "{events:?}"
        );
    }

    /// A stream that reaches `[DONE]` resets the doubling; opening it does
    /// not.
    ///
    /// Falsified by a stream whose end leaves a busy answer counted.
    #[tokio::test]
    async fn a_stream_that_ends_whole_resets_the_doubling() {
        use kaijutsu_council::test_server::{serve, sse};
        let (base, _) = serve(vec![sse(SIMPLE)]).await;
        let (client, endpoint) = limited(&base);
        let mut stream = client.stream(BuildOpts::new("m", 4096), vec![Message::user("hi")]).await.unwrap();
        let far = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        endpoint.acquire(far).await.unwrap().answered_with(503, Some(std::time::Duration::ZERO));
        assert_eq!(endpoint.busy_in_a_row(), 1);
        while stream.next_event().await.is_some() {}
        assert_eq!(endpoint.busy_in_a_row(), 0);
    }

    /// A chat-completions server names a full context with the code
    /// `context_length_exceeded`; the request is not merely invalid.
    ///
    /// Falsified by `InvalidRequest` for that code, or `ContextFull` for
    /// another 400.
    #[tokio::test]
    async fn a_full_context_is_told_from_an_invalid_request() {
        use kaijutsu_council::test_server::{reply, serve};
        let full = reply(400, r#"{"error":{"message":"This model's maximum context length is 8192 tokens.","type":"invalid_request_error","code":"context_length_exceeded"}}"#);
        let other = reply(400, r#"{"error":{"message":"bad tool schema","type":"invalid_request_error","code":"invalid_value"}}"#);
        let (base, _) = serve(vec![full, other]).await;
        let client = Client::new("local").with_base_url(&base);
        let open = || client.stream(BuildOpts::new("m", 1024), vec![Message::user("hi")]);
        let err = open().await.err().expect("refused");
        assert!(matches!(&err, LlmError::ContextFull(m) if m.contains("8192")), "{err:?}");
        let err = open().await.err().expect("refused");
        assert!(matches!(err, LlmError::InvalidRequest(_)), "{err:?}");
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
        let payload = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"}}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":3}}\n\n";
        let mut broken = sse(payload);
        broken.headers.push(("content-length", "100000".into()));
        let (base, _) = serve(vec![sse(payload), broken]).await;
        let client = Client::new("local").with_base_url(&base);
        for clean in [true, false] {
            let mut stream = client.stream(BuildOpts::new("m", 1024), vec![Message::user("hi")]).await.unwrap();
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
