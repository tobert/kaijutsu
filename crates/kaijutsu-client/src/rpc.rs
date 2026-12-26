//! Cap'n Proto RPC client for kaijutsu
//!
//! Provides typed interface to the World and Kernel capabilities.

use capnp_rpc::{RpcSystem, rpc_twoparty_capnp, twoparty};
use futures::AsyncReadExt;
use kaijutsu_types::{ContextId, KernelId};
use kaijutsu_types::{
    BlockFilter, BlockId, BlockKind, BlockQuery, BlockSnapshot, BlockSnapshotBuilder, ContentType,
    DriftKind, ErrorCategory, ErrorPayload, ErrorSeverity, ErrorSpan, InputEdge, PrincipalId, Role,
    Status, Tick, ToolKind, TrackId,
};
use russh::ChannelStream;
use russh::client::Msg;
use tokio_util::compat::TokioAsyncReadCompatExt;

use crate::kaijutsu_capnp::world;

/// Chunk size for [`RpcClient::vfs_read_all`]. Matches the SFTP READ window
/// and `VfsOps::STREAM_CHUNK_SIZE` so a wire-backed backend sees the same
/// cadence its own streaming path would drive.
const VFS_READ_CHUNK: u32 = 256 * 1024;

/// A submitted shell operation. A pending ask keeps its operation handle.
#[derive(Debug, Clone)]
pub struct ShellSubmission {
    pub command_block_id: BlockId,
    pub operation_id: String,
    pub refusal: Option<kaijutsu_types::Refusal>,
}

/// Aborts the Cap'n Proto RPC system task when the last reference is dropped.
///
/// Without this, `spawn_local(rpc_system)` runs forever — the task owns the
/// underlying SSH stream, so the server never sees a disconnect even after
/// the actor exits and drops `ConnectionState`.
#[derive(Clone)]
struct RpcSystemGuard(#[allow(dead_code)] std::rc::Rc<RpcSystemGuardInner>);

struct RpcSystemGuardInner(tokio::task::AbortHandle);

impl Drop for RpcSystemGuardInner {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// One block to author over RPC (`authorBlock @106`).
#[derive(Debug, Clone)]
pub struct AuthorBlock {
    pub context_id: ContextId,
    /// Agent-session principal (`PrincipalId::for_agent_session`) so block attribution survives restarts.
    pub principal_id: PrincipalId,
    pub role: Role,
    pub kind: BlockKind,
    pub status: Status,
    pub content: String,
    /// MIME hint; `None` lets the kernel heuristic decide.
    pub content_type: Option<String>,
    /// Required for `ToolResult` (must be the `ToolCall`'s id).
    pub parent_id: Option<BlockId>,
    pub after_id: Option<BlockId>,
    pub tool_name: Option<String>,
    pub tool_input: Option<serde_json::Value>,
    pub tool_kind: Option<ToolKind>,
}

impl AuthorBlock {
    /// A plain text block, appended.
    pub fn text(
        context_id: ContextId,
        principal_id: PrincipalId,
        role: Role,
        content: impl Into<String>,
    ) -> Self {
        Self {
            context_id,
            principal_id,
            role,
            kind: BlockKind::Text,
            status: Status::Done,
            content: content.into(),
            content_type: None,
            parent_id: None,
            after_id: None,
            tool_name: None,
            tool_input: None,
            tool_kind: None,
        }
    }

    /// A tool call, reserved at `Status::Running` (completed later via [`RpcClient::complete_block`]).
    pub fn tool_call(
        context_id: ContextId,
        principal_id: PrincipalId,
        tool_name: impl Into<String>,
        tool_input: serde_json::Value,
        tool_kind: Option<ToolKind>,
    ) -> Self {
        Self {
            context_id,
            principal_id,
            role: Role::Tool,
            kind: BlockKind::ToolCall,
            status: Status::Running,
            content: String::new(),
            content_type: None,
            parent_id: None,
            after_id: None,
            tool_name: Some(tool_name.into()),
            tool_input: Some(tool_input),
            tool_kind,
        }
    }

    /// A tool result, linked to the call it answers.
    pub fn tool_result(
        context_id: ContextId,
        principal_id: PrincipalId,
        call_id: BlockId,
        content: impl Into<String>,
        is_error: bool,
        tool_kind: Option<ToolKind>,
    ) -> Self {
        Self {
            context_id,
            principal_id,
            role: Role::Tool,
            kind: BlockKind::ToolResult,
            status: if is_error { Status::Error } else { Status::Done },
            content: content.into(),
            content_type: None,
            parent_id: Some(call_id),
            after_id: None,
            tool_name: None,
            tool_input: None,
            tool_kind,
        }
    }
}

fn role_to_capnp(role: Role) -> crate::kaijutsu_capnp::Role {
    match role {
        Role::User => crate::kaijutsu_capnp::Role::User,
        Role::Model => crate::kaijutsu_capnp::Role::Model,
        Role::System => crate::kaijutsu_capnp::Role::System,
        Role::Tool => crate::kaijutsu_capnp::Role::Tool,
        Role::Asset => crate::kaijutsu_capnp::Role::Asset,
    }
}

fn status_to_capnp(status: Status) -> crate::kaijutsu_capnp::Status {
    match status {
        Status::Pending => crate::kaijutsu_capnp::Status::Pending,
        Status::Running => crate::kaijutsu_capnp::Status::Running,
        Status::Done => crate::kaijutsu_capnp::Status::Done,
        Status::Error => crate::kaijutsu_capnp::Status::Error,
        Status::Draft => crate::kaijutsu_capnp::Status::Draft,
        Status::Waiting => crate::kaijutsu_capnp::Status::Waiting,
    }
}

fn tool_kind_to_capnp(tk: ToolKind) -> crate::kaijutsu_capnp::ToolKind {
    match tk {
        ToolKind::Shell => crate::kaijutsu_capnp::ToolKind::Shell,
        ToolKind::Mcp => crate::kaijutsu_capnp::ToolKind::Mcp,
        ToolKind::Builtin => crate::kaijutsu_capnp::ToolKind::Builtin,
        ToolKind::Hosted => crate::kaijutsu_capnp::ToolKind::Hosted,
    }
}

fn block_kind_to_capnp(kind: BlockKind) -> crate::kaijutsu_capnp::BlockKind {
    match kind {
        BlockKind::Text => crate::kaijutsu_capnp::BlockKind::Text,
        BlockKind::Thinking => crate::kaijutsu_capnp::BlockKind::Thinking,
        BlockKind::ToolCall => crate::kaijutsu_capnp::BlockKind::ToolCall,
        BlockKind::ToolResult => crate::kaijutsu_capnp::BlockKind::ToolResult,
        BlockKind::Drift => crate::kaijutsu_capnp::BlockKind::Drift,
        BlockKind::File => crate::kaijutsu_capnp::BlockKind::File,
        BlockKind::Error => crate::kaijutsu_capnp::BlockKind::Error,
        BlockKind::Notification => crate::kaijutsu_capnp::BlockKind::Notification,
        BlockKind::Resource => crate::kaijutsu_capnp::BlockKind::Resource,
        BlockKind::Trace => crate::kaijutsu_capnp::BlockKind::Trace,
        BlockKind::Task => crate::kaijutsu_capnp::BlockKind::Task,
    }
}

/// RPC client wrapper
///
/// Holds the World capability bootstrapped from the server.
///
/// IMPORTANT: Must be created and used within a `tokio::task::LocalSet` context
/// because capnp-rpc's RpcSystem is not Send.
#[derive(Clone)]
pub struct RpcClient {
    world: world::Client,
    /// Aborts the RPC system task when the last RpcClient clone is dropped.
    /// This closes the underlying stream, causing the server to detect
    /// the disconnect and stop its FlowBus bridge task.
    _rpc_guard: RpcSystemGuard,
    /// Retained SSH session for clean disconnect and keepalive.
    /// Without this, no SSH_MSG_DISCONNECT can be sent on shutdown.
    ssh_session: Option<std::rc::Rc<std::cell::RefCell<crate::ssh::SshClient>>>,
}

impl RpcClient {
    /// Initialize RPC over an SSH channel stream
    ///
    /// MUST be called within a `tokio::task::LocalSet::run_until()` context.
    pub async fn new(channel_stream: ChannelStream<Msg>) -> Result<Self, RpcError> {
        let compat_stream = TokioAsyncReadCompatExt::compat(channel_stream);
        Self::from_stream(compat_stream).await
    }

    /// Initialize RPC from any AsyncRead+AsyncWrite stream
    ///
    /// Useful for testing with Unix sockets or in-memory streams.
    pub async fn from_stream<S>(stream: S) -> Result<Self, RpcError>
    where
        S: futures::AsyncRead + futures::AsyncWrite + Unpin + 'static,
    {
        let (reader, writer) = stream.split();

        let rpc_network = Box::new(twoparty::VatNetwork::new(
            futures::io::BufReader::new(reader),
            futures::io::BufWriter::new(writer),
            rpc_twoparty_capnp::Side::Client,
            Default::default(),
        ));

        let mut rpc_system = RpcSystem::new(rpc_network, None);
        let world: world::Client = rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);

        // Spawn the RPC system to run in the background (requires LocalSet).
        // Store the abort handle so we can cancel it when the connection drops.
        let handle = tokio::task::spawn_local(rpc_system);
        let rpc_guard = RpcSystemGuard(std::rc::Rc::new(RpcSystemGuardInner(handle.abort_handle())));

        Ok(Self {
            world,
            _rpc_guard: rpc_guard,
            ssh_session: None,
        })
    }

    /// Retain the SSH session handle for clean disconnect and keepalive.
    pub fn retain_ssh_session(&mut self, ssh: crate::ssh::SshClient) {
        self.ssh_session = Some(std::rc::Rc::new(std::cell::RefCell::new(ssh)));
    }

    /// Immediately abort the Cap'n Proto RPC system task and close the
    /// underlying SSH channel, even if detached command tasks still hold
    /// `RpcClient` clones. Used on suspend/reconnect/close so mobile
    /// backgrounding does not keep sockets open for long-running commands.
    pub fn abort(&self) {
        self._rpc_guard.0.0.abort();
    }

    /// Get current identity from the server
    #[tracing::instrument(skip(self), name = "rpc_client.whoami")]
    pub async fn whoami(&self) -> Result<Identity, RpcError> {
        let request = self.world.whoami_request();
        let response = request.send().promise.await?;
        let identity = response.get()?.get_identity()?;

        Ok(Identity {
            username: identity.get_username()?.to_string()?,
            display_name: identity.get_display_name()?.to_string()?,
            principal_id: PrincipalId::try_from_slice(identity.get_principal_id()?).ok_or_else(
                || RpcError::ServerError("whoami: missing/invalid principalId".to_string()),
            )?,
        })
    }

    /// List available kernels
    #[tracing::instrument(skip(self), name = "rpc_client.list_kernels")]
    pub async fn list_kernels(&self) -> Result<Vec<KernelInfo>, RpcError> {
        let request = self.world.list_kernels_request();
        let response = request.send().promise.await?;
        let kernels = response.get()?.get_kernels()?;

        let mut result = Vec::with_capacity(kernels.len() as usize);
        for kernel in kernels.iter() {
            result.push(parse_kernel_info(&kernel)?);
        }
        Ok(result)
    }

    /// Bind to the server's kernel, returning the shared kernel capability and ID.
    /// No per-client state is attached; attach lifecycle lives at `kj attach` and `attach_peer`.
    #[tracing::instrument(skip(self), name = "rpc_client.bind_kernel")]
    pub async fn bind_kernel(&self) -> Result<(KernelHandle, KernelId), RpcError> {
        let mut request = self.world.bind_kernel_request();
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        request.get().set_wire_version(kaijutsu_types::WIRE_VERSION);
        let response = request.send().promise.await?;
        let reader = response.get()?;

        // Check wire_version symmetrically: an older kernel without the field sends 0.
        let kernel_wire_version = reader.get_wire_version();
        if kernel_wire_version != kaijutsu_types::WIRE_VERSION {
            return Err(RpcError::Other(kaijutsu_types::wire_version_mismatch_message(
                kaijutsu_types::WIRE_VERSION,
                kernel_wire_version,
            )));
        }

        let kernel = reader.get_kernel()?;
        let kernel_id = parse_kernel_id(reader.get_kernel_id()?)?;

        Ok((KernelHandle { kernel }, kernel_id))
    }
}

#[derive(Debug, Clone)]
pub struct Identity {
    pub username: String,
    pub display_name: String,
    /// Authenticated principal (server-stamped).
    pub principal_id: PrincipalId,
}

#[derive(Debug, Clone)]
pub struct KernelInfo {
    pub id: KernelId,
    pub name: String,
    pub user_count: u32,
    pub agent_count: u32,
    pub contexts: Vec<ContextInfo>,
}

/// An attached peer reported by `listPeers` (no `instance`, so windows sharing a nick are indistinguishable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerInfo {
    pub nick: String,
    /// Unix timestamp ms when the peer attached.
    pub attached_at: u64,
}

/// Lightweight context membership — tracks what context we joined and as whom.
#[derive(Debug, Clone)]
pub struct ContextMembership {
    pub context_id: ContextId,
    pub kernel_id: KernelId,
    pub nick: String,
    pub instance: String,
}

/// Context within a kernel (`PartialEq` only because `context_used_pct` is `Option<f32>`).
#[derive(Debug, Clone, PartialEq)]
pub struct ContextInfo {
    pub id: ContextId,
    pub label: String,
    pub forked_from: Option<ContextId>,
    pub provider: String,
    pub model: String,
    pub created_at: u64,
    /// Long-running OTel trace ID for this context (16 bytes, or zeros if unavailable).
    pub trace_id: [u8; 16],
    /// How this context was forked (e.g. "full", "filtered", "compact").
    pub fork_kind: Option<String>,
    pub archived: bool,
    /// Unix-millis of explicit `conclude`, or `None` if still open.
    pub concluded_at: Option<u64>,
    /// Synthesis keywords (empty if not yet synthesized).
    pub keywords: Vec<String>,
    /// Preview of the most representative block.
    pub top_block_preview: Option<String>,
    /// Live activity derived kernel-side (`Running`, `Error`, or `Pending`).
    pub live_status: Status,
    /// Unix-millis of most recent block append/mutation (0 on wire -> `None`).
    pub last_activity_at: Option<u64>,
    /// Attached track name, or `None` when unattached (empty on wire).
    pub track_id: Option<String>,
    /// Unix-millis of explicit ring-0 promote (first-write-wins server-side; 0 on wire -> `None`).
    pub promoted_at: Option<u64>,
    /// Reserved roster digit (0–9), absent for automatic and legacy placement.
    pub pinned_slot: Option<u8>,
    /// Unix-millis of explicit push to demoted ring (0 on wire -> `None`).
    pub demoted_at: Option<u64>,
    /// Unix-millis of suspend-activity flag (design-only; no behavioral gating wired yet).
    pub paused_at: Option<u64>,
    /// Configured context-window size for the last completed call's model (0 on wire -> `None`).
    pub context_window: Option<u64>,
    /// Tokens filled by the last completed call (input + output; 0 on wire -> `None`).
    pub context_used_tokens: Option<u64>,
    /// Percentage of `context_window` used by the last call (0-100+, unclamped; `-1.0` sentinel -> `None`).
    pub context_used_pct: Option<f32>,
    /// Shell operations currently `Running` in this context.
    pub background_running_count: u32,
    /// Unix-millis `started_at` of the longest-running `Running` background process (0 on wire -> `None`).
    pub background_oldest_running_started_at: Option<u64>,
    /// Unix-millis the most-recently-finished background process ended (reaped after `DEFAULT_RETENTION`).
    pub background_last_finished_at: Option<u64>,
    /// `"exited"` or `"killed"` for `background_last_finished_at` (empty on wire -> `None`).
    pub background_last_finished_status: Option<String>,
    /// Exit code for `"exited"` (`-1` sentinel on wire -> `None`).
    pub background_last_exit_code: Option<i32>,
    /// Advisory hostname stamped at creation (`ContextRow::origin_host`), or
    /// `None` when unknown (a creation path with nothing to report, or a
    /// pre-migration row). `kj session attach --host` sets it; a later
    /// attach from a different machine never overwrites it.
    pub origin_host: Option<String>,
    /// Durable working directory (`context_shell.cwd`, empty on wire -> `None`).
    pub cwd: Option<std::path::PathBuf>,
    /// Unix-millis of last completed LLM call's usage snapshot (0 on wire -> `None`).
    pub last_call_at: Option<u64>,
    /// Cache read tokens on the last completed call (0 on wire -> `None`).
    pub cache_read_tokens: Option<u64>,
    /// Cache write tokens on the last completed call (0 on wire -> `None`).
    pub cache_write_tokens: Option<u64>,
    /// Cache breakpoint TTL in seconds (e.g. 300 or 3600; 0 on wire -> `None`).
    pub cache_ttl_secs: Option<u64>,
    /// Prompt tokens (including cache reads/writes) of the last completed call (0 on wire -> `None`).
    pub input_tokens: Option<u64>,
    /// Cost over recorded calls (`None` when no calls recorded; unpriced calls counted separately).
    pub cost: Option<ContextCost>,
    /// Cost of the calls made about this context outside its turns, by role; not in `cost`.
    pub side_costs: Vec<(String, ContextCost)>,
    /// Performer name (empty on wire -> `None`).
    pub performer: Option<String>,
    /// Performer is a person (runs no model turns; draft runs as shell).
    pub performed_by_person: bool,
    pub is_root_console: bool,
    pub is_console: bool,
    pub is_mcp_session: bool,
    pub hud: kaijutsu_types::ContextHud,
}

pub use kaijutsu_types::ContextHud;

/// A context's cost: micro-dollars over the calls a price covered, and how
/// many calls were and were not priced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextCost {
    pub micros: u64,
    pub priced_calls: u64,
    pub unpriced_calls: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KjCommandInfo {
    pub name: String,
    pub description: String,
    pub input_hint: String,
    pub argv_prefix: Vec<String>,
}

/// One stdio MCP server a client declares for a context
/// (`declareContextMcpServers`). It runs on the kernel host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextMcpServerDecl {
    pub name: String,
    /// Executable path, or a bare name found on the kernel's `PATH`.
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// The kernel refused a context MCP declaration; nothing changed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ContextMcpRefusal {
    /// Names the server and the reason.
    pub message: String,
    /// True when the declaration must change (duplicate, empty, or reserved
    /// name); false when a server failed to start.
    pub invalid: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KjExecutionResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    /// `None` for a quiet run (`KernelHandle::execute_kj_quiet`), which authors
    /// no block — there is no id to report.
    pub command_block_id: Option<BlockId>,
    pub latch: Option<KjLatch>,
    /// `KjResult::Ok`'s structured data, always wired when the verb
    /// produced one (no `--json` opt-in). `None` when it did not.
    pub data: Option<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KjLatch {
    pub command: String,
    pub target: String,
    pub message: String,
}

/// Live state of one track, read from the beat scheduler via `listTracks`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackInfo {
    /// Track name (`[a-z0-9_-]`, non-empty).
    pub id: String,
    pub score_context_id: ContextId,
    pub playing: bool,
    /// Musical time (event-counted; freezes on pause).
    pub playhead_tick: i64,
    /// Beat period in microseconds.
    pub period_us: u64,
    pub beats_per_phrase: u64,
    /// Beats elapsed while playing (resets on kernel restart).
    pub beat_count: u64,
    /// Wall clock (ns) of the most recent beat; 0 = never fired.
    pub last_epoch_ns: u64,
    /// Clock driver discriminator (`"system"` or `"modeled"`).
    pub clock_kind: String,
    /// Contexts currently bound to this track.
    pub attached: Vec<ContextId>,
}

/// Metadata for one discoverable Markdown skill in the kernel's skills catalog.
/// `uri` is the canonical `kj://skills/<slug>/SKILL.md` resource URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillMetadata {
    pub name: String,
    pub description: String,
    pub uri: String,
}

/// A context returned by semantic search (`search_similar`) or neighbor lookup
/// (`get_neighbors`).
#[derive(Debug, Clone, PartialEq)]
pub struct SimilarContext {
    pub context_id: ContextId,
    /// Cosine similarity in `[0.0, 1.0]`.
    pub score: f32,
    /// Context label, or empty string if the kernel had none.
    pub label: String,
}

/// A semantic cluster of contexts (`get_clusters`).
#[derive(Debug, Clone, PartialEq)]
pub struct ContextCluster {
    pub cluster_id: u32,
    pub context_ids: Vec<ContextId>,
    /// Kernel-synthesized label (top shared keyword), or empty string if none.
    pub label: String,
}

/// Preset template info from the server. A preset holds fork filters and
/// names no model.
#[derive(Debug, Clone)]
pub struct PresetInfo {
    pub id: Vec<u8>,
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone)]
pub struct KernelConfig {
    pub name: String,
    pub mounts: Vec<MountSpec>,
}

#[derive(Debug, Clone)]
pub struct MountSpec {
    pub path: String,
    pub source: String,
    pub writable: bool,
}

/// `ping` answer: kernel id plus the kernel's wallclock (`docs/time.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PingReply {
    /// Which kernel answered; a change means the server restarted.
    pub kernel_id: KernelId,
    pub server_time_ms: u64,
    /// Wallclock in ns (`0` from older kernels; use [`Self::server_epoch_ns`]).
    pub server_time_ns: u64,
}

impl PingReply {
    /// The kernel's wallclock in ns, falling back to the ms field for an old
    /// kernel. `0` when the reply carries neither — no clock sample.
    pub fn server_epoch_ns(&self) -> u64 {
        if self.server_time_ns != 0 {
            self.server_time_ns
        } else {
            self.server_time_ms.saturating_mul(1_000_000)
        }
    }
}

/// Handle to a bound kernel capability returned by `bind_kernel`.
#[derive(Clone)]
pub struct KernelHandle {
    kernel: crate::kaijutsu_capnp::kernel::Client,
}

impl KernelHandle {
    /// Get kernel info
    #[tracing::instrument(skip(self), name = "rpc_client.get_info")]
    pub async fn get_info(&self) -> Result<KernelInfo, RpcError> {
        let mut request = self.kernel.get_info_request();
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let info = response.get()?.get_info()?;
        parse_kernel_info(&info)
    }

    /// Cheap liveness probe and clock sample; a `kernel_id` mismatch triggers reconnect.
    #[tracing::instrument(skip(self), name = "rpc_client.ping")]
    pub async fn ping(&self) -> Result<PingReply, RpcError> {
        let mut request = self.kernel.ping_request();
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let reader = response.get()?;
        Ok(PingReply {
            kernel_id: parse_kernel_id(reader.get_kernel_id()?)?,
            server_time_ms: reader.get_server_time_ms(),
            server_time_ns: reader.get_server_time_ns(),
        })
    }

    /// List all contexts in this kernel.
    #[tracing::instrument(skip(self), name = "rpc_client.list_contexts")]
    pub async fn list_contexts(&self) -> Result<Vec<ContextInfo>, RpcError> {
        let mut request = self.kernel.list_contexts_request();
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let contexts = response.get()?.get_contexts()?;

        let mut result = Vec::with_capacity(contexts.len() as usize);
        for ctx in contexts.iter() {
            result.push(parse_context_info(&ctx)?);
        }
        Ok(result)
    }

    /// List every track's live state. Empty when no tracks exist or no beat scheduler is running.
    #[tracing::instrument(skip(self), name = "rpc_client.list_tracks")]
    pub async fn list_tracks(&self) -> Result<Vec<TrackInfo>, RpcError> {
        let mut request = self.kernel.list_tracks_request();
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let tracks = response.get()?.get_tracks()?;

        let mut result = Vec::with_capacity(tracks.len() as usize);
        for t in tracks.iter() {
            result.push(parse_track_info(&t)?);
        }
        Ok(result)
    }

    /// List discoverable skills for the connection's active authorized context.
    #[tracing::instrument(skip(self), name = "rpc_client.list_skills")]
    pub async fn list_skills(&self) -> Result<Vec<SkillMetadata>, RpcError> {
        let mut request = self.kernel.list_skills_request();
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let skills = response.get()?.get_skills()?;

        let mut result = Vec::with_capacity(skills.len() as usize);
        for skill in skills.iter() {
            result.push(SkillMetadata {
                name: skill.get_name()?.to_string()?,
                description: skill.get_description()?.to_string()?,
                uri: skill.get_uri()?.to_string()?,
            });
        }
        Ok(result)
    }

    /// Read one skill by exact slug or canonical `kj://skills/<slug>/SKILL.md`.
    #[tracing::instrument(skip(self, name_or_uri), name = "rpc_client.read_skill")]
    pub async fn read_skill(&self, name_or_uri: &str) -> Result<String, RpcError> {
        let mut request = self.kernel.read_skill_request();
        request.get().set_name_or_uri(name_or_uri);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        Ok(response.get()?.get_content()?.to_string()?)
    }

    /// Semantic search: find contexts similar to a free-text query.
    ///
    /// Returns up to `k` results ranked by cosine similarity. Returns an error
    /// when the kernel's semantic index is unavailable.
    #[tracing::instrument(skip(self, query), name = "rpc_client.search_similar")]
    pub async fn search_similar(
        &self,
        query: &str,
        k: u32,
    ) -> Result<Vec<SimilarContext>, RpcError> {
        let mut request = self.kernel.search_similar_request();
        request.get().set_query(query);
        request.get().set_k(k);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let results = response.get()?.get_results()?;
        let mut out = Vec::with_capacity(results.len() as usize);
        for r in results.iter() {
            out.push(parse_similar_context(&r)?);
        }
        Ok(out)
    }

    /// Find contexts semantically similar to a given context.
    ///
    /// Returns up to `k` neighbors ranked by cosine similarity. Empty when the
    /// kernel has no semantic index.
    #[tracing::instrument(skip(self), name = "rpc_client.get_neighbors")]
    pub async fn get_neighbors(
        &self,
        context_id: ContextId,
        k: u32,
    ) -> Result<Vec<SimilarContext>, RpcError> {
        let mut request = self.kernel.get_neighbors_request();
        request.get().set_context_id(context_id.as_bytes());
        request.get().set_k(k);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let results = response.get()?.get_results()?;
        let mut out = Vec::with_capacity(results.len() as usize);
        for r in results.iter() {
            out.push(parse_similar_context(&r)?);
        }
        Ok(out)
    }

    /// Group contexts into semantic clusters.
    ///
    /// Only clusters with at least `min_cluster_size` members are returned; each
    /// carries a kernel-synthesized [`label`](ContextCluster::label). Empty when
    /// the kernel has no semantic index.
    #[tracing::instrument(skip(self), name = "rpc_client.get_clusters")]
    pub async fn get_clusters(
        &self,
        min_cluster_size: u32,
    ) -> Result<Vec<ContextCluster>, RpcError> {
        let mut request = self.kernel.get_clusters_request();
        request.get().set_min_cluster_size(min_cluster_size);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let clusters = response.get()?.get_clusters()?;
        let mut out = Vec::with_capacity(clusters.len() as usize);
        for c in clusters.iter() {
            out.push(parse_context_cluster(&c)?);
        }
        Ok(out)
    }

    /// Resolve a label directly against `KernelDb` (indexed lookup; reaches archived contexts too).
    #[tracing::instrument(skip(self), name = "rpc_client.resolve_context_label")]
    pub async fn resolve_context_label(&self, label: &str) -> Result<Option<ContextInfo>, RpcError> {
        let mut request = self.kernel.resolve_context_label_request();
        request.get().set_label(label);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let reader = response.get()?;
        if !reader.get_found() {
            return Ok(None);
        }
        let info = reader.get_info()?;
        Ok(Some(parse_context_info(&info)?))
    }

    /// Join a context by ID.
    ///
    /// Returns the document_id for the joined context. The `instance` param
    /// identifies which client connected (for logging/debugging).
    #[tracing::instrument(skip(self), name = "rpc_client.join_context")]
    pub async fn join_context(
        &self,
        context_id: ContextId,
        instance: &str,
    ) -> Result<ContextId, RpcError> {
        let mut request = self.kernel.join_context_request();
        request.get().set_context_id(context_id.as_bytes());
        request.get().set_instance(instance);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        parse_context_id(response.get()?.get_context_id()?)
    }

    // kaish execution methods

    /// Execute code in the kernel
    #[tracing::instrument(skip(self, code), name = "rpc_client.execute")]
    pub async fn execute(&self, code: &str) -> Result<u64, RpcError> {
        let mut request = self.kernel.execute_request();
        request.get().set_code(code);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        match response.get()?.get_outcome()?.which()? {
            crate::kaijutsu_capnp::execute_outcome::Ok(exec_id) => Ok(exec_id),
            crate::kaijutsu_capnp::execute_outcome::Refused(r) => {
                Err(RpcError::Refused(refusal_from_capnp(r?)?))
            }
        }
    }

