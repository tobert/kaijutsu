//! Nagaya provider adapter over `kaijutsu_council` (`BackendKind::Council`).
//!
//! Ignores `cache_breakpoints`, `thinking_budget`, and `thinking_style`; forwards `controls`
//! (rejecting non-empty controls on models without `control_vectors`).

mod build;
mod decide;
mod reply;
mod generation;

use std::sync::Arc;
use std::time::{Duration, Instant};

use nagaya_api::identity::ServerIdentity;
use kaijutsu_council::{CouncilClient, CouncilError, GenerationEvent, GenerationStream};
use tokio_util::sync::CancellationToken;

use crate::llm::endpoint::{Endpoint, Slot, SlotWaits};
use crate::llm::stream::{BuildOpts, StreamError, StreamErrorKind, StreamEvent};
use crate::llm::{LlmError, LlmResult, Message};

use reply::{Reply, Timing};

/// The deadline of one prompt or turn, which bounds every slot wait in it,
/// and the waits so far.
struct Turn {
    deadline: tokio::time::Instant,
    waits: SlotWaits,
}

impl Clone for Turn {
    fn clone(&self) -> Self {
        Turn { deadline: self.deadline, waits: SlotWaits::default() }
    }
}

/// A client for one `council` backend.
#[derive(Clone, Debug)]
pub struct Client {
    name: String,
    /// The server address, as the request dump names it.
    base_url: String,
    client: CouncilClient,
    /// Bounds each non-streamed call, and each read of a stream.
    timeout: Duration,
    /// The endpoint each turn takes one slot from, held from the identity
    /// read through the reply. `None` only for a client built directly
    /// rather than by `Provider::from_backend`.
    endpoint: Option<Arc<Endpoint>>,
    /// The server's nagaya identity and when it was read. A turn reads
    /// it when none is cached, when the cached one is older than
    /// `identity_max_age`, and after a generation refused for its `thinking`.
    identity: Arc<parking_lot::Mutex<IdentityCell>>,
    identity_max_age: Duration,
    /// The decision specs this client has posted to the server.
    specs: decide::PostedSpecs,
}

/// One read of the nagaya identity, which concurrent turns share.
type IdentityCell = Arc<tokio::sync::OnceCell<(ServerIdentity, tokio::time::Instant)>>;

/// How long a nagaya identity serves turns before the next turn reads
/// it again. A model that gains `thinking` in a redeploy thinks within
/// this time; a model that loses it is read again after the first 400.
const IDENTITY_MAX_AGE: Duration = Duration::from_secs(600);

impl Client {
    /// `name` is the backend name, reported as the provider name.
    pub fn new(name: impl Into<String>, base_url: &str, timeout: Duration) -> LlmResult<Self> {
        let name = name.into();
        let client = CouncilClient::new(base_url, timeout).map_err(|e| to_llm(&name, e))?;
        Ok(Client {
            name,
            base_url: base_url.to_string(),
            client,
            timeout,
            endpoint: None,
            identity: Arc::default(),
            identity_max_age: IDENTITY_MAX_AGE,
            specs: Arc::default(),
        })
    }

    /// Take a slot from `endpoint` for each call to the server.
    pub fn with_endpoint(mut self, endpoint: Arc<Endpoint>) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    /// The same client, reading the nagaya identity again once the
    /// cached one is older than `age`.
    #[cfg(test)]
    fn with_identity_max_age(mut self, age: Duration) -> Self {
        self.identity_max_age = age;
        self
    }

    /// The endpoint this client takes slots from.
    pub fn endpoint(&self) -> Option<&Arc<Endpoint>> {
        self.endpoint.as_ref()
    }

    /// One call to the server through this client's endpoint
    /// ([`crate::llm::endpoint::council_call`]): a slot first, and the same call
    /// again after the cooldown when the server answers 429, all within
    /// `turn`'s deadline. `call` is given each attempt's timeout, the time
    /// left before the deadline and no more than the client's timeout, and
    /// each attempt ends at the deadline. Returns the slot, which a stream
    /// holds until it ends. With no endpoint, the call goes straight out.
    async fn call<T, F, Fut>(&self, turn: &Turn, opens_stream: bool, call: F) -> LlmResult<(Option<Slot>, T)>
    where
        F: FnMut(Duration) -> Fut,
        Fut: std::future::Future<Output = Result<T, CouncilError>>,
    {
        self.call_classified(turn, opens_stream, call).await.map_err(|(_, e)| e)
    }

    async fn call_classified<T, F, Fut>(
        &self,
        turn: &Turn,
        opens_stream: bool,
        mut call: F,
    ) -> Result<(Option<Slot>, T), (StreamErrorKind, LlmError)>
    where
        F: FnMut(Duration) -> Fut,
        Fut: std::future::Future<Output = Result<T, CouncilError>>,
    {
        let mut attempt = || {
            let left = turn.deadline.saturating_duration_since(tokio::time::Instant::now()).min(self.timeout);
            let sent = call(left);
            async move { tokio::time::timeout_at(turn.deadline, sent).await.unwrap_or(Err(CouncilError::Timeout)) }
        };
        let Some(endpoint) = &self.endpoint else {
            return attempt()
                .await
                .map(|v| (None, v))
                .map_err(|e| (error_kind(&e), to_llm(&self.name, e)));
        };
        let answered = if opens_stream {
            crate::llm::endpoint::council_open(endpoint, turn.deadline, &turn.waits, attempt).await
        } else {
            crate::llm::endpoint::council_call(endpoint, turn.deadline, &turn.waits, attempt).await
        };
        tracing::Span::current().record("llm.slot_wait_ms", turn.waits.total().as_millis() as u64);
        match answered {
            Ok((slot, result)) => result
                .map(|v| (Some(slot), v))
                .map_err(|e| (error_kind(&e), to_llm(&self.name, e))),
            Err(no_slot) => Err((
                StreamErrorKind::RateLimited,
                LlmError::RateLimited(format!("council backend '{}': {no_slot}", self.name)),
            )),
        }
    }

    /// The deadline and slot waits of one prompt or turn.
    fn turn(&self) -> Turn {
        Turn { deadline: tokio::time::Instant::now() + self.timeout, waits: SlotWaits::default() }
    }

    pub fn provider_name(&self) -> &str {
        &self.name
    }

    /// The request options a one-shot prompt runs with: thinking off, since a
    /// one-shot wants the answer text and thinking tokens count against
    /// `max_tokens`.
    pub fn one_shot_opts(&self, opts: BuildOpts) -> BuildOpts {
        BuildOpts { decide: None, ride_vibe: false, ..opts.with_effort("none") }
    }

    /// A streamed turn: a nagaya generation after the whole
    /// conversation, on the served model the turn's model names. A model
    /// the server does not serve, or serves without `generate`, is refused
    /// before any generation.
    pub async fn stream(&self, opts: BuildOpts, history: Vec<Message>) -> LlmResult<Stream> {
        build::effort(opts.effort.as_deref())?;
        let turn = self.turn();
        if let Some(path) = opts.decide.clone() {
            return self.stream_decisions(&path, opts, history, turn).await;
        }
        let served = self.served_model(&turn, &opts.model).await?;
        self.stream_generation(opts, history, served, turn).await
    }
}

fn to_llm(name: &str, e: CouncilError) -> LlmError {
    let detail = format!("council backend '{name}': {e}");
    match e {
        CouncilError::Request(_) => LlmError::InvalidRequest(detail),
        CouncilError::Status { status, .. } => LlmError::from_http_status(status, detail),
        CouncilError::Timeout | CouncilError::Transport(_) => LlmError::NetworkError(detail),
        CouncilError::ContextFull { .. } => LlmError::ContextFull(format!(
            "{detail}; exclude blocks with `kj stage exclude`, then fork"
        )),
        CouncilError::Stream { .. }
        | CouncilError::Truncated(_)
        => LlmError::ApiError(detail),
        CouncilError::Decode { .. } | CouncilError::SpecIdMismatch { .. } => LlmError::Protocol(detail),
    }
}

/// The kind of a stream failure that came from the council server. An
/// error event or status maps by its HTTP status; the rest by how the call
/// failed.
fn error_kind(e: &CouncilError) -> StreamErrorKind {
    use StreamErrorKind::*;
    match e {
        CouncilError::Timeout => Timeout,
        CouncilError::Transport(_) | CouncilError::Truncated(_) => Transport,
        CouncilError::Decode { .. } | CouncilError::SpecIdMismatch { .. } => Protocol,
        CouncilError::Request(_) => InvalidRequest,
        CouncilError::ContextFull { .. } => ContextFull,
        CouncilError::Status { status, .. } => status_kind(*status),
        // A council error event names a type, which `status` maps to the status it stands for.
        CouncilError::Stream { .. } => e.status().map_or(ServerError, status_kind),
    }
}

fn status_kind(status: u16) -> StreamErrorKind {
    use StreamErrorKind::*;
    match status {
        429 => RateLimited,
        503 => Overloaded,
        401 | 403 => Auth,
        402 => Billing,
        408 | 504 => Timeout,
        409 | 425 => ServerError,
        400..=499 => InvalidRequest,
        500..=599 => ServerError,
        other => Unknown(other.to_string()),
    }
}

