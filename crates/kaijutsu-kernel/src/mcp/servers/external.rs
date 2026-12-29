//! `ExternalMcpServer` — wraps an rmcp subprocess behind `McpServerLike`.
//!
//! Covers:
//! - subprocess / HTTP transport spawn + handshake (lifted from
//!   `mcp_pool.rs`)
//! - `_meta` propagation (`io.kaijutsu.v1.*`)
//! - health flipping to `Down` on transport error and `Degraded` while a
//!   `subscriptions/listen` stream is lost or after it was given up on; a
//!   `Down` server stays down (`kj mcp reload` leaves a registered server
//!   untouched), and subscribing to the resource again replaces a given-up
//!   stream
//! - resource subscriptions only over `subscriptions/listen`: a server that
//!   negotiates a version before 2026-07-28 still serves tools and reads, but
//!   `subscribe` refuses it
//! - `tools/list_changed` marks the cached tool list stale; the next
//!   `list_tools` fetches it again from the server
//! - minimal `ClientHandler` that surfaces rmcp notifications as
//!   `ServerNotification` on the broadcast channel the broker pumps

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use parking_lot::RwLock as PlRwLock;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, CancelTaskParams, ClientCapabilities,
    ClientConfig, ContentBlock, CreateTaskResult, DEFAULT_MRTR_MAX_ROUNDS, ElicitRequestParams,
    ElicitResult, ElicitationAction, GetTaskParams, InputRequest, InputRequests, InputResponses,
    ProgressNotificationParam, ProtocolVersion, ReadResourceRequestParams, RequestMetaObject,
    ResourceContents, SubscriptionFilter, TaskPayload,
    UpdateTaskParams,
};
// Logging and roots are deprecated by SEP-2577 (rmcp 1.8.0+) — kept for now,
// see the `enable_roots` comment on `BrokerClientHandler::with_responder`.
#[allow(deprecated)]
use rmcp::model::{ListRootsResult, LoggingLevel, LoggingMessageNotificationParam};
use rmcp::service::{ClientInitializeError, NotificationContext, Peer, RequestContext, RunningService};
use rmcp::transport::TokioChildProcess;
use rmcp::{ClientHandler, ClientLifecycleMode, ClientServiceExt, RoleClient};
use tokio::process::Command;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use super::super::context::CallContext;
use super::super::oauth::{McpOAuthConfig, McpOAuthConnectError, McpOAuthRegistry};
use super::http_origin::{CONTEXT_META, OriginHeaders, TRACE_META, TURN_META};
use super::super::error::{McpError, McpResult};
use super::super::server_like::{McpServerLike, ServerNotification};
use super::super::types::{
    ElicitationRequest, Health, InstanceId, KernelCallParams, KernelReadResource, KernelResource,
    KernelResourceContents, KernelResourceList, KernelTool, KernelToolResult, LogLevel,
    ToolContent,
};

/// `_meta` namespace.
const META_NAMESPACE: &str = "io.kaijutsu.v1";

/// Default request URI used for `UnixSocket` transport when `url` is omitted.
pub const DEFAULT_UNIX_SOCKET_URL: &str = "http://localhost/mcp";

/// Transport kind for external MCP connections.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum McpTransport {
    #[default]
    Stdio,
    StreamableHttp,
    UnixSocket,
}

/// Connection config for an external MCP server. Superset of what
/// `rmcp::serve_client` needs; broker config loading populates this.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub cwd: Option<String>,
    pub transport: McpTransport,
    pub url: Option<String>,
    /// Unix domain socket path for `UnixSocket` transport.
    pub socket: Option<String>,
    /// Extra HTTP headers sent with every request, for `StreamableHttp` and
    /// `UnixSocket` transports. Values are resolved at config load time.
    pub headers: HashMap<String, String>,
    /// Per-server `InstancePolicy::call_timeout` override, sourced from
    /// mcp.toml's `call_timeout_ms`. `None` falls back to
    /// `TimeoutPolicy::mcp_call_timeout_default`.
    pub call_timeout: Option<std::time::Duration>,
    /// OAuth sign-in for an HTTP server, from mcp.toml's `oauth`. `None`
    /// leaves the server unauthenticated (or on its static `headers`).
    pub oauth: Option<crate::mcp::oauth::McpOAuthConfig>,
}

/// Async callback that answers MCP elicitation requests for an external server.
///
/// Used for legacy `elicitation/create` requests, `2026-07-28` MRTR
/// `input_required` rounds, and in-task `inputRequests` surfaced via
/// `tasks/get`.
pub type ElicitationResponder = Arc<
    dyn Fn(
            ElicitRequestParams,
        ) -> Pin<Box<dyn Future<Output = Result<ElicitResult, rmcp::ErrorData>> + Send>>
        + Send
        + Sync,
>;

/// Minimal `ClientHandler` that translates rmcp notifications onto a
/// broadcast channel of `ServerNotification`, which the broker pumps. It
/// carries no FlowBus references.
#[derive(Clone)]
struct BrokerClientHandler {
    info: ClientConfig,
    tx: broadcast::Sender<ServerNotification>,
    elicitation_responder: Arc<PlRwLock<Option<ElicitationResponder>>>,
    /// Set before `ToolsChanged` is sent: the server's tool list differs from
    /// the cached one. Shared with [`ExternalMcpServer`].
    tools_dirty: Arc<AtomicBool>,
}

impl BrokerClientHandler {
    #[cfg(test)]
    fn new(tx: broadcast::Sender<ServerNotification>) -> Self {
        Self::with_responder(tx, Arc::new(PlRwLock::new(None)))
    }

    // Roots is deprecated by SEP-2577 (rmcp 1.8.0+) with no replacement
    // capability — keep advertising it for peers that still probe for it.
    #[allow(deprecated)]
    fn with_responder(
        tx: broadcast::Sender<ServerNotification>,
        elicitation_responder: Arc<PlRwLock<Option<ElicitationResponder>>>,
    ) -> Self {
        let mut info = ClientConfig::default();
        // Advertise the newest protocol this rmcp knows rather than
        // `ProtocolVersion::default()`, which pins an older version.
        info.protocol_version = ProtocolVersion::V_2026_07_28;
        info.client_info.name = "kaijutsu".into();
        info.client_info.version = env!("CARGO_PKG_VERSION").into();
        info.capabilities = ClientCapabilities::builder()
            .enable_roots()
            .enable_roots_list_changed()
            .enable_tasks()
            .build();
        Self {
            info,
            tx,
            elicitation_responder,
            tools_dirty: Arc::default(),
        }
    }

    /// Clone this handler with a different advertised `protocol_version`, used
    /// when falling back to a legacy `initialize` handshake.
    fn with_protocol_version(&self, protocol_version: ProtocolVersion) -> Self {
        let mut handler = self.clone();
        handler.info.protocol_version = protocol_version;
        handler
    }
}

/// Emit an observable `ServerNotification::Elicitation`, then delegate to the
/// configured [`ElicitationResponder`] or decline with a warning when none is set.
async fn handle_elicitation(
    tx: &broadcast::Sender<ServerNotification>,
    responder: &PlRwLock<Option<ElicitationResponder>>,
    request: ElicitRequestParams,
) -> Result<ElicitResult, rmcp::ErrorData> {
    let (message, schema) = match &request {
        ElicitRequestParams::FormElicitationParams {
            message,
            requested_schema,
            ..
        } => (
            message.clone(),
            serde_json::to_value(requested_schema).ok(),
        ),
        ElicitRequestParams::UrlElicitationParams {
            message,
            url,
            elicitation_id,
            ..
        } => (
            format!("{message} (url mode: {url}, id {elicitation_id})"),
            None,
        ),
        other => (format!("unrecognized elicitation mode: {other:?}"), None),
    };

    let _ = tx.send(ServerNotification::Elicitation(ElicitationRequest {
        message: std::borrow::Cow::Owned(message.clone()),
        schema,
    }));

    let handler = responder.read().clone();
    if let Some(handler) = handler {
        return handler(request).await;
    }

    tracing::warn!("MCP elicitation declined (no responder configured): {message}");
    Ok(ElicitResult::new(ElicitationAction::Decline))
}

// Logging is deprecated by SEP-2577 (rmcp 1.8.0+); see the `enable_roots`
// comment above — same rationale, kept for now.
#[allow(deprecated)]
fn rmcp_level_to_log_level(level: LoggingLevel) -> LogLevel {
    // rmcp's LoggingLevel values: Debug, Info, Notice, Warning, Error,
    // Critical, Alert, Emergency. Collapse to our 5-level enum.
    match format!("{:?}", level).as_str() {
        "Debug" => LogLevel::Debug,
        "Info" | "Notice" => LogLevel::Info,
        "Warning" => LogLevel::Warn,
        _ => LogLevel::Error,
    }
}

impl ClientHandler for BrokerClientHandler {
    fn get_info(&self) -> ClientConfig {
        self.info.clone()
    }

    // Logging is deprecated by SEP-2577 (rmcp 1.8.0+); kept for now — see the
    // `enable_roots` comment on `BrokerClientHandler::new`.
    #[allow(deprecated)]
    fn on_logging_message(
        &self,
        params: LoggingMessageNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) -> impl std::future::Future<Output = ()> + Send + '_ {
        let tx = self.tx.clone();
        async move {
            let level = rmcp_level_to_log_level(params.level);
            let message = match serde_json::to_string(&params.data) {
                Ok(s) => s,
                Err(_) => String::from("<unserializable log payload>"),
            };
            let _ = tx.send(ServerNotification::Log {
                level,
                message,
                tool: params.logger,
            });
        }
    }

    fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) -> impl std::future::Future<Output = ()> + Send + '_ {
        let tx = self.tx.clone();
        async move {
            let token = match &params.progress_token.0 {
                rmcp::model::NumberOrString::String(s) => s.to_string(),
                rmcp::model::NumberOrString::Number(n) => n.to_string(),
            };
            let _ = tx.send(ServerNotification::Progress {
                token,
                progress: params.progress,
                total: params.total,
                message: params.message,
            });
        }
    }

    /// Handle `elicitation/create` from an external server.
    ///
    /// Emits `ServerNotification::Elicitation` on `self.tx`, then delegates to
    /// the configured [`ElicitationResponder`] or declines with a warning when
    /// none is registered.
    fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> impl std::future::Future<Output = Result<ElicitResult, rmcp::ErrorData>> + Send + '_ {
        let tx = self.tx.clone();
        let responder = self.elicitation_responder.clone();
        async move { handle_elicitation(&tx, &responder, request).await }
    }

    fn on_tool_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl std::future::Future<Output = ()> + Send + '_ {
        let tx = self.tx.clone();
        let dirty = self.tools_dirty.clone();
        async move {
            dirty.store(true, Ordering::SeqCst);
            let _ = tx.send(ServerNotification::ToolsChanged);
        }
    }

    /// Resource updates arrive on `subscriptions/listen` streams; one on the
    /// main session answers no subscription of ours, so it is logged, not
    /// forwarded.
    fn on_resource_updated(
        &self,
        params: rmcp::model::ResourceUpdatedNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) -> impl std::future::Future<Output = ()> + Send + '_ {
        tracing::debug!(uri = %params.uri, "dropping resources/updated sent outside a subscriptions/listen stream");
        std::future::ready(())
    }

    fn on_prompt_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl std::future::Future<Output = ()> + Send + '_ {
        let tx = self.tx.clone();
        async move {
            let _ = tx.send(ServerNotification::PromptsChanged);
        }
    }
}

/// The request headers for one streamable-HTTP server: the configured
/// headers plus a `User-Agent` of `kaijutsu/<version>` when none is
/// configured. Every outbound HTTP client identifies itself as kaijutsu.
///
/// An unusable header name or value fails the connection rather than being
/// dropped — a request that silently goes out without its credential comes
/// back as an authentication error far from the mistake.
fn http_headers(
    config: &McpServerConfig,
) -> McpResult<HashMap<http::HeaderName, http::HeaderValue>> {
    let mut headers = HashMap::with_capacity(config.headers.len() + 1);
    for (name, value) in &config.headers {
        let header = http::HeaderName::try_from(name.as_str()).map_err(|e| {
            McpError::Protocol(format!("header '{name}' is not a valid header name: {e}"))
        })?;
        // The error never quotes the value — it may be a credential.
        let header_value = http::HeaderValue::try_from(value.as_str()).map_err(|_| {
            McpError::Protocol(format!(
                "the value configured for header '{name}' cannot be sent in an HTTP header"
            ))
        })?;
        headers.insert(header, header_value);
    }
    headers
        .entry(http::header::USER_AGENT)
        .or_insert_with(|| http::HeaderValue::from_static(crate::llm::http_user_agent()));
    Ok(headers)
}

/// Build the streamable-HTTP transport for one server: its URL plus
/// [`http_headers`].
fn http_transport(
    config: &McpServerConfig,
) -> McpResult<rmcp::transport::StreamableHttpClientTransport<OriginHeaders<reqwest::Client>>> {
    let url = config
        .url
        .as_deref()
        .ok_or_else(|| McpError::Protocol("StreamableHttp transport requires url".to_string()))?;
    let headers = http_headers(config)?;
    let transport_config =
        rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(url)
            .custom_headers(headers);
    let client = OriginHeaders::reqwest()
        .map_err(|e| McpError::Protocol(format!("could not build an HTTP client: {e}")))?;
    Ok(rmcp::transport::StreamableHttpClientTransport::with_client(client, transport_config))
}

/// Build the streamable-HTTP transport for an `oauth` server: [`http_transport`]'s
/// URL and headers, with each request carrying the bearer token of the stored
/// sign-in. rmcp refreshes it through the file store when the server rejects it.
///
/// Built per handshake attempt, so a protocol fallback gets a fresh manager
/// from the same stored grant.
async fn oauth_http_transport(
    config: &McpServerConfig,
    oauth_config: &McpOAuthConfig,
    registry: &McpOAuthRegistry,
) -> McpResult<
    rmcp::transport::StreamableHttpClientTransport<
        rmcp::transport::AuthClient<OriginHeaders<reqwest::Client>>,
    >,
> {
    let url = config
        .url
        .as_deref()
        .ok_or_else(|| McpError::Protocol("StreamableHttp transport requires url".to_string()))?;
    let headers = http_headers(config)?;
    let manager = registry
        .build_auth_manager(&config.name, url, oauth_config)
        .await
        .map_err(|e| match e {
            McpOAuthConnectError::NotSignedIn { .. } => McpError::Protocol(format!(
                "MCP server '{0}' is not signed in; run kj mcp login '{0}'",
                config.name
            )),
            other => McpError::Protocol(format!("{other}; run kj mcp login '{}'", config.name)),
        })?;
    let transport_config =
        rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(url)
            .custom_headers(headers);
    let origin = OriginHeaders::reqwest()
        .map_err(|e| McpError::Protocol(format!("could not build an HTTP client: {e}")))?;
    let client = rmcp::transport::AuthClient::new(origin, manager);
    Ok(rmcp::transport::StreamableHttpClientTransport::with_client(client, transport_config))
}

/// Build the streamable-HTTP-over-Unix-socket transport for one server: its
/// socket path, request URI (defaulting to [`DEFAULT_UNIX_SOCKET_URL`]), and
/// [`http_headers`].
#[cfg(unix)]
fn unix_socket_transport(
    config: &McpServerConfig,
) -> McpResult<
    rmcp::transport::StreamableHttpClientTransport<OriginHeaders<rmcp::transport::UnixSocketHttpClient>>,
> {
    let socket = config
        .socket
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "@")
        .ok_or_else(|| {
            McpError::Protocol("UnixSocket transport requires a non-empty socket path".to_string())
        })?;
    let url = config
        .url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or(DEFAULT_UNIX_SOCKET_URL);
    let headers = http_headers(config)?;
    let transport_config =
        rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(url)
            .custom_headers(headers);
    let client = OriginHeaders(rmcp::transport::UnixSocketHttpClient::new(socket, &transport_config.uri));
    Ok(rmcp::transport::StreamableHttpClientTransport::with_client(client, transport_config))
}

/// Propagate PATH and other essential host env vars onto the child command —
/// matches legacy `mcp_pool::propagate_host_env`.
fn propagate_host_env(cmd: &mut Command) {
    if let Ok(path) = std::env::var("PATH") {
        cmd.env("PATH", path);
    }
    if let Ok(home) = std::env::var("HOME") {
        cmd.env("HOME", home);
    }
}

/// Harden a to-be-spawned external MCP subprocess `Command` against becoming
/// an orphan if this kernel process dies — by any means, including a crash,
/// a panic, or `kill -9`, none of which run `ExternalMcpServer::shutdown` or
/// any other graceful-shutdown code path. Without this, the OS simply
/// reparents the child to init on kernel death and it leaks permanently
/// (every external MCP server — kaibo, bevy_brp, … — is exactly this
/// shape).
///
/// The child has its own process group (`setpgid`) and Linux parent-death
/// signal (`PR_SET_PDEATHSIG(SIGKILL)`).
/// `kill_on_drop` stays as a secondary, weaker backstop — it only fires on a
/// clean in-process `Drop`, which a crash or `kill -9` never triggers.
///
/// Stdio MCP servers intentionally stay in the `service/` cgroup alongside the
/// server rather than migrating into `exec/`: an `exec/` OOM or teardown must
/// not take down shared MCP servers. Revisit if an MCP server becomes
/// memory-heavy.
fn harden_child_command(cmd: &mut Command) {
    // Backstop only: kills the child if this process cleanly drops the
    // `Child` (e.g. a panic unwind reaches a live `RunningService`/
    // `TokioChildProcess`). The real orphan guard is PDEATHSIG below, which
    // also covers `kill -9` and process crashes where no `Drop` ever runs.
    cmd.kill_on_drop(true);

    #[cfg(unix)]
    {
        // SAFETY: `setpgid`/`set_parent_process_death_signal` are
        // async-signal-safe per POSIX; safe to call between fork and exec.
        // Own process group matches kaish's
        // external-command spawn convention.
        #[allow(unsafe_code)]
        unsafe {
            cmd.pre_exec(|| {
                rustix::process::setpgid(None, None)
                    .map_err(|e| std::io::Error::from_raw_os_error(e.raw_os_error()))?;
                #[cfg(target_os = "linux")]
                rustix::process::set_parent_process_death_signal(Some(
                    rustix::process::Signal::KILL,
                ))
                .map_err(|e| std::io::Error::from_raw_os_error(e.raw_os_error()))?;
                Ok(())
            });
        }
    }
}

fn init_error(e: impl std::fmt::Display) -> McpError {
    McpError::Protocol(format!("init: {e}"))
}

enum ServeAttemptError {
    Setup(McpError),
    Init(Box<ClientInitializeError>),
}

impl ServeAttemptError {
    fn into_mcp_error(self, config: &McpServerConfig) -> McpError {
        match self {
            Self::Setup(err) => err,
            Self::Init(err) => init_failure(config, *err),
        }
    }
}

/// Actionable message when an HTTP MCP server rejects an unauthenticated or
/// expired connect attempt (`initialize` or initial `tools/list`).
fn connect_auth_error(config: &McpServerConfig) -> McpError {
    if config.oauth.is_some() {
        McpError::Protocol(format!(
            "OAuth authorization expired or revoked for MCP server '{0}'; run kj mcp login '{0}'",
            config.name
        ))
    } else {
        McpError::Protocol(format!(
            "MCP server '{0}' answered 401 Unauthorized; if it uses OAuth, add `oauth = true` (or \
             a [servers.{0}.oauth] table) to mcp.toml and run kj mcp login '{0}'",
            config.name
        ))
    }
}

/// A failed handshake. A 401 is named for what the player can do about it:
/// sign in (an `oauth` server whose grant was rejected) or configure `oauth`
/// (a plain HTTP server that wants one).
fn init_failure(config: &McpServerConfig, err: ClientInitializeError) -> McpError {
    if config.transport == McpTransport::StreamableHttp && err.is_authorization_required() {
        return connect_auth_error(config);
    }
    init_error(err)
}

/// Open the connection `config.transport` names and run one MCP handshake attempt.
async fn serve_transport_once(
    config: &McpServerConfig,
    handler: BrokerClientHandler,
    lifecycle: ClientLifecycleMode,
    oauth: Option<&Arc<McpOAuthRegistry>>,
) -> Result<RunningService<RoleClient, BrokerClientHandler>, ServeAttemptError> {
    match config.transport {
        McpTransport::Stdio => {
            let mut cmd = Command::new(&config.command);
            cmd.args(&config.args);
            propagate_host_env(&mut cmd);
            for (key, value) in &config.env {
                cmd.env(key, value);
            }
            if let Some(cwd) = &config.cwd {
                cmd.current_dir(cwd);
            }
            harden_child_command(&mut cmd);
            let transport = TokioChildProcess::new(cmd)
                .map_err(|e| ServeAttemptError::Setup(McpError::Protocol(format!("spawn: {e}"))))?;
            handler
                .serve_with_lifecycle(transport, lifecycle)
                .await
                .map_err(|e| ServeAttemptError::Init(Box::new(e)))
        }
        McpTransport::StreamableHttp => match &config.oauth {
            Some(oauth_config) => {
                let registry = oauth.ok_or_else(|| {
                    ServeAttemptError::Setup(McpError::Protocol(format!(
                        "MCP server '{}' is configured for oauth, but this connection has no OAuth \
                         registry",
                        config.name
                    )))
                })?;
                let transport = oauth_http_transport(config, oauth_config, registry)
                    .await
                    .map_err(ServeAttemptError::Setup)?;
                handler
                    .serve_with_lifecycle(transport, lifecycle)
                    .await
                    .map_err(|e| ServeAttemptError::Init(Box::new(e)))
            }
            None => {
                let transport = http_transport(config).map_err(ServeAttemptError::Setup)?;
                handler
                    .serve_with_lifecycle(transport, lifecycle)
                    .await
                    .map_err(|e| ServeAttemptError::Init(Box::new(e)))
            }
        },
        #[cfg(unix)]
        McpTransport::UnixSocket => {
            let transport = unix_socket_transport(config).map_err(ServeAttemptError::Setup)?;
            handler
                .serve_with_lifecycle(transport, lifecycle)
                .await
                .map_err(|e| ServeAttemptError::Init(Box::new(e)))
        }
        #[cfg(not(unix))]
        McpTransport::UnixSocket => Err(ServeAttemptError::Setup(McpError::Protocol(
            "UnixSocket transport is only supported on Unix platforms".to_string(),
        ))),
    }
}

