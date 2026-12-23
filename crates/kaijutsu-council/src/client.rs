//! HTTP transport shared by council server calls.
//!
//! Failures return typed [`CouncilError`] values; callers inspect
//! `retry_after` and decide whether to retry.

use std::time::Duration;

use reqwest::header::{HeaderName, HeaderValue, CONTENT_TYPE, RETRY_AFTER};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;

use nagaya_api::{ErrorBody, ErrorDetail, ErrorType, Invalid};

/// Longest slice of a response body kept in an error.
const BODY_EXCERPT: usize = 512;

/// Why a call failed.
#[derive(Debug, thiserror::Error)]
pub enum CouncilError {
    /// A nagaya (/v1/nagaya) route answered with an error status. `error` is the decoded
    /// body when it matched the contract's error object; `body` is the start
    /// of the raw text either way.
    #[error("council server answered {status}{}{}", .error.as_ref().map(|e| format!(": {:?}: {}", e.r#type, e.message)).unwrap_or_default(), request_note(.request_id))]
    Status {
        status: u16,
        error: Option<ErrorDetail>,
        /// The `Retry-After` header, when it held whole seconds.
        retry_after: Option<Duration>,
        body: String,
        /// The server's id for the request: the `request-id` header, else
        /// the body's `request_id`.
        request_id: Option<String>,
    },
    /// A nagaya (/v1/nagaya) `413` of type `context_full`: the prompt leaves no room
    /// for a reply, and nothing ran. The caller forks the context.
    #[error("council server answered 413 context_full: {message}{}", request_note(.request_id))]
    ContextFull {
        message: String,
        /// The start of the raw body, which carries the server's counts.
        body: String,
        request_id: Option<String>,
    },
    /// A nagaya (/v1/nagaya) stream's `error` event: the server failed after the
    /// stream began, and nothing more follows.
    #[error("council server failed mid-stream: {:?}: {}{}", .error.r#type, .error.message, request_note(.request_id))]
    Stream { error: ErrorDetail, request_id: Option<String> },
    /// The stream ended before its `done` event. What arrived is not a reply.
    #[error("council server stream ended before its done event: {0}")]
    Truncated(String),
    /// The call took longer than the client's timeout.
    #[error("council server call timed out")]
    Timeout,
    /// The request did not reach the server or the reply did not arrive whole.
    #[error("council server transport failed: {0}")]
    Transport(String),
    /// The server answered success with a body outside the schema, or with a
    /// success status the contract does not give for the call.
    #[error("council server reply outside the schema ({what}): {message}")]
    Decode {
        what: &'static str,
        message: String,
        body: String,
    },
    /// The client refused to send a request the contract forbids.
    #[error("{0}")]
    Request(String),
    /// The server held a spec under a different id than the canonical one.
    #[error("spec id disagrees: computed {computed}, server says {server}")]
    SpecIdMismatch { computed: String, server: String },
}

impl CouncilError {
    /// The HTTP status, when the server answered with one.
    pub fn status(&self) -> Option<u16> {
        match self {
            CouncilError::Status { status, .. } => Some(*status),
            CouncilError::ContextFull { .. } => Some(413),
            CouncilError::Stream { error, .. } => match error.r#type {
                ErrorType::Busy => Some(429),
                ErrorType::Internal => Some(500),
                ErrorType::Unavailable | ErrorType::ModelUnavailable => Some(503),
                ErrorType::Timeout => Some(504),
                _ => None,
            },
            _ => None,
        }
    }

    /// Whether the server refused the request's `thinking`: a 400 whose
    /// `param` is `thinking`, `context.thinking` (a generation's one context),
    /// or `contexts[N].thinking`. The served model
    /// takes another `thinking` than the caller's identity said.
    pub fn refuses_thinking(&self) -> bool {
        let CouncilError::Status { status: 400, error: Some(error), .. } = self else { return false };
        match error.param.as_deref() {
            Some("thinking" | "context.thinking") => true,
            Some(p) => p
                .strip_prefix("contexts[")
                .and_then(|rest| rest.strip_suffix("].thinking"))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
            None => false,
        }
    }

    /// The `Retry-After` header of an error status, when it held whole
    /// seconds.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            CouncilError::Status { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

