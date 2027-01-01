//! Loopback HTTP boundary for one pinned artifact revision.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Request, Response};
use hyper_util::rt::TokioIo;
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

const MAX_CONNECTIONS: usize = 4;
const MAX_READS: usize = 1;
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HEADERS: usize = 32;
const MAX_HEADER_BYTES: usize = 16 * 1024;

const CSP: &str = "default-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'; sandbox";
const UNAUTHORIZED_BODY: &str = "unauthorized\n";
const FORBIDDEN_BODY: &str = "forbidden\n";
const BAD_REQUEST_BODY: &str = "bad request\n";
const METHOD_BODY: &str = "method not allowed\n";
const NOT_FOUND_BODY: &str = "not found\n";
const ERROR_BODY: &str = "unavailable\n";

struct State<F> {
    host: String,
    origin: String,
    credential: Vec<u8>,
    route: String,
    read_preview: F,
    read_slot: Arc<Semaphore>,
}

/// Serve one pinned artifact revision on a process-chosen loopback listener.
///
/// Authorization, Host, Origin, fetch metadata, method, headers and target are
/// checked before the preview reader is called. Every response is inert
/// UTF-8 plain text with no cache, no CORS, no cookies, no redirects and
/// `Connection: close`.
pub async fn serve<F, Fut>(
    listener: tokio::net::TcpListener,
    artifact_ref: &str,
    password: &str,
    read_preview: F,
) -> std::io::Result<()>
where
    F: Fn() -> Fut + Clone + 'static,
    Fut: Future<Output = Option<String>> + 'static,
{
    let addr = listener.local_addr()?;
    if addr.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "listener must bind 127.0.0.1"));
    }
    let slug = super::preview::artifact_slug(artifact_ref).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "invalid canonical artifact revision")
    })?;
    if !valid_password(password) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "password must be 64 lowercase hex chars"));
    }
    let host = format!("127.0.0.1:{}", addr.port());
    let origin = format!("http://{host}");
    let route = format!("/artifact/{slug}");
    let credential = format!("viewer:{password}").into_bytes();
    let state = Arc::new(State {
        host,
        origin,
        credential,
        route,
        read_preview,
        read_slot: Arc::new(Semaphore::new(MAX_READS)),
    });
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    // JoinSet aborts every connection task if serve is canceled or dropped.
    let mut connections = JoinSet::new();
    loop {
        while connections.try_join_next().is_some() {}
        let (stream, _) = listener.accept().await?;
        let Ok(permit) = slots.clone().acquire_owned().await else {
            return Err(io::Error::other("connection capacity closed"));
        };
        let state = state.clone();
        connections.spawn_local(async move {
            let _permit = permit;
            let _ = tokio::time::timeout(CONNECTION_TIMEOUT, serve_stream(stream, state)).await;
        });
    }
}