    /// Execute shell command with block output (kaish REPL mode)
    ///
    /// Creates ShellCommand and ShellOutput blocks in the specified cell.
    /// Output is streamed via block events.
    /// Returns the BlockId of the command block.
    #[tracing::instrument(skip(self, code), name = "rpc_client.shell_execute")]
    pub async fn shell_execute(
        &self,
        code: &str,
        context_id: ContextId,
        user_initiated: bool,
    ) -> Result<BlockId, RpcError> {
        let submission = self.shell_submit(code, context_id, user_initiated).await?;
        match submission.refusal {
            Some(refusal) => Err(RpcError::Refused(refusal)),
            None => Ok(submission.command_block_id),
        }
    }

    /// Submit a shell operation and return its durable handle without waiting.
    #[tracing::instrument(skip(self, code), name = "rpc_client.shell_submit")]
    pub async fn shell_submit(
        &self,
        code: &str,
        context_id: ContextId,
        user_initiated: bool,
    ) -> Result<ShellSubmission, RpcError> {
        let mut request = self.kernel.shell_execute_request();
        request.get().set_code(code);
        request.get().set_context_id(context_id.as_bytes());
        request.get().set_user_initiated(user_initiated);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let outcome = response.get()?.get_outcome()?;
        let operation_id = outcome.get_operation_id()?.to_str()?.to_owned();
        match outcome.which()? {
            crate::kaijutsu_capnp::shell_execute_outcome::Ok(block_id) => {
                Ok(ShellSubmission {
                    command_block_id: parse_block_id(&block_id?)?,
                    operation_id,
                    refusal: None,
                })
            }
            crate::kaijutsu_capnp::shell_execute_outcome::Refused(r) => {
                let refusal = refusal_from_capnp(r?)?;
                if operation_id.is_empty() || refusal.ask_id().is_none() {
                    return Err(RpcError::Refused(refusal));
                }
                Ok(ShellSubmission {
                    command_block_id: parse_block_id(&outcome.get_command_block_id()?)?,
                    operation_id,
                    refusal: Some(refusal),
                })
            }
        }
    }

    /// Toggle block exclusion from conversation hydration.
    ///
    /// Excluded blocks are displayed but omitted from LLM context.
    #[tracing::instrument(skip(self), name = "rpc_client.set_block_excluded")]
    pub async fn set_block_excluded(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        excluded: bool,
    ) -> Result<u64, RpcError> {
        let mut request = self.kernel.set_block_excluded_request();
        request.get().set_context_id(context_id.as_bytes());
        set_block_id_builder(&mut request.get().init_block_id(), block_id);
        request.get().set_excluded(excluded);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        Ok(response.get()?.get_ack_version())
    }

    /// Move a block to a new position. `after` is the block id to land
    /// after; `None` parks the block at the document beginning. Returns
    /// the resulting context version (ack).
    #[tracing::instrument(skip(self), name = "rpc_client.move_block")]
    pub async fn move_block(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        after: Option<&BlockId>,
    ) -> Result<u64, RpcError> {
        let mut request = self.kernel.move_block_request();
        request.get().set_context_id(context_id.as_bytes());
        set_block_id_builder(&mut request.get().init_block_id(), block_id);
        match after {
            Some(a) => {
                request.get().set_has_after(true);
                set_block_id_builder(&mut request.get().init_after(), a);
            }
            None => {
                request.get().set_has_after(false);
            }
        }
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        Ok(response.get()?.get_ack_version())
    }

    /// Subscribe to output events from `execute()` RPCs.
    ///
    /// Returns an unbounded receiver that yields stdout, stderr, and exit code
    /// events tagged with their exec_id. The subscription is persistent for
    /// the lifetime of the RPC connection.
    #[tracing::instrument(skip(self), name = "rpc_client.subscribe_output")]
    pub async fn subscribe_output(
        &self,
    ) -> Result<tokio::sync::mpsc::UnboundedReceiver<crate::subscriptions::OutputEvent>, RpcError>
    {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let forwarder = crate::subscriptions::KernelOutputForwarder { tx };
        let callback: crate::kaijutsu_capnp::kernel_output::Client =
            capnp_rpc::new_client(forwarder);
        let mut request = self.kernel.subscribe_output_request();
        request.get().set_callback(callback);
        request.send().promise.await?;
        Ok(rx)
    }

    /// Interrupt an execution
    #[tracing::instrument(skip(self), name = "rpc_client.interrupt")]
    pub async fn interrupt(&self, exec_id: u64) -> Result<(), RpcError> {
        let mut request = self.kernel.interrupt_request();
        request.get().set_exec_id(exec_id);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        request.send().promise.await?;
        Ok(())
    }

    /// Get completions
    #[tracing::instrument(skip(self, partial), name = "rpc_client.complete")]
    pub async fn complete(&self, partial: &str, cursor: u32) -> Result<Vec<Completion>, RpcError> {
        let mut request = self.kernel.complete_request();
        request.get().set_partial(partial);
        request.get().set_cursor(cursor);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let completions = response.get()?.get_completions()?;

        let mut result = Vec::with_capacity(completions.len() as usize);
        for c in completions.iter() {
            result.push(Completion {
                text: c.get_text()?.to_string()?,
                display_text: c.get_display_text()?.to_string()?,
                kind: CompletionKind::from_capnp(c.get_kind()?),
            });
        }
        Ok(result)
    }

    /// Get command history
    #[tracing::instrument(skip(self), name = "rpc_client.get_command_history")]
    pub async fn get_command_history(&self, limit: u32) -> Result<Vec<HistoryEntry>, RpcError> {
        let mut request = self.kernel.get_command_history_request();
        request.get().set_limit(limit);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let entries = response.get()?.get_entries()?;

        let mut result = Vec::with_capacity(entries.len() as usize);
        for e in entries.iter() {
            result.push(HistoryEntry {
                id: e.get_id(),
                code: e.get_code()?.to_string()?,
                timestamp: e.get_timestamp(),
            });
        }
        Ok(result)
    }

    /// Detach from the kernel
    #[tracing::instrument(skip(self), name = "rpc_client.detach")]
    pub async fn detach(self) -> Result<(), RpcError> {
        let request = self.kernel.detach_peer_request();
        request.send().promise.await?;
        Ok(())
    }

    /// No-op kept for wire compatibility; returns `(0, 0)`.
    #[tracing::instrument(skip(self), name = "rpc_client.compact_context")]
    pub async fn compact_context(&self, context_id: ContextId) -> Result<(u64, u64), RpcError> {
        let mut request = self.kernel.compact_context_request();
        request.get().set_context_id(context_id.as_bytes());
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let r = response.get()?;
        Ok((r.get_new_size(), r.get_generation()))
    }

    /// Fetch blocks by query, dropping the context version.
    /// Callers joining a snapshot to a live subscription must use [`Self::get_blocks_versioned`].
    #[tracing::instrument(skip(self), name = "rpc_client.get_blocks")]
    pub async fn get_blocks(
        &self,
        context_id: ContextId,
        query: &BlockQuery,
    ) -> Result<Vec<BlockSnapshot>, RpcError> {
        self.get_blocks_versioned(context_id, query)
            .await
            .map(|(blocks, _version)| blocks)
    }

    /// Fetch blocks by query together with the context version they were read at.
    #[tracing::instrument(skip(self), name = "rpc_client.get_blocks_versioned")]
    pub async fn get_blocks_versioned(
        &self,
        context_id: ContextId,
        query: &BlockQuery,
    ) -> Result<(Vec<BlockSnapshot>, u64), RpcError> {
        let mut request = self.kernel.get_blocks_request();
        request.get().set_context_id(context_id.as_bytes());
        set_block_query_builder(request.get().init_query(), query);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let r = response.get()?;
        let version = r.get_version();
        let blocks_reader = r.get_blocks()?;
        let mut blocks = Vec::with_capacity(blocks_reader.len() as usize);
        for block in blocks_reader.iter() {
            blocks.push(parse_block_snapshot(&block)?);
        }
        Ok((blocks, version))
    }

    /// Fetch just the projected revision of a context's block document, with
    /// no oplog bytes. For callers that only need staleness/gap detection.
    #[tracing::instrument(skip(self), name = "rpc_client.get_context_version")]
    pub async fn get_context_version(&self, context_id: ContextId) -> Result<u64, RpcError> {
        let mut request = self.kernel.get_context_version_request();
        request.get().set_context_id(context_id.as_bytes());
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        Ok(response.get()?.get_version())
    }

    /// Whether a context has a turn executing right now
    /// (`Kernel::turn_in_flight`). For a caller that cannot reach the
    /// kernel's turn-liveness registry directly — a fallback poll, not a
    /// primary signal; the change feed and turn events answer faster.
    #[tracing::instrument(skip(self), name = "rpc_client.turn_in_flight")]
    pub async fn turn_in_flight(&self, context_id: ContextId) -> Result<bool, RpcError> {
        let mut request = self.kernel.turn_in_flight_request();
        request.get().set_context_id(context_id.as_bytes());
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        Ok(response.get()?.get_in_flight())
    }

    // =========================================================================
    // LLM operations
    // =========================================================================

    /// Send a prompt to the server-side LLM
    ///
    /// Returns a prompt ID that can be used to track the response.
    /// The response will be streamed via block events if subscribed.
    #[tracing::instrument(skip(self, content), name = "rpc_client.prompt")]
    pub async fn prompt(
        &self,
        content: &str,
        context_id: ContextId,
    ) -> Result<String, RpcError> {
        self.prompt_with_source(content, context_id, None).await
    }

    pub async fn prompt_with_source(
        &self,
        content: &str,
        context_id: ContextId,
        input_source: Option<&str>,
    ) -> Result<String, RpcError> {
        let mut request = self.kernel.prompt_request();
        {
            let mut req = request.get().init_request();
            req.set_content(content);
            req.set_context_id(context_id.as_bytes());
            if let Some(src) = input_source.map(str::trim).filter(|s| !s.is_empty()) {
                req.set_input_source(src);
            }
        }
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        Ok(response.get()?.get_prompt_id()?.to_string()?)
    }

    /// Subscribe to block events (for LLM streaming updates)
    ///
    /// The callback will receive block insertions, edits, and other events.
    #[tracing::instrument(skip(self, callback), name = "rpc_client.subscribe_blocks")]
    pub async fn subscribe_blocks(
        &self,
        callback: crate::kaijutsu_capnp::block_events::Client,
    ) -> Result<(), RpcError> {
        let mut request = self.kernel.subscribe_blocks_request();
        request.get().set_callback(callback);
        request.send().promise.await?;
        Ok(())
    }

    /// Subscribe to one context's change feed.
    ///
    /// Subscribe **before** fetching a snapshot with [`Self::get_blocks_versioned`],
    /// buffer what arrives meanwhile, and let [`ContextMirror`](crate::ContextMirror)
    /// reconcile the overlap. Drop the observer capability (or call
    /// `ActorHandle::unsubscribe_context`) to end the feed.
    #[tracing::instrument(skip(self, observer), name = "rpc_client.subscribe_context")]
    pub async fn subscribe_context(
        &self,
        context_id: ContextId,
        observer: crate::kaijutsu_capnp::context_observer::Client,
    ) -> Result<(), RpcError> {
        let mut request = self.kernel.subscribe_context_request();
        {
            let mut params = request.get();
            params.set_context_id(context_id.as_bytes());
            params.set_observer(observer);
        }
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        request.send().promise.await?;
        Ok(())
    }