/// ` (request <id>)` when the server named the request.
fn request_note(request_id: &Option<String>) -> String {
    request_id.as_ref().map(|id| format!(" (request {id})")).unwrap_or_default()
}

impl From<Invalid> for CouncilError {
    fn from(e: Invalid) -> Self {
        match e.param {
            Some(param) => CouncilError::Request(format!("invalid request: {param}: {}", e.message)),
            None => CouncilError::Request(format!("invalid request: {}", e.message)),
        }
    }
}

pub(crate) fn excerpt(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    text.chars().take(BODY_EXCERPT).collect()
}

/// A client for one nagaya (/v1/nagaya) server.
#[derive(Clone, Debug)]
pub struct CouncilClient {
    http: reqwest::Client,
    base: String,
    pub(crate) timeout: Duration,
    headers: Vec<(&'static str, String)>,
}

impl CouncilClient {
    /// A client for the server at `base_url` (such as `http://localhost:8090`).
    /// `timeout` bounds each call that does not take its own. The client
    /// ignores proxy environment variables: the server is addressed directly.
    #[allow(clippy::result_large_err)] // CouncilError is a public error enum with status/body diagnostics
    pub fn new(base_url: impl Into<String>, timeout: Duration) -> Result<Self, CouncilError> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .map_err(|e| CouncilError::Transport(e.to_string()))?;
        Ok(CouncilClient {
            http,
            base: base_url.into().trim_end_matches('/').to_string(),
            timeout,
            headers: Vec::new(),
        })
    }

    /// Sends `headers` on every call, such as the session and W3C trace
    /// context of the request a call is made for. Each replaces a header of
    /// the same name given before; a call's own header of the same name wins.
    pub fn with_headers(mut self, headers: impl IntoIterator<Item = (&'static str, String)>) -> Self {
        for (name, value) in headers {
            self.headers.retain(|(n, _)| *n != name);
            self.headers.push((name, value));
        }
        self
    }

    /// A call whose success is one JSON body.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        headers: &[(&'static str, String)],
        timeout: Duration,
        expect: u16,
        what: &'static str,
    ) -> Result<T, CouncilError> {
        let bytes = self.call(method, path, body, headers, timeout, expect).await?;
        decode(&bytes, what)
    }

    /// A call whose whole reply is read within `timeout`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        headers: &[(&'static str, String)],
        timeout: Duration,
        expect: u16,
    ) -> Result<Vec<u8>, CouncilError> {
        self.call_any(method, path, body, headers, timeout, &[expect]).await.map(|(_, bytes)| bytes)
    }

    /// A call whose whole reply is read within `timeout` and whose status is
    /// one of `expect`. Returns the status with the body.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn call_any(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        headers: &[(&'static str, String)],
        timeout: Duration,
        expect: &[u16],
    ) -> Result<(u16, Vec<u8>), CouncilError> {
        let resp = self.send(method, path, body, headers, Some(timeout)).await?;
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(map_reqwest)?.to_vec();
        if expect.contains(&status.as_u16()) {
            return Ok((status.as_u16(), bytes));
        }
        Err(CouncilError::Decode {
            what: "status",
            message: format!("expected {}, got {status}", expect.iter().map(u16::to_string).collect::<Vec<_>>().join(" or ")),
            body: excerpt(&bytes),
        })
    }

    /// Sends a request and returns the response once its status is a
    /// success. An error status reads the body and becomes an error.
    /// With `timeout` of `None`, nothing bounds the call: a stream bounds each
    /// read itself. A body is JSON unless `headers` names its `content-type`.
    pub(crate) async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        headers: &[(&'static str, String)],
        timeout: Option<Duration>,
    ) -> Result<reqwest::Response, CouncilError> {
        let mut req = self.http.request(method, format!("{}{}", self.base, path));
        if let Some(timeout) = timeout {
            req = req.timeout(timeout);
        }
        for (name, value) in headers {
            req = req.header(header_name(name)?, header_value(name, value)?);
        }
        for (name, value) in &self.headers {
            if !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
                req = req.header(header_name(name)?, header_value(name, value)?);
            }
        }
        if let Some(body) = body {
            if !headers.iter().chain(&self.headers).any(|(n, _)| n.eq_ignore_ascii_case("content-type")) {
                req = req.header(CONTENT_TYPE, "application/json");
            }
            req = req.body(body);
        }
        let resp = req.send().await.map_err(map_reqwest)?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let retry_after = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        let request_id = resp
            .headers()
            .get(nagaya_api::ids::REQUEST_ID_HEADER)
            .and_then(|v| v.to_str().ok())
            .filter(|v| nagaya_api::ids::is_request_id(v))
            .map(str::to_string);
        let bytes = resp.bytes().await.map_err(map_reqwest)?.to_vec();
        Err(status_error(status, retry_after, request_id, &bytes))
    }
}