/// A streamed `council` turn as [`StreamEvent`]s.
///
/// [`Self::cancel`] is observed by the next [`Self::next_event`], which drops
/// the HTTP stream (the server cancels the generation when the connection
/// closes) and yields `Done { stop_reason: None }`, the cancel-confirm the
/// server expects.
pub struct Stream {
    name: String,
    inner: Option<GenerationStream>,
    reply: Option<Reply>,
    pending: std::collections::VecDeque<StreamEvent>,
    cancel: CancellationToken,
    finished: bool,
    started: Instant,
    first_token: Option<Duration>,
    /// Released once the stream finishes. Told how the stream ended: its
    /// done event is a completed answer, and an error event with 429 or 503
    /// is a busy one.
    slot: Option<Slot>,
    /// The server identity the reply reports.
    reply_identity: Option<generation::ReplyIdentity>,
    live_council: Option<Arc<crate::llm::stream::LiveCouncilStats>>,
    last_tps_tenths: Option<u32>,
    entropies: Vec<f32>,
}

impl Stream {
    fn cancel_confirm_done(&mut self) -> StreamEvent {
        if let Some(Reply::Decisions(runner)) = self.reply.take() {
            return runner.cancel_done(self.started);
        }
        StreamEvent::Done { stop_reason: None, input_tokens: None, output_tokens: None, extra: None }
    }

    pub async fn next_event(&mut self) -> Option<StreamEvent> {
        loop {
            if self.finished {
                self.slot = None;
                return self.pending.pop_front();
            }
            if self.cancel.is_cancelled() {
                self.finished = true;
                self.inner = None;
                self.pending.clear();
                self.slot = None;
                return Some(self.cancel_confirm_done());
            }
            if let Some(ev) = self.pending.pop_front() {
                return Some(ev);
            }
            if matches!(self.reply, Some(Reply::Decisions(_))) {
                let started = self.started;
                let cancel = self.cancel.clone();
                let outcome = {
                    let Some(Reply::Decisions(runner)) = self.reply.as_mut() else { unreachable!() };
                    let step = runner.step(started);
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => None,
                        out = step => Some(out),
                    }
                };
                match outcome {
                    None => {
                        self.finished = true;
                        self.pending.clear();
                        self.slot = None;
                        return Some(self.cancel_confirm_done());
                    }
                    Some(decide::StepOutcome::Continue) => continue,
                    Some(decide::StepOutcome::Finished(events)) => {
                        self.finished = true;
                        self.reply = None;
                        self.pending.extend(events);
                        continue;
                    }
                    Some(decide::StepOutcome::Failed(err)) => {
                        self.finished = true;
                        self.reply = None;
                        return Some(StreamEvent::Error(err));
                    }
                }
            }
            let inner = self.inner.as_mut()?;
            let cancel = self.cancel.clone();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    self.finished = true;
                    self.inner = None;
                    self.pending.clear();
                    self.slot = None;
                    return Some(self.cancel_confirm_done());
                }
                item = inner.next() => match item {
                    Some(Ok(GenerationEvent::Token(token))) => {
                        let ttft = self.first_token.get_or_insert_with(|| self.started.elapsed());
                        if let Some(tps) = token.tps
                            && tps.is_finite()
                            && tps > 0.0
                        {
                            self.last_tps_tenths = Some((tps * 10.0).round() as u32);
                        }
                        if token.h.is_finite() && token.h >= 0.0 {
                            self.entropies.push(token.h as f32);
                            if self.entropies.len() > 8 {
                                self.entropies.remove(0);
                            }
                        }
                        if let Some(live) = &self.live_council {
                            live.ttft_ms.store(ttft.as_millis().clamp(1, u32::MAX as u128) as u32, std::sync::atomic::Ordering::Relaxed);
                            let phase_str = match token.phase {
                                nagaya_api::generation::Phase::Reasoning => Some("thinking"),
                                nagaya_api::generation::Phase::Content => Some("writing"),
                                nagaya_api::generation::Phase::Call => Some("calling"),
                                nagaya_api::generation::Phase::Unknown => None,
                            };
                            *live.phase.lock() = phase_str;
                            if let Some(tenths) = self.last_tps_tenths {
                                live.tps_tenths.store(tenths, std::sync::atomic::Ordering::Relaxed);
                            }
                            if !self.entropies.is_empty() {
                                let spark = kaijutsu_types::vibe::format_entropy_spark(&self.entropies, 4);
                                *live.entropy_spark.lock() = spark;
                            }
                        }
                        let reply = self.reply.as_mut().expect("the reply lives until done");
                        self.pending.extend(reply.phased(token.phase, &token.piece));
                    }
                    Some(Ok(GenerationEvent::Done(done))) => {
                        self.finished = true;
                        self.inner = None;
                        if let Some(slot) = &self.slot {
                            slot.completed();
                        }
                        let timing = Timing {
                            first_token_ms: self.first_token.unwrap_or_default().as_millis() as u64,
                            wall_ms: self.started.elapsed().as_millis() as u64,
                            last_tps_tenths: self.last_tps_tenths,
                            entropies: std::mem::take(&mut self.entropies),
                        };
                        if let Some(live) = &self.live_council {
                            *live.phase.lock() = None;
                        }
                        let identity = self.reply_identity.take().expect("a stream names its server");
                        let reply = self.reply.take().expect("done comes once");
                        match reply.done(*done, &identity.model, &identity.weight_hash, timing) {
                            Ok(events) => self.pending.extend(events),
                            Err(e) => return Some(StreamEvent::Error(StreamError::new(
                                StreamErrorKind::Protocol,
                                format!("council backend '{}': {e}", self.name),
                            ))),
                        }
                    }
                    Some(Err(e)) => {
                        self.finished = true;
                        self.inner = None;
                        if let Some(slot) = &self.slot {
                            slot.failed_council(&e);
                        }
                        let error = StreamError::new(
                            error_kind(&e),
                            format!("council backend '{}': {e}", self.name),
                        );
                        let cut = matches!(e, CouncilError::Truncated(_));
                        return Some(StreamEvent::Error(if cut { error.with_transport_eof() } else { error }));
                    }
                    None => {
                        self.finished = true;
                        self.inner = None;
                        return Some(StreamEvent::Error(
                            StreamError::new(
                                StreamErrorKind::Transport,
                                format!("council backend '{}': the stream ended before its done event", self.name),
                            )
                            .with_transport_eof(),
                        ));
                    }
                },
            }
        }
    }

    /// Ends the stream at the next poll. Idempotent.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
mod tests {
    use kaijutsu_council::test_server::{reply as http, serve, sse};
    use serde_json::json;

    use super::*;
    use crate::llm::{ToolDefinition, UsageExtra};

    /// A 402 is a refusal that repeating cannot fix.
    #[test]
    fn a_402_is_an_insufficient_balance_error() {
        let e = CouncilError::Status { status: 402, error: None, retry_after: None, body: "pay".into(), request_id: None };
        let err = to_llm("b", e);
        assert!(matches!(&err, LlmError::InsufficientBalance(m) if m.contains("council backend 'b'")), "{err:?}");
    }

    fn opts(max_tokens: u64) -> BuildOpts {
        BuildOpts::new("qwen", max_tokens).with_system("rules").with_effort("none")
    }

