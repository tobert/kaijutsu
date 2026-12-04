//! What a request tells gateways and providers about the context it serves.
//!
//! A turn's requests share one session: its context id. Each provider
//! carries it in the field it documents (Anthropic `metadata.user_id`,
//! OpenAI `prompt_cache_key`, Gemini `labels`). Every request made for a
//! context, a turn's or not (one-shots, decisions, MCP calls), carries an
//! `x-session-id` header, which Aperture groups sessions by on every API
//! format, plus `x-kaijutsu-context` and, inside a turn, `x-kaijutsu-turn`
//! for log filtering. Only a turn's requests set the provider fields, which
//! also key prompt caches and the Responses websocket pool. Every HTTP
//! request also carries the current span's W3C `traceparent` ([`edge_headers`]).

use kaijutsu_types::{ContextId, TurnId};

use crate::llm::stream::BuildOpts;

pub const CONTEXT_HEADER: &str = "x-kaijutsu-context";
pub const TURN_HEADER: &str = "x-kaijutsu-turn";
pub const SESSION_HEADER: &str = "x-session-id";

/// The context a request is made for, and its turn when one is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Origin {
    pub context: ContextId,
    pub turn: Option<TurnId>,
}

impl Origin {
    /// A request for `context` outside any turn it knows of.
    pub fn context(context: ContextId) -> Self {
        Self { context, turn: None }
    }

    /// A request for `context` inside `turn`.
    pub fn turn(context: ContextId, turn: TurnId) -> Self {
        Self { context, turn: Some(turn) }
    }

    /// The session, context, and (when known) turn headers.
    pub fn headers(&self) -> Vec<(&'static str, String)> {
        let context = self.context.to_string();
        let mut headers = vec![(SESSION_HEADER, context.clone()), (CONTEXT_HEADER, context)];
        if let Some(turn) = self.turn {
            headers.push((TURN_HEADER, turn.to_string()));
        }
        headers
    }
}

/// The provider-side session a request belongs to: its context id, inside a
/// turn. `None` outside a turn, so one-shots never share a turn's cache key
/// or websocket.
pub fn key(opts: &BuildOpts) -> Option<String> {
    opts.trace.as_ref().map(|t| t.context.to_string())
}

/// Who `opts` is for: its turn's trace, or else the origin a one-shot names.
pub fn origin(opts: &BuildOpts) -> Option<Origin> {
    match opts.trace.as_deref() {
        Some(trace) => Some(Origin::turn(trace.context, trace.turn)),
        None => opts.origin,
    }
}

/// The headers an HTTP request made for `origin` carries: its session,
/// context, and turn when it has one, and the current span's W3C trace
/// context either way.
pub fn edge_headers(origin: Option<Origin>) -> Vec<(&'static str, String)> {
    let mut headers = origin.map(|o| o.headers()).unwrap_or_default();
    headers.extend(kaijutsu_telemetry::trace_headers());
    headers
}

/// Add [`edge_headers`] for the context `opts` is for ([`origin`]).
pub fn tag(request: reqwest::RequestBuilder, opts: &BuildOpts) -> reqwest::RequestBuilder {
    tag_for(request, origin(opts))
}

/// Add [`edge_headers`] for `origin`.
pub fn tag_for(mut request: reqwest::RequestBuilder, origin: Option<Origin>) -> reqwest::RequestBuilder {
    for (name, value) in edge_headers(origin) {
        request = request.header(name, value);
    }
    request
}

/// Running a call inside a span that carries a W3C trace context.
#[cfg(test)]
pub(crate) mod testing {
    use tracing::Instrument;

    /// Runs `call` inside a span with a W3C trace context, and returns its
    /// output and the span's trace id.
    pub(crate) async fn traced<F: std::future::Future>(call: F) -> (F::Output, String) {
        let _tracer = kaijutsu_telemetry::test_tracer();
        let span = tracing::info_span!("test.turn");
        let traceparent = span.in_scope(|| kaijutsu_telemetry::inject_trace_context().0);
        assert!(!traceparent.is_empty(), "the test span carries a trace context");
        let out = call.instrument(span).await;
        (out, trace_id(&traceparent).to_string())
    }

    /// The trace id a `traceparent` names.
    pub(crate) fn trace_id(traceparent: &str) -> &str {
        traceparent.split('-').nth(1).unwrap_or_default()
    }
}