/// Open the connection `config.transport` names and run the MCP handshake
/// over it.
///
/// Starts with [`ClientLifecycleMode::Auto`] probing `2026-07-28`. Servers
/// that reject `2026-07-28` on `server/discover` with
/// `UNSUPPORTED_PROTOCOL_VERSION` (or return a `DiscoverResult` listing only
/// pre-`2026-07-28` revisions) surface
/// [`ClientInitializeError::NoCompatibleProtocolVersion`] out of rmcp's
/// `Auto` mode without falling back; when `server_supported` includes a known
/// legacy `initialize`-era version (or is empty), retry on a fresh transport
/// with [`ClientLifecycleMode::Initialize`] at the newest compatible legacy
/// version.
async fn serve_transport(
    config: &McpServerConfig,
    handler: BrokerClientHandler,
    oauth: Option<&Arc<McpOAuthRegistry>>,
) -> McpResult<RunningService<RoleClient, BrokerClientHandler>> {
    match serve_transport_once(config, handler.clone(), client_lifecycle_mode(), oauth).await {
        Ok(service) => Ok(service),
        Err(ServeAttemptError::Setup(err)) => Err(err),
        Err(ServeAttemptError::Init(err)) => {
            if let ClientInitializeError::NoCompatibleProtocolVersion {
                ref server_supported,
                ..
            } = *err
                && let Some(legacy_version) = legacy_fallback_version(server_supported)
            {
                tracing::info!(
                    server = %config.name,
                    %legacy_version,
                    ?server_supported,
                    "external MCP server does not support 2026-07-28; retrying with legacy initialize"
                );
                return serve_transport_once(
                    config,
                    handler.with_protocol_version(legacy_version),
                    ClientLifecycleMode::Initialize,
                    oauth,
                )
                .await
                .map_err(|e| e.into_mcp_error(config));
            }
            Err(init_failure(config, *err))
        }
    }
}

/// Pick the newest protocol version supported by both `rmcp` and the server
/// that uses the legacy `initialize` handshake (`has_initialize()`).
///
/// When the server rejected `2026-07-28` without advertising a `supported`
/// list (`server_supported` is empty), falls back to
/// [`ProtocolVersion::LATEST_WITH_INITIALIZE`] (`2025-11-25`) so the server
/// can negotiate down in its `InitializeResult`. Returns `None` when the
/// server advertised versions none of which is a known legacy revision.
fn legacy_fallback_version(server_supported: &[ProtocolVersion]) -> Option<ProtocolVersion> {
    if server_supported.is_empty() {
        return Some(ProtocolVersion::LATEST_WITH_INITIALIZE);
    }
    ProtocolVersion::KNOWN_VERSIONS
        .iter()
        .rev()
        .find(|v| v.has_initialize() && server_supported.contains(v))
        .cloned()
}

/// Lifecycle mode for external MCP client connections: probe `server/discover`
/// for `2026-07-28` first, falling back to legacy `initialize` on `2025-11-25`.
fn client_lifecycle_mode() -> ClientLifecycleMode {
    ClientLifecycleMode::Auto {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        legacy_version: Some(ProtocolVersion::V_2025_11_25),
    }
}

/// How long to wait on a remote server for work that only tidies up after a
/// call or a subscription: `tasks/cancel`, and stopping a listen stream.
/// Past it we warn and move on.
const REMOTE_TEARDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Attempts to open a lost `subscriptions/listen` stream again before giving up.
const LISTEN_REESTABLISH_ATTEMPTS: u32 = 5;
/// First wait before re-opening a lost stream; doubles up to eight times this.
const LISTEN_BACKOFF_BASE: std::time::Duration = std::time::Duration::from_secs(1);
/// A stream that stayed up this long before ending is not counted against
/// [`LISTEN_REESTABLISH_ATTEMPTS`]; a shorter one is, whatever it delivered.
const LISTEN_STABLE_AFTER: std::time::Duration = std::time::Duration::from_secs(30);
/// Bound on opening one `subscriptions/listen` stream.
const LISTEN_OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Open a `subscriptions/listen` stream, at most [`LISTEN_OPEN_TIMEOUT`].
async fn open_listen(
    peer: &Peer<RoleClient>,
    filter: SubscriptionFilter,
) -> Result<rmcp::service::Subscription, rmcp::service::ServiceError> {
    tokio::time::timeout(LISTEN_OPEN_TIMEOUT, peer.listen(filter))
        .await
        .map_err(|_| rmcp::service::ServiceError::Timeout {
            timeout: LISTEN_OPEN_TIMEOUT,
        })?
}

/// Active background task driving one `subscriptions/listen` stream.
struct SubscriptionHandle {
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    /// Why the stream is gone while the task re-establishes it or after it
    /// gave up; `None` while the stream is live.
    lost: Arc<PlRwLock<Option<String>>>,
}

/// Forward a notification delivered on a `subscriptions/listen` stream onto
/// the server's broker-visible broadcast channel.
fn forward_subscription_notification(
    tx: &broadcast::Sender<ServerNotification>,
    tools_dirty: &AtomicBool,
    notif: rmcp::model::ServerNotification,
) {
    match notif {
        rmcp::model::ServerNotification::ResourceUpdatedNotification(n) => {
            let _ = tx.send(ServerNotification::ResourceUpdated { uri: n.params.uri });
        }
        rmcp::model::ServerNotification::ToolListChangedNotification(_) => {
            tools_dirty.store(true, Ordering::SeqCst);
            let _ = tx.send(ServerNotification::ToolsChanged);
        }
        rmcp::model::ServerNotification::PromptListChangedNotification(_) => {
            let _ = tx.send(ServerNotification::PromptsChanged);
        }
        rmcp::model::ServerNotification::ResourceListChangedNotification(_) => {
            tracing::debug!("MCP resource list changed notification received");
        }
        _ => {}
    }
}

/// Cancel one `subscriptions/listen` task and wait for it to finish. A task
/// stuck on an unresponsive server is abandoned after
/// [`REMOTE_TEARDOWN_TIMEOUT`] with a warning.
async fn stop_subscription(uri: &str, handle: SubscriptionHandle) {
    handle.cancel.cancel();
    let mut task = handle.task;
    if tokio::time::timeout(REMOTE_TEARDOWN_TIMEOUT, &mut task)
        .await
        .is_err()
    {
        tracing::warn!(
            uri = %uri,
            "subscriptions/listen task did not stop within {REMOTE_TEARDOWN_TIMEOUT:?}; abandoning it"
        );
        task.abort();
    }
}

/// The server's tools as the broker sees them, plus raw server-claimed annotations.
fn kernel_tools(
    instance: &InstanceId,
    tools: Vec<rmcp::model::Tool>,
) -> (Vec<KernelTool>, HashMap<String, crate::council::tool_action::UntrustedToolAnnotations>) {
    let mut annotations = HashMap::new();
    let out = tools
        .into_iter()
        .map(|t| {
            if let Some(ann) = t.annotations {
                annotations.insert(
                    t.name.to_string(),
                    crate::council::tool_action::UntrustedToolAnnotations {
                        title: ann.title,
                        read_only_hint: ann.read_only_hint,
                        destructive_hint: ann.destructive_hint,
                        idempotent_hint: ann.idempotent_hint,
                        open_world_hint: ann.open_world_hint,
                    },
                );
            }
            KernelTool {
                instance: instance.clone(),
                name: t.name.to_string(),
                description: t.description.map(|s| s.to_string()),
                input_schema: serde_json::Value::Object(t.input_schema.as_ref().clone()),
            }
        })
        .collect();
    (out, annotations)
}

pub struct ExternalMcpServer {
    instance_id: InstanceId,
    /// What this server was started from, for saying what a reload changes.
    config: McpServerConfig,
    service: PlRwLock<Option<RunningService<RoleClient, BrokerClientHandler>>>,
    tools_cache: PlRwLock<Vec<KernelTool>>,
    annotations_cache: PlRwLock<HashMap<String, crate::council::tool_action::UntrustedToolAnnotations>>,
    notif_tx: broadcast::Sender<ServerNotification>,
    /// Active `subscriptions/listen` tasks keyed by resource URI.
    subscriptions: PlRwLock<HashMap<String, SubscriptionHandle>>,
    /// Set to `true` when a transport error occurs or the server shuts down.
    /// Drives `health()`.
    down: AtomicBool,
    /// Why `down` is set; written before the flag.
    down_reason: PlRwLock<Option<String>>,
    /// Set once by `shutdown`; no subscription is installed after it.
    closed: AtomicBool,
    /// The server announced a tool list change the cache has not caught up
    /// with. Shared with the notification handler.
    tools_dirty: Arc<AtomicBool>,
    /// Where this server's images go ([`Self::with_images`]). Without one an
    /// image is refused, never passed on as base64 text.
    images: Option<ImageStore>,
    /// Optional async responder for elicitation requests (legacy, MRTR, and tasks).
    elicitation_responder: Arc<PlRwLock<Option<ElicitationResponder>>>,
}

use super::block::ImageStore;

impl ExternalMcpServer {
    /// Connect to an external MCP server per the given config. `instance_id`
    /// is used as the broker registration key; for existing `mcp_config.rs`
    /// entries it's typically `config.name`.
    ///
    /// `connect_timeout` bounds the entire spawn + handshake + initial
    /// `list_tools` round-trip. A wedged child server returns
    /// `McpError::Protocol("connect timeout: …")` rather than hanging the
    /// broker init path. Callers should source this from
    /// `kernel.timeouts().mcp_connect_timeout`.
    pub async fn connect(
        config: McpServerConfig,
        instance_id: InstanceId,
        connect_timeout: std::time::Duration,
    ) -> McpResult<Self> {
        Self::connect_with_oauth(config, instance_id, connect_timeout, None).await
    }

    /// [`Self::connect`] for a server that may be configured with `oauth`: its
    /// stored sign-in comes from `oauth`. An `oauth` server connected without a
    /// registry fails rather than going out unauthenticated.
    pub async fn connect_with_oauth(
        config: McpServerConfig,
        instance_id: InstanceId,
        connect_timeout: std::time::Duration,
        oauth: Option<&Arc<McpOAuthRegistry>>,
    ) -> McpResult<Self> {
        let (notif_tx, _) = broadcast::channel(256);
        let elicitation_responder = Arc::new(PlRwLock::new(None));
        let handler =
            BrokerClientHandler::with_responder(notif_tx.clone(), elicitation_responder.clone());
        let tools_dirty = handler.tools_dirty.clone();

        let init = async {
            let service = serve_transport(&config, handler, oauth).await?;
            let tools = service
                .peer()
                .list_all_tools()
                .await
                .map_err(|e| {
                    if config.transport == McpTransport::StreamableHttp
                        && e.is_authorization_required()
                    {
                        connect_auth_error(&config)
                    } else {
                        McpError::Protocol(format!("list_tools: {e}"))
                    }
                })?;
            McpResult::Ok((service, tools))
        };

        let (service, tools) = tokio::time::timeout(connect_timeout, init)
            .await
            .map_err(|_| {
                McpError::Protocol(format!(
                    "connect timeout: spawn+handshake+list_tools exceeded {:?}",
                    connect_timeout
                ))
            })??;

        let (kernel_tools, annotations) = kernel_tools(&instance_id, tools);

        Ok(Self {
            instance_id,
            config,
            service: PlRwLock::new(Some(service)),
            tools_cache: PlRwLock::new(kernel_tools),
            annotations_cache: PlRwLock::new(annotations),
            notif_tx,
            subscriptions: PlRwLock::new(HashMap::new()),
            down: AtomicBool::new(false),
            down_reason: PlRwLock::new(None),
            closed: AtomicBool::new(false),
            tools_dirty,
            images: None,
            elicitation_responder,
        })
    }

    /// Connect to `handler` served over an in-memory pipe, with its tools
    /// listed once as `connect` does. For tests that need a real rmcp peer.
    #[cfg(test)]
    pub(crate) async fn connect_in_memory<H: rmcp::ServerHandler>(
        instance_id: InstanceId,
        handler: H,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (client_io, server_io) = tokio::io::duplex(65536);
        let server_task = tokio::spawn(async move {
            let running = rmcp::serve_server(handler, server_io)
                .await
                .expect("serve_server");
            let _ = running.waiting().await;
        });
        let (notif_tx, _) = broadcast::channel(256);
        let handler = BrokerClientHandler::new(notif_tx.clone());
        let tools_dirty = handler.tools_dirty.clone();
        let service = handler
            .serve_with_lifecycle(client_io, client_lifecycle_mode())
            .await
            .expect("serve_with_lifecycle");
        let tools = service.peer().list_all_tools().await.expect("list_tools");
        let (ktools, annotations) = kernel_tools(&instance_id, tools);
        let server = Self {
            tools_cache: PlRwLock::new(ktools),
            annotations_cache: PlRwLock::new(annotations),
            instance_id,
            config: McpServerConfig::default(),
            service: PlRwLock::new(Some(service)),
            notif_tx,
            subscriptions: PlRwLock::new(HashMap::new()),
            down: AtomicBool::new(false),
            down_reason: PlRwLock::new(None),
            closed: AtomicBool::new(false),
            tools_dirty,
            images: None,
            elicitation_responder: Arc::new(PlRwLock::new(None)),
        };
        (server, server_task)
    }

    /// Attach the images this server returns through `images`.
    pub fn with_images(mut self, images: ImageStore) -> Self {
        self.images = Some(images);
        self
    }

    /// Attach an async responder for MCP elicitation requests.
    pub fn with_elicitation_responder(self, responder: ElicitationResponder) -> Self {
        *self.elicitation_responder.write() = Some(responder);
        self
    }

    /// Replace or clear the elicitation responder at runtime.
    pub fn set_elicitation_responder(&self, responder: Option<ElicitationResponder>) {
        *self.elicitation_responder.write() = responder;
    }

    fn mark_down(&self, reason: impl Into<String>) {
        *self.down_reason.write() = Some(reason.into());
        self.down.store(true, Ordering::SeqCst);
    }

    /// Cancel all active `subscriptions/listen` tasks and wait for them
    /// together, at most [`REMOTE_TEARDOWN_TIMEOUT`] in all.
    async fn cancel_all_subscriptions(&self) {
        let handles: Vec<(String, SubscriptionHandle)> = {
            let mut guard = self.subscriptions.write();
            guard.drain().collect()
        };
        futures::future::join_all(
            handles
                .into_iter()
                .map(|(uri, handle)| async move { stop_subscription(&uri, handle).await }),
        )
        .await;
    }

    fn instance_down_error(&self) -> McpError {
        let reason = self
            .down_reason
            .read()
            .clone()
            .unwrap_or_else(|| "service not initialized".to_string());
        McpError::InstanceDown {
            instance: self.instance_id.clone(),
            reason,
        }
    }

    fn build_meta(&self, ctx: &CallContext) -> RequestMetaObject {
        // RequestMetaObject wraps MetaObject wraps JsonObject (rmcp 3.x split
        // the old flat `Meta` newtype into request/notification/result
        // variants — this is the request one); populate the three kaijutsu
        // fields.
        let mut obj = serde_json::Map::new();
        obj.insert(
            format!("{META_NAMESPACE}.principal_id"),
            serde_json::Value::String(ctx.inv.principal_id.to_hex()),
        );
        // A broker-internal call (`CallContext::system`) is made for no context.
        if let Some(context) = ctx.inv.context_id {
            obj.insert(CONTEXT_META.to_string(), serde_json::Value::String(context.to_hex()));
        }
        if let Some(turn) = ctx.inv.turn {
            obj.insert(TURN_META.to_string(), serde_json::Value::String(turn.to_hex()));
        }
        if !ctx.inv.trace.is_empty() {
            obj.insert(
                TRACE_META.to_string(),
                serde_json::json!({
                    "traceparent": ctx.inv.trace.traceparent,
                    "tracestate": ctx.inv.trace.tracestate,
                }),
            );
        }
        let local_kernel_hex = ctx.kernel_id.to_hex();
        obj.insert(
            format!("{META_NAMESPACE}.kernel_id"),
            serde_json::Value::String(local_kernel_hex.clone()),
        );
        let mut claim = ctx.inv.to_peer_claim();
        if claim.origin_kernel_id.is_none() {
            claim.origin_kernel_id = Some(local_kernel_hex);
        }
        if let Ok(causal) = serde_json::to_value(&claim) {
            obj.insert(format!("{META_NAMESPACE}.causal"), causal);
        }
        let mut meta = RequestMetaObject::from(obj);
        // A server only reports progress against a token the *client* supplied,
        // so without this a 15-minute consult is silent by construction —
        // nothing in `on_progress` could have fired no matter how it was
        // written. The token is self-describing (`kaijutsu/<instance>/<nonce>`)
        // so a progress line identifies its own call without a correlation
        // table on our side.
        meta.set_progress_token(rmcp::model::ProgressToken(
            rmcp::model::NumberOrString::String(
                format!(
                    "kaijutsu/{}/{}",
                    self.instance_id,
                    uuid::Uuid::now_v7().simple()
                )
                .into(),
            ),
        ));
        meta
    }
}

/// Map an `rmcp::ServiceError` into `McpError`. `METHOD_NOT_FOUND` on the wire
/// means the server does not implement that capability — surface as
/// `McpError::Unsupported` without marking the instance down (R8). Every
/// other transport / protocol error flips the instance to `Down` via
/// `mark_down` (passed as a closure so we don't need `&self` here).
fn map_rmcp_service_error(
    err: rmcp::service::ServiceError,
    instance: &InstanceId,
    mark_down: impl FnOnce(String),
) -> McpError {
    use rmcp::service::ServiceError;
    match err {
        ServiceError::McpError(e) if e.code.0 == -32601 => {
            // METHOD_NOT_FOUND — capability simply not advertised.
            McpError::Unsupported
        }
        ServiceError::McpError(e) => {
            // Protocol-level error from the server (e.g. invalid params).
            // Do NOT mark down — the transport is fine, the request was bad.
            let _ = instance;
            McpError::Protocol(e.to_string())
        }
        // Per-call outcomes that say nothing about the instance's health.
        // Marking the whole server Down here would take out every other
        // in-flight and future call to it (e.g. all concurrent kaibo
        // consultations) because one call used a shape we don't drive.
        //
        // `UnexpectedResponse` is the live one: now that we negotiate
        // 2026-07-28, a server is permitted to answer `tools/call` with an
        // MRTR `InputRequiredResult` (SEP-2322) or a `CreateTaskResult`
        // (SEP-2663) — `rmcp` gates both on the peer's negotiated version
        // (`service/server.rs:68`). The raw `Peer` methods we call only match
        // the plain result, so those arrive here. That is "the server tried a
        // protocol feature we don't support", not "the transport is broken".
        ServiceError::UnexpectedResponse => {
            let _ = instance;
            McpError::Unsupported
        }
        ServiceError::InputRequiredRoundsExceeded { max_rounds } => {
            let _ = instance;
            McpError::Protocol(format!(
                "server kept requesting input beyond {max_rounds} MRTR rounds"
            ))
        }
        ServiceError::Timeout { timeout } => {
            // A slow call is not a sick server. A 5–15 minute kaibo
            // consultation that overruns its `call_timeout` must not take the
            // whole instance Down: `mark_down` has no automatic recovery, and
            // only `kj mcp reload` replaces a down server.
            // Genuine unreachability still surfaces as a transport error below.
            let _ = instance;
            McpError::Protocol(format!("call timed out after {timeout:?}"))
        }
        ServiceError::Cancelled { reason } => {
            // We cancelled, or the call was cancelled for us. Not the
            // server's fault and not a health signal.
            let _ = instance;
            McpError::Protocol(format!(
                "call cancelled: {}",
                reason.as_deref().unwrap_or("<unknown>")
            ))
        }
        // A 401 the token could not answer: the server rejected the access
        // token and the stored refresh token could not replace it. Only a new
        // sign-in helps, so say so rather than echoing the transport error.
        e if e.is_authorization_required() => {
            let server = instance.as_str().strip_prefix("external.").unwrap_or(instance.as_str());
            let msg = format!(
                "OAuth authorization expired or revoked for {instance}; run kj mcp login '{server}'"
            );
            mark_down(msg.clone());
            McpError::Protocol(msg)
        }
        // A refresh that failed without a verdict (network, provider outage,
        // token store I/O) says nothing about the grant. Like a timeout, it
        // fails this call and leaves the next one to refresh again.
        e if is_transient_auth_failure(&e) => McpError::Protocol(format!(
            "OAuth token refresh for {instance} failed and will be retried on the next call: {e}"
        )),
        other => {
            let msg = other.to_string();
            mark_down(msg.clone());
            McpError::Protocol(msg)
        }
    }
}

