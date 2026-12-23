//! Nagaya (`/v1/nagaya`) API calls.
//!
//! Uses `nagaya_api` request/response types and validates requests locally
//! before sending, returning [`CouncilError::Request`] on contract violations.

use std::time::Duration;

use nagaya_api::context::{Context, ContextBuild, ContextBuilt};
use nagaya_api::decision::{DecisionRequest, DecisionResponse};
use nagaya_api::embeddings::{EmbeddingsRequest, EmbeddingsResponse};
use nagaya_api::generation::{GenerationDone, GenerationRequest, StreamEvent, TokenEvent};
use nagaya_api::identity::ServerIdentity;
use nagaya_api::objects::{check_put, KeepSet, KeepsPut, KeepsPutResult, ObjectPut};
use nagaya_api::pins::{validate_owner, PinSet, PinsPut, PinsPutResult, SnapshotDetail};
use nagaya_api::reads::{ReadsRequest, ReadsResponse};
use nagaya_api::spec::{HeldSpec, Spec};
use nagaya_api::{content_id_problem, ErrorDetail, ErrorType, SnapshotId, SpecId};
use reqwest::header::CONTENT_TYPE;
use reqwest::Method;

use crate::client::{decode, excerpt, map_reqwest, to_body, CouncilClient, CouncilError};
use crate::sse::{EventStream, Frame, StreamItem};

/// One event of a streamed generation. `ping`, `output`, `progress`,
/// `preview`, and unknown events are skipped; an `error` event yields [`CouncilError::Stream`].
#[derive(Clone, Debug, PartialEq)]
pub enum GenerationEvent {
    Token(TokenEvent),
    /// Always the last event.
    Done(Box<GenerationDone>),
}

/// A streamed `POST /v1/nagaya/generations`.
pub type GenerationStream = EventStream<GenerationEvent>;

impl StreamItem for GenerationEvent {
    fn decode(frame: &Frame) -> Result<Option<Self>, CouncilError> {
        let event = StreamEvent::parse(&frame.event, &frame.data).map_err(|message| CouncilError::Decode {
            what: "event stream",
            message,
            body: excerpt(frame.data.as_bytes()),
        })?;
        match event {
            Some(StreamEvent::Token(t)) => Ok(Some(GenerationEvent::Token(t))),
            Some(StreamEvent::Done(d)) => Ok(Some(GenerationEvent::Done(d))),
            Some(StreamEvent::Error(b)) => Err(CouncilError::Stream { error: b.error, request_id: b.request_id }),
            Some(StreamEvent::Ping | StreamEvent::Output(_) | StreamEvent::Progress(_) | StreamEvent::Preview(_))
            | None => Ok(None),
        }
    }

    fn is_last(&self) -> bool {
        matches!(self, GenerationEvent::Done(_))
    }
}

impl CouncilClient {
    /// `GET /v1/nagaya/identity`.
    pub async fn identity(&self) -> Result<ServerIdentity, CouncilError> {
        self
            .json(Method::GET, "/v1/nagaya/identity", None, &[], self.timeout, 200, "identity")
            .await
    }

    /// `POST /v1/nagaya/contexts`: builds `context` on the served model
    /// `model` and holds its snapshots, or, with `dry_run`, reports what a
    /// build would reuse without feeding. A context with no room is
    /// [`CouncilError::ContextFull`].
    pub async fn build_context(&self, model: &str, context: &Context, dry_run: bool) -> Result<ContextBuilt, CouncilError> {
        let body = ContextBuild { model: model.to_string(), context: context.clone(), dry_run: dry_run.then_some(true), class: None, priority: None };
        body.validate()?;
        self
            .json(Method::POST, "/v1/nagaya/contexts", Some(to_body(&body)?), &[], self.timeout, 200, "context build")
            .await
    }

    /// `GET /v1/nagaya/snapshots/{id}`. A snapshot the server does not hold
    /// is a 404.
    pub async fn snapshot(&self, id: &SnapshotId) -> Result<SnapshotDetail, CouncilError> {
        let path = format!("/v1/nagaya/snapshots/{id}");
        self.json(Method::GET, &path, None, &[], self.timeout, 200, "snapshot").await
    }

    /// `PUT /v1/nagaya/pins/{owner}`: replaces `owner`'s whole set with
    /// `body` and renews it. Past `pin_bytes` it is a 413 that pins nothing.
    pub async fn put_pins(&self, owner: &str, body: &PinsPut) -> Result<PinsPutResult, CouncilError> {
        let path = pins_path(owner)?;
        body.validate()?;
        self.json(Method::PUT, &path, Some(to_body(body)?), &[], self.timeout, 200, "pins").await
    }

    /// `GET /v1/nagaya/pins/{owner}`. An owner with no pins is a 404.
    pub async fn get_pins(&self, owner: &str) -> Result<PinSet, CouncilError> {
        let path = pins_path(owner)?;
        self.json(Method::GET, &path, None, &[], self.timeout, 200, "pin set").await
    }

    /// `DELETE /v1/nagaya/pins/{owner}`. An owner with no pins is a 404.
    pub async fn delete_pins(&self, owner: &str) -> Result<(), CouncilError> {
        let path = pins_path(owner)?;
        self.call(Method::DELETE, &path, None, &[], self.timeout, 204).await.map(|_| ())
    }

