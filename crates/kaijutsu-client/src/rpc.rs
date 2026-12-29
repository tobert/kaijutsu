//! Cap'n Proto RPC client for kaijutsu
//!
//! Provides typed interface to the World and Kernel capabilities.

use kaijutsu_wire::{
    DecodeError, parse_block_id, parse_block_snapshot, set_block_id,
};
use capnp_rpc::{RpcSystem, rpc_twoparty_capnp, twoparty};
use futures::AsyncReadExt;
use kaijutsu_types::{ContextId, KernelId};
use kaijutsu_types::{
    BlockFilter, BlockId, BlockKind, BlockQuery, BlockSnapshot, 
    DriftKind, InputEdge, PrincipalId, Role,
    Status, ToolKind,
};
use russh::ChannelStream;
use russh::client::Msg;
use tokio_util::compat::TokioAsyncReadCompatExt;

use crate::ui_capnp::ui_world;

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

#[derive(Clone)]
enum RpcWorld {
    Ui(ui_world::Client),
    Audio(crate::audio_capnp::audio_world::Client),
}

/// RPC client wrapper
///
/// Holds the World capability bootstrapped from the server (`UiWorld` on
/// `kaijutsu-ui` or `AudioWorld` on `kaijutsu-audio`).
///
/// IMPORTANT: Must be created and used within a `tokio::task::LocalSet` context
/// because capnp-rpc's RpcSystem is not Send.
#[derive(Clone)]
pub struct RpcClient {
    world: RpcWorld,
    /// Aborts the RPC system task when the last RpcClient clone is dropped.
    /// This closes the underlying stream, causing the server to detect
    /// the disconnect and stop its FlowBus bridge task.
    _rpc_guard: RpcSystemGuard,
    /// Shared list of muxed subsystem `RpcSystemGuard`s opened by any
    /// `KernelHandle` derived from this client, so [`Self::abort`] aborts
    /// every multiplexed subsystem task cleanly.
    mux_guards: std::rc::Rc<std::cell::RefCell<Vec<RpcSystemGuard>>>,
    /// Terminal abort flag shared with derived `SubsystemMux`es so an in-flight
    /// lazy subsystem bind that finishes after [`Self::abort`] aborts its new
    /// guard immediately instead of reviving a dead client.
    aborted: std::rc::Rc<std::cell::Cell<bool>>,
    /// Retained SSH session for opening multiplexed subsystem channels and
    /// clean disconnect/keepalive. Immutable `Rc` (no `RefCell`) so
    /// `open_subsystem(&self, ...)` never holds a `RefCell` borrow across `.await`.
    ssh_session: Option<std::rc::Rc<crate::ssh::SshClient>>,
}

impl RpcClient {
    /// Initialize UI RPC over an SSH channel stream (`kaijutsu-ui`).
    ///
    /// MUST be called within a `tokio::task::LocalSet::run_until()` context.
    pub async fn new(channel_stream: ChannelStream<Msg>) -> Result<Self, RpcError> {
        let compat_stream = TokioAsyncReadCompatExt::compat(channel_stream);
        Self::from_stream(compat_stream).await
    }

    /// Initialize audio-rig RPC over an SSH channel stream (`kaijutsu-audio`),
    /// without opening `kaijutsu-ui`.
    ///
    /// MUST be called within a `tokio::task::LocalSet::run_until()` context.
    pub async fn new_audio(channel_stream: ChannelStream<Msg>) -> Result<Self, RpcError> {
        let compat_stream = TokioAsyncReadCompatExt::compat(channel_stream);
        Self::from_audio_stream(compat_stream).await
    }