/// Whether `err`'s source chain holds a refresh failure rmcp documents as
/// retryable, or a credential store failure.
fn is_transient_auth_failure(err: &(dyn std::error::Error + 'static)) -> bool {
    use rmcp::transport::auth::AuthError;
    let mut current = Some(err);
    while let Some(e) = current {
        if matches!(
            e.downcast_ref::<AuthError>(),
            Some(AuthError::TokenRefreshFailed(_) | AuthError::CredentialStoreError(_))
        ) {
            return true;
        }
        current = e.source();
    }
    false
}

/// Translate an MCP tool result for the kernel. An image is handed to
/// `attach`, which stores it for the model and answers with its CAS hash or
/// the reason it was refused; the result keeps one short line in its place,
/// never the base64. An image is an `image` content item, or an embedded
/// resource whose blob is an image: by its MIME type, or by its bytes when
/// it has none.
fn translate_result(
    result: CallToolResult,
    mut attach: impl FnMut(&str, &[u8]) -> Result<String, String>,
) -> KernelToolResult {
    let is_error = result.is_error.unwrap_or(false);
    let content = result
        .content
        .into_iter()
        .map(|c: ContentBlock| {
            if let Some(text) = c.as_text() {
                return ToolContent::Text(text.text.clone());
            }
            if let Some(image) = image_in(&c) {
                return ToolContent::Text(attach_line(image, &mut attach));
            }
            match serde_json::to_value(&c) {
                Ok(v) => ToolContent::Json(v),
                Err(_) => ToolContent::Text(String::from("<unserializable content>")),
            }
        })
        .collect();
    KernelToolResult {
        is_error,
        content,
        structured: result.structured_content,
    }
}

/// An image a content item carries: its declared MIME type, its base64
/// payload, and the resource URI it came under.
struct ImagePayload<'a> {
    mime: Option<&'a str>,
    data: &'a str,
    uri: Option<&'a str>,
}

/// The image in `content`, if it carries one. A blob with no MIME type counts
/// when its bytes are an attachable image; any other blob stays as it is.
fn image_in(content: &ContentBlock) -> Option<ImagePayload<'_>> {
    if let Some(image) = content.as_image() {
        return Some(ImagePayload { mime: Some(&image.mime_type), data: &image.data, uri: None });
    }
    let ResourceContents::BlobResourceContents { uri, mime_type, blob, .. } = &content.as_resource()?.resource else {
        return None;
    };
    let is_image = match mime_type.as_deref() {
        Some(mime) => mime.starts_with("image/"),
        None => decode_head(blob).is_some_and(|head| sniffed_attachable(&head).is_some()),
    };
    is_image.then_some(ImagePayload { mime: mime_type.as_deref(), data: blob, uri: Some(uri) })
}

/// The MIME type of `bytes` when they are an image a model can be shown.
fn sniffed_attachable(bytes: &[u8]) -> Option<&'static str> {
    let mime = crate::kj::cas::sniff_image_format(bytes)?.mime();
    super::block::ATTACHABLE_IMAGE_TYPES.contains(&mime).then_some(mime)
}

/// The first bytes of base64 `data`, enough to sniff an image format.
fn decode_head(data: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    // 88 characters are 66 bytes, past `kj::cas::SNIFF_LEN`.
    let head: String = data.chars().filter(|c| !c.is_ascii_whitespace()).take(88).collect();
    // Base64 is ASCII; any other character means the blob is not base64, and
    // slicing it by bytes could split a character.
    if !head.is_ascii() {
        return None;
    }
    let usable = head.len() / 4 * 4;
    base64::engine::general_purpose::STANDARD.decode(&head[..usable]).ok()
}

/// The decoded size of base64 `data`, read without decoding: exact for
/// well-formed data, padded or not.
fn decoded_size_bound(data: &str) -> usize {
    let mut chars = 0usize;
    let mut padding = 0usize;
    for b in data.bytes().filter(|b| !b.is_ascii_whitespace()) {
        chars += 1;
        padding = if b == b'=' { padding + 1 } else { 0 };
    }
    (chars * 3 / 4).saturating_sub(padding.min(2))
}

/// Base64 as MCP carries it; line breaks and other whitespace are ignored.
fn decode_base64(data: &str) -> Result<Vec<u8>, base64::DecodeError> {
    use base64::Engine as _;
    let compact: String = data.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    base64::engine::general_purpose::STANDARD.decode(compact)
}

/// The line a tool result keeps for `image`: where it was attached, or why
/// it was not.
fn attach_line(image: ImagePayload<'_>, attach: &mut impl FnMut(&str, &[u8]) -> Result<String, String>) -> String {
    // The URI is the server's choice: a `data:` URI or a long one would
    // carry the payload or flood the line, so only a short one is named.
    let from = image
        .uri
        .filter(|uri| uri.len() <= 120 && !uri.starts_with("data:"))
        .map(|uri| format!(" from {uri}"))
        .unwrap_or_default();
    let max = super::block::MAX_ATTACHED_IMAGE_BYTES;
    let bound = decoded_size_bound(image.data);
    if bound > max {
        let mime = image.mime.unwrap_or("image");
        return format!("[image {mime}{from} not attached: about {bound} bytes is over the {max} byte image limit]");
    }
    let bytes = match decode_base64(image.data) {
        Ok(bytes) => bytes,
        Err(e) => {
            let mime = image.mime.unwrap_or("image");
            return format!("[image {mime}{from} not attached: its data is not valid base64 ({e})]");
        }
    };
    let Some(mime) = image.mime.or_else(|| sniffed_attachable(&bytes)) else {
        return format!("[image{from} not attached: its bytes are not a recognized image]");
    };
    match attach(mime, &bytes) {
        Ok(hash) => format!("[image {mime}{from}, {} bytes, attached as {hash}; it follows this result]", bytes.len()),
        Err(reason) => format!("[image {mime}{from} not attached: {reason}]"),
    }
}

fn json_kind(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "a boolean",
        serde_json::Value::Number(_) => "a number",
        serde_json::Value::String(_) => "a string",
        serde_json::Value::Array(_) => "an array",
        serde_json::Value::Object(_) => "an object",
    }
}

/// Bounds for SEP-2663 `tasks/get` polling intervals.
const MIN_TASK_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);
const MAX_TASK_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
const DEFAULT_TASK_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

fn clamp_task_poll_interval(poll_interval_ms: Option<u64>) -> std::time::Duration {
    poll_interval_ms
        .map(std::time::Duration::from_millis)
        .unwrap_or(DEFAULT_TASK_POLL_INTERVAL)
        .clamp(MIN_TASK_POLL_INTERVAL, MAX_TASK_POLL_INTERVAL)
}

/// Send `tasks/cancel` for a remote task, waiting at most
/// [`REMOTE_TEARDOWN_TIMEOUT`]. Best effort: a failure is logged, since the
/// caller is already on its way out.
async fn cancel_remote_task(peer: &Peer<RoleClient>, task_id: &str) {
    match tokio::time::timeout(
        REMOTE_TEARDOWN_TIMEOUT,
        peer.cancel_task(CancelTaskParams::new(task_id)),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::warn!(task_id, "tasks/cancel failed: {err}"),
        Err(_) => tracing::warn!(
            task_id,
            "tasks/cancel got no answer within {REMOTE_TEARDOWN_TIMEOUT:?}"
        ),
    }
}

/// Owns the duty to cancel a remote task. Every way out of the poll loop
/// except a terminal task state cancels the task: an error return, an
/// interrupt, and the future being dropped (the broker drops a call at its
/// timeout or on interrupt, before the loop can react).
struct RemoteTask {
    peer: Peer<RoleClient>,
    task_id: String,
    running: bool,
}

impl RemoteTask {
    /// The remote task reached a terminal state; nothing to cancel.
    fn finished(&mut self) {
        self.running = false;
    }

    /// Cancel the remote task now and wait for the answer.
    async fn cancel(&mut self) {
        // One shot: dropping this future mid-cancel must not send a second
        // `tasks/cancel` from `Drop`.
        self.running = false;
        cancel_remote_task(&self.peer, &self.task_id).await;
    }
}

impl Drop for RemoteTask {
    fn drop(&mut self) {
        if !self.running {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(task_id = %self.task_id, "remote task left running: no runtime to cancel it");
            return;
        };
        let peer = self.peer.clone();
        let task_id = std::mem::take(&mut self.task_id);
        tracing::debug!(task_id = %task_id, "dropped while running; cancelling the remote task");
        // A runtime that is shutting down drops this task unrun, and tokio
        // does not say so: the remote task may then outlive the call.
        runtime.spawn(async move { cancel_remote_task(&peer, &task_id).await });
    }
}

impl ExternalMcpServer {
    /// Fulfill server-initiated input requests (MRTR `input_required` or
    /// SEP-2663 `TaskPayload::InputRequired`).
    async fn fulfill_input_requests(
        &self,
        requests: InputRequests,
        cancel: &CancellationToken,
    ) -> McpResult<InputResponses> {
        let mut responses = InputResponses::new();
        for (key, request) in requests {
            let value = match request {
                InputRequest::Elicitation(elicit_req) => {
                    let result = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(McpError::Cancelled),
                        res = handle_elicitation(
                            &self.notif_tx,
                            &self.elicitation_responder,
                            elicit_req.params,
                        ) => res.map_err(|e| McpError::Protocol(format!("elicitation failed: {e}")))?,
                    };
                    serde_json::to_value(result).map_err(|e| {
                        McpError::Protocol(format!("failed to serialize elicitation result: {e}"))
                    })?
                }
                #[allow(deprecated)]
                InputRequest::ListRoots(_) => {
                    serde_json::to_value(ListRootsResult::default()).map_err(|e| {
                        McpError::Protocol(format!("failed to serialize roots result: {e}"))
                    })?
                }
                InputRequest::CreateMessage(_) => return Err(McpError::Unsupported),
                _ => return Err(McpError::Unsupported),
            };
            responses.insert(key, value);
        }
        Ok(responses)
    }

    /// Poll a SEP-2663 task via `tasks/get` until it reaches a terminal state,
    /// fulfilling in-task `inputRequests` via `tasks/update` and forwarding
    /// cancellation via `tasks/cancel`.
    async fn poll_task_to_completion(
        &self,
        peer: &Peer<RoleClient>,
        create_task: CreateTaskResult,
        cancel: &CancellationToken,
        progress_token: String,
    ) -> McpResult<CallToolResult> {
        let task_id = create_task.task.task_id;
        let mut remote = RemoteTask {
            peer: peer.clone(),
            task_id: task_id.clone(),
            running: !create_task.task.status.is_terminal(),
        };
        let mut poll_interval = clamp_task_poll_interval(create_task.task.poll_interval_ms);
        let mut last_status_message = create_task.task.status_message;
        if let Some(msg) = &last_status_message {
            let _ = self.notif_tx.send(ServerNotification::Progress {
                token: progress_token.clone(),
                progress: 0.0,
                total: None,
                message: Some(msg.clone()),
            });
        }

        let mut poll_immediately = create_task.task.status.is_terminal();
        loop {
            if !poll_immediately {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        remote.cancel().await;
                        return Err(McpError::Cancelled);
                    }
                    _ = tokio::time::sleep(poll_interval) => {}
                }
            }
            poll_immediately = false;

            let get_result = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    remote.cancel().await;
                    return Err(McpError::Cancelled);
                }
                res = peer.get_task(GetTaskParams::new(&task_id)) => {
                    res.map_err(|e| map_rmcp_service_error(e, &self.instance_id, |m| self.mark_down(m)))?
                }
            };

            poll_interval = clamp_task_poll_interval(get_result.task.task.poll_interval_ms);
            if get_result.task.task.status_message != last_status_message {
                last_status_message = get_result.task.task.status_message.clone();
                if let Some(msg) = &last_status_message {
                    let _ = self.notif_tx.send(ServerNotification::Progress {
                        token: progress_token.clone(),
                        progress: 0.0,
                        total: None,
                        message: Some(msg.clone()),
                    });
                }
            }

            match get_result.task.payload {
                TaskPayload::Working => continue,
                TaskPayload::InputRequired { input_requests } => {
                    let responses = match self.fulfill_input_requests(input_requests, cancel).await {
                        Ok(responses) => responses,
                        Err(McpError::Cancelled) => {
                            remote.cancel().await;
                            return Err(McpError::Cancelled);
                        }
                        Err(err) => return Err(err),
                    };
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            remote.cancel().await;
                            return Err(McpError::Cancelled);
                        }
                        res = peer.update_task(UpdateTaskParams::new(&task_id, responses)) => {
                            res.map_err(|e| map_rmcp_service_error(e, &self.instance_id, |m| self.mark_down(m)))?;
                        }
                    }
                }
                TaskPayload::Completed { result } => {
                    remote.finished();
                    let call_result: CallToolResult =
                        serde_json::from_value(serde_json::Value::Object(result)).map_err(|e| {
                            McpError::Protocol(format!(
                                "invalid CallToolResult in completed task {task_id}: {e}"
                            ))
                        })?;
                    return Ok(call_result);
                }
                TaskPayload::Failed { error } => {
                    remote.finished();
                    let msg = error
                        .get("message")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| serde_json::Value::Object(error).to_string());
                    return Err(McpError::Protocol(format!("task {task_id} failed: {msg}")));
                }
                TaskPayload::Cancelled => {
                    remote.finished();
                    return Err(McpError::Cancelled);
                }
                _ => {
                    return Err(McpError::Protocol(format!(
                        "unrecognized task payload for task {task_id}"
                    )));
                }
            }
        }
    }
}

#[async_trait]
impl McpServerLike for ExternalMcpServer {
    fn instance_id(&self) -> &InstanceId {
        &self.instance_id
    }

    fn started_from(&self) -> Option<&McpServerConfig> {
        Some(&self.config)
    }

    async fn list_tools(&self, _ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
        if self.tools_dirty.swap(false, Ordering::SeqCst) {
            let peer = {
                let guard = self.service.read();
                match guard.as_ref() {
                    Some(s) => s.peer().clone(),
                    None => return Err(self.instance_down_error()),
                }
            };
            match peer.list_all_tools().await {
                Ok(tools) => {
                    let (ktools, annotations) = kernel_tools(&self.instance_id, tools);
                    *self.tools_cache.write() = ktools;
                    *self.annotations_cache.write() = annotations;
                }
                Err(e) => {
                    // The cache is still stale; the next call tries again.
                    self.tools_dirty.store(true, Ordering::SeqCst);
                    return Err(map_rmcp_service_error(e, &self.instance_id, |reason| {
                        self.mark_down(reason);
                    }));
                }
            }
        }
        Ok(self.tools_cache.read().clone())
    }

    fn tool_annotations(
        &self,
        tool: &str,
    ) -> Option<crate::council::tool_action::UntrustedToolAnnotations> {
        self.annotations_cache.read().get(tool).cloned()
    }

    async fn call_tool(
        &self,
        params: KernelCallParams,
        ctx: &CallContext,
        cancel: CancellationToken,
    ) -> McpResult<KernelToolResult> {
        let context = ctx.require_context()?;
        let local_kernel = ctx.kernel_id.to_hex();
        let target_peer = ctx
            .inv
            .peer_kernel_id
            .as_deref()
            .unwrap_or(self.instance_id.as_str());
        let wait_key = match ctx.inv.turn {
            Some(turn) => format!("{local_kernel}:{}:{}", context.to_hex(), turn.to_hex()),
            None => format!("{local_kernel}:{}", context.to_hex()),
        };
        let mut next_inv = ctx
            .inv
            .check_peer_crossing(
                &local_kernel,
                target_peer,
                kaijutsu_types::now_millis(),
                None,
                Some(&wait_key),
            )
            .map_err(McpError::Refused)?;
        if ctx.inv.peer_kernel_id.is_none() {
            // Do not stamp a local instance alias as a remote kernel UUID.
            next_inv.peer_kernel_id = None;
        }
        let mut next_ctx = ctx.clone();
        next_ctx.inv = next_inv;

        if self.down.load(Ordering::SeqCst) {
            let reason = self
                .down_reason
                .read()
                .clone()
                .unwrap_or_else(|| "instance is down".to_string());
            return Err(McpError::InstanceDown {
                instance: self.instance_id.clone(),
                reason,
            });
        }

        // Build CallToolRequestParams, attaching _meta and arguments.
        let mut req = CallToolRequestParams::new(params.tool.clone());
        match params.arguments.clone() {
            serde_json::Value::Object(map) => req = req.with_arguments(map),
            serde_json::Value::Null => {}
            other => {
                return Err(McpError::InvalidParams(serde::de::Error::custom(format!(
                    "tool arguments must be a JSON object, got {}",
                    json_kind(&other)
                ))));
            }
        }
        let meta = self.build_meta(&next_ctx);
        let progress_token = meta
            .get_progress_token()
            .map(|t| match t.0 {
                rmcp::model::NumberOrString::String(s) => s.to_string(),
                rmcp::model::NumberOrString::Number(n) => n.to_string(),
            })
            .unwrap_or_else(|| format!("kaijutsu/{}", self.instance_id));
        req.meta = Some(meta);

        // Snapshot the peer inside a short-lived scope so the parking_lot
        // guard (non-Send) doesn't cross the await.
        let peer = {
            let guard = self.service.read();
            match guard.as_ref() {
                Some(s) => s.peer().clone(),
                None => {
                    return Err(McpError::InstanceDown {
                        instance: self.instance_id.clone(),
                        reason: "service not initialized".to_string(),
                    });
                }
            }
        };

        let mut state_only_rounds = 0usize;
        let mut result = None;
        for _round in 0..DEFAULT_MRTR_MAX_ROUNDS {
            let response = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(McpError::Cancelled),
                res = peer.call_tool_once(req.clone()) => {
                    res.map_err(|e| map_rmcp_service_error(e, &self.instance_id, |m| self.mark_down(m)))?
                }
            };
            match response {
                CallToolResponse::Complete(call_result) => {
                    result = Some(call_result);
                    break;
                }
                CallToolResponse::InputRequired(input_required) => {
                    let had_input_requests = input_required
                        .input_requests
                        .as_ref()
                        .is_some_and(|r| !r.is_empty());
                    if !had_input_requests && input_required.request_state.is_none() {
                        return Err(McpError::Protocol(
                            "input_required response carried neither inputRequests nor requestState"
                                .to_string(),
                        ));
                    }
                    let responses = self
                        .fulfill_input_requests(
                            input_required.input_requests.unwrap_or_default(),
                            &cancel,
                        )
                        .await?;
                    if had_input_requests {
                        state_only_rounds = 0;
                    } else {
                        let millis =
                            (50u64.saturating_mul(1_u64 << state_only_rounds.min(3))).min(250);
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(McpError::Cancelled),
                            _ = tokio::time::sleep(std::time::Duration::from_millis(millis)) => {}
                        }
                        state_only_rounds += 1;
                    }
                    req.input_responses = (!responses.is_empty()).then_some(responses);
                    req.request_state = input_required.request_state;
                }
                CallToolResponse::Task(create_task) => {
                    result = Some(
                        self.poll_task_to_completion(&peer, create_task, &cancel, progress_token)
                            .await?,
                    );
                    break;
                }
                _ => return Err(McpError::Unsupported),
            }
        }
        let result = result.ok_or_else(|| {
            McpError::Protocol(format!(
                "server kept requesting input beyond {DEFAULT_MRTR_MAX_ROUNDS} MRTR rounds"
            ))
        })?;

        Ok(translate_result(result, |mime, bytes| match &self.images {
            Some(images) => images.attach(context, ctx.inv.actor_id, mime, bytes),
            None => Err("this server has no image store".to_string()),
        }))
    }

    async fn list_resources(&self, _ctx: &CallContext) -> McpResult<KernelResourceList> {
        if self.down.load(Ordering::Relaxed) {
            return Err(self.instance_down_error());
        }
        let peer = {
            let guard = self.service.read();
            match guard.as_ref() {
                Some(s) => s.peer().clone(),
                None => return Err(self.instance_down_error()),
            }
        };
        let resources = peer.list_all_resources().await.map_err(|e| {
            map_rmcp_service_error(e, &self.instance_id, |reason| {
                self.mark_down(reason);
            })
        })?;
        let mapped = resources
            .into_iter()
            .map(|r| KernelResource {
                instance: self.instance_id.clone(),
                uri: r.uri.clone(),
                name: r.name.clone(),
                description: r.description.clone(),
                mime_type: r.mime_type.clone(),
                size: r.size,
            })
            .collect();
        Ok(KernelResourceList { resources: mapped })
    }

    async fn read_resource(
        &self,
        uri: &str,
        ctx: &CallContext,
    ) -> McpResult<KernelReadResource> {
        if self.down.load(Ordering::Relaxed) {
            return Err(self.instance_down_error());
        }
        let peer = {
            let guard = self.service.read();
            match guard.as_ref() {
                Some(s) => s.peer().clone(),
                None => return Err(self.instance_down_error()),
            }
        };
        let mut params = ReadResourceRequestParams::new(uri);
        params.meta = Some(self.build_meta(ctx));
        let result = peer.read_resource(params).await.map_err(|e| {
            map_rmcp_service_error(e, &self.instance_id, |reason| {
                self.mark_down(reason);
            })
        })?;
        let contents = result
            .contents
            .into_iter()
            .map(|c| match c {
                ResourceContents::TextResourceContents {
                    uri, mime_type, text, ..
                } => Ok(KernelResourceContents::Text {
                    uri,
                    mime_type,
                    text,
                }),
                ResourceContents::BlobResourceContents {
                    uri, mime_type, blob, ..
                } => Ok(KernelResourceContents::Blob {
                    uri,
                    mime_type,
                    blob_base64: blob,
                }),
                // `ResourceContents` is `#[non_exhaustive]` upstream — the
                // untagged deserializer only ever produces the two variants
                // above from any wire payload today, so this is reachable
                // only after a *future* rmcp bump adds a third shape (and
                // `#[non_exhaustive]` means the compiler cannot flag it for
                // us at that point — hence a runtime guard at all).
                //
                // Dropping the unrecognized content would hand back an
                // incomplete read as though it were complete, which is the
                // data corruption this project ranks below crashing. But the
                // choice isn't drop-or-crash: this function already has an
                // error channel, so fail the CALL loudly and leave the kernel
                // — and every other context sharing it — standing. A panic
                // here would take down a turn (and under `panic = "abort"`
                // the whole kernel) over one unmappable resource read from
                // one external server.
                other => Err(McpError::Protocol(format!(
                    "external MCP server `{}` returned a ResourceContents shape this \
                     kernel cannot map ({other:?}) — an rmcp upgrade added a variant; \
                     add a KernelResourceContents mapping in \
                     mcp/servers/external.rs::read_resource",
                    self.instance_id
                ))),
            })
            .collect::<McpResult<Vec<_>>>()?;
        Ok(KernelReadResource { contents })
    }

    async fn subscribe(&self, uri: &str, _ctx: &CallContext) -> McpResult<()> {
        if self.down.load(Ordering::Relaxed) {
            return Err(self.instance_down_error());
        }
        let peer = {
            let guard = self.service.read();
            match guard.as_ref() {
                Some(s) => s.peer().clone(),
                None => return Err(self.instance_down_error()),
            }
        };

        let version = peer.peer_info().map(|info| info.protocol_version.clone());
        if version.as_ref().is_none_or(|v| *v < ProtocolVersion::V_2026_07_28) {
            let negotiated = version.map_or_else(|| "no version".to_string(), |v| v.to_string());
            return Err(McpError::Protocol(format!(
                "instance {} negotiated MCP {negotiated}; resource subscriptions need 2026-07-28 (subscriptions/listen)",
                self.instance_id
            )));
        }

        {
            let guard = self.subscriptions.read();
            if let Some(existing) = guard.get(uri)
                && !existing.task.is_finished()
            {
                return Ok(());
            }
        }

        let filter = SubscriptionFilter::builder()
            .resource_subscription(uri)
            .build();
        let mut sub = open_listen(&peer, filter.clone()).await.map_err(|e| {
            map_rmcp_service_error(e, &self.instance_id, |reason| {
                self.mark_down(reason);
            })
        })?;

        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let tx = self.notif_tx.clone();
        let uri_for_log = uri.to_string();
        let lost: Arc<PlRwLock<Option<String>>> = Arc::default();
        let task_lost = lost.clone();
        let task_tools_dirty = self.tools_dirty.clone();
        let task = tokio::spawn(async move {
            // Streams lost without having stayed up for
            // `LISTEN_STABLE_AFTER`. Past `LISTEN_REESTABLISH_ATTEMPTS`
            // the task gives up and the server stays degraded until the
            // resource is subscribed again.
            let mut failures = 0u32;
            let mut up_since = tokio::time::Instant::now();
            loop {
                let ended = loop {
                    tokio::select! {
                        biased;
                        _ = task_cancel.cancelled() => {
                            let _ = sub.cancel().await;
                            return;
                        }
                        item = sub.next() => match item {
                            Ok(Some(notif)) => {
                                forward_subscription_notification(&tx, &task_tools_dirty, notif);
                            }
                            Ok(None) => break "the server ended the stream".to_string(),
                            Err(err) => break format!("stream error: {err}"),
                        }
                    }
                };
                if up_since.elapsed() >= LISTEN_STABLE_AFTER {
                    failures = 0;
                }
                let lost_reason = format!("subscriptions/listen stream lost: {ended}");
                *task_lost.write() = Some(lost_reason.clone());
                sub = loop {
                    failures += 1;
                    if failures > LISTEN_REESTABLISH_ATTEMPTS {
                        tracing::warn!(
                            uri = %uri_for_log,
                            "{lost_reason}; gave up after {LISTEN_REESTABLISH_ATTEMPTS} attempts"
                        );
                        *task_lost.write() = Some(format!(
                            "{lost_reason}; not re-established after {LISTEN_REESTABLISH_ATTEMPTS} attempts; subscribe to the resource again to retry"
                        ));
                        return;
                    }
                    let backoff = LISTEN_BACKOFF_BASE * (1 << (failures - 1).min(3));
                    tracing::warn!(
                        uri = %uri_for_log,
                        "{lost_reason}; re-establishing in {backoff:?} (attempt {failures} of {LISTEN_REESTABLISH_ATTEMPTS})"
                    );
                    tokio::select! {
                        biased;
                        _ = task_cancel.cancelled() => return,
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    let opened = tokio::select! {
                        biased;
                        _ = task_cancel.cancelled() => return,
                        opened = open_listen(&peer, filter.clone()) => opened,
                    };
                    match opened {
                        Ok(new_sub) => break new_sub,
                        Err(err) => tracing::warn!(
                            uri = %uri_for_log,
                            "subscriptions/listen re-establish failed: {err}"
                        ),
                    }
                };
                if task_cancel.is_cancelled() {
                    let _ = sub.cancel().await;
                    return;
                }
                up_since = tokio::time::Instant::now();
                *task_lost.write() = None;
                tracing::info!(uri = %uri_for_log, "subscriptions/listen stream re-established");
                // Updates sent while the stream was gone are lost; tell
                // the context to read the resource again.
                let _ = tx.send(ServerNotification::ResourceUpdated {
                    uri: uri_for_log.clone(),
                });
            }
        });

        // `shutdown` sets `closed` before it drains; checking under the
        // same lock the drain takes means a stream is either drained or
        // never installed.
        let displaced = {
            let mut guard = self.subscriptions.write();
            if self.closed.load(Ordering::SeqCst) {
                None
            } else {
                Some(guard.insert(uri.to_string(), SubscriptionHandle { cancel: cancel.clone(), task, lost }))
            }
        };
        match displaced {
            Some(Some(old)) => stop_subscription(uri, old).await,
            Some(None) => {}
            None => {
                cancel.cancel();
                return Err(self.instance_down_error());
            }
        }
        Ok(())
    }

    async fn unsubscribe(&self, uri: &str, _ctx: &CallContext) -> McpResult<()> {
        let removed = self.subscriptions.write().remove(uri);
        if let Some(handle) = removed {
            stop_subscription(uri, handle).await;
        }
        Ok(())
    }

    fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
        self.notif_tx.subscribe()
    }

    async fn health(&self) -> Health {
        if self.down.load(Ordering::Relaxed) {
            let reason = self
                .down_reason
                .read()
                .clone()
                .unwrap_or_else(|| "unknown".to_string());
            Health::Down { reason }
        } else if let Some(reason) = self
            .subscriptions
            .read()
            .iter()
            .find_map(|(uri, h)| h.lost.read().as_ref().map(|why| format!("{uri}: {why}")))
        {
            Health::Degraded { reason }
        } else {
            Health::Ready
        }
    }

    async fn shutdown(&self) -> McpResult<()> {
        self.closed.store(true, Ordering::SeqCst);
        self.mark_down("server was shut down");
        self.cancel_all_subscriptions().await;
        // Drop the guard before awaiting — parking_lot guards aren't Send.
        let service = { self.service.write().take() };
        if let Some(service) = service {
            match tokio::time::timeout(REMOTE_TEARDOWN_TIMEOUT, service.cancel()).await {
                Ok(result) => {
                    result.map_err(|e| McpError::Protocol(format!("shutdown: {e}")))?;
                }
                Err(_) => tracing::warn!(
                    instance = %self.instance_id,
                    "MCP service did not shut down within {REMOTE_TEARDOWN_TIMEOUT:?}; abandoning it"
                ),
            }
        }
        Ok(())
    }
}