    /// Subscribe to block events with server-side filtering.
    ///
    /// `instance` is the client's stable per-session UUID. The server uses
    /// `(principal, instance)` as a dedupe key — a new subscribe from the
    /// same instance replaces the prior live subscription instead of stacking.
    /// Passing an empty string disables instance-based dedupe (older callers).
    #[tracing::instrument(
        skip(self, callback, filter),
        name = "rpc_client.subscribe_blocks_filtered"
    )]
    pub async fn subscribe_blocks_filtered(
        &self,
        callback: crate::kaijutsu_capnp::block_events::Client,
        filter: &kaijutsu_types::BlockEventFilter,
        instance: &str,
    ) -> Result<(), RpcError> {
        let mut request = self.kernel.subscribe_blocks_filtered_request();
        {
            let mut params = request.get();
            params.set_callback(callback);
            let mut fb = params.reborrow().init_filter();
            set_block_event_filter_builder(&mut fb, filter);
            params.set_instance(instance);
        }
        request.send().promise.await?;
        Ok(())
    }

    // In-app editor sessions (vi builtin)

    /// Open an editor session on `path`, binding to the kernel block that owns its
    /// text. Returns the initial state (carrying the new session id).
    #[tracing::instrument(skip(self), name = "rpc_client.editor_open")]
    pub async fn editor_open(&self, path: &str) -> Result<EditorState, RpcError> {
        let mut request = self.kernel.editor_open_request();
        request.get().set_path(path);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        parse_editor_state(response.get()?.get_state()?)
    }

    /// Feed vim-notation keys to an open session; returns the new state.
    /// A caller that writes a system clipboard wants
    /// [`editor_keys_reply`](Self::editor_keys_reply).
    pub async fn editor_keys(&self, session_id: u64, keys: &str) -> Result<EditorState, RpcError> {
        Ok(self.editor_keys_reply(session_id, keys).await?.state)
    }

    /// Feed vim-notation keys to an open session; returns the new state and
    /// the text the keys yanked, if they did.
    #[tracing::instrument(skip(self), name = "rpc_client.editor_keys")]
    pub async fn editor_keys_reply(&self, session_id: u64, keys: &str) -> Result<EditorKeysReply, RpcError> {
        let mut request = self.kernel.editor_keys_request();
        request.get().set_session_id(session_id);
        request.get().set_keys(keys);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let response = response.get()?;
        Ok(EditorKeysReply {
            state: parse_editor_state(response.get_state()?)?,
            yank: parse_editor_yank(&response)?,
        })
    }

    /// Insert `text` at the cursor (raw paste, not key tokens). Refuses while `:` command line is open.
    #[tracing::instrument(skip(self), name = "rpc_client.editor_insert")]
    pub async fn editor_insert(&self, session_id: u64, text: &str) -> Result<EditorState, RpcError> {
        let mut request = self.kernel.editor_insert_request();
        request.get().set_session_id(session_id);
        request.get().set_text(text);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        parse_editor_state(response.get()?.get_state()?)
    }

    /// Send local editor register writes to the kernel; broadcast to other connections only.
    #[tracing::instrument(skip(self, writes), name = "rpc_client.registers_put")]
    pub async fn registers_put(&self, writes: &[kaijutsu_types::editor::RegisterWrite]) -> Result<(), RpcError> {
        let mut request = self.kernel.registers_put_request();
        {
            let mut list = request.get().init_writes(writes.len() as u32);
            for (i, write) in writes.iter().enumerate() {
                set_register_write(list.reborrow().get(i as u32), write);
            }
        }
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        request.send().promise.await?;
        Ok(())
    }

    /// The caller's text registers as the kernel holds them; an empty
    /// register is left out.
    #[tracing::instrument(skip(self), name = "rpc_client.registers_get")]
    pub async fn registers_get(&self) -> Result<Vec<kaijutsu_types::editor::RegisterText>, RpcError> {
        let mut request = self.kernel.registers_get_request();
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        response
            .get()?
            .get_cells()?
            .iter()
            .map(|cell| {
                let name = cell.get_name()?.to_string()?;
                let mut chars = name.chars();
                let (Some(name), None) = (chars.next(), chars.next()) else {
                    return Err(RpcError::ServerError(format!("a register cell names {name:?}, not one character")));
                };
                Ok(kaijutsu_types::editor::RegisterText {
                    name,
                    text: cell.get_text()?.to_string()?,
                    shape: parse_register_shape(cell.get_shape()?),
                })
            })
            .collect()
    }

    /// Read the current state of an open session.
    #[tracing::instrument(skip(self), name = "rpc_client.editor_state")]
    pub async fn editor_state(&self, session_id: u64) -> Result<EditorState, RpcError> {
        let mut request = self.kernel.editor_state_request();
        request.get().set_session_id(session_id);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        parse_editor_state(response.get()?.get_state()?)
    }

    /// `ZZ` — checkpoint the session's buffer as saved; returns the clean state.
    #[tracing::instrument(skip(self), name = "rpc_client.editor_save")]
    pub async fn editor_save(&self, session_id: u64) -> Result<EditorState, RpcError> {
        let mut request = self.kernel.editor_save_request();
        request.get().set_session_id(session_id);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        parse_editor_state(response.get()?.get_state()?)
    }

    /// `ZQ` — roll the block back to the session's checkpoint and close it.
    #[tracing::instrument(skip(self), name = "rpc_client.editor_quit")]
    pub async fn editor_quit(&self, session_id: u64) -> Result<(), RpcError> {
        let mut request = self.kernel.editor_quit_request();
        request.get().set_session_id(session_id);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        request.send().promise.await?;
        Ok(())
    }

    /// Subscribe to editor-session state pushes (the in-app vi editor channel).
    /// The server streams `EditorState` changes (and future remote merges) to
    /// `callback` until the connection drops.
    #[tracing::instrument(skip(self, callback), name = "rpc_client.subscribe_editor")]
    pub async fn subscribe_editor(
        &self,
        callback: crate::kaijutsu_capnp::editor_events::Client,
    ) -> Result<(), RpcError> {
        let mut request = self.kernel.subscribe_editor_request();
        request.get().set_callback(callback);
        request.send().promise.await?;
        Ok(())
    }

    /// Subscribe to kernel-wide turn-outcome pushes (completed or failed) until disconnect.
    #[tracing::instrument(skip(self, callback), name = "rpc_client.subscribe_turn_events")]
    pub async fn subscribe_turn_events(
        &self,
        callback: crate::kaijutsu_capnp::turn_events::Client,
    ) -> Result<(), RpcError> {
        let mut request = self.kernel.subscribe_turn_events_request();
        request.get().set_callback(callback);
        request.send().promise.await?;
        Ok(())
    }

    // =========================================================================
    // MCP Tool operations
    // =========================================================================

    /// Get schemas for all registered kernel tools.
    #[tracing::instrument(skip(self), name = "rpc_client.get_tool_schemas")]
    pub async fn get_tool_schemas(&self) -> Result<Vec<ToolSchema>, RpcError> {
        let mut request = self.kernel.get_tool_schemas_request();
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let schemas = response.get()?.get_schemas()?;

        let mut result = Vec::with_capacity(schemas.len() as usize);
        for i in 0..schemas.len() {
            let s = schemas.get(i);
            result.push(ToolSchema {
                name: s.get_name()?.to_string()?,
                description: s.get_description()?.to_string()?,
                category: s.get_category()?.to_string()?,
                input_schema: s.get_input_schema()?.to_string()?,
            });
        }
        Ok(result)
    }

    // =========================================================================
    // MCP Resource operations (push-first with caching)
    // =========================================================================

    /// List resources from an MCP server
    ///
    /// Returns a list of resources available from the specified server.
    /// Results may be cached on the server for efficiency.
    #[tracing::instrument(skip(self), name = "rpc_client.list_mcp_resources")]
    pub async fn list_mcp_resources(&self, server: &str) -> Result<Vec<McpResource>, RpcError> {
        let mut request = self.kernel.list_mcp_resources_request();
        request.get().set_server(server);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let resources = response.get()?.get_resources()?;

        let mut result = Vec::with_capacity(resources.len() as usize);
        for r in resources.iter() {
            result.push(McpResource {
                uri: r.get_uri()?.to_string()?,
                name: r.get_name()?.to_string()?,
                description: if r.get_has_description() {
                    Some(r.get_description()?.to_string()?)
                } else {
                    None
                },
                mime_type: if r.get_has_mime_type() {
                    Some(r.get_mime_type()?.to_string()?)
                } else {
                    None
                },
            });
        }
        Ok(result)
    }

    /// Subscribe to MCP resource events.
    ///
    /// `instance` is the client's stable per-session UUID — see
    /// `subscribe_blocks_filtered` for dedupe semantics.
    #[tracing::instrument(skip(self, callback), name = "rpc_client.subscribe_mcp_resources")]
    pub async fn subscribe_mcp_resources(
        &self,
        callback: crate::kaijutsu_capnp::resource_events::Client,
        instance: &str,
    ) -> Result<(), RpcError> {
        let mut request = self.kernel.subscribe_mcp_resources_request();
        {
            let mut params = request.get();
            params.set_callback(callback);
            params.set_instance(instance);
        }
        request.send().promise.await?;
        Ok(())
    }

    /// Subscribe to MCP elicitation requests.
    ///
    /// `instance` is the client's stable per-session UUID — see
    /// `subscribe_blocks_filtered` for dedupe semantics. Elicitation
    /// subscriptions are per-connection on the server today, so dedupe is
    /// a no-op there; the parameter exists for protocol uniformity.
    #[tracing::instrument(skip(self, callback), name = "rpc_client.subscribe_mcp_elicitations")]
    pub async fn subscribe_mcp_elicitations(
        &self,
        callback: crate::kaijutsu_capnp::elicitation_events::Client,
        instance: &str,
    ) -> Result<(), RpcError> {
        let mut request = self.kernel.subscribe_mcp_elicitations_request();
        {
            let mut params = request.get();
            params.set_callback(callback);
            params.set_instance(instance);
        }
        request.send().promise.await?;
        Ok(())
    }

    /// Subscribe to the kernel-wide ledger push: every ask that changed
    /// after `since_generation`, then each later change. Pass the generation
    /// a [`Self::list_asks`] returned so nothing between the two is lost.
    /// See [`crate::subscriptions::ledger_events_channel`] for building the
    /// callback client.
    #[tracing::instrument(skip(self, callback), name = "rpc_client.subscribe_ledger_events")]
    pub async fn subscribe_ledger_events(
        &self,
        callback: crate::kaijutsu_capnp::ledger_events::Client,
        since_generation: i64,
    ) -> Result<(), RpcError> {
        let mut request = self.kernel.subscribe_ledger_events_request();
        request.get().set_callback(callback);
        request.get().set_since_generation(since_generation);
        request.send().promise.await?;
        Ok(())
    }

    /// Asks matching `filter`, with the generation they were read at. No
    /// context: the ledger is kernel-wide.
    #[tracing::instrument(skip(self), name = "rpc_client.list_asks")]
    pub async fn list_asks(&self, filter: &kaijutsu_types::AskFilter) -> Result<AskListing, RpcError> {
        let mut request = self.kernel.list_asks_request();
        crate::ledger_wire::set_ask_filter(request.get().init_filter(), filter);
        set_trace(request.get().init_trace());
        let response = request.send().promise.await?;
        let r = response.get()?;
        Ok(AskListing {
            generation: r.get_generation(),
            asks: crate::ledger_wire::ask_summaries(r.get_asks()?)?,
            total: r.get_total(),
        })
    }

    /// The owner's console assist state. On demand only: this is never part
    /// of connecting, subscribing or reconnecting, because a kernel without
    /// the method answers `Unimplemented`, which a retrying path would loop on.
    #[tracing::instrument(skip(self), name = "rpc_client.console_assist_status")]
    pub async fn console_assist_status(
        &self,
        console: kaijutsu_types::ContextId,
    ) -> Result<crate::console_assist::AssistState, crate::console_assist::AssistCallError> {
        use crate::console_assist as assist;
        let mut request = self.kernel.console_assist_status_request();
        request.get().set_console_ctx(console.as_bytes());
        set_trace(request.get().init_trace());
        let response = request.send().promise.await.map_err(assist::send_error)?;
        response
            .get()
            .and_then(|r| r.get_state())
            .map_err(RpcError::from)
            .and_then(assist::read_state)
            .map_err(assist::decode_error)
    }

    /// Start one assisted turn with `text`. See [`Self::console_assist_status`].
    #[tracing::instrument(skip(self, text), name = "rpc_client.console_assist_submit")]
    pub async fn console_assist_submit(
        &self,
        console: kaijutsu_types::ContextId,
        text: &str,
    ) -> Result<crate::console_assist::Answer<crate::console_assist::Submitted>, crate::console_assist::AssistCallError> {
        use crate::console_assist as assist;
        let mut request = self.kernel.console_assist_submit_request();
        request.get().set_console_ctx(console.as_bytes());
        request.get().set_text(text);
        set_trace(request.get().init_trace());
        let response = request.send().promise.await.map_err(assist::send_error)?;
        response
            .get()
            .and_then(|r| r.get_result())
            .map_err(RpcError::from)
            .and_then(assist::read_submit)
            .map_err(assist::decode_error)
    }

    /// Allow or deny the proposal `ask_id`. See [`Self::console_assist_status`].
    #[tracing::instrument(skip(self), name = "rpc_client.console_assist_decide")]
    pub async fn console_assist_decide(
        &self,
        ask_id: &str,
        allow: bool,
    ) -> Result<crate::console_assist::Answer<crate::console_assist::Decided>, crate::console_assist::AssistCallError> {
        use crate::console_assist as assist;
        let mut request = self.kernel.console_assist_decide_request();
        request.get().set_ask_id(ask_id);
        request.get().set_allow(allow);
        set_trace(request.get().init_trace());
        let response = request.send().promise.await.map_err(assist::send_error)?;
        response
            .get()
            .and_then(|r| r.get_result())
            .map_err(RpcError::from)
            .and_then(assist::read_decide)
            .map_err(assist::decode_error)
    }

    /// Stop the assist and abandon its undecided proposals. See
    /// [`Self::console_assist_status`].
    #[tracing::instrument(skip(self), name = "rpc_client.console_assist_stop")]
    pub async fn console_assist_stop(
        &self,
        console: kaijutsu_types::ContextId,
    ) -> Result<crate::console_assist::Answer<crate::console_assist::Stopped>, crate::console_assist::AssistCallError> {
        use crate::console_assist as assist;
        let mut request = self.kernel.console_assist_stop_request();
        request.get().set_console_ctx(console.as_bytes());
        set_trace(request.get().init_trace());
        let response = request.send().promise.await.map_err(assist::send_error)?;
        response
            .get()
            .and_then(|r| r.get_result())
            .map_err(RpcError::from)
            .and_then(assist::read_stop)
            .map_err(assist::decode_error)
    }

    /// One ask's full record, or `None` when no such ask exists.
    #[tracing::instrument(skip(self), name = "rpc_client.get_ask")]
    pub async fn get_ask(&self, request_id: &str) -> Result<Option<kaijutsu_types::AskDetail>, RpcError> {
        let mut request = self.kernel.get_ask_request();
        request.get().set_request_id(request_id);
        set_trace(request.get().init_trace());
        let response = request.send().promise.await?;
        let r = response.get()?;
        if r.has_ask() { Ok(Some(crate::ledger_wire::ask_detail(r.get_ask()?)?)) } else { Ok(None) }
    }

    /// Answer an ask as this connection's principal. The answer is recorded
    /// in the ledger; no block is authored. The inner `Err` is the ledger
    /// declining the answer, not a transport fault.
    #[tracing::instrument(skip(self), name = "rpc_client.decide_ask")]
    pub async fn decide_ask(
        &self,
        request_id: &str,
        verdict: kaijutsu_types::AskVerdict,
        remember: Option<kaijutsu_types::Remember>,
    ) -> Result<AskAnswer, RpcError> {
        let mut request = self.kernel.decide_ask_request();
        request.get().set_request_id(request_id);
        request.get().set_verdict(crate::ledger_wire::wire_verdict(verdict));
        if let Some(remember) = remember {
            crate::ledger_wire::set_remember(request.get().init_remember(), remember);
        }
        set_trace(request.get().init_trace());
        let response = request.send().promise.await?;
        crate::ledger_wire::answer_outcome(response.get()?.get_outcome()?)
    }

    /// Reassign a pending ask to `to`, or to the next responsible character
    /// above its reviewer when `to` is `None`. Naming yourself takes it over.
    #[tracing::instrument(skip(self), name = "rpc_client.escalate_ask")]
    pub async fn escalate_ask(&self, request_id: &str, to: Option<PrincipalId>) -> Result<AskAnswer, RpcError> {
        let mut request = self.kernel.escalate_ask_request();
        request.get().set_request_id(request_id);
        if let Some(to) = to {
            request.get().set_to(to.as_bytes());
        }
        set_trace(request.get().init_trace());
        let response = request.send().promise.await?;
        crate::ledger_wire::answer_outcome(response.get()?.get_outcome()?)
    }

    // =========================================================================
    // Kernel-hosted kaish REPL sessions (Ctrl+Z)
    // =========================================================================

    #[tracing::instrument(skip(self), name = "rpc_client.repl_attach")]
    pub async fn repl_attach(
        &self,
        context_id: ContextId,
        client_label: &str,
    ) -> Result<ReplSnapshot, RpcError> {
        let mut request = self.kernel.repl_attach_request();
        request.get().set_context_id(context_id.as_bytes());
        request.get().set_client_label(client_label);
        set_trace(request.get().init_trace());
        let response = request.send().promise.await?;
        read_repl_snapshot(response.get()?.get_snapshot()?)
    }

    #[tracing::instrument(skip(self, code), name = "rpc_client.repl_exec")]
    pub async fn repl_exec(&self, repl_id: u64, code: &str) -> Result<ReplExecReply, RpcError> {
        let mut request = self.kernel.repl_exec_request();
        request.get().set_repl_id(repl_id);
        request.get().set_code(code);
        set_trace(request.get().init_trace());
        let response = request.send().promise.await?;
        let r = response.get()?.get_reply()?;
        Ok(ReplExecReply {
            entry: read_repl_entry(r.get_entry()?)?,
            cwd: r.get_cwd()?.to_str()?.to_owned(),
            jobs: read_repl_jobs(r.get_jobs()?)?,
            resume_client: r.get_resume_client(),
            host_suspend: r.get_host_suspend(),
        })
    }

    #[tracing::instrument(skip(self), name = "rpc_client.repl_interrupt")]
    pub async fn repl_interrupt(&self, repl_id: u64) -> Result<bool, RpcError> {
        let mut request = self.kernel.repl_interrupt_request();
        request.get().set_repl_id(repl_id);
        set_trace(request.get().init_trace());
        let response = request.send().promise.await?;
        Ok(response.get()?.get_interrupted())
    }

    #[tracing::instrument(skip(self), name = "rpc_client.repl_reset")]
    pub async fn repl_reset(&self, repl_id: u64) -> Result<ReplSnapshot, RpcError> {
        let mut request = self.kernel.repl_reset_request();
        request.get().set_repl_id(repl_id);
        set_trace(request.get().init_trace());
        let response = request.send().promise.await?;
        read_repl_snapshot(response.get()?.get_snapshot()?)
    }

    // =========================================================================
    // Timeline / Fork operations
    // =========================================================================

    /// Get document history (version snapshots).
    ///
    /// Returns a list of version snapshots for timeline navigation.
    #[tracing::instrument(skip(self), name = "rpc_client.get_context_history")]
    pub async fn get_context_history(
        &self,
        context_id: ContextId,
        limit: u32,
    ) -> Result<Vec<VersionSnapshot>, RpcError> {
        let mut request = self.kernel.get_context_history_request();
        {
            let mut params = request.get();
            params.set_context_id(context_id.as_bytes());
            params.set_limit(limit);
        }
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let snapshots = response.get()?.get_snapshots()?;

        let mut result = Vec::with_capacity(snapshots.len() as usize);
        for snap in snapshots.iter() {
            result.push(VersionSnapshot {
                version: snap.get_version(),
                timestamp: snap.get_timestamp(),
                block_count: snap.get_block_count(),
                change_kind: match snap.get_change_kind()? {
                    crate::kaijutsu_capnp::ChangeKind::BlockAdded => "block_added".to_string(),
                    crate::kaijutsu_capnp::ChangeKind::BlockDeleted => "block_deleted".to_string(),
                    crate::kaijutsu_capnp::ChangeKind::Edit => "edit".to_string(),
                    crate::kaijutsu_capnp::ChangeKind::StatusChange => "status_change".to_string(),
                },
            });
        }
        Ok(result)
    }

    // ========================================================================
    // Drift: Cross-Context Communication
    // ========================================================================

    /// Get this kernel's context ID and label.
    #[tracing::instrument(skip(self), name = "rpc_client.get_context_id")]
    pub async fn get_context_id(&self) -> Result<(ContextId, String), RpcError> {
        let mut request = self.kernel.get_context_id_request();
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let reader = response.get()?;
        let id = parse_context_id(reader.get_id()?)?;
        let label = reader.get_label()?.to_string()?;
        Ok((id, label))
    }

    /// View the drift staging queue.
    #[tracing::instrument(skip(self), name = "rpc_client.drift_queue")]
    pub async fn drift_queue(&self) -> Result<Vec<StagedDriftInfo>, RpcError> {
        let request = self.kernel.drift_queue_request();
        let response = request.send().promise.await?;
        let staged = response.get()?.get_staged()?;

        let mut result = Vec::with_capacity(staged.len() as usize);
        for entry in staged.iter() {
            let dk = match entry.get_drift_kind()? {
                crate::kaijutsu_capnp::DriftKind::Push => DriftKind::Push,
                crate::kaijutsu_capnp::DriftKind::Pull => DriftKind::Pull,
                crate::kaijutsu_capnp::DriftKind::Merge => DriftKind::Merge,
                crate::kaijutsu_capnp::DriftKind::Distill => DriftKind::Distill,
                crate::kaijutsu_capnp::DriftKind::Notification => DriftKind::Notification,
                crate::kaijutsu_capnp::DriftKind::Fork => DriftKind::Fork,
            };
            result.push(StagedDriftInfo {
                id: entry.get_id(),
                source_ctx: parse_context_id(entry.get_source_ctx()?)?,
                target_ctx: parse_context_id(entry.get_target_ctx()?)?,
                content: entry.get_content()?.to_string()?,
                source_model: entry.get_source_model()?.to_string()?,
                drift_kind: dk,
                created_at: entry.get_created_at(),
            });
        }
        Ok(result)
    }

    /// Cancel a staged drift.
    #[tracing::instrument(skip(self), name = "rpc_client.drift_cancel")]
    pub async fn drift_cancel(&self, staged_id: u64) -> Result<bool, RpcError> {
        let mut request = self.kernel.drift_cancel_request();
        request.get().set_staged_id(staged_id);
        let response = request.send().promise.await?;
        Ok(response.get()?.get_success())
    }

    /// Rename a context's human-friendly label.
    #[tracing::instrument(skip(self), name = "rpc_client.rename_context")]
    pub async fn rename_context(&self, context_id: ContextId, label: &str) -> Result<(), RpcError> {
        let mut request = self.kernel.rename_context_request();
        request.get().set_context_id(context_id.as_bytes());
        request.get().set_label(label);
        request.send().promise.await?;
        Ok(())
    }

    /// Author one block over RPC — no separate replication step required.
    /// See [`AuthorBlock`] for the field meanings; the reservation/flow
    /// split is documented on the schema.
    #[tracing::instrument(skip(self, req), name = "rpc_client.author_block")]
    pub async fn author_block(&self, req: &AuthorBlock) -> Result<BlockId, RpcError> {
        let mut request = self.kernel.author_block_request();
        {
            let mut b = request.get();
            b.set_context_id(req.context_id.as_bytes());
            b.set_principal_id(req.principal_id.as_bytes());
            b.set_role(role_to_capnp(req.role));
            b.set_kind(block_kind_to_capnp(req.kind));
            b.set_status(status_to_capnp(req.status));
            b.set_content(&req.content);
            b.set_content_type(req.content_type.as_deref().unwrap_or(""));
            b.set_tool_name(req.tool_name.as_deref().unwrap_or(""));
            let tool_input = req
                .tool_input
                .as_ref()
                .map(|v| v.to_string())
                .unwrap_or_default();
            b.set_tool_input(&tool_input);
            b.set_has_tool_kind(req.tool_kind.is_some());
            if let Some(tk) = req.tool_kind {
                b.set_tool_kind(tool_kind_to_capnp(tk));
            }
            b.set_has_parent_id(req.parent_id.is_some());
            if let Some(ref id) = req.parent_id {
                let mut p = b.reborrow().init_parent_id();
                p.set_context_id(id.context_id.as_bytes());
                p.set_principal_id(id.principal_id.as_bytes());
                p.set_seq(id.seq);
            }
            b.set_has_after_id(req.after_id.is_some());
            if let Some(ref id) = req.after_id {
                let mut a = b.reborrow().init_after_id();
                a.set_context_id(id.context_id.as_bytes());
                a.set_principal_id(id.principal_id.as_bytes());
                a.set_seq(id.seq);
            }
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = b.init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let reader = response.get()?;
        let err = reader.get_error()?.to_str().unwrap_or("");
        if !err.is_empty() {
            return Err(RpcError::ServerError(err.to_string()));
        }
        let id = reader.get_block_id()?;
        Ok(BlockId {
            context_id: ContextId::try_from_slice(id.get_context_id()?)
                .ok_or_else(|| RpcError::ServerError("invalid context_id".into()))?,
            principal_id: PrincipalId::try_from_slice(id.get_principal_id()?)
                .ok_or_else(|| RpcError::ServerError("invalid principal_id".into()))?,
            seq: id.get_seq(),
        })
    }

    /// Move an already-authored block to a terminal state — the flow half of
    /// reserve-then-flow.
    #[tracing::instrument(skip(self), name = "rpc_client.complete_block")]
    pub async fn complete_block(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        status: Status,
        is_error: bool,
        exit_code: Option<i32>,
    ) -> Result<(), RpcError> {
        let mut request = self.kernel.complete_block_request();
        {
            let mut b = request.get();
            b.set_context_id(context_id.as_bytes());
            b.set_status(status_to_capnp(status));
            b.set_is_error(is_error);
            b.set_has_exit_code(exit_code.is_some());
            b.set_exit_code(exit_code.unwrap_or(0));
            {
                let mut id = b.reborrow().init_block_id();
                id.set_context_id(block_id.context_id.as_bytes());
                id.set_principal_id(block_id.principal_id.as_bytes());
                id.set_seq(block_id.seq);
            }
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = b.init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let reader = response.get()?;
        if reader.get_success() {
            Ok(())
        } else {
            let msg = reader.get_error()?.to_str().unwrap_or("complete_block failed");
            Err(RpcError::ServerError(msg.to_string()))
        }
    }

    /// Read a kernel-owned config file's content (e.g. `theme.toml`). The kernel
    /// is the sole owner; this is how out-of-kernel surfaces (the app) read
    /// config without touching a host file. Returns the content on success or a
    /// `ServerError` carrying the kernel's message.
    #[tracing::instrument(skip(self), name = "rpc_client.get_config")]
    pub async fn get_config(&self, path: &str) -> Result<String, RpcError> {
        let mut request = self.kernel.get_config_request();
        request.get().set_path(path);
        let response = request.send().promise.await?;
        let reader = response.get()?;
        let error = reader.get_error()?.to_str().unwrap_or("");
        if !error.is_empty() {
            return Err(RpcError::ServerError(error.to_string()));
        }
        Ok(reader.get_content()?.to_string()?)
    }

    // =========================================================================
    // Context Interrupt
    // =========================================================================

    /// Interrupt a running LLM stream or shell jobs for a context.
    ///
    /// `immediate=false` → soft interrupt (stop after current tool turn).
    /// `immediate=true`  → hard interrupt (abort stream + kill kaish jobs).
    /// Returns `false` when the context has no active stream (no-op).
    #[tracing::instrument(skip(self), name = "rpc_client.interrupt_context")]
    pub async fn interrupt_context(
        &self,
        context_id: ContextId,
        immediate: bool,
    ) -> Result<bool, RpcError> {
        let mut request = self.kernel.interrupt_context_request();
        {
            let mut params = request.get();
            params.set_context_id(context_id.as_bytes());
            params.set_immediate(immediate);
        }
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        Ok(response.get()?.get_success())
    }

    /// List all presets for this kernel.
    pub async fn list_presets(&self) -> Result<Vec<PresetInfo>, RpcError> {
        let mut request = self.kernel.list_presets_request();
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let presets = response.get()?.get_presets()?;

        let mut result = Vec::with_capacity(presets.len() as usize);
        for p in presets.iter() {
            result.push(PresetInfo {
                id: p.get_id()?.to_vec(),
                label: p.get_label()?.to_string()?,
                description: p.get_description()?.to_string()?,
            });
        }
        Ok(result)
    }

    // =========================================================================
    // Peer roster and audio nodes
    // =========================================================================

    /// Announce this client on the kernel's roster. Presence only: the kernel
    /// never calls back. The `commands` capability the schema still carries is
    /// an empty server.
    #[tracing::instrument(skip(self, config), name = "rpc_client.attach_peer")]
    pub async fn attach_peer(
        &self,
        config: &crate::actor::PeerConfig,
    ) -> Result<crate::actor::PeerAttachResult, RpcError> {
        let commands_client: crate::kaijutsu_capnp::peer_commands::Client =
            capnp_rpc::new_client(NoPeerCommands);

        let mut request = self.kernel.attach_peer_request();
        {
            let mut cfg = request.get().init_config();
            cfg.set_nick(&config.nick);
            cfg.set_instance(&config.instance);
            request.get().set_commands(commands_client);
        }

        let response = request.send().promise.await?;
        let info = response.get()?.get_info()?;
        Ok(crate::actor::PeerAttachResult {
            nick: info.get_nick()?.to_string()?,
        })
    }

    /// Register as the audio daemon for node `config.nick`, serving the
    /// kernel's requests on `audio_tx`. Use `std::sync::mpsc` so the receiver
    /// can be polled from any executor.
    #[tracing::instrument(skip(self, config, audio_tx), name = "rpc_client.attach_audio_node")]
    pub async fn attach_audio_node(
        &self,
        config: &crate::actor::PeerConfig,
        audio_tx: std::sync::mpsc::Sender<crate::actor::AudioNodeInvocation>,
    ) -> Result<crate::actor::PeerAttachResult, RpcError> {
        let commands_client: crate::kaijutsu_capnp::audio_node_commands::Client =
            capnp_rpc::new_client(AudioNodeCommandsImpl { tx: audio_tx });

        let mut request = self.kernel.attach_audio_node_request();
        {
            let mut p = request.get();
            p.set_node(&config.nick);
            p.set_instance(&config.instance);
            p.set_commands(commands_client);
        }

        let response = request.send().promise.await.map_err(|e| {
            if e.kind == capnp::ErrorKind::Unimplemented {
                RpcError::Other(
                    "this kernel is too old: it does not implement attachAudioNode; \
                     upgrade the kernel before running this audio daemon"
                        .to_string(),
                )
            } else {
                e.into()
            }
        })?;
        let info = response.get()?.get_info()?;
        Ok(crate::actor::PeerAttachResult {
            nick: info.get_nick()?.to_string()?,
        })
    }

    /// Dispatch the `attach_peer` or `attach_audio_node` a registration asks
    /// for; the actor replays it on every reconnect.
    pub async fn attach_registration(
        &self,
        config: &crate::actor::PeerConfig,
        audio_tx: Option<std::sync::mpsc::Sender<crate::actor::AudioNodeInvocation>>,
    ) -> Result<crate::actor::PeerAttachResult, RpcError> {
        match audio_tx {
            Some(tx) => self.attach_audio_node(config, tx).await,
            None => self.attach_peer(config).await,
        }
    }

    /// List all peers currently attached to this kernel.
    #[tracing::instrument(skip(self), name = "rpc_client.list_peers")]
    pub async fn list_peers(&self) -> Result<Vec<PeerInfo>, RpcError> {
        let request = self.kernel.list_peers_request();
        let response = request.send().promise.await?;
        let peers = response.get()?.get_peers()?;

        let mut result = Vec::with_capacity(peers.len() as usize);
        for p in peers.iter() {
            result.push(parse_peer_info(&p)?);
        }
        Ok(result)
    }

    // =========================================================================
    // Addressed Shell State / Shell Variable Introspection
    // =========================================================================

    /// Read the durable cwd of `context_id`, independent of this connection's
    /// currently joined context.
    #[tracing::instrument(skip(self), name = "rpc_client.get_context_cwd")]
    pub async fn get_context_cwd(&self, context_id: ContextId) -> Result<Option<String>, RpcError> {
        let mut request = self.kernel.get_context_cwd_request();
        request.get().set_context_id(context_id.as_bytes());
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let result = response.get()?;
        if result.get_found() {
            Ok(Some(result.get_path()?.to_string()?))
        } else {
            Ok(None)
        }
    }

    /// Validate and persist `path` as `context_id`'s durable cwd, independent
    /// of this connection's currently joined context.
    #[tracing::instrument(skip(self, path), name = "rpc_client.set_context_cwd")]
    pub async fn set_context_cwd(
        &self,
        context_id: ContextId,
        path: &str,
    ) -> Result<(), RpcError> {
        let mut request = self.kernel.set_context_cwd_request();
        request.get().set_context_id(context_id.as_bytes());
        request.get().set_path(path);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let result = response.get()?;
        if !result.get_success() {
            return Err(RpcError::ServerError(result.get_error()?.to_string()?));
        }
        Ok(())
    }

    /// Replace this connection's MCP servers for `context_id` with
    /// `servers`; an empty list withdraws them. Returns each server's broker
    /// instance id, or the kernel's refusal.
    pub async fn declare_context_mcp_servers(
        &self,
        context_id: ContextId,
        servers: &[ContextMcpServerDecl],
    ) -> Result<Result<Vec<String>, ContextMcpRefusal>, RpcError> {
        let mut request = self.kernel.declare_context_mcp_servers_request();
        request.get().set_context_id(context_id.as_bytes());
        {
            let mut list = request.get().init_servers(servers.len() as u32);
            for (i, server) in servers.iter().enumerate() {
                let mut entry = list.reborrow().get(i as u32);
                entry.set_name(&server.name);
                entry.set_command(&server.command);
                let mut args = entry.reborrow().init_args(server.args.len() as u32);
                for (j, arg) in server.args.iter().enumerate() {
                    args.set(j as u32, arg);
                }
                let mut env = entry.init_env(server.env.len() as u32);
                for (j, (name, value)) in server.env.iter().enumerate() {
                    let mut var = env.reborrow().get(j as u32);
                    var.set_name(name);
                    var.set_value(value);
                }
            }
        }
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let result = response.get()?;
        let error = result.get_error()?.to_string()?;
        if !error.is_empty() {
            return Ok(Err(ContextMcpRefusal { message: error, invalid: result.get_invalid() }));
        }
        let mut instances = Vec::new();
        for instance in result.get_instances()?.iter() {
            instances.push(instance?.to_string()?);
        }
        Ok(Ok(instances))
    }

    /// Run `argv`, authoring a tool-call/tool-result block pair — the
    /// ordinary path for a player's own command.
    #[tracing::instrument(skip(self, argv), name = "rpc_client.execute_kj")]
    pub async fn execute_kj(
        &self,
        context_id: ContextId,
        argv: &[String],
    ) -> Result<KjExecutionResult, RpcError> {
        self.execute_kj_impl(context_id, argv, false).await
    }

    /// Run `argv` authoring no blocks (for client bookkeeping only; `command_block_id` is `None`).
    #[tracing::instrument(skip(self, argv), name = "rpc_client.execute_kj_quiet")]
    pub async fn execute_kj_quiet(
        &self,
        context_id: ContextId,
        argv: &[String],
    ) -> Result<KjExecutionResult, RpcError> {
        self.execute_kj_impl(context_id, argv, true).await
    }

    async fn execute_kj_impl(
        &self,
        context_id: ContextId,
        argv: &[String],
        quiet: bool,
    ) -> Result<KjExecutionResult, RpcError> {
        let mut request = self.kernel.execute_kj_request();
        request.get().set_context_id(context_id.as_bytes());
        {
            let mut wire_argv = request.get().init_argv(argv.len() as u32);
            for (i, arg) in argv.iter().enumerate() {
                wire_argv.set(i as u32, arg);
            }
        }
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        request.get().set_quiet(quiet);
        let response = request.send().promise.await?;
        let result = match response.get()?.get_outcome()?.which()? {
            crate::kaijutsu_capnp::execute_kj_outcome::Ok(ok) => ok,
            crate::kaijutsu_capnp::execute_kj_outcome::Refused(r) => {
                return Err(RpcError::Refused(refusal_from_capnp(r?)?));
            }
        };
        let latch = if result.get_has_latch() {
            Some(KjLatch {
                command: result.get_latch_command()?.to_string()?,
                target: result.get_latch_target()?.to_string()?,
                message: result.get_latch_message()?.to_string()?,
            })
        } else { None };
        // Empty string = none; log malformed JSON rather than failing the call over a sideband field.
        let data_text = result.get_data()?.to_str()?;
        let data = if data_text.is_empty() {
            None
        } else {
            match serde_json::from_str::<serde_json::Value>(data_text) {
                Ok(v) => Some(v),
                Err(e) => {
                    log::error!("execute_kj: data did not parse as JSON: {e}");
                    None
                }
            }
        };
        let command_block_id = if result.get_has_command_block_id() {
            Some(parse_block_id(&result.get_command_block_id()?)?)
        } else {
            None
        };
        Ok(KjExecutionResult {
            exit_code: result.get_exit_code(),
            stdout: result.get_stdout()?.to_string()?,
            stderr: result.get_stderr()?.to_string()?,
            command_block_id,
            latch,
            data,
        })
    }

    #[tracing::instrument(skip(self), name = "rpc_client.get_kj_command_catalog")]
    pub async fn get_kj_command_catalog(
        &self,
        context_id: ContextId,
    ) -> Result<Vec<KjCommandInfo>, RpcError> {
        let mut request = self.kernel.get_kj_command_catalog_request();
        request.get().set_context_id(context_id.as_bytes());
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        response.get()?.get_commands()?.iter().map(|item| {
            Ok(KjCommandInfo {
                name: item.get_name()?.to_string()?,
                description: item.get_description()?.to_string()?,
                input_hint: item.get_input_hint()?.to_string()?,
                argv_prefix: item.get_argv_prefix()?.iter()
                    .map(|s| Ok(s?.to_string()?)).collect::<Result<Vec<_>, RpcError>>()?,
            })
        }).collect()
    }

    /// Get a shell variable by name.
    #[tracing::instrument(skip(self), name = "rpc_client.get_shell_var")]
    pub async fn get_shell_var(&self, name: &str) -> Result<(Option<ShellValue>, bool), RpcError> {
        let mut request = self.kernel.get_shell_var_request();
        request.get().set_name(name);
        let response = request.send().promise.await?;
        let result = response.get()?;
        let found = result.get_found();
        if found {
            let value = read_shell_value(result.get_value()?)?;
            Ok((Some(value), true))
        } else {
            Ok((None, false))
        }
    }

    /// Set a shell variable.
    #[tracing::instrument(skip(self, value), name = "rpc_client.set_shell_var")]
    pub async fn set_shell_var(&self, name: &str, value: &ShellValue) -> Result<(), RpcError> {
        let mut request = self.kernel.set_shell_var_request();
        request.get().set_name(name);
        write_shell_value(request.get().init_value(), value);
        let response = request.send().promise.await?;
        let result = response.get()?;
        if !result.get_success() {
            let error = result.get_error()?.to_str()?;
            if !error.is_empty() {
                return Err(RpcError::ServerError(error.to_string()));
            }
        }
        Ok(())
    }

    /// List all shell variables with their values.
    #[tracing::instrument(skip(self), name = "rpc_client.list_shell_vars")]
    pub async fn list_shell_vars(&self) -> Result<Vec<(String, ShellValue)>, RpcError> {
        let request = self.kernel.list_shell_vars_request();
        let response = request.send().promise.await?;
        let vars = response.get()?.get_vars()?;

        let mut result = Vec::with_capacity(vars.len() as usize);
        for var in vars.iter() {
            let name = var.get_name()?.to_string()?;
            let value = read_shell_value(var.get_value()?)?;
            result.push((name, value));
        }
        Ok(result)
    }

    // Per-client durable view state

    /// Record `context_id` as the last-viewed context for `client_id` (upsert).
    #[tracing::instrument(skip(self), name = "rpc_client.set_last_context")]
    pub async fn set_last_context(
        &self,
        client_id: &str,
        context_id: ContextId,
    ) -> Result<(), RpcError> {
        let mut request = self.kernel.set_last_context_request();
        request.get().set_client_id(client_id);
        request.get().set_context_id(context_id.to_string());
        request.send().promise.await?;
        Ok(())
    }

    /// Read back the last-viewed context for `client_id`, if any.
    #[tracing::instrument(skip(self), name = "rpc_client.get_client_view")]
    pub async fn get_client_view(&self, client_id: &str) -> Result<Option<ContextId>, RpcError> {
        let mut request = self.kernel.get_client_view_request();
        request.get().set_client_id(client_id);
        let response = request.send().promise.await?;
        let result = response.get()?;
        if !result.get_found() {
            return Ok(None);
        }
        let context_id_str = result.get_context_id()?.to_str()?;
        let context_id = ContextId::parse(context_id_str)
            .map_err(|e| RpcError::ServerError(format!("invalid context id: {}", e)))?;
        Ok(Some(context_id))
    }

    // =========================================================================
    // Input Document (draft block, one per context/principal)
    // =========================================================================

    /// High-level edit on the input document: insert text at position, delete characters.
    ///
    /// Returns the acknowledged version.
    #[tracing::instrument(skip(self, insert), name = "rpc_client.edit_input")]
    pub async fn edit_input(
        &self,
        context_id: ContextId,
        pos: u64,
        insert: &str,
        delete: u64,
    ) -> Result<u64, RpcError> {
        let mut request = self.kernel.edit_input_request();
        request.get().set_context_id(context_id.as_bytes());
        request.get().set_pos(pos);
        request.get().set_insert(insert);
        request.get().set_delete(delete);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        match response.get()?.get_outcome()?.which()? {
            crate::kaijutsu_capnp::edit_input_outcome::Ok(ack_version) => Ok(ack_version),
            crate::kaijutsu_capnp::edit_input_outcome::Refused(r) => {
                Err(RpcError::Refused(refusal_from_capnp(r?)?))
            }
        }
    }

    /// Get the full input document state for a context.
    ///
    /// The input document is an ordinary draft block (`Status::Draft`,
    /// ephemeral, one per (context, principal)) read off the per-context
    /// change feed — not a separate scratchpad. Returns the current content and
    /// version; `ops` is a legacy wire field kept for schema compatibility
    /// and carries no meaning today.
    #[tracing::instrument(skip(self), name = "rpc_client.get_input_state")]
    pub async fn get_input_state(&self, context_id: ContextId) -> Result<InputState, RpcError> {
        let mut request = self.kernel.get_input_state_request();
        request.get().set_context_id(context_id.as_bytes());
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let result = response.get()?;
        Ok(InputState {
            content: result.get_content()?.to_string()?,
            ops: result.get_ops().map(|d| d.to_vec()).unwrap_or_default(),
            version: result.get_version(),
        })
    }

    /// Submit the input document: snapshot to conversation block and clear.
    ///
    /// `is_shell` selects the routing mode (shell command vs chat prompt).
    /// Sends no edge — see [`Self::submit_input_with_edge`] for a client
    /// that can say what it had shown.
    #[tracing::instrument(skip(self), name = "rpc_client.submit_input")]
    pub async fn submit_input(
        &self,
        context_id: ContextId,
        is_shell: bool,
    ) -> Result<SubmitResult, RpcError> {
        self.submit_input_with_edge(context_id, is_shell, None)
            .await
    }

    /// Submit the input document, optionally attaching the client's edge of
    /// seen context (`None` when unknown).
    #[tracing::instrument(skip(self), name = "rpc_client.submit_input_with_edge")]
    pub async fn submit_input_with_edge(
        &self,
        context_id: ContextId,
        is_shell: bool,
        edge: Option<InputEdge>,
    ) -> Result<SubmitResult, RpcError> {
        let mut request = self.kernel.submit_input_request();
        request.get().set_context_id(context_id.as_bytes());
        request.get().set_mode(if is_shell {
            crate::kaijutsu_capnp::InputMode::Shell
        } else {
            crate::kaijutsu_capnp::InputMode::Chat
        });
        if let Some(edge) = edge {
            let mut e = request.get().init_edge();
            {
                let mut bid = e.reborrow().init_block_id();
                bid.set_context_id(edge.block.context_id.as_bytes());
                bid.set_principal_id(edge.block.principal_id.as_bytes());
                bid.set_seq(edge.block.seq);
            }
            if let Some(shown) = edge.shown {
                e.set_has_shown(true);
                e.set_shown(shown);
            }
        }
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        match response.get()?.get_outcome()?.which()? {
            crate::kaijutsu_capnp::submit_input_outcome::Ok(block_id) => Ok(SubmitResult {
                block_id: parse_block_id(&block_id?)?,
            }),
            crate::kaijutsu_capnp::submit_input_outcome::Refused(r) => {
                Err(RpcError::Refused(refusal_from_capnp(r?)?))
            }
        }
    }

    /// Commit a captured-MIDI batch (`MIDI_CAPTURE_MIME` JSON); the kernel quantizes it to the
    /// attached track's grid and returns the score-context block id.
    #[tracing::instrument(skip(self, payload), name = "rpc_client.commit_capture")]
    pub async fn commit_capture(
        &self,
        context_id: ContextId,
        mime: &str,
        payload: &[u8],
    ) -> Result<BlockId, RpcError> {
        let mut request = self.kernel.commit_capture_request();
        request.get().set_context_id(context_id.as_bytes());
        request.get().set_mime(mime);
        request.get().set_payload(payload);
        request.get().set_cas_hash("");
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        match response.get()?.get_outcome()?.which()? {
            crate::kaijutsu_capnp::commit_capture_outcome::Ok(block_id) => {
                parse_block_id(&block_id?)
            }
            crate::kaijutsu_capnp::commit_capture_outcome::Refused(r) => {
                Err(RpcError::Refused(refusal_from_capnp(r?)?))
            }
        }
    }

    /// Ship a local clock reference (~2 Hz); the kernel slaves the track when its clock is `modeled`.
    #[tracing::instrument(skip(self), name = "rpc_client.report_clock_estimate")]
    pub async fn report_clock_estimate(
        &self,
        context_id: ContextId,
        beat: f64,
        tempo_bps: f64,
        epoch_ns: u64,
        source: &str,
    ) -> Result<(), RpcError> {
        let mut request = self.kernel.report_clock_estimate_request();
        request.get().set_context_id(context_id.as_bytes());
        request.get().set_beat(beat);
        request.get().set_tempo_bps(tempo_bps);
        request.get().set_epoch_ns(epoch_ns);
        request.get().set_source(source);
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        request.send().promise.await?;
        Ok(())
    }

    /// Report a profile-matched MIDI device's presence (`present = false` on unplug). Not context-scoped.
    #[tracing::instrument(skip(self, ports), name = "rpc_client.report_midi_presence")]
    pub async fn report_midi_presence(
        &self,
        device: &str,
        present: bool,
        backend: &str,
        ports: &[(String, String)],
        epoch_ns: u64,
        sink_host: &str,
    ) -> Result<(), RpcError> {
        let mut request = self.kernel.report_midi_presence_request();
        {
            let mut p = request.get();
            p.set_device(device);
            p.set_present(present);
            p.set_backend(backend);
            p.set_epoch_ns(epoch_ns);
            // Provenance for display ("live on moltar"), not identity: the
            // kernel keys reaping on the connection this call rides.
            p.set_sink_host(sink_host);
            let mut list = p.init_ports(ports.len() as u32);
            for (i, (name, address)) in ports.iter().enumerate() {
                let mut entry = list.reborrow().get(i as u32);
                entry.set_name(name);
                entry.set_address(address);
            }
        }
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        request.send().promise.await?;
        Ok(())
    }

    /// Report an audio daemon's inventory JSON (projected at `/run/audio/<node-dir>/inventory.json`).
    #[tracing::instrument(skip(self, report), name = "rpc_client.report_audio_inventory")]
    pub async fn report_audio_inventory(
        &self,
        node: &str,
        revision: u64,
        observed_epoch_ns: u64,
        report: &[u8],
    ) -> Result<(), RpcError> {
        let mut request = self.kernel.report_audio_inventory_request();
        {
            let mut p = request.get();
            p.set_node(node);
            p.set_revision(revision);
            p.set_observed_epoch_ns(observed_epoch_ns);
            p.set_report(report);
        }
        request.send().promise.await?;
        Ok(())
    }

    /// Clear the input document for a context (discard draft).
    ///
    /// The server clears the draft block; there is no dedicated clear event —
    /// the change rides the ordinary block-event / change-feed stream like
    /// any other block deletion. Use this for Escape×3 (discard draft) —
    /// `submit_input` already clears internally.
    #[tracing::instrument(skip(self), name = "rpc_client.clear_input")]
    pub async fn clear_input(&self, context_id: ContextId) -> Result<(), RpcError> {
        let mut request = self.kernel.clear_input_request();
        request.get().set_context_id(context_id.as_bytes());
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        request.send().promise.await?;
        Ok(())
    }

    // VFS

    /// Recursive snapshot listing with kernel-clamped depth/cap and generation stamps.
    #[tracing::instrument(skip(self), name = "rpc_client.vfs_snapshot")]
    pub async fn vfs_snapshot(
        &self,
        path: &str,
        depth: u32,
        max_entries: u32,
    ) -> Result<SnapshotResult, RpcError> {
        let vfs_response = self.kernel.vfs_request().send().promise.await?;
        let vfs = vfs_response.get()?.get_vfs()?;

        let mut request = vfs.snapshot_request();
        {
            let mut p = request.get();
            p.set_path(path);
            p.set_depth(depth);
            p.set_max_entries(max_entries);
        }
        let response = request.send().promise.await?;
        let reader = response.get()?;
        let root = parse_snapshot_node(reader.get_root()?)?;
        Ok(SnapshotResult {
            root,
            generation: reader.get_generation(),
            truncated: reader.get_truncated(),
        })
    }

    /// Attributes only (compare `attr.generation` to skip redundant `vfs_read_all`).
    #[tracing::instrument(skip(self), name = "rpc_client.vfs_getattr")]
    pub async fn vfs_getattr(&self, path: &str) -> Result<FileAttr, RpcError> {
        let vfs_response = self.kernel.vfs_request().send().promise.await?;
        let vfs = vfs_response.get()?.get_vfs()?;

        let mut request = vfs.getattr_request();
        {
            let mut p = request.get();
            p.set_path(path);
        }
        let response = request.send().promise.await?;
        parse_file_attr(response.get()?.get_attr()?)
    }

    /// Read a whole VFS file in [`VFS_READ_CHUNK`] pieces, stopping on a zero-length read (EOF).
    #[tracing::instrument(skip(self), name = "rpc_client.vfs_read_all")]
    pub async fn vfs_read_all(&self, path: &str) -> Result<Vec<u8>, RpcError> {
        let vfs_response = self.kernel.vfs_request().send().promise.await?;
        let vfs = vfs_response.get()?.get_vfs()?;

        let mut out: Vec<u8> = Vec::new();
        loop {
            let mut request = vfs.read_request();
            {
                let mut p = request.get();
                p.set_path(path);
                p.set_offset(out.len() as u64);
                p.set_size(VFS_READ_CHUNK);
            }
            let response = request.send().promise.await?;
            let reply = response.get()?;
            // Check error before data: on refusal `data` is empty and would look like EOF.
            let kind = vfs_error_kind_from_capnp(reply.get_error()?);
            if let Some(kind) = kind {
                return Err(RpcError::Vfs {
                    kind,
                    path: path.to_owned(),
                });
            }
            let chunk = reply.get_data()?;
            if chunk.is_empty() {
                // Zero-length read is EOF (the VfsOps read contract). A SHORT
                // read is not: the next request just resumes at the advanced
                // offset.
                break;
            }
            out.extend_from_slice(chunk);
        }
        Ok(out)
    }

    /// Create a file at `path` (discards the returned `FileAttr`).
    #[tracing::instrument(skip(self), name = "rpc_client.vfs_create")]
    pub async fn vfs_create(&self, path: &str, mode: u32) -> Result<(), RpcError> {
        let vfs_response = self.kernel.vfs_request().send().promise.await?;
        let vfs = vfs_response.get()?.get_vfs()?;
        let mut request = vfs.create_request();
        {
            let mut p = request.get();
            p.set_path(path);
            p.set_mode(mode);
        }
        request.send().promise.await?;
        Ok(())
    }

    /// Write `data` to `path` at `offset`; returns bytes written.
    #[tracing::instrument(skip(self, data), name = "rpc_client.vfs_write")]
    pub async fn vfs_write(&self, path: &str, offset: u64, data: &[u8]) -> Result<u32, RpcError> {
        let vfs_response = self.kernel.vfs_request().send().promise.await?;
        let vfs = vfs_response.get()?.get_vfs()?;
        let mut request = vfs.write_request();
        {
            let mut p = request.get();
            p.set_path(path);
            p.set_offset(offset);
            p.set_data(data);
        }
        let response = request.send().promise.await?;
        Ok(response.get()?.get_written())
    }

    /// Subscribe to VFS activity digests (`interval_ms = 0` uses server default, floored below min).
    #[tracing::instrument(skip(self, callback), name = "rpc_client.subscribe_vfs_activity")]
    pub async fn subscribe_vfs_activity(
        &self,
        callback: crate::kaijutsu_capnp::vfs_activity_events::Client,
        interval_ms: u32,
    ) -> Result<(), RpcError> {
        let mut request = self.kernel.subscribe_vfs_activity_request();
        {
            let mut p = request.get();
            p.set_callback(callback);
            p.set_interval_ms(interval_ms);
        }
        request.send().promise.await?;
        Ok(())
    }
}

/// File type of a [`SnapshotNode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VfsFileType {
    File,
    Directory,
    Symlink,
}