    /// Initialize UI RPC from any AsyncRead+AsyncWrite stream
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
            kaijutsu_wire::ui_reader_options(),
        ));

        let mut rpc_system = RpcSystem::new(rpc_network, None);
        let world: ui_world::Client = rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);

        // Spawn the RPC system to run in the background (requires LocalSet).
        // Store the abort handle so we can cancel it when the connection drops.
        let handle = tokio::task::spawn_local(rpc_system);
        let rpc_guard = RpcSystemGuard(std::rc::Rc::new(RpcSystemGuardInner(handle.abort_handle())));

        Ok(Self {
            world: RpcWorld::Ui(world),
            _rpc_guard: rpc_guard,
            mux_guards: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            aborted: std::rc::Rc::new(std::cell::Cell::new(false)),
            ssh_session: None,
        })
    }

    /// Initialize audio-rig RPC (`AudioWorld`) from any AsyncRead+AsyncWrite stream.
    pub async fn from_audio_stream<S>(stream: S) -> Result<Self, RpcError>
    where
        S: futures::AsyncRead + futures::AsyncWrite + Unpin + 'static,
    {
        let (reader, writer) = stream.split();

        let rpc_network = Box::new(twoparty::VatNetwork::new(
            futures::io::BufReader::new(reader),
            futures::io::BufWriter::new(writer),
            rpc_twoparty_capnp::Side::Client,
            kaijutsu_wire::audio_reader_options(),
        ));

        let mut rpc_system = RpcSystem::new(rpc_network, None);
        let world: crate::audio_capnp::audio_world::Client =
            rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);

        let handle = tokio::task::spawn_local(rpc_system);
        let rpc_guard = RpcSystemGuard(std::rc::Rc::new(RpcSystemGuardInner(handle.abort_handle())));

        Ok(Self {
            world: RpcWorld::Audio(world),
            _rpc_guard: rpc_guard,
            mux_guards: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            aborted: std::rc::Rc::new(std::cell::Cell::new(false)),
            ssh_session: None,
        })
    }

    /// Retain the SSH session handle for clean disconnect and keepalive.
    pub fn retain_ssh_session(&mut self, ssh: crate::ssh::SshClient) {
        self.ssh_session = Some(std::rc::Rc::new(ssh));
    }

    /// Immediately abort the primary and all muxed Cap'n Proto RPC system tasks
    /// and close the underlying SSH channels, even if detached command tasks
    /// still hold `RpcClient` or `KernelHandle` clones.
    pub fn abort(&self) {
        self.aborted.set(true);
        self._rpc_guard.0.0.abort();
        for guard in self.mux_guards.borrow().iter() {
            guard.0.0.abort();
        }
    }

    /// Get current identity from the server
    #[tracing::instrument(skip(self), name = "rpc_client.whoami")]
    pub async fn whoami(&self) -> Result<Identity, RpcError> {
        match &self.world {
            RpcWorld::Ui(world) => {
                let request = world.whoami_request();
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
            RpcWorld::Audio(world) => {
                let request = world.whoami_request();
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
        }
    }

    /// Bind to the server's UI kernel, returning the shared kernel capability and ID.
    /// No per-client state is attached; attach lifecycle lives at `kj attach` and `attach_peer`.
    #[tracing::instrument(skip(self), name = "rpc_client.bind_kernel")]
    pub async fn bind_kernel(&self) -> Result<(KernelHandle, KernelId), RpcError> {
        let RpcWorld::Ui(world) = &self.world else {
            return Err(RpcError::Other(
                "bind_kernel called on an audio-rig RpcClient; use bind_audio".into(),
            ));
        };
        let mut request = world.bind_ui_request();
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        request.get().set_wire_version(kaijutsu_types::UI_WIRE_VERSION);
        let response = request.send().promise.await?;
        let reader = response.get()?;

        let kernel_wire_version = reader.get_wire_version();
        if kernel_wire_version != kaijutsu_types::UI_WIRE_VERSION {
            return Err(RpcError::Other(kaijutsu_types::wire_version_mismatch_message(
                kaijutsu_types::UI_WIRE_VERSION,
                kernel_wire_version,
            )));
        }

        let kernel = reader.get_kernel()?;
        let kernel_id = parse_kernel_id(reader.get_kernel_id()?)?;
        let mux = std::rc::Rc::new(std::cell::RefCell::new(SubsystemMux {
            ssh_session: self.ssh_session.clone(),
            console: None,
            console_unavailable: false,
            control: None,
            audio: None,
            guards: self.mux_guards.clone(),
            aborted: self.aborted.clone(),
            console_init: std::rc::Rc::new(tokio::sync::Mutex::new(())),
            control_init: std::rc::Rc::new(tokio::sync::Mutex::new(())),
            audio_init: std::rc::Rc::new(tokio::sync::Mutex::new(())),
        }));

        Ok((
            KernelHandle {
                kernel,
                audio_only: false,
                mux,
            },
            kernel_id,
        ))
    }

    /// Bind directly to `kaijutsu-audio` (`AudioWorld.bindAudio`) without
    /// touching `kaijutsu-ui`. Used by audio rig daemons (`KeyRole::Audio`).
    #[tracing::instrument(skip(self), name = "rpc_client.bind_audio")]
    pub async fn bind_audio(&self) -> Result<(KernelHandle, KernelId), RpcError> {
        let RpcWorld::Audio(world) = &self.world else {
            return Err(RpcError::Other(
                "bind_audio called on a UI RpcClient; connect via connect_ssh_audio".into(),
            ));
        };
        let mut request = world.bind_audio_request();
        {
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = request.get().init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        request.get().set_wire_version(kaijutsu_types::AUDIO_WIRE_VERSION);
        let response = request.send().promise.await?;
        let reader = response.get()?;

        let server_wire_version = reader.get_wire_version();
        if server_wire_version != kaijutsu_types::AUDIO_WIRE_VERSION {
            return Err(RpcError::Other(kaijutsu_types::wire_version_mismatch_message(
                kaijutsu_types::AUDIO_WIRE_VERSION,
                server_wire_version,
            )));
        }

        let audio = reader.get_audio()?;
        let kernel_id = parse_kernel_id(reader.get_kernel_id()?)?;
        let stub_ui: crate::ui_capnp::ui_kernel::Client = capnp_rpc::new_client(AudioOnlyUiStub);
        let mux = std::rc::Rc::new(std::cell::RefCell::new(SubsystemMux {
            ssh_session: self.ssh_session.clone(),
            console: None,
            console_unavailable: true,
            control: None,
            audio: Some(audio),
            guards: self.mux_guards.clone(),
            aborted: self.aborted.clone(),
            console_init: std::rc::Rc::new(tokio::sync::Mutex::new(())),
            control_init: std::rc::Rc::new(tokio::sync::Mutex::new(())),
            audio_init: std::rc::Rc::new(tokio::sync::Mutex::new(())),
        }));

        Ok((
            KernelHandle {
                kernel: stub_ui,
                audio_only: true,
                mux,
            },
            kernel_id,
        ))
    }
}

struct AudioOnlyUiStub;
impl crate::ui_capnp::ui_kernel::Server for AudioOnlyUiStub {}

#[derive(Debug, Clone)]
pub struct Identity {
    pub username: String,
    pub display_name: String,
    /// Authenticated principal (server-stamped).
    pub principal_id: PrincipalId,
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

struct SubsystemMux {
    ssh_session: Option<std::rc::Rc<crate::ssh::SshClient>>,
    console: Option<crate::console_capnp::console::Client>,
    console_unavailable: bool,
    control: Option<crate::control_capnp::control::Client>,
    audio: Option<crate::audio_capnp::audio::Client>,
    guards: std::rc::Rc<std::cell::RefCell<Vec<RpcSystemGuard>>>,
    aborted: std::rc::Rc<std::cell::Cell<bool>>,
    console_init: std::rc::Rc<tokio::sync::Mutex<()>>,
    control_init: std::rc::Rc<tokio::sync::Mutex<()>>,
    audio_init: std::rc::Rc<tokio::sync::Mutex<()>>,
}

fn spawn_subsystem_rpc(
    channel: russh::Channel<russh::client::Msg>,
    options: capnp::message::ReaderOptions,
) -> RpcSystem<rpc_twoparty_capnp::Side> {
    let stream = TokioAsyncReadCompatExt::compat(channel.into_stream());
    let (reader, writer) = stream.split();
    let network = Box::new(twoparty::VatNetwork::new(
        futures::io::BufReader::new(reader),
        futures::io::BufWriter::new(writer),
        rpc_twoparty_capnp::Side::Client,
        options,
    ));
    RpcSystem::new(network, None)
}

/// Handle to a bound UI kernel capability (or standalone audio-rig capability)
/// plus lazy multiplexed handles for `kaijutsu-console`, `kaijutsu-control`,
/// and `kaijutsu-audio` on the same authenticated SSH connection.
#[derive(Clone)]
pub struct KernelHandle {
    kernel: crate::ui_capnp::ui_kernel::Client,
    audio_only: bool,
    mux: std::rc::Rc<std::cell::RefCell<SubsystemMux>>,
}

impl KernelHandle {
    /// A handle on an in-process UI kernel capability.
    #[cfg(test)]
    pub(crate) fn for_test(kernel: crate::ui_capnp::ui_kernel::Client) -> Self {
        let mux = std::rc::Rc::new(std::cell::RefCell::new(SubsystemMux {
            ssh_session: None,
            console: None,
            console_unavailable: true,
            control: None,
            audio: None,
            guards: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            aborted: std::rc::Rc::new(std::cell::Cell::new(false)),
            console_init: std::rc::Rc::new(tokio::sync::Mutex::new(())),
            control_init: std::rc::Rc::new(tokio::sync::Mutex::new(())),
            audio_init: std::rc::Rc::new(tokio::sync::Mutex::new(())),
        }));
        Self {
            kernel,
            audio_only: false,
            mux,
        }
    }

    /// A handle on an in-process UI kernel capability plus an in-process console capability.
    #[cfg(test)]
    pub(crate) fn for_test_with_console(
        kernel: crate::ui_capnp::ui_kernel::Client,
        console: crate::console_capnp::console::Client,
    ) -> Self {
        let mux = std::rc::Rc::new(std::cell::RefCell::new(SubsystemMux {
            ssh_session: None,
            console: Some(console),
            console_unavailable: false,
            control: None,
            audio: None,
            guards: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            aborted: std::rc::Rc::new(std::cell::Cell::new(false)),
            console_init: std::rc::Rc::new(tokio::sync::Mutex::new(())),
            control_init: std::rc::Rc::new(tokio::sync::Mutex::new(())),
            audio_init: std::rc::Rc::new(tokio::sync::Mutex::new(())),
        }));
        Self {
            kernel,
            audio_only: false,
            mux,
        }
    }

    /// A handle on an in-process console capability.
    #[cfg(test)]
    pub(crate) fn for_console_test(console: crate::console_capnp::console::Client) -> Self {
        let ui: crate::ui_capnp::ui_kernel::Client = capnp_rpc::new_client(tests::EmptyKernel);
        let mux = std::rc::Rc::new(std::cell::RefCell::new(SubsystemMux {
            ssh_session: None,
            console: Some(console),
            console_unavailable: false,
            control: None,
            audio: None,
            guards: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
            aborted: std::rc::Rc::new(std::cell::Cell::new(false)),
            console_init: std::rc::Rc::new(tokio::sync::Mutex::new(())),
            control_init: std::rc::Rc::new(tokio::sync::Mutex::new(())),
            audio_init: std::rc::Rc::new(tokio::sync::Mutex::new(())),
        }));
        Self {
            kernel: ui,
            audio_only: false,
            mux,
        }
    }

    async fn open_channel(&self, subsystem: &str) -> Result<russh::Channel<russh::client::Msg>, RpcError> {
        let ssh = self
            .mux
            .borrow()
            .ssh_session
            .clone()
            .ok_or_else(|| RpcError::Other(format!("cannot open {subsystem}: no retained SSH session")))?;
        let chan = ssh
            .open_subsystem(subsystem)
            .await
            .map_err(|e| match e {
                crate::ssh::SshError::SubsystemRefused { subsystem } => {
                    RpcError::SubsystemRefused { subsystem }
                }
                other => RpcError::Other(format!("SSH subsystem {subsystem} refused: {other}")),
            })?;
        Ok(chan)
    }

    async fn console_client(&self) -> Result<crate::console_capnp::console::Client, RpcError> {
        let aborted = self.mux.borrow().aborted.clone();
        if aborted.get() {
            return Err(RpcError::NotConnected);
        }
        if let Some(c) = self.mux.borrow().console.clone() {
            return Ok(c);
        }
        let init_lock = self.mux.borrow().console_init.clone();
        let _guard = init_lock.lock().await;
        if aborted.get() {
            return Err(RpcError::NotConnected);
        }
        if let Some(c) = self.mux.borrow().console.clone() {
            return Ok(c);
        }
        let chan = self.open_channel(kaijutsu_types::SSH_CONSOLE_SUBSYSTEM).await?;
        if aborted.get() {
            drop(chan);
            return Err(RpcError::NotConnected);
        }
        let mut rpc_system = spawn_subsystem_rpc(chan, kaijutsu_wire::console_reader_options());
        let world: crate::console_capnp::console_world::Client =
            rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);
        let guard = RpcSystemGuard(std::rc::Rc::new(RpcSystemGuardInner(
            tokio::task::spawn_local(rpc_system).abort_handle(),
        )));
        let mut req = world.bind_console_request();
        set_trace(req.get().init_trace());
        req.get().set_wire_version(kaijutsu_types::CONSOLE_WIRE_VERSION);
        let resp = req.send().promise.await?;
        if aborted.get() {
            guard.0.0.abort();
            return Err(RpcError::NotConnected);
        }
        let r = resp.get()?;
        let server_v = r.get_wire_version();
        if server_v != kaijutsu_types::CONSOLE_WIRE_VERSION {
            guard.0.0.abort();
            return Err(RpcError::Other(kaijutsu_types::wire_version_mismatch_message(
                kaijutsu_types::CONSOLE_WIRE_VERSION,
                server_v,
            )));
        }
        let client = r.get_console()?;
        let mut mux = self.mux.borrow_mut();
        mux.console = Some(client.clone());
        mux.guards.borrow_mut().push(guard);
        Ok(client)
    }

    async fn control_client(&self) -> Result<crate::control_capnp::control::Client, RpcError> {
        let aborted = self.mux.borrow().aborted.clone();
        if aborted.get() {
            return Err(RpcError::NotConnected);
        }
        if let Some(c) = self.mux.borrow().control.clone() {
            return Ok(c);
        }
        let init_lock = self.mux.borrow().control_init.clone();
        let _guard = init_lock.lock().await;
        if aborted.get() {
            return Err(RpcError::NotConnected);
        }
        if let Some(c) = self.mux.borrow().control.clone() {
            return Ok(c);
        }
        let chan = self.open_channel(kaijutsu_types::SSH_CONTROL_SUBSYSTEM).await?;
        if aborted.get() {
            drop(chan);
            return Err(RpcError::NotConnected);
        }
        let mut rpc_system = spawn_subsystem_rpc(chan, kaijutsu_wire::control_reader_options());
        let world: crate::control_capnp::control_world::Client =
            rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);
        let guard = RpcSystemGuard(std::rc::Rc::new(RpcSystemGuardInner(
            tokio::task::spawn_local(rpc_system).abort_handle(),
        )));
        let mut req = world.bind_control_request();
        set_trace(req.get().init_trace());
        req.get().set_wire_version(kaijutsu_types::CONTROL_WIRE_VERSION);
        let resp = req.send().promise.await?;
        if aborted.get() {
            guard.0.0.abort();
            return Err(RpcError::NotConnected);
        }
        let r = resp.get()?;
        let server_v = r.get_wire_version();
        if server_v != kaijutsu_types::CONTROL_WIRE_VERSION {
            guard.0.0.abort();
            return Err(RpcError::Other(kaijutsu_types::wire_version_mismatch_message(
                kaijutsu_types::CONTROL_WIRE_VERSION,
                server_v,
            )));
        }
        let client = r.get_control()?;
        let mut mux = self.mux.borrow_mut();
        mux.control = Some(client.clone());
        mux.guards.borrow_mut().push(guard);
        Ok(client)
    }

    async fn audio_client(&self) -> Result<crate::audio_capnp::audio::Client, RpcError> {
        let aborted = self.mux.borrow().aborted.clone();
        if aborted.get() {
            return Err(RpcError::NotConnected);
        }
        if let Some(c) = self.mux.borrow().audio.clone() {
            return Ok(c);
        }
        let init_lock = self.mux.borrow().audio_init.clone();
        let _guard = init_lock.lock().await;
        if aborted.get() {
            return Err(RpcError::NotConnected);
        }
        if let Some(c) = self.mux.borrow().audio.clone() {
            return Ok(c);
        }
        let chan = self.open_channel(kaijutsu_types::SSH_AUDIO_SUBSYSTEM).await?;
        if aborted.get() {
            drop(chan);
            return Err(RpcError::NotConnected);
        }
        let mut rpc_system = spawn_subsystem_rpc(chan, kaijutsu_wire::audio_reader_options());
        let world: crate::audio_capnp::audio_world::Client =
            rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);
        let guard = RpcSystemGuard(std::rc::Rc::new(RpcSystemGuardInner(
            tokio::task::spawn_local(rpc_system).abort_handle(),
        )));
        let mut req = world.bind_audio_request();
        set_trace(req.get().init_trace());
        req.get().set_wire_version(kaijutsu_types::AUDIO_WIRE_VERSION);
        let resp = req.send().promise.await?;
        if aborted.get() {
            guard.0.0.abort();
            return Err(RpcError::NotConnected);
        }
        let r = resp.get()?;
        let server_v = r.get_wire_version();
        if server_v != kaijutsu_types::AUDIO_WIRE_VERSION {
            guard.0.0.abort();
            return Err(RpcError::Other(kaijutsu_types::wire_version_mismatch_message(
                kaijutsu_types::AUDIO_WIRE_VERSION,
                server_v,
            )));
        }
        let client = r.get_audio()?;
        let mut mux = self.mux.borrow_mut();
        mux.audio = Some(client.clone());
        mux.guards.borrow_mut().push(guard);
        Ok(client)
    }

    /// Read one audio-allowed config or CAS file over `kaijutsu-audio`
    /// (`Audio.readAudioConfig`).
    #[tracing::instrument(skip(self), name = "rpc_client.read_audio_config")]
    pub async fn read_audio_config(&self, path: &str) -> Result<Vec<u8>, RpcError> {
        let audio = self.audio_client().await?;
        let mut req = audio.read_audio_config_request();
        req.get().set_path(path);
        set_trace(req.get().init_trace());
        let resp = req.send().promise.await?;
        let reader = resp.get()?;
        if let Some(kind) = kaijutsu_wire::parse_vfs_error_kind(reader.get_error()?) {
            return Err(RpcError::Vfs {
                kind,
                path: path.to_string(),
            });
        }
        Ok(reader.get_data()?.to_vec())
    }

    /// List and read all MIDI device profile files over `kaijutsu-audio`
    /// (`Audio.listMidiProfiles`).
    #[tracing::instrument(skip(self), name = "rpc_client.list_midi_profiles")]
    pub async fn list_midi_profiles(&self) -> Result<Vec<(String, String)>, RpcError> {
        let audio = self.audio_client().await?;
        let mut req = audio.list_midi_profiles_request();
        set_trace(req.get().init_trace());
        let resp = req.send().promise.await?;
        let list = resp.get()?.get_profiles()?;
        let mut out = Vec::with_capacity(list.len() as usize);
        for item in list.iter() {
            out.push((
                item.get_name()?.to_string()?,
                item.get_content()?.to_string()?,
            ));
        }
        Ok(out)
    }

    /// Subscribe to `kaijutsu-audio` (`audio.capnp:AudioEvents`) cues, beat sync,
    /// and MIDI exchange callbacks.
    pub async fn subscribe_audio_events(
        &self,
        callback: crate::audio_capnp::audio_events::Client,
        instance: &str,
    ) -> Result<(), RpcError> {
        let audio = self.audio_client().await?;
        let mut req = audio.subscribe_audio_events_request();
        req.get().set_callback(callback);
        req.get().set_instance(instance);
        req.send().promise.await?;
        Ok(())
    }

    /// Bind an automatic `mcp-<owner>` agent session over `kaijutsu-control`.
    pub async fn bind_session(
        &self,
        agent: &str,
        session_key: &str,
        subagent_id: &str,
        subagent_type: &str,
        origin_host: &str,
    ) -> Result<(ContextId, String, PrincipalId), RpcError> {
        let control = self.control_client().await?;
        let mut req = control.bind_session_request();
        {
            let mut b = req.get().init_request();
            b.set_agent(agent);
            b.set_session_key(session_key);
            b.set_subagent_id(subagent_id);
            b.set_subagent_type(subagent_type);
            b.set_origin_host(origin_host);
        }
        set_trace(req.get().init_trace());
        let resp = req.send().promise.await?;
        match resp.get()?.get_outcome()?.which()? {
            crate::control_capnp::bind_session_outcome::Bound(b) => {
                let b = b?;
                let ctx = ContextId::try_from_slice(b.get_context_id()?)
                    .ok_or_else(|| RpcError::ServerError("bindSession: invalid contextId".into()))?;
                let label = b.get_label()?.to_str()?.to_owned();
                let owner = PrincipalId::try_from_slice(b.get_owner_principal()?)
                    .ok_or_else(|| RpcError::ServerError("bindSession: invalid ownerPrincipal".into()))?;
                Ok((ctx, label, owner))
            }
            crate::control_capnp::bind_session_outcome::Refused(msg) => {
                Err(RpcError::ServerError(msg?.to_str()?.to_owned()))
            }
        }
    }

    /// Cheap liveness probe and clock sample; a `kernel_id` mismatch triggers reconnect.
    #[tracing::instrument(skip(self), name = "rpc_client.ping")]
    pub async fn ping(&self) -> Result<PingReply, RpcError> {
        if self.audio_only {
            let audio = self.audio_client().await?;
            let mut request = audio.ping_request();
            set_trace(request.get().init_trace());
            let response = request.send().promise.await?;
            let reader = response.get()?;
            return Ok(PingReply {
                kernel_id: parse_kernel_id(reader.get_kernel_id()?)?,
                server_time_ms: reader.get_server_time_ms(),
                server_time_ns: reader.get_server_time_ns(),
            });
        }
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
        if self.audio_only {
            let audio = self.audio_client().await?;
            let mut request = audio.list_tracks_request();
            set_trace(request.get().init_trace());
            let response = request.send().promise.await?;
            let list = response.get()?.get_tracks()?;
            let mut tracks = Vec::with_capacity(list.len() as usize);
            for t in list.iter() {
                let mut attached = Vec::new();
                for id_bytes in t.get_attached()?.iter() {
                    if let Some(ctx) = ContextId::try_from_slice(id_bytes?) {
                        attached.push(ctx);
                    }
                }
                tracks.push(TrackInfo {
                    id: t.get_id()?.to_string()?,
                    score_context_id: ContextId::try_from_slice(t.get_score_context_id()?)
                        .unwrap_or_else(ContextId::nil),
                    playing: t.get_playing(),
                    playhead_tick: t.get_playhead_tick(),
                    period_us: t.get_period_us(),
                    beats_per_phrase: t.get_beats_per_phrase(),
                    beat_count: t.get_beat_count(),
                    last_epoch_ns: t.get_last_epoch_ns(),
                    clock_kind: t.get_clock_kind()?.to_string()?,
                    attached,
                });
            }
            return Ok(tracks);
        }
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

    /// Pull streaming block text tails using opaque `gen` tokens and 0-based
    /// Unicode scalar (`char`) offsets (`have`, `len`).
    #[tracing::instrument(skip(self, requests), name = "rpc_client.read_text")]
    pub async fn read_text(
        &self,
        context_id: ContextId,
        requests: &[kaijutsu_types::TextReadRequest],
        wait_ms: u64,
    ) -> Result<kaijutsu_types::TextReadResponse, RpcError> {
        let mut request = self.kernel.read_text_request();
        {
            let mut p = request.get();
            p.set_context_id(context_id.as_bytes());
            p.set_wait_ms(wait_ms);
            let mut list = p.reborrow().init_requests(requests.len() as u32);
            for (i, item) in requests.iter().enumerate() {
                let mut b = list.reborrow().get(i as u32);
                kaijutsu_wire::set_block_id(&mut b.reborrow().init_block_id(), &item.block_id);
                b.set_gen(item.generation);
                b.set_have(item.have);
            }
            let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
            let mut trace = p.init_trace();
            trace.set_traceparent(&traceparent);
            trace.set_tracestate(&tracestate);
        }
        let response = request.send().promise.await?;
        let reader = response.get()?;
        let next_poll_ms = reader.get_next_poll_ms();
        let list = reader.get_slices()?;
        let mut slices = Vec::with_capacity(list.len() as usize);
        for item in list.iter() {
            slices.push(kaijutsu_types::TextReadSlice {
                block_id: kaijutsu_wire::parse_block_id(&item.get_block_id()?)?,
                generation: item.get_gen(),
                is_append: item.get_is_append(),
                offset: item.get_offset(),
                len: item.get_len(),
                text: item.get_text()?.to_string()?,
                finished: item.get_finished(),
                missing: item.get_missing(),
                rate: item.get_rate(),
                last_delta_age_ms: item.get_last_delta_age_ms(),
            });
        }
        Ok(kaijutsu_types::TextReadResponse {
            slices,
            next_poll_ms,
        })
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

    // Shell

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
        self.shell_submit_with_causal(code, context_id, user_initiated, None)
            .await
    }

    pub async fn shell_submit_with_causal(
        &self,
        code: &str,
        context_id: ContextId,
        user_initiated: bool,
        causal_json: Option<&str>,
    ) -> Result<ShellSubmission, RpcError> {
        let mut request = self.kernel.shell_execute_request();
        request.get().set_code(code);
        request.get().set_context_id(context_id.as_bytes());
        request.get().set_user_initiated(user_initiated);
        if let Some(causal) = causal_json {
            request.get().set_causal_json(causal);
        }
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
            crate::ui_capnp::shell_execute_outcome::Ok(block_id) => {
                Ok(ShellSubmission {
                    command_block_id: parse_block_id(&block_id?)?,
                    operation_id,
                    refusal: None,
                })
            }
            crate::ui_capnp::shell_execute_outcome::Refused(r) => {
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
        set_block_id(&mut request.get().init_block_id(), block_id);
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
        set_block_id(&mut request.get().init_block_id(), block_id);
        match after {
            Some(a) => {
                request.get().set_has_after(true);
                set_block_id(&mut request.get().init_after(), a);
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

    /// Detach from the kernel
    #[tracing::instrument(skip(self), name = "rpc_client.detach")]
    pub async fn detach(self) -> Result<(), RpcError> {
        let request = self.kernel.detach_peer_request();
        request.send().promise.await?;
        Ok(())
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
        observer: crate::ui_capnp::context_observer::Client,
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
        callback: crate::ui_capnp::block_events::Client,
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
                    shape: cell.get_shape()?.into(),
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
        callback: crate::ui_capnp::editor_events::Client,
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
        callback: crate::ui_capnp::turn_events::Client,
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

    /// Subscribe to the kernel-wide ledger push: every ask that changed
    /// after `since_generation`, then each later change. Pass the generation
    /// a [`Self::list_asks`] returned so nothing between the two is lost.
    /// See [`crate::subscriptions::ledger_events_channel`] for building the
    /// callback client.
    #[tracing::instrument(skip(self, callback), name = "rpc_client.subscribe_ledger_events")]
    pub async fn subscribe_ledger_events(
        &self,
        callback: crate::control_capnp::ledger_events::Client,
        since_generation: i64,
    ) -> Result<(), RpcError> {
        let control = self.control_client().await?;
        let mut request = control.subscribe_ledger_events_request();
        request.get().set_callback(callback);
        request.get().set_since_generation(since_generation);
        request.send().promise.await?;
        Ok(())
    }

    /// Asks matching `filter`, with the generation they were read at. No
    /// context: the ledger is kernel-wide.
    #[tracing::instrument(skip(self), name = "rpc_client.list_asks")]
    pub async fn list_asks(&self, filter: &kaijutsu_types::AskFilter) -> Result<AskListing, RpcError> {
        let control = self.control_client().await?;
        let mut request = control.list_asks_request();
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
        let console_rpc = match self.console_client().await {
            Ok(c) => c,
            Err(RpcError::SubsystemRefused { .. }) => {
                return Ok(assist::AssistState::Unavailable(assist::Refusal::NotUserKey));
            }
            Err(e) => return Err(assist::AssistCallError::Rpc(e)),
        };
        let mut request = console_rpc.assist_status_request();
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
        let console_rpc = match self.console_client().await {
            Ok(c) => c,
            Err(RpcError::SubsystemRefused { .. }) => {
                return Ok(assist::Answer::Refused(assist::Refusal::NotUserKey));
            }
            Err(e) => return Err(assist::AssistCallError::Rpc(e)),
        };
        let mut request = console_rpc.assist_submit_request();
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
        let console_rpc = match self.console_client().await {
            Ok(c) => c,
            Err(RpcError::SubsystemRefused { .. }) => {
                return Ok(assist::Answer::Refused(assist::Refusal::NotUserKey));
            }
            Err(e) => return Err(assist::AssistCallError::Rpc(e)),
        };
        let mut request = console_rpc.assist_decide_request();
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
        let console_rpc = match self.console_client().await {
            Ok(c) => c,
            Err(RpcError::SubsystemRefused { .. }) => {
                return Ok(assist::Answer::Refused(assist::Refusal::NotUserKey));
            }
            Err(e) => return Err(assist::AssistCallError::Rpc(e)),
        };
        let mut request = console_rpc.assist_stop_request();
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
        let control = self.control_client().await?;
        let mut request = control.get_ask_request();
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
        let control = self.control_client().await?;
        let mut request = control.decide_ask_request();
        request.get().set_request_id(request_id);
        request.get().set_verdict(verdict.into());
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
        let control = self.control_client().await?;
        let mut request = control.escalate_ask_request();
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
        let console = self.console_client().await?;
        let mut request = console.repl_attach_request();
        request.get().set_context_id(context_id.as_bytes());
        request.get().set_client_label(client_label);
        set_trace(request.get().init_trace());
        let response = request.send().promise.await?;
        read_repl_snapshot(response.get()?.get_snapshot()?)
    }

    #[tracing::instrument(skip(self, code), name = "rpc_client.repl_exec")]
    pub async fn repl_exec(&self, repl_id: u64, code: &str) -> Result<ReplExecReply, RpcError> {
        let console = self.console_client().await?;
        let mut request = console.repl_exec_request();
        request.get().set_repl_id(repl_id);
        request.get().set_code(code);
        set_trace(request.get().init_trace());
        let response = request.send().promise.await?;
        let r = match response.get()?.get_outcome()?.which()? {
            crate::console_capnp::repl_exec_outcome::Ok(r) => r?,
            crate::console_capnp::repl_exec_outcome::Refused(r) => {
                return Err(RpcError::Refused(refusal_from_capnp(r?)?));
            }
        };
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
        let console = self.console_client().await?;
        let mut request = console.repl_interrupt_request();
        request.get().set_repl_id(repl_id);
        set_trace(request.get().init_trace());
        let response = request.send().promise.await?;
        Ok(response.get()?.get_interrupted())
    }

    #[tracing::instrument(skip(self), name = "rpc_client.repl_reset")]
    pub async fn repl_reset(&self, repl_id: u64) -> Result<ReplSnapshot, RpcError> {
        let console = self.console_client().await?;
        let mut request = console.repl_reset_request();
        request.get().set_repl_id(repl_id);
        set_trace(request.get().init_trace());
        let response = request.send().promise.await?;
        read_repl_snapshot(response.get()?.get_snapshot()?)
    }

    // =========================================================================
    // Timeline / Fork operations
    // =========================================================================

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
            let dk = entry.get_drift_kind()?.into();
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
            b.set_role(req.role.into());
            b.set_kind(req.kind.into());
            b.set_status(req.status.into());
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
                b.set_tool_kind(tk.into());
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
            b.set_status(status.into());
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

    /// Interrupt a context's turns.
    ///
    /// `immediate=false` → soft interrupt (stop after current tool turn).
    /// `immediate=true`  → hard interrupt (abort the stream and cancel the turn's
    /// tool calls in flight). A `shell_execute` command keeps running.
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

    // =========================================================================
    // Peer roster and audio nodes
    // =========================================================================

    /// Announce this client on the kernel's roster. Presence only: the kernel
    /// never calls back.
    #[tracing::instrument(skip(self, config), name = "rpc_client.attach_peer")]
    pub async fn attach_peer(
        &self,
        config: &crate::actor::PeerConfig,
    ) -> Result<crate::actor::PeerAttachResult, RpcError> {
        let mut request = self.kernel.attach_peer_request();
        {
            let mut cfg = request.get().init_config();
            cfg.set_nick(&config.nick);
            cfg.set_instance(&config.instance);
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
        let commands_client: crate::audio_capnp::audio_node_commands::Client =
            capnp_rpc::new_client(AudioNodeCommandsImpl { tx: audio_tx });

        let audio = self.audio_client().await?;
        let mut request = audio.attach_audio_node_request();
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
        let console = self.console_client().await?;
        let mut request = console.declare_context_mcp_servers_request();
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
        // Use `Console.executeKj` when this connection can open `kaijutsu-console`
        // (live root `KeyRole::User`); fall back cleanly to `UiKernel.executeKj`
        // for `Device` / `Agent` / `Unknown` sessions without console access.
        let try_console = {
            let m = self.mux.borrow();
            !m.console_unavailable && (m.console.is_some() || m.ssh_session.is_some())
        };
        if try_console {
            match self.console_client().await {
                Ok(console) => {
                    let mut request = console.execute_kj_request();
                    request.get().set_context_id(context_id.as_bytes());
                    {
                        let mut wire_argv = request.get().init_argv(argv.len() as u32);
                        for (i, arg) in argv.iter().enumerate() {
                            wire_argv.set(i as u32, arg);
                        }
                    }
                    set_trace(request.get().init_trace());
                    request.get().set_quiet(quiet);
                    let response = request.send().promise.await?;
                    let result = match response.get()?.get_outcome()?.which()? {
                        crate::console_capnp::execute_kj_outcome::Ok(ok) => ok,
                        crate::console_capnp::execute_kj_outcome::Refused(r) => {
                            return Err(RpcError::Refused(refusal_from_capnp(r?)?));
                        }
                    };
                    let latch = if result.get_has_latch() {
                        Some(KjLatch {
                            command: result.get_latch_command()?.to_string()?,
                            target: result.get_latch_target()?.to_string()?,
                            message: result.get_latch_message()?.to_string()?,
                        })
                    } else {
                        None
                    };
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
                    return Ok(KjExecutionResult {
                        exit_code: result.get_exit_code(),
                        stdout: result.get_stdout()?.to_string()?,
                        stderr: result.get_stderr()?.to_string()?,
                        command_block_id,
                        latch,
                        data,
                    });
                }
                Err(RpcError::SubsystemRefused { .. }) => {
                    self.mux.borrow_mut().console_unavailable = true;
                }
                Err(e) => return Err(e),
            }
        }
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
            crate::ui_capnp::execute_kj_outcome::Ok(ok) => ok,
            crate::ui_capnp::execute_kj_outcome::Refused(r) => {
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
            crate::ui_capnp::edit_input_outcome::Ok(ack_version) => Ok(ack_version),
            crate::ui_capnp::edit_input_outcome::Refused(r) => {
                Err(RpcError::Refused(refusal_from_capnp(r?)?))
            }
        }
    }

    /// Get the full input document state for a context.
    ///
    /// The input document is an ordinary draft block (`Status::Draft`,
    /// ephemeral, one per (context, principal)) read off the per-context
    /// change feed. Returns the current content and version.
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
            crate::ui_capnp::InputMode::Shell
        } else {
            crate::ui_capnp::InputMode::Chat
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
            crate::ui_capnp::submit_input_outcome::Ok(block_id) => Ok(SubmitResult {
                block_id: parse_block_id(&block_id?)?,
            }),
            crate::ui_capnp::submit_input_outcome::Refused(r) => {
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
        let audio = self.audio_client().await?;
        let mut request = audio.commit_capture_request();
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
            crate::audio_capnp::commit_capture_outcome::Ok(block_id) => {
                parse_block_id(&block_id?).map_err(RpcError::from)
            }
            crate::audio_capnp::commit_capture_outcome::Refused(r) => {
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
        let audio = self.audio_client().await?;
        let mut request = audio.report_clock_estimate_request();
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
        let audio = self.audio_client().await?;
        let mut request = audio.report_midi_presence_request();
        {
            let mut p = request.get();
            p.set_device(device);
            p.set_present(present);
            p.set_backend(backend);
            p.set_epoch_ns(epoch_ns);
            // Provenance for display ("live on harbor"), not identity: the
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
        let audio = self.audio_client().await?;
        let mut request = audio.report_audio_inventory_request();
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
            let kind = kaijutsu_wire::parse_vfs_error_kind(reply.get_error()?);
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
    reader: crate::ui_capnp::file_attr::Reader<'_>,
) -> Result<FileAttr, RpcError> {
    let kind = match reader.get_kind()? {
        crate::ui_capnp::FileType::File => VfsFileType::File,
        crate::ui_capnp::FileType::Directory => VfsFileType::Directory,
        crate::ui_capnp::FileType::Symlink => VfsFileType::Symlink,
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
    reader: crate::ui_capnp::snapshot_node::Reader<'_>,
) -> Result<SnapshotNode, RpcError> {
    let name = reader.get_name()?.to_string()?;
    let kind = match reader.get_kind()? {
        crate::ui_capnp::FileType::File => VfsFileType::File,
        crate::ui_capnp::FileType::Directory => VfsFileType::Directory,
        crate::ui_capnp::FileType::Symlink => VfsFileType::Symlink,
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

// Block query builders

fn set_block_query_builder(
    mut builder: crate::ui_capnp::block_query::Builder<'_>,
    query: &BlockQuery,
) {
    match query {
        BlockQuery::All => builder.set_all(()),
        BlockQuery::ByIds(ids) => {
            let mut list = builder.init_by_ids(ids.len() as u32);
            for (i, id) in ids.iter().enumerate() {
                let mut b = list.reborrow().get(i as u32);
                set_block_id(&mut b, id);
            }
        }
        BlockQuery::ByFilter(filter) => {
            let fb = builder.init_by_filter();
            set_block_filter_builder(fb, filter);
        }
    }
}

fn set_block_filter_builder(
    mut builder: crate::ui_capnp::block_filter::Builder<'_>,
    filter: &BlockFilter,
) {
    if !filter.kinds.is_empty() {
        builder.set_has_kinds(true);
        let mut list = builder.reborrow().init_kinds(filter.kinds.len() as u32);
        for (i, kind) in filter.kinds.iter().enumerate() {
            list.set(i as u32, (*kind).into());
        }
    }

    if !filter.roles.is_empty() {
        builder.set_has_roles(true);
        let mut list = builder.reborrow().init_roles(filter.roles.len() as u32);
        for (i, role) in filter.roles.iter().enumerate() {
            list.set(i as u32, (*role).into());
        }
    }

    if !filter.statuses.is_empty() {
        builder.set_has_statuses(true);
        let mut list = builder
            .reborrow()
            .init_statuses(filter.statuses.len() as u32);
        for (i, status) in filter.statuses.iter().enumerate() {
            list.set(i as u32, (*status).into());
        }
    }

    builder.set_limit(filter.limit);
    builder.set_max_depth(filter.max_depth);

    if let Some(ref parent_id) = filter.parent_id {
        builder.set_has_parent_id(true);
        let mut pid = builder.reborrow().init_parent_id();
        set_block_id(&mut pid, parent_id);
    }
}

fn set_block_event_filter_builder(
    builder: &mut crate::ui_capnp::block_event_filter::Builder<'_>,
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
            list.set(i as u32, (*kind).into());
        }
    }

    if !filter.block_kinds.is_empty() {
        builder.set_has_block_kinds(true);
        let mut list = builder
            .reborrow()
            .init_block_kinds(filter.block_kinds.len() as u32);
        for (i, kind) in filter.block_kinds.iter().enumerate() {
            list.set(i as u32, (*kind).into());
        }
    }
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

/// Helper to parse ContextInfo from Cap'n Proto ContextHandleInfo.
fn parse_context_info(
    reader: &crate::ui_capnp::context_handle_info::Reader<'_>,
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

    let live_status = reader.get_live_status()?.into();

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
    reader: &crate::common_capnp::track_info::Reader<'_>,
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

/// Parse a `PeerInfo` from Cap'n Proto — shared by `list_peers` decode and
/// the roundtrip test below.
fn parse_peer_info(
    reader: &crate::common_capnp::peer_info::Reader<'_>,
) -> Result<PeerInfo, RpcError> {
    Ok(PeerInfo {
        nick: reader.get_nick()?.to_string()?,
        attached_at: reader.get_attached_at(),
    })
}

/// Helper to parse block ID from Cap'n Proto (binary 16-byte UUIDs).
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

fn read_repl_entry(r: crate::console_capnp::repl_entry::Reader<'_>) -> Result<ReplEntry, RpcError> {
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
    list: capnp::struct_list::Reader<'_, crate::console_capnp::repl_job_info::Owned>,
) -> Result<Vec<ReplJobInfo>, RpcError> {
    let mut out = Vec::with_capacity(list.len() as usize);
    for r in list.iter() {
        let kind = match r.get_kind()? {
            crate::console_capnp::ReplJobKind::Client => ReplJobKind::Client,
            crate::console_capnp::ReplJobKind::Kaish => ReplJobKind::Kaish,
            crate::console_capnp::ReplJobKind::Editor => ReplJobKind::Editor,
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
    r: crate::console_capnp::repl_snapshot::Reader<'_>,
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

/// Result from submitting the input document (`submitInput @78`).
#[derive(Debug, Clone)]
pub struct SubmitResult {
    pub block_id: BlockId,
}

/// Full input document state for a context.
#[derive(Debug, Clone)]
pub struct InputState {
    pub content: String,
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

fn set_register_write(
    mut b: crate::ui_capnp::register_write::Builder<'_>,
    write: &kaijutsu_types::editor::RegisterWrite,
) {
    use kaijutsu_types::editor::RegisterWriteKind;
    match write.kind {
        RegisterWriteKind::Yank => b.set_yank(()),
        RegisterWriteKind::Delete => b.set_delete(()),
        RegisterWriteKind::Named(c) => b.set_named(c.to_string().as_str()),
    }
    b.set_text(&write.text);
    b.set_shape(write.shape.into());
}

/// A pushed register write. A named write names one character.
pub(crate) fn parse_register_write(
    r: crate::ui_capnp::register_write::Reader<'_>,
) -> Result<kaijutsu_types::editor::RegisterWrite, RpcError> {
    use crate::ui_capnp::register_write::Which;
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
        shape: r.get_shape()?.into(),
    })
}

/// The `yank` of an `editorKeys` reply: `None` when the field is unset, which
/// is how a kernel that predates it answers too.
fn parse_editor_yank(
    r: &crate::ui_capnp::ui_kernel::editor_keys_results::Reader<'_>,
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
    r: crate::ui_capnp::editor_state::Reader<'_>,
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
    r: crate::ui_capnp::editor_selection::Reader<'_>,
) -> Result<kaijutsu_types::editor::EditorSelection, RpcError> {
    use kaijutsu_types::editor::EditorSelection;
    let shape = r.get_shape()?.into();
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

/// Read a gate/capability verdict off the wire.
fn refusal_from_capnp(
    r: crate::common_capnp::refusal::Reader<'_>,
) -> Result<kaijutsu_types::Refusal, RpcError> {
    use kaijutsu_types::{AskRef, Refusal};

    let kind = r.get_kind()?.into();
    let reason = r.get_reason()?.to_string()?;
    let subject = r.get_subject()?.to_string()?;
    // Present only when the gate committed a durable row.
    let ask = if r.has_ask() {
        let a = r.get_ask()?;
        let status = a.get_status()?.into();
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

fn set_trace(mut trace: crate::common_capnp::trace_context::Builder<'_>) {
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
    /// The server refused an SSH subsystem channel before any RPC byte was sent.
    #[error("SSH subsystem {subsystem} refused by server")]
    SubsystemRefused { subsystem: String },
    #[error("{0}")]
    Other(String),
}

impl From<DecodeError> for RpcError {
    fn from(error: DecodeError) -> Self {
        match error {
            DecodeError::Capnp(e) => Self::Capnp(e),
            DecodeError::NotInSchema(e) => Self::NotInSchema(e),
            DecodeError::Utf8(e) => Self::Utf8(e),
            DecodeError::Corrupt(message) => Self::ServerError(message),
        }
    }
}

/// Client-side `AudioNodeCommands` Cap'n Proto server (`!Send`, runs in `spawn_local`).
/// Forwards the kernel's requests via `std::sync::mpsc` so any executor can process them.
struct AudioNodeCommandsImpl {
    tx: std::sync::mpsc::Sender<crate::actor::AudioNodeInvocation>,
}

impl crate::audio_capnp::audio_node_commands::Server for AudioNodeCommandsImpl {
    async fn request(
        self: capnp::capability::Rc<Self>,
        params: crate::audio_capnp::audio_node_commands::RequestParams,
        mut results: crate::audio_capnp::audio_node_commands::RequestResults,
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

    /// A kernel that implements no method, as a kernel from before console
    /// assist: every call answers `Unimplemented`.
    pub(super) struct EmptyKernel;

    impl crate::ui_capnp::ui_kernel::Server for EmptyKernel {}

    struct EmptyConsole;

    impl crate::console_capnp::console::Server for EmptyConsole {}

    fn run_local<F: std::future::Future<Output = ()>>(f: F) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        tokio::task::LocalSet::new().block_on(&rt, f);
    }

    #[test]
    fn a_kernel_without_console_assist_is_unavailable_old_kernel() {
        use crate::console_assist::{AssistCallError, Unavailable};
        run_local(async {
            let kernel = KernelHandle::for_console_test(capnp_rpc::new_client(EmptyConsole));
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
        use crate::console_capnp::{console, console_assist_state};
        let mut message = MessageBuilder::new_default();
        message.init_root::<console_assist_state::Builder>().set_idle("model");
        let mut bytes = capnp::serialize::write_message_to_words(&message);
        bytes[18..20].copy_from_slice(&99u16.to_le_bytes());
        struct FutureConsole(Vec<u8>);
        impl console::Server for FutureConsole {
            fn assist_status(
                self: std::rc::Rc<Self>,
                _: console::AssistStatusParams,
                mut results: console::AssistStatusResults,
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
            let kernel = KernelHandle::for_console_test(capnp_rpc::new_client(FutureConsole(bytes)));
            let error = kernel.console_assist_status(kaijutsu_types::ContextId::new()).await.unwrap_err();
            assert!(matches!(error, AssistCallError::Unavailable(Unavailable::Unknown)), "got {error:?}");
        });
    }

    #[test]
    fn parse_file_attr_round_trip_carries_generation() {
        let mut message = MessageBuilder::new_default();
        {
            let mut builder = message.init_root::<crate::ui_capnp::file_attr::Builder>();
            builder.set_size(1234);
            builder.set_kind(crate::ui_capnp::FileType::Directory);
            builder.set_perm(0o755);
            builder.set_mtime_secs(1_700_000_000);
            builder.set_mtime_nanos(42);
            builder.set_nlink(2);
            builder.set_generation(7);
        }
        let reader = message
            .get_root_as_reader::<crate::ui_capnp::file_attr::Reader>()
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

    #[test]
    fn pinned_slot_distinguishes_zero_from_an_absent_wire_field() {
        for slot in [None, Some(0), Some(9)] {
            let mut message = MessageBuilder::new_default();
            let mut builder = message.init_root::<crate::ui_capnp::context_handle_info::Builder>();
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
            message.init_root::<crate::ui_capnp::context_handle_info::Builder>();
        builder.set_id(&[7u8; 16]);
        builder.set_last_activity_at(1234);
        let reader = message
            .get_root_as_reader::<crate::ui_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed = parse_context_info(&reader).unwrap();
        assert_eq!(parsed.last_activity_at, Some(1234));

        // Unset (default 0) must normalize to None, not Some(0).
        let mut message2 = MessageBuilder::new_default();
        let mut builder2 =
            message2.init_root::<crate::ui_capnp::context_handle_info::Builder>();
        builder2.set_id(&[7u8; 16]);
        let reader2 = message2
            .get_root_as_reader::<crate::ui_capnp::context_handle_info::Reader>()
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
            message.init_root::<crate::ui_capnp::context_handle_info::Builder>();
        builder.set_id(&[9u8; 16]);
        let reader = message
            .get_root_as_reader::<crate::ui_capnp::context_handle_info::Reader>()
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
            message2.init_root::<crate::ui_capnp::context_handle_info::Builder>();
        builder2.set_id(&[9u8; 16]);
        builder2.set_context_window(200_000);
        builder2.set_context_used_pct(0.0);
        let reader2 = message2
            .get_root_as_reader::<crate::ui_capnp::context_handle_info::Reader>()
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
            message3.init_root::<crate::ui_capnp::context_handle_info::Builder>();
        builder3.set_id(&[9u8; 16]);
        builder3.set_context_window(200_000);
        builder3.set_context_used_tokens(50_000);
        builder3.set_context_used_pct(25.0);
        let reader3 = message3
            .get_root_as_reader::<crate::ui_capnp::context_handle_info::Reader>()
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
            message.init_root::<crate::ui_capnp::context_handle_info::Builder>();
        builder.set_id(&[11u8; 16]);
        let reader = message
            .get_root_as_reader::<crate::ui_capnp::context_handle_info::Reader>()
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
            message2.init_root::<crate::ui_capnp::context_handle_info::Builder>();
        builder2.set_id(&[11u8; 16]);
        builder2.set_last_call_at(1_725_000_000_000);
        builder2.set_cache_read_tokens(800);
        builder2.set_cache_write_tokens(100);
        builder2.set_cache_ttl_secs(3600);
        builder2.set_input_tokens(40_000);
        let reader2 = message2
            .get_root_as_reader::<crate::ui_capnp::context_handle_info::Reader>()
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
            let mut builder = message.init_root::<crate::ui_capnp::context_handle_info::Builder>();
            builder.set_id(&[12u8; 16]);
            builder.set_cost_micros(micros);
            builder.set_cost_priced_calls(priced);
            builder.set_cost_unpriced_calls(unpriced);
            let reader = message
                .get_root_as_reader::<crate::ui_capnp::context_handle_info::Reader>()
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
            message.init_root::<crate::ui_capnp::context_handle_info::Builder>();
        builder.set_id(&[11u8; 16]);
        let reader = message
            .get_root_as_reader::<crate::ui_capnp::context_handle_info::Reader>()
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
            message2.init_root::<crate::ui_capnp::context_handle_info::Builder>();
        builder2.set_id(&[11u8; 16]);
        builder2.set_background_running_count(2);
        builder2.set_background_oldest_running_started_at(1_000);
        let reader2 = message2
            .get_root_as_reader::<crate::ui_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed2 = parse_context_info(&reader2).unwrap();
        assert_eq!(parsed2.background_running_count, 2);
        assert_eq!(parsed2.background_oldest_running_started_at, Some(1_000));
        assert_eq!(parsed2.background_last_finished_at, None);

        // A genuinely successful exit(0) must round-trip as Some(0), never
        // confused with "killed"/"no exit code" (-1).
        let mut message3 = MessageBuilder::new_default();
        let mut builder3 =
            message3.init_root::<crate::ui_capnp::context_handle_info::Builder>();
        builder3.set_id(&[11u8; 16]);
        builder3.set_background_last_finished_at(5_000);
        builder3.set_background_last_finished_status("exited");
        builder3.set_background_last_exit_code(0);
        let reader3 = message3
            .get_root_as_reader::<crate::ui_capnp::context_handle_info::Reader>()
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
            message4.init_root::<crate::ui_capnp::context_handle_info::Builder>();
        builder4.set_id(&[11u8; 16]);
        builder4.set_background_last_finished_at(6_000);
        builder4.set_background_last_finished_status("killed");
        builder4.set_background_last_exit_code(-1);
        let reader4 = message4
            .get_root_as_reader::<crate::ui_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed4 = parse_context_info(&reader4).unwrap();
        assert_eq!(parsed4.background_last_finished_status, Some("killed".to_string()));
        assert_eq!(parsed4.background_last_exit_code, None);
    }

    #[test]
    fn test_parse_context_info_track_id_roundtrip() {
        let mut message = MessageBuilder::new_default();
        let mut builder =
            message.init_root::<crate::ui_capnp::context_handle_info::Builder>();
        builder.set_id(&[7u8; 16]);
        builder.set_track_id("bass");
        let reader = message
            .get_root_as_reader::<crate::ui_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed = parse_context_info(&reader).unwrap();
        assert_eq!(parsed.track_id.as_deref(), Some("bass"));

        // Unset (old wire / unattached) must normalize to None.
        let mut message2 = MessageBuilder::new_default();
        let mut builder2 =
            message2.init_root::<crate::ui_capnp::context_handle_info::Builder>();
        builder2.set_id(&[7u8; 16]);
        let reader2 = message2
            .get_root_as_reader::<crate::ui_capnp::context_handle_info::Reader>()
            .unwrap();
        let parsed2 = parse_context_info(&reader2).unwrap();
        assert_eq!(parsed2.track_id, None);
    }

    /// `TrackInfo` round-trips through `parse_track_info` — every field,
    /// including the attached-context list.
    #[test]
    fn test_parse_track_info_roundtrip() {
        let mut message = MessageBuilder::new_default();
        let mut builder = message.init_root::<crate::common_capnp::track_info::Builder>();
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
            .get_root_as_reader::<crate::common_capnp::track_info::Reader>()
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
        let mut builder = message.init_root::<crate::common_capnp::peer_info::Builder>();
        builder.set_nick("mcp/toad");
        builder.set_attached_at(1_754_800_000_000);

        let reader = message
            .get_root_as_reader::<crate::common_capnp::peer_info::Reader>()
            .unwrap();
        let parsed = parse_peer_info(&reader).unwrap();

        assert_eq!(parsed.nick, "mcp/toad");
        assert_eq!(parsed.attached_at, 1_754_800_000_000);
    }

    #[test]
    fn test_parse_context_info_hud_roundtrip() {
        let mut message = MessageBuilder::new_default();
        let mut builder = message.init_root::<crate::ui_capnp::context_handle_info::Builder>();
        builder.set_id(&[7u8; 16]);
        let reader = message
            .get_root_as_reader::<crate::ui_capnp::context_handle_info::Reader>()
            .unwrap();
        let empty = parse_context_info(&reader).unwrap();
        assert_eq!(empty.hud, kaijutsu_types::ContextHud::default());

        let mut message = MessageBuilder::new_default();
        let mut builder = message.init_root::<crate::ui_capnp::context_handle_info::Builder>();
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
            .get_root_as_reader::<crate::ui_capnp::context_handle_info::Reader>()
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