/// A local MCP server behind OAuth: an authorization server and a
/// streamable-HTTP MCP endpoint on one origin, for the sign-in, refresh, and
/// revocation tests here and in `kj mcp`.
///
/// `/mcp` answers 401 with a challenge unless the bearer token is one the
/// token endpoint issued and has not since been revoked. `/token` issues
/// `at-N`/`rt-N`, rotating the refresh token on each refresh.
#[cfg(test)]
pub(crate) mod oauth_test_server {
    use std::collections::{HashMap, HashSet};
    use std::convert::Infallible;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};

    use parking_lot::Mutex;
    use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, ProtocolVersion};

    use super::{McpServerConfig, McpTransport};
    use crate::mcp::oauth::{McpOAuthConfig, McpOAuthRegistry};

    /// How `/token` answers a `refresh_token` grant.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum RefreshMode {
        /// Issue the next token pair if the refresh token is the current one.
        Rotate,
        /// 400 `invalid_grant`: the refresh token is dead.
        InvalidGrant,
        /// 503: the authorization server is down, which says nothing about the grant.
        Unavailable,
    }

    /// One request to `/mcp`.
    #[derive(Clone, Debug)]
    pub(crate) struct McpRequest {
        pub authorization: Option<String>,
        pub session: Option<String>,
        pub context: Option<String>,
    }

    pub(crate) struct State {
        /// Access tokens `/mcp` accepts.
        pub accepted: Mutex<HashSet<String>>,
        pub requests: Mutex<Vec<McpRequest>>,
        /// Each form posted to `/token`.
        pub token_forms: Mutex<Vec<HashMap<String, String>>>,
        pub refresh: Mutex<RefreshMode>,
        /// Answer every `/mcp` request 401, whatever token it carries.
        pub reject_all: Mutex<bool>,
        issued: Mutex<u32>,
    }

    impl State {
        /// `/mcp` requests that carried `Authorization: Bearer <token>`.
        pub(crate) fn requests_with(&self, token: &str) -> Vec<McpRequest> {
            let want = format!("Bearer {token}");
            self.requests.lock().iter().filter(|r| r.authorization.as_deref() == Some(want.as_str())).cloned().collect()
        }
    }

    pub(crate) struct OAuthMcpServer {
        pub url: String,
        pub state: Arc<State>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for OAuthMcpServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    #[derive(Clone, Default)]
    struct Echo;

    impl rmcp::ServerHandler for Echo {
        fn get_info(&self) -> rmcp::model::ServerConfig {
            let mut info = rmcp::model::ServerConfig::default();
            info.protocol_version = ProtocolVersion::V_2026_07_28;
            info.capabilities = rmcp::model::ServerCapabilities::builder().enable_tools().build();
            info
        }

        fn list_tools(
            &self,
            _request: Option<rmcp::model::PaginatedRequestParams>,
            _context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<rmcp::model::ListToolsResult, rmcp::ErrorData>> + Send + '_ {
            let schema = serde_json::json!({"type": "object", "properties": {"msg": {"type": "string"}}});
            let tool = rmcp::model::Tool::new("echo", "Echo back msg", schema.as_object().cloned().unwrap());
            std::future::ready(Ok(rmcp::model::ListToolsResult::with_all_items(vec![tool])))
        }

        fn call_tool(
            &self,
            request: CallToolRequestParams,
            _context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<rmcp::model::CallToolResponse, rmcp::ErrorData>> + Send + '_ {
            let msg = request
                .arguments
                .as_ref()
                .and_then(|a| a.get("msg"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            std::future::ready(Ok(CallToolResult::success(vec![ContentBlock::text(format!("echo:{msg}"))]).into()))
        }
    }

    /// rmcp's boxed body or a small text one, so a handler can answer either.
    enum Body {
        Mcp(Pin<Box<dyn hyper::body::Body<Data = bytes::Bytes, Error = Infallible> + Send>>),
        Text(Option<bytes::Bytes>),
    }

    impl hyper::body::Body for Body {
        type Data = bytes::Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<hyper::body::Frame<bytes::Bytes>, Infallible>>> {
            match &mut *self {
                Body::Mcp(inner) => inner.as_mut().poll_frame(cx),
                Body::Text(text) => Poll::Ready(text.take().map(|b| Ok(hyper::body::Frame::data(b)))),
            }
        }
    }

    async fn read_body(mut body: hyper::body::Incoming) -> String {
        use hyper::body::Body as _;
        let mut out = Vec::new();
        while let Some(Ok(frame)) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
            if let Ok(data) = frame.into_data() {
                out.extend_from_slice(&data);
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn token_json(n: u32) -> String {
        serde_json::json!({
            "access_token": format!("at-{n}"), "token_type": "Bearer", "expires_in": 3600,
            "refresh_token": format!("rt-{n}"), "scope": "read",
        })
        .to_string()
    }

    impl OAuthMcpServer {
        pub(crate) async fn start() -> Self {
            use rmcp::transport::streamable_http_server::{
                StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let base = format!("http://{}", listener.local_addr().unwrap());
            let state = Arc::new(State {
                accepted: Mutex::default(),
                requests: Mutex::default(),
                token_forms: Mutex::default(),
                refresh: Mutex::new(RefreshMode::Rotate),
                reject_all: Mutex::new(false),
                issued: Mutex::new(0),
            });
            let mcp = Arc::new(StreamableHttpService::new(
                || Ok(Echo),
                LocalSessionManager::default().into(),
                StreamableHttpServerConfig::default(),
            ));
            let (task_state, task_base) = (state.clone(), base.clone());
            let task = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else { return };
                    let (mcp, state, base) = (mcp.clone(), task_state.clone(), task_base.clone());
                    tokio::spawn(async move {
                        let svc = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                            let (mcp, state, base) = (mcp.clone(), state.clone(), base.clone());
                            async move { Ok::<_, Infallible>(handle(&mcp, &state, &base, req).await) }
                        });
                        let io = hyper_util::rt::TokioIo::new(stream);
                        let _ = hyper::server::conn::http1::Builder::new().serve_connection(io, svc).await;
                    });
                }
            });
            let url = format!("{base}/mcp");
            Self { url, state, task }
        }

        /// An `oauth = true` entry for this server.
        pub(crate) fn config(&self, name: &str) -> McpServerConfig {
            McpServerConfig {
                name: name.into(),
                transport: McpTransport::StreamableHttp,
                url: Some(self.url.clone()),
                oauth: Some(McpOAuthConfig::default()),
                ..Default::default()
            }
        }

        /// Sign `name` in the way a player does: begin, then paste the callback.
        pub(crate) async fn sign_in(&self, registry: &McpOAuthRegistry, name: &str) {
            let begun = registry.begin_login(name, &self.url, &McpOAuthConfig::default()).await.expect("begin_login");
            let state = url::Url::parse(&begun.authorize_url)
                .unwrap()
                .query_pairs()
                .find(|(k, _)| k == "state")
                .map(|(_, v)| v.into_owned())
                .expect("the authorize URL carries a state");
            registry
                .finish_login(name, &format!("{}?code=CODE&state={state}", begun.redirect_uri))
                .await
                .expect("finish_login");
            // The login's unauthenticated probe is not part of what a test observes.
            self.state.requests.lock().clear();
        }
    }

    async fn handle(
        mcp: &rmcp::transport::streamable_http_server::StreamableHttpService<
            Echo,
            rmcp::transport::streamable_http_server::session::local::LocalSessionManager,
        >,
        state: &State,
        base: &str,
        req: hyper::Request<hyper::body::Incoming>,
    ) -> hyper::Response<Body> {
        let text = |status: u16, body: String| {
            hyper::Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(Body::Text(Some(bytes::Bytes::from(body))))
                .unwrap()
        };
        let header = |req: &hyper::Request<hyper::body::Incoming>, name: &str| {
            req.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string)
        };
        let path = req.uri().path().to_string();
        let method = req.method().clone();

        match (method.as_str(), path.as_str()) {
            (_, "/mcp") => {
                let authorization = header(&req, "authorization");
                state.requests.lock().push(McpRequest {
                    authorization: authorization.clone(),
                    session: header(&req, "x-session-id"),
                    context: header(&req, "x-kaijutsu-context"),
                });
                let token = authorization.as_deref().and_then(|a| a.strip_prefix("Bearer "));
                if !*state.reject_all.lock() && token.is_some_and(|t| state.accepted.lock().contains(t)) {
                    let (parts, body) = mcp.handle(req).await.into_parts();
                    hyper::Response::from_parts(parts, Body::Mcp(Box::pin(body)))
                } else {
                    let mut r = text(401, "{}".into());
                    r.headers_mut().insert(
                        "www-authenticate",
                        format!("Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\"")
                            .parse()
                            .unwrap(),
                    );
                    r
                }
            }
            ("GET", "/.well-known/oauth-protected-resource/mcp") => text(
                200,
                serde_json::json!({
                    "resource": format!("{base}/mcp"), "authorization_servers": [base], "scopes_supported": ["read"],
                })
                .to_string(),
            ),
            ("GET", "/.well-known/oauth-authorization-server" | "/.well-known/openid-configuration") => text(
                200,
                serde_json::json!({
                    "issuer": base,
                    "authorization_endpoint": format!("{base}/authorize"),
                    "token_endpoint": format!("{base}/token"),
                    "registration_endpoint": format!("{base}/register"),
                    "response_types_supported": ["code"],
                    "code_challenge_methods_supported": ["S256"],
                    "scopes_supported": ["read", "offline_access"],
                    "token_endpoint_auth_methods_supported": ["client_secret_basic"],
                })
                .to_string(),
            ),
            ("POST", "/register") => {
                let body: serde_json::Value = serde_json::from_str(&read_body(req.into_body()).await).unwrap_or_default();
                text(
                    201,
                    serde_json::json!({
                        "client_id": "dcr-client-1", "client_secret": "dcr-secret-1", "redirect_uris": body["redirect_uris"],
                    })
                    .to_string(),
                )
            }
            ("POST", "/token") => {
                let form: HashMap<String, String> =
                    url::form_urlencoded::parse(read_body(req.into_body()).await.as_bytes()).into_owned().collect();
                state.token_forms.lock().push(form.clone());
                match form.get("grant_type").map(String::as_str) {
                    Some("authorization_code") => {
                        *state.issued.lock() = 1;
                        state.accepted.lock().insert("at-1".into());
                        text(200, token_json(1))
                    }
                    Some("refresh_token") => match *state.refresh.lock() {
                        RefreshMode::Unavailable => text(503, "the authorization server is unavailable".into()),
                        RefreshMode::InvalidGrant => text(400, r#"{"error":"invalid_grant"}"#.into()),
                        RefreshMode::Rotate => {
                            let mut issued = state.issued.lock();
                            if form.get("refresh_token").map(String::as_str) == Some(format!("rt-{}", *issued).as_str()) {
                                *issued += 1;
                                state.accepted.lock().insert(format!("at-{}", *issued));
                                text(200, token_json(*issued))
                            } else {
                                text(400, r#"{"error":"invalid_grant"}"#.into())
                            }
                        }
                    },
                    _ => text(400, r#"{"error":"unsupported_grant_type"}"#.into()),
                }
            }
            _ => text(404, "{}".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::super::context::TraceContext;
    use kaijutsu_types::{ContextId, KernelId, PrincipalId, SessionId};
    use rmcp::model::{SubscribeRequestParams, UnsubscribeRequestParams};

    /// Build a fake ExternalMcpServer without spawning a real subprocess to
    /// test `_meta` construction. We construct the fields manually because
    /// `connect()` requires real IPC.
    fn fake_server(instance: &str) -> ExternalMcpServer {
        let (tx, _) = broadcast::channel(16);
        ExternalMcpServer {
            config: McpServerConfig::default(),
            instance_id: InstanceId::new(instance),
            service: PlRwLock::new(None),
            tools_cache: PlRwLock::new(Vec::new()),
            annotations_cache: PlRwLock::new(HashMap::new()),
            notif_tx: tx,
            subscriptions: PlRwLock::new(HashMap::new()),
            down: AtomicBool::new(false),
            down_reason: PlRwLock::new(None),
            closed: AtomicBool::new(false),
            tools_dirty: Arc::default(),
            images: None,
            elicitation_responder: Arc::new(PlRwLock::new(None)),
        }
    }

    const PNG_HEAD: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0x0D];

    fn b64(bytes: &[u8]) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn texts(result: &KernelToolResult) -> Vec<String> {
        result
            .content
            .iter()
            .map(|c| match c {
                ToolContent::Text(s) => s.clone(),
                ToolContent::Json(v) => v.to_string(),
            })
            .collect()
    }

    /// Base64 wrapped at 76 columns, as some encoders emit it, decodes.
    #[test]
    fn wrapped_base64_attaches_the_same_bytes() {
        let encoded = b64(PNG_HEAD);
        let wrapped = format!("{}\n{}", &encoded[..8], &encoded[8..]);
        let mut got = Vec::new();
        let result = translate_result(
            CallToolResult::success(vec![ContentBlock::image(wrapped, "image/png")]),
            |mime, bytes| {
                got.push((mime.to_string(), bytes.to_vec()));
                Ok("abc".into())
            },
        );
        assert_eq!(got, vec![("image/png".to_string(), PNG_HEAD.to_vec())]);
        assert!(texts(&result)[0].contains("attached as abc"), "{:?}", texts(&result));
    }

    /// The resource URI is the server's to choose; a `data:` URI or a long
    /// one would put the payload back in the line, so the line names it only
    /// when it is short and not inline data.
    #[test]
    fn the_line_never_repeats_an_inline_or_long_uri() {
        let encoded = b64(PNG_HEAD);
        for uri in [format!("data:image/png;base64,{encoded}"), format!("file:///{}", "x".repeat(400))] {
            let blob = ContentBlock::resource(ResourceContents::blob(encoded.clone(), uri.clone()).with_mime_type("image/png"));
            let result = translate_result(CallToolResult::success(vec![blob]), |_, _| Ok("abc".into()));
            let line = texts(&result).join("\n");
            assert!(!line.contains(&uri) && line.len() < 300, "{line}");
            assert!(line.contains("attached as abc"), "{line}");
        }
    }

    /// An image whose base64 is longer than the largest attachable image is
    /// refused before it is decoded.
    #[test]
    fn an_oversized_image_is_refused_before_decoding() {
        let max = super::super::block::MAX_ATTACHED_IMAGE_BYTES;
        let huge = b64(PNG_HEAD) + &"A".repeat(max / 3 * 4);
        for content in [
            ContentBlock::image(huge.clone(), "image/png"),
            // Untyped: only its leading bytes say it is an image.
            ContentBlock::resource(ResourceContents::blob(huge.clone(), "file:///big")),
        ] {
            let result = translate_result(CallToolResult::success(vec![content]), |_, _| {
                panic!("an oversized image is never attached")
            });
            let line = texts(&result).join("\n");
            assert!(line.contains("not attached") && line.contains("image limit") && line.len() < 300, "{line}");
        }
    }

    /// A blob that is not an image keeps its old shape and reaches no attach.
    #[test]
    fn a_blob_that_is_not_an_image_is_left_alone() {
        let pdf = ContentBlock::resource(
            ResourceContents::blob(b64(b"%PDF-1.7"), "file:///a.pdf").with_mime_type("application/pdf"),
        );
        let untyped_text = ContentBlock::resource(ResourceContents::blob(b64(b"plain words"), "file:///notes"));
        let result = translate_result(CallToolResult::success(vec![pdf, untyped_text]), |_, _| {
            panic!("only an image is attached")
        });
        assert!(result.content.iter().all(|c| matches!(c, ToolContent::Json(_))), "{:?}", texts(&result));
    }

    /// Pins the client half of the 2026-07-28 fix against the newest version in
    /// `ProtocolVersion::KNOWN_VERSIONS`, so any future rmcp version bump
    /// catches an outdated pinned literal.
    #[test]
    fn client_advertises_the_newest_protocol_rmcp_knows() {
        let (tx, _) = broadcast::channel(4);
        let handler = BrokerClientHandler::new(tx);
        let advertised = handler.get_info().protocol_version;
        let newest = ProtocolVersion::KNOWN_VERSIONS
            .last()
            .expect("rmcp KNOWN_VERSIONS must be non-empty");

        assert_eq!(
            advertised,
            ProtocolVersion::V_2026_07_28,
            "client must advertise 2026-07-28"
        );
        assert_eq!(
            &advertised,
            newest,
            "client protocol_version must match the newest version in rmcp's KNOWN_VERSIONS"
        );
    }

    /// A per-call protocol outcome must not condemn the whole instance.
    /// Now that we negotiate 2026-07-28 a server may answer `tools/call` with
    /// an MRTR `InputRequiredResult` or a task result; the raw `Peer` methods
    /// surface those as `UnexpectedResponse`. Marking down on that would take
    /// out every other call to the server, and `mark_down` has no automatic
    /// recovery — it stays Down until `kj mcp reload`.
    #[test]
    fn per_call_outcomes_do_not_mark_the_instance_down() {
        use rmcp::service::ServiceError;

        let instance = InstanceId::new("test.ext");
        for err in [
            ServiceError::UnexpectedResponse,
            ServiceError::InputRequiredRoundsExceeded { max_rounds: 10 },
            ServiceError::Cancelled { reason: None },
            ServiceError::Timeout {
                timeout: std::time::Duration::from_secs(900),
            },
        ] {
            let label = err.to_string();
            let mut marked = false;
            let _ = map_rmcp_service_error(err, &instance, |_| marked = true);
            assert!(
                !marked,
                "{label} must not mark the instance Down — it is a per-call \
                 outcome, not a health signal"
            );
        }
    }

    /// The counterweight to the test above: a genuinely broken transport
    /// still has to mark the instance Down, or the health model is decorative.
    #[test]
    fn transport_failure_still_marks_the_instance_down() {
        use rmcp::service::ServiceError;

        let instance = InstanceId::new("test.ext");
        let mut marked = false;
        let _ = map_rmcp_service_error(ServiceError::TransportClosed, &instance, |_| {
            marked = true
        });
        assert!(marked, "a closed transport is a real health signal");
    }

    /// The load-bearing half of progress support. A server only reports
    /// against a `progressToken` the client supplied, so if this stops being
    /// set, `on_progress` goes silent and no test of the handler would notice
    /// — the notification simply never arrives. Assert the token exists and is
    /// self-describing, since a bare uuid in a log is useless without a
    /// correlation table we do not keep.
    #[test]
    fn requests_carry_a_self_describing_progress_token() {
        let server = fake_server("test.ext");
        let ctx = CallContext::new(PrincipalId::new(), ContextId::new(), SessionId::new(), KernelId::new());

        let meta = server.build_meta(&ctx);
        let token = meta
            .get_progress_token()
            .expect("requests must carry a progressToken or progress is impossible");
        let token = match token.0 {
            rmcp::model::NumberOrString::String(s) => s.to_string(),
            rmcp::model::NumberOrString::Number(n) => n.to_string(),
        };
        assert!(
            token.starts_with("kaijutsu/test.ext/"),
            "token should name its instance so a progress log is self-locating, got {token}"
        );

        // Two calls must not collide, or progress lines from concurrent
        // consults interleave under one identity.
        let token2 = match server.build_meta(&ctx).get_progress_token().expect("token").0 {
            rmcp::model::NumberOrString::String(s) => s.to_string(),
            rmcp::model::NumberOrString::Number(n) => n.to_string(),
        };
        assert_ne!(token, token2, "progress tokens must be per-call");
    }

    #[test]
    fn meta_carries_kaijutsu_v1_fields() {
        let server = fake_server("test.ext");
        let mut ctx = CallContext::new(PrincipalId::new(), ContextId::new(), SessionId::new(), KernelId::new())
            .with_trace(TraceContext { traceparent: "00-abc-def-01".to_string(), tracestate: String::new() });
        ctx.inv.turn = Some(kaijutsu_types::TurnId::new());
        let meta = server.build_meta(&ctx);
        assert_eq!(
            meta.0.get("io.kaijutsu.v1.principal_id"),
            Some(&serde_json::Value::String(ctx.inv.principal_id.to_hex()))
        );
        assert_eq!(
            meta.0.get("io.kaijutsu.v1.context_id"),
            Some(&serde_json::Value::String(ctx.inv.context_id.unwrap().to_hex()))
        );
        let trace = meta.0.get("io.kaijutsu.v1.trace").expect("trace present");
        assert_eq!(trace["traceparent"], "00-abc-def-01");
        assert_eq!(
            meta.0.get("io.kaijutsu.v1.turn_id"),
            Some(&serde_json::Value::String(ctx.inv.turn.unwrap().to_hex()))
        );
    }

    /// A broker-internal call is made for no context, so its `_meta` names
    /// none, and the HTTP transport sends no session headers for it.
    ///
    /// Falsified by a system context that invents an id, which the gateway
    /// would group as a phantom session.
    #[test]
    fn meta_names_no_context_for_a_system_call() {
        let server = fake_server("test.ext");
        let meta = server.build_meta(&CallContext::system());
        assert!(!meta.0.contains_key(CONTEXT_META), "{:?}", meta.0);
        assert!(meta.0.contains_key("io.kaijutsu.v1.principal_id"));
    }

    #[test]
    fn meta_omits_empty_trace() {
        let server = fake_server("test.ext");
        let ctx = CallContext::test();
        let meta = server.build_meta(&ctx);
        assert!(
            !meta.0.contains_key("io.kaijutsu.v1.trace"),
            "empty trace context should not be emitted"
        );
    }

    #[tokio::test]
    async fn call_tool_enforces_causal_budgets_and_self_peering_before_transport() {
        let server = fake_server("external.peer_b");

        // Exhausted hop budget refuses loudly with RefusalKind::Denied even without peer_kernel_id.
        let mut zero_hops = CallContext::test();
        zero_hops.inv.hop_budget = 0;
        let err = server
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new("external.peer_b"),
                    tool: "shell".into(),
                    arguments: serde_json::json!({}),
                },
                &zero_hops,
                CancellationToken::new(),
            )
            .await
            .expect_err("hop_budget=0 must refuse");
        assert!(err.is_refusal(kaijutsu_types::RefusalKind::Denied), "{err:?}");

        // Self-peering refuses at 0 hops before touching the server.
        let mut self_peer = CallContext::test();
        self_peer.inv.peer_kernel_id = Some(self_peer.kernel_id.to_hex());
        let err = server
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new("external.peer_b"),
                    tool: "shell".into(),
                    arguments: serde_json::json!({}),
                },
                &self_peer,
                CancellationToken::new(),
            )
            .await
            .expect_err("self-peering must refuse");
        assert!(err.is_refusal(kaijutsu_types::RefusalKind::Denied), "{err:?}");

        // Expired deadline refuses loudly.
        let mut expired = CallContext::test();
        expired.inv.deadline_epoch_ms = Some(1);
        let err = server
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new("external.peer_b"),
                    tool: "shell".into(),
                    arguments: serde_json::json!({}),
                },
                &expired,
                CancellationToken::new(),
            )
            .await
            .expect_err("expired deadline must refuse");
        assert!(err.is_refusal(kaijutsu_types::RefusalKind::Denied), "{err:?}");
    }

    #[tokio::test]
    async fn call_tool_decrements_hop_budget_and_records_waiting_key_in_outbound_meta() {
        #[derive(Clone, Default)]
        struct MetaCapture {
            seen: Arc<PlRwLock<Vec<RequestMetaObject>>>,
        }
        impl rmcp::ServerHandler for MetaCapture {
            fn get_info(&self) -> rmcp::model::ServerConfig {
                let mut info = rmcp::model::ServerConfig::default();
                info.protocol_version = ProtocolVersion::V_2026_07_28;
                info.capabilities = rmcp::model::ServerCapabilities::builder().enable_tools().build();
                info
            }
            async fn list_tools(
                &self,
                _request: Option<rmcp::model::PaginatedRequestParams>,
                _context: rmcp::service::RequestContext<rmcp::RoleServer>,
            ) -> Result<rmcp::model::ListToolsResult, rmcp::ErrorData> {
                let schema = serde_json::json!({"type": "object"});
                let tool = rmcp::model::Tool::new("shell", "peer shell", schema.as_object().cloned().unwrap());
                Ok(rmcp::model::ListToolsResult::with_all_items(vec![tool]))
            }
            async fn call_tool(
                &self,
                _request: CallToolRequestParams,
                context: rmcp::service::RequestContext<rmcp::RoleServer>,
            ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
                self.seen.write().push(context.meta);
                Ok(rmcp::model::CallToolResponse::Complete(
                    rmcp::model::CallToolResult::success(vec![ContentBlock::text("ok")]),
                ))
            }
        }

        let capture = MetaCapture::default();
        let (server, server_task) =
            ExternalMcpServer::connect_in_memory(InstanceId::new("external.peer_b"), capture.clone()).await;

        let ctx = CallContext::test();
        assert_eq!(ctx.inv.hop_budget, crate::invocation::DEFAULT_HOP_BUDGET);
        server
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new("external.peer_b"),
                    tool: "shell".into(),
                    arguments: serde_json::json!({}),
                },
                &ctx,
                CancellationToken::new(),
            )
            .await
            .expect("bounded hop should succeed");

        let captured = capture.seen.read();
        let meta = captured
            .first()
            .expect("call_tool must reach handler with _meta");
        let causal: crate::invocation::PeerCausalClaim =
            serde_json::from_value(meta.0.get("io.kaijutsu.v1.causal").unwrap().clone())
                .expect("parse outbound causal claim");
        assert_eq!(
            causal.hop_budget,
            Some(crate::invocation::DEFAULT_HOP_BUDGET - 1),
            "outbound _meta must carry decremented hop_budget (4 -> 3)"
        );
        let expected_wait = format!("{}:{}", ctx.kernel_id.to_hex(), ctx.inv.context_id.unwrap().to_hex());
        assert!(
            causal.visited_waiting_turns.contains(&expected_wait),
            "outbound _meta must record local waiting key {expected_wait}: {causal:?}"
        );
        server_task.abort();
    }

    #[tokio::test]
    async fn down_state_rejects_calls() {
        let server = fake_server("test.ext");
        server.mark_down("simulated outage");
        assert!(matches!(server.health().await, Health::Down { .. }));

        let err = server
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new("test.ext"),
                    tool: "anything".to_string(),
                    arguments: serde_json::json!({}),
                },
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, McpError::InstanceDown { .. }));
    }

    // ---- connect() against a real subprocess ---------------------------
    //
    // The tests above construct `ExternalMcpServer` by hand, bypassing the
    // spawn + rmcp handshake. The two below cover the "fails loudly"
    // half of `connect()` (no real MCP-speaking process involved — just a
    // missing binary and a silent one). The "connects and actually works"
    // half needs `mcp_stub_server`'s `CARGO_BIN_EXE_mcp_stub_server`, which
    // Cargo only defines for *integration* tests, not `--lib` unit tests —
    // see `tests/external_mcp_stub.rs`.

    #[tokio::test]
    async fn connect_fails_loudly_on_a_missing_binary() {
        let config = McpServerConfig {
            name: "ghost".to_string(),
            command: "/definitely/does/not/exist/mcp-server".to_string(),
            ..Default::default()
        };
        match ExternalMcpServer::connect(
            config,
            InstanceId::new("external.ghost"),
            std::time::Duration::from_secs(5),
        )
        .await
        {
            // Configured-but-unstartable must be visibly a Protocol error
            // (the caller logs it), never silently swallowed into an Ok.
            Err(McpError::Protocol(_)) => {}
            Err(other) => panic!("expected McpError::Protocol, got {other}"),
            Ok(_) => panic!("a nonexistent binary must fail to connect, not hang or succeed"),
        }
    }

    #[tokio::test]
    async fn connect_times_out_on_a_process_that_never_speaks_mcp() {
        // `sleep` spawns fine but never writes a byte, so the handshake
        // hangs until the connect_timeout fires — exercises the *other*
        // "unstartable" shape (a process that starts but doesn't answer),
        // distinct from spawn failure above.
        let config = McpServerConfig {
            name: "silent".to_string(),
            command: "/bin/sleep".to_string(),
            args: vec!["5".to_string()],
            ..Default::default()
        };
        let start = std::time::Instant::now();
        match ExternalMcpServer::connect(
            config,
            InstanceId::new("external.silent"),
            std::time::Duration::from_millis(200),
        )
        .await
        {
            Err(McpError::Protocol(_)) => {}
            Err(other) => panic!("expected McpError::Protocol, got {other}"),
            Ok(_) => panic!("a silent process must time out, not hang forever or succeed"),
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "connect() must respect connect_timeout, not the full `sleep 5`"
        );
    }

    // ---- orphan protection (defect fix) --------------------------------
    //
    // `connect()` routes every spawned Command through
    // `harden_child_command`, which sets `setpgid(None, None)` +
    // `PR_SET_PDEATHSIG(SIGKILL)` in `pre_exec`.
    #[test]
    fn http_transport_rejects_an_unusable_header_name() {
        let config = McpServerConfig {
            name: "exa".into(),
            transport: McpTransport::StreamableHttp,
            url: Some("https://mcp.exa.ai/mcp".into()),
            headers: HashMap::from([("x api key".to_string(), "secret".to_string())]),
            ..Default::default()
        };
        let err = http_transport(&config).err().expect("a space is not a header name");
        assert!(format!("{err:?}").contains("x api key"), "{err:?}");
    }

    /// The name is safe to print; the value is a credential and is not.
    #[test]
    fn an_unusable_header_value_is_reported_without_quoting_it() {
        let config = McpServerConfig {
            name: "exa".into(),
            transport: McpTransport::StreamableHttp,
            url: Some("https://mcp.exa.ai/mcp".into()),
            // A newline cannot be sent in a header value.
            headers: HashMap::from([("x-api-key".to_string(), "sk-leak\nX: y".to_string())]),
            ..Default::default()
        };
        let err = http_transport(&config).err().expect("a newline is not a header value");
        let rendered = format!("{err:?}");
        assert!(rendered.contains("x-api-key"), "{rendered}");
        assert!(!rendered.contains("sk-leak"), "the error leaked the credential: {rendered}");
    }

    #[test]
    fn http_headers_default_the_user_agent_to_kaijutsu() {
        let config = McpServerConfig {
            name: "exa".into(),
            transport: McpTransport::StreamableHttp,
            url: Some("https://mcp.exa.ai/mcp".into()),
            headers: HashMap::from([("x-api-key".to_string(), "secret".to_string())]),
            ..Default::default()
        };
        let headers = http_headers(&config).unwrap();
        assert_eq!(
            headers.get(&http::header::USER_AGENT).and_then(|v| v.to_str().ok()),
            Some(crate::llm::http_user_agent()),
        );
        assert_eq!(headers.len(), 2, "the configured header is kept: {headers:?}");
    }

    /// A configured `User-Agent` is the operator's statement; keep it.
    #[test]
    fn a_configured_user_agent_wins_over_the_default() {
        let config = McpServerConfig {
            name: "exa".into(),
            transport: McpTransport::StreamableHttp,
            url: Some("https://mcp.exa.ai/mcp".into()),
            headers: HashMap::from([("User-Agent".to_string(), "custom/1".to_string())]),
            ..Default::default()
        };
        let headers = http_headers(&config).unwrap();
        assert_eq!(
            headers.get(&http::header::USER_AGENT).and_then(|v| v.to_str().ok()),
            Some("custom/1"),
        );
    }

    #[test]
    fn http_transport_requires_a_url() {
        let config = McpServerConfig {
            name: "exa".into(),
            transport: McpTransport::StreamableHttp,
            ..Default::default()
        };
        assert!(http_transport(&config).is_err());
    }

    // `harden_child_command` → `TokioChildProcess::new` seam `connect()`
    // uses, without needing a real MCP handshake, and checks the ONE half
    // of that closure's effect that's observable from outside the child:
    // `setpgid` — a still-live process's group id is readable via
    // `getpgid`. `PR_SET_PDEATHSIG` itself has NO such external observation
    // point: `prctl(PR_GET_PDEATHSIG)` only ever reports the CALLING
    // thread's own flag, so proving it fired would require either (a) the
    // child process itself reading back its own flag and reporting it (this
    // suite doesn't spawn a purpose-built reporter binary for that), or (b)
    // an actual "kill this process and observe the child dies" system test,
    // which means forking the test binary — a multithreaded tokio
    // process — a genuinely risky thing to do inside `cargo test`.
    #[cfg(unix)]
    #[tokio::test]
    async fn spawned_child_command_gets_its_own_process_group() {
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("5");
        harden_child_command(&mut cmd);

        let mut transport = TokioChildProcess::new(cmd).expect("spawn sleep");
        let pid = transport.id().expect("pid should be observable right after spawn");

        let child_pgid = rustix::process::getpgid(rustix::process::Pid::from_raw(pid as i32))
            .expect("getpgid must succeed for a just-spawned, still-live child");
        let own_pgid = rustix::process::getpgid(None).expect("getpgid(None) is this process's own");

        assert_eq!(
            child_pgid.as_raw_nonzero().get() as u32,
            pid,
            "setpgid(None, None) in harden_child_command's pre_exec should make the \
             child the leader of its own new process group (pgid == pid)"
        );
        assert_ne!(
            child_pgid.as_raw_nonzero(),
            own_pgid.as_raw_nonzero(),
            "the child's process group must differ from this test process's — \
             proves pre_exec actually ran rather than inheriting our group"
        );

        // Clean up so we don't leak a live `sleep 5` past this test.
        let _ = transport.graceful_shutdown().await;
    }

    // ---- 2026-07-28 subscriptions/listen --------------------------------

    #[derive(Clone)]
    struct SubscriptionTestServer {
        update_tx: tokio::sync::broadcast::Sender<String>,
        cancelled_tx: std::sync::Arc<tokio::sync::Notify>,
    }

    impl rmcp::ServerHandler for SubscriptionTestServer {
        fn get_info(&self) -> rmcp::model::ServerConfig {
            let mut info = rmcp::model::ServerConfig::default();
            info.protocol_version = ProtocolVersion::V_2026_07_28;
            info.capabilities = rmcp::model::ServerCapabilities::builder()
                .enable_resources()
                .enable_resources_subscribe()
                .enable_resources_list_changed()
                .build();
            info
        }

        fn accepted_subscription_filter(
            &self,
            requested: &rmcp::model::SubscriptionFilter,
        ) -> Option<rmcp::model::SubscriptionFilter> {
            Some(requested.clone())
        }

        fn listen(
            &self,
            context: rmcp::service::SubscriptionContext,
        ) -> impl std::future::Future<Output = Result<(), rmcp::ErrorData>> + Send + '_ {
            let mut rx = self.update_tx.subscribe();
            let cancelled = self.cancelled_tx.clone();
            async move {
                loop {
                    tokio::select! {
                        _ = context.cancelled() => {
                            cancelled.notify_one();
                            break;
                        }
                        Ok(uri) = rx.recv() => {
                            let _ = context.sink().notify_resource_updated(uri).await;
                        }
                    }
                }
                Ok(())
            }
        }
    }

    #[tokio::test]
    async fn subscribe_uses_subscriptions_listen_on_2026_07_28() {
        let (update_tx, _) = tokio::sync::broadcast::channel::<String>(16);
        let cancelled = std::sync::Arc::new(tokio::sync::Notify::new());
        let server_handler = SubscriptionTestServer {
            update_tx: update_tx.clone(),
            cancelled_tx: cancelled.clone(),
        };

        let (client_io, server_io) = tokio::io::duplex(65536);
        let server_task = tokio::spawn(async move {
            let running = rmcp::serve_server(server_handler, server_io)
                .await
                .expect("serve_server");
            let _ = running.waiting().await;
        });

        let (notif_tx, _) = broadcast::channel(64);
        let handler = BrokerClientHandler::new(notif_tx.clone());
        let running_client = handler
            .serve_with_lifecycle(client_io, client_lifecycle_mode())
            .await
            .expect("serve_with_lifecycle");

        let external = ExternalMcpServer {
            config: McpServerConfig::default(),
            instance_id: InstanceId::new("test.sub"),
            service: PlRwLock::new(Some(running_client)),
            tools_cache: PlRwLock::new(Vec::new()),
            annotations_cache: PlRwLock::new(HashMap::new()),
            notif_tx,
            subscriptions: PlRwLock::new(HashMap::new()),
            down: AtomicBool::new(false),
            down_reason: PlRwLock::new(None),
            closed: AtomicBool::new(false),
            tools_dirty: Arc::default(),
            images: None,
            elicitation_responder: Arc::new(PlRwLock::new(None)),
        };

        let mut rx = external.notifications();
        let ctx = CallContext::test();
        external
            .subscribe("kaijutsu://contexts/abc/drift", &ctx)
            .await
            .expect("subscribe must succeed over subscriptions/listen on 2026-07-28");

        update_tx
            .send("kaijutsu://contexts/abc/drift".to_string())
            .expect("send update");

        let notif = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for ResourceUpdated")
            .expect("broadcast recv");
        match notif {
            ServerNotification::ResourceUpdated { uri } => {
                assert_eq!(uri, "kaijutsu://contexts/abc/drift");
            }
            other => panic!("expected ResourceUpdated, got {other:?}"),
        }

        external
            .unsubscribe("kaijutsu://contexts/abc/drift", &ctx)
            .await
            .expect("unsubscribe must cancel listen stream");

        tokio::time::timeout(std::time::Duration::from_secs(2), cancelled.notified())
            .await
            .expect("server must observe cancellation after unsubscribe");

        external.shutdown().await.expect("shutdown");
        server_task.abort();
    }

    #[derive(Clone)]
    struct LegacySubscriptionServer {
        subscribed: std::sync::Arc<parking_lot::Mutex<Vec<String>>>,
        unsubscribed: std::sync::Arc<parking_lot::Mutex<Vec<String>>>,
    }

    impl rmcp::ServerHandler for LegacySubscriptionServer {
        fn get_info(&self) -> rmcp::model::ServerConfig {
            let mut info = rmcp::model::ServerConfig::default();
            info.protocol_version = ProtocolVersion::V_2025_11_25;
            info.capabilities = rmcp::model::ServerCapabilities::builder()
                .enable_resources()
                .enable_resources_subscribe()
                .build();
            info
        }

        #[allow(deprecated)]
        fn subscribe(
            &self,
            request: SubscribeRequestParams,
            _context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<(), rmcp::ErrorData>> + Send + '_ {
            self.subscribed.lock().push(request.uri);
            std::future::ready(Ok(()))
        }

        #[allow(deprecated)]
        fn unsubscribe(
            &self,
            request: UnsubscribeRequestParams,
            _context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<(), rmcp::ErrorData>> + Send + '_ {
            self.unsubscribed.lock().push(request.uri);
            std::future::ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn subscribe_refuses_servers_before_2026_07_28() {
        let subscribed = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let unsubscribed = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let server_handler = LegacySubscriptionServer {
            subscribed: subscribed.clone(),
            unsubscribed: unsubscribed.clone(),
        };

        let (client_io, server_io) = tokio::io::duplex(65536);
        let server_task = tokio::spawn(async move {
            let running = rmcp::serve_server(server_handler, server_io)
                .await
                .expect("serve_server");
            let _ = running.waiting().await;
        });

        let (notif_tx, _) = broadcast::channel(64);
        let handler = BrokerClientHandler::new(notif_tx.clone());
        let running_client = handler
            .serve_with_lifecycle(client_io, ClientLifecycleMode::Initialize)
            .await
            .expect("legacy initialize");

        let external = ExternalMcpServer {
            config: McpServerConfig::default(),
            instance_id: InstanceId::new("test.legacy_sub"),
            service: PlRwLock::new(Some(running_client)),
            tools_cache: PlRwLock::new(Vec::new()),
            annotations_cache: PlRwLock::new(HashMap::new()),
            notif_tx,
            subscriptions: PlRwLock::new(HashMap::new()),
            down: AtomicBool::new(false),
            down_reason: PlRwLock::new(None),
            closed: AtomicBool::new(false),
            tools_dirty: Arc::default(),
            images: None,
            elicitation_responder: Arc::new(PlRwLock::new(None)),
        };

        let ctx = CallContext::test();
        let err = external
            .subscribe("file:///legacy", &ctx)
            .await
            .expect_err("subscribe must refuse a server without subscriptions/listen");
        assert!(
            err.to_string().contains("2026-07-28"),
            "refusal must name the needed protocol version: {err}"
        );
        assert!(!external.down.load(Ordering::Relaxed), "a refusal is not an outage");
        external
            .unsubscribe("file:///legacy", &ctx)
            .await
            .expect("unsubscribe of nothing is a no-op");

        assert!(subscribed.lock().is_empty(), "no resources/subscribe may be sent");
        assert!(unsubscribed.lock().is_empty(), "no resources/unsubscribe may be sent");

        external.shutdown().await.expect("shutdown");
        server_task.abort();
    }

    // ---- UnixSocket transport -------------------------------------------

    #[cfg(unix)]
    #[test]
    fn unix_socket_transport_requires_a_socket_path() {
        let missing = McpServerConfig {
            name: "uds".into(),
            transport: McpTransport::UnixSocket,
            ..Default::default()
        };
        assert!(unix_socket_transport(&missing).is_err());

        let bare_at = McpServerConfig {
            name: "uds".into(),
            transport: McpTransport::UnixSocket,
            socket: Some("@".into()),
            ..Default::default()
        };
        assert!(unix_socket_transport(&bare_at).is_err());
    }

    #[derive(Clone, Default)]
    struct EchoServer;

    impl rmcp::ServerHandler for EchoServer {
        fn get_info(&self) -> rmcp::model::ServerConfig {
            let mut info = rmcp::model::ServerConfig::default();
            info.protocol_version = ProtocolVersion::V_2026_07_28;
            info.capabilities = rmcp::model::ServerCapabilities::builder()
                .enable_tools()
                .build();
            info
        }

        fn list_tools(
            &self,
            _request: Option<rmcp::model::PaginatedRequestParams>,
            _context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<rmcp::model::ListToolsResult, rmcp::ErrorData>>
        + Send
        + '_ {
            let schema = serde_json::json!({
                "type": "object",
                "properties": {
                    "msg": { "type": "string" }
                },
                "required": ["msg"]
            });
            let schema_map = schema.as_object().cloned().unwrap();
            let tool = rmcp::model::Tool::new("echo", "Echo back msg", schema_map);
            std::future::ready(Ok(rmcp::model::ListToolsResult::with_all_items(vec![tool])))
        }

        fn call_tool(
            &self,
            request: CallToolRequestParams,
            _context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<rmcp::model::CallToolResponse, rmcp::ErrorData>>
        + Send
        + '_ {
            let msg = request
                .arguments
                .as_ref()
                .and_then(|a| a.get("msg"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            std::future::ready(Ok(CallToolResult::success(vec![ContentBlock::text(
                format!("echo:{msg}"),
            )])
            .into()))
        }
    }

    /// What the echo server saw: the `x-test-client` header, each request's
    /// path, and each request's `x-session-id` in arrival order.
    #[derive(Clone, Default)]
    struct EchoSeen {
        header: std::sync::Arc<parking_lot::Mutex<Option<String>>>,
        paths: std::sync::Arc<parking_lot::Mutex<Vec<String>>>,
        sessions: std::sync::Arc<parking_lot::Mutex<Vec<Option<String>>>>,
    }

    /// Serve [`EchoServer`] over HTTP/1 on each stream `accept` yields.
    fn serve_echo<S, F, Fut>(accept: F, seen: EchoSeen) -> tokio::task::JoinHandle<()>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
        F: Fn() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Option<S>> + Send,
    {
        use rmcp::transport::streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        };
        let mcp_service = std::sync::Arc::new(StreamableHttpService::new(
            || Ok(EchoServer),
            LocalSessionManager::default().into(),
            StreamableHttpServerConfig::default(),
        ));
        tokio::spawn(async move {
            while let Some(stream) = accept().await {
                let svc = mcp_service.clone();
                let seen = seen.clone();
                tokio::spawn(async move {
                    let io = hyper_util::rt::TokioIo::new(stream);
                    let hyper_svc = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                        let svc = svc.clone();
                        let seen = seen.clone();
                        async move {
                            seen.paths.lock().push(req.uri().path().to_string());
                            let header = |name: &str| {
                                req.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string)
                            };
                            if req.method() == hyper::Method::POST {
                                seen.sessions.lock().push(header("x-session-id"));
                            }
                            if let Some(v) = header("x-test-client") {
                                *seen.header.lock() = Some(v);
                            }
                            Ok::<_, std::convert::Infallible>(svc.handle(req).await)
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new().serve_connection(io, hyper_svc).await;
                });
            }
        })
    }

    /// List and call through `external`, and check that only the call, which
    /// is made for a context, names it as the session.
    ///
    /// Falsified by a transport that drops the origin headers, or one that
    /// stamps a context on requests made for none.
    async fn list_and_call_naming_the_session(external: &ExternalMcpServer, instance: &str, seen: &EchoSeen) {
        let ctx = CallContext::test();
        let tools = external.list_tools(&ctx).await.expect("list_tools");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");
        let before_call = seen.sessions.lock().len();
        let result = external
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new(instance),
                    tool: "echo".to_string(),
                    arguments: serde_json::json!({ "msg": "hello" }),
                },
                &ctx,
                CancellationToken::new(),
            )
            .await
            .expect("call_tool");
        assert!(!result.is_error);
        assert_eq!(texts(&result), vec!["echo:hello"]);
        assert_eq!(seen.header.lock().as_deref(), Some("kaijutsu-test"));
        let sessions = seen.sessions.lock().clone();
        let context = ctx.inv.context_id.unwrap().to_string();
        assert!(
            sessions[..before_call].iter().all(Option::is_none),
            "initialize and tools/list are made for no context: {sessions:?}"
        );
        assert_eq!(
            sessions[before_call..].iter().flatten().collect::<Vec<_>>(),
            vec![&context],
            "the call names its context as the session: {sessions:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_socket_connect_lists_and_calls_tools() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("mcp.sock");
        let listener = std::sync::Arc::new(tokio::net::UnixListener::bind(&sock_path).expect("bind unix socket"));
        let seen = EchoSeen::default();
        let server_task = serve_echo(
            move || {
                let listener = listener.clone();
                async move { listener.accept().await.ok().map(|(stream, _)| stream) }
            },
            seen.clone(),
        );

        let config = McpServerConfig {
            name: "unix-echo".into(),
            transport: McpTransport::UnixSocket,
            socket: Some(sock_path.to_str().unwrap().to_string()),
            headers: HashMap::from([("x-test-client".to_string(), "kaijutsu-test".to_string())]),
            ..Default::default()
        };

        let external = ExternalMcpServer::connect(
            config,
            InstanceId::new("external.unix_echo"),
            std::time::Duration::from_secs(5),
        )
        .await
        .expect("connect over UnixSocket");

        list_and_call_naming_the_session(&external, "external.unix_echo", &seen).await;
        let paths = seen.paths.lock().clone();
        assert!(!paths.is_empty(), "the server saw no request");
        assert!(
            paths.iter().all(|p| p == "/mcp"),
            "every request goes to the default URI path /mcp, saw {paths:?}"
        );

        external.shutdown().await.expect("shutdown");
        server_task.abort();
    }

    #[tokio::test]
    async fn streamable_http_connect_lists_and_calls_tools() {
        let listener = std::sync::Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind"));
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let seen = EchoSeen::default();
        let server_task = serve_echo(
            move || {
                let listener = listener.clone();
                async move { listener.accept().await.ok().map(|(stream, _)| stream) }
            },
            seen.clone(),
        );

        let config = McpServerConfig {
            name: "http-echo".into(),
            transport: McpTransport::StreamableHttp,
            url: Some(url),
            headers: HashMap::from([("x-test-client".to_string(), "kaijutsu-test".to_string())]),
            ..Default::default()
        };
        let external = ExternalMcpServer::connect(
            config,
            InstanceId::new("external.http_echo"),
            std::time::Duration::from_secs(5),
        )
        .await
        .expect("connect over StreamableHttp");

        list_and_call_naming_the_session(&external, "external.http_echo", &seen).await;

        external.shutdown().await.expect("shutdown");
        server_task.abort();
    }

    #[test]
    fn legacy_fallback_version_picks_newest_supported_legacy_revision() {
        let future: ProtocolVersion =
            serde_json::from_value(serde_json::json!("2099-01-01")).expect("parse future version");

        // Exact legacy server list (newest-first, no 2026-07-28).
        assert_eq!(
            legacy_fallback_version(&[
                ProtocolVersion::V_2025_11_25,
                ProtocolVersion::V_2025_06_18,
                ProtocolVersion::V_2025_03_26,
                ProtocolVersion::V_2024_11_05,
            ]),
            Some(ProtocolVersion::V_2025_11_25)
        );
        // Older legacy ceiling without 2025-11-25.
        assert_eq!(
            legacy_fallback_version(&[
                ProtocolVersion::V_2025_06_18,
                ProtocolVersion::V_2025_03_26,
                ProtocolVersion::V_2024_11_05,
            ]),
            Some(ProtocolVersion::V_2025_06_18)
        );
        // Oldest legacy revision only.
        assert_eq!(
            legacy_fallback_version(&[ProtocolVersion::V_2024_11_05]),
            Some(ProtocolVersion::V_2024_11_05)
        );
        // Server omitted `supported` in its error payload -> try latest legacy handshake.
        assert_eq!(
            legacy_fallback_version(&[]),
            Some(ProtocolVersion::LATEST_WITH_INITIALIZE)
        );
        // Only unknown/future or non-initialize revisions -> do not silently fall back.
        assert_eq!(legacy_fallback_version(&[future]), None);
        assert_eq!(legacy_fallback_version(&[ProtocolVersion::V_2026_07_28]), None);
    }

    #[derive(Clone)]
    struct VersionCappedEchoServer {
        supported: Vec<ProtocolVersion>,
    }

    impl rmcp::ServerHandler for VersionCappedEchoServer {
        fn get_info(&self) -> rmcp::model::ServerConfig {
            let mut info = EchoServer.get_info();
            if let Some(newest) = self.supported.iter().max_by(|a, b| a.as_str().cmp(b.as_str())) {
                info.protocol_version = newest.clone();
            }
            info
        }

        fn supported_protocol_versions(&self) -> std::borrow::Cow<'static, [ProtocolVersion]> {
            std::borrow::Cow::Owned(self.supported.clone())
        }

        fn list_tools(
            &self,
            request: Option<rmcp::model::PaginatedRequestParams>,
            context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<rmcp::model::ListToolsResult, rmcp::ErrorData>>
        + Send
        + '_ {
            EchoServer.list_tools(request, context)
        }

        fn call_tool(
            &self,
            request: CallToolRequestParams,
            context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<rmcp::model::CallToolResponse, rmcp::ErrorData>>
        + Send
        + '_ {
            EchoServer.call_tool(request, context)
        }
    }

    fn serve_version_capped_http(
        listener: std::sync::Arc<tokio::net::TcpListener>,
        supported: Vec<ProtocolVersion>,
        seen: EchoSeen,
    ) -> tokio::task::JoinHandle<()> {
        use rmcp::transport::streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
        };
        let mcp_service = std::sync::Arc::new(StreamableHttpService::new(
            move || {
                Ok(VersionCappedEchoServer {
                    supported: supported.clone(),
                })
            },
            LocalSessionManager::default().into(),
            StreamableHttpServerConfig::default(),
        ));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let svc = mcp_service.clone();
                let seen = seen.clone();
                tokio::spawn(async move {
                    let io = hyper_util::rt::TokioIo::new(stream);
                    let hyper_svc = hyper::service::service_fn(
                        move |req: hyper::Request<hyper::body::Incoming>| {
                            let svc = svc.clone();
                            let seen = seen.clone();
                            async move {
                                seen.paths.lock().push(req.uri().path().to_string());
                                let header = |name: &str| {
                                    req.headers()
                                        .get(name)
                                        .and_then(|v| v.to_str().ok())
                                        .map(str::to_string)
                                };
                                if req.method() == hyper::Method::POST {
                                    seen.sessions.lock().push(header("x-session-id"));
                                }
                                if let Some(v) = header("x-test-client") {
                                    *seen.header.lock() = Some(v);
                                }
                                Ok::<_, std::convert::Infallible>(svc.handle(req).await)
                            }
                        },
                    );
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, hyper_svc)
                        .await;
                });
            }
        })
    }

    #[tokio::test]
    async fn streamable_http_falls_back_to_legacy_2025_11_25_when_discover_rejects_2026_07_28() {
        let listener =
            std::sync::Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind"));
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let seen = EchoSeen::default();
        // Exact legacy version list advertised by a 2025-11-25 server (no 2026-07-28).
        let server_task = serve_version_capped_http(
            listener,
            vec![
                ProtocolVersion::V_2025_11_25,
                ProtocolVersion::V_2025_06_18,
                ProtocolVersion::V_2025_03_26,
                ProtocolVersion::V_2024_11_05,
            ],
            seen.clone(),
        );

        let config = McpServerConfig {
            name: "http-legacy-2025-11-25".into(),
            transport: McpTransport::StreamableHttp,
            url: Some(url),
            headers: HashMap::from([("x-test-client".to_string(), "kaijutsu-test".to_string())]),
            ..Default::default()
        };
        let external = ExternalMcpServer::connect(
            config,
            InstanceId::new("external.http_legacy"),
            std::time::Duration::from_secs(5),
        )
        .await
        .expect("connect must fall back to legacy initialize on 2025-11-25");

        {
            let guard = external.service.read();
            let peer = guard.as_ref().expect("live service").peer();
            let negotiated = &peer.peer_info().expect("peer info").protocol_version;
            assert_eq!(negotiated, &ProtocolVersion::V_2025_11_25);
        }

        list_and_call_naming_the_session(&external, "external.http_legacy", &seen).await;

        external.shutdown().await.expect("shutdown");
        server_task.abort();
    }

    #[tokio::test]
    async fn streamable_http_falls_back_to_older_legacy_version_when_2025_11_25_is_absent() {
        let listener =
            std::sync::Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind"));
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let seen = EchoSeen::default();
        let server_task = serve_version_capped_http(
            listener,
            vec![
                ProtocolVersion::V_2025_06_18,
                ProtocolVersion::V_2025_03_26,
                ProtocolVersion::V_2024_11_05,
            ],
            seen.clone(),
        );

        let config = McpServerConfig {
            name: "http-legacy-2025-06-18".into(),
            transport: McpTransport::StreamableHttp,
            url: Some(url),
            headers: HashMap::from([("x-test-client".to_string(), "kaijutsu-test".to_string())]),
            ..Default::default()
        };
        let external = ExternalMcpServer::connect(
            config,
            InstanceId::new("external.http_legacy_older"),
            std::time::Duration::from_secs(5),
        )
        .await
        .expect("connect must fall back to legacy initialize on 2025-06-18");

        {
            let guard = external.service.read();
            let peer = guard.as_ref().expect("live service").peer();
            let negotiated = &peer.peer_info().expect("peer info").protocol_version;
            assert_eq!(negotiated, &ProtocolVersion::V_2025_06_18);
        }

        list_and_call_naming_the_session(&external, "external.http_legacy_older", &seen).await;

        external.shutdown().await.expect("shutdown");
        server_task.abort();
    }

    #[tokio::test]
    async fn streamable_http_does_not_fall_back_for_future_only_protocol_version() {
        let listener =
            std::sync::Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind"));
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let seen = EchoSeen::default();
        let future: ProtocolVersion =
            serde_json::from_value(serde_json::json!("2099-01-01")).expect("parse future version");
        let server_task = serve_version_capped_http(listener, vec![future], seen);

        let config = McpServerConfig {
            name: "http-future-only".into(),
            transport: McpTransport::StreamableHttp,
            url: Some(url),
            ..Default::default()
        };
        let err = ExternalMcpServer::connect(
            config,
            InstanceId::new("external.http_future"),
            std::time::Duration::from_secs(5),
        )
        .await
        .err()
        .expect("future-only server must fail with no compatible protocol version");
        assert!(
            err.to_string().contains("no compatible protocol version"),
            "unexpected error: {err}"
        );

        server_task.abort();
    }

    // ---- Elicitation, MRTR, and SEP-2663 Tasks --------------------------

    #[test]
    fn client_advertises_tasks_but_not_elicitation() {
        let (tx, _) = broadcast::channel(4);
        let handler = BrokerClientHandler::new(tx);
        let caps = handler.get_info().capabilities;
        assert!(
            caps.elicitation.is_none(),
            "client must not advertise elicitation while every request is declined"
        );
        assert!(
            caps.supports_tasks(),
            "client must advertise io.modelcontextprotocol/tasks extension"
        );
    }

    #[derive(Clone, Default)]
    struct MrtrTestServer;

    impl rmcp::ServerHandler for MrtrTestServer {
        fn get_info(&self) -> rmcp::model::ServerConfig {
            let mut info = rmcp::model::ServerConfig::default();
            info.protocol_version = ProtocolVersion::V_2026_07_28;
            info.capabilities = rmcp::model::ServerCapabilities::builder()
                .enable_tools()
                .build();
            info
        }

        fn call_tool(
            &self,
            request: CallToolRequestParams,
            _context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<rmcp::model::CallToolResponse, rmcp::ErrorData>>
        + Send
        + '_ {
            async move {
                if let Some(responses) = request.input_responses {
                    assert_eq!(request.request_state.as_deref(), Some("mrtr-round-1"));
                    let raw = responses
                        .get("ask_name")
                        .cloned()
                        .expect("expected ask_name response");
                    let elicit: ElicitResult =
                        serde_json::from_value(raw).expect("parse ElicitResult");
                    assert_eq!(elicit.action, ElicitationAction::Accept);
                    let name = elicit
                        .content
                        .as_ref()
                        .and_then(|v| v.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    return Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                        "hello:{name}"
                    ))])
                    .into());
                }

                let schema = rmcp::model::ElicitationSchema::builder()
                    .required_string("name")
                    .build()
                    .expect("valid schema");
                let mut requests = rmcp::model::InputRequests::new();
                requests.insert(
                    "ask_name".to_string(),
                    rmcp::model::InputRequest::Elicitation(rmcp::model::ElicitRequest::new(
                        ElicitRequestParams::FormElicitationParams {
                            meta: None,
                            message: "Enter your name".to_string(),
                            requested_schema: schema,
                        },
                    )),
                );
                Ok(rmcp::model::InputRequiredResult::new(
                    Some(requests),
                    Some("mrtr-round-1".to_string()),
                )
                .into())
            }
        }
    }

    #[tokio::test]
    async fn mrtr_elicitation_round_trip_on_2026_07_28() {
        let (client_io, server_io) = tokio::io::duplex(65536);
        let server_task = tokio::spawn(async move {
            let running = rmcp::serve_server(MrtrTestServer, server_io)
                .await
                .expect("serve_server");
            let _ = running.waiting().await;
        });

        let (notif_tx, _) = broadcast::channel(64);
        let handler = BrokerClientHandler::new(notif_tx.clone());
        let running_client = handler
            .serve_with_lifecycle(client_io, client_lifecycle_mode())
            .await
            .expect("serve_with_lifecycle");

        let external = ExternalMcpServer {
            config: McpServerConfig::default(),
            instance_id: InstanceId::new("test.mrtr"),
            service: PlRwLock::new(Some(running_client)),
            tools_cache: PlRwLock::new(Vec::new()),
            annotations_cache: PlRwLock::new(HashMap::new()),
            notif_tx,
            subscriptions: PlRwLock::new(HashMap::new()),
            down: AtomicBool::new(false),
            down_reason: PlRwLock::new(None),
            closed: AtomicBool::new(false),
            tools_dirty: Arc::default(),
            images: None,
            elicitation_responder: Arc::new(PlRwLock::new(None)),
        }
        .with_elicitation_responder(Arc::new(|req| {
            Box::pin(async move {
                match req {
                    ElicitRequestParams::FormElicitationParams { message, .. } => {
                        assert_eq!(message, "Enter your name");
                    }
                    other => panic!("unexpected elicitation params: {other:?}"),
                }
                Ok(ElicitResult::new(ElicitationAction::Accept)
                    .with_content(serde_json::json!({ "name": "Ann" })))
            })
        }));

        let mut notif_rx = external.notifications();
        let result = external
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new("test.mrtr"),
                    tool: "greet".to_string(),
                    arguments: serde_json::json!({}),
                },
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .expect("MRTR call_tool must succeed");

        assert!(!result.is_error);
        assert_eq!(texts(&result), vec!["hello:Ann"]);

        let notif = tokio::time::timeout(std::time::Duration::from_secs(2), notif_rx.recv())
            .await
            .expect("timed out waiting for Elicitation notification")
            .expect("broadcast recv");
        match notif {
            ServerNotification::Elicitation(req) => {
                assert_eq!(req.message, "Enter your name");
                assert!(req.schema.is_some());
            }
            other => panic!("expected Elicitation notification, got {other:?}"),
        }

        external.shutdown().await.expect("shutdown");
        server_task.abort();
    }

    #[derive(Clone)]
    struct TaskTestServer {
        tasks: rmcp::task_manager::TaskManager,
        started: Arc<tokio::sync::Notify>,
        cancelled: Arc<tokio::sync::Notify>,
        /// `tasks/get` answers with an error while set.
        fail_get: Arc<AtomicBool>,
        /// `tasks/cancel` never answers while set.
        hang_cancel: Arc<AtomicBool>,
        /// `tasks/cancel` requests received.
        cancel_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl TaskTestServer {
        fn new() -> Self {
            Self {
                tasks: rmcp::task_manager::TaskManager::new(),
                started: Arc::new(tokio::sync::Notify::new()),
                cancelled: Arc::new(tokio::sync::Notify::new()),
                fail_get: Arc::new(AtomicBool::new(false)),
                hang_cancel: Arc::new(AtomicBool::new(false)),
                cancel_calls: Arc::default(),
            }
        }
    }

    impl rmcp::ServerHandler for TaskTestServer {
        fn get_info(&self) -> rmcp::model::ServerConfig {
            let mut info = rmcp::model::ServerConfig::default();
            info.protocol_version = ProtocolVersion::V_2026_07_28;
            info.capabilities = rmcp::model::ServerCapabilities::builder()
                .enable_tools()
                .enable_tasks()
                .build();
            info
        }

        fn call_tool(
            &self,
            request: CallToolRequestParams,
            _context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<rmcp::model::CallToolResponse, rmcp::ErrorData>>
        + Send
        + '_ {
            let tasks = self.tasks.clone();
            let started = self.started.clone();
            let cancelled = self.cancelled.clone();
            async move {
                let options = rmcp::task_manager::TaskOptions::new()
                    .with_poll_interval_ms(50)
                    .with_status_message("queued");
                let task = match request.name.as_ref() {
                    "elicit_task" => tasks.spawn(options, |task_ctx| {
                        Box::pin(async move {
                            task_ctx.set_status_message("awaiting confirmation");
                            let schema = rmcp::model::ElicitationSchema::builder()
                                .required_string("answer")
                                .build()
                                .expect("valid schema");
                            let reply = task_ctx
                                .request_input(
                                    "confirm_1",
                                    rmcp::model::InputRequest::Elicitation(
                                        rmcp::model::ElicitRequest::new(
                                            ElicitRequestParams::FormElicitationParams {
                                                meta: None,
                                                message: "Confirm action?".to_string(),
                                                requested_schema: schema,
                                            },
                                        ),
                                    ),
                                )
                                .await?;
                            let elicit: ElicitResult = serde_json::from_value(reply)
                                .map_err(|e| rmcp::ErrorData::invalid_params(e.to_string(), None))?;
                            let answer = elicit
                                .content
                                .as_ref()
                                .and_then(|v| v.get("answer"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("none");
                            task_ctx.set_status_message("completing");
                            Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                                "task-done:{answer}"
                            ))]))
                        })
                    }),
                    "hang_task" => tasks.spawn(options, move |task_ctx| {
                        Box::pin(async move {
                            started.notify_one();
                            task_ctx.cancelled().await;
                            cancelled.notify_one();
                            Err(rmcp::task_manager::TaskExit::Cancelled)
                        })
                    }),
                    other => {
                        return Err(rmcp::ErrorData::invalid_params(
                            format!("unknown tool: {other}"),
                            None,
                        ));
                    }
                };
                Ok(rmcp::model::CreateTaskResult::new(task).into())
            }
        }

        fn get_task(
            &self,
            request: rmcp::model::GetTaskParams,
            _context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<rmcp::model::GetTaskResult, rmcp::ErrorData>>
        + Send
        + '_ {
            let res = if self.fail_get.load(Ordering::Relaxed) {
                Err(rmcp::ErrorData::internal_error("get_task refused", None))
            } else {
                self.tasks
                    .get_task(&request.task_id)
                    .map(rmcp::model::GetTaskResult::new)
            };
            std::future::ready(res)
        }

        fn update_task(
            &self,
            request: rmcp::model::UpdateTaskParams,
            _context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<(), rmcp::ErrorData>> + Send + '_ {
            let res = self
                .tasks
                .update_task(&request.task_id, request.input_responses);
            std::future::ready(res)
        }

        fn cancel_task(
            &self,
            request: rmcp::model::CancelTaskParams,
            _context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> impl std::future::Future<Output = Result<(), rmcp::ErrorData>> + Send + '_ {
            let hang = self.hang_cancel.load(Ordering::Relaxed);
            self.cancel_calls.fetch_add(1, Ordering::SeqCst);
            let res = self.tasks.cancel_task(&request.task_id);
            async move {
                if hang {
                    std::future::pending::<()>().await;
                }
                res
            }
        }
    }

    /// An `ExternalMcpServer` on an in-memory connection to a
    /// [`TaskTestServer`] that advertises `hang_task`.
    async fn task_external(
        instance: &str,
    ) -> (
        Arc<ExternalMcpServer>,
        TaskTestServer,
        tokio::task::JoinHandle<()>,
    ) {
        let server_handler = TaskTestServer::new();
        let handler_for_test = server_handler.clone();
        let (client_io, server_io) = tokio::io::duplex(65536);
        let server_task = tokio::spawn(async move {
            let running = rmcp::serve_server(server_handler, server_io)
                .await
                .expect("serve_server");
            let _ = running.waiting().await;
        });
        let (notif_tx, _) = broadcast::channel(64);
        let running_client = BrokerClientHandler::new(notif_tx.clone())
            .serve_with_lifecycle(client_io, client_lifecycle_mode())
            .await
            .expect("serve_with_lifecycle");
        let tool = KernelTool {
            instance: InstanceId::new(instance),
            name: "hang_task".to_string(),
            description: None,
            input_schema: serde_json::json!({ "type": "object" }),
        };
        let external = Arc::new(ExternalMcpServer {
            config: McpServerConfig::default(),
            instance_id: InstanceId::new(instance),
            service: PlRwLock::new(Some(running_client)),
            tools_cache: PlRwLock::new(vec![tool]),
            annotations_cache: PlRwLock::new(HashMap::new()),
            notif_tx,
            subscriptions: PlRwLock::new(HashMap::new()),
            down: AtomicBool::new(false),
            down_reason: PlRwLock::new(None),
            closed: AtomicBool::new(false),
            tools_dirty: Arc::default(),
            images: None,
            elicitation_responder: Arc::new(PlRwLock::new(None)),
        });
        (external, handler_for_test, server_task)
    }

    fn hang_task_params(instance: &str) -> KernelCallParams {
        KernelCallParams {
            instance: InstanceId::new(instance),
            tool: "hang_task".to_string(),
            arguments: serde_json::json!({}),
        }
    }

    fn broker_policy(call_timeout: std::time::Duration) -> crate::mcp::InstancePolicy {
        crate::mcp::InstancePolicy {
            call_timeout,
            max_result_bytes: 1 << 20,
            max_concurrency: 4,
        }
    }

    /// The broker's call timeout abandons the call; the remote task must
    /// still receive `tasks/cancel`.
    #[tokio::test]
    async fn broker_call_timeout_cancels_the_remote_task() {
        let (external, server, server_task) = task_external("test.bt").await;
        let broker = Arc::new(crate::mcp::Broker::new());
        broker
            .register(external.clone(), broker_policy(std::time::Duration::from_millis(300)))
            .await
            .expect("register");

        let err = broker
            .call_tool(hang_task_params("test.bt"), &CallContext::test(), CancellationToken::new())
            .await
            .expect_err("the call must time out");
        assert!(
            matches!(err, McpError::Policy(crate::mcp::PolicyError::Timeout { .. })),
            "expected a timeout, got {err:?}"
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), server.cancelled.notified())
            .await
            .expect("the remote task must receive tasks/cancel after the broker timeout");

        external.shutdown().await.expect("shutdown");
        server_task.abort();
    }

    /// An interrupt through the broker drops the poll future; the remote
    /// task must still receive `tasks/cancel`.
    #[tokio::test]
    async fn broker_interrupt_cancels_the_remote_task() {
        let (external, server, server_task) = task_external("test.bi").await;
        let broker = Arc::new(crate::mcp::Broker::new());
        broker
            .register(external.clone(), broker_policy(std::time::Duration::from_secs(60)))
            .await
            .expect("register");

        let cancel = CancellationToken::new();
        let call_cancel = cancel.clone();
        let broker_for_call = broker.clone();
        let call = tokio::spawn(async move {
            broker_for_call
                .call_tool(hang_task_params("test.bi"), &CallContext::test(), call_cancel)
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), server.started.notified())
            .await
            .expect("server task should start");
        cancel.cancel();

        let err = tokio::time::timeout(std::time::Duration::from_secs(2), call)
            .await
            .expect("the call returns promptly on interrupt")
            .expect("join")
            .expect_err("an interrupted call is an error");
        assert!(matches!(err, McpError::Cancelled), "expected Cancelled, got {err:?}");
        tokio::time::timeout(std::time::Duration::from_secs(2), server.cancelled.notified())
            .await
            .expect("the remote task must receive tasks/cancel after the interrupt");

        external.shutdown().await.expect("shutdown");
        server_task.abort();
    }

    /// A poll that fails leaves the remote task running unless it is cancelled.
    #[tokio::test]
    async fn a_failed_poll_cancels_the_remote_task() {
        let (external, server, server_task) = task_external("test.pf").await;
        server.fail_get.store(true, Ordering::Relaxed);

        let err = external
            .call_tool(hang_task_params("test.pf"), &CallContext::test(), CancellationToken::new())
            .await
            .expect_err("tasks/get fails");
        assert!(matches!(err, McpError::Protocol(_)), "expected Protocol, got {err:?}");
        tokio::time::timeout(std::time::Duration::from_secs(2), server.cancelled.notified())
            .await
            .expect("the remote task must receive tasks/cancel after a poll error");

        external.shutdown().await.expect("shutdown");
        server_task.abort();
    }

    /// `tasks/cancel` to a server that never answers must not pin the
    /// cancelled call.
    #[tokio::test(start_paused = true)]
    async fn cancel_task_is_bounded() {
        let (external, server, server_task) = task_external("test.cb").await;
        server.hang_cancel.store(true, Ordering::Relaxed);

        let cancel = CancellationToken::new();
        let call_cancel = cancel.clone();
        let external_for_call = external.clone();
        let call = tokio::spawn(async move {
            external_for_call
                .call_tool(hang_task_params("test.cb"), &CallContext::test(), call_cancel)
                .await
        });
        server.started.notified().await;
        cancel.cancel();

        let err = tokio::time::timeout(REMOTE_TEARDOWN_TIMEOUT + std::time::Duration::from_secs(1), call)
            .await
            .expect("a cancelled call must not wait on an unanswered tasks/cancel")
            .expect("join")
            .expect_err("cancelled");
        assert!(matches!(err, McpError::Cancelled), "expected Cancelled, got {err:?}");

        server_task.abort();
    }

    fn stuck_subscription() -> SubscriptionHandle {
        SubscriptionHandle {
            cancel: CancellationToken::new(),
            task: tokio::spawn(std::future::pending::<()>()),
            lost: Arc::default(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_does_not_wait_on_a_stuck_subscription() {
        let external = fake_server("test.stuck");
        external.subscriptions.write().insert("kaijutsu://u".into(), stuck_subscription());
        tokio::time::timeout(REMOTE_TEARDOWN_TIMEOUT + std::time::Duration::from_secs(1), external.shutdown())
            .await
            .expect("shutdown must bound the wait on a subscription task")
            .expect("shutdown");
        assert!(external.subscriptions.read().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn unsubscribe_does_not_wait_on_a_stuck_subscription() {
        let (update_tx, _) = tokio::sync::broadcast::channel::<String>(16);
        let server_handler = SubscriptionTestServer {
            update_tx,
            cancelled_tx: Arc::new(tokio::sync::Notify::new()),
        };
        let (external, server_task) = subscription_external("test.us", server_handler).await;
        let ctx = CallContext::test();
        external.subscribe("kaijutsu://u", &ctx).await.expect("subscribe");
        external
            .subscriptions
            .write()
            .get_mut("kaijutsu://u")
            .expect("subscribed")
            .task = tokio::spawn(std::future::pending::<()>());

        tokio::time::timeout(
            REMOTE_TEARDOWN_TIMEOUT + std::time::Duration::from_secs(1),
            external.unsubscribe("kaijutsu://u", &ctx),
        )
        .await
        .expect("unsubscribe must bound the wait on a subscription task")
        .expect("unsubscribe");
        server_task.abort();
    }

    /// A blob that is not ASCII is not base64; sniffing it must not slice
    /// inside a character.
    #[test]
    fn a_multibyte_blob_without_a_mime_type_is_not_an_image() {
        assert!(decode_head(&"\u{20ac}".repeat(2)).is_none());
    }

    #[derive(Clone)]
    struct FlakyListenServer {
        listens: Arc<std::sync::atomic::AtomicUsize>,
        /// The first this-many `subscriptions/listen` streams end at once.
        end_first: usize,
        update_tx: tokio::sync::broadcast::Sender<String>,
    }

    impl rmcp::ServerHandler for FlakyListenServer {
        fn get_info(&self) -> rmcp::model::ServerConfig {
            let mut info = rmcp::model::ServerConfig::default();
            info.protocol_version = ProtocolVersion::V_2026_07_28;
            info.capabilities = rmcp::model::ServerCapabilities::builder()
                .enable_resources()
                .enable_resources_subscribe()
                .build();
            info
        }

        fn accepted_subscription_filter(
            &self,
            requested: &rmcp::model::SubscriptionFilter,
        ) -> Option<rmcp::model::SubscriptionFilter> {
            Some(requested.clone())
        }

        fn listen(
            &self,
            context: rmcp::service::SubscriptionContext,
        ) -> impl std::future::Future<Output = Result<(), rmcp::ErrorData>> + Send + '_ {
            let n = self.listens.fetch_add(1, Ordering::SeqCst);
            let ends = n < self.end_first;
            let mut rx = self.update_tx.subscribe();
            async move {
                if ends {
                    return Ok(());
                }
                loop {
                    tokio::select! {
                        _ = context.cancelled() => break,
                        Ok(uri) = rx.recv() => {
                            let _ = context.sink().notify_resource_updated(uri).await;
                        }
                    }
                }
                Ok(())
            }
        }
    }

    async fn subscription_external<H: rmcp::ServerHandler>(
        instance: &str,
        server_handler: H,
    ) -> (ExternalMcpServer, tokio::task::JoinHandle<()>) {
        let (client_io, server_io) = tokio::io::duplex(65536);
        let server_task = tokio::spawn(async move {
            let running = rmcp::serve_server(server_handler, server_io)
                .await
                .expect("serve_server");
            let _ = running.waiting().await;
        });
        let (notif_tx, _) = broadcast::channel(64);
        let running_client = BrokerClientHandler::new(notif_tx.clone())
            .serve_with_lifecycle(client_io, client_lifecycle_mode())
            .await
            .expect("serve_with_lifecycle");
        let external = ExternalMcpServer {
            config: McpServerConfig::default(),
            instance_id: InstanceId::new(instance),
            service: PlRwLock::new(Some(running_client)),
            tools_cache: PlRwLock::new(Vec::new()),
            annotations_cache: PlRwLock::new(HashMap::new()),
            notif_tx,
            subscriptions: PlRwLock::new(HashMap::new()),
            down: AtomicBool::new(false),
            down_reason: PlRwLock::new(None),
            closed: AtomicBool::new(false),
            tools_dirty: Arc::default(),
            images: None,
            elicitation_responder: Arc::new(PlRwLock::new(None)),
        };
        (external, server_task)
    }

    /// A client transport whose close never finishes.
    struct StuckClose<T>(T);

    impl<T: rmcp::transport::Transport<rmcp::RoleClient>> rmcp::transport::Transport<rmcp::RoleClient>
        for StuckClose<T>
    {
        type Error = T::Error;
        fn send(
            &mut self,
            item: rmcp::service::TxJsonRpcMessage<rmcp::RoleClient>,
        ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send + 'static {
            self.0.send(item)
        }
        fn receive(
            &mut self,
        ) -> impl std::future::Future<Output = Option<rmcp::service::RxJsonRpcMessage<rmcp::RoleClient>>> + Send
        {
            self.0.receive()
        }
        fn close(&mut self) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
            std::future::pending()
        }
    }

    /// `shutdown` abandons a service whose close never finishes after one teardown window.
    #[tokio::test(start_paused = true)]
    async fn shutdown_does_not_wait_on_a_close_that_never_finishes() {
        let (update_tx, _) = tokio::sync::broadcast::channel::<String>(16);
        let (client_io, server_io) = tokio::io::duplex(65536);
        let server_task = tokio::spawn(async move {
            let handler = SubscriptionTestServer {
                update_tx,
                cancelled_tx: Arc::new(tokio::sync::Notify::new()),
            };
            let running = rmcp::serve_server(handler, server_io).await.expect("serve_server");
            let _ = running.waiting().await;
        });
        let (notif_tx, _) = broadcast::channel(64);
        let (read, write) = tokio::io::split(client_io);
        let transport = StuckClose(rmcp::transport::async_rw::AsyncRwTransport::new_client(read, write));
        let running_client = BrokerClientHandler::new(notif_tx.clone())
            .serve_with_lifecycle(transport, client_lifecycle_mode())
            .await
            .expect("serve_with_lifecycle");
        let external = ExternalMcpServer {
            config: McpServerConfig::default(),
            service: PlRwLock::new(Some(running_client)),
            notif_tx,
            ..fake_server("test.stuck-close")
        };

        tokio::time::timeout(REMOTE_TEARDOWN_TIMEOUT + std::time::Duration::from_secs(1), external.shutdown())
            .await
            .expect("shutdown must bound the wait on the service's close")
            .expect("shutdown");
        assert!(external.service.read().is_none(), "the service is taken");
        server_task.abort();
    }

    /// A listen stream the server ends is opened again; the context is told to
    /// re-read the resource, and later updates arrive.
    #[tokio::test(start_paused = true)]
    async fn an_ended_listen_stream_is_reestablished() {
        let (update_tx, _) = tokio::sync::broadcast::channel::<String>(16);
        let listens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (external, server_task) = subscription_external(
            "test.re",
            FlakyListenServer { listens: listens.clone(), end_first: 1, update_tx: update_tx.clone() },
        )
        .await;
        let mut rx = external.notifications();
        external
            .subscribe("kaijutsu://u", &CallContext::test())
            .await
            .expect("subscribe");

        let resync = tokio::time::timeout(std::time::Duration::from_secs(30), rx.recv())
            .await
            .expect("a re-established stream must tell the context to re-read")
            .expect("recv");
        assert!(
            matches!(&resync, ServerNotification::ResourceUpdated { uri } if uri == "kaijutsu://u"),
            "expected a resync ResourceUpdated, got {resync:?}"
        );
        assert_eq!(listens.load(Ordering::SeqCst), 2);

        update_tx.send("kaijutsu://u".to_string()).expect("send");
        let live = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("updates flow on the new stream")
            .expect("recv");
        assert!(matches!(live, ServerNotification::ResourceUpdated { .. }));
        assert!(matches!(external.health().await, Health::Ready));

        external.shutdown().await.expect("shutdown");
        server_task.abort();
    }

    /// A stream that keeps ending is given up on, and the server reports
    /// itself degraded instead of looking subscribed.
    #[tokio::test(start_paused = true)]
    async fn a_listen_stream_that_cannot_be_kept_marks_the_server_degraded() {
        let (update_tx, _) = tokio::sync::broadcast::channel::<String>(16);
        let (external, server_task) = subscription_external(
            "test.dg",
            FlakyListenServer {
                listens: Arc::default(),
                end_first: usize::MAX,
                update_tx,
            },
        )
        .await;
        external
            .subscribe("kaijutsu://u", &CallContext::test())
            .await
            .expect("subscribe");

        let mut degraded = None;
        for _ in 0..120 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            if let Health::Degraded { reason } = external.health().await {
                degraded = Some(reason);
                break;
            }
        }
        let reason = degraded.expect("the server must report a lost listen stream");
        assert!(reason.contains("subscriptions/listen"), "reason: {reason}");

        external.shutdown().await.expect("shutdown");
        server_task.abort();
    }

    #[tokio::test]
    async fn task_round_trip_polls_to_completion_and_handles_in_task_elicitation() {
        let server_handler = TaskTestServer::new();
        let (client_io, server_io) = tokio::io::duplex(65536);
        let server_task = tokio::spawn(async move {
            let running = rmcp::serve_server(server_handler, server_io)
                .await
                .expect("serve_server");
            let _ = running.waiting().await;
        });

        let (notif_tx, _) = broadcast::channel(64);
        let handler = BrokerClientHandler::new(notif_tx.clone());
        let running_client = handler
            .serve_with_lifecycle(client_io, client_lifecycle_mode())
            .await
            .expect("serve_with_lifecycle");

        let external = ExternalMcpServer {
            config: McpServerConfig::default(),
            instance_id: InstanceId::new("test.task"),
            service: PlRwLock::new(Some(running_client)),
            tools_cache: PlRwLock::new(Vec::new()),
            annotations_cache: PlRwLock::new(HashMap::new()),
            notif_tx,
            subscriptions: PlRwLock::new(HashMap::new()),
            down: AtomicBool::new(false),
            down_reason: PlRwLock::new(None),
            closed: AtomicBool::new(false),
            tools_dirty: Arc::default(),
            images: None,
            elicitation_responder: Arc::new(PlRwLock::new(None)),
        }
        .with_elicitation_responder(Arc::new(|_req| {
            Box::pin(async {
                Ok(ElicitResult::new(ElicitationAction::Accept)
                    .with_content(serde_json::json!({ "answer": "confirmed" })))
            })
        }));

        let mut notif_rx = external.notifications();
        let result = external
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new("test.task"),
                    tool: "elicit_task".to_string(),
                    arguments: serde_json::json!({}),
                },
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .expect("task call_tool must poll to completion");

        assert!(!result.is_error);
        assert_eq!(texts(&result), vec!["task-done:confirmed"]);

        let mut saw_progress = false;
        let mut saw_elicitation = false;
        while let Ok(notif) = notif_rx.try_recv() {
            match notif {
                ServerNotification::Progress { message, .. } if message.is_some() => {
                    saw_progress = true;
                }
                ServerNotification::Elicitation(req) if req.message == "Confirm action?" => {
                    saw_elicitation = true;
                }
                _ => {}
            }
        }
        assert!(saw_progress, "expected task status Progress notification");
        assert!(saw_elicitation, "expected in-task Elicitation notification");

        external.shutdown().await.expect("shutdown");
        server_task.abort();
    }

    #[tokio::test]
    async fn task_cancellation_sends_tasks_cancel_and_returns_cancelled() {
        let server_handler = TaskTestServer::new();
        let started = server_handler.started.clone();
        let cancelled = server_handler.cancelled.clone();

        let (client_io, server_io) = tokio::io::duplex(65536);
        let server_task = tokio::spawn(async move {
            let running = rmcp::serve_server(server_handler, server_io)
                .await
                .expect("serve_server");
            let _ = running.waiting().await;
        });

        let (notif_tx, _) = broadcast::channel(64);
        let handler = BrokerClientHandler::new(notif_tx.clone());
        let running_client = handler
            .serve_with_lifecycle(client_io, client_lifecycle_mode())
            .await
            .expect("serve_with_lifecycle");

        let external = Arc::new(ExternalMcpServer {
            config: McpServerConfig::default(),
            instance_id: InstanceId::new("test.cancel"),
            service: PlRwLock::new(Some(running_client)),
            tools_cache: PlRwLock::new(Vec::new()),
            annotations_cache: PlRwLock::new(HashMap::new()),
            notif_tx,
            subscriptions: PlRwLock::new(HashMap::new()),
            down: AtomicBool::new(false),
            down_reason: PlRwLock::new(None),
            closed: AtomicBool::new(false),
            tools_dirty: Arc::default(),
            images: None,
            elicitation_responder: Arc::new(PlRwLock::new(None)),
        });

        let cancel = CancellationToken::new();
        let call_cancel = cancel.clone();
        let external_for_call = external.clone();
        let call_handle = tokio::spawn(async move {
            external_for_call
                .call_tool(
                    KernelCallParams {
                        instance: InstanceId::new("test.cancel"),
                        tool: "hang_task".to_string(),
                        arguments: serde_json::json!({}),
                    },
                    &CallContext::test(),
                    call_cancel,
                )
                .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
            .await
            .expect("server task should start");

        cancel.cancel();

        let err = tokio::time::timeout(std::time::Duration::from_secs(2), call_handle)
            .await
            .expect("call_tool should exit promptly on cancel")
            .expect("join call_tool")
            .expect_err("cancelled task must return Err");
        assert!(
            matches!(err, McpError::Cancelled),
            "expected McpError::Cancelled, got {err:?}"
        );

        tokio::time::timeout(std::time::Duration::from_secs(2), cancelled.notified())
            .await
            .expect("server task must observe tasks/cancel");

        external.shutdown().await.expect("shutdown");
        server_task.abort();
    }

    /// A cancel dropped while waiting on the server has already sent its
    /// `tasks/cancel`; dropping the task must not send another.
    #[tokio::test(start_paused = true)]
    async fn a_cancel_dropped_mid_flight_sends_one_tasks_cancel() {
        let (external, server, server_task) = task_external("test.c1").await;
        server.hang_cancel.store(true, Ordering::Relaxed);
        let peer = external.service.read().as_ref().expect("service").peer().clone();
        let mut remote = RemoteTask { peer, task_id: "t1".into(), running: true };

        let outcome =
            tokio::time::timeout(std::time::Duration::from_millis(100), remote.cancel()).await;
        assert!(outcome.is_err(), "the unanswered cancel is still waiting");
        drop(remote);
        tokio::time::sleep(REMOTE_TEARDOWN_TIMEOUT + std::time::Duration::from_secs(1)).await;
        assert_eq!(
            server.cancel_calls.load(Ordering::SeqCst),
            1,
            "one task, one tasks/cancel"
        );

        external.shutdown().await.expect("shutdown");
        server_task.abort();
    }

    /// An image of exactly the limit is attached, padding included.
    #[test]
    fn an_image_of_exactly_the_limit_is_attached() {
        let max = super::super::block::MAX_ATTACHED_IMAGE_BYTES;
        let mut bytes = PNG_HEAD.to_vec();
        bytes.resize(max, 0);
        let attached = std::cell::Cell::new(0);
        let result = translate_result(
            CallToolResult::success(vec![ContentBlock::image(b64(&bytes), "image/png")]),
            |_, got| {
                attached.set(got.len());
                Ok("hash".into())
            },
        );
        assert_eq!(attached.get(), max, "{}", texts(&result).join("\n"));

        bytes.push(0);
        let result = translate_result(
            CallToolResult::success(vec![ContentBlock::image(b64(&bytes), "image/png")]),
            |_, _| panic!("one byte over the limit is never attached"),
        );
        assert!(texts(&result).join("\n").contains("image limit"));
    }

    /// Arguments that are not a JSON object are refused, not sent as none.
    #[tokio::test]
    async fn non_object_arguments_are_invalid_params() {
        let external = fake_server("test.args");
        let err = external
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new("test.args"),
                    tool: "t".into(),
                    arguments: serde_json::json!("not an object"),
                },
                &CallContext::test(),
                CancellationToken::new(),
            )
            .await
            .expect_err("arguments must be an object");
        assert!(matches!(err, McpError::InvalidParams(_)), "got {err:?}");
    }

    /// A server that has been shut down is not Ready.
    #[tokio::test]
    async fn a_shut_down_server_reports_down() {
        let external = fake_server("test.sd");
        external.shutdown().await.expect("shutdown");
        assert!(
            matches!(external.health().await, Health::Down { .. }),
            "got {:?}",
            external.health().await
        );
    }

    /// Stuck subscriptions are stopped together, not one wait after another.
    #[tokio::test(start_paused = true)]
    async fn shutdown_stops_stuck_subscriptions_concurrently() {
        let external = fake_server("test.cc");
        for n in 0..4 {
            external
                .subscriptions
                .write()
                .insert(format!("kaijutsu://u{n}"), stuck_subscription());
        }
        tokio::time::timeout(REMOTE_TEARDOWN_TIMEOUT + std::time::Duration::from_secs(1), external.shutdown())
            .await
            .expect("four stuck subscriptions must share one teardown bound")
            .expect("shutdown");
        assert!(external.subscriptions.read().is_empty());
    }

    /// Sends one update on every stream, then ends the stream.
    #[derive(Clone)]
    struct ChattyEndingServer;

    impl rmcp::ServerHandler for ChattyEndingServer {
        fn get_info(&self) -> rmcp::model::ServerConfig {
            let mut info = rmcp::model::ServerConfig::default();
            info.protocol_version = ProtocolVersion::V_2026_07_28;
            info.capabilities = rmcp::model::ServerCapabilities::builder()
                .enable_resources()
                .enable_resources_subscribe()
                .build();
            info
        }

        fn accepted_subscription_filter(
            &self,
            requested: &rmcp::model::SubscriptionFilter,
        ) -> Option<rmcp::model::SubscriptionFilter> {
            Some(requested.clone())
        }

        fn listen(
            &self,
            context: rmcp::service::SubscriptionContext,
        ) -> impl std::future::Future<Output = Result<(), rmcp::ErrorData>> + Send + '_ {
            async move {
                let _ = context.sink().notify_resource_updated("kaijutsu://u".to_string()).await;
                Ok(())
            }
        }
    }

    /// A server that sends one update and ends every stream is still a lost
    /// stream: the task gives up and the server reports it, with the way to
    /// recover.
    #[tokio::test(start_paused = true)]
    async fn a_stream_that_ends_after_each_update_still_degrades() {
        let (external, server_task) = subscription_external("test.ch", ChattyEndingServer).await;
        external
            .subscribe("kaijutsu://u", &CallContext::test())
            .await
            .expect("subscribe");

        let mut degraded = None;
        for _ in 0..120 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            if let Health::Degraded { reason } = external.health().await {
                if reason.contains("not re-established") {
                    degraded = Some(reason);
                    break;
                }
            }
        }
        let reason = degraded.expect("a stream that always ends must give up");
        assert!(reason.contains("subscribe to the resource again"), "reason: {reason}");

        external.shutdown().await.expect("shutdown");
        server_task.abort();
    }

    /// Ends its first stream; holds the acknowledgment of the second until
    /// the test opens the gate.
    #[derive(Clone)]
    struct GatedListenServer {
        filters: Arc<std::sync::atomic::AtomicUsize>,
        listens: Arc<std::sync::atomic::AtomicUsize>,
        entered: Arc<tokio::sync::Notify>,
        gate: Arc<std::sync::Mutex<std::sync::mpsc::Receiver<()>>>,
    }

    impl rmcp::ServerHandler for GatedListenServer {
        fn get_info(&self) -> rmcp::model::ServerConfig {
            let mut info = rmcp::model::ServerConfig::default();
            info.protocol_version = ProtocolVersion::V_2026_07_28;
            info.capabilities = rmcp::model::ServerCapabilities::builder()
                .enable_resources()
                .enable_resources_subscribe()
                .build();
            info
        }

        fn accepted_subscription_filter(
            &self,
            requested: &rmcp::model::SubscriptionFilter,
        ) -> Option<rmcp::model::SubscriptionFilter> {
            if self.filters.fetch_add(1, Ordering::SeqCst) == 1 {
                self.entered.notify_one();
                let _ = self
                    .gate
                    .lock()
                    .expect("gate")
                    .recv_timeout(std::time::Duration::from_secs(10));
            }
            Some(requested.clone())
        }

        fn listen(
            &self,
            context: rmcp::service::SubscriptionContext,
        ) -> impl std::future::Future<Output = Result<(), rmcp::ErrorData>> + Send + '_ {
            let first = self.listens.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                if !first {
                    context.cancelled().await;
                }
                Ok(())
            }
        }
    }

    /// A stream that finishes opening after its subscription was removed is
    /// dropped quietly: no success log, no resync notification.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_stream_opened_after_unsubscribe_is_dropped_quietly() {
        let (gate_tx, gate_rx) = std::sync::mpsc::channel();
        let entered = Arc::new(tokio::sync::Notify::new());
        let (external, server_task) = subscription_external(
            "test.gl",
            GatedListenServer {
                filters: Arc::default(),
                listens: Arc::default(),
                entered: entered.clone(),
                gate: Arc::new(std::sync::Mutex::new(gate_rx)),
            },
        )
        .await;
        let external = Arc::new(external);
        let mut rx = external.notifications();
        external
            .subscribe("kaijutsu://u", &CallContext::test())
            .await
            .expect("subscribe");
        tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
            .await
            .expect("the task re-opens the ended stream");

        let unsub = {
            let external = external.clone();
            tokio::spawn(async move { external.unsubscribe("kaijutsu://u", &CallContext::test()).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        gate_tx.send(()).expect("open the gate");
        unsub.await.expect("join").expect("unsubscribe");

        let resync = rx.try_recv();
        assert!(
            resync.is_err(),
            "an unsubscribed subscription must not resync, got {resync:?}"
        );

        external.shutdown().await.expect("shutdown");
        server_task.abort();
    }

    // ---- OAuth over streamable HTTP ----------------------------------------

    use super::oauth_test_server::{OAuthMcpServer, RefreshMode};
    use crate::mcp::oauth::{McpOAuthRegistry, McpOAuthStatus};

    const OAUTH_NAME: &str = "oauthsrv";
    const OAUTH_INSTANCE: &str = "external.oauthsrv";

    fn oauth_registry(dir: &tempfile::TempDir) -> Arc<McpOAuthRegistry> {
        Arc::new(McpOAuthRegistry::at(dir.path().join("mcp")))
    }

    async fn connect_oauth(server: &OAuthMcpServer, registry: &Arc<McpOAuthRegistry>) -> McpResult<ExternalMcpServer> {
        ExternalMcpServer::connect_with_oauth(
            server.config(OAUTH_NAME),
            InstanceId::new(OAUTH_INSTANCE),
            std::time::Duration::from_secs(10),
            Some(registry),
        )
        .await
    }

    async fn call_echo(external: &ExternalMcpServer, ctx: &CallContext) -> McpResult<KernelToolResult> {
        external
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new(OAUTH_INSTANCE),
                    tool: "echo".to_string(),
                    arguments: serde_json::json!({ "msg": "hi" }),
                },
                ctx,
                CancellationToken::new(),
            )
            .await
    }

    fn protocol_message<T>(result: McpResult<T>) -> String {
        match result {
            Err(McpError::Protocol(m)) => m,
            Err(other) => panic!("expected a Protocol error, got {other:?}"),
            Ok(_) => panic!("expected a Protocol error, got Ok"),
        }
    }

    #[tokio::test]
    async fn an_oauth_server_without_a_grant_fails_fast_naming_the_login() {
        let server = OAuthMcpServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let registry = oauth_registry(&dir);

        let msg = protocol_message(connect_oauth(&server, &registry).await);
        assert!(msg.contains("not signed in") && msg.contains("kj mcp login 'oauthsrv'"), "{msg}");
        assert!(server.state.requests.lock().is_empty(), "no request goes out unauthenticated");

        // Without a registry an oauth server is refused rather than connected bare.
        let msg = protocol_message(
            ExternalMcpServer::connect(
                server.config(OAUTH_NAME),
                InstanceId::new(OAUTH_INSTANCE),
                std::time::Duration::from_secs(10),
            )
            .await,
        );
        assert!(msg.contains("no OAuth registry"), "{msg}");
        assert!(server.state.requests.lock().is_empty());
    }

    /// The bearer token rides every request, and the origin headers a call
    /// names its context with survive the wrapping.
    #[tokio::test]
    async fn a_stored_grant_attaches_the_bearer_and_keeps_the_origin_headers() {
        let server = OAuthMcpServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let registry = oauth_registry(&dir);
        server.sign_in(&registry, OAUTH_NAME).await;

        let external = connect_oauth(&server, &registry).await.expect("connect with a stored grant");
        let ctx = CallContext::test();
        let result = call_echo(&external, &ctx).await.expect("call_tool");
        assert_eq!(texts(&result), vec!["echo:hi"]);

        let requests = server.state.requests.lock().clone();
        assert!(!requests.is_empty());
        assert!(
            requests.iter().all(|r| r.authorization.as_deref() == Some("Bearer at-1")),
            "every request is authenticated: {requests:?}"
        );
        let context = ctx.inv.context_id.unwrap().to_string();
        let named: Vec<_> = requests.iter().filter(|r| r.context.is_some()).collect();
        assert_eq!(named.len(), 1, "only the call names a context: {requests:?}");
        assert_eq!(named[0].context.as_deref(), Some(context.as_str()));
        assert!(named[0].session.is_some(), "the call carries x-session-id: {named:?}");
        assert!(server.state.token_forms.lock().iter().all(|f| f["grant_type"] != "refresh_token"));
        assert!(matches!(external.health().await, Health::Ready));

        external.shutdown().await.expect("shutdown");
    }

    /// A token the server stops accepting is refreshed under the call, the
    /// rotated refresh token is stored, and the server stays up.
    #[tokio::test]
    async fn a_rejected_token_is_refreshed_silently_and_the_refresh_token_rotates() {
        let server = OAuthMcpServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let registry = oauth_registry(&dir);
        server.sign_in(&registry, OAUTH_NAME).await;
        let external = connect_oauth(&server, &registry).await.expect("connect");

        server.state.accepted.lock().clear();
        let result = call_echo(&external, &CallContext::test()).await.expect("the call survives a revoked token");
        assert_eq!(texts(&result), vec!["echo:hi"]);

        let forms = server.state.token_forms.lock().clone();
        let refresh = forms.iter().filter(|f| f["grant_type"] == "refresh_token").collect::<Vec<_>>();
        assert_eq!(refresh.len(), 1, "{forms:?}");
        assert_eq!(refresh[0]["refresh_token"], "rt-1");
        assert!(!server.state.requests_with("at-2").is_empty(), "the retry used the refreshed token");
        assert!(matches!(external.health().await, Health::Ready), "a refresh is not a health event");

        let stored = crate::mcp::oauth_store::FileCredentialStore::new(dir.path().join("mcp"), OAUTH_NAME)
            .unwrap()
            .load_envelope()
            .unwrap()
            .expect("the grant is still stored");
        let rotated = stored.credentials.token_response.as_ref().and_then(|t| {
            use oauth2::TokenResponse as _;
            t.refresh_token().map(|r| r.secret().clone())
        });
        assert_eq!(rotated.as_deref(), Some("rt-2"), "the rotated refresh token is the one kept");

        external.shutdown().await.expect("shutdown");
    }

    /// A refresh token the server refuses for good needs a new sign-in: the
    /// instance goes Down and the message names the command.
    #[tokio::test]
    async fn a_dead_refresh_token_takes_the_server_down_naming_the_login() {
        let server = OAuthMcpServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let registry = oauth_registry(&dir);
        server.sign_in(&registry, OAUTH_NAME).await;
        let external = connect_oauth(&server, &registry).await.expect("connect");

        server.state.accepted.lock().clear();
        *server.state.refresh.lock() = RefreshMode::InvalidGrant;
        let msg = protocol_message(call_echo(&external, &CallContext::test()).await);
        let want = "OAuth authorization expired or revoked for external.oauthsrv; run kj mcp login 'oauthsrv'";
        assert_eq!(msg, want);
        let Health::Down { reason } = external.health().await else {
            panic!("a dead grant must mark the instance Down");
        };
        assert_eq!(reason, want);

        external.shutdown().await.expect("shutdown");
    }

    /// A token endpoint that is merely down fails the call, not the server:
    /// the next call refreshes again.
    #[tokio::test]
    async fn a_refresh_that_hits_an_outage_fails_the_call_but_not_the_server() {
        let server = OAuthMcpServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let registry = oauth_registry(&dir);
        server.sign_in(&registry, OAUTH_NAME).await;
        let external = connect_oauth(&server, &registry).await.expect("connect");

        server.state.accepted.lock().clear();
        *server.state.refresh.lock() = RefreshMode::Unavailable;
        let msg = protocol_message(call_echo(&external, &CallContext::test()).await);
        assert!(msg.contains("will be retried on the next call"), "{msg}");
        assert!(matches!(external.health().await, Health::Ready), "an outage is not a dead grant");
        assert!(
            matches!(registry.status(OAUTH_NAME, &server.url), McpOAuthStatus::SignedIn { has_refresh_token: true, .. }
                | McpOAuthStatus::Expired { has_refresh_token: true }),
            "the grant is untouched: {:?}",
            registry.status(OAUTH_NAME, &server.url)
        );

        *server.state.refresh.lock() = RefreshMode::Rotate;
        let result = call_echo(&external, &CallContext::test()).await.expect("the next call refreshes and succeeds");
        assert_eq!(texts(&result), vec!["echo:hi"]);
        assert!(matches!(external.health().await, Health::Ready));

        external.shutdown().await.expect("shutdown");
    }

    /// A 401 on connect from a server not configured for OAuth says what to add.
    #[tokio::test]
    async fn a_401_from_a_server_without_oauth_hints_at_the_config() {
        let server = OAuthMcpServer::start().await;
        let config = McpServerConfig { oauth: None, ..server.config("plain") };

        let msg = protocol_message(
            ExternalMcpServer::connect(config, InstanceId::new("external.plain"), std::time::Duration::from_secs(10))
                .await,
        );
        assert!(
            msg.contains("401 Unauthorized") && msg.contains("oauth = true") && msg.contains("kj mcp login 'plain'"),
            "{msg}"
        );
    }
}