fn valid_password(password: &str) -> bool {
    password.len() == 64
        && password.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

async fn serve_stream<F, Fut>(
    stream: tokio::net::TcpStream,
    state: Arc<State<F>>,
) -> Result<(), hyper::Error>
where
    F: Fn() -> Fut + Clone + 'static,
    Fut: Future<Output = Option<String>> + 'static,
{
    let io = TokioIo::new(stream);
    let service = service_fn(move |req: Request<Incoming>| {
        let state = state.clone();
        async move { Ok::<_, Infallible>(handle_request(req, state).await) }
    });
    let mut builder = http1::Builder::new();
    builder.keep_alive(false);
    builder.max_headers(MAX_HEADERS);
    builder.max_buf_size(MAX_HEADER_BYTES);
    builder.serve_connection(io, service).await
}

async fn handle_request<F, Fut>(
    req: Request<Incoming>,
    state: Arc<State<F>>,
) -> Response<Full<Bytes>>
where
    F: Fn() -> Fut + Clone + 'static,
    Fut: Future<Output = Option<String>> + 'static,
{
    if let Err(response) = check_headers(req.headers(), &state.host, &state.origin) {
        return response;
    }
    if req.method() != Method::GET {
        return respond(405, METHOD_BODY);
    }
    if !credential_valid(req.headers(), &state.credential) {
        return respond(401, UNAUTHORIZED_BODY);
    }
    if !target_valid(&req, &state.route) {
        return respond(404, NOT_FOUND_BODY);
    }
    drop(req);
    // One preview read may be in flight; denied requests never reach here.
    let Ok(_permit) = state.read_slot.clone().acquire_owned().await else {
        return respond(503, ERROR_BODY);
    };
    match (state.read_preview)().await {
        Some(text) if text.len() <= super::preview::MAX_PREVIEW_BYTES => respond(200, text),
        Some(_) => respond(502, ERROR_BODY),
        None => respond(404, NOT_FOUND_BODY),
    }
}

fn check_headers(
    headers: &HeaderMap,
    host: &str,
    origin: &str,
) -> Result<(), Response<Full<Bytes>>> {
    if !host_valid(headers, host)
        || has_proxy_hint(headers)
        || !origin_valid(headers, origin)
        || !fetch_site_valid(headers)
    {
        return Err(respond(403, FORBIDDEN_BODY));
    }
    if !connection_header_valid(headers) || has_body_header(headers) {
        return Err(respond(400, BAD_REQUEST_BODY));
    }
    Ok(())
}

fn host_valid(headers: &HeaderMap, expected: &str) -> bool {
    let mut values = headers.get_all("host").iter();
    matches!((values.next(), values.next()), (Some(value), None) if value.to_str().is_ok_and(|value| value == expected))
}

fn origin_valid(headers: &HeaderMap, expected: &str) -> bool {
    let mut values = headers.get_all("origin").iter();
    match (values.next(), values.next()) {
        (None, _) => true,
        (Some(value), None) => value.to_str().is_ok_and(|value| value == expected),
        _ => false,
    }
}

fn fetch_site_valid(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all("sec-fetch-site").iter();
    match (values.next(), values.next()) {
        (None, _) => true,
        (Some(value), None) => value.to_str().is_ok_and(|value| {
            value.eq_ignore_ascii_case("same-origin") || value.eq_ignore_ascii_case("none")
        }),
        _ => false,
    }
}

fn has_proxy_hint(headers: &HeaderMap) -> bool {
    headers.keys().any(|name| {
        let name = name.as_str();
        name == "forwarded"
            || name.starts_with("x-forwarded-")
            || matches!(name, "x-real-ip" | "via" | "proxy-connection" | "proxy-authorization")
    })
}

fn connection_header_valid(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all("connection").iter();
    match (values.next(), values.next()) {
        (None, _) => true,
        (Some(value), None) => value.to_str().is_ok_and(|value| {
            let mut saw = false;
            let valid = value.split(',').all(|token| {
                let token = token.trim();
                if token.is_empty() {
                    return false;
                }
                saw = true;
                token.eq_ignore_ascii_case("close") || token.eq_ignore_ascii_case("keep-alive")
            });
            valid && saw
        }),
        _ => false,
    }
}

fn has_body_header(headers: &HeaderMap) -> bool {
    headers.keys().any(|name| {
        matches!(
            name.as_str(),
            "content-length"
                | "transfer-encoding"
                | "expect"
                | "trailer"
                | "te"
                | "upgrade"
                | "content-encoding"
                | "content-range"
        )
    })
}

fn credential_valid(headers: &HeaderMap, expected: &[u8]) -> bool {
    let mut values = headers.get_all("authorization").iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return false;
    };
    let Ok(value) = value.to_str() else {
        return false;
    };
    let Some((scheme, token)) = value.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("basic") || token.is_empty() || token.len() > 256 {
        return false;
    }
    let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(token) else {
        return false;
    };
    decoded.len() == expected.len() && bool::from(decoded.as_slice().ct_eq(expected))
}

fn target_valid(req: &Request<Incoming>, route: &str) -> bool {
    let uri = req.uri();
    uri.scheme().is_none()
        && uri.authority().is_none()
        && uri.path_and_query().is_some_and(|path| path.as_str() == route)
}