    async fn drain(stream: &mut Stream) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        while let Some(ev) = stream.next_event().await {
            out.push(ev);
        }
        out
    }

    use crate::llm::{ContentBlock, MessageContent, Role};

    fn serving(capabilities: serde_json::Value) -> kaijutsu_council::test_server::Reply {
        http(
            200,
            json!({"models": [{"model": "gemma-4", "aliases": ["qwen"], "status": "ready", "weight_hash": "w4",
                               "tokenizer_hash": "t", "template": "x", "engine": "e",
                               "limits": {"context_tokens": 32768, "decision_context_tokens": 3072, "snapshot_bytes": 1,
                                          "contexts_per_decision": 8, "default_timeout_ms": 2000},
                               "capabilities": capabilities}],
                   "limits": {"case_bytes": 1000, "choice_options": 26},
                   "capabilities": []})
            .to_string(),
        )
    }

    fn no_council() -> kaijutsu_council::test_server::Reply {
        http(404, "no such route")
    }

    fn client(base: &str) -> Client {
        Client::new("nagaya", base, Duration::from_secs(5)).unwrap()
    }

    fn snap_id(n: u64) -> String {
        format!("blake3:{n:064x}")
    }

    /// A streamed generation: `content` as one answer token, then `done`
    /// with `head` held, or `null` for 0.
    fn generation(content: &str, calls: serde_json::Value, head: u64) -> kaijutsu_council::test_server::Reply {
        sse(generation_events(content, calls, head))
    }

    /// The events of [`generation`].
    fn generation_events(content: &str, calls: serde_json::Value, head: u64) -> String {
        let mut out = String::new();
        if !content.is_empty() {
            let t = json!({"id": 1, "piece": content, "phase": "content", "p": 0.9, "h": 0.1, "n": 1, "tps": 10.0});
            out.push_str(&format!("event: token\ndata: {t}\n\n"));
        }
        let head = if head == 0 { json!(null) } else { json!(snap_id(head)) };
        let finish = if calls.as_array().is_some_and(|c| !c.is_empty()) { "tool_use" } else { "end_turn" };
        let done = json!({"model": "gemma-4", "content": content, "reasoning": "", "tool_calls": calls, "finish": finish,
                          "usage": {"prompt": 47, "kept": 40, "fed": 7, "completion": 3, "reasoning": 0}, "head": head, "seed": 11,
                          "snapshots": [{"id": snap_id(1), "message": 1, "tokens": 15}]});
        out.push_str(&format!("event: done\ndata: {done}\n\n"));
        out
    }

    fn said(text: &str) -> Message {
        Message { role: Role::Assistant, content: MessageContent::Blocks(vec![ContentBlock::Text { text: text.into() }]), turn_scoped: false }
    }

    fn bodies(seen: &std::sync::Mutex<Vec<kaijutsu_council::test_server::Captured>>, path_prefix: &str) -> Vec<serde_json::Value> {
        seen.lock().unwrap().iter().filter(|c| c.path.starts_with(path_prefix)).map(|c| serde_json::from_str(&c.body).unwrap()).collect()
    }

    /// With a dump directory on the turn's trace, a turn writes the
    /// generation it put on the wire: the file's `body` equals what the
    /// server received, and the header names the backend and the endpoint.
    ///
    /// Falsified by a turn that logs a summary and dumps no body.
    #[tokio::test]
    async fn a_turn_dumps_the_generation_the_server_received() {
        use crate::llm::request_dump::{RequestTrace, wait_for_files};
        use kaijutsu_types::{ContextId, TurnId};
        let (base, seen) = serve(vec![serving(json!(["generate"])), generation("hi", json!([]), 2)]).await;
        let tmp = tempfile::tempdir().unwrap();
        let mut o = opts(64);
        o.trace = Some(Arc::new(RequestTrace::new(ContextId::new(), TurnId::new(), 3, Some(tmp.path().to_path_buf()))));
        drain(&mut client(&base).stream(o, vec![Message::user("u1")]).await.unwrap()).await;
        let files = wait_for_files(tmp.path(), 1).await;
        assert_eq!(files.len(), 1);
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
        assert_eq!(v["body"], bodies(&seen, "/v1/nagaya/generations")[0]);
        assert_eq!(v["header"]["provider"], "nagaya");
        assert_eq!(v["header"]["step"], 3);
        assert!(v["header"]["endpoint_host"].as_str().is_some_and(|h| h.contains("127.0.0.1")), "{}", v["header"]);
    }

    /// A turn's generation names its session and context and carries the
    /// turn span's W3C `traceparent`; the identity read before it is made for
    /// no context.
    ///
    /// Falsified by a generation sent without `session::edge_headers`.
    #[tokio::test]
    async fn a_turns_generation_names_its_session_and_trace() {
        use crate::llm::request_dump::RequestTrace;
        use crate::llm::session::testing::{trace_id, traced};
        use kaijutsu_types::{ContextId, TurnId};
        let (base, seen) = serve(vec![serving(json!(["generate"])), generation("hi", json!([]), 2)]).await;
        let (context, turn) = (ContextId::new(), TurnId::new());
        let mut o = opts(64);
        o.trace = Some(Arc::new(RequestTrace::new(context, turn, 1, None)));
        let client = client(&base);
        let (_, trace) = traced(async { drain(&mut client.stream(o, vec![Message::user("u1")]).await.unwrap()).await }).await;
        let seen = seen.lock().unwrap();
        let sent = seen.iter().find(|r| r.path == "/v1/nagaya/generations").expect("a generation");
        assert_eq!(sent.header("x-session-id"), Some(context.to_string().as_str()));
        assert_eq!(sent.header("x-kaijutsu-context"), Some(context.to_string().as_str()));
        assert_eq!(sent.header("x-kaijutsu-turn"), Some(turn.to_string().as_str()));
        assert_eq!(sent.header("traceparent").map(trace_id), Some(trace.as_str()));
        assert!(seen.iter().filter(|r| r.path != "/v1/nagaya/generations").all(|r| r.header("x-session-id").is_none()));
    }

    /// A served model without `generate` cannot take a turn: the turn is
    /// refused, naming the backend, the model, and what the server serves,
    /// and no generation is sent.
    ///
    /// Falsified by a turn that falls back to another route, or sends a
    /// generation the model cannot run.
    #[tokio::test]
    async fn a_served_model_without_generate_is_refused() {
        let (base, seen) = serve(vec![serving(json!(["reads", "pins"]))]).await;
        let err = client(&base).stream(opts(64), vec![Message::user("hi")]).await.err().unwrap();
        assert!(
            matches!(&err, LlmError::InvalidRequest(m)
                if m.contains("council backend 'nagaya'") && m.contains("gemma-4") && m.contains("generate")),
            "{err:?}"
        );
        let paths: Vec<String> = seen.lock().unwrap().iter().map(|c| c.path.clone()).collect();
        assert_eq!(paths, ["/v1/nagaya/identity"], "only the identity");
    }

    fn ablate_and_add() -> Vec<nagaya_api::control::Control> {
        use nagaya_api::control::{Control, ControlOp};
        let vector = |c: char| nagaya_api::ContentId::parse(format!("blake3:{}", c.to_string().repeat(64))).unwrap();
        vec![
            Control { vector: vector('a'), op: ControlOp::Ablate, strength: 1.0, layers: None },
            Control { vector: vector('b'), op: ControlOp::Add, strength: -0.5, layers: Some([(12, 1.0), (3, 0.25)].into()) },
        ]
    }

    /// A turn on a served model that declares `control_vectors` sends the
    /// context's control list, in order, with its layers, and the request dump
    /// records the same body.
    ///
    /// Falsified by a generation that sends `control: []`, reorders the list,
    /// or drops the layers.
    #[tokio::test]
    async fn a_turn_sends_the_control_list_in_order() {
        use crate::llm::request_dump::{RequestTrace, wait_for_files};
        use kaijutsu_types::{ContextId, TurnId};
        let (base, seen) = serve(vec![serving(json!(["generate", "control_vectors"])), generation("hi", json!([]), 2)]).await;
        let tmp = tempfile::tempdir().unwrap();
        let mut o = opts(64);
        o.controls = ablate_and_add();
        o.trace = Some(Arc::new(RequestTrace::new(ContextId::new(), TurnId::new(), 1, Some(tmp.path().to_path_buf()))));
        drain(&mut client(&base).stream(o, vec![Message::user("u1")]).await.unwrap()).await;
        let body = &bodies(&seen, "/v1/nagaya/generations")[0];
        let expected = json!([
            {"vector": format!("blake3:{}", "a".repeat(64)), "op": "ablate", "strength": 1.0},
            {"vector": format!("blake3:{}", "b".repeat(64)), "op": "add", "strength": -0.5, "layers": {"3": 0.25, "12": 1.0}},
        ]);
        assert_eq!(body["context"]["control"], expected);
        let files = wait_for_files(tmp.path(), 1).await;
        let dumped: serde_json::Value = serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
        assert_eq!(dumped["body"]["context"]["control"], expected, "the dump shows the control list");
    }

    /// A turn with no control list sends none.
    #[tokio::test]
    async fn a_turn_with_no_control_list_sends_no_control_member() {
        let (base, seen) = serve(vec![serving(json!(["generate", "control_vectors"])), generation("hi", json!([]), 2)]).await;
        drain(&mut client(&base).stream(opts(64), vec![Message::user("u1")]).await.unwrap()).await;
        assert!(bodies(&seen, "/v1/nagaya/generations")[0]["context"].get("control").is_none());
    }

    /// A served model that does not declare `control_vectors` is refused a
    /// control list, naming the backend, the model, and what it declares, and
    /// no generation is sent.
    ///
    /// Falsified by dropping the list and sending the turn without it.
    #[tokio::test]
    async fn a_served_model_without_control_vectors_is_refused_a_control_list() {
        let (base, seen) = serve(vec![serving(json!(["generate", "thinking"]))]).await;
        let mut o = opts(64);
        o.controls = ablate_and_add();
        let err = client(&base).stream(o, vec![Message::user("hi")]).await.err().unwrap();
        assert!(
            matches!(&err, LlmError::InvalidRequest(m)
                if m.contains("council backend 'nagaya'") && m.contains("gemma-4") && m.contains("control_vectors")
                    && m.contains("generate, thinking") && m.contains("2 control item") && m.contains("kj context control clear")),
            "{err:?}"
        );
        let paths: Vec<String> = seen.lock().unwrap().iter().map(|c| c.path.clone()).collect();
        assert_eq!(paths, ["/v1/nagaya/identity"], "only the identity");
    }

    /// An identity whose server lists `server_caps` and whose one model
    /// lists `generate` and reads `inputs`.
    fn serving_media(server_caps: serde_json::Value, inputs: serde_json::Value) -> kaijutsu_council::test_server::Reply {
        http(
            200,
            json!({"models": [{"model": "lfm3-omni", "aliases": ["qwen"], "status": "ready", "weight_hash": "w",
                               "tokenizer_hash": "t", "template": "x", "engine": "e",
                               "limits": {"context_tokens": 32768, "decision_context_tokens": 3072, "snapshot_bytes": 1,
                                          "contexts_per_decision": 8, "default_timeout_ms": 2000},
                               "capabilities": ["generate"],
                               "media": {"inputs": inputs, "outputs": []}}],
                   "limits": {"case_bytes": 1000, "choice_options": 26},
                   "capabilities": server_caps})
            .to_string(),
        )
    }

    /// The bytes of a test image, as text so the scripted server's captured
    /// body compares directly.
    const PICTURE: &[u8] = b"not really a png";

    /// A user message that says `look` and shows [`PICTURE`] as a resolved
    /// CAS image.
    fn look_at_picture() -> Message {
        use base64::Engine as _;
        Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![
                ContentBlock::Text { text: "look".into() },
                ContentBlock::Media {
                    hash: kaijutsu_cas::ContentHash::from_data(PICTURE).to_string(),
                    media_type: "image/png".into(),
                    data_base64: Some(base64::engine::general_purpose::STANDARD.encode(PICTURE)),
                },
            ]),
            turn_scoped: false,
        }
    }

    fn picture_put() -> kaijutsu_council::test_server::Reply {
        let id = nagaya_api::content_id(PICTURE);
        http(201, json!({"id": id, "mime": "image/png", "bytes": PICTURE.len()}).to_string())
    }

    /// An image the served model reads is put at its full content id and
    /// sent as an object part, in place among the message's text.
    ///
    /// Falsified by a turn that keeps the marker, or sends the object without
    /// putting it.
    #[tokio::test]
    async fn an_image_the_model_reads_is_put_and_sent_as_an_object() {
        let (base, seen) = serve(vec![
            serving_media(json!(["objects"]), json!(["image/png"])),
            http(404, ""),
            picture_put(),
            generation("a cat", json!([]), 2),
        ])
        .await;
        drain(&mut client(&base).stream(opts(64), vec![look_at_picture()]).await.unwrap()).await;
        let id = nagaya_api::content_id(PICTURE);
        let object = format!("/v1/nagaya/objects/{id}");
        let requests: Vec<(String, String)> = seen.lock().unwrap().iter().map(|c| (c.method.clone(), c.path.clone())).collect();
        assert_eq!(
            requests,
            [
                ("GET".to_string(), "/v1/nagaya/identity".to_string()),
                ("HEAD".to_string(), object.clone()),
                ("PUT".to_string(), object.clone()),
                ("POST".to_string(), "/v1/nagaya/generations".to_string()),
            ]
        );
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen[2].header("content-type"), Some("image/png"));
            assert_eq!(seen[2].body.as_bytes(), PICTURE);
        }
        let body = &bodies(&seen, "/v1/nagaya/generations")[0];
        let user = body["context"]["messages"].as_array().unwrap().iter().rfind(|m| m["role"] == "user").unwrap().clone();
        assert_eq!(user["content"], json!([{"type": "text", "text": "look"}, {"type": "object", "id": id, "mime": "image/png"}]));
    }

    /// A served model that does not read a type is refused it before any
    /// generation: the answer names the model and the type, and only the
    /// identity is fetched. A type the model reads, and a type the server holds
    /// no objects for, are told apart.
    ///
    /// Falsified by an answer that reads the type from the file name, or that
    /// skips the object check.
    #[tokio::test]
    async fn media_the_served_model_does_not_read_is_refused_before_any_request() {
        let (base, seen) = serve(vec![serving_media(json!(["objects"]), json!(["image/png"]))]).await;
        let c = client(&base);
        assert_eq!(c.media_refusal("qwen", "image/png").await.unwrap(), None);
        let why = c.media_refusal("qwen", "video/mp4").await.unwrap().expect("a refusal");
        assert!(why.contains("lfm3-omni") && why.contains("video/mp4"), "{why}");
        assert_eq!(seen.lock().unwrap().len(), 1, "one identity read, cached for the second answer");

        let (base, _) = serve(vec![serving_media(json!([]), json!(["image/png"]))]).await;
        let why = client(&base).media_refusal("qwen", "image/png").await.unwrap().expect("a refusal");
        assert!(why.contains("holds no objects"), "{why}");
    }

    /// A user message that says `listen` and carries `CLIP` as a resolved
    /// CAS audio object.
    const CLIP: &[u8] = b"not really a wav";

    fn listen_to_clip() -> Message {
        use base64::Engine as _;
        Message {
            role: Role::User,
            content: MessageContent::Blocks(vec![
                ContentBlock::Text { text: "listen".into() },
                ContentBlock::Media {
                    hash: kaijutsu_cas::ContentHash::from_data(CLIP).to_string(),
                    media_type: "audio/wav".into(),
                    data_base64: Some(base64::engine::general_purpose::STANDARD.encode(CLIP)),
                },
            ]),
            turn_scoped: false,
        }
    }

    /// An audio object the served model reads goes as an object part with its
    /// own media type.
    ///
    /// Falsified by a place step that only sends images.
    #[tokio::test]
    async fn audio_the_model_reads_is_put_and_sent_as_an_object() {
        let id = nagaya_api::content_id(CLIP);
        let (base, seen) = serve(vec![
            serving_media(json!(["objects"]), json!(["audio/wav"])),
            http(404, ""),
            http(201, json!({"id": id, "mime": "audio/wav", "bytes": CLIP.len()}).to_string()),
            generation("a tone", json!([]), 2),
        ])
        .await;
        drain(&mut client(&base).stream(opts(64), vec![listen_to_clip()]).await.unwrap()).await;
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen[2].header("content-type"), Some("audio/wav"));
            assert_eq!(seen[2].body.as_bytes(), CLIP);
        }
        let body = &bodies(&seen, "/v1/nagaya/generations")[0];
        let user = body["context"]["messages"].as_array().unwrap().iter().rfind(|m| m["role"] == "user").unwrap().clone();
        assert_eq!(user["content"], json!([{"type": "text", "text": "listen"}, {"type": "object", "id": id, "mime": "audio/wav"}]));
    }

    /// Media whose CAS record names no type keeps the resolver's bytes but
    /// no label, so it is a marker that says the type is not recorded, not a
    /// claim about what the model reads, and nothing is put.
    #[tokio::test]
    async fn media_whose_type_is_not_recorded_is_a_marker_that_says_so() {
        for unrecorded in [kaijutsu_types::ContentType::Media.as_mime(), "application/octet-stream"] {
            let mut message = look_at_picture();
            if let MessageContent::Blocks(blocks) = &mut message.content
                && let Some(ContentBlock::Media { media_type, .. }) = blocks.get_mut(1)
            {
                *media_type = unrecorded.to_string();
            }
            let (base, seen) = serve(vec![serving_media(json!(["objects"]), json!(["image/png"])), generation("ok", json!([]), 2)]).await;
            drain(&mut client(&base).stream(opts(64), vec![message]).await.unwrap()).await;
            let methods: Vec<String> = seen.lock().unwrap().iter().map(|c| c.method.clone()).collect();
            assert_eq!(methods, ["GET", "POST"], "{unrecorded}");
            let body = &bodies(&seen, "/v1/nagaya/generations")[0];
            let user = body["context"]["messages"].as_array().unwrap().iter().rfind(|m| m["role"] == "user").unwrap().clone();
            let text = user["content"].as_str().unwrap_or_default().to_string();
            assert!(text.contains("its media type is not recorded in CAS"), "{unrecorded}: {text}");
        }
    }

    /// Audio the served model does not read is a marker that names its type.
    #[tokio::test]
    async fn audio_the_model_cannot_read_is_a_marker_naming_its_type() {
        let (base, seen) = serve(vec![serving_media(json!(["objects"]), json!(["image/png"])), generation("ok", json!([]), 2)]).await;
        drain(&mut client(&base).stream(opts(64), vec![listen_to_clip()]).await.unwrap()).await;
        let methods: Vec<String> = seen.lock().unwrap().iter().map(|c| c.method.clone()).collect();
        assert_eq!(methods, ["GET", "POST"]);
        let body = &bodies(&seen, "/v1/nagaya/generations")[0];
        let user = body["context"]["messages"].as_array().unwrap().iter().rfind(|m| m["role"] == "user").unwrap().clone();
        let text = user["content"].as_str().unwrap_or_default().to_string();
        assert!(text.starts_with("listen\n[media ") && text.contains("(audio/wav)") && text.contains("does not read audio/wav"), "{text}");
    }

    /// An image the server already holds is not put again.
    #[tokio::test]
    async fn a_held_image_is_not_put_again() {
        let (base, seen) = serve(vec![
            serving_media(json!(["objects"]), json!(["image/png"])),
            http(200, ""),
            generation("a cat", json!([]), 2),
        ])
        .await;
        drain(&mut client(&base).stream(opts(64), vec![look_at_picture()]).await.unwrap()).await;
        let methods: Vec<String> = seen.lock().unwrap().iter().map(|c| c.method.clone()).collect();
        assert_eq!(methods, ["GET", "HEAD", "POST"]);
    }

    /// An image the served model does not read, or that a server without
    /// `objects` cannot hold, stays a marker that says why, and nothing is
    /// put.
    #[tokio::test]
    async fn an_image_the_model_cannot_read_is_a_marker_that_says_why() {
        for (server_caps, inputs, why) in [
            (json!(["objects"]), json!(["audio/wav"]), "lfm3-omni does not read image/png"),
            (json!([]), json!(["image/png"]), "the server holds no objects"),
        ] {
            let (base, seen) = serve(vec![serving_media(server_caps, inputs), generation("ok", json!([]), 2)]).await;
            drain(&mut client(&base).stream(opts(64), vec![look_at_picture()]).await.unwrap()).await;
            let methods: Vec<String> = seen.lock().unwrap().iter().map(|c| c.method.clone()).collect();
            assert_eq!(methods, ["GET", "POST"], "{why}");
            let body = &bodies(&seen, "/v1/nagaya/generations")[0];
            let user = body["context"]["messages"].as_array().unwrap().iter().rfind(|m| m["role"] == "user").unwrap().clone();
            let text = user["content"].as_str().unwrap_or_default().to_string();
            assert!(text.starts_with("look\n[media ") && text.contains(why), "{text}");
        }
    }

    /// A put that fails fails the turn; the image is not quietly dropped.
    #[tokio::test]
    async fn a_failed_put_fails_the_turn() {
        let (base, seen) = serve(vec![serving_media(json!(["objects"]), json!(["image/png"])), http(404, ""), http(413, "{}")]).await;
        let err = client(&base).stream(opts(64), vec![look_at_picture()]).await.err().unwrap();
        assert!(format!("{err}").contains("413"), "{err}");
        assert!(seen.lock().unwrap().iter().all(|c| c.path != "/v1/nagaya/generations"), "no generation was sent");
    }

    /// A server without a nagaya identity answers the identity with 404, and a
    /// turn on it is refused, saying so, and sends nothing else.
    ///
    /// Falsified by a turn that tries another route.
    #[tokio::test]
    async fn a_server_without_council_v2_is_refused() {
        let (base, seen) = serve(vec![no_council()]).await;
        let err = client(&base).stream(opts(64), vec![Message::user("hi")]).await.err().unwrap();
        assert!(
            matches!(&err, LlmError::InvalidRequest(m)
                if m.contains("council backend 'nagaya'") && m.contains("404") && m.contains("no nagaya identity")),
            "{err:?}"
        );
        assert_eq!(seen.lock().unwrap().len(), 1, "only the identity");
    }

    /// On a nagaya server that lists `generate`, every turn is one
    /// generation that sends the whole conversation, with `snap` on the
    /// system message, each user turn, and each run of tool results, and
    /// nothing else: no context `PUT`, no context id. The next turn sends
    /// the reply as the server wrote it, its call under the server's id,
    /// and the tool result naming that id. A head the server did not hold
    /// changes nothing.
    ///
    /// Falsified by a provider that keeps a context record on the server,
    /// sends only the new messages, mints its own call ids, or snaps an
    /// assistant message.
    #[tokio::test]
    async fn a_turn_sends_the_whole_conversation_and_no_put() {
        let (base, seen) = serve(vec![
            serving(json!(["generate", "pins"])),
            generation("", json!([{"id": "c0", "name": "ls", "input": {"path": "/tmp"}}]), 0),
            generation("Two files.", json!([]), 3),
        ])
        .await;
        let c = client(&base);
        let mut o = opts(64);
        o.tools = vec![ToolDefinition { name: "ls".into(), description: "List.".into(), input_schema: json!({"type": "object"}) }];
        let mut history = vec![Message::user("list /tmp")];
        let opened = c.stream(o.clone(), history.clone()).await;
        let paths = || -> Vec<String> { seen.lock().unwrap().iter().map(|c| format!("{} {}", c.method, c.path)).collect() };
        assert_eq!(paths(), ["GET /v1/nagaya/identity", "POST /v1/nagaya/generations"], "one generation and no PUT");
        let first = drain(&mut opened.unwrap()).await;
        let Some(StreamEvent::ToolUse { id, name, input, .. }) = first.first().cloned() else { panic!("{first:?}") };
        assert_eq!((id.as_str(), name.as_str(), input), ("c0", "ls", json!({"path": "/tmp"})));
        let Some(StreamEvent::Done { stop_reason, input_tokens, extra: Some(crate::llm::UsageExtra::Council(x)), .. }) = first.last() else {
            panic!("{first:?}")
        };
        assert_eq!((stop_reason.as_deref(), *input_tokens, x.kept, x.seed, x.model.as_str()), (Some("tool_use"), Some(47), 40, Some(11), "gemma-4"));

        history.push(Message { role: Role::Assistant, content: MessageContent::Blocks(vec![ContentBlock::ToolUse { id, name, input: json!({"path": "/tmp"}), signature: None }]), turn_scoped: false });
        history.push(Message::tool_results(vec![ContentBlock::ToolResult { tool_use_id: "c0".into(), content: "a\nb".into(), is_error: false }]));
        let second = drain(&mut c.stream(o, history).await.unwrap()).await;
        assert!(second.iter().any(|e| matches!(e, StreamEvent::TextDelta(t) if t == "Two files.")), "{second:?}");

        assert_eq!(paths(), ["GET /v1/nagaya/identity", "POST /v1/nagaya/generations", "POST /v1/nagaya/generations"]);
        let gens = bodies(&seen, "/v1/nagaya/generations");
        let tools = json!([{"name": "ls", "description": "List.", "input_schema": {"type": "object"}}]);
        assert_eq!(
            gens[0],
            json!({"model": "gemma-4", "context": {"thinking": false, "tools": tools,
                               "messages": [{"role": "system", "content": "rules", "snap": true},
                                            {"role": "user", "content": "list /tmp", "snap": true}]},
                   "max_tokens": 64, "stream": true})
        );
        assert_eq!(
            gens[1]["context"]["messages"],
            json!([{"role": "system", "content": "rules", "snap": true},
                   {"role": "user", "content": "list /tmp", "snap": true},
                   {"role": "assistant", "tool_calls": [{"id": "c0", "name": "ls", "input": {"path": "/tmp"}}]},
                   {"role": "tool", "tool_call_id": "c0", "content": "a\nb", "snap": true}])
        );
        assert_eq!(gens[1]["context"]["tools"], tools);
    }

    /// A conversation that changed under the kernel, such as one with an
    /// excluded turn, is sent as it now stands: the server starts from the
    /// prefix it shares with what it holds.
    ///
    /// Falsified by a provider that sends history the kernel no longer has.
    #[tokio::test]
    async fn a_shorter_conversation_is_sent_as_it_stands() {
        let (base, seen) = serve(vec![serving(json!(["generate"])), generation("r2", json!([]), 4), generation("r3", json!([]), 5)]).await;
        let c = client(&base);
        drain(&mut c.stream(opts(64), vec![Message::user("u1"), said("r1"), Message::user("u2")]).await.unwrap()).await;
        drain(&mut c.stream(opts(64), vec![Message::user("u1"), said("r1"), Message::user("u3")]).await.unwrap()).await;
        let gens = bodies(&seen, "/v1/nagaya/generations");
        let contents: Vec<Vec<serde_json::Value>> = gens
            .iter()
            .map(|g| g["context"]["messages"].as_array().unwrap().iter().map(|m| m["content"].clone()).collect())
            .collect();
        assert_eq!(contents, [vec![json!("rules"), json!("u1"), json!("r1"), json!("u2")], vec![json!("rules"), json!("u1"), json!("r1"), json!("u3")]]);
    }

    /// A generation whose prompt leaves no room is `context_full`, which the
    /// kernel reads as a full context.
    ///
    /// Falsified by a 413 mapped to an invalid request.
    #[tokio::test]
    async fn a_context_full_generation_is_a_full_context() {
        let full = http(413, json!({"error": {"type": "context_full", "message": "the prompt takes 32768 of 32768 tokens"}}).to_string());
        let (base, _) = serve(vec![serving(json!(["generate"])), full]).await;
        let err = client(&base).stream(opts(64), vec![Message::user("hi")]).await.err().unwrap();
        assert!(matches!(&err, LlmError::ContextFull(m) if m.contains("32768") && m.contains("fork")), "{err:?}");
        assert_eq!(err.category_and_code(), (kaijutsu_types::ErrorCategory::Context, Some("full")));
    }

    /// A turn's model names a served model by its `model` or an alias, and
    /// the generation names it by its `model`. A model the server does not
    /// serve is refused before any generation, naming the ones it serves.
    ///
    /// Falsified by a generation that sends the alias, or one sent for a
    /// model the server lacks.
    #[tokio::test]
    async fn a_turn_names_its_served_model_and_one_the_server_lacks_is_refused() {
        let (base, seen) = serve(vec![serving(json!(["generate"])), generation("hi", json!([]), 2)]).await;
        let c = client(&base);
        drain(&mut c.stream(opts(64), vec![Message::user("u1")]).await.unwrap()).await;
        assert_eq!(bodies(&seen, "/v1/nagaya/generations")[0]["model"], "gemma-4", "the alias qwen routes to gemma-4");
        let mut other = opts(64);
        other.model = "llama".into();
        let err = c.stream(other, vec![Message::user("u1")]).await.err().unwrap();
        assert!(matches!(&err, LlmError::InvalidRequest(m) if m.contains("\"llama\"") && m.contains("it serves gemma-4")), "{err:?}");
        assert_eq!(seen.lock().unwrap().len(), 2, "the identity and one generation");
    }

    /// A turn sends `thinking: true` only to a model that declares
    /// `thinking` and when the turn wants thinking: with no effort, or an
    /// effort other than `none`. A model without `thinking` gets `false`
    /// when the turn names no effort. A turn that asks such a model for an
    /// effort is refused before any generation.
    ///
    /// Falsified by a turn that sends `true` to a model without `thinking`,
    /// sends `false` to one with it when no effort is named, or drops an
    /// asked effort without a word.
    #[tokio::test]
    async fn a_turn_thinks_only_on_a_model_that_declares_thinking() {
        let sent = |capabilities: serde_json::Value, effort: Option<&str>| {
            let effort = effort.map(str::to_string);
            async move {
                let (base, seen) = serve(vec![serving(capabilities), generation("hi", json!([]), 2)]).await;
                let mut o = opts(64);
                o.effort = effort;
                let opened = match client(&base).stream(o, vec![Message::user("u1")]).await {
                    Ok(mut s) => {
                        drain(&mut s).await;
                        Ok(())
                    }
                    Err(e) => Err(e),
                };
                (opened, bodies(&seen, "/v1/nagaya/generations").first().map(|g| g["context"]["thinking"].clone()))
            }
        };
        let (ok, thinking) = sent(json!(["generate", "thinking"]), None).await;
        assert!(ok.is_ok(), "{ok:?}");
        assert_eq!(thinking, Some(json!(true)), "a thinking model thinks when the turn names no effort");
        let (_, thinking) = sent(json!(["generate", "thinking"]), Some("low")).await;
        assert_eq!(thinking, Some(json!(true)));
        let (_, thinking) = sent(json!(["generate", "thinking"]), Some("none")).await;
        assert_eq!(thinking, Some(json!(false)), "effort none turns thinking off");
        let (ok, thinking) = sent(json!(["generate"]), None).await;
        assert!(ok.is_ok(), "{ok:?}");
        assert_eq!(thinking, Some(json!(false)), "a model without thinking gets false");
        let (_, thinking) = sent(json!(["generate"]), Some("none")).await;
        assert_eq!(thinking, Some(json!(false)));
        let (err, thinking) = sent(json!(["generate"]), Some("medium")).await;
        assert!(matches!(&err, Err(LlmError::InvalidRequest(m)) if m.contains("thinking") && m.contains("medium")), "{err:?}");
        assert_eq!(thinking, None, "nothing is sent");
    }

    /// The `thinking` sent by each generation, in order.
    fn sent_thinking(seen: &std::sync::Mutex<Vec<kaijutsu_council::test_server::Captured>>) -> Vec<serde_json::Value> {
        bodies(seen, "/v1/nagaya/generations").iter().map(|g| g["context"]["thinking"].clone()).collect()
    }

    /// A generation refused with a 400 naming `thinking` drops the cached
    /// identity, and the next turn reads it again. Here the model lost
    /// `thinking` in a redeploy between two turns.
    ///
    /// Falsified by a cached identity that outlives the 400, so the next
    /// turn sends the refused `thinking: true` without asking.
    #[tokio::test]
    async fn a_generation_refused_for_thinking_reads_the_identity_again() {
        let refused = http(
            400,
            json!({"error": {"type": "invalid_request", "param": "thinking",
                             "message": "nothing ran: gemma-4 does not declare thinking; send thinking: false"}})
            .to_string(),
        );
        let (base, seen) = serve(vec![
            serving(json!(["generate", "thinking"])),
            generation("a", json!([]), 2),
            refused,
            serving(json!(["generate"])),
            generation("b", json!([]), 3),
        ])
        .await;
        let c = client(&base);
        let mut o = opts(64);
        o.effort = None;
        drain(&mut c.stream(o.clone(), vec![Message::user("u1")]).await.unwrap()).await;
        let err = c.stream(o.clone(), vec![Message::user("u2")]).await.err().unwrap();
        assert!(matches!(&err, LlmError::InvalidRequest(_) | LlmError::ApiError(_)), "{err:?}");
        drain(&mut c.stream(o, vec![Message::user("u3")]).await.unwrap()).await;
        let paths: Vec<String> = seen.lock().unwrap().iter().map(|c| c.path.clone()).collect();
        assert_eq!(
            paths,
            ["/v1/nagaya/identity", "/v1/nagaya/generations", "/v1/nagaya/generations", "/v1/nagaya/identity", "/v1/nagaya/generations"]
        );
        assert_eq!(sent_thinking(&seen), [json!(true), json!(true), json!(false)]);
    }

    /// An identity older than the client's limit is read again on the next
    /// turn, so a model that gains `thinking` in a redeploy thinks from then
    /// on. No 400 tells a client about a gain, since `false` is always
    /// allowed.
    ///
    /// Falsified by an identity read once for the client's life.
    #[tokio::test]
    async fn an_old_identity_is_read_again_and_a_gained_thinking_is_used() {
        let (base, seen) = serve(vec![
            serving(json!(["generate"])),
            generation("a", json!([]), 2),
            serving(json!(["generate", "thinking"])),
            generation("b", json!([]), 3),
        ])
        .await;
        let c = client(&base).with_identity_max_age(Duration::ZERO);
        let mut o = opts(64);
        o.effort = None;
        drain(&mut c.stream(o.clone(), vec![Message::user("u1")]).await.unwrap()).await;
        drain(&mut c.stream(o, vec![Message::user("u2")]).await.unwrap()).await;
        assert_eq!(sent_thinking(&seen), [json!(false), json!(true)]);
        assert_eq!(seen.lock().unwrap().iter().filter(|c| c.path == "/v1/nagaya/identity").count(), 2);
    }

    /// A conversation that ends with an assistant message has nothing to
    /// reply to and is refused before any generation.
    #[tokio::test]
    async fn a_conversation_that_ends_with_the_assistant_is_refused() {
        let (base, seen) = serve(vec![serving(json!(["generate"]))]).await;
        let err = client(&base).stream(opts(64), vec![Message::user("u1"), said("r1")]).await.err().unwrap();
        assert!(matches!(&err, LlmError::InvalidRequest(m) if m.contains("assistant")), "{err:?}");
        assert_eq!(seen.lock().unwrap().len(), 1, "only the identity");
    }

    #[test]
    fn an_mk_error_maps_to_its_stream_kind() {
        let status = |status: u16| CouncilError::Status { status, error: None, retry_after: None, body: String::new(), request_id: None };
        let council = |r#type| CouncilError::Stream { error: nagaya_api::ErrorBody::new(r#type, "m").error, request_id: None };
        let cases = [
            (status(503), StreamErrorKind::Overloaded),
            (status(429), StreamErrorKind::RateLimited),
            (status(500), StreamErrorKind::ServerError),
            (status(504), StreamErrorKind::Timeout),
            (status(400), StreamErrorKind::InvalidRequest),
            (CouncilError::Timeout, StreamErrorKind::Timeout),
            (CouncilError::Transport("reset".into()), StreamErrorKind::Transport),
            (CouncilError::Truncated("x".into()), StreamErrorKind::Transport),
            (CouncilError::Decode { what: "w", message: "m".into(), body: String::new() }, StreamErrorKind::Protocol),
            (council(nagaya_api::ErrorType::ModelUnavailable), StreamErrorKind::Overloaded),
            (council(nagaya_api::ErrorType::Busy), StreamErrorKind::RateLimited),
            (council(nagaya_api::ErrorType::Timeout), StreamErrorKind::Timeout),
            (council(nagaya_api::ErrorType::InvalidRequest), StreamErrorKind::ServerError),
        ];
        for (error, kind) in cases {
            assert_eq!(error_kind(&error), kind, "{error}");
        }
    }

    /// A body the client cannot read, or a permanent 4xx, is not sent again;
    /// the transient statuses are.
    #[test]
    fn to_llm_stops_permanent_failures_and_keeps_transient_ones() {
        let status = |status: u16| CouncilError::Status { status, error: None, retry_after: None, body: String::new(), request_id: None };
        for n in [401, 403, 404, 422] {
            assert!(!matches!(to_llm("c", status(n)), LlmError::ApiError(_) | LlmError::RateLimited(_)), "{n}");
        }
        for n in [408, 409, 425, 500, 503] {
            assert!(matches!(to_llm("c", status(n)), LlmError::ApiError(_)), "{n}");
        }
        let decode = CouncilError::Decode { what: "w", message: "m".into(), body: String::new() };
        assert!(matches!(to_llm("c", decode), LlmError::Protocol(_)));
        assert_eq!(error_kind(&status(425)), StreamErrorKind::ServerError);
        assert_eq!(error_kind(&status(409)), StreamErrorKind::ServerError);
    }

    #[tokio::test]
    async fn a_stream_cut_before_done_is_an_error_event() {
        let events = generation_events("Hello.", json!([]), 2);
        let cut = &events[..events.find("event: done").unwrap()];
        let (base, _) = serve(vec![serving(json!(["generate"])), sse(cut)]).await;
        let mut stream = client(&base).stream(opts(64), vec![Message::user("hi")]).await.unwrap();
        let events = drain(&mut stream).await;
        assert!(matches!(events.last(), Some(StreamEvent::Error(e))
            if e.kind == StreamErrorKind::Transport && e.message.contains("before its done event")), "{events:?}");
        assert!(!events.iter().any(|e| matches!(e, StreamEvent::Done { .. })));
    }

    #[tokio::test]
    async fn cancel_yields_the_cancel_confirm_done() {
        let mut slow = generation("Hello.", json!([]), 2);
        slow.stall = Some(Duration::from_secs(3));
        let (base, _) = serve(vec![serving(json!(["generate"])), slow]).await;
        let mut stream = client(&base).stream(opts(64), vec![Message::user("hi")]).await.unwrap();
        stream.cancel();
        let events = drain(&mut stream).await;
        assert!(
            matches!(events.as_slice(), [StreamEvent::Done { stop_reason: None, input_tokens: None, .. }]),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn cancel_with_buffered_pending_events_yields_cancel_confirm_done() {
        let mut stream = Stream {
            name: "nagaya".into(),
            inner: None,
            reply: None,
            pending: std::collections::VecDeque::from([
                StreamEvent::TextStart,
                StreamEvent::TextDelta("buffered".into()),
                StreamEvent::TextEnd,
            ]),
            cancel: CancellationToken::new(),
            finished: false,
            started: Instant::now(),
            first_token: None,
            slot: None,
            reply_identity: None,
            live_council: None,
            last_tps_tenths: None,
            entropies: Vec::new(),
        };
        stream.cancel();
        let events = drain(&mut stream).await;
        assert!(
            matches!(events.as_slice(), [StreamEvent::Done { stop_reason: None, input_tokens: None, output_tokens: None, extra: None }]),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn service_errors_map_to_kernel_errors() {
        let bad = r#"{"error":{"type":"invalid_request","message":"noncharacter","param":"context.messages[1].content"}}"#;
        let (base, _) = serve(vec![serving(json!(["generate"])), http(400, bad)]).await;
        let err = client(&base).stream(opts(64), vec![Message::user("hi")]).await.err().unwrap();
        assert!(matches!(&err, LlmError::InvalidRequest(m) if m.contains("council backend 'nagaya'") && m.contains("noncharacter")), "{err:?}");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let err = client(&closed).stream(opts(64), vec![Message::user("hi")]).await.err().unwrap();
        assert!(matches!(err, LlmError::NetworkError(_)), "{err:?}");
    }

    #[tokio::test]
    async fn an_unknown_effort_is_refused_before_any_call() {
        let (base, seen) = serve(vec![]).await;
        let mut o = opts(64);
        o.effort = Some("max".into());
        let err = client(&base).stream(o, vec![Message::user("hi")]).await.err().unwrap();
        assert!(matches!(err, LlmError::InvalidRequest(_)), "{err:?}");
        assert!(seen.lock().unwrap().is_empty());
    }

    /// The kernel's `serde_json` keeps object member order (its
    /// `preserve_order` feature), so the template re-renders a call as the
    /// model wrote it and the held prefix can match.
    #[test]
    fn a_replayed_call_keeps_the_models_argument_order() {
        use crate::llm::ContentBlock;

        let written: serde_json::Value = serde_json::from_str(r#"{"path": "/tmp", "all": true}"#).unwrap();
        let history = vec![
            Message::user("x"),
            Message {
                role: crate::llm::Role::Assistant,
                content: crate::llm::MessageContent::Blocks(vec![ContentBlock::ToolUse {
                    id: "a".into(),
                    name: "ls".into(),
                    input: written,
                    signature: None,
                }]),
                turn_scoped: false,
            },
            Message::tool_results(vec![ContentBlock::ToolResult { tool_use_id: "a".into(), content: String::new(), is_error: false }]),
        ];
        let messages = build::messages(None, &history, &build::Objects::new()).unwrap();
        let sent = serde_json::to_string(&messages[1].tool_calls[0].input).unwrap();
        assert_eq!(sent, r#"{"path":"/tmp","all":true}"#);
    }

    /// A client whose calls take slots at a fresh endpoint for `base`.
    fn limited(base: &str, timeout: Duration) -> (Client, Arc<Endpoint>) {
        let endpoint = crate::llm::endpoint::Endpoints::default().for_url(base).unwrap();
        let c = Client::new("nagaya", base, timeout).unwrap().with_endpoint(endpoint.clone());
        (c, endpoint)
    }

    fn busy() -> kaijutsu_council::test_server::Reply {
        let mut r = http(429, json!({"error": {"type": "busy", "message": "16 requests in progress"}}).to_string());
        r.headers.push(("retry-after", "1".into()));
        r
    }

    /// A streamed turn holds its slot until the stream ends.
    ///
    /// Falsified by a stream that drops its slot when it opens, or keeps it
    /// after its last event.
    #[tokio::test]
    async fn a_turn_holds_its_slot_until_its_stream_ends() {
        let (base, _) = serve(vec![serving(json!(["generate"])), generation("Hello.", json!([]), 2)]).await;
        let (c, endpoint) = limited(&base, Duration::from_secs(5));
        let mut stream = c.stream(opts(64), vec![Message::user("hi")]).await.unwrap();
        assert_eq!(endpoint.status().in_flight, 1);
        drain(&mut stream).await;
        assert_eq!(endpoint.status().in_flight, 0);
    }

    /// The server refuses with 429 before work starts, so the turn retries after `Retry-After`.
    #[tokio::test]
    async fn a_busy_answer_is_sent_again_after_its_retry_after() {
        let (base, seen) = serve(vec![serving(json!(["generate"])), busy(), generation("Hello.", json!([]), 2)]).await;
        let (c, endpoint) = limited(&base, Duration::from_secs(5));
        let started = std::time::Instant::now();
        let mut stream = c.stream(opts(64), vec![Message::user("hi")]).await.unwrap();
        assert!(started.elapsed() >= Duration::from_secs(1), "resent after {:?}", started.elapsed());
        let events = drain(&mut stream).await;
        assert!(matches!(events.last(), Some(StreamEvent::Done { .. })), "{events:?}");
        let paths: Vec<String> = seen.lock().unwrap().iter().map(|c| c.path.clone()).collect();
        assert_eq!(paths, ["/v1/nagaya/identity", "/v1/nagaya/generations", "/v1/nagaya/generations"]);
        assert_eq!(endpoint.status().cooldown, None);
    }

    /// A 503 cools the endpoint and fails the turn; it is not sent again.
    #[tokio::test]
    async fn a_503_cools_the_endpoint_and_is_not_sent_again() {
        let (base, seen) = serve(vec![serving(json!(["generate"])), http(503, "{}")]).await;
        let (c, endpoint) = limited(&base, Duration::from_secs(5));
        let err = c.stream(opts(64), vec![Message::user("hi")]).await.err().unwrap();
        assert!(matches!(err, LlmError::ApiError(_)), "{err:?}");
        assert_eq!(seen.lock().unwrap().len(), 2);
        let (left, status) = endpoint.status().cooldown.expect("cooling down");
        assert_eq!(status, 503);
        assert!(left > Duration::from_secs(4), "{left:?}");
    }

    /// A turn that cannot get a slot within its timeout fails `RateLimited`,
    /// naming the wait, and sends nothing.
    #[tokio::test]
    async fn a_turn_with_no_slot_in_its_timeout_is_rate_limited() {
        let (base, seen) = serve(vec![]).await;
        let (c, endpoint) = limited(&base, Duration::from_millis(300));
        endpoint.acquire(tokio::time::Instant::now()).await.unwrap().answered_with(429, Some(Duration::from_secs(5)));
        let err = c.stream(opts(64), vec![Message::user("hi")]).await.err().unwrap();
        match err {
            LlmError::RateLimited(why) => {
                assert!(why.starts_with("council backend 'nagaya': no slot at http://127.0.0.1:"), "{why}");
                assert!(why.contains("cooling down"), "{why}");
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
        assert!(seen.lock().unwrap().is_empty());
    }

    /// A call sent again after a 429 gets only the time left before the
    /// turn's deadline, not the whole timeout again.
    ///
    /// Falsified by a resend that waits its full timeout: the turn would
    /// fail about 3 s in, past its 2 s deadline.
    #[tokio::test]
    async fn a_resent_call_gets_only_the_time_left_before_the_deadline() {
        let mut slow = generation("Hello.", json!([]), 2);
        slow.delay = Duration::from_secs(4);
        let (base, _) = serve(vec![serving(json!(["generate"])), busy(), slow]).await;
        let (c, _) = limited(&base, Duration::from_secs(2));
        let started = std::time::Instant::now();
        let err = c.stream(opts(64), vec![Message::user("hi")]).await.err().unwrap();
        let took = started.elapsed();
        assert!(took < Duration::from_millis(2500), "the turn ended after {took:?}: {err:?}");
    }

    /// A stream that fails with a 503 error event cools the endpoint.
    ///
    /// Falsified by a mid-stream 503 that never reaches the limiter.
    #[tokio::test]
    async fn a_mid_stream_503_cools_the_endpoint() {
        let events = generation_events("Hello.", json!([]), 2);
        let cut = &events[..events.find("event: done").unwrap()];
        let failed = format!("{cut}event: error\ndata: {}\n\n", r#"{"error":{"type":"unavailable","message":"spin"}}"#);
        let (base, _) = serve(vec![serving(json!(["generate"])), sse(failed)]).await;
        let (c, endpoint) = limited(&base, Duration::from_secs(5));
        let mut stream = c.stream(opts(64), vec![Message::user("hi")]).await.unwrap();
        let events = drain(&mut stream).await;
        assert!(matches!(events.last(), Some(StreamEvent::Error(e))
            if e.kind == StreamErrorKind::Overloaded && e.message.contains("spin")), "{events:?}");
        let (_, status) = endpoint.status().cooldown.expect("cooling down");
        assert_eq!(status, 503);
    }

    /// A stream that reaches its done event resets the doubling.
    ///
    /// Falsified by a stream whose end leaves a busy answer counted.
    #[tokio::test]
    async fn a_stream_that_ends_whole_resets_the_doubling() {
        let (base, _) = serve(vec![serving(json!(["generate"])), generation("Hello.", json!([]), 2)]).await;
        let (c, endpoint) = limited(&base, Duration::from_secs(5));
        let mut stream = c.stream(opts(64), vec![Message::user("hi")]).await.unwrap();
        let far = tokio::time::Instant::now() + Duration::from_secs(5);
        endpoint.acquire(far).await.unwrap().answered_with(503, Some(Duration::ZERO));
        assert_eq!(endpoint.busy_in_a_row(), 1);
        let events = drain(&mut stream).await;
        assert!(matches!(events.last(), Some(StreamEvent::Done { .. })), "{events:?}");
        assert_eq!(endpoint.busy_in_a_row(), 0);
    }

    #[tokio::test]
    async fn ride_vibe_decisions_and_live_telemetry() {
        let spec_val: serde_json::Value = serde_json::from_str(crate::config_seed::DEFAULT_COUNCIL_VIBE).unwrap();
        let spec = nagaya_api::spec::parse_spec(&spec_val, &nagaya_api::spec::SpecRules::default()).unwrap();
        let spec_id = spec.id();

        let done_payload = json!({
            "model": "gemma-4",
            "finish": "end_turn",
            "content": "OK",
            "reasoning": "",
            "tool_calls": [],
            "head": snap_id(2),
            "seed": 11,
            "snapshots": [],
            "usage": {"prompt": 10, "completion": 2, "kept": 0, "fed": 10, "reasoning": 0},
            "stats": {
                "content": {
                    "tokens": 2,
                    "mean_logprob": -0.2,
                    "min_logprob": -0.4,
                    "mean_entropy": 0.5,
                    "max_entropy": 0.8
                }
            },
            "decisions": [{
                "spec_id": spec_id,
                "when": "after",
                "answers": {
                    "vibe": {
                        "type": "choice",
                        "choice": "flow",
                        "probabilities": {"flow": 0.82, "probe": 0.18},
                        "confidence": 0.82,
                        "logprobs": {"flow": -0.2, "probe": -1.7},
                        "mass": -0.02
                    }
                }
            }]
        });
        let tok_payload = json!({"id": 1, "piece": "OK", "phase": "content", "p": 0.9, "h": 0.5, "n": 1, "tps": 50.0});
        let stream_sse = format!("event: token\ndata: {tok_payload}\n\nevent: done\ndata: {done_payload}\n\n");
        let (base, seen) = serve(vec![
            serving(json!(["generate", "ride"])),
            http(200, json!({"spec_id": spec_id, "spec": spec_val}).to_string()),
            sse(stream_sse),
            // Second call uses one_shot_opts: no spec post and no riding decision.
            generation("One.", json!([]), 2),
        ])
        .await;
        let c = Client::new("nagaya", &base, Duration::from_secs(5)).unwrap();
        let live = Arc::new(crate::llm::stream::LiveCouncilStats::default());
        let stream_opts = opts(64).with_ride_vibe(true).with_live_council(live.clone());
        let mut stream = c.stream(stream_opts, vec![Message::user("hi")]).await.unwrap();
        let events = drain(&mut stream).await;
        let done_event = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Done { extra: Some(UsageExtra::Council(ex)), .. } => Some(ex.clone()),
                _ => None,
            })
            .expect("council usage extra");
        assert_eq!(done_event.vibe.as_deref(), Some("🌊"));
        assert_eq!(done_event.tps_tenths, Some(500));
        assert_eq!(done_event.mean_entropy_milli, Some(500));
        assert!(done_event.entropy_spark.is_some());
        assert_eq!(live.tps_tenths.load(std::sync::atomic::Ordering::Relaxed), 500);
        assert!(live.phase.lock().is_none(), "phase clears when stream ends");

        {
            let requests = seen.lock().unwrap();
            assert!(requests.iter().any(|r| r.path == "/v1/nagaya/specs"), "posted vibe spec");
            let gen_req = requests.iter().find(|r| r.path == "/v1/nagaya/generations").expect("generation request");
            let body: serde_json::Value = serde_json::from_str(&gen_req.body).unwrap();
            assert_eq!(body["decisions"][0]["spec_id"], spec_id);
            assert_eq!(body["decisions"][0]["when"], "after");
        }

        // one_shot_opts suppresses riding decisions even when the model declares `ride`.
        let one_shot = c.one_shot_opts(opts(64));
        let mut s2 = c.stream(one_shot, vec![Message::user("hi")]).await.unwrap();
        let _ = drain(&mut s2).await;
        let requests = seen.lock().unwrap();
        let last_gen = requests.iter().rev().find(|r| r.path == "/v1/nagaya/generations").unwrap();
        let body: serde_json::Value = serde_json::from_str(&last_gen.body).unwrap();
        assert!(body.get("decisions").is_none_or(|d| d.as_array().is_some_and(Vec::is_empty)));
    }

    /// The vibe ride is optional weather: a server that rejects its spec
    /// registration must not fail the turn.
    #[tokio::test]
    async fn a_rejected_vibe_spec_registration_does_not_fail_the_turn() {
        let (base, seen) = serve(vec![
            serving(json!(["generate", "ride"])),
            http(400, json!({"error": {"type": "invalid_request", "message": "no"}}).to_string()),
            generation("Hello.", json!([]), 2),
        ])
        .await;
        let c = Client::new("nagaya", &base, Duration::from_secs(5)).unwrap();
        let mut stream = c.stream(opts(64).with_ride_vibe(true), vec![Message::user("hi")]).await.unwrap();
        let events = drain(&mut stream).await;
        assert!(matches!(events.last(), Some(StreamEvent::Done { .. })), "{events:?}");
        let requests = seen.lock().unwrap();
        let gen_req = requests.iter().find(|r| r.path == "/v1/nagaya/generations").expect("generation request");
        let body: serde_json::Value = serde_json::from_str(&gen_req.body).unwrap();
        assert!(body.get("decisions").is_none_or(|d| d.as_array().is_some_and(Vec::is_empty)));
    }

    /// Live cross-stack check against a running nagaya server at `NAGAYA_URL` (or `COUNCIL_URL`):
    /// 1. `kaijutsu_council::nagaya_client::Client` reads `identity()`, `list_models()`,
    ///    `tokenize()`, and `detokenize()`.
    /// 2. `kaijutsu_kernel::llm::council::Client` runs a streaming generation
    ///    (`POST /v1/nagaya/generations`) and `CouncilClient` round-trips an object
    ///    at `/v1/nagaya/objects/{id}`.
    /// 3. `kaijutsu_kernel::llm::openai::Client` (keyless, pointed at `{url}/v1`) runs a
    ///    streaming chat completion (`POST /v1/chat/completions` SSE + `data: [DONE]`).
    #[tokio::test]
    #[ignore = "needs a live nagaya server at NAGAYA_URL or COUNCIL_URL"]
    async fn live_nagaya_native_and_openai_v1_e2e() {
        let url = std::env::var("NAGAYA_URL")
            .or_else(|_| std::env::var("COUNCIL_URL"))
            .expect("NAGAYA_URL or COUNCIL_URL names the server");
        let base = url.trim_end_matches('/');

        // 1. Typed nagaya-client calls over both /v1/nagaya and /v1.
        let nc = kaijutsu_council::nagaya_client::Client::new(base).expect("nagaya_client URL");
        let id = nc.identity().await.expect("GET /v1/nagaya/identity");
        let model = std::env::var("COUNCIL_MODEL").unwrap_or_else(|_| {
            id.models
                .iter()
                .find(|m| m.capabilities.contains(&nagaya_api::identity::Capability::Generate))
                .map(|m| m.model.clone())
                .expect("at least one generate-capable model")
        });
        let listed = nc.list_models().await.expect("GET /v1/models");
        assert!(listed.data.iter().any(|m| m.id == model), "listed models missing {model}: {:?}", listed.data);

        let tok = nc
            .tokenize(&nagaya_api::ext::TokenizeRequest {
                model: model.clone(),
                text: "hello nagaya".into(),
                special: None,
                pieces: None,
            })
            .await
            .expect("POST /v1/nagaya/tokenize");
        assert!(!tok.tokens.is_empty(), "tokenize returned empty token list");
        let detok = nc
            .detokenize(&nagaya_api::ext::DetokenizeRequest {
                model: model.clone(),
                tokens: serde_json::json!(tok.tokens),
            })
            .await
            .expect("POST /v1/nagaya/detokenize");
        assert!(!detok.text.is_empty(), "detokenize returned empty text");

        // 2. Native streaming generation + object round-trip via kaijutsu-council / kernel adapter.
        let cc = CouncilClient::new(base, Duration::from_secs(30)).expect("CouncilClient");
        if id.capabilities.contains(&nagaya_api::identity::Capability::Objects) {
            let payload = b"nagaya cross-worktree e2e object".to_vec();
            let put = cc
                .put_object("application/octet-stream", payload.clone(), Duration::from_secs(10))
                .await
                .expect("PUT /v1/nagaya/objects/{id}");
            let (mime, got) = cc
                .get_object(&put.id, Duration::from_secs(10))
                .await
                .expect("GET /v1/nagaya/objects/{id}")
                .expect("object should exist");
            assert_eq!(mime, "application/octet-stream");
            assert_eq!(got, payload);
        }

        let native = Client::new("nagaya", base, Duration::from_secs(30)).expect("native client");
        let mut native_stream = native
            .stream(BuildOpts::new(&model, 32).with_effort("none"), vec![Message::user("hi")])
            .await
            .expect("POST /v1/nagaya/generations");
        let native_events = drain(&mut native_stream).await;
        assert!(
            matches!(native_events.last(), Some(StreamEvent::Done { stop_reason: Some(_), .. })),
            "native stream did not finish cleanly: {native_events:?}"
        );
        assert!(
            native_events.iter().any(|e| matches!(e, StreamEvent::TextDelta(_))),
            "native stream produced no text delta: {native_events:?}"
        );

        // 3. Keyless OpenAI-compatible streaming chat completion over /v1/chat/completions.
        // HostedOpenAi dialect forwards `reasoning_effort: "none"` so thinking models emit text deltas directly.
        let oai = crate::llm::openai::Client::new("nagaya-oai")
            .with_base_url(format!("{base}/v1"))
            .with_dialect(crate::llm::openai::build::Dialect::HostedOpenAi)
            .with_request_timeout(Duration::from_secs(30));
        let mut oai_stream = oai
            .stream(BuildOpts::new(&model, 32).with_effort("none"), vec![Message::user("hi")])
            .await
            .expect("POST /v1/chat/completions");
        let mut oai_events = Vec::new();
        while let Some(ev) = oai_stream.next_event().await {
            oai_events.push(ev);
        }
        assert!(
            matches!(oai_events.last(), Some(StreamEvent::Done { stop_reason: Some(_), .. })),
            "openai /v1 stream did not finish cleanly: {oai_events:?}"
        );
        assert!(
            oai_events.iter().any(|e| matches!(e, StreamEvent::TextDelta(_))),
            "openai /v1 stream produced no text delta: {oai_events:?}"
        );
    }

    /// A generation that closes before `done` ends in a transport failure
    /// marked as a transport end.
    ///
    /// Falsified by a stream that just stops, or an unmarked error.
    #[tokio::test]
    async fn an_early_close_is_a_transport_end() {
        let events = generation_events("Hello.", json!([]), 2);
        let cut = events[..events.find("event: done").unwrap()].to_string();
        let (base, _) = serve(vec![serving(json!(["generate"])), sse(cut)]).await;
        let c = client(&base);
        let mut stream = c.stream(opts(64), vec![Message::user("hi")]).await.unwrap();
        let events = drain(&mut stream).await;
        let Some(StreamEvent::Error(error)) = events.last() else { panic!("{events:?}") };
        assert_eq!(error.kind, StreamErrorKind::Transport, "{error:?}");
        assert!(error.transport_eof, "{error:?}");
    }


    #[test]
    fn a_full_context_in_a_council_stream_is_context_full() {
        let full = CouncilError::ContextFull { message: "17760 of 16384".into(), body: String::new(), request_id: None };
        let error = LlmError::from(crate::llm::stream::StreamError::new(error_kind(&full), "17760 of 16384"));
        assert!(matches!(error, LlmError::ContextFull(_)), "{error:?}");
    }
}
