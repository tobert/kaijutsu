//! What a request tells gateways and providers about the turn it serves.
//!
//! A turn's requests share one session: its context id. Each provider
//! carries it in the field it documents (Anthropic `metadata.user_id`,
//! OpenAI `prompt_cache_key`, Gemini `labels`), and every client adds
//! `x-kaijutsu-context`/`x-kaijutsu-turn` headers that a gateway can index.
//! Aperture groups Anthropic requests by `metadata.user_id`; it groups
//! OpenAI chat by content and does not group native Gemini at all
//! (`docs/issues.md`, "Work Mac on the Aperture gateway").

use crate::llm::stream::BuildOpts;

pub const CONTEXT_HEADER: &str = "x-kaijutsu-context";
pub const TURN_HEADER: &str = "x-kaijutsu-turn";

/// The session a request belongs to: its context id, inside a turn.
/// `None` for one-shot prompts, which carry no trace.
pub fn key(opts: &BuildOpts) -> Option<String> {
    opts.trace.as_ref().map(|t| t.context.to_string())
}

/// Add the context and turn headers when the request runs inside a turn.
pub fn tag(request: reqwest::RequestBuilder, opts: &BuildOpts) -> reqwest::RequestBuilder {
    match opts.trace.as_deref() {
        Some(trace) => request
            .header(CONTEXT_HEADER, trace.context.to_string())
            .header(TURN_HEADER, trace.turn.to_string()),
        None => request,
    }
}
