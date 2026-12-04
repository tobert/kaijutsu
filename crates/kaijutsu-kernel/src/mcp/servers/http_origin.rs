//! Session headers on an external MCP server's HTTP requests.
//!
//! One streamable-HTTP connection serves every context, so its configured
//! headers cannot name one. [`OriginHeaders`] wraps the transport's HTTP
//! client and adds the session and context headers ([`crate::llm::session`])
//! to each POST whose `_meta` names a context ([`CONTEXT_META`]). Requests
//! made for no context (initialize, tools/list) carry none.

use std::collections::HashMap;
use std::sync::Arc;

use futures::stream::BoxStream;
use http::{HeaderName, HeaderValue};
use kaijutsu_types::ContextId;
use rmcp::model::{ClientJsonRpcMessage, ClientRequest, GetMeta, JsonRpcMessage, RequestMetaObject};
use rmcp::transport::streamable_http_client::{
    SseError, StreamableHttpClient, StreamableHttpError, StreamableHttpPostResponse, StreamableHttpResponseLimits,
};
use sse_stream::Sse;

use crate::llm::session::Origin;

/// The `_meta` key a call names its context under.
pub(crate) const CONTEXT_META: &str = "io.kaijutsu.v1.context_id";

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

/// The context `message` is a call for, from its `_meta`.
fn origin_of(message: &ClientJsonRpcMessage) -> Option<Origin> {
    let JsonRpcMessage::Request(request) = message else { return None };
    let typed: Option<&RequestMetaObject> = match &request.request {
        ClientRequest::CallToolRequest(r) => r.params.meta.as_ref(),
        ClientRequest::ReadResourceRequest(r) => r.params.meta.as_ref(),
        _ => None,
    };
    let meta = typed.unwrap_or_else(|| request.request.get_meta());
    let id = meta.get(CONTEXT_META)?.as_str()?;
    match ContextId::parse(id) {
        Ok(context) => Some(Origin::context(context)),
        Err(e) => {
            tracing::warn!(target: "kaijutsu::mcp", %id, error = %e, "an MCP call's context id does not parse; it goes without session headers");
            None
        }
    }
}

/// `headers` with `message`'s session headers added; they replace a
/// configured header of the same name.
fn with_origin(
    message: &ClientJsonRpcMessage,
    mut headers: HashMap<HeaderName, HeaderValue>,
) -> HashMap<HeaderName, HeaderValue> {
    if let Some(origin) = origin_of(message) {
        for (name, value) in origin.headers() {
            match HeaderValue::try_from(value) {
                Ok(value) => {
                    headers.insert(HeaderName::from_static(name), value);
                }
                Err(e) => tracing::warn!(target: "kaijutsu::mcp", header = name, error = %e, "a session header value is not sendable; the call goes without it"),
            }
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