/// Result of [`KernelHandle::vfs_getattr`]. `generation` is the coherence
/// primitive (`0` = unknown / no writes observed); `mtime_*` is display-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileAttr {
    pub size: u64,
    pub kind: VfsFileType,
    pub perm: u32,
    pub mtime_secs: u64,
    pub mtime_nanos: u32,
    pub nlink: u32,
    pub generation: u64,
}

/// Parse a capnp `FileAttr` reader into the owned client type.
fn parse_file_attr(
    reader: crate::kaijutsu_capnp::file_attr::Reader<'_>,
) -> Result<FileAttr, RpcError> {
    let kind = match reader.get_kind()? {
        crate::kaijutsu_capnp::FileType::File => VfsFileType::File,
        crate::kaijutsu_capnp::FileType::Directory => VfsFileType::Directory,
        crate::kaijutsu_capnp::FileType::Symlink => VfsFileType::Symlink,
    };
    Ok(FileAttr {
        size: reader.get_size(),
        kind,
        perm: reader.get_perm(),
        mtime_secs: reader.get_mtime_secs(),
        mtime_nanos: reader.get_mtime_nanos(),
        nlink: reader.get_nlink(),
        generation: reader.get_generation(),
    })
}

/// One node of a `Vfs.snapshot` reply — owned, recursive mirror of the wire
/// `SnapshotNode` struct. See `MountTable::snapshot`'s doc comment
/// (kaijutsu-kernel) for the full field semantics (generation policy,
/// `ignored` classification, truncation).
#[derive(Debug, Clone)]
pub struct SnapshotNode {
    pub name: String,
    pub kind: VfsFileType,
    pub size: u64,
    pub mtime_secs: u64,
    pub child_count: u32,
    pub ignored: bool,
    pub generation: u64,
    pub children: Vec<SnapshotNode>,
    pub truncated_here: bool,
    /// The walk was refused here (permission denied) — a fact about the
    /// tree, rendered as a seam; distinct from `truncated_here` (the
    /// walker's own budget cut).
    pub denied: bool,
}

/// Result of [`KernelHandle::vfs_snapshot`].
#[derive(Debug, Clone)]
pub struct SnapshotResult {
    pub root: SnapshotNode,
    /// Mirrors `root.generation` — a quick staleness check without reading
    /// into the node.
    pub generation: u64,
    /// `true` iff any node in the tree has `truncated_here` set.
    pub truncated: bool,
}

/// Recursively parse a capnp `SnapshotNode` reader into the owned client
/// type.
fn parse_snapshot_node(
    reader: crate::kaijutsu_capnp::snapshot_node::Reader<'_>,
) -> Result<SnapshotNode, RpcError> {
    let name = reader.get_name()?.to_string()?;
    let kind = match reader.get_kind()? {
        crate::kaijutsu_capnp::FileType::File => VfsFileType::File,
        crate::kaijutsu_capnp::FileType::Directory => VfsFileType::Directory,
        crate::kaijutsu_capnp::FileType::Symlink => VfsFileType::Symlink,
    };
    let mut children = Vec::new();
    for child in reader.get_children()?.iter() {
        children.push(parse_snapshot_node(child)?);
    }
    Ok(SnapshotNode {
        name,
        kind,
        size: reader.get_size(),
        mtime_secs: reader.get_mtime_secs(),
        child_count: reader.get_child_count(),
        ignored: reader.get_ignored(),
        generation: reader.get_generation(),
        children,
        truncated_here: reader.get_truncated_here(),
        denied: reader.get_denied(),
    })
}

/// One directory entry in a VFS activity digest tick.
/// `total` is an absolute monotonic count since kernel boot (safe across dropped ticks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VfsActivityEntry {
    pub path: String,
    pub total: u64,
    pub generation: u64,
}

/// Parse a capnp `VfsActivityEntry` reader into the owned client struct.
/// Shared by the push forwarder (`subscriptions.rs`).
pub(crate) fn parse_vfs_activity_entry(
    r: crate::kaijutsu_capnp::vfs_activity_entry::Reader<'_>,
) -> Result<VfsActivityEntry, RpcError> {
    Ok(VfsActivityEntry {
        path: r.get_path()?.to_string()?,
        total: r.get_total(),
        generation: r.get_generation(),
    })
}

/// Read a `ShellValue` from a Cap'n Proto reader.
fn read_shell_value(
    reader: crate::kaijutsu_capnp::shell_value::Reader<'_>,
) -> Result<ShellValue, RpcError> {
    use crate::kaijutsu_capnp::shell_value;
    match reader.which().map_err(|e| RpcError::Capnp(e.into()))? {
        shell_value::Null(()) => Ok(ShellValue::Null),
        shell_value::Bool(b) => Ok(ShellValue::Bool(b)),
        shell_value::Int(i) => Ok(ShellValue::Int(i)),
        shell_value::Float(f) => Ok(ShellValue::Float(f)),
        shell_value::String(s) => Ok(ShellValue::String(s?.to_string()?)),
        shell_value::Json(j) => {
            let json_str = j?.to_str()?;
            let parsed: serde_json::Value = serde_json::from_str(json_str)
                .map_err(|e| RpcError::ServerError(format!("invalid JSON: {}", e)))?;
            Ok(ShellValue::Json(parsed))
        }
        shell_value::Bytes(b) => Ok(ShellValue::Bytes(b?.to_vec())),
        // LEGACY: kaish 0.9 dropped Value::Blob; a `blob` only arrives from an
        // older peer and carries a path string, so surface it as a String.
        shell_value::Blob(b) => Ok(ShellValue::String(b?.to_string()?)),
    }
}

/// Write a `ShellValue` into a Cap'n Proto builder.
fn write_shell_value(
    mut builder: crate::kaijutsu_capnp::shell_value::Builder<'_>,
    value: &ShellValue,
) {
    match value {
        ShellValue::Null => builder.set_null(()),
        ShellValue::Bool(b) => builder.set_bool(*b),
        ShellValue::Int(i) => builder.set_int(*i),
        ShellValue::Float(f) => builder.set_float(*f),
        ShellValue::String(s) => builder.set_string(s),
        ShellValue::Json(j) => builder.set_json(serde_json::to_string(j).unwrap_or_default()),
        ShellValue::Bytes(b) => builder.set_bytes(b),
    }
}

// Block query builders

fn set_block_query_builder(
    mut builder: crate::kaijutsu_capnp::block_query::Builder<'_>,
    query: &BlockQuery,
) {
    match query {
        BlockQuery::All => builder.set_all(()),
        BlockQuery::ByIds(ids) => {
            let mut list = builder.init_by_ids(ids.len() as u32);
            for (i, id) in ids.iter().enumerate() {
                let mut b = list.reborrow().get(i as u32);
                set_block_id_builder(&mut b, id);
            }
        }
        BlockQuery::ByFilter(filter) => {
            let fb = builder.init_by_filter();
            set_block_filter_builder(fb, filter);
        }
    }
}

fn set_block_filter_builder(
    mut builder: crate::kaijutsu_capnp::block_filter::Builder<'_>,
    filter: &BlockFilter,
) {
    if !filter.kinds.is_empty() {
        builder.set_has_kinds(true);
        let mut list = builder.reborrow().init_kinds(filter.kinds.len() as u32);
        for (i, kind) in filter.kinds.iter().enumerate() {
            list.set(
                i as u32,
                match kind {
                    BlockKind::Text => crate::kaijutsu_capnp::BlockKind::Text,
                    BlockKind::Thinking => crate::kaijutsu_capnp::BlockKind::Thinking,
                    BlockKind::ToolCall => crate::kaijutsu_capnp::BlockKind::ToolCall,
                    BlockKind::ToolResult => crate::kaijutsu_capnp::BlockKind::ToolResult,
                    BlockKind::Drift => crate::kaijutsu_capnp::BlockKind::Drift,
                    BlockKind::File => crate::kaijutsu_capnp::BlockKind::File,
                    BlockKind::Error => crate::kaijutsu_capnp::BlockKind::Error,
                    BlockKind::Notification => crate::kaijutsu_capnp::BlockKind::Notification,
                    BlockKind::Resource => crate::kaijutsu_capnp::BlockKind::Resource,
                    BlockKind::Trace => crate::kaijutsu_capnp::BlockKind::Trace,
                    BlockKind::Task => crate::kaijutsu_capnp::BlockKind::Task,
                },
            );
        }
    }

    if !filter.roles.is_empty() {
        builder.set_has_roles(true);
        let mut list = builder.reborrow().init_roles(filter.roles.len() as u32);
        for (i, role) in filter.roles.iter().enumerate() {
            list.set(
                i as u32,
                match role {
                    Role::User => crate::kaijutsu_capnp::Role::User,
                    Role::Model => crate::kaijutsu_capnp::Role::Model,
                    Role::System => crate::kaijutsu_capnp::Role::System,
                    Role::Tool => crate::kaijutsu_capnp::Role::Tool,
                    Role::Asset => crate::kaijutsu_capnp::Role::Asset,
                },
            );
        }
    }

    if !filter.statuses.is_empty() {
        builder.set_has_statuses(true);
        let mut list = builder
            .reborrow()
            .init_statuses(filter.statuses.len() as u32);
        for (i, status) in filter.statuses.iter().enumerate() {
            list.set(
                i as u32,
                match status {
                    Status::Pending => crate::kaijutsu_capnp::Status::Pending,
                    Status::Running => crate::kaijutsu_capnp::Status::Running,
                    Status::Done => crate::kaijutsu_capnp::Status::Done,
                    Status::Error => crate::kaijutsu_capnp::Status::Error,
                    Status::Draft => crate::kaijutsu_capnp::Status::Draft,
                    Status::Waiting => crate::kaijutsu_capnp::Status::Waiting,
                },
            );
        }
    }

    builder.set_limit(filter.limit);
    builder.set_max_depth(filter.max_depth);

    if let Some(ref parent_id) = filter.parent_id {
        builder.set_has_parent_id(true);
        let mut pid = builder.reborrow().init_parent_id();
        set_block_id_builder(&mut pid, parent_id);
    }
}

fn set_block_event_filter_builder(
    builder: &mut crate::kaijutsu_capnp::block_event_filter::Builder<'_>,
    filter: &kaijutsu_types::BlockEventFilter,
) {
    if !filter.context_ids.is_empty() {
        builder.set_has_context_ids(true);
        let mut list = builder
            .reborrow()
            .init_context_ids(filter.context_ids.len() as u32);
        for (i, ctx_id) in filter.context_ids.iter().enumerate() {
            list.set(i as u32, ctx_id.as_bytes());
        }
    }

    if !filter.event_types.is_empty() {
        builder.set_has_event_types(true);
        let mut list = builder
            .reborrow()
            .init_event_types(filter.event_types.len() as u32);
        for (i, kind) in filter.event_types.iter().enumerate() {
            list.set(
                i as u32,
                match kind {
                    kaijutsu_types::BlockFlowKind::Inserted => {
                        crate::kaijutsu_capnp::BlockFlowKind::Inserted
                    }
                    kaijutsu_types::BlockFlowKind::TextAppended => {
                        crate::kaijutsu_capnp::BlockFlowKind::TextAppended
                    }
                    kaijutsu_types::BlockFlowKind::TextReplaced => {
                        crate::kaijutsu_capnp::BlockFlowKind::TextReplaced
                    }
                    kaijutsu_types::BlockFlowKind::Deleted => {
                        crate::kaijutsu_capnp::BlockFlowKind::Deleted
                    }
                    kaijutsu_types::BlockFlowKind::StatusChanged => {
                        crate::kaijutsu_capnp::BlockFlowKind::StatusChanged
                    }
                    kaijutsu_types::BlockFlowKind::CollapsedChanged => {
                        crate::kaijutsu_capnp::BlockFlowKind::CollapsedChanged
                    }
                    kaijutsu_types::BlockFlowKind::ExcludedChanged => {
                        crate::kaijutsu_capnp::BlockFlowKind::ExcludedChanged
                    }
                    kaijutsu_types::BlockFlowKind::Moved => {
                        crate::kaijutsu_capnp::BlockFlowKind::Moved
                    }
                    kaijutsu_types::BlockFlowKind::OutputChanged => {
                        crate::kaijutsu_capnp::BlockFlowKind::OutputChanged
                    }
                    kaijutsu_types::BlockFlowKind::MetadataChanged => {
                        crate::kaijutsu_capnp::BlockFlowKind::MetadataChanged
                    }
                    kaijutsu_types::BlockFlowKind::SpansChanged => {
                        crate::kaijutsu_capnp::BlockFlowKind::SpansChanged
                    }
                    kaijutsu_types::BlockFlowKind::ContextSwitched => {
                        crate::kaijutsu_capnp::BlockFlowKind::ContextSwitched
                    }
                    kaijutsu_types::BlockFlowKind::RenderCue => {
                        crate::kaijutsu_capnp::BlockFlowKind::RenderCue
                    }
                    kaijutsu_types::BlockFlowKind::BeatSync => {
                        crate::kaijutsu_capnp::BlockFlowKind::BeatSync
                    }
                },
            );
        }
    }

    if !filter.block_kinds.is_empty() {
        builder.set_has_block_kinds(true);
        let mut list = builder
            .reborrow()
            .init_block_kinds(filter.block_kinds.len() as u32);
        for (i, kind) in filter.block_kinds.iter().enumerate() {
            list.set(
                i as u32,
                match kind {
                    BlockKind::Text => crate::kaijutsu_capnp::BlockKind::Text,
                    BlockKind::Thinking => crate::kaijutsu_capnp::BlockKind::Thinking,
                    BlockKind::ToolCall => crate::kaijutsu_capnp::BlockKind::ToolCall,
                    BlockKind::ToolResult => crate::kaijutsu_capnp::BlockKind::ToolResult,
                    BlockKind::Drift => crate::kaijutsu_capnp::BlockKind::Drift,
                    BlockKind::File => crate::kaijutsu_capnp::BlockKind::File,
                    BlockKind::Error => crate::kaijutsu_capnp::BlockKind::Error,
                    BlockKind::Notification => crate::kaijutsu_capnp::BlockKind::Notification,
                    BlockKind::Resource => crate::kaijutsu_capnp::BlockKind::Resource,
                    BlockKind::Trace => crate::kaijutsu_capnp::BlockKind::Trace,
                    BlockKind::Task => crate::kaijutsu_capnp::BlockKind::Task,
                },
            );
        }
    }
}

fn set_block_id_builder(builder: &mut crate::kaijutsu_capnp::block_id::Builder, id: &BlockId) {
    builder.set_context_id(id.context_id.as_bytes());
    builder.set_principal_id(id.principal_id.as_bytes());
    builder.set_seq(id.seq);
}

fn entry_type_from_capnp(et: crate::kaijutsu_capnp::EntryType) -> kaijutsu_types::OutputEntryType {
    use crate::kaijutsu_capnp::EntryType;
    use kaijutsu_types::OutputEntryType;
    match et {
        EntryType::Text => OutputEntryType::Text,
        EntryType::File => OutputEntryType::File,
        EntryType::Directory => OutputEntryType::Directory,
        EntryType::Executable => OutputEntryType::Executable,
        EntryType::Symlink => OutputEntryType::Symlink,
    }
}

fn parse_output_node(
    reader: crate::kaijutsu_capnp::output_node::Reader<'_>,
) -> Result<kaijutsu_types::OutputNode, capnp::Error> {
    let name = reader.get_name()?.to_str()?.to_owned();
    let entry_type = entry_type_from_capnp(reader.get_entry_type()?);
    let text = if reader.get_has_text() {
        Some(reader.get_text()?.to_str()?.to_owned())
    } else {
        None
    };
    let cells_reader = reader.get_cells()?;
    let mut cells = Vec::with_capacity(cells_reader.len() as usize);
    for i in 0..cells_reader.len() {
        cells.push(cells_reader.get(i)?.to_str()?.to_owned());
    }
    let children_reader = reader.get_children()?;
    let mut children = Vec::with_capacity(children_reader.len() as usize);
    for i in 0..children_reader.len() {
        children.push(parse_output_node(children_reader.get(i))?);
    }
    // `OutputNode` is `#[non_exhaustive]`; `text` stays conditional (`None` vs `Some("")` matters).
    // `line` is unset because the wire carries no line number (see docs/issues.md).
    let mut node = kaijutsu_types::OutputNode::new(name)
        .with_entry_type(entry_type)
        .with_cells(cells)
        .with_children(children);
    if let Some(text) = text {
        node = node.with_text(text);
    }
    Ok(node)
}

/// Parse a Cap'n Proto `BlockMetadata` into the typed struct.
///
/// Lenient: malformed text fields degrade to defaults rather than erroring —
/// a metadata event is advisory, not load-bearing for protocol correctness.
pub(crate) fn parse_block_metadata(
    reader: crate::kaijutsu_capnp::block_metadata::Reader<'_>,
) -> kaijutsu_types::BlockMetadata {
    let content_type = reader
        .get_content_type()
        .ok()
        .and_then(|t| t.to_str().ok())
        .map(kaijutsu_types::ContentType::from_mime)
        .unwrap_or_default();
    let tool_use_id = reader
        .get_tool_use_id()
        .ok()
        .and_then(|t| t.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_owned());
    let stderr = if reader.get_has_stderr() {
        reader
            .get_stderr()
            .ok()
            .and_then(|t| t.to_str().ok())
            .map(|s| s.to_owned())
    } else {
        None
    };
    let task_status = reader
        .get_task_status()
        .ok()
        .and_then(|t| t.to_str().ok())
        .and_then(kaijutsu_types::TaskStatus::from_str)
        .unwrap_or_default();
    let summary = reader
        .get_summary()
        .ok()
        .and_then(|t| t.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_owned());
    kaijutsu_types::BlockMetadata {
        exit_code: reader.get_has_exit_code().then(|| reader.get_exit_code()),
        is_error: reader.get_is_error(),
        content_type,
        ephemeral: reader.get_ephemeral(),
        tool_use_id,
        stderr,
        task_status,
        summary,
    }
}

pub(crate) fn parse_output_data(
    reader: crate::kaijutsu_capnp::output_data::Reader<'_>,
) -> Result<kaijutsu_types::OutputData, capnp::Error> {
    let headers = if reader.get_has_headers() {
        let hlist = reader.get_headers()?;
        let mut v = Vec::with_capacity(hlist.len() as usize);
        for i in 0..hlist.len() {
            v.push(hlist.get(i)?.to_str()?.to_owned());
        }
        Some(v)
    } else {
        None
    };
    let root_reader = reader.get_root()?;
    let mut root = Vec::with_capacity(root_reader.len() as usize);
    for i in 0..root_reader.len() {
        root.push(parse_output_node(root_reader.get(i))?);
    }
    // `OutputData` is `#[non_exhaustive]`.
    let mut data = kaijutsu_types::OutputData::nodes(root);
    if let Some(headers) = headers {
        data = data.with_headers(headers);
    }
    // richJson: empty string = none. Malformed JSON logs loud without failing the snapshot.
    let rich_json_text = reader.get_rich_json()?.to_str()?;
    if !rich_json_text.is_empty() {
        match serde_json::from_str::<serde_json::Value>(rich_json_text) {
            Ok(v) => data = data.with_rich_json(v),
            Err(e) => {
                log::error!("parse_output_data: rich_json did not parse as JSON: {e}")
            }
        }
    }
    Ok(data)
}

fn parse_context_id(data: &[u8]) -> Result<ContextId, RpcError> {
    ContextId::try_from_slice(data).ok_or_else(|| {
        RpcError::ServerError(format!(
            "invalid context ID: expected 16 bytes, got {}",
            data.len()
        ))
    })
}

/// Parse 16-byte Data into KernelId.
fn parse_kernel_id(data: &[u8]) -> Result<KernelId, RpcError> {
    KernelId::try_from_slice(data).ok_or_else(|| {
        RpcError::ServerError(format!(
            "invalid kernel ID: expected 16 bytes, got {}",
            data.len()
        ))
    })
}

