//! Session headers on an external MCP server's HTTP requests.
//!
//! One streamable-HTTP connection serves every context, so its configured
//! headers cannot name one. [`OriginHeaders`] wraps the transport's HTTP
//! client and adds the session and context headers ([`crate::llm::session`])
//! to each POST whose `_meta` names a context ([`CONTEXT_META`]), and the W3C
//! trace context to each POST whose `_meta` carries one ([`TRACE_META`]).
//! Requests made for no context (initialize, tools/list) carry neither. The
//! trace comes from `_meta` rather than the current span because rmcp sends
//! from a task of its own.

use std::collections::HashMap;
use std::sync::Arc;

use futures::stream::BoxStream;
use http::{HeaderName, HeaderValue};
use kaijutsu_types::{ContextId, TurnId};
use rmcp::model::{ClientJsonRpcMessage, ClientRequest, GetMeta, JsonRpcMessage, RequestMetaObject};
use rmcp::transport::streamable_http_client::{
    SseError, StreamableHttpClient, StreamableHttpError, StreamableHttpPostResponse, StreamableHttpResponseLimits,
};
use sse_stream::Sse;

use crate::llm::session::Origin;

/// The `_meta` key a call names its context under.
pub(crate) const CONTEXT_META: &str = "io.kaijutsu.v1.context_id";

/// The `_meta` key a call carries its caller's W3C trace context under, as
/// `{traceparent, tracestate}`.
pub(crate) const TRACE_META: &str = "io.kaijutsu.v1.trace";
/// The `_meta` key naming the turn a call was made in.
pub(crate) const TURN_META: &str = "io.kaijutsu.v1.turn_id";

/// The longest same-origin redirect chain followed.
const MAX_REDIRECTS: usize = 10;

/// An MCP HTTP client that names each call's context in its headers.
#[derive(Clone)]
pub(crate) struct OriginHeaders<C>(pub C);

impl OriginHeaders<reqwest::Client> {
    /// rmcp's default client, whose builder is private: no idle pooling, and
    /// only same-origin 307/308 redirects, which keep the body and never
    /// replay the session or custom headers to another host.
    pub(crate) fn reqwest() -> Result<Self, reqwest::Error> {
        let redirects = reqwest::redirect::Policy::custom(|attempt| {
            let keeps_body = matches!(
                attempt.status(),
                reqwest::StatusCode::TEMPORARY_REDIRECT | reqwest::StatusCode::PERMANENT_REDIRECT
            );
            let same_origin =
                attempt.previous().first().is_some_and(|first| first.origin() == attempt.url().origin());
            if !keeps_body || !same_origin {
                attempt.stop()
            } else if attempt.previous().len() > MAX_REDIRECTS {
                attempt.error(format!("exceeded {MAX_REDIRECTS} redirects"))
            } else {
                attempt.follow()
            }
        });
        let client = reqwest::Client::builder().pool_max_idle_per_host(0).redirect(redirects).build()?;
        Ok(Self(client))
    }
}

/// `message`'s `_meta`, when it is a request.
fn meta_of(message: &ClientJsonRpcMessage) -> Option<&RequestMetaObject> {
    let JsonRpcMessage::Request(request) = message else { return None };
    let typed: Option<&RequestMetaObject> = match &request.request {
        ClientRequest::CallToolRequest(r) => r.params.meta.as_ref(),
        ClientRequest::ReadResourceRequest(r) => r.params.meta.as_ref(),
        _ => None,
    };
    Some(typed.unwrap_or_else(|| request.request.get_meta()))
}

/// The W3C trace context headers `meta` carries.
fn trace_of(meta: &RequestMetaObject) -> Vec<(&'static str, String)> {
    let Some(trace) = meta.get(TRACE_META) else { return Vec::new() };
    ["traceparent", "tracestate"]
        .into_iter()
        .filter_map(|name| match trace.get(name)?.as_str()? {
            "" => None,
            value => Some((name, value.to_string())),
        })
        .collect()
}

/// The context `meta` names, and its turn when it names one.
fn origin_of(meta: &RequestMetaObject) -> Option<Origin> {
    let id = meta.get(CONTEXT_META)?.as_str()?;
    let turn = meta.get(TURN_META).and_then(|v| v.as_str()).and_then(|t| match TurnId::parse(t) {
        Ok(turn) => Some(turn),
        Err(e) => {
            tracing::warn!(target: "kaijutsu::mcp", turn = %t, error = %e, "an MCP call's turn id does not parse; it goes without a turn header");
            None
        }
    });
    match ContextId::parse(id) {
        Ok(context) => Some(Origin { context, turn }),
        Err(e) => {
            tracing::warn!(target: "kaijutsu::mcp", %id, error = %e, "an MCP call's context id does not parse; it goes without session headers");
            None
        }
    }
}

/// `headers` with `message`'s session and trace headers added; they replace
/// a configured header of the same name.
fn with_origin(
    message: &ClientJsonRpcMessage,
    mut headers: HashMap<HeaderName, HeaderValue>,
) -> HashMap<HeaderName, HeaderValue> {
    let Some(meta) = meta_of(message) else { return headers };
    let session = origin_of(meta).map(|o| o.headers()).unwrap_or_default();
    for (name, value) in session.into_iter().chain(trace_of(meta)) {
        match HeaderValue::try_from(value) {
            Ok(value) => {
                headers.insert(HeaderName::from_static(name), value);
            }
            Err(e) => tracing::warn!(target: "kaijutsu::mcp", header = name, error = %e, "a session or trace header value is not sendable; the call goes without it"),
        }
    }
    headers
}