/// Decodes a success body. Unknown fields are ignored; a missing field or a
/// wrong type is a decode error.
#[allow(clippy::result_large_err)] // CouncilError is a public error enum with status/body diagnostics
pub(crate) fn decode<T: DeserializeOwned>(bytes: &[u8], what: &'static str) -> Result<T, CouncilError> {
    serde_json::from_slice(bytes).map_err(|e| CouncilError::Decode {
        what,
        message: e.to_string(),
        body: excerpt(bytes),
    })
}

fn status_error(
    status: StatusCode,
    retry_after: Option<Duration>,
    request_id: Option<String>,
    bytes: &[u8],
) -> CouncilError {
    let decoded = serde_json::from_slice::<ErrorBody>(bytes).ok();
    let request_id = request_id.or_else(|| decoded.as_ref().and_then(|b| b.request_id.clone()));
    match decoded.map(|b| b.error) {
        Some(e) if status.as_u16() == 413 && e.r#type == ErrorType::ContextFull => {
            CouncilError::ContextFull { message: e.message, body: excerpt(bytes), request_id }
        }
        error => CouncilError::Status { status: status.as_u16(), error, retry_after, body: excerpt(bytes), request_id },
    }
}

pub(crate) fn map_reqwest(e: reqwest::Error) -> CouncilError {
    if e.is_timeout() {
        CouncilError::Timeout
    } else {
        CouncilError::Transport(e.to_string())
    }
}

/// A header name in its lowercase form; one the HTTP grammar refuses is an error.
#[allow(clippy::result_large_err)]
fn header_name(name: &str) -> Result<HeaderName, CouncilError> {
    HeaderName::from_bytes(name.as_bytes()).map_err(|_| CouncilError::Request(format!("{name:?} is not a valid header name")))
}

#[allow(clippy::result_large_err)]
fn header_value(name: &str, value: &str) -> Result<HeaderValue, CouncilError> {
    HeaderValue::from_str(value).map_err(|_| CouncilError::Request(format!("{name} header value is not valid")))
}