/// Parse a `SimilarContext` from the wire (search/neighbor results).
fn parse_similar_context(
    reader: &crate::kaijutsu_capnp::similar_context::Reader<'_>,
) -> Result<SimilarContext, RpcError> {
    Ok(SimilarContext {
        context_id: parse_context_id(reader.get_context_id()?)?,
        score: reader.get_score(),
        label: reader.get_label()?.to_string()?,
    })
}

/// Parse a `ContextCluster` from the wire (`get_clusters`).
fn parse_context_cluster(
    reader: &crate::kaijutsu_capnp::context_cluster::Reader<'_>,
) -> Result<ContextCluster, RpcError> {
    let ids = reader.get_context_ids()?;
    let mut context_ids = Vec::with_capacity(ids.len() as usize);
    for id in ids.iter() {
        context_ids.push(parse_context_id(id?)?);
    }
    Ok(ContextCluster {
        cluster_id: reader.get_cluster_id(),
        context_ids,
        label: reader.get_label()?.to_string()?,
    })
}

/// Helper to parse ContextInfo from Cap'n Proto ContextHandleInfo.
fn parse_context_info(
    reader: &crate::kaijutsu_capnp::context_handle_info::Reader<'_>,
) -> Result<ContextInfo, RpcError> {
    let id = parse_context_id(reader.get_id()?)?;
    let label = reader.get_label()?.to_string()?;
    // Wire field is still named `parentId` — Rust side renamed to `forked_from`
    let parent_data = reader.get_parent_id()?;
    let forked_from = if parent_data.len() == 16 {
        let pid = ContextId::try_from_slice(parent_data);
        pid.filter(|id| !id.is_nil())
    } else {
        None
    };

    let trace_data = reader.get_trace_id()?;
    let trace_id = if trace_data.len() == 16 {
        let mut buf = [0u8; 16];
        buf.copy_from_slice(trace_data);
        buf
    } else {
        [0u8; 16]
    };

    let fork_kind_str = reader.get_fork_kind()?.to_str().unwrap_or("");
    let fork_kind = if fork_kind_str.is_empty() {
        None
    } else {
        Some(fork_kind_str.to_string())
    };
    let archived = reader.get_archived_at() > 0;
    let concluded_at = match reader.get_concluded_at() {
        0 => None,
        ts => Some(ts),
    };

    // Parse synthesis keywords
    let keywords = if reader.has_keywords() {
        reader
            .get_keywords()?
            .into_iter()
            .filter_map(|k| k.ok().map(|s| s.to_string().unwrap_or_default()))
            .collect()
    } else {
        Vec::new()
    };

    let top_block_preview = if reader.has_top_block_preview() {
        let s = reader.get_top_block_preview()?.to_str().unwrap_or("");
        if s.is_empty() {
            None
        } else {
            Some(s.to_string())
        }
    } else {
        None
    };

    let live_status = match reader.get_live_status()? {
        crate::kaijutsu_capnp::Status::Pending => Status::Pending,
        crate::kaijutsu_capnp::Status::Running => Status::Running,
        crate::kaijutsu_capnp::Status::Done => Status::Done,
        crate::kaijutsu_capnp::Status::Error => Status::Error,
        crate::kaijutsu_capnp::Status::Draft => Status::Draft,
        crate::kaijutsu_capnp::Status::Waiting => Status::Waiting,
    };

    let last_activity_at = match reader.get_last_activity_at() {
        0 => None,
        ts => Some(ts),
    };

    // Empty on the wire = unattached.
    let track_id = if reader.has_track_id() {
        let s = reader.get_track_id()?.to_str().unwrap_or("");
        if s.is_empty() { None } else { Some(s.to_string()) }
    } else {
        None
    };

    let promoted_at = match reader.get_promoted_at() {
        0 => None,
        ts => Some(ts),
    };
    let demoted_at = match reader.get_demoted_at() {
        0 => None,
        ts => Some(ts),
    };
    let paused_at = match reader.get_paused_at() {
        0 => None,
        ts => Some(ts),
    };

    let context_window = match reader.get_context_window() {
        0 => None,
        w => Some(w),
    };
    let context_used_tokens = match reader.get_context_used_tokens() {
        0 => None,
        t => Some(t),
    };
    // -1.0 is the "unknown" sentinel (0.0 is a valid 0%-used context).
    let context_used_pct = match reader.get_context_used_pct() {
        pct if pct < 0.0 => None,
        pct => Some(pct),
    };

    let background_running_count = reader.get_background_running_count();
    let background_oldest_running_started_at =
        match reader.get_background_oldest_running_started_at() {
            0 => None,
            ts => Some(ts),
        };
    let background_last_finished_at = match reader.get_background_last_finished_at() {
        0 => None,
        ts => Some(ts),
    };
    let background_last_finished_status_str =
        reader.get_background_last_finished_status()?.to_str().unwrap_or("");
    let background_last_finished_status = if background_last_finished_status_str.is_empty() {
        None
    } else {
        Some(background_last_finished_status_str.to_string())
    };
    // -1 is the "no exit code" sentinel (killed or nothing finished).
    let background_last_exit_code = match reader.get_background_last_exit_code() {
        -1 => None,
        code => Some(code),
    };

    let origin_host_str = reader.get_origin_host()?.to_str().unwrap_or("");
    let origin_host = if origin_host_str.is_empty() {
        None
    } else {
        Some(origin_host_str.to_string())
    };

    let cwd_str = reader.get_cwd()?.to_str().unwrap_or("");
    let cwd = if cwd_str.is_empty() {
        None
    } else {
        Some(std::path::PathBuf::from(cwd_str))
    };

    let last_call_at = match reader.get_last_call_at() {
        0 => None,
        ts => Some(ts),
    };
    let cache_read_tokens = match reader.get_cache_read_tokens() {
        0 => None,
        t => Some(t),
    };
    let cache_write_tokens = match reader.get_cache_write_tokens() {
        0 => None,
        t => Some(t),
    };
    let cache_ttl_secs = match reader.get_cache_ttl_secs() {
        0 => None,
        s => Some(s),
    };

    let input_tokens = match reader.get_input_tokens() {
        0 => None,
        t => Some(t),
    };

    let cost = match (reader.get_cost_priced_calls(), reader.get_cost_unpriced_calls()) {
        (0, 0) => None,
        (priced_calls, unpriced_calls) => {
            Some(ContextCost { micros: reader.get_cost_micros(), priced_calls, unpriced_calls })
        }
    };

    let side_costs = reader
        .get_side_costs()?
        .iter()
        .map(|c| {
            let cost = ContextCost {
                micros: c.get_micros(),
                priced_calls: c.get_priced_calls(),
                unpriced_calls: c.get_unpriced_calls(),
            };
            Ok((c.get_role()?.to_string()?, cost))
        })
        .collect::<Result<Vec<_>, RpcError>>()?;

    Ok(ContextInfo {
        id,
        label,
        forked_from,
        provider: reader.get_provider()?.to_string()?,
        model: reader.get_model()?.to_string()?,
        created_at: reader.get_created_at(),
        trace_id,
        fork_kind,
        archived,
        concluded_at,
        keywords,
        top_block_preview,
        live_status,
        last_activity_at,
        track_id,
        promoted_at,
        pinned_slot: match reader.get_pinned_slot() {
            -1 => None,
            digit @ 0..=9 => Some(digit as u8),
            n => return Err(RpcError::ServerError(format!("invalid pinned slot {n}"))),
        },
        demoted_at,
        paused_at,
        context_window,
        context_used_tokens,
        context_used_pct,
        background_running_count,
        background_oldest_running_started_at,
        background_last_finished_at,
        background_last_finished_status,
        background_last_exit_code,
        origin_host,
        cwd,
        last_call_at,
        cache_read_tokens,
        cache_write_tokens,
        cache_ttl_secs,
        input_tokens,
        cost,
        side_costs,
        performer: match reader.get_performer()?.to_str()? {
            "" => None,
            name => Some(name.to_string()),
        },
        performed_by_person: reader.get_performed_by_person(),
        is_root_console: reader.get_is_root_console(),
        is_console: reader.get_is_console(),
        is_mcp_session: reader.get_is_mcp_session(),
        hud: {
            let non_empty = |s: &str| (!s.is_empty()).then(|| s.to_string());
            let tps = reader.get_council_tps();
            kaijutsu_types::ContextHud {
                turn_in_flight: reader.get_turn_in_flight(),
                model_effort: non_empty(reader.get_model_effort()?.to_str()?),
                is_council_backend: reader.get_is_council_backend(),
                held_refusal: reader.get_held_refusal(),
                control_count: reader.get_control_count(),
                decide_program: non_empty(reader.get_decide_program()?.to_str()?),
                gate_label: non_empty(reader.get_gate_label()?.to_str()?),
                bump_streak: reader.get_bump_streak(),
                bump_limit: reader.get_bump_limit(),
                last_bump_flavor: non_empty(reader.get_last_bump_flavor()?.to_str()?),
                judging_tool: non_empty(reader.get_judging_tool()?.to_str()?),
                judging_started_at: match reader.get_judging_started_at() {
                    0 => None,
                    ts => Some(ts),
                },
                vibe: non_empty(reader.get_vibe()?.to_str()?),
                council_phase: non_empty(reader.get_council_phase()?.to_str()?),
                council_tps: (tps.is_finite() && tps >= 0.0).then_some(tps),
                council_ttft_ms: match reader.get_council_ttft_ms() {
                    0 => None,
                    ms => Some(ms),
                },
                council_entropy: non_empty(reader.get_council_entropy()?.to_str()?),
            }
        },
    })
}

/// Helper to parse a TrackInfo from Cap'n Proto.
fn parse_track_info(
    reader: &crate::kaijutsu_capnp::track_info::Reader<'_>,
) -> Result<TrackInfo, RpcError> {
    let score_context_id = ContextId::try_from_slice(reader.get_score_context_id()?)
        .ok_or_else(|| RpcError::Other("invalid score context id in TrackInfo".into()))?;
    let attached_reader = reader.get_attached()?;
    let mut attached = Vec::with_capacity(attached_reader.len() as usize);
    for ctx in attached_reader.iter() {
        attached.push(
            ContextId::try_from_slice(ctx?)
                .ok_or_else(|| RpcError::Other("invalid attached context id in TrackInfo".into()))?,
        );
    }
    Ok(TrackInfo {
        id: reader.get_id()?.to_string()?,
        score_context_id,
        playing: reader.get_playing(),
        playhead_tick: reader.get_playhead_tick(),
        period_us: reader.get_period_us(),
        beats_per_phrase: reader.get_beats_per_phrase(),
        beat_count: reader.get_beat_count(),
        last_epoch_ns: reader.get_last_epoch_ns(),
        clock_kind: reader.get_clock_kind()?.to_string()?,
        attached,
    })
}

/// Helper to parse KernelInfo from Cap'n Proto
fn parse_kernel_info(
    reader: &crate::kaijutsu_capnp::kernel_info::Reader<'_>,
) -> Result<KernelInfo, RpcError> {
    let id = parse_kernel_id(reader.get_id()?)?;
    let contexts_reader = reader.get_contexts()?;
    let mut contexts = Vec::with_capacity(contexts_reader.len() as usize);
    for ctx in contexts_reader.iter() {
        contexts.push(parse_context_info(&ctx)?);
    }

    Ok(KernelInfo {
        id,
        name: reader.get_name()?.to_string()?,
        user_count: reader.get_user_count(),
        agent_count: reader.get_agent_count(),
        contexts,
    })
}

/// Parse a `PeerInfo` from Cap'n Proto — shared by `list_peers` decode and
/// the roundtrip test below.
fn parse_peer_info(
    reader: &crate::kaijutsu_capnp::peer_info::Reader<'_>,
) -> Result<PeerInfo, RpcError> {
    Ok(PeerInfo {
        nick: reader.get_nick()?.to_string()?,
        attached_at: reader.get_attached_at(),
    })
}

/// Helper to parse block ID from Cap'n Proto (binary 16-byte UUIDs).
pub(crate) fn parse_block_id(
    reader: &crate::kaijutsu_capnp::block_id::Reader<'_>,
) -> Result<BlockId, RpcError> {
    let context_id = ContextId::try_from_slice(reader.get_context_id()?)
        .ok_or_else(|| RpcError::ServerError("invalid context_id in BlockId".into()))?;
    let principal_id = PrincipalId::try_from_slice(reader.get_principal_id()?)
        .ok_or_else(|| RpcError::ServerError("invalid principal_id in BlockId".into()))?;
    Ok(BlockId::new(context_id, principal_id, reader.get_seq()))
}

/// Wire `(kind, value)` color pair -> [`kaijutsu_types::StyleColor`] (0 = none, 1 = indexed, 2 = rgb).
fn style_color_from_wire(kind: u8, value: u32) -> Option<kaijutsu_types::StyleColor> {
    match kind {
        0 => None,
        1 => match u8::try_from(value) {
            Ok(slot) => Some(kaijutsu_types::StyleColor::Indexed(slot)),
            Err(_) => {
                log::warn!("parse_style_spans: indexed color {value} out of palette range");
                None
            }
        },
        2 => Some(kaijutsu_types::StyleColor::Rgb(
            ((value >> 16) & 0xFF) as u8,
            ((value >> 8) & 0xFF) as u8,
            (value & 0xFF) as u8,
        )),
        other => {
            log::warn!("parse_style_spans: unknown color kind {other} on wire");
            None
        }
    }
}

/// Decode a `List(StyleSpan)`. Shared by snapshot decode and change-feed `spansChanged`.
pub(crate) fn parse_style_spans(
    list: capnp::struct_list::Reader<'_, crate::kaijutsu_capnp::style_span::Owned>,
) -> Vec<kaijutsu_types::StyleSpan> {
    list.iter()
        .map(|s| kaijutsu_types::StyleSpan {
            start: s.get_start(),
            end: s.get_end(),
            fg: style_color_from_wire(s.get_fg_kind(), s.get_fg_value()),
            bg: style_color_from_wire(s.get_bg_kind(), s.get_bg_value()),
            // Unknown attribute bits from a newer writer round-trip as-is:
            // the field is a raw u16 on both sides on purpose.
            attrs: kaijutsu_types::StyleAttrs(s.get_attrs()),
        })
        .collect()
}

/// Decode the provenance pair. Empty transform = no tag (the same
/// "empty = unset" convention as content_type/task_status).
pub(crate) fn parse_provenance(
    transform: &str,
    version: u32,
) -> Option<kaijutsu_types::ProvenanceTag> {
    (!transform.is_empty()).then(|| kaijutsu_types::ProvenanceTag {
        transform: transform.to_string(),
        version,
    })
}

/// A snapshot's text field, or an error naming it. A field that cannot be read
/// is corrupt, which is different from absent.
fn wire_text<'a>(
    id: &BlockId,
    field: &str,
    value: capnp::Result<capnp::text::Reader<'a>>,
) -> Result<&'a str, RpcError> {
    let corrupt = |e: String| RpcError::ServerError(format!("block {id:?}: corrupt {field}: {e}"));
    value
        .map_err(|e| corrupt(e.to_string()))?
        .to_str()
        .map_err(|e| corrupt(e.to_string()))
}

/// An enum in an optional field. A value outside this build's schema comes from
/// a newer kernel; the field is dropped and logged so the block, and the feed
/// carrying it, stay usable. `kind`, `role` and `status` have no such way out
/// and stay errors.
fn known<T>(id: &BlockId, field: &str, value: Result<T, capnp::NotInSchema>) -> Option<T> {
    match value {
        Ok(value) => Some(value),
        Err(e) => {
            log::warn!("block {id:?}: dropping {field}: unknown enumerant {}", e.0);
            None
        }
    }
}

/// Helper to parse a flat BlockSnapshot from Cap'n Proto using BlockSnapshotBuilder.
pub(crate) fn parse_block_snapshot(
    reader: &crate::kaijutsu_capnp::block_snapshot::Reader<'_>,
) -> Result<BlockSnapshot, RpcError> {
    // Parse block ID
    let id = parse_block_id(&reader.get_id()?)?;

    // Parse kind (10 variants)
    let kind = match reader.get_kind()? {
        crate::kaijutsu_capnp::BlockKind::Text => BlockKind::Text,
        crate::kaijutsu_capnp::BlockKind::Thinking => BlockKind::Thinking,
        crate::kaijutsu_capnp::BlockKind::ToolCall => BlockKind::ToolCall,
        crate::kaijutsu_capnp::BlockKind::ToolResult => BlockKind::ToolResult,
        crate::kaijutsu_capnp::BlockKind::Drift => BlockKind::Drift,
        crate::kaijutsu_capnp::BlockKind::File => BlockKind::File,
        crate::kaijutsu_capnp::BlockKind::Error => BlockKind::Error,
        crate::kaijutsu_capnp::BlockKind::Notification => BlockKind::Notification,
        crate::kaijutsu_capnp::BlockKind::Resource => BlockKind::Resource,
        crate::kaijutsu_capnp::BlockKind::Trace => BlockKind::Trace,
        crate::kaijutsu_capnp::BlockKind::Task => BlockKind::Task,
    };

    let mut builder = BlockSnapshotBuilder::new(id, kind);

    // Parse parent_id if present
    if reader.get_has_parent_id() {
        builder = builder.parent_id(parse_block_id(&reader.get_parent_id()?)?);
    }

    // Parse role
    let role = match reader.get_role()? {
        crate::kaijutsu_capnp::Role::User => Role::User,
        crate::kaijutsu_capnp::Role::Model => Role::Model,
        crate::kaijutsu_capnp::Role::System => Role::System,
        crate::kaijutsu_capnp::Role::Tool => Role::Tool,
        crate::kaijutsu_capnp::Role::Asset => Role::Asset,
    };
    builder = builder.role(role);

    // Parse status
    let status = match reader.get_status()? {
        crate::kaijutsu_capnp::Status::Pending => Status::Pending,
        crate::kaijutsu_capnp::Status::Running => Status::Running,
        crate::kaijutsu_capnp::Status::Done => Status::Done,
        crate::kaijutsu_capnp::Status::Error => Status::Error,
        crate::kaijutsu_capnp::Status::Draft => Status::Draft,
        crate::kaijutsu_capnp::Status::Waiting => Status::Waiting,
    };
    builder = builder.status(status);

    // Content
    builder = builder.content(reader.get_content()?.to_str()?);
    builder = builder.collapsed(reader.get_collapsed());

    // Propagate wire `created_at` verbatim (including 0) rather than defaulting to `now_millis()`.
    builder = builder.created_at(reader.get_created_at());

    // Tool-specific fields
    if reader.has_tool_name() {
        let name = wire_text(&id, "toolName", reader.get_tool_name())?;
        if !name.is_empty() {
            builder = builder.tool_name(name);
        }
    }

    if reader.has_tool_input() {
        let input = wire_text(&id, "toolInput", reader.get_tool_input())?;
        if !input.is_empty() {
            builder = builder.tool_input(input);
        }
    }

    if reader.has_tool_call_id() {
        builder = builder.tool_call_id(parse_block_id(&reader.get_tool_call_id()?)?);
    }

    if reader.get_has_exit_code() {
        builder = builder.exit_code(reader.get_exit_code());
    }

    if reader.get_is_error() {
        builder = builder.is_error(true);
    }

    if reader.get_has_stderr() {
        builder = builder.stderr(wire_text(&id, "stderr", reader.get_stderr())?);
    }

    if reader.get_has_signature() {
        builder = builder.signature(wire_text(&id, "signature", reader.get_signature())?);
    }

    // Pointer presence distinguishes absent output from an explicitly empty
    // result. Preserve rich-JSON-only output and report malformed payloads.
    if reader.has_output_data() {
        builder = builder.output(parse_output_data(reader.get_output_data()?)?);
    }

    // Drift-specific fields — source_context is now binary Data (16-byte ContextId)
    let source_data = reader.get_source_context()?;
    if !source_data.is_empty() {
        let ctx = ContextId::try_from_slice(source_data).ok_or_else(|| {
            RpcError::ServerError(format!(
                "block {id:?}: corrupt sourceContext: expected 16 bytes, got {}",
                source_data.len()
            ))
        })?;
        if !ctx.is_nil() {
            builder = builder.source_context(ctx);
        }
    }

    if reader.has_source_model() {
        let s = wire_text(&id, "sourceModel", reader.get_source_model())?;
        if !s.is_empty() {
            builder = builder.source_model(s);
        }
    }

    // DriftKind — wire is now an enum, not a string
    if reader.get_has_drift_kind()
        && let Some(dk) = known(&id, "driftKind", reader.get_drift_kind())
    {
        let drift_kind = match dk {
            crate::kaijutsu_capnp::DriftKind::Push => DriftKind::Push,
            crate::kaijutsu_capnp::DriftKind::Pull => DriftKind::Pull,
            crate::kaijutsu_capnp::DriftKind::Merge => DriftKind::Merge,
            crate::kaijutsu_capnp::DriftKind::Distill => DriftKind::Distill,
            crate::kaijutsu_capnp::DriftKind::Notification => DriftKind::Notification,
            crate::kaijutsu_capnp::DriftKind::Fork => DriftKind::Fork,
        };
        builder = builder.drift_kind(drift_kind);
    }

    // ToolKind — wire enum
    if reader.get_has_tool_kind()
        && let Some(tk) = known(&id, "toolKind", reader.get_tool_kind())
    {
        let tool_kind = match tk {
            crate::kaijutsu_capnp::ToolKind::Shell => ToolKind::Shell,
            crate::kaijutsu_capnp::ToolKind::Mcp => ToolKind::Mcp,
            crate::kaijutsu_capnp::ToolKind::Builtin => ToolKind::Builtin,
            crate::kaijutsu_capnp::ToolKind::Hosted => ToolKind::Hosted,
        };
        builder = builder.tool_kind(tool_kind);
    }

    // tool_use_id (LLM-assigned tool invocation ID)
    if reader.has_tool_use_id() {
        let s = wire_text(&id, "toolUseId", reader.get_tool_use_id())?;
        if !s.is_empty() {
            builder = builder.tool_use_id(s);
        }
    }

    // File path (for BlockKind::File blocks)
    if reader.has_file_path() {
        let s = wire_text(&id, "filePath", reader.get_file_path())?;
        if !s.is_empty() {
            builder = builder.file_path(s);
        }
    }

    // Content type hint (MIME type)
    if reader.has_content_type() {
        let s = wire_text(&id, "contentType", reader.get_content_type())?;
        if !s.is_empty() {
            builder = builder.content_type(ContentType::from_mime(s));
        }
    }

    // Task lifecycle status (BlockKind::Task; "" falls back to the builder's
    // default Open, same "empty = default" convention as content_type)
    if reader.has_task_status() {
        let s = wire_text(&id, "taskStatus", reader.get_task_status())?;
        match kaijutsu_types::TaskStatus::from_str(s) {
            Some(status) => builder = builder.task_status(status),
            None if s.is_empty() => {}
            None => log::warn!("block {id:?}: dropping taskStatus: unknown value {s:?}"),
        }
    }

    // Kernel-derived summary (Thinking blocks; "" means none, same
    // "empty = unset" convention as content_type/task_status)
    if reader.has_summary() {
        let s = wire_text(&id, "summary", reader.get_summary())?;
        if !s.is_empty() {
            builder = builder.summary(s);
        }
    }

    // Submit-time edge, set on user blocks promoted from a draft.
    if reader.get_has_edge_block_id() {
        builder = builder.edge_block(parse_block_id(&reader.get_edge_block_id()?)?);
    }
    if reader.get_has_edge_shown() {
        builder = builder.edge_shown(reader.get_edge_shown());
    }
    if reader.has_input_source() {
        let s = wire_text(&id, "inputSource", reader.get_input_source())?;
        if !s.is_empty() {
            builder = builder.input_source(s);
        }
    }

    if reader.has_style_spans() {
        let spans = parse_style_spans(reader.get_style_spans()?);
        if !spans.is_empty() {
            builder = builder.style_spans(spans);
        }
    }
    if reader.has_provenance_transform() {
        let s = wire_text(&id, "provenanceTransform", reader.get_provenance_transform())?;
        if let Some(tag) = parse_provenance(s, reader.get_provenance_version()) {
            builder = builder.provenance(tag);
        }
    }

    if reader.get_ephemeral() {
        builder = builder.ephemeral(true);
    }

    if reader.get_excluded() {
        builder = builder.excluded(true);
    }

    if reader.get_has_tick() {
        builder = builder.tick(Tick::new(reader.get_tick()));
    }

    if reader.get_has_track() {
        let s = wire_text(&id, "track", reader.get_track())?;
        match TrackId::new(s) {
            Ok(track) => builder = builder.track(track),
            Err(e) => log::warn!("parse_block_snapshot: invalid track {s:?} on wire: {e}"),
        }
    }

    // Error payload (for Error blocks)
    if reader.get_has_error_payload() {
        let ep = reader.get_error_payload()?;
        let category = known(&id, "errorPayload.category", ep.get_category()).map(|c| match c {
            crate::kaijutsu_capnp::ErrorCategory::Tool => ErrorCategory::Tool,
            crate::kaijutsu_capnp::ErrorCategory::Stream => ErrorCategory::Stream,
            crate::kaijutsu_capnp::ErrorCategory::Rpc => ErrorCategory::Rpc,
            crate::kaijutsu_capnp::ErrorCategory::Render => ErrorCategory::Render,
            crate::kaijutsu_capnp::ErrorCategory::Parse => ErrorCategory::Parse,
            crate::kaijutsu_capnp::ErrorCategory::Validation => ErrorCategory::Validation,
            crate::kaijutsu_capnp::ErrorCategory::Kernel => ErrorCategory::Kernel,
            crate::kaijutsu_capnp::ErrorCategory::Context => ErrorCategory::Context,
        });
        let severity = known(&id, "errorPayload.severity", ep.get_severity()).map(|s| match s {
            crate::kaijutsu_capnp::ErrorSeverity::Warning => ErrorSeverity::Warning,
            crate::kaijutsu_capnp::ErrorSeverity::Error => ErrorSeverity::Error,
            crate::kaijutsu_capnp::ErrorSeverity::Fatal => ErrorSeverity::Fatal,
        });
        let code = Some(wire_text(&id, "errorPayload.code", ep.get_code())?)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        let detail = Some(wire_text(&id, "errorPayload.detail", ep.get_detail())?)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        let span = if ep.get_has_span() {
            Some(ErrorSpan {
                line: ep.get_span_line(),
                column: ep.get_span_column(),
                length: ep.get_span_length(),
            })
        } else {
            None
        };
        let source_kind = if ep.get_has_source_kind() {
            known(&id, "errorPayload.sourceKind", ep.get_source_kind()).map(|sk| match sk {
                crate::kaijutsu_capnp::BlockKind::Text => BlockKind::Text,
                crate::kaijutsu_capnp::BlockKind::Thinking => BlockKind::Thinking,
                crate::kaijutsu_capnp::BlockKind::ToolCall => BlockKind::ToolCall,
                crate::kaijutsu_capnp::BlockKind::ToolResult => BlockKind::ToolResult,
                crate::kaijutsu_capnp::BlockKind::Drift => BlockKind::Drift,
                crate::kaijutsu_capnp::BlockKind::File => BlockKind::File,
                crate::kaijutsu_capnp::BlockKind::Error => BlockKind::Error,
                crate::kaijutsu_capnp::BlockKind::Notification => BlockKind::Notification,
                crate::kaijutsu_capnp::BlockKind::Resource => BlockKind::Resource,
                crate::kaijutsu_capnp::BlockKind::Trace => BlockKind::Trace,
                crate::kaijutsu_capnp::BlockKind::Task => BlockKind::Task,
            })
        } else {
            None
        };
        if let (Some(category), Some(severity)) = (category, severity) {
            builder = builder.error_payload(ErrorPayload {
                category,
                severity,
                code,
                detail,
                span,
                source_kind,
            });
        }
    }

    // Notification payload (for Notification blocks)
    if reader.get_has_notification_payload() {
        let np = reader.get_notification_payload()?;
        let instance = wire_text(&id, "notificationPayload.instance", np.get_instance())?.to_string();
        let kind = known(&id, "notificationPayload.kind", np.get_kind()).map(|k| match k {
            crate::kaijutsu_capnp::NotificationKind::ToolAdded => {
                kaijutsu_types::NotificationKind::ToolAdded
            }
            crate::kaijutsu_capnp::NotificationKind::ToolRemoved => {
                kaijutsu_types::NotificationKind::ToolRemoved
            }
            crate::kaijutsu_capnp::NotificationKind::ToolChanged => {
                kaijutsu_types::NotificationKind::ToolChanged
            }
            crate::kaijutsu_capnp::NotificationKind::Log => {
                kaijutsu_types::NotificationKind::Log
            }
            crate::kaijutsu_capnp::NotificationKind::PromptsChanged => {
                kaijutsu_types::NotificationKind::PromptsChanged
            }
            crate::kaijutsu_capnp::NotificationKind::Coalesced => {
                kaijutsu_types::NotificationKind::Coalesced
            }
            crate::kaijutsu_capnp::NotificationKind::ToolLoaded => {
                kaijutsu_types::NotificationKind::ToolLoaded
            }
        });
        let level = if np.get_has_level() {
            known(&id, "notificationPayload.level", np.get_level()).map(|l| match l {
                crate::kaijutsu_capnp::LogLevel::Trace => kaijutsu_types::LogLevel::Trace,
                crate::kaijutsu_capnp::LogLevel::Debug => kaijutsu_types::LogLevel::Debug,
                crate::kaijutsu_capnp::LogLevel::Info => kaijutsu_types::LogLevel::Info,
                crate::kaijutsu_capnp::LogLevel::Warn => kaijutsu_types::LogLevel::Warn,
                crate::kaijutsu_capnp::LogLevel::Error => kaijutsu_types::LogLevel::Error,
            })
        } else {
            None
        };
        let list = np.get_tools()?;
        let mut tools = Vec::with_capacity(list.len() as usize);
        for tool in list.iter() {
            tools.push(wire_text(&id, "notificationPayload.tools", tool)?.to_string());
        }
        let count = if np.get_has_count() {
            Some(np.get_count() as usize)
        } else {
            None
        };
        let detail = Some(wire_text(&id, "notificationPayload.detail", np.get_detail())?)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        if let Some(kind) = kind {
            builder = builder.notification_payload(kaijutsu_types::NotificationPayload {
                instance,
                kind,
                level,
                tools,
                count,
                detail,
            });
        }
    }

    // Resource payload (for Resource blocks)
    if reader.get_has_resource_payload() {
        let rp = reader.get_resource_payload()?;
        let instance = wire_text(&id, "resourcePayload.instance", rp.get_instance())?.to_string();
        let uri = wire_text(&id, "resourcePayload.uri", rp.get_uri())?.to_string();
        let mime_type = if rp.get_has_mime_type() {
            Some(wire_text(&id, "resourcePayload.mimeType", rp.get_mime_type())?.to_string())
        } else {
            None
        };
        let size = if rp.get_has_size() {
            Some(rp.get_size())
        } else {
            None
        };
        let text = if rp.get_has_text() {
            Some(wire_text(&id, "resourcePayload.text", rp.get_text())?.to_string())
        } else {
            None
        };
        let blob_base64 = if rp.get_has_blob() {
            Some(wire_text(&id, "resourcePayload.blobBase64", rp.get_blob_base64())?.to_string())
        } else {
            None
        };
        let parent_resource_block_id = if rp.get_has_parent_resource_block_id() {
            Some(parse_block_id(&rp.get_parent_resource_block_id()?)?)
        } else {
            None
        };
        builder = builder.resource_payload(kaijutsu_types::ResourcePayload {
            instance,
            uri,
            mime_type,
            size,
            text,
            blob_base64,
            parent_resource_block_id,
        });
    }

    Ok(builder.build())
}