    /// `PUT /v1/nagaya/objects/{id}` at the content id of `bytes`, with
    /// `mime` as its `content-type`. A new object is a 201 and a held one a
    /// 200; either answer names the media type of the object's first put.
    /// Past `object_bytes` it is a 413 that holds nothing. `timeout` bounds
    /// the whole upload.
    pub async fn put_object(&self, mime: &str, bytes: Vec<u8>, timeout: Duration) -> Result<ObjectPut, CouncilError> {
        let id = nagaya_api::content_id(&bytes);
        check_put(&id, Some(mime), &bytes)?;
        let path = format!("/v1/nagaya/objects/{id}");
        let headers = [("content-type", mime.to_string())];
        let len = bytes.len() as u64;
        let (_, body) = self.call_any(Method::PUT, &path, Some(bytes), &headers, timeout, &[200, 201]).await?;
        let put: ObjectPut = decode(&body, "object put")?;
        if put.id != id || put.bytes != len {
            return Err(CouncilError::Decode {
                what: "object put",
                message: format!("the server holds {} of {} bytes for {len} bytes whose id is {id}", put.id, put.bytes),
                body: excerpt(&body),
            });
        }
        Ok(put)
    }

    /// `HEAD /v1/nagaya/objects/{id}`: whether the server holds the object.
    /// A 404 is `false`; the server may have evicted an object no keep holds.
    /// A HEAD answer has no body, so a 404 from a server without objects also
    /// reads as `false`: a caller checks the identity's `objects` capability
    /// first.
    pub async fn has_object(&self, id: &str) -> Result<bool, CouncilError> {
        let path = object_path(id)?;
        match self.call(Method::HEAD, &path, None, &[], self.timeout, 200).await {
            Ok(_) => Ok(true),
            Err(e) if e.status() == Some(404) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// `GET /v1/nagaya/objects/{id}`: the object's media type and its whole
    /// bytes, or `None` when the server answers 404 `not_found`. A 404 of any
    /// other kind, such as a server without the route, is an error.
    /// `timeout` bounds the whole download.
    pub async fn get_object(&self, id: &str, timeout: Duration) -> Result<Option<(String, Vec<u8>)>, CouncilError> {
        let path = object_path(id)?;
        let resp = match self.send(Method::GET, &path, None, &[], Some(timeout)).await {
            Ok(resp) => resp,
            Err(CouncilError::Status { status: 404, error: Some(ErrorDetail { r#type: ErrorType::NotFound, .. }), .. }) => return Ok(None),
            Err(e) => return Err(e),
        };
        let status = resp.status();
        let mime = resp.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_string);
        let bytes = resp.bytes().await.map_err(map_reqwest)?.to_vec();
        if status.as_u16() != 200 {
            return Err(CouncilError::Decode { what: "status", message: format!("expected 200, got {status}"), body: excerpt(&bytes) });
        }
        let Some(mime) = mime else {
            return Err(CouncilError::Decode { what: "content type", message: "an object came back with no content-type".into(), body: excerpt(&bytes) });
        };
        let actual = nagaya_api::content_id(&bytes);
        if actual != id {
            return Err(CouncilError::Decode {
                what: "object",
                message: format!("the bytes served for {id} hash to {actual}"),
                body: String::new(),
            });
        }
        Ok(Some((mime, bytes)))
    }

    /// `PUT /v1/nagaya/keeps/{owner}`: replaces `owner`'s whole set with
    /// `body` and renews it. An object the server does not hold is reported
    /// `held: false`. Past `keep_bytes` it is a 413 that keeps nothing.
    pub async fn put_keeps(&self, owner: &str, body: &KeepsPut) -> Result<KeepsPutResult, CouncilError> {
        let path = owner_path("keeps", owner)?;
        body.validate()?;
        self.json(Method::PUT, &path, Some(to_body(body)?), &[], self.timeout, 200, "keeps").await
    }

    /// `GET /v1/nagaya/keeps/{owner}`: the held objects only. An owner with
    /// no keeps is a 404.
    pub async fn get_keeps(&self, owner: &str) -> Result<KeepSet, CouncilError> {
        let path = owner_path("keeps", owner)?;
        self.json(Method::GET, &path, None, &[], self.timeout, 200, "keep set").await
    }

    /// `DELETE /v1/nagaya/keeps/{owner}`. An owner with no keeps is a 404.
    pub async fn delete_keeps(&self, owner: &str) -> Result<(), CouncilError> {
        let path = owner_path("keeps", owner)?;
        self.call(Method::DELETE, &path, None, &[], self.timeout, 204).await.map(|_| ())
    }

    /// `POST /v1/nagaya/specs` with the spec's JSON. Fails with
    /// [`CouncilError::SpecIdMismatch`] when the server's id is not the spec's
    /// canonical id.
    pub async fn post_spec(&self, spec: &Spec) -> Result<HeldSpec, CouncilError> {
        let held: HeldSpec = self
            .json(Method::POST, "/v1/nagaya/specs", Some(to_body(&spec.value)?), &[], self.timeout, 200, "held spec")
            .await?;
        let computed = spec.id();
        if held.spec_id.as_str() != computed {
            return Err(CouncilError::SpecIdMismatch { computed, server: held.spec_id.to_string() });
        }
        Ok(held)
    }

    /// `GET /v1/nagaya/specs/{spec_id}`.
    pub async fn get_spec(&self, id: &SpecId) -> Result<HeldSpec, CouncilError> {
        let path = format!("/v1/nagaya/specs/{id}");
        self.json(Method::GET, &path, None, &[], self.timeout, 200, "held spec").await
    }

    /// `POST /v1/nagaya/decisions`. `timeout` bounds the HTTP call.
    pub async fn decide(&self, request: &DecisionRequest, timeout: Duration) -> Result<DecisionResponse, CouncilError> {
        request.validate()?;
        self.json(Method::POST, "/v1/nagaya/decisions", Some(to_body(request)?), &[], timeout, 200, "decision").await
    }

    /// `POST /v1/nagaya/reads`.
    pub async fn reads(&self, request: &ReadsRequest, timeout: Duration) -> Result<ReadsResponse, CouncilError> {
        request.validate()?;
        self
            .json(Method::POST, "/v1/nagaya/reads", Some(to_body(request)?), &[], timeout, 200, "reads")
            .await
    }

    /// `POST /v1/nagaya/embeddings`. The server checks the request against
    /// the served model it names (`EmbeddingsRequest::check` holds the same
    /// rules for a caller that has the model's identity); a refusal is
    /// [`CouncilError::Status`] with the parameter it names. `timeout` bounds the
    /// whole call.
    pub async fn embeddings(&self, request: &EmbeddingsRequest, timeout: Duration) -> Result<EmbeddingsResponse, CouncilError> {
        self
            .json(Method::POST, "/v1/nagaya/embeddings", Some(to_body(request)?), &[], timeout, 200, "embeddings")
            .await
    }

    /// `POST /v1/nagaya/generations` without streaming; the call sets
    /// `stream`. `timeout` bounds the whole call. A prompt with no room is
    /// [`CouncilError::ContextFull`].
    pub async fn generate(&self, request: &GenerationRequest, timeout: Duration) -> Result<GenerationDone, CouncilError> {
        let request = GenerationRequest { stream: Some(false), ..request.clone() };
        request.validate()?;
        self
            .json(Method::POST, "/v1/nagaya/generations", Some(to_body(&request)?), &[], timeout, 200, "done")
            .await
    }

    /// `POST /v1/nagaya/generations` as a stream: `token` events, then
    /// `done`; the call sets `stream`. `idle` bounds the wait for the
    /// response and then each read. Dropping the stream closes the
    /// connection, which cancels the reply. A prompt with no room is
    /// [`CouncilError::ContextFull`], before any event.
    pub async fn generate_stream(&self, request: &GenerationRequest, idle: Duration) -> Result<GenerationStream, CouncilError> {
        let request = GenerationRequest { stream: Some(true), ..request.clone() };
        request.validate()?;
        self.open_stream("/v1/nagaya/generations", to_body(&request)?, idle).await
    }
}

#[allow(clippy::result_large_err)] // CouncilError is a public error enum with status/body diagnostics
fn pins_path(owner: &str) -> Result<String, CouncilError> {
    owner_path("pins", owner)
}

/// The path of an object, after checking that `id` is a whole content id.
#[allow(clippy::result_large_err)]
fn object_path(id: &str) -> Result<String, CouncilError> {
    if let Some(problem) = content_id_problem(id) {
        return Err(CouncilError::Request(format!("invalid request: id: {problem}")));
    }
    Ok(format!("/v1/nagaya/objects/{id}"))
}

/// The path of a pin or keep owner under `route`, escaped. Pins and keeps
/// share the owner rules.
#[allow(clippy::result_large_err)]
fn owner_path(route: &str, owner: &str) -> Result<String, CouncilError> {
    validate_owner(owner)?;
    let mut path = format!("/v1/nagaya/{route}/");
    for b in owner.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => path.push(b as char),
            _ => path.push_str(&format!("%{b:02X}")),
        }
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use nagaya_api_fake::{Config, Server};
    use nagaya_api::generation::{ReplyToolCall, Sample};
    use nagaya_api::message::Content;
    use nagaya_api::spec::{parse_spec, SpecRules};
    use nagaya_api::{ErrorType, Message, Tier};
    use serde_json::json;

    use super::*;
    use crate::test_server::{reply, serve, sse};

    fn client(base: &str) -> CouncilClient {
        CouncilClient::new(base, Duration::from_secs(5)).unwrap()
    }

    fn fake() -> (Server, CouncilClient) {
        let server = Server::start(Config::default()).unwrap();
        let c = client(&server.url());
        (server, c)
    }

    fn chat() -> Context {
        // The toy model declares thinking; true is what an absent `thinking` meant before.
        Context::new(true, vec![Message::system("s"), Message::user("how did it go?").snapped()])
    }

    /// The fake's one served model.
    const TOY: &str = "nagaya-toy-1";

    /// The timeout of an object call in these tests.
    const T: Duration = Duration::from_secs(5);

    fn greedy(context: Context) -> GenerationRequest {
        GenerationRequest {
            model: TOY.to_string(),
            context,
            max_tokens: 24,
            sample: Some(Sample { temperature: Some(0.0), ..Sample::default() }),
            stream: None,
            decisions: Vec::new(),
            class: None,
            priority: None,
            output: None,
            previews: None,
        }
    }

    fn gate_spec() -> Spec {
        let v = json!({"name": "gate", "instructions": "Judge the command.", "input_label": "Command",
            "questions": [{"id": "verdict", "type": "choice", "instructions": "What happens with it.",
                           "criteria": [{"option": "allow", "means": "routine"}, {"option": "ask", "means": "not clearly fine"}]}]});
        parse_spec(&v, &SpecRules::default()).unwrap()
    }

    #[tokio::test]
    async fn the_fake_reports_its_identity() {
        let (_server, c) = fake();
        let id = c.identity().await.unwrap();
        assert!(id.has(nagaya_api::identity::Capability::Pins));
        let toy = id.route("toy").unwrap();
        assert_eq!(toy.model, TOY);
        assert!(toy.has(nagaya_api::identity::Capability::Generate) && toy.limits.context_tokens > 0);
    }

    /// The second build of the same context reuses the first one's
    /// snapshot, and a dry run reports without holding anything new.
    #[tokio::test]
    async fn a_second_build_feeds_nothing() {
        let (_server, c) = fake();
        let first = c.build_context(TOY, &chat(), false).await.unwrap();
        assert!(first.usage.fed > 0 && first.from.is_none() && !first.dry_run);
        first.usage.check().unwrap();
        let again = c.build_context(TOY, &chat(), false).await.unwrap();
        assert_eq!((again.usage.fed, &again.head), (0, &first.head));
        let mut longer = chat();
        longer.messages.push(Message::assistant("fine").snapped());
        let dry = c.build_context(TOY, &longer, true).await.unwrap();
        assert!(dry.dry_run && dry.usage.kept == first.usage.prompt && dry.usage.fed > 0, "{dry:?}");
    }

    /// A served model that is not ready answers 503 `model_unavailable`
    /// naming itself and its status, and the error keeps both.
    #[tokio::test]
    async fn a_model_that_is_not_ready_is_a_503_naming_it() {
        let (server, c) = fake();
        server.set_status(TOY, nagaya_api_fake::ModelStatus::Loading).unwrap();
        let err = c.build_context(TOY, &chat(), false).await.unwrap_err();
        let CouncilError::Status { status: 503, error: Some(e), .. } = &err else { panic!("{err:?}") };
        assert_eq!((e.r#type, e.model.as_deref(), e.status), (ErrorType::ModelUnavailable, Some(TOY), Some(nagaya_api_fake::ModelStatus::Loading)));
        server.set_status(TOY, nagaya_api_fake::ModelStatus::Ready).unwrap();
        c.build_context(TOY, &chat(), false).await.unwrap();
    }

    #[tokio::test]
    async fn a_spec_posts_under_its_canonical_id_and_reads_back() {
        let (_server, c) = fake();
        let spec = gate_spec();
        let held = c.post_spec(&spec).await.unwrap();
        assert_eq!(held.spec_id.as_str(), spec.id());
        let again = c.get_spec(&held.spec_id).await.unwrap();
        assert_eq!(again.spec, spec.value);
    }

    /// A decision that sends its contexts whole comes back with reads named
    /// by index and numbers that recompute under nagaya-api's math.
    #[tokio::test]
    async fn a_decision_reads_each_context_and_its_numbers_verify() {
        let (_server, c) = fake();
        let held = c.post_spec(&gate_spec()).await.unwrap();
        let mut other = chat();
        other.messages.push(Message::assistant("never push to main").snapped());
        let request = DecisionRequest {
            model: TOY.to_string(),
            case: json!("git push origin main"),
            spec_id: held.spec_id.to_string(),
            contexts: vec![chat(), other],
            ..DecisionRequest::default()
        };
        let response = c.decide(&request, Duration::from_secs(5)).await.unwrap();
        nagaya_api::math::verify(&response, &request.expect()).unwrap();
        assert_eq!(response.reads.iter().map(|r| r.context.clone()).collect::<Vec<_>>(), [Some(0), Some(1)]);
        assert_eq!(response.identity.spec_id.as_ref(), Some(&held.spec_id));
    }

    /// Pins replace the owner's set, read back as ids, show on the
    /// snapshot, and go on delete. An owner with a space is escaped.
    #[tokio::test]
    async fn pins_hold_list_and_drop() {
        let (_server, c) = fake();
        let head = c.build_context(TOY, &chat(), false).await.unwrap().head;
        let put = c.put_pins("kernel 1", &PinsPut { snapshots: vec![head.to_string()], contexts: vec![], ttl_s: 60 }).await.unwrap();
        assert!(put.snapshots[0].held && put.expires_in_s.is_some());
        assert_eq!(c.get_pins("kernel 1").await.unwrap().snapshots, [head.to_string()]);
        let detail = c.snapshot(&head).await.unwrap();
        assert_eq!(detail.pins.iter().map(|p| p.owner.as_str()).collect::<Vec<_>>(), ["kernel 1"]);
        assert_ne!(detail.tier, Tier::Unknown);
        c.delete_pins("kernel 1").await.unwrap();
        assert_eq!(c.get_pins("kernel 1").await.unwrap_err().status(), Some(404));
    }

    #[tokio::test]
    async fn reads_return_one_read_per_context_and_suffix() {
        let (_server, c) = fake();
        let request = ReadsRequest {
            model: TOY.to_string(),
            contexts: vec![chat()],
            suffixes: vec!["a ".into(), "b ".into()],
            letters: vec!["A".into(), "B".into()],
            top: Some(3),
            class: None,
            priority: None,
        };
        let r = c.reads(&request, Duration::from_secs(5)).await.unwrap();
        assert_eq!(r.reads.iter().map(|r| (r.context, r.suffix)).collect::<Vec<_>>(), [(0, 0), (0, 1)]);
        assert_eq!(r.reads[0].logprobs.keys().collect::<Vec<_>>(), ["A", "B"]);
    }

    /// The fake's served model that only embeds.
    const EMBED: &str = "embed-toy-1";

    fn fake_embedder(context_tokens: Option<usize>) -> (Server, CouncilClient) {
        let mut config = Config::default();
        config.models.push(nagaya_api_fake::FakeModel::embedding(EMBED, 7));
        if let Some(tokens) = context_tokens {
            config.context_tokens = tokens;
        }
        let server = Server::start(config).unwrap();
        let c = client(&server.url());
        (server, c)
    }

    fn embed_request(task: &str, inputs: &[&str]) -> EmbeddingsRequest {
        EmbeddingsRequest {
            model: EMBED.to_string(),
            task: task.to_string(),
            inputs: inputs.iter().map(|text| Content::Text((*text).to_string())).collect(),
            dimensions: None,
            dry_run: false,
            class: None,
            priority: None,
        }
    }

    /// One unit vector comes back for each input, in input order, at the
    /// largest dimensions the model offers, with the identity its vectors
    /// depend on.
    #[tokio::test]
    async fn embeddings_return_one_unit_vector_per_input_with_the_identity() {
        let (_server, c) = fake_embedder(None);
        let identity = c.identity().await.unwrap();
        let served = identity.route(EMBED).unwrap();
        let offered = served.embeddings.as_ref().expect("an embedding model lists what it embeds");
        let task = offered.tasks[0].clone();
        let r = c.embeddings(&embed_request(&task, &["alpha", "beta beta"]), Duration::from_secs(5)).await.unwrap();
        assert_eq!((r.model.as_str(), r.task.as_str()), (EMBED, task.as_str()));
        assert_eq!(r.dimensions, *offered.dimensions.iter().max().unwrap());
        assert_eq!(r.embeddings.iter().map(|e| e.index).collect::<Vec<_>>(), [0, 1]);
        for e in &r.embeddings {
            let vector = e.vector.as_ref().expect("a real request returns vectors");
            assert_eq!(vector.len(), r.dimensions as usize);
            assert!((nagaya_api::embeddings::norm(vector) - 1.0).abs() < 1e-5);
        }
        assert_eq!(r.identity.model, EMBED);
    }

    /// A dry run counts tokens and returns no vectors.
    #[tokio::test]
    async fn an_embeddings_dry_run_counts_tokens_and_returns_no_vectors() {
        let (_server, c) = fake_embedder(None);
        let identity = c.identity().await.unwrap();
        let task = identity.route(EMBED).unwrap().embeddings.as_ref().unwrap().tasks[0].clone();
        let request = EmbeddingsRequest { dry_run: true, ..embed_request(&task, &["alpha"]) };
        let r = c.embeddings(&request, Duration::from_secs(5)).await.unwrap();
        assert!(r.embeddings[0].vector.is_none() && r.embeddings[0].tokens > 0, "{r:?}");
    }

    /// The server's refusals reach the caller with their status and the
    /// parameter they name: a task it does not have is a 400 naming `task`,
    /// and an input past the model's limit is a 413 that embeds nothing.
    #[tokio::test]
    async fn the_servers_refusals_name_their_parameter() {
        let (_server, c) = fake_embedder(Some(64));
        let err = c.embeddings(&embed_request("no-such-task", &["alpha"]), Duration::from_secs(5)).await.unwrap_err();
        let CouncilError::Status { status: 400, error: Some(e), .. } = &err else { panic!("{err:?}") };
        assert_eq!(e.param.as_deref(), Some("task"));

        let identity = c.identity().await.unwrap();
        let task = identity.route(EMBED).unwrap().embeddings.as_ref().unwrap().tasks[0].clone();
        let long = "x".repeat(10_000);
        let err = c.embeddings(&embed_request(&task, &[&long]), Duration::from_secs(5)).await.unwrap_err();
        let CouncilError::Status { status: 413, error: Some(e), .. } = &err else { panic!("{err:?}") };
        assert_eq!((e.r#type, e.param.as_deref()), (ErrorType::TooLarge, Some("context_tokens")));
    }

    /// A greedy reply streams the same text a call without streaming
    /// returns, and the next request built on the reply keeps the reply's
    /// prefix. Thinking is off: with it on, a reply without calls loses its
    /// reasoning once a user message follows, so its end is no boundary.
    #[tokio::test]
    async fn a_streamed_reply_matches_the_plain_one_and_extends_the_context() {
        let (_server, c) = fake();
        let chat = || Context { thinking: false, ..chat() };
        let plain = c.generate(&greedy(chat()), Duration::from_secs(5)).await.unwrap();
        let mut s = c.generate_stream(&greedy(chat()), Duration::from_secs(5)).await.unwrap();
        let mut tokens = 0;
        let done = loop {
            match s.next().await.unwrap().unwrap() {
                GenerationEvent::Token(_) => tokens += 1,
                GenerationEvent::Done(d) => break d,
            }
        };
        assert!(s.next().await.is_none());
        assert_eq!((done.content.as_str(), done.reasoning.as_str()), (plain.content.as_str(), plain.reasoning.as_str()));
        assert_eq!(tokens as u64, done.usage.completion);
        let mut next = chat();
        next.messages.push(done.as_message().expect("the reply made no unparsed call"));
        next.messages.push(Message::user("and then?"));
        let built = c.build_context(TOY, &next, false).await.unwrap();
        assert!(built.usage.kept > done.usage.prompt, "{built:?} after {:?}", done.usage);
    }

    /// The fake calls the first tool when the last message says `CALL`; the
    /// reply's call carries the id a tool message names.
    #[tokio::test]
    async fn a_reply_call_carries_its_id_into_the_next_context() {
        let (_server, c) = fake();
        let tool = nagaya_api::Tool::new("ls", json!({"type": "object", "properties": {}}));
        let context = Context { tools: vec![tool], ..Context::new(true, vec![Message::user("CALL ls")]) };
        let done = c.generate(&greedy(context.clone()), Duration::from_secs(5)).await.unwrap();
        let [ReplyToolCall::Parsed { id, name, .. }] = done.tool_calls.as_slice() else { panic!("{:?}", done.tool_calls) };
        assert_eq!(name, "ls");
        let mut next = context;
        next.messages.push(done.as_message().unwrap());
        next.messages.push(Message::tool(id.clone(), "a b c"));
        c.build_context(TOY, &next, false).await.unwrap();
    }

    #[tokio::test]
    async fn an_invalid_request_is_refused_before_it_is_sent() {
        let (base, seen) = serve(vec![]).await;
        let c = client(&base);
        let user_reasoning = Context::new(true, vec![Message { reasoning: Some("r".into()), ..Message::user("u") }]);
        assert!(matches!(c.build_context(TOY, &user_reasoning, false).await, Err(CouncilError::Request(_))));
        assert!(matches!(c.build_context(TOY, &Context::new(true, vec![]), false).await, Err(CouncilError::Request(_))));
        assert!(matches!(c.get_pins("a/b").await, Err(CouncilError::Request(_))));
        let forever = PinsPut { snapshots: vec![], contexts: vec![], ttl_s: 86_401 };
        assert!(matches!(c.put_pins("k", &forever).await, Err(CouncilError::Request(_))));
        let empty = GenerationRequest { max_tokens: 0, ..greedy(chat()) };
        assert!(matches!(c.generate(&empty, Duration::from_secs(1)).await, Err(CouncilError::Request(_))));
        let number = DecisionRequest { model: TOY.into(), case: json!(3), spec_id: gate_spec().id(), ..DecisionRequest::default() };
        assert!(matches!(c.decide(&number, Duration::from_secs(1)).await, Err(CouncilError::Request(_))));
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_spec_held_under_another_id_is_an_error() {
        let spec = gate_spec();
        let held = json!({"spec_id": format!("blake3:{}", "0".repeat(64)), "spec": spec.value});
        let (base, _) = serve(vec![reply(200, held.to_string())]).await;
        let err = client(&base).post_spec(&spec).await.unwrap_err();
        assert!(matches!(&err, CouncilError::SpecIdMismatch { computed, .. } if *computed == spec.id()), "{err:?}");
    }

    /// A prompt that leaves no room is a 413 of type `context_full`, before
    /// anything runs, and the client names it apart from every other
    /// status, on either call.
    ///
    /// Falsified by a 413 that decodes as an ordinary status error.
    #[tokio::test]
    async fn a_413_context_full_is_its_own_error() {
        let full = json!({"error": {"type": "context_full", "message": "the prompt takes 32760 of 32768 tokens",
                                    "prompt_tokens": 32760, "context_tokens": 32768}})
        .to_string();
        let too_large = json!({"error": {"type": "too_large", "message": "case", "param": "case_bytes"}}).to_string();
        let (base, _) = serve(vec![reply(413, full.clone()), reply(413, full), reply(413, too_large)]).await;
        let c = client(&base);
        let err = c.generate_stream(&greedy(chat()), Duration::from_secs(5)).await.err().unwrap();
        let CouncilError::ContextFull { message, body, .. } = &err else { panic!("{err:?}") };
        assert!(message.contains("32760") && body.contains("context_tokens"), "{message} {body}");
        assert_eq!(err.status(), Some(413));
        let err = c.generate(&greedy(chat()), Duration::from_secs(5)).await.unwrap_err();
        assert!(matches!(err, CouncilError::ContextFull { .. }), "{err:?}");
        let err = c.generate(&greedy(chat()), Duration::from_secs(5)).await.unwrap_err();
        assert!(matches!(err, CouncilError::Status { status: 413, .. }), "another 413 stays a status: {err:?}");
    }

    /// The fake's context limit is reached by a long enough context, and
    /// the client reads its answer as [`CouncilError::ContextFull`].
    #[tokio::test]
    async fn the_fakes_context_limit_is_context_full() {
        let server = Server::start(Config { context_tokens: 256, ..Config::default() }).unwrap();
        let c = client(&server.url());
        let long = Context::new(true, vec![Message::user("x".repeat(400))]);
        let err = c.generate(&greedy(long), Duration::from_secs(5)).await.unwrap_err();
        assert!(matches!(err, CouncilError::ContextFull { .. }), "{err:?}");
    }

    /// A stream cut before `done` is truncated. An `error` event ends it as
    /// [`CouncilError::Stream`] with the request id, and a `ping` or an
    /// event the contract does not name is skipped.
    ///
    /// Falsified by a ping or an unknown event that ends the stream.
    #[tokio::test]
    async fn a_generation_cut_before_done_is_truncated_and_an_error_event_ends_it() {
        let token = json!({"id": 1, "piece": "Fi", "phase": "content", "p": 0.9, "h": 0.1, "n": 1, "tps": 10.0});
        let token = format!("event: ping\ndata: {{}}\n\nevent: token\ndata: {token}\n\nevent: rumor\ndata: {{}}\n\n");
        let error = r#"{"error":{"type":"model_unavailable","message":"the model unloaded","model":"m","status":"unloaded"},"request_id":"req_7"}"#;
        let (base, _) = serve(vec![sse(token.clone()), sse(format!("{token}event: error\ndata: {error}\n\n"))]).await;
        let c = client(&base);
        for want_stream_error in [false, true] {
            let mut s = c.generate_stream(&greedy(chat()), Duration::from_secs(5)).await.unwrap();
            let Some(Ok(GenerationEvent::Token(t))) = s.next().await else { panic!("a token first") };
            assert_eq!(t.phase, nagaya_api::generation::Phase::Content);
            let last = s.next().await.unwrap();
            match want_stream_error {
                false => assert!(matches!(last, Err(CouncilError::Truncated(_))), "{last:?}"),
                true => {
                    let Err(err) = last else { panic!("{last:?}") };
                    assert!(matches!(&err, CouncilError::Stream { request_id: Some(id), .. } if id == "req_7"), "{err:?}");
                    assert_eq!(err.status(), Some(503));
                    assert!(err.to_string().contains("(request req_7)"), "{err}");
                }
            }
            assert!(s.next().await.is_none());
        }
    }

    /// A streamed generation that stalls, or a response that is slow to
    /// start, is a timeout once it waits longer than `idle`.
    ///
    /// Falsified by an idle bound that covers only the response or only
    /// the reads.
    #[tokio::test]
    async fn a_stalled_generation_is_a_timeout() {
        let token = json!({"id": 1, "piece": "Fi", "phase": "content", "p": 0.9, "h": 0.1, "n": 1, "tps": 10.0});
        let body = format!("event: token\ndata: {token}\n\nevent: token\ndata: {token}\n\n");
        let mut slow = sse(body.clone());
        slow.stall = Some(Duration::from_millis(800));
        let mut late = sse(body);
        late.delay = Duration::from_millis(800);
        let (base, _) = serve(vec![slow, late]).await;
        let c = client(&base);
        let mut s = c.generate_stream(&greedy(chat()), Duration::from_millis(150)).await.unwrap();
        let last = loop {
            match s.next().await.unwrap() {
                Ok(GenerationEvent::Token(_)) => continue,
                other => break other,
            }
        };
        assert!(matches!(last, Err(CouncilError::Timeout)), "{last:?}");
        let err = c.generate_stream(&greedy(chat()), Duration::from_millis(150)).await.err().unwrap();
        assert!(matches!(err, CouncilError::Timeout), "{err:?}");
    }

    /// A streamed generation answered with a JSON body, or with a success
    /// status other than 200, is refused rather than read as a reply.
    #[tokio::test]
    async fn a_generation_that_is_not_a_200_stream_is_refused() {
        let accepted = crate::test_server::Reply { status: 202, ..sse("event: ping\ndata: {}\n\n") };
        let (base, _) = serve(vec![reply(200, "{}"), accepted]).await;
        let c = client(&base);
        let err = c.generate_stream(&greedy(chat()), Duration::from_secs(5)).await.err().unwrap();
        assert!(matches!(err, CouncilError::Decode { what: "content type", .. }), "{err:?}");
        let err = c.generate_stream(&greedy(chat()), Duration::from_secs(5)).await.err().unwrap();
        assert!(matches!(err, CouncilError::Decode { what: "status", .. }), "{err:?}");
    }

    /// A client's headers go on every call, a later one replacing an earlier
    /// of the same name; a call's own header of the same name wins.
    #[tokio::test]
    async fn a_clients_headers_go_on_every_call() {
        let (base, seen) = serve(vec![reply(500, "{}"), reply(500, "{}"), reply(500, "{}")]).await;
        let c = client(&base)
            .with_headers([("x-session-id", "s0".to_string()), ("content-type", "text/x-mine".to_string())])
            .with_headers([("x-session-id", "s1".to_string())]);
        let _ = c.identity().await;
        let _ = c.put_object("image/png", vec![1], Duration::from_secs(5)).await;
        let _ = c.post_spec(&gate_spec()).await;
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen.iter().all(|r| r.header("x-session-id") == Some("s1")), "{seen:?}");
        assert_eq!(seen[1].header("content-type"), Some("image/png"));
        let types: Vec<_> = seen[2].headers.iter().filter(|(n, _)| n == "content-type").map(|(_, v)| v.as_str()).collect();
        assert_eq!(types, ["text/x-mine"], "a body with the client's content-type takes no JSON default");
    }

    /// An error status names its request by the `request-id` header, else
    /// by the body's `request_id`.
    #[tokio::test]
    async fn an_error_status_names_its_request() {
        let busy = json!({"error": {"type": "busy", "message": "full"}, "request_id": "req_body"}).to_string();
        let with_header = crate::test_server::Reply { headers: vec![("request-id", "req_head".into())], ..reply(429, busy.clone()) };
        let (base, _) = serve(vec![with_header, reply(429, busy)]).await;
        let c = client(&base);
        for want in ["req_head", "req_body"] {
            let err = c.identity().await.unwrap_err();
            assert!(matches!(&err, CouncilError::Status { status: 429, request_id: Some(id), .. } if id == want), "{err:?}");
            assert!(err.to_string().ends_with(&format!("(request {want})")), "{err}");
        }
    }

    /// An object is put at the content id of its bytes with its media type,
    /// is read back whole with that type, and keeps the type of its first put.
    /// An object the server does not hold is absent, not an error.
    #[tokio::test]
    async fn objects_put_at_their_id_and_read_back_with_their_type() {
        let (_server, c) = fake();
        let wav = b"RIFF\x24\x00\x00\x00WAVEfmt ".to_vec();
        let id = nagaya_api::content_id(&wav);
        assert!(!c.has_object(&id).await.unwrap());
        let put = c.put_object("audio/wav", wav.clone(), T).await.unwrap();
        assert_eq!((put.id.as_str(), put.mime.as_str(), put.bytes), (id.as_str(), "audio/wav", wav.len() as u64));
        assert!(c.has_object(&id).await.unwrap());
        let again = c.put_object("audio/x-wav", wav.clone(), T).await.unwrap();
        assert_eq!(again.mime, "audio/wav", "an object keeps the media type of its first put");
        let (mime, bytes) = c.get_object(&id, T).await.unwrap().unwrap();
        assert_eq!((mime.as_str(), bytes), ("audio/wav", wav));
        let missing = nagaya_api::content_id(b"never put");
        assert!(c.get_object(&missing, T).await.unwrap().is_none());
    }

    /// A media type the contract refuses, or an id that is not a whole
    /// content id, is refused before anything is sent: the client points at a
    /// closed port, so a sent request would be a connection error.
    #[tokio::test]
    async fn a_bad_object_request_never_reaches_the_server() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let c = client(&format!("http://{closed}"));
        for mime in ["Audio/WAV", "audio", "text/plain; charset=utf-8"] {
            let err = c.put_object(mime, b"x".to_vec(), T).await.unwrap_err();
            assert!(matches!(err, CouncilError::Request(_)), "{mime}: {err:?}");
        }
        for id in ["blake3:aaaa", "sha256:00"] {
            assert!(matches!(c.has_object(id).await, Err(CouncilError::Request(_))), "{id}");
            assert!(matches!(c.get_object(id, T).await, Err(CouncilError::Request(_))), "{id}");
        }
        assert!(matches!(c.put_keeps("k", &KeepsPut { objects: vec![], ttl_s: 0 }).await, Err(CouncilError::Request(_))));
        assert!(matches!(c.get_keeps("a/b").await, Err(CouncilError::Request(_))));
    }

    /// A build reads an open message only as a dry run; otherwise the
    /// client refuses it before sending.
    #[tokio::test]
    async fn a_build_of_an_open_message_is_refused_unless_it_is_a_dry_run() {
        let (_server, c) = fake();
        let open = Context::new(true, vec![Message::system("s"), Message::user("u").snapped(), Message::assistant("half").opened()]);
        let err = c.build_context(TOY, &open, false).await.unwrap_err();
        assert!(matches!(&err, CouncilError::Request(m) if m.contains("continue")), "{err:?}");
        c.build_context(TOY, &open, true).await.unwrap();
    }

    /// A 404 that is not `not_found`, as from a server without the objects
    /// route, is an error, not an absent object.
    #[tokio::test]
    async fn a_404_without_not_found_is_not_an_absent_object() {
        let (base, _) = serve(vec![reply(404, "no such route")]).await;
        let err = client(&base).get_object(&nagaya_api::content_id(b"x"), T).await.unwrap_err();
        assert_eq!(err.status(), Some(404), "{err:?}");
    }

    /// A keep holds the objects the server has and reports the rest as not
    /// held; it is listed, then dropped. An owner with a space is escaped.
    #[tokio::test]
    async fn keeps_hold_list_and_drop() {
        let (_server, c) = fake();
        let held = c.put_object("application/x-safetensors", b"vector".to_vec(), T).await.unwrap().id;
        let absent = nagaya_api::content_id(b"never put");
        let body = KeepsPut { objects: vec![held.clone(), absent.clone()], ttl_s: 3600 };
        let put = c.put_keeps("kaijutsu 1", &body).await.unwrap();
        let report: Vec<_> = put.objects.iter().map(|k| (k.id.as_str(), k.held)).collect();
        assert_eq!(report, [(held.as_str(), true), (absent.as_str(), false)]);
        assert!(put.expires_in_s.is_some());
        assert_eq!(c.get_keeps("kaijutsu 1").await.unwrap().objects, [held]);
        c.delete_keeps("kaijutsu 1").await.unwrap();
        assert_eq!(c.get_keeps("kaijutsu 1").await.unwrap_err().status(), Some(404));
    }
}