#[allow(clippy::result_large_err)]
pub(crate) fn to_body<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, CouncilError> {
    serde_json::to_vec(value).map_err(|e| CouncilError::Request(format!("request does not serialize: {e}")))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// A council server answers an error with `Connection: close` and expects the
    /// next request on a new connection. This server leaves each socket open
    /// after its answer and counts requests per connection.
    ///
    /// Falsified by a client that keeps the connection alive past the header:
    /// the second call arrives on the first connection.
    #[tokio::test]
    async fn a_busy_answer_with_connection_close_sends_the_next_request_on_a_new_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let per_connection: Arc<std::sync::Mutex<Vec<Arc<AtomicUsize>>>> = Arc::default();
        let counts = per_connection.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let requests = Arc::new(AtomicUsize::new(0));
                counts.lock().unwrap().push(requests.clone());
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let mut seen = Vec::new();
                    loop {
                        let Ok(n) = sock.read(&mut buf).await else { return };
                        if n == 0 {
                            return;
                        }
                        seen.extend_from_slice(&buf[..n]);
                        while let Some(i) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                            seen.drain(..i + 4);
                            requests.fetch_add(1, Ordering::SeqCst);
                            let body = r#"{"error": {"code": 429, "message": "busy", "type": "busy"}}"#;
                            let out = format!(
                                "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\nretry-after: 1\r\n\
                                 connection: close\r\ncontent-length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = sock.write_all(out.as_bytes()).await;
                        }
                    }
                });
            }
        });
        let client = CouncilClient::new(&base, Duration::from_secs(5)).unwrap();
        for _ in 0..2 {
            let error = client.identity().await.unwrap_err();
            assert_eq!(error.status(), Some(429));
            assert_eq!(error.retry_after(), Some(Duration::from_secs(1)));
        }
        let counts: Vec<usize> = per_connection.lock().unwrap().iter().map(|c| c.load(Ordering::SeqCst)).collect();
        assert_eq!(counts, vec![1, 1], "each request on its own connection");
    }

    /// A 400 refuses `thinking` when its `param` names `thinking` or a
    /// context's `thinking`, and only then.
    ///
    /// Falsified by a 400 naming another param, or another status, read as
    /// a refused `thinking`.
    #[test]
    fn a_400_naming_thinking_refuses_thinking() {
        let status = |status: u16, param: Option<&str>| CouncilError::Status {
            status,
            error: Some(ErrorDetail {
                r#type: ErrorType::InvalidRequest,
                message: "m".into(),
                param: param.map(str::to_string),
                prompt_tokens: None,
                context_tokens: None,
                model: None,
                status: None,
            }),
            retry_after: None,
            body: String::new(),
            request_id: None,
        };
        for param in ["thinking", "context.thinking", "contexts[0].thinking", "contexts[12].thinking"] {
            assert!(status(400, Some(param)).refuses_thinking(), "{param}");
        }
        for param in [None, Some("contexts"), Some("contexts[].thinking"), Some("contexts[a].thinking"), Some("messages[0].thinking"), Some("context.thinking.x"), Some("other.thinking")] {
            assert!(!status(400, param).refuses_thinking(), "{param:?}");
        }
        assert!(!status(409, Some("thinking")).refuses_thinking());
        assert!(!CouncilError::Request("thinking".into()).refuses_thinking());
    }

    /// A header name the HTTP grammar refuses comes back as an error before
    /// any connection, and a capitalized one is sent in its lowercase form.
    ///
    /// Falsified by a panic on either name.
    #[tokio::test]
    async fn an_invalid_header_name_is_an_error_not_a_panic() {
        let client = CouncilClient::new("http://127.0.0.1:1", Duration::from_secs(1)).unwrap();
        for bad in ["bad name", "", "x:y"] {
            let err = client.send(Method::GET, "/", None, &[(bad, "v".into())], None).await.unwrap_err();
            assert!(matches!(err, CouncilError::Request(_)), "{bad:?}: {err:?}");
        }
        let client = client.with_headers([("Bad Name", "v".to_string())]);
        let err = client.send(Method::GET, "/", None, &[], None).await.unwrap_err();
        assert!(matches!(err, CouncilError::Request(_)), "{err:?}");
        let client = CouncilClient::new("http://127.0.0.1:1", Duration::from_secs(1)).unwrap();
        let sent = client.with_headers([("X-Session-Id", "v".to_string())]).send(Method::GET, "/", None, &[], None).await.unwrap_err();
        assert!(!matches!(sent, CouncilError::Request(_)), "a capitalized name is normalized: {sent:?}");
    }
}