#[derive(Debug, Clone)]
pub struct Completion {
    pub text: String,
    pub display_text: String,
    pub kind: CompletionKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionKind {
    Command,
    Path,
    Variable,
    Keyword,
}

impl CompletionKind {
    fn from_capnp(kind: crate::kaijutsu_capnp::CompletionKind) -> Self {
        match kind {
            crate::kaijutsu_capnp::CompletionKind::Command => CompletionKind::Command,
            crate::kaijutsu_capnp::CompletionKind::Path => CompletionKind::Path,
            crate::kaijutsu_capnp::CompletionKind::Variable => CompletionKind::Variable,
            crate::kaijutsu_capnp::CompletionKind::Keyword => CompletionKind::Keyword,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub id: u64,
    pub code: String,
    pub timestamp: u64,
}

/// A version snapshot in document history.
#[derive(Debug, Clone)]
pub struct VersionSnapshot {
    pub version: u64,
    /// Unix timestamp (ms) when this version was created.
    pub timestamp: u64,
    pub block_count: u32,
    pub change_kind: String,
}

/// Info about a staged drift operation.
#[derive(Debug, Clone)]
pub struct StagedDriftInfo {
    pub id: u64,
    pub source_ctx: ContextId,
    pub target_ctx: ContextId,
    pub content: String,
    pub source_model: String,
    pub drift_kind: DriftKind,
    pub created_at: u64,
}

/// Which kind of job a [`ReplJobInfo`] row represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplJobKind {
    Client,
    Kaish,
    Editor,
}

/// One row in a kernel REPL's unified job table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplJobInfo {
    pub id: u64,
    pub kind: ReplJobKind,
    pub status: String,
    pub command: String,
    pub current: bool,
}

/// One executed command and its captured output in a kernel REPL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplEntry {
    pub id: u64,
    pub command: String,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub elapsed_ms: u64,
    pub data_json: Option<String>,
}

/// Full snapshot returned by `repl_attach` or `repl_reset`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplSnapshot {
    pub repl_id: u64,
    pub context_id: ContextId,
    pub cwd: String,
    pub last_exit_code: i32,
    pub entries: Vec<ReplEntry>,
    pub history: Vec<String>,
    pub jobs: Vec<ReplJobInfo>,
}

/// Result of executing one kaish statement in a kernel REPL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplExecReply {
    pub entry: ReplEntry,
    pub cwd: String,
    pub jobs: Vec<ReplJobInfo>,
    pub resume_client: bool,
    pub host_suspend: bool,
}

fn read_repl_entry(r: crate::kaijutsu_capnp::repl_entry::Reader<'_>) -> Result<ReplEntry, RpcError> {
    let data = r.get_data_json()?.to_str()?;
    Ok(ReplEntry {
        id: r.get_id(),
        command: r.get_command()?.to_str()?.to_owned(),
        stdout: r.get_stdout()?.to_str()?.to_owned(),
        stderr: r.get_stderr()?.to_str()?.to_owned(),
        exit_code: r.get_exit_code(),
        elapsed_ms: r.get_elapsed_ms(),
        data_json: if data.is_empty() { None } else { Some(data.to_owned()) },
    })
}

fn read_repl_jobs(
    list: capnp::struct_list::Reader<'_, crate::kaijutsu_capnp::repl_job_info::Owned>,
) -> Result<Vec<ReplJobInfo>, RpcError> {
    let mut out = Vec::with_capacity(list.len() as usize);
    for r in list.iter() {
        let kind = match r.get_kind()? {
            crate::kaijutsu_capnp::ReplJobKind::Client => ReplJobKind::Client,
            crate::kaijutsu_capnp::ReplJobKind::Kaish => ReplJobKind::Kaish,
            crate::kaijutsu_capnp::ReplJobKind::Editor => ReplJobKind::Editor,
        };
        out.push(ReplJobInfo {
            id: r.get_id(),
            kind,
            status: r.get_status()?.to_str()?.to_owned(),
            command: r.get_command()?.to_str()?.to_owned(),
            current: r.get_current(),
        });
    }
    Ok(out)
}

fn read_repl_snapshot(
    r: crate::kaijutsu_capnp::repl_snapshot::Reader<'_>,
) -> Result<ReplSnapshot, RpcError> {
    let context_id = ContextId::try_from_slice(r.get_context_id()?)
        .ok_or_else(|| RpcError::ServerError("invalid context_id in ReplSnapshot".into()))?;
    let mut entries = Vec::new();
    for e in r.get_entries()?.iter() {
        entries.push(read_repl_entry(e)?);
    }
    let mut history = Vec::new();
    for h in r.get_history()?.iter() {
        history.push(h?.to_str()?.to_owned());
    }
    Ok(ReplSnapshot {
        repl_id: r.get_repl_id(),
        context_id,
        cwd: r.get_cwd()?.to_str()?.to_owned(),
        last_exit_code: r.get_last_exit_code(),
        entries,
        history,
        jobs: read_repl_jobs(r.get_jobs()?)?,
    })
}

/// Shell variable value (mirrors kaish `ast::Value`).
#[derive(Debug, Clone, PartialEq)]
pub enum ShellValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Json(serde_json::Value),
    Bytes(Vec<u8>),
}

/// Result from submitting the input document (`submitInput @78`).
#[derive(Debug, Clone)]
pub struct SubmitResult {
    pub block_id: BlockId,
}

/// Full input document state for a context.
#[derive(Debug, Clone)]
pub struct InputState {
    pub content: String,
    /// Legacy wire field kept for schema compatibility; no longer populated.
    pub ops: Vec<u8>,
    pub version: u64,
}

/// Client snapshot of an in-app editor session (`mode` is `None` when empty on wire).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorState {
    pub session: u64,
    pub text: String,
    pub cursor: u64,
    pub mode: Option<String>,
    pub dirty: bool,
    /// Active `:` command line, or `None` when unfocused.
    pub command_line: Option<String>,
    /// Transient status/error line (e.g. `E492`).
    pub message: Option<String>,
    /// Visual-mode selection spans, or `None` outside visual mode.
    pub selection: Option<kaijutsu_types::editor::EditorSelection>,
    /// Current file of the session's argument list.
    pub path: String,
    /// 0-based position in the argument list.
    pub arg_index: u32,
    pub arg_count: u32,
}

/// Text yanked into the unnamed register (`linewise` text ends in `\n`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorYank {
    pub text: String,
    pub linewise: bool,
}

/// Reply to `editor_keys`: new state plus any yank the key batch made (only the
/// caller receives `yank`; broadcasts to other watchers omit it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorKeysReply {
    pub state: EditorState,
    pub yank: Option<EditorYank>,
}

fn parse_register_shape(shape: crate::kaijutsu_capnp::RegisterShape) -> kaijutsu_types::editor::RegisterShape {
    use crate::kaijutsu_capnp::RegisterShape as Wire;
    use kaijutsu_types::editor::RegisterShape;
    match shape {
        Wire::Charwise => RegisterShape::Charwise,
        Wire::Linewise => RegisterShape::Linewise,
        Wire::Blockwise => RegisterShape::Blockwise,
    }
}

fn set_register_write(
    mut b: crate::kaijutsu_capnp::register_write::Builder<'_>,
    write: &kaijutsu_types::editor::RegisterWrite,
) {
    use crate::kaijutsu_capnp::RegisterShape as Wire;
    use kaijutsu_types::editor::{RegisterShape, RegisterWriteKind};
    match write.kind {
        RegisterWriteKind::Yank => b.set_yank(()),
        RegisterWriteKind::Delete => b.set_delete(()),
        RegisterWriteKind::Named(c) => b.set_named(c.to_string().as_str()),
    }
    b.set_text(&write.text);
    b.set_shape(match write.shape {
        RegisterShape::Charwise => Wire::Charwise,
        RegisterShape::Linewise => Wire::Linewise,
        RegisterShape::Blockwise => Wire::Blockwise,
    });
}

/// A pushed register write. A named write names one character.
pub(crate) fn parse_register_write(
    r: crate::kaijutsu_capnp::register_write::Reader<'_>,
) -> Result<kaijutsu_types::editor::RegisterWrite, RpcError> {
    use crate::kaijutsu_capnp::register_write::Which;
    use kaijutsu_types::editor::RegisterWriteKind;
    let kind = match r.which().map_err(|e| RpcError::ServerError(format!("register write: {e}")))? {
        Which::Yank(()) => RegisterWriteKind::Yank,
        Which::Delete(()) => RegisterWriteKind::Delete,
        Which::Named(name) => {
            let name = name?.to_string()?;
            let mut chars = name.chars();
            let (Some(c), None) = (chars.next(), chars.next()) else {
                return Err(RpcError::ServerError(format!("a named register write names {name:?}, not one letter")));
            };
            RegisterWriteKind::Named(c)
        }
    };
    Ok(kaijutsu_types::editor::RegisterWrite {
        kind,
        text: r.get_text()?.to_string()?,
        shape: parse_register_shape(r.get_shape()?),
    })
}

/// The `yank` of an `editorKeys` reply: `None` when the field is unset, which
/// is how a kernel that predates it answers too.
fn parse_editor_yank(
    r: &crate::kaijutsu_capnp::kernel::editor_keys_results::Reader<'_>,
) -> Result<Option<EditorYank>, RpcError> {
    if !r.has_yank() {
        return Ok(None);
    }
    let yank = r.get_yank()?;
    Ok(Some(EditorYank { text: yank.get_text()?.to_string()?, linewise: yank.get_linewise() }))
}

/// Parse a capnp `EditorState` reader into the client struct. Shared by the
/// `editor_*` RPC methods and the `EditorEvents` push forwarder.
pub(crate) fn parse_editor_state(
    r: crate::kaijutsu_capnp::editor_state::Reader<'_>,
) -> Result<EditorState, RpcError> {
    let mode = r.get_mode()?.to_string()?;
    let command_line = r.get_command_line()?.to_string()?;
    let message = r.get_message()?.to_string()?;
    Ok(EditorState {
        session: r.get_session(),
        text: r.get_text()?.to_string()?,
        cursor: r.get_cursor(),
        mode: if mode.is_empty() { None } else { Some(mode) },
        dirty: r.get_dirty(),
        command_line: if command_line.is_empty() {
            None
        } else {
            Some(command_line)
        },
        message: if message.is_empty() {
            None
        } else {
            Some(message)
        },
        selection: if r.has_selection() {
            Some(parse_editor_selection(r.get_selection()?)?)
        } else {
            None
        },
        path: r.get_path()?.to_string()?,
        arg_index: r.get_arg_index(),
        arg_count: r.get_arg_count(),
    })
}

/// Parse a capnp `EditorSelection` into the shared selection type.
fn parse_editor_selection(
    r: crate::kaijutsu_capnp::editor_selection::Reader<'_>,
) -> Result<kaijutsu_types::editor::EditorSelection, RpcError> {
    use crate::kaijutsu_capnp::SelectionShape as Wire;
    use kaijutsu_types::editor::{EditorSelection, SelectionShape};
    let shape = match r.get_shape()? {
        Wire::Charwise => SelectionShape::Charwise,
        Wire::Linewise => SelectionShape::Linewise,
        Wire::Blockwise => SelectionShape::Blockwise,
    };
    let spans = r
        .get_spans()?
        .iter()
        .map(|span| span.get_start() as usize..span.get_end() as usize)
        .collect();
    Ok(EditorSelection { shape, spans })
}

/// Schema for a broker tool visible to the current context.
#[derive(Debug, Clone)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub category: String,
    pub input_schema: String,
}

/// Information about an MCP resource
#[derive(Debug, Clone)]
pub struct McpResource {
    /// Resource URI (e.g., "file:///path/to/file")
    pub uri: String,
    /// Resource name
    pub name: String,
    /// Optional description
    pub description: Option<String>,
    /// Optional MIME type
    pub mime_type: Option<String>,
}

/// Read a VFS verdict off the wire (`None` means `Ok`). Must be checked before trusting `data`.
fn vfs_error_kind_from_capnp(
    kind: crate::kaijutsu_capnp::VfsErrorKind,
) -> Option<kaijutsu_types::VfsErrorKind> {
    use crate::kaijutsu_capnp::VfsErrorKind as W;
    use kaijutsu_types::VfsErrorKind as K;
    Some(match kind {
        W::Ok => return None,
        W::NotFound => K::NotFound,
        W::PermissionDenied => K::PermissionDenied,
        W::ReadOnly => K::ReadOnly,
        W::NotADirectory => K::NotADirectory,
        W::IsADirectory => K::IsADirectory,
        W::NotEmpty => K::NotEmpty,
        W::AlreadyExists => K::AlreadyExists,
        W::InvalidPath => K::InvalidPath,
        W::CrossDevice => K::CrossDevice,
        W::TooManySymlinks => K::TooManySymlinks,
        W::NameTooLong => K::NameTooLong,
        W::Disconnected => K::Disconnected,
        W::TimedOut => K::TimedOut,
        W::Io => K::Io,
    })
}

/// Read a gate/capability verdict off the wire. Total match over both enums.
fn refusal_from_capnp(
    r: crate::kaijutsu_capnp::refusal::Reader<'_>,
) -> Result<kaijutsu_types::Refusal, RpcError> {
    use crate::kaijutsu_capnp::AskStatus as WAskStatus;
    use crate::kaijutsu_capnp::RefusalKind as WKind;
    use kaijutsu_types::{AskRef, AskStatus, Refusal, RefusalKind};

    let kind = match r.get_kind()? {
        WKind::Denied => RefusalKind::Denied,
        WKind::Pending => RefusalKind::Pending,
        WKind::GateUnavailable => RefusalKind::GateUnavailable,
        WKind::CapabilityDenied => RefusalKind::CapabilityDenied,
        WKind::FacadeDenied => RefusalKind::FacadeDenied,
        WKind::LoadoutDenied => RefusalKind::LoadoutDenied,
    };
    let reason = r.get_reason()?.to_string()?;
    let subject = r.get_subject()?.to_string()?;
    // Present only when the gate committed a durable row.
    let ask = if r.has_ask() {
        let a = r.get_ask()?;
        let status = match a.get_status()? {
            WAskStatus::Pending => AskStatus::Pending,
            WAskStatus::Claimed => AskStatus::Claimed,
            WAskStatus::Allowed => AskStatus::Allowed,
            WAskStatus::Denied => AskStatus::Denied,
            WAskStatus::Expired => AskStatus::Expired,
            WAskStatus::Abandoned => AskStatus::Abandoned,
        };
        Some(AskRef {
            request_id: a.get_request_id()?.to_string()?,
            status,
        })
    } else {
        None
    };
    // Empty string on the wire means "nothing the caller can run would help".
    let remedy = match r.get_remedy()?.to_string()? {
        s if s.is_empty() => None,
        s => Some(s),
    };

    Ok(Refusal {
        kind,
        reason,
        subject,
        ask,
        remedy,
    })
}

/// A ledger listing: the asks, the generation they were read at, and how
/// many matched before the limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskListing {
    pub generation: i64,
    pub asks: Vec<kaijutsu_types::AskSummary>,
    pub total: u64,
}

/// The ledger's reply to an answer or reassignment.
pub type AskAnswer = Result<kaijutsu_types::AskAnswered, kaijutsu_types::AskAnswerFailure>;

fn set_trace(mut trace: crate::kaijutsu_capnp::trace_context::Builder<'_>) {
    let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
    trace.set_traceparent(&traceparent);
    trace.set_tracestate(&tracestate);
}