impl<C: StreamableHttpClient + Sync> StreamableHttpClient for OriginHeaders<C> {
    type Error = C::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let headers = with_origin(&message, custom_headers);
        self.0.post_message(uri, message, session_id, auth_header, headers).await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let headers = with_origin(&message, custom_headers);
        self.0
            .post_message_with_max_sse_event_size(uri, message, session_id, auth_header, headers, max_sse_event_size)
            .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let headers = with_origin(&message, custom_headers);
        self.0.post_message_with_response_limits(uri, message, session_id, auth_header, headers, limits).await
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        self.0.delete_session(uri, session_id, auth_header, custom_headers).await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, StreamableHttpError<Self::Error>> {
        self.0.get_stream(uri, session_id, last_event_id, auth_header, custom_headers).await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, StreamableHttpError<Self::Error>> {
        self.0
            .get_stream_with_max_sse_event_size(
                uri,
                session_id,
                last_event_id,
                auth_header,
                custom_headers,
                max_sse_event_size,
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use rmcp::model::{CallToolRequestParams, ReadResourceRequestParams, Request, RequestId};

    use super::*;

    fn meta(context: &str) -> RequestMetaObject {
        let mut obj = serde_json::Map::new();
        obj.insert(CONTEXT_META.to_string(), serde_json::Value::String(context.to_string()));
        RequestMetaObject::from(obj)
    }

    fn message(request: ClientRequest) -> ClientJsonRpcMessage {
        JsonRpcMessage::request(request, RequestId::Number(1))
    }

    fn call(meta: Option<RequestMetaObject>) -> ClientJsonRpcMessage {
        let mut params = CallToolRequestParams::new("echo");
        params.meta = meta;
        message(ClientRequest::CallToolRequest(Request::new(params)))
    }

    fn read(meta: Option<RequestMetaObject>) -> ClientJsonRpcMessage {
        let mut params = ReadResourceRequestParams::new("file:///a");
        params.meta = meta;
        message(ClientRequest::ReadResourceRequest(Request::new(params)))
    }

    fn header(headers: &HashMap<HeaderName, HeaderValue>, name: &'static str) -> Option<String> {
        headers.get(&HeaderName::from_static(name)).map(|v| v.to_str().unwrap().to_string())
    }

    /// A call and a resource read whose `_meta` names a context carry it as
    /// the session and the context, in the hyphenated form the LLM requests
    /// use, and no turn. Falsified by `origin_of` dropping either arm or
    /// `with_origin` not inserting.
    #[test]
    fn a_call_or_read_for_a_context_names_it() {
        let context = ContextId::new();
        for msg in [call(Some(meta(&context.to_hex()))), read(Some(meta(&context.to_hex())))] {
            let headers = with_origin(&msg, HashMap::new());
            assert_eq!(header(&headers, "x-session-id"), Some(context.to_string()));
            assert_eq!(header(&headers, "x-kaijutsu-context"), Some(context.to_string()));
            assert_eq!(header(&headers, "x-kaijutsu-turn"), None);
        }
    }

    /// A call made in a turn names it, in the form the LLM requests use.
    /// Falsified by `origin_of` dropping the turn.
    #[test]
    fn a_call_in_a_turn_names_it() {
        let (context, turn) = (ContextId::new(), TurnId::new());
        let mut meta = meta(&context.to_hex());
        meta.0.insert(TURN_META.to_string(), serde_json::Value::String(turn.to_hex()));
        let headers = with_origin(&call(Some(meta)), HashMap::new());
        assert_eq!(header(&headers, "x-kaijutsu-turn"), Some(turn.to_string()));
        assert_eq!(header(&headers, "x-session-id"), Some(context.to_string()));
    }

    /// A request naming no context, or one that does not parse, leaves the
    /// configured headers as they were.
    #[test]
    fn a_request_for_no_context_keeps_the_configured_headers() {
        let configured: HashMap<HeaderName, HeaderValue> =
            [(HeaderName::from_static("x-team"), HeaderValue::from_static("infra"))].into();
        for msg in [call(None), read(None), call(Some(meta("not-a-context")))] {
            assert_eq!(with_origin(&msg, configured.clone()), configured);
        }
    }

    /// A call carries the trace context its `_meta` holds as W3C headers;
    /// an empty `tracestate` is left off. Falsified by `with_origin` dropping
    /// [`trace_of`].
    #[test]
    fn a_call_carries_its_trace_context() {
        let mut meta = meta(&ContextId::new().to_hex());
        let traceparent = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        meta.insert(TRACE_META.to_string(), serde_json::json!({"traceparent": traceparent, "tracestate": ""}));
        let headers = with_origin(&call(Some(meta)), HashMap::new());
        assert_eq!(header(&headers, "traceparent").as_deref(), Some(traceparent));
        assert_eq!(header(&headers, "tracestate"), None);
    }

    /// The origin replaces a configured session header: one connection serves
    /// every context, so a fixed one would misname all but one.
    #[test]
    fn the_origin_replaces_a_configured_session_header() {
        let context = ContextId::new();
        let configured: HashMap<HeaderName, HeaderValue> =
            [(HeaderName::from_static("x-session-id"), HeaderValue::from_static("fixed"))].into();
        let headers = with_origin(&call(Some(meta(&context.to_hex()))), configured);
        assert_eq!(header(&headers, "x-session-id"), Some(context.to_string()));
    }
}
