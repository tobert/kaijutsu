//! What a request tells gateways and providers about the context it serves.
//!
//! A turn's requests share one session: its context id. Each provider
//! carries it in the field it documents (Anthropic `metadata.user_id`,
//! OpenAI `prompt_cache_key`, Gemini `labels`). Every request made for a
//! context, a turn's or not (one-shots, decisions, MCP calls), carries an
//! `x-session-id` header, which Aperture groups sessions by on every API
//! format, plus `x-kaijutsu-context` and, inside a turn, `x-kaijutsu-turn`
//! for log filtering. Only a turn's requests set the provider fields, which
//! also key prompt caches and the Responses websocket pool.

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

    /// Add [`Self::headers`] to `request`.
    pub fn tag(&self, mut request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        for (name, value) in self.headers() {
            request = request.header(name, value);
        }
        request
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

/// Add the session, context, and turn headers when the request is made for
/// a context ([`origin`]).
pub fn tag(request: reqwest::RequestBuilder, opts: &BuildOpts) -> reqwest::RequestBuilder {
    match origin(opts) {
        Some(origin) => origin.tag(request),
        None => request,
    }
}