#[derive(Debug, thiserror::Error)]
pub enum RpcError {
    #[error("Cap'n Proto error: {0}")]
    Capnp(#[from] capnp::Error),
    #[error("Not in schema: {0}")]
    NotInSchema(#[from] capnp::NotInSchema),
    #[error("UTF-8 error: {0}")]
    Utf8(#[from] std::str::Utf8Error),
    #[error("Not connected to server")]
    NotConnected,
    #[error("Capability no longer valid")]
    CapabilityLost,
    #[error("Server error: {0}")]
    ServerError(String),
    /// The VFS refused, and said why. Branch on `kind` rather than parsing the message.
    #[error("{path}: {kind:?}")]
    Vfs {
        kind: kaijutsu_types::VfsErrorKind,
        path: String,
    },
    /// A gate or capability refused the call. Branch on `.kind` rather than parsing the message.
    #[error("{0}")]
    Refused(kaijutsu_types::Refusal),
    #[error("{0}")]
    Other(String),
}

/// The `PeerCommands` capability `attachPeer` still carries. The kernel never
/// calls it, and its one method is retired, so this serves nothing.
struct NoPeerCommands;

impl crate::kaijutsu_capnp::peer_commands::Server for NoPeerCommands {}

/// Client-side `AudioNodeCommands` Cap'n Proto server (`!Send`, runs in `spawn_local`).
/// Forwards the kernel's requests via `std::sync::mpsc` so any executor can process them.
struct AudioNodeCommandsImpl {
    tx: std::sync::mpsc::Sender<crate::actor::AudioNodeInvocation>,
}

impl crate::kaijutsu_capnp::audio_node_commands::Server for AudioNodeCommandsImpl {
    async fn request(
        self: capnp::capability::Rc<Self>,
        params: crate::kaijutsu_capnp::audio_node_commands::RequestParams,
        mut results: crate::kaijutsu_capnp::audio_node_commands::RequestResults,
    ) -> Result<(), capnp::Error> {
        let action = params
            .get()?
            .get_action()?
            .to_str()
            .unwrap_or_default()
            .to_string();
        let request_params = params.get()?.get_params()?.to_vec();

        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let invocation = crate::actor::AudioNodeInvocation {
            action,
            params: request_params,
            reply: reply_tx,
        };

        // std::sync::mpsc::Sender::send is non-blocking and works from any executor
        self.tx
            .send(invocation)
            .map_err(|_| capnp::Error::failed("audio node handler disconnected".into()))?;

        // Bounded wait: a stalled handler must not hang the kernel's request.
        let response = tokio::time::timeout(
            crate::constants::AUDIO_NODE_REQUEST_TIMEOUT,
            reply_rx,
        )
        .await
        .map_err(|_| {
            capnp::Error::failed(format!(
                "audio node request timed out after {}s waiting for the daemon",
                crate::constants::AUDIO_NODE_REQUEST_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|_| capnp::Error::failed("audio node handler dropped reply".into()))?;

        match response {
            Ok(data) => {
                results.get().set_result(&data);
                Ok(())
            }
            Err(e) => Err(capnp::Error::failed(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use capnp::message::Builder as MessageBuilder;

    /// `write_shell_value` -> `read_shell_value` round-trip.
    fn roundtrip_shell_value(value: &ShellValue) -> ShellValue {
        let mut message = MessageBuilder::new_default();
        write_shell_value(
            message.init_root::<crate::kaijutsu_capnp::shell_value::Builder>(),
            value,
        );
        let reader = message
            .get_root_as_reader::<crate::kaijutsu_capnp::shell_value::Reader>()
            .expect("read back shell_value");
        read_shell_value(reader).expect("decode shell_value")
    }

    /// A kernel that implements no method, as a kernel from before console
    /// assist: every call answers `Unimplemented`.
    struct EmptyKernel;

    impl crate::kaijutsu_capnp::kernel::Server for EmptyKernel {}

    fn run_local<F: std::future::Future<Output = ()>>(f: F) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        tokio::task::LocalSet::new().block_on(&rt, f);
    }

    #[test]
    fn a_kernel_without_console_assist_is_unavailable_old_kernel() {
        use crate::console_assist::{AssistCallError, Unavailable};
        run_local(async {
            let kernel = KernelHandle { kernel: capnp_rpc::new_client(EmptyKernel) };
            let console = kaijutsu_types::ContextId::new();
            let old = |what: &str, error: AssistCallError| {
                assert!(
                    matches!(error, AssistCallError::Unavailable(Unavailable::OldKernel)),
                    "{what}: expected Unavailable(OldKernel), got {error:?}"
                );
            };
            old("status", kernel.console_assist_status(console).await.unwrap_err());
            old("submit", kernel.console_assist_submit(console, "hi").await.unwrap_err());
            old("decide", kernel.console_assist_decide("ask", true).await.unwrap_err());
            old("stop", kernel.console_assist_stop(console).await.unwrap_err());
        });
    }

    #[test]
    fn an_undecodable_assist_answer_is_unavailable_unknown_not_a_transport_error() {
        use crate::console_assist::{AssistCallError, Unavailable};
        use crate::kaijutsu_capnp::{console_assist_state, kernel};
        // A newer kernel's state names a union variant this client lacks. The
        // state is written valid, then its discriminant (the u16 at byte 2 of
        // the data section, after the 8-byte segment table and the 8-byte
        // root pointer) is overwritten with an ordinal beyond the schema.
        let mut message = MessageBuilder::new_default();
        message.init_root::<console_assist_state::Builder>().set_idle("model");
        let mut bytes = capnp::serialize::write_message_to_words(&message);
        bytes[18..20].copy_from_slice(&99u16.to_le_bytes());
        struct FutureKernel(Vec<u8>);
        impl kernel::Server for FutureKernel {
            fn console_assist_status(
                self: std::rc::Rc<Self>,
                _: kernel::ConsoleAssistStatusParams,
                mut results: kernel::ConsoleAssistStatusResults,
            ) -> impl std::future::Future<Output = Result<(), capnp::Error>> + 'static {
                let message = capnp::serialize::read_message_from_flat_slice(
                    &mut &self.0[..],
                    capnp::message::ReaderOptions::new(),
                )
                .unwrap();
                let state = message.get_root::<console_assist_state::Reader>().unwrap();
                results.get().set_state(state).unwrap();
                std::future::ready(Ok(()))
            }
        }
        run_local(async {
            let kernel = KernelHandle { kernel: capnp_rpc::new_client(FutureKernel(bytes)) };
            let error = kernel.console_assist_status(kaijutsu_types::ContextId::new()).await.unwrap_err();
            assert!(matches!(error, AssistCallError::Unavailable(Unavailable::Unknown)), "got {error:?}");
        });
    }

    #[test]
    fn shell_value_bytes_round_trip_is_byte_exact() {
        // NUL + non-UTF-8 byte: exactly what a String-decode or base64 fudge corrupts.
        let original = ShellValue::Bytes(vec![0x00, 0x01, 0xFF, 0xFE, b'h', b'i']);
        assert_eq!(roundtrip_shell_value(&original), original);
        assert_eq!(
            roundtrip_shell_value(&ShellValue::Bytes(vec![])),
            ShellValue::Bytes(vec![])
        );
    }

    #[test]
    fn shell_value_legacy_blob_decodes_to_string() {
        let mut message = MessageBuilder::new_default();
        message
            .init_root::<crate::kaijutsu_capnp::shell_value::Builder>()
            .set_blob("/v/cas/deadbeef");
        let reader = message
            .get_root_as_reader::<crate::kaijutsu_capnp::shell_value::Reader>()
            .unwrap();
        assert_eq!(
            read_shell_value(reader).unwrap(),
            ShellValue::String("/v/cas/deadbeef".into())
        );
    }

    #[test]
    fn parse_output_data_rich_json_round_trip() {
        let mut message = MessageBuilder::new_default();
        let mut builder = message.init_root::<crate::kaijutsu_capnp::output_data::Builder>();
        let rich = serde_json::json!(["a", "b"]);
        builder.set_rich_json(serde_json::to_string(&rich).unwrap().as_str());
        // root left empty — a rich_json-only payload (kj's shape).
        builder.reborrow().init_root(0);

        let reader = message
            .get_root_as_reader::<crate::kaijutsu_capnp::output_data::Reader>()
            .unwrap();
        let data = parse_output_data(reader).expect("parse_output_data");

        assert_eq!(
            data.rich_json,
            Some(rich),
            "rich_json must survive the capnp round trip intact"
        );
        assert!(data.root.is_empty(), "root was never set on the wire");
    }

    #[test]
    fn parse_output_data_no_rich_json_stays_none() {
        let mut message = MessageBuilder::new_default();
        let mut builder = message.init_root::<crate::kaijutsu_capnp::output_data::Builder>();
        builder.reborrow().init_root(0);

        let reader = message
            .get_root_as_reader::<crate::kaijutsu_capnp::output_data::Reader>()
            .unwrap();
        let data = parse_output_data(reader).expect("parse_output_data");

        assert_eq!(data.rich_json, None);
    }

    #[test]
    fn parse_file_attr_round_trip_carries_generation() {
        let mut message = MessageBuilder::new_default();
        {
            let mut builder = message.init_root::<crate::kaijutsu_capnp::file_attr::Builder>();
            builder.set_size(1234);
            builder.set_kind(crate::kaijutsu_capnp::FileType::Directory);
            builder.set_perm(0o755);
            builder.set_mtime_secs(1_700_000_000);
            builder.set_mtime_nanos(42);
            builder.set_nlink(2);
            builder.set_generation(7);
        }
        let reader = message
            .get_root_as_reader::<crate::kaijutsu_capnp::file_attr::Reader>()
            .unwrap();
        let attr = parse_file_attr(reader).expect("parse_file_attr");

        assert_eq!(
            attr,
            FileAttr {
                size: 1234,
                kind: VfsFileType::Directory,
                perm: 0o755,
                mtime_secs: 1_700_000_000,
                mtime_nanos: 42,
                nlink: 2,
                generation: 7,
            }
        );
    }

    /// Encode `Option<StyleColor>` as `(kind, value)` for roundtrip tests.
    fn wire_color(color: Option<kaijutsu_types::StyleColor>) -> (u8, u32) {
        match color {
            None => (0, 0),
            Some(kaijutsu_types::StyleColor::Indexed(n)) => (1, u32::from(n)),
            Some(kaijutsu_types::StyleColor::Rgb(r, g, b)) => (
                2,
                (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b),
            ),
        }
    }

    fn roundtrip_snapshot(snap: &BlockSnapshot) -> BlockSnapshot {
        let mut message = MessageBuilder::new_default();
        let mut builder = message.init_root::<crate::kaijutsu_capnp::block_snapshot::Builder>();

        // Set ID
        {
            let mut id = builder.reborrow().init_id();
            id.set_context_id(snap.id.context_id.as_bytes());
            id.set_principal_id(snap.id.principal_id.as_bytes());
            id.set_seq(snap.id.seq);
        }

        // Set parent_id if present (DAG edge — also the subtask edge for
        // BlockKind::Task; no dedicated wire field needed).
        if let Some(ref parent) = snap.parent_id {
            builder.set_has_parent_id(true);
            let mut pid = builder.reborrow().init_parent_id();
            pid.set_context_id(parent.context_id.as_bytes());
            pid.set_principal_id(parent.principal_id.as_bytes());
            pid.set_seq(parent.seq);
        } else {
            builder.set_has_parent_id(false);
        }

        // Set kind
        builder.set_kind(match snap.kind {
            BlockKind::Text => crate::kaijutsu_capnp::BlockKind::Text,
            BlockKind::Thinking => crate::kaijutsu_capnp::BlockKind::Thinking,
            BlockKind::ToolCall => crate::kaijutsu_capnp::BlockKind::ToolCall,
            BlockKind::ToolResult => crate::kaijutsu_capnp::BlockKind::ToolResult,
            BlockKind::Drift => crate::kaijutsu_capnp::BlockKind::Drift,
            BlockKind::File => crate::kaijutsu_capnp::BlockKind::File,
            BlockKind::Error => crate::kaijutsu_capnp::BlockKind::Error,
            BlockKind::Notification => crate::kaijutsu_capnp::BlockKind::Notification,
            BlockKind::Resource => crate::kaijutsu_capnp::BlockKind::Resource,
            BlockKind::Trace => crate::kaijutsu_capnp::BlockKind::Trace,
            BlockKind::Task => crate::kaijutsu_capnp::BlockKind::Task,
        });

        // Set role
        builder.set_role(match snap.role {
            Role::User => crate::kaijutsu_capnp::Role::User,
            Role::Model => crate::kaijutsu_capnp::Role::Model,
            Role::System => crate::kaijutsu_capnp::Role::System,
            Role::Tool => crate::kaijutsu_capnp::Role::Tool,
            Role::Asset => crate::kaijutsu_capnp::Role::Asset,
        });

        // Set status
        builder.set_status(match snap.status {
            Status::Pending => crate::kaijutsu_capnp::Status::Pending,
            Status::Running => crate::kaijutsu_capnp::Status::Running,
            Status::Done => crate::kaijutsu_capnp::Status::Done,
            Status::Error => crate::kaijutsu_capnp::Status::Error,
            Status::Draft => crate::kaijutsu_capnp::Status::Draft,
            Status::Waiting => crate::kaijutsu_capnp::Status::Waiting,
        });

        builder.set_content(&snap.content);
        builder.set_collapsed(snap.collapsed);
        builder.set_ephemeral(snap.ephemeral);
        builder.set_excluded(snap.excluded);
        builder.set_created_at(snap.created_at);

        // Set file_path if present
        if let Some(ref path) = snap.file_path {
            builder.set_file_path(path);
        }

        // Set tool_kind if present
        if let Some(tk) = snap.tool_kind {
            builder.set_has_tool_kind(true);
            builder.set_tool_kind(match tk {
                ToolKind::Shell => crate::kaijutsu_capnp::ToolKind::Shell,
                ToolKind::Mcp => crate::kaijutsu_capnp::ToolKind::Mcp,
                ToolKind::Builtin => crate::kaijutsu_capnp::ToolKind::Builtin,
                ToolKind::Hosted => crate::kaijutsu_capnp::ToolKind::Hosted,
            });
        }

        // Set notification payload if present (D-36).
        if let Some(ref payload) = snap.notification {
            builder.set_has_notification_payload(true);
            let mut np = builder.reborrow().init_notification_payload();
            np.set_instance(&payload.instance);
            np.set_kind(match payload.kind {
                kaijutsu_types::NotificationKind::ToolAdded => {
                    crate::kaijutsu_capnp::NotificationKind::ToolAdded
                }
                kaijutsu_types::NotificationKind::ToolRemoved => {
                    crate::kaijutsu_capnp::NotificationKind::ToolRemoved
                }
                kaijutsu_types::NotificationKind::Log => {
                    crate::kaijutsu_capnp::NotificationKind::Log
                }
                kaijutsu_types::NotificationKind::ToolChanged => {
                    crate::kaijutsu_capnp::NotificationKind::ToolChanged
                }
                kaijutsu_types::NotificationKind::PromptsChanged => {
                    crate::kaijutsu_capnp::NotificationKind::PromptsChanged
                }
                kaijutsu_types::NotificationKind::Coalesced => {
                    crate::kaijutsu_capnp::NotificationKind::Coalesced
                }
                kaijutsu_types::NotificationKind::ToolLoaded => {
                    crate::kaijutsu_capnp::NotificationKind::ToolLoaded
                }
            });
            if let Some(level) = payload.level {
                np.set_has_level(true);
                np.set_level(match level {
                    kaijutsu_types::LogLevel::Trace => crate::kaijutsu_capnp::LogLevel::Trace,
                    kaijutsu_types::LogLevel::Debug => crate::kaijutsu_capnp::LogLevel::Debug,
                    kaijutsu_types::LogLevel::Info => crate::kaijutsu_capnp::LogLevel::Info,
                    kaijutsu_types::LogLevel::Warn => crate::kaijutsu_capnp::LogLevel::Warn,
                    kaijutsu_types::LogLevel::Error => crate::kaijutsu_capnp::LogLevel::Error,
                });
            }
            if !payload.tools.is_empty() {
                let mut tools_builder = np
                    .reborrow()
                    .init_tools(payload.tools.len() as u32);
                for (i, name) in payload.tools.iter().enumerate() {
                    tools_builder.set(i as u32, name);
                }
            }
            if let Some(count) = payload.count {
                np.set_has_count(true);
                np.set_count(count as u32);
            }
            if let Some(ref detail) = payload.detail {
                np.set_detail(detail);
            }
        }

        // Set resource payload if present (Phase 3 — D-42).
        if let Some(ref payload) = snap.resource {
            builder.set_has_resource_payload(true);
            let mut rp = builder.reborrow().init_resource_payload();
            rp.set_instance(&payload.instance);
            rp.set_uri(&payload.uri);
            if let Some(ref mime) = payload.mime_type {
                rp.set_has_mime_type(true);
                rp.set_mime_type(mime);
            }
            if let Some(size) = payload.size {
                rp.set_has_size(true);
                rp.set_size(size);
            }
            if let Some(ref text) = payload.text {
                rp.set_has_text(true);
                rp.set_text(text);
            }
            if let Some(ref blob) = payload.blob_base64 {
                rp.set_has_blob(true);
                rp.set_blob_base64(blob);
            }
            if let Some(ref parent) = payload.parent_resource_block_id {
                rp.set_has_parent_resource_block_id(true);
                let mut pid = rp.reborrow().init_parent_resource_block_id();
                pid.set_context_id(parent.context_id.as_bytes());
                pid.set_principal_id(parent.principal_id.as_bytes());
                pid.set_seq(parent.seq);
            }
        }

        if let Some(tick) = snap.tick {
            builder.set_has_tick(true);
            builder.set_tick(tick.get());
        }

        if let Some(ref track) = snap.track {
            builder.set_has_track(true);
            builder.set_track(track.as_str());
        }

        if let Some(ref signature) = snap.signature {
            builder.set_has_signature(true);
            builder.set_signature(signature);
        }

        // Task lifecycle status ("" on the wire means Open/default, same
        // convention as content_type/Plain — see kaijutsu-server's
        // set_block_snapshot).
        if snap.task_status != kaijutsu_types::TaskStatus::default() {
            builder.set_task_status(snap.task_status.as_str());
        }

        // Kernel-derived summary ("" on the wire means none, same convention
        // as content_type/task_status).
        if let Some(ref summary) = snap.summary {
            builder.set_summary(summary);
        }

        // The player's edge at submit time.
        if let Some(ref edge_block) = snap.edge_block {
            builder.set_has_edge_block_id(true);
            let mut eid = builder.reborrow().init_edge_block_id();
            eid.set_context_id(edge_block.context_id.as_bytes());
            eid.set_principal_id(edge_block.principal_id.as_bytes());
            eid.set_seq(edge_block.seq);
        }
        if let Some(shown) = snap.edge_shown {
            builder.set_has_edge_shown(true);
            builder.set_edge_shown(shown);
        }
        if let Some(ref input_source) = snap.input_source {
            builder.set_input_source(input_source);
        }

        // Styled spans + provenance, encoded exactly the way the server's
        // `set_block_snapshot` does (0 = none, 1 = indexed, 2 = packed rgb);
        // a snapshot carrying neither writes neither field.
        if !snap.style_spans.is_empty() {
            let mut list = builder
                .reborrow()
                .init_style_spans(snap.style_spans.len() as u32);
            for (i, span) in snap.style_spans.iter().enumerate() {
                let mut b = list.reborrow().get(i as u32);
                b.set_start(span.start);
                b.set_end(span.end);
                let (fg_kind, fg_value) = wire_color(span.fg);
                b.set_fg_kind(fg_kind);
                b.set_fg_value(fg_value);
                let (bg_kind, bg_value) = wire_color(span.bg);
                b.set_bg_kind(bg_kind);
                b.set_bg_value(bg_value);
                b.set_attrs(span.attrs.0);
            }
        }
        if let Some(ref tag) = snap.provenance {
            builder.set_provenance_transform(&tag.transform);
            builder.set_provenance_version(tag.version);
        }

        // Parse back
        let reader = message
            .get_root_as_reader::<crate::kaijutsu_capnp::block_snapshot::Reader>()
            .unwrap();
        parse_block_snapshot(&reader).unwrap()
    }

    /// Structured output containing only rich JSON remains present on snapshot
    /// reads, even when it has no node tree or headers.
    #[test]
    fn parse_block_snapshot_attaches_rich_json_only_output() {
        let mut message = MessageBuilder::new_default();
        let mut builder = message.init_root::<crate::kaijutsu_capnp::block_snapshot::Builder>();

        let id = BlockId {
            context_id: ContextId::new(),
            principal_id: PrincipalId::new(),
            seq: 1,
        };
        {
            let mut id_builder = builder.reborrow().init_id();
            id_builder.set_context_id(id.context_id.as_bytes());
            id_builder.set_principal_id(id.principal_id.as_bytes());
            id_builder.set_seq(id.seq);
        }
        builder.set_kind(crate::kaijutsu_capnp::BlockKind::ToolResult);
        builder.set_role(crate::kaijutsu_capnp::Role::Tool);
        builder.set_status(crate::kaijutsu_capnp::Status::Done);
        builder.set_content("bass\nbassline");

        let rich = serde_json::json!(["bass", "bassline"]);
        {
            let mut od = builder.reborrow().init_output_data();
            od.set_rich_json(serde_json::to_string(&rich).unwrap().as_str());
            od.reborrow().init_root(0);
        }

        let reader = message
            .get_root_as_reader::<crate::kaijutsu_capnp::block_snapshot::Reader>()
            .unwrap();
        let parsed = parse_block_snapshot(&reader).expect("parse_block_snapshot");

        let output = parsed.output.expect(
            "a rich_json-only OutputData must still attach — it is exactly a kj block's shape",
        );
        assert_eq!(output.rich_json, Some(rich), "rich_json must survive the round trip");
        assert!(output.root.is_empty(), "test premise: no node tree on the wire");
    }

    /// A snapshot message with the required fields, then whatever `fill` adds.
    fn snapshot_message(
        fill: impl FnOnce(&mut crate::kaijutsu_capnp::block_snapshot::Builder<'_>),
    ) -> MessageBuilder<capnp::message::HeapAllocator> {
        let mut message = MessageBuilder::new_default();
        let mut builder = message.init_root::<crate::kaijutsu_capnp::block_snapshot::Builder>();
        let id = BlockId::new(ContextId::new(), PrincipalId::new(), 1);
        set_block_id_builder(&mut builder.reborrow().init_id(), &id);
        builder.set_kind(crate::kaijutsu_capnp::BlockKind::Error);
        builder.set_content("body");
        fill(&mut builder);
        message
    }

    fn parse_message(
        message: &MessageBuilder<capnp::message::HeapAllocator>,
    ) -> Result<BlockSnapshot, RpcError> {
        let reader = message
            .get_root_as_reader::<crate::kaijutsu_capnp::block_snapshot::Reader>()
            .unwrap();
        parse_block_snapshot(&reader)
    }

    #[test]
    fn a_corrupt_text_field_is_an_error_and_not_an_absent_field() {
        const BAD: capnp::text::Reader<'static> = capnp::text::Reader(&[0xff, 0xfe]);
        type Fill = fn(&mut crate::kaijutsu_capnp::block_snapshot::Builder<'_>);
        let cases: [(&str, Fill); 6] = [
            ("stderr", |b| {
                b.set_has_stderr(true);
                b.set_stderr(BAD);
            }),
            ("signature", |b| {
                b.set_has_signature(true);
                b.set_signature(BAD);
            }),
            ("sourceModel", |b| b.set_source_model(BAD)),
            ("sourceContext", |b| b.set_source_context(&[1, 2, 3])),
            ("errorPayload.detail", |b| {
                b.set_has_error_payload(true);
                b.reborrow().init_error_payload().set_detail(BAD);
            }),
            ("resourcePayload.uri", |b| {
                b.set_has_resource_payload(true);
                b.reborrow().init_resource_payload().set_uri(BAD);
            }),
        ];
        for (field, fill) in cases {
            let parsed = parse_message(&snapshot_message(fill));
            let error = parsed.expect_err(&format!("corrupt {field} parsed as absent"));
            assert!(error.to_string().contains(field), "{field}: {error}");
        }
    }

    /// The same message with the one value that differs between `a` and `b`
    /// replaced by an enumerant no schema defines.
    fn unknown_enumerant(
        build: impl Fn(u8) -> MessageBuilder<capnp::message::HeapAllocator>,
    ) -> Vec<u8> {
        let mut first = Vec::new();
        capnp::serialize::write_message(&mut first, &build(0)).unwrap();
        let mut second = Vec::new();
        capnp::serialize::write_message(&mut second, &build(1)).unwrap();
        // Block ids are random, so compare from the end, where the payload sits.
        let at = (0..first.len())
            .rev()
            .find(|&i| first[i] != second[i])
            .expect("the two messages differ");
        first[at] = 200;
        first
    }

    /// A newer kernel's category must cost the payload, not the block or the
    /// feed that carried it.
    #[test]
    fn an_unknown_payload_enumerant_keeps_the_block() {
        use crate::kaijutsu_capnp::ErrorCategory as Wire;
        let id = BlockId::new(ContextId::new(), PrincipalId::new(), 1);
        let bytes = unknown_enumerant(|which| {
            let mut message = MessageBuilder::new_default();
            let mut b = message.init_root::<crate::kaijutsu_capnp::block_snapshot::Builder>();
            set_block_id_builder(&mut b.reborrow().init_id(), &id);
            b.set_kind(crate::kaijutsu_capnp::BlockKind::Error);
            b.set_content("body");
            b.set_has_error_payload(true);
            b.init_error_payload()
                .set_category(if which == 0 { Wire::Tool } else { Wire::Stream });
            message
        });
        let message = capnp::serialize::read_message(&mut bytes.as_slice(), Default::default()).unwrap();
        let reader = message
            .get_root::<crate::kaijutsu_capnp::block_snapshot::Reader>()
            .unwrap();
        let parsed = parse_block_snapshot(&reader).expect("the block survives");
        assert_eq!(parsed.content, "body");
        assert!(parsed.error.is_none(), "no category to report: {:?}", parsed.error);
    }

    #[test]
    fn output_presence_survives_snapshot_decoding() {
        for present in [false, true] {
            let mut message = MessageBuilder::new_default();
            let mut builder = message.init_root::<crate::kaijutsu_capnp::block_snapshot::Builder>();
            let id = BlockId::new(ContextId::new(), PrincipalId::new(), 1);
            set_block_id_builder(&mut builder.reborrow().init_id(), &id);
            builder.set_kind(crate::kaijutsu_capnp::BlockKind::ToolResult);
            builder.set_content("plain stdout");
            if present { builder.init_output_data(); }
            let reader = message.get_root_as_reader::<crate::kaijutsu_capnp::block_snapshot::Reader>().unwrap();
            let parsed = parse_block_snapshot(&reader).unwrap();
            assert_eq!(parsed.output.is_some(), present, "snapshot must preserve output pointer presence");
            assert_eq!(parsed.content, "plain stdout");
        }
    }

    #[test]
    fn test_parse_block_snapshot_tick_roundtrip() {
        let id = BlockId {
            context_id: ContextId::new(),
            principal_id: PrincipalId::new(),
            seq: 1,
        };
        // A materialized timeline cell carries its tick across the wire.
        let snap = BlockSnapshotBuilder::new(id, BlockKind::Text)
            .tick(Tick::new(42))
            .build();
        assert_eq!(roundtrip_snapshot(&snap).tick, Some(Tick::new(42)));

        // An ordinary block has no tick, and absence roundtrips as None.
        let plain = BlockSnapshotBuilder::new(id, BlockKind::Text).build();
        assert_eq!(roundtrip_snapshot(&plain).tick, None);
    }

    #[test]
    fn track_capnp_roundtrip() {
        let id = BlockId {
            context_id: ContextId::new(),
            principal_id: PrincipalId::new(),
            seq: 1,
        };
        // Some(track) survives.
        let snap = BlockSnapshotBuilder::new(id, BlockKind::Text)
            .track(TrackId::new("bass").unwrap())
            .build();
        assert_eq!(
            roundtrip_snapshot(&snap).track,
            Some(TrackId::new("bass").unwrap())
        );

        // None ⇔ hasTrack=false: an ordinary block roundtrips with track absent.
        let plain = BlockSnapshotBuilder::new(id, BlockKind::Text).build();
        assert_eq!(roundtrip_snapshot(&plain).track, None);
    }

    #[test]
    fn test_parse_block_snapshot_signature_roundtrip() {
        let id = BlockId {
            context_id: ContextId::new(),
            principal_id: PrincipalId::new(),
            seq: 1,
        };
        // A signed Thinking block carries its reasoning-continuity token across
        // the wire verbatim.
        let snap = BlockSnapshotBuilder::new(id, BlockKind::Thinking)
            .signature("sig_xyz")
            .build();
        assert_eq!(
            roundtrip_snapshot(&snap).signature.as_deref(),
            Some("sig_xyz")
        );

        // A block with no signature roundtrips as None (hasSignature=false).
        let plain = BlockSnapshotBuilder::new(id, BlockKind::Text).build();
        assert_eq!(roundtrip_snapshot(&plain).signature, None);
    }

    #[test]
    fn test_parse_block_snapshot_excluded_roundtrip() {
        let id = BlockId {
            context_id: ContextId::new(),
            principal_id: PrincipalId::new(),
            seq: 1,
        };

        // A user-excluded block carries excluded=true across the wire.
        let snap = BlockSnapshotBuilder::new(id, BlockKind::Text)
            .excluded(true)
            .build();
        assert!(
            roundtrip_snapshot(&snap).excluded,
            "excluded=true must survive the capnp round trip"
        );

        // An ordinary (non-excluded) block roundtrips with excluded=false.
        let plain = BlockSnapshotBuilder::new(id, BlockKind::Text).build();
        assert!(
            !roundtrip_snapshot(&plain).excluded,
            "excluded=false must survive the capnp round trip"
        );
    }

    /// `order_key` is internal-only and omitted from the wire; wire-carried fields survive.
    #[test]
    fn test_parse_block_snapshot_drops_internal_fields_by_design() {
        let id = BlockId {
            context_id: ContextId::new(),
            principal_id: PrincipalId::new(),
            seq: 1,
        };
        let mut snap = BlockSnapshotBuilder::new(id, BlockKind::Text)
            .excluded(true)
            .ephemeral(true)
            .tick(Tick::new(7))
            .style_spans(vec![kaijutsu_types::StyleSpan {
                start: 0,
                end: 2,
                fg: Some(kaijutsu_types::StyleColor::Indexed(4)),
                bg: None,
                attrs: kaijutsu_types::StyleAttrs::BOLD,
            }])
            .provenance(kaijutsu_types::ProvenanceTag {
                transform: "ansi-strip".to_string(),
                version: 1,
            })
            .build();
        // Internal bookkeeping — never on the wire.
        snap.order_key = Some("a0".to_string());

        let round_tripped = roundtrip_snapshot(&snap);

        // Wire-carried fields survive.
        assert!(round_tripped.excluded, "excluded is on the wire");
        assert!(round_tripped.ephemeral, "ephemeral is on the wire");
        assert_eq!(round_tripped.tick, Some(Tick::new(7)), "tick is on the wire");
        assert_eq!(
            round_tripped.style_spans, snap.style_spans,
            "style_spans are on the wire"
        );
        assert_eq!(
            round_tripped.provenance, snap.provenance,
            "provenance is on the wire"
        );

        // The internal field is intentionally absent from the wire and must
        // decode to its default, not silently carry the sender's in-memory
        // value.
        assert_eq!(round_tripped.order_key, None, "order_key is not on the wire");
    }

    #[test]
    fn test_parse_block_snapshot_created_at_roundtrip() {
        let id = BlockId {
            context_id: ContextId::new(),
            principal_id: PrincipalId::new(),
            seq: 1,
        };

        // Fixed historical timestamp (not `now_millis()`).
        const FIXED_PAST_MS: u64 = 946_684_800_000;

        let snap = BlockSnapshotBuilder::new(id, BlockKind::Text)
            .created_at(FIXED_PAST_MS)
            .build();
        assert_eq!(
            roundtrip_snapshot(&snap).created_at,
            FIXED_PAST_MS,
            "created_at must survive the capnp round trip, not fall back to now_millis()"
        );
    }

    /// Zero-value decision for `created_at`: the server writes it
    /// unconditionally (never omits the field), so a wire value of 0 means
    /// the *sender's* `created_at` was genuinely 0 — a bug upstream, or a
    /// malformed/ancient peer — not "field not set". We propagate 0
    /// faithfully rather than treating it as a sentinel and substituting
    /// `now_millis()`: an obviously-bogus 1970 timestamp is easy to notice
    /// and debug downstream (e.g. a context parked at the extreme end of
    /// the time well's idle-age ring), whereas silently substituting "now"
    /// would make a real upstream defect indistinguishable from a
    /// correctly-timestamped fresh block — the exact silent-fallback shape
    /// this fix exists to close.
    #[test]
    fn test_parse_block_snapshot_created_at_zero_propagates_faithfully() {
        let id = BlockId {
            context_id: ContextId::new(),
            principal_id: PrincipalId::new(),
            seq: 1,
        };

        let snap = BlockSnapshotBuilder::new(id, BlockKind::Text)
            .created_at(0)
            .build();
        assert_eq!(
            roundtrip_snapshot(&snap).created_at,
            0,
            "created_at=0 must propagate faithfully, not be masked by a now_millis() fallback"
        );
    }

    /// Task block round-trip (household-agent arc, docs/tasks.md): create →
    /// capnp serialize → deserialize → same `kind`/`task_status`/`content`/
    /// `parent_id`. Covers every non-default `TaskStatus` (the default,
    /// Open, is covered by the "plain block" empty-string-fallback case
    /// below — the wire convention `"" == Open` needs its own assertion,
    /// not just "whatever the enum's Default happens to be").
    #[test]
    fn test_task_block_capnp_roundtrip() {
        let ctx = ContextId::new();
        let principal = PrincipalId::new();
        let id = BlockId {
            context_id: ctx,
            principal_id: principal,
            seq: 1,
        };

        for status in [
            kaijutsu_types::TaskStatus::Open,
            kaijutsu_types::TaskStatus::InProgress,
            kaijutsu_types::TaskStatus::Done,
            kaijutsu_types::TaskStatus::Cancelled,
        ] {
            let snap = kaijutsu_types::BlockSnapshotBuilder::new(id, BlockKind::Task)
                .role(Role::Tool)
                .content("Buy milk")
                .task_status(status)
                .build();
            let round_tripped = roundtrip_snapshot(&snap);
            assert_eq!(round_tripped.kind, BlockKind::Task, "status={status:?}");
            assert_eq!(round_tripped.task_status, status, "status={status:?}");
            assert_eq!(round_tripped.content, "Buy milk", "status={status:?}");
        }

        // Subtask: parent_id round-trips too (the ordinary DAG edge, no
        // task-specific wire field needed).
        let parent_id = id;
        let child_id = BlockId {
            context_id: ctx,
            principal_id: principal,
            seq: 2,
        };
        let subtask = kaijutsu_types::BlockSnapshotBuilder::new(child_id, BlockKind::Task)
            .role(Role::Tool)
            .content("Buy oat milk")
            .task_status(kaijutsu_types::TaskStatus::Open)
            .parent_id(parent_id)
            .build();
        let round_tripped = roundtrip_snapshot(&subtask);
        assert_eq!(round_tripped.parent_id, Some(parent_id));

        // "" on the wire falls back to Open — an ordinary (non-task) block
        // never wrote task_status, so it must decode as the default, not an
        // error or garbage value.
        let plain = BlockSnapshotBuilder::new(id, BlockKind::Text).build();
        assert_eq!(
            roundtrip_snapshot(&plain).task_status,
            kaijutsu_types::TaskStatus::Open
        );
    }

    /// Kernel-derived summary (docs/issues.md, "Thinking folds to a summary
    /// line once the player has moved on") survives the wire, and "" falls
    /// back to `None` — same "empty = unset" convention as task_status.
    #[test]
    fn test_thinking_summary_capnp_roundtrip() {
        let id = BlockId {
            context_id: ContextId::new(),
            principal_id: PrincipalId::new(),
            seq: 1,
        };

        let snap = kaijutsu_types::BlockSnapshotBuilder::new(id, BlockKind::Thinking)
            .role(Role::Model)
            .content("Hmm. Let me think about this carefully.")
            .summary("Let me think about this carefully")
            .build();
        let round_tripped = roundtrip_snapshot(&snap);
        assert_eq!(
            round_tripped.summary,
            Some("Let me think about this carefully".to_string())
        );

        // A block that never got a summary must decode as None, not Some("").
        let plain = BlockSnapshotBuilder::new(id, BlockKind::Thinking).build();
        assert_eq!(roundtrip_snapshot(&plain).summary, None);
    }

    #[test]
    fn test_input_source_capnp_roundtrip() {
        let id = BlockId {
            context_id: ContextId::new(),
            principal_id: PrincipalId::new(),
            seq: 1,
        };
        let snap = BlockSnapshotBuilder::new(id, BlockKind::Text)
            .role(Role::User)
            .input_source("android-speech")
            .build();
        assert_eq!(
            roundtrip_snapshot(&snap).input_source.as_deref(),
            Some("android-speech")
        );

        let typed = BlockSnapshotBuilder::new(id, BlockKind::Text)
            .role(Role::User)
            .build();
        assert_eq!(roundtrip_snapshot(&typed).input_source, None);
    }

    /// Submit-time edge survives round-trip; absence decodes as `None`.
    #[test]
    fn test_edge_capnp_roundtrip() {
        let id = BlockId {
            context_id: ContextId::new(),
            principal_id: PrincipalId::new(),
            seq: 1,
        };
        let edge_block = BlockId {
            context_id: ContextId::new(),
            principal_id: PrincipalId::new(),
            seq: 7,
        };

        let snap = kaijutsu_types::BlockSnapshotBuilder::new(id, BlockKind::Text)
            .role(Role::User)
            .content("reply to that")
            .edge_block(edge_block)
            .edge_shown(12)
            .build();
        let round_tripped = roundtrip_snapshot(&snap);
        assert_eq!(round_tripped.edge_block, Some(edge_block));
        assert_eq!(round_tripped.edge_shown, Some(12));

        // A block with no edge must decode both fields as None.
        let plain = BlockSnapshotBuilder::new(id, BlockKind::Text).build();
        let round_tripped_plain = roundtrip_snapshot(&plain);
        assert_eq!(round_tripped_plain.edge_block, None);
        assert_eq!(round_tripped_plain.edge_shown, None);
    }

    /// Styled spans + provenance survive round-trip (covers both `Indexed` and `Rgb` colors).
    #[test]
    fn test_style_spans_capnp_roundtrip() {
        let id = BlockId {
            context_id: ContextId::new(),
            principal_id: PrincipalId::new(),
            seq: 1,
        };

        let spans = vec![
            // Indexed fg, no bg, two attribute bits.
            kaijutsu_types::StyleSpan {
                start: 0,
                end: 5,
                fg: Some(kaijutsu_types::StyleColor::Indexed(9)),
                bg: None,
                attrs: kaijutsu_types::StyleAttrs::BOLD
                    | kaijutsu_types::StyleAttrs::UNDERLINE,
            },
            // Truecolor fg with a byte-distinct r/g/b (a packing that swapped
            // two components would survive 0x808080), indexed bg, no attrs.
            kaijutsu_types::StyleSpan {
                start: 5,
                end: 11,
                fg: Some(kaijutsu_types::StyleColor::Rgb(0x12, 0x34, 0x56)),
                bg: Some(kaijutsu_types::StyleColor::Indexed(255)),
                attrs: kaijutsu_types::StyleAttrs::default(),
            },
            // Attributes with no color at all — the "kind 0" path.
            kaijutsu_types::StyleSpan {
                start: 11,
                end: 12,
                fg: None,
                bg: None,
                attrs: kaijutsu_types::StyleAttrs::ITALIC
                    | kaijutsu_types::StyleAttrs::STRIKETHROUGH
                    | kaijutsu_types::StyleAttrs::BLINK,
            },
        ];

        let snap = BlockSnapshotBuilder::new(id, BlockKind::ToolResult)
            .role(Role::Tool)
            .content("hello world!")
            .style_spans(spans.clone())
            .provenance(kaijutsu_types::ProvenanceTag {
                transform: "ansi-strip".to_string(),
                version: 3,
            })
            .build();

        let round_tripped = roundtrip_snapshot(&snap);
        assert_eq!(
            round_tripped.style_spans, spans,
            "every span field must survive the capnp round trip"
        );
        assert_eq!(
            round_tripped.provenance,
            Some(kaijutsu_types::ProvenanceTag {
                transform: "ansi-strip".to_string(),
                version: 3,
            }),
            "the provenance tag must survive the capnp round trip"
        );
        // The content is the projection; the spans never edit it.
        assert_eq!(round_tripped.content, "hello world!");
    }

    #[test]
    fn test_style_spans_absent_decodes_as_empty() {
        let id = BlockId {
            context_id: ContextId::new(),
            principal_id: PrincipalId::new(),
            seq: 1,
        };

        let plain = BlockSnapshotBuilder::new(id, BlockKind::Text)
            .content("no styling here")
            .build();
        let round_tripped = roundtrip_snapshot(&plain);
        assert!(
            round_tripped.style_spans.is_empty(),
            "an unstyled block must decode with no spans"
        );
        assert_eq!(
            round_tripped.provenance, None,
            "an empty provenanceTransform means no tag, not a tag with an empty name"
        );
    }

    #[test]
    fn test_parse_block_snapshot_file_path_roundtrip() {
        let ctx = ContextId::new();
        let agent = PrincipalId::new();
        let id = BlockId {
            context_id: ctx,
            principal_id: agent,
            seq: 1,
        };

        let snap = BlockSnapshotBuilder::new(id, BlockKind::File)
            .role(Role::Asset)
            .status(Status::Done)
            .content("file content here")
            .file_path("/src/main.rs")
            .build();

        let parsed = roundtrip_snapshot(&snap);

        assert_eq!(parsed.file_path.as_deref(), Some("/src/main.rs"));
        assert_eq!(parsed.kind, BlockKind::File);
        assert_eq!(parsed.role, Role::Asset);
    }

    #[test]
    fn test_parse_block_snapshot_no_file_path() {
        let ctx = ContextId::new();
        let agent = PrincipalId::new();
        let id = BlockId {
            context_id: ctx,
            principal_id: agent,
            seq: 2,
        };

        let snap = BlockSnapshotBuilder::new(id, BlockKind::Text)
            .role(Role::User)
            .status(Status::Done)
            .content("hello")
            .build();

        let parsed = roundtrip_snapshot(&snap);

        assert_eq!(parsed.file_path, None);
        assert_eq!(parsed.kind, BlockKind::Text);
    }

    #[test]
    fn test_parse_block_snapshot_tool_kind_roundtrip() {
        let ctx = ContextId::new();
        let agent = PrincipalId::new();
        let id = BlockId {
            context_id: ctx,
            principal_id: agent,
            seq: 3,
        };

        let snap = BlockSnapshotBuilder::new(id, BlockKind::ToolCall)
            .role(Role::Model)
            .status(Status::Done)
            .content("{}")
            .tool_kind(ToolKind::Mcp)
            .build();

        let parsed = roundtrip_snapshot(&snap);

        assert_eq!(parsed.tool_kind, Some(ToolKind::Mcp));
    }

    // NotificationPayload capnp roundtrip tests

    fn notif_ctx_id() -> BlockId {
        BlockId {
            context_id: ContextId::new(),
            principal_id: PrincipalId::system(),
            seq: 42,
        }
    }

    #[test]
    fn test_notification_payload_capnp_roundtrip_full() {
        // Exercise every field populated at once — the "happy path" for a
        // Log notification (most populated kind).
        let id = notif_ctx_id();
        let payload = kaijutsu_types::NotificationPayload {
            instance: "gpal".into(),
            kind: kaijutsu_types::NotificationKind::Log,
            level: Some(kaijutsu_types::LogLevel::Warn),
            tools: vec!["consult_gemini".into()],
            count: Some(3),
            detail: Some("upstream timeout; retrying".into()),
        };
        let snap = BlockSnapshotBuilder::new(id, BlockKind::Text)
            .role(Role::System)
            .content("[gpal] warn: upstream timeout; retrying")
            .notification_payload(payload.clone())
            .build();

        let parsed = roundtrip_snapshot(&snap);

        assert_eq!(parsed.kind, BlockKind::Notification);
        assert_eq!(parsed.notification, Some(payload));
    }

    #[test]
    fn test_notification_payload_capnp_roundtrip_minimal() {
        // Minimal payload: only `instance` + `kind` populated. This locks
        // the `has_*` flag / empty-string-sentinel discipline: a None on
        // encode must round-trip back to None, not Some("") or Some(0).
        let id = notif_ctx_id();
        let payload = kaijutsu_types::NotificationPayload {
            instance: "builtin.block".into(),
            kind: kaijutsu_types::NotificationKind::PromptsChanged,
            level: None,
            tools: Vec::new(),
            count: None,
            detail: None,
        };
        let snap = BlockSnapshotBuilder::new(id, BlockKind::Text)
            .role(Role::System)
            .notification_payload(payload.clone())
            .build();

        let parsed = roundtrip_snapshot(&snap);

        let parsed_payload = parsed.notification.expect("notification must survive");
        assert_eq!(parsed_payload.instance, "builtin.block");
        assert_eq!(
            parsed_payload.kind,
            kaijutsu_types::NotificationKind::PromptsChanged
        );
        assert_eq!(parsed_payload.level, None, "has_level=false must yield None");
        assert!(
            parsed_payload.tools.is_empty(),
            "empty tools list must roundtrip empty"
        );
        assert_eq!(parsed_payload.count, None, "has_count=false must yield None");
        assert_eq!(parsed_payload.detail, None, "empty detail must yield None");
    }

    #[test]
    fn test_notification_payload_capnp_roundtrip_all_kind_variants() {
        // One test per NotificationKind variant — catches a mis-ordered
        // capnp enum ordinal (e.g. `toolAdded @1; toolRemoved @0` swap)
        // which would silently alias ToolAdded ↔ ToolRemoved on the wire.
        let id = notif_ctx_id();
        let kinds = [
            kaijutsu_types::NotificationKind::ToolAdded,
            kaijutsu_types::NotificationKind::ToolRemoved,
            kaijutsu_types::NotificationKind::Log,
            kaijutsu_types::NotificationKind::PromptsChanged,
            kaijutsu_types::NotificationKind::Coalesced,
            kaijutsu_types::NotificationKind::ToolChanged,
        ];
        for kind in kinds {
            let payload = kaijutsu_types::NotificationPayload {
                instance: "svc".into(),
                kind,
                level: None,
                tools: Vec::new(),
                count: None,
                detail: None,
            };
            let snap = BlockSnapshotBuilder::new(id, BlockKind::Text)
                .role(Role::System)
                .notification_payload(payload.clone())
                .build();
            let parsed = roundtrip_snapshot(&snap);
            assert_eq!(
                parsed.notification.map(|p| p.kind),
                Some(kind),
                "NotificationKind::{:?} did not roundtrip through capnp",
                kind,
            );
        }
    }

    #[test]
    fn test_resource_payload_capnp_roundtrip_text_full() {
        // Full text-variant ResourcePayload with every optional field set.
        let id = notif_ctx_id();
        let parent_id = BlockId {
            context_id: id.context_id,
            principal_id: id.principal_id,
            seq: 42,
        };
        let payload = kaijutsu_types::ResourcePayload {
            instance: "gpal".into(),
            uri: "file:///tmp/note.md".into(),
            mime_type: Some("text/markdown".into()),
            size: Some(1337),
            text: Some("# hello\nworld".into()),
            blob_base64: None,
            parent_resource_block_id: Some(parent_id),
        };
        let snap = BlockSnapshotBuilder::new(id, BlockKind::Text)
            .role(Role::System)
            .content("[gpal] file:///tmp/note.md (text/markdown)")
            .resource_payload(payload.clone())
            .build();

        let parsed = roundtrip_snapshot(&snap);

        assert_eq!(parsed.kind, BlockKind::Resource);
        assert_eq!(parsed.resource, Some(payload));
    }

    #[test]
    fn test_resource_payload_capnp_roundtrip_blob_minimal() {
        // Blob variant with the minimum that still distinguishes it from
        // text (hasBlob=true, hasText=false). Locks the has_* flag discipline
        // for the text/blob exclusion contract.
        let id = notif_ctx_id();
        let payload = kaijutsu_types::ResourcePayload {
            instance: "bevy_brp".into(),
            uri: "screen://capture/0".into(),
            mime_type: None,
            size: None,
            text: None,
            blob_base64: Some("AAAA".into()),
            parent_resource_block_id: None,
        };
        let snap = BlockSnapshotBuilder::new(id, BlockKind::Text)
            .role(Role::System)
            .resource_payload(payload.clone())
            .build();

        let parsed = roundtrip_snapshot(&snap);

        let parsed_payload = parsed.resource.expect("resource must survive");
        assert_eq!(parsed_payload.instance, "bevy_brp");
        assert_eq!(parsed_payload.uri, "screen://capture/0");
        assert_eq!(parsed_payload.mime_type, None, "has_mime_type=false must yield None");
        assert_eq!(parsed_payload.size, None, "has_size=false must yield None");
        assert_eq!(parsed_payload.text, None, "has_text=false must yield None");
        assert_eq!(parsed_payload.blob_base64, Some("AAAA".into()));
        assert_eq!(parsed_payload.parent_resource_block_id, None);
    }

    #[test]
    fn test_notification_payload_capnp_roundtrip_all_log_levels() {
        // Same ordinal-aliasing risk for LogLevel. One test per variant.
        let id = notif_ctx_id();
        let levels = [
            kaijutsu_types::LogLevel::Trace,
            kaijutsu_types::LogLevel::Debug,
            kaijutsu_types::LogLevel::Info,
            kaijutsu_types::LogLevel::Warn,
            kaijutsu_types::LogLevel::Error,
        ];
        for level in levels {
            let payload = kaijutsu_types::NotificationPayload {
                instance: "svc".into(),
                kind: kaijutsu_types::NotificationKind::Log,
                level: Some(level),
                tools: Vec::new(),
                count: None,
                detail: Some("m".into()),
            };
            let snap = BlockSnapshotBuilder::new(id, BlockKind::Text)
                .role(Role::System)
                .notification_payload(payload.clone())
                .build();
            let parsed = roundtrip_snapshot(&snap);
            assert_eq!(
                parsed.notification.and_then(|p| p.level),
                Some(level),
                "LogLevel::{:?} did not roundtrip through capnp",
                level,
            );
        }
    }

    #[test]
    fn pinned_slot_distinguishes_zero_from_an_absent_wire_field() {
        for slot in [None, Some(0), Some(9)] {
            let mut message = MessageBuilder::new_default();
            let mut builder = message.init_root::<crate::kaijutsu_capnp::context_handle_info::Builder>();
            builder.set_id(&[7u8; 16]);
            if let Some(digit) = slot {
                builder.set_pinned_slot(digit as i8);
            }
            assert_eq!(parse_context_info(&builder.into_reader()).unwrap().pinned_slot, slot);
        }
    }

    #[test]
    fn test_parse_context_info_last_activity_at_roundtrip() {
        let mut message = MessageBuilder::new_default();
        let mut builder =
            message.init_root::<crate::kaijutsu_capnp::context_handle_info::Builder>();
        builder.set_id(&[7u8; 16]);
        builder.set_last_activity_at(1234);
        let reader = message
            .get_root_as_reader::<crate::kaijutsu_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed = parse_context_info(&reader).unwrap();
        assert_eq!(parsed.last_activity_at, Some(1234));

        // Unset (default 0) must normalize to None, not Some(0).
        let mut message2 = MessageBuilder::new_default();
        let mut builder2 =
            message2.init_root::<crate::kaijutsu_capnp::context_handle_info::Builder>();
        builder2.set_id(&[7u8; 16]);
        let reader2 = message2
            .get_root_as_reader::<crate::kaijutsu_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed2 = parse_context_info(&reader2).unwrap();
        assert_eq!(parsed2.last_activity_at, None);
    }

    /// `contextUsedPct`: `-1.0` sentinel decodes as `None`, distinct from a real `0.0%`.
    #[test]
    fn test_parse_context_info_usage_sentinel_roundtrip() {
        // Unknown window: nothing set on the wire (old server, or the
        // model has no configured window) — contextUsedPct's schema
        // default (-1.0) must decode as None, never Some(0.0).
        let mut message = MessageBuilder::new_default();
        let mut builder =
            message.init_root::<crate::kaijutsu_capnp::context_handle_info::Builder>();
        builder.set_id(&[9u8; 16]);
        let reader = message
            .get_root_as_reader::<crate::kaijutsu_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed = parse_context_info(&reader).unwrap();
        assert_eq!(parsed.context_window, None);
        assert_eq!(parsed.context_used_tokens, None);
        assert_eq!(
            parsed.context_used_pct, None,
            "unset contextUsedPct must decode as unknown, not Some(0.0)"
        );

        // Known window, freshly-used context: a real Some(0.0) must
        // survive intact.
        let mut message2 = MessageBuilder::new_default();
        let mut builder2 =
            message2.init_root::<crate::kaijutsu_capnp::context_handle_info::Builder>();
        builder2.set_id(&[9u8; 16]);
        builder2.set_context_window(200_000);
        builder2.set_context_used_pct(0.0);
        let reader2 = message2
            .get_root_as_reader::<crate::kaijutsu_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed2 = parse_context_info(&reader2).unwrap();
        assert_eq!(parsed2.context_window, Some(200_000));
        assert_eq!(
            parsed2.context_used_pct,
            Some(0.0),
            "a genuinely 0%-used known window must NOT be confused with unknown"
        );

        // A real mid-range usage value round-trips exactly too.
        let mut message3 = MessageBuilder::new_default();
        let mut builder3 =
            message3.init_root::<crate::kaijutsu_capnp::context_handle_info::Builder>();
        builder3.set_id(&[9u8; 16]);
        builder3.set_context_window(200_000);
        builder3.set_context_used_tokens(50_000);
        builder3.set_context_used_pct(25.0);
        let reader3 = message3
            .get_root_as_reader::<crate::kaijutsu_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed3 = parse_context_info(&reader3).unwrap();
        assert_eq!(parsed3.context_window, Some(200_000));
        assert_eq!(parsed3.context_used_tokens, Some(50_000));
        assert_eq!(parsed3.context_used_pct, Some(25.0));
    }

    #[test]
    fn test_parse_context_info_cache_health_roundtrip() {
        // Unset: an old server, or a context that never completed a call.
        let mut message = MessageBuilder::new_default();
        let mut builder =
            message.init_root::<crate::kaijutsu_capnp::context_handle_info::Builder>();
        builder.set_id(&[11u8; 16]);
        let reader = message
            .get_root_as_reader::<crate::kaijutsu_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed = parse_context_info(&reader).unwrap();
        assert_eq!(parsed.last_call_at, None);
        assert_eq!(parsed.cache_read_tokens, None);
        assert_eq!(parsed.cache_write_tokens, None);
        assert_eq!(parsed.cache_ttl_secs, None);
        assert_eq!(parsed.input_tokens, None);
        assert_eq!(parsed.cost, None);

        // Set: a completed Claude call with an Extended-TTL breakpoint.
        let mut message2 = MessageBuilder::new_default();
        let mut builder2 =
            message2.init_root::<crate::kaijutsu_capnp::context_handle_info::Builder>();
        builder2.set_id(&[11u8; 16]);
        builder2.set_last_call_at(1_725_000_000_000);
        builder2.set_cache_read_tokens(800);
        builder2.set_cache_write_tokens(100);
        builder2.set_cache_ttl_secs(3600);
        builder2.set_input_tokens(40_000);
        let reader2 = message2
            .get_root_as_reader::<crate::kaijutsu_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed2 = parse_context_info(&reader2).unwrap();
        assert_eq!(parsed2.last_call_at, Some(1_725_000_000_000));
        assert_eq!(parsed2.cache_read_tokens, Some(800));
        assert_eq!(parsed2.cache_write_tokens, Some(100));
        assert_eq!(parsed2.cache_ttl_secs, Some(3600));
        assert_eq!(parsed2.input_tokens, Some(40_000));
    }

    /// Cost rides as micro-dollars plus the priced and unpriced call counts;
    /// no calls at all is no cost, and unpriced calls alone are an unknown
    /// cost, not a zero one.
    #[test]
    fn test_parse_context_info_cost_roundtrip() {
        let parse = |micros: u64, priced: u64, unpriced: u64| {
            let mut message = MessageBuilder::new_default();
            let mut builder = message.init_root::<crate::kaijutsu_capnp::context_handle_info::Builder>();
            builder.set_id(&[12u8; 16]);
            builder.set_cost_micros(micros);
            builder.set_cost_priced_calls(priced);
            builder.set_cost_unpriced_calls(unpriced);
            let reader = message
                .get_root_as_reader::<crate::kaijutsu_capnp::context_handle_info::Reader>()
                .unwrap();
            parse_context_info(&reader).unwrap().cost
        };
        assert_eq!(parse(0, 0, 0), None);
        assert_eq!(parse(1_240_000, 5, 0), Some(ContextCost { micros: 1_240_000, priced_calls: 5, unpriced_calls: 0 }));
        assert_eq!(parse(0, 0, 3), Some(ContextCost { micros: 0, priced_calls: 0, unpriced_calls: 3 }));
        assert_eq!(parse(900, 2, 1), Some(ContextCost { micros: 900, priced_calls: 2, unpriced_calls: 1 }));
    }

    /// `background*` sentinels: unset -> `None`/`0`, `exited(0)` -> `Some(0)`, killed(`-1`) -> `None`.
    #[test]
    fn test_parse_context_info_background_sentinel_roundtrip() {
        // Nothing ever backgrounded in this context: every field must
        // decode as the honest "none" sentinel.
        let mut message = MessageBuilder::new_default();
        let mut builder =
            message.init_root::<crate::kaijutsu_capnp::context_handle_info::Builder>();
        builder.set_id(&[11u8; 16]);
        let reader = message
            .get_root_as_reader::<crate::kaijutsu_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed = parse_context_info(&reader).unwrap();
        assert_eq!(parsed.background_running_count, 0);
        assert_eq!(parsed.background_oldest_running_started_at, None);
        assert_eq!(parsed.background_last_finished_at, None);
        assert_eq!(parsed.background_last_finished_status, None);
        assert_eq!(
            parsed.background_last_exit_code, None,
            "unset backgroundLastExitCode (-1 schema default) must decode as unknown, not Some(-1)"
        );

        // Two still running, anchored on the oldest one's start time.
        let mut message2 = MessageBuilder::new_default();
        let mut builder2 =
            message2.init_root::<crate::kaijutsu_capnp::context_handle_info::Builder>();
        builder2.set_id(&[11u8; 16]);
        builder2.set_background_running_count(2);
        builder2.set_background_oldest_running_started_at(1_000);
        let reader2 = message2
            .get_root_as_reader::<crate::kaijutsu_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed2 = parse_context_info(&reader2).unwrap();
        assert_eq!(parsed2.background_running_count, 2);
        assert_eq!(parsed2.background_oldest_running_started_at, Some(1_000));
        assert_eq!(parsed2.background_last_finished_at, None);

        // A genuinely successful exit(0) must round-trip as Some(0), never
        // confused with "killed"/"no exit code" (-1).
        let mut message3 = MessageBuilder::new_default();
        let mut builder3 =
            message3.init_root::<crate::kaijutsu_capnp::context_handle_info::Builder>();
        builder3.set_id(&[11u8; 16]);
        builder3.set_background_last_finished_at(5_000);
        builder3.set_background_last_finished_status("exited");
        builder3.set_background_last_exit_code(0);
        let reader3 = message3
            .get_root_as_reader::<crate::kaijutsu_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed3 = parse_context_info(&reader3).unwrap();
        assert_eq!(parsed3.background_last_finished_at, Some(5_000));
        assert_eq!(parsed3.background_last_finished_status, Some("exited".to_string()));
        assert_eq!(
            parsed3.background_last_exit_code,
            Some(0),
            "a genuinely successful exit(0) must NOT be confused with the -1 'no exit code' sentinel"
        );

        // A killed process: no exit code at all — must decode as None, not
        // a fabricated 0 or the -1 wire sentinel leaking through.
        let mut message4 = MessageBuilder::new_default();
        let mut builder4 =
            message4.init_root::<crate::kaijutsu_capnp::context_handle_info::Builder>();
        builder4.set_id(&[11u8; 16]);
        builder4.set_background_last_finished_at(6_000);
        builder4.set_background_last_finished_status("killed");
        builder4.set_background_last_exit_code(-1);
        let reader4 = message4
            .get_root_as_reader::<crate::kaijutsu_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed4 = parse_context_info(&reader4).unwrap();
        assert_eq!(parsed4.background_last_finished_status, Some("killed".to_string()));
        assert_eq!(parsed4.background_last_exit_code, None);
    }

    #[test]
    fn test_parse_context_info_track_id_roundtrip() {
        let mut message = MessageBuilder::new_default();
        let mut builder =
            message.init_root::<crate::kaijutsu_capnp::context_handle_info::Builder>();
        builder.set_id(&[7u8; 16]);
        builder.set_track_id("bass");
        let reader = message
            .get_root_as_reader::<crate::kaijutsu_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed = parse_context_info(&reader).unwrap();
        assert_eq!(parsed.track_id.as_deref(), Some("bass"));

        // Unset (old wire / unattached) must normalize to None.
        let mut message2 = MessageBuilder::new_default();
        let mut builder2 =
            message2.init_root::<crate::kaijutsu_capnp::context_handle_info::Builder>();
        builder2.set_id(&[7u8; 16]);
        let reader2 = message2
            .get_root_as_reader::<crate::kaijutsu_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed2 = parse_context_info(&reader2).unwrap();
        assert_eq!(parsed2.track_id, None);
    }

    /// `TrackInfo` round-trips through `parse_track_info` — every field,
    /// including the attached-context list.
    #[test]
    fn test_parse_track_info_roundtrip() {
        let mut message = MessageBuilder::new_default();
        let mut builder = message.init_root::<crate::kaijutsu_capnp::track_info::Builder>();
        builder.set_id("bass");
        builder.set_score_context_id(&[3u8; 16]);
        builder.set_playing(true);
        builder.set_playhead_tick(1234);
        builder.set_period_us(500_000);
        builder.set_beats_per_phrase(32);
        builder.set_beat_count(99);
        builder.set_last_epoch_ns(1_700_000_000_000_000_000);
        builder.set_clock_kind("system");
        {
            let mut att = builder.reborrow().init_attached(2);
            att.set(0, &[1u8; 16]);
            att.set(1, &[2u8; 16]);
        }
        let reader = message
            .get_root_as_reader::<crate::kaijutsu_capnp::track_info::Reader>()
            .unwrap();
        let parsed = parse_track_info(&reader).unwrap();
        assert_eq!(parsed.id, "bass");
        assert_eq!(parsed.score_context_id, ContextId::from_bytes([3u8; 16]));
        assert!(parsed.playing);
        assert_eq!(parsed.playhead_tick, 1234);
        assert_eq!(parsed.period_us, 500_000);
        assert_eq!(parsed.beats_per_phrase, 32);
        assert_eq!(parsed.beat_count, 99);
        assert_eq!(parsed.last_epoch_ns, 1_700_000_000_000_000_000);
        assert_eq!(parsed.clock_kind, "system");
        assert_eq!(
            parsed.attached,
            vec![ContextId::from_bytes([1u8; 16]), ContextId::from_bytes([2u8; 16])]
        );
    }

    #[test]
    fn test_parse_peer_info_roundtrip() {
        let mut message = MessageBuilder::new_default();
        let mut builder = message.init_root::<crate::kaijutsu_capnp::peer_info::Builder>();
        builder.set_nick("mcp/toad");
        builder.set_attached_at(1_754_800_000_000);

        let reader = message
            .get_root_as_reader::<crate::kaijutsu_capnp::peer_info::Reader>()
            .unwrap();
        let parsed = parse_peer_info(&reader).unwrap();

        assert_eq!(parsed.nick, "mcp/toad");
        assert_eq!(parsed.attached_at, 1_754_800_000_000);
    }

    #[test]
    fn test_parse_context_info_hud_roundtrip() {
        let mut message = MessageBuilder::new_default();
        let mut builder = message.init_root::<crate::kaijutsu_capnp::context_handle_info::Builder>();
        builder.set_id(&[7u8; 16]);
        let reader = message
            .get_root_as_reader::<crate::kaijutsu_capnp::context_handle_info::Reader>()
            .unwrap();
        let empty = parse_context_info(&reader).unwrap();
        assert_eq!(empty.hud, kaijutsu_types::ContextHud::default());

        let mut message = MessageBuilder::new_default();
        let mut builder = message.init_root::<crate::kaijutsu_capnp::context_handle_info::Builder>();
        builder.set_id(&[8u8; 16]);
        builder.set_model_effort("none");
        builder.set_turn_in_flight(true);
        builder.set_is_council_backend(true);
        builder.set_held_refusal(true);
        builder.set_control_count(2);
        builder.set_decide_program("haiku");
        builder.set_gate_label("jev-1.13");
        builder.set_bump_streak(1);
        builder.set_bump_limit(3);
        builder.set_last_bump_flavor("network");
        builder.set_judging_tool("shell_write");
        builder.set_judging_started_at(1_700_000_001_000);
        builder.set_vibe("🌊");
        builder.set_council_phase("thinking");
        builder.set_council_tps(58.4);
        builder.set_council_ttft_ms(140);
        builder.set_council_entropy("▂▃▅▂");
        let reader = message
            .get_root_as_reader::<crate::kaijutsu_capnp::context_handle_info::Reader>()
            .unwrap();
        let full = parse_context_info(&reader).unwrap();
        assert_eq!(full.hud.model_effort.as_deref(), Some("none"));
        assert!(full.hud.turn_in_flight);
        assert!(full.hud.is_council_backend);
        assert!(full.hud.held_refusal);
        assert_eq!(full.hud.control_count, 2);
        assert_eq!(full.hud.decide_program.as_deref(), Some("haiku"));
        assert_eq!(full.hud.gate_label.as_deref(), Some("jev-1.13"));
        assert_eq!(full.hud.bump_streak, 1);
        assert_eq!(full.hud.bump_limit, 3);
        assert_eq!(full.hud.last_bump_flavor.as_deref(), Some("network"));
        assert_eq!(full.hud.judging_tool.as_deref(), Some("shell_write"));
        assert_eq!(full.hud.judging_started_at, Some(1_700_000_001_000));
        assert_eq!(full.hud.vibe.as_deref(), Some("🌊"));
        assert_eq!(full.hud.council_phase.as_deref(), Some("thinking"));
        assert!((full.hud.council_tps.unwrap() - 58.4).abs() < 0.01);
        assert_eq!(full.hud.council_ttft_ms, Some(140));
        assert_eq!(full.hud.council_entropy.as_deref(), Some("▂▃▅▂"));
    }
}