fn respond(status: u16, body: impl Into<Bytes>) -> Response<Full<Bytes>> {
    let mut builder = Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .header("cache-control", "no-store")
        .header("x-content-type-options", "nosniff")
        .header("referrer-policy", "no-referrer")
        .header("content-security-policy", CSP)
        .header("connection", "close");
    match status {
        401 => {
            builder = builder.header(
                "www-authenticate",
                "Basic realm=\"kaijutsu-web\", charset=\"UTF-8\"",
            );
        }
        405 => {
            builder = builder.header("allow", "GET");
        }
        _ => {}
    }
    builder
        .body(Full::new(body.into()))
        .expect("static response headers are valid")
}

#[cfg(test)]
mod tests {
    use super::serve;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use base64::Engine as _;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::{JoinHandle, LocalSet};

    const ARTIFACT_REF: &str = "artifact:0123456789abcdef0123456789abcdef@7";
    const ARTIFACT_PATH: &str = "/artifact/0123456789abcdef0123456789abcdef@7";
    const PASSWORD: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const ARTIFACT_BODY: &str = "synthetic preview\nline two\twith markup <tag>&\"quotes\"\n";

    struct Server {
        addr: SocketAddr,
        fetches: Arc<AtomicUsize>,
        task: JoinHandle<std::io::Result<()>>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn spawn_server() -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ephemeral loopback");
        let addr = listener.local_addr().expect("bound address");
        let fetches = Arc::new(AtomicUsize::new(0));
        let count = fetches.clone();
        let task = tokio::task::spawn_local(serve(
            listener,
            ARTIFACT_REF,
            PASSWORD,
            move || {
                let count = count.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    Some(ARTIFACT_BODY.to_string())
                }
            },
        ));
        Server { addr, fetches, task }
    }

    fn basic_auth(user: &str, password: &str) -> String {
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        format!("Basic {token}")
    }

    fn raw_request(method: &str, target: &str, headers: &[(&str, &str)], body: &str) -> String {
        let mut out = format!("{method} {target} HTTP/1.1\r\n");
        for (name, value) in headers {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        out.push_str("\r\n");
        out.push_str(body);
        out
    }

    struct Response {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl Response {
        fn parse(raw: &[u8]) -> Self {
            let text = String::from_utf8(raw.to_vec()).expect("response is UTF-8");
            let (head, body) = text.split_once("\r\n\r\n").expect("response has header terminator");
            let mut lines = head.split("\r\n");
            let status = lines
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|code| code.parse().ok())
                .expect("response has numeric status");
            let headers = lines
                .filter_map(|line| line.split_once(':'))
                .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
                .collect();
            Self { status, headers, body: body.to_string() }
        }

        fn header(&self, name: &str) -> Option<&str> {
            self.headers.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
        }

        fn assert_no_credential_echo(&self, secrets: &[&str]) {
            for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
                assert!(!self.body.contains(secret), "credential echoed in body");
                for (name, value) in &self.headers {
                    assert!(!value.contains(secret), "credential echoed in {name}");
                }
            }
        }
    }

    async fn send(addr: SocketAddr, raw: &str) -> Response {
        let exchange = async {
            let mut stream = TcpStream::connect(addr).await.expect("connect loopback");
            stream.write_all(raw.as_bytes()).await.expect("write request");
            let mut out = Vec::new();
            stream.read_to_end(&mut out).await.expect("read response until close");
            Response::parse(&out)
        };
        tokio::time::timeout(Duration::from_secs(5), exchange)
            .await
            .expect("loopback response within deadline")
    }

    #[tokio::test]
    async fn authorized_get_serves_inert_plain_text_without_echoing_credentials() {
        LocalSet::new()
            .run_until(async {
                let server = spawn_server().await;
                let host = format!("127.0.0.1:{}", server.addr.port());
                let origin = format!("http://{host}");
                let auth = basic_auth("viewer", PASSWORD);
                let token = auth.strip_prefix("Basic ").expect("Basic scheme");

                for origin_header in [Some(origin.as_str()), None] {
                    let mut headers = vec![
                        ("Host", host.as_str()),
                        ("Authorization", auth.as_str()),
                        ("Connection", "close"),
                    ];
                    if let Some(origin) = origin_header {
                        headers.push(("Origin", origin));
                    }
                    let response = send(
                        server.addr,
                        &raw_request("GET", ARTIFACT_PATH, &headers, ""),
                    )
                    .await;
                    assert_eq!(response.status, 200, "origin {origin_header:?}");
                    assert_eq!(
                        response.header("content-type"),
                        Some("text/plain; charset=utf-8")
                    );
                    assert_eq!(response.header("cache-control"), Some("no-store"));
                    assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
                    assert_eq!(response.header("referrer-policy"), Some("no-referrer"));
                    assert_eq!(response.header("connection"), Some("close"));
                    assert!(response.header("content-security-policy").is_some_and(|value| {
                        value.contains("default-src 'none'") && value.contains("sandbox")
                    }));
                    assert!(response.header("set-cookie").is_none());
                    assert!(response.header("location").is_none());
                    assert_eq!(response.body, ARTIFACT_BODY);
                    response.assert_no_credential_echo(&[PASSWORD, token]);
                }
                assert!(
                    server.fetches.load(Ordering::SeqCst) >= 1,
                    "authorized read must reach the reader"
                );
            })
            .await;
    }

    #[tokio::test]
    async fn refused_requests_never_fetch_and_never_echo_credentials() {
        LocalSet::new()
            .run_until(async {
                let server = spawn_server().await;
                let port = server.addr.port();
                let host = format!("127.0.0.1:{port}");
                let origin = format!("http://{host}");
                let auth = basic_auth("viewer", PASSWORD);
                let token = auth.strip_prefix("Basic ").expect("Basic scheme");
                let wrong_pass = basic_auth("viewer", &"f".repeat(64));
                let wrong_user = basic_auth("not-viewer", PASSWORD);
                let wrong_host = format!("localhost:{port}");
                let other_origin = "http://evil.example";
                let other_path = "/artifact/11111111111111111111111111111111@7";
                let query_path = format!("{ARTIFACT_PATH}?x=1");
                let absolute_target = format!("http://{host}{ARTIFACT_PATH}");
                let request = |method: &str, target: &str, host_value: Option<&str>, origin_value: Option<&str>, auth_value: Option<&str>, extra: &[(&str, &str)], body: &str| {
                    let mut headers = Vec::new();
                    if let Some(host) = host_value {
                        headers.push(("Host", host));
                    }
                    if let Some(origin) = origin_value {
                        headers.push(("Origin", origin));
                    }
                    if let Some(auth) = auth_value {
                        headers.push(("Authorization", auth));
                    }
                    headers.extend_from_slice(extra);
                    raw_request(method, target, &headers, body)
                };
                let (h, o, a) = (Some(host.as_str()), Some(origin.as_str()), Some(auth.as_str()));
                let cases: Vec<(&str, String, Vec<u16>)> = vec![
                    ("missing authorization", request("GET", ARTIFACT_PATH, h, o, None, &[], ""), vec![401]),
                    ("wrong password", request("GET", ARTIFACT_PATH, h, o, Some(wrong_pass.as_str()), &[], ""), vec![401]),
                    ("wrong username", request("GET", ARTIFACT_PATH, h, o, Some(wrong_user.as_str()), &[], ""), vec![401]),
                    ("malformed authorization", request("GET", ARTIFACT_PATH, h, o, Some("Basic !!!"), &[], ""), vec![401]),
                    ("duplicate authorization", request("GET", ARTIFACT_PATH, h, o, a, &[("Authorization", auth.as_str())], ""), vec![400, 401]),
                    ("post method", request("POST", ARTIFACT_PATH, h, o, a, &[], ""), vec![405]),
                    ("head method", request("HEAD", ARTIFACT_PATH, h, o, a, &[], ""), vec![405]),
                    ("wrong host", request("GET", ARTIFACT_PATH, Some(wrong_host.as_str()), o, a, &[], ""), vec![403]),
                    ("duplicate host", request("GET", ARTIFACT_PATH, h, o, a, &[("Host", host.as_str())], ""), vec![400, 403]),
                    ("missing host", request("GET", ARTIFACT_PATH, None, o, a, &[], ""), vec![400, 403]),
                    ("wrong origin", request("GET", ARTIFACT_PATH, h, Some(other_origin), a, &[], ""), vec![403]),
                    ("cross-site fetch", request("GET", ARTIFACT_PATH, h, o, a, &[("Sec-Fetch-Site", "cross-site")], ""), vec![403]),
                    ("forwarded headers", request("GET", ARTIFACT_PATH, h, o, a, &[("X-Forwarded-Host", host.as_str()), ("Forwarded", "for=127.0.0.1")], ""), vec![403]),
                    ("other artifact path", request("GET", other_path, h, o, a, &[], ""), vec![404]),
                    ("query string", request("GET", query_path.as_str(), h, o, a, &[], ""), vec![400, 404]),
                    ("absolute-form target", request("GET", absolute_target.as_str(), h, o, a, &[], ""), vec![400, 403, 404]),
                    ("body on get", request("GET", ARTIFACT_PATH, h, o, a, &[("Content-Length", "4")], "body"), vec![400, 413]),
                    ("upgrade request", request("GET", ARTIFACT_PATH, h, o, a, &[("Connection", "upgrade"), ("Upgrade", "websocket")], ""), vec![400, 403, 426]),
                ];
                let mut failures = Vec::new();
                for (name, raw, allowed) in cases {
                    let before = server.fetches.load(Ordering::SeqCst);
                    let response = send(server.addr, &raw).await;
                    assert_eq!(
                        server.fetches.load(Ordering::SeqCst),
                        before,
                        "{name}: refused request called reader"
                    );
                    let mut secrets = vec![PASSWORD, token];
                    for value in raw.split("\r\n").filter_map(|line| line.strip_prefix("Authorization: ")) {
                        secrets.push(value.strip_prefix("Basic ").unwrap_or(value));
                    }
                    response.assert_no_credential_echo(&secrets);
                    assert!(response.header("set-cookie").is_none(), "{name}: set-cookie");
                    assert!(response.header("location").is_none(), "{name}: redirect");
                    assert_eq!(
                        response.header("cache-control"),
                        Some("no-store"),
                        "{name}: cache-control"
                    );
                    if response.status == 401 {
                        assert!(
                            response
                                .header("www-authenticate")
                                .is_some_and(|value| value.starts_with("Basic ")),
                            "{name}: missing Basic challenge"
                        );
                    }
                    if !allowed.contains(&response.status) {
                        failures.push(format!(
                            "{name}: got {} expected one of {allowed:?}",
                            response.status
                        ));
                    }
                }
                assert!(failures.is_empty(), "policy status mismatches: {failures:#?}");
            })
            .await;
    }

    #[tokio::test]
    async fn malformed_configuration_is_refused_before_serving() {
        LocalSet::new()
            .run_until(async {
                for (artifact_ref, password) in [
                    ("0123456789abcdef0123456789abcdef@7", PASSWORD),
                    ("artifact:0123456789abcdef0123456789ABCDEF@7", PASSWORD),
                    ("artifact:0123456789abcdef0123456789abcdef@0", PASSWORD),
                    ("artifact:0123456789abcdef0123456789abcdef@07", PASSWORD),
                    (
                        "artifact:0123456789abcdef0123456789abcdef@7",
                        "ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
                    ),
                    ("artifact:0123456789abcdef0123456789abcdef@7", "0123456789abcdef"),
                ] {
                    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
                    let err = tokio::time::timeout(
                        Duration::from_millis(100),
                        serve(listener, artifact_ref, password, || async { Some("never".to_string()) }),
                    )
                    .await
                    .expect("serve must reject malformed input instead of listening")
                    .expect_err("malformed input must fail");
                    assert_eq!(
                        err.kind(),
                        std::io::ErrorKind::InvalidInput,
                        "{artifact_ref} / {password}"
                    );
                }
            })
            .await;
    }
}
