//! FSM-based RPC actor with explicit state transitions and typed errors.
//!
//! State machine: `Idle` (transient) -> `Connecting` -> `Connected` -> `Closing` -> `Cooldown` | `Terminal`.
//!
//! Invariants:
//! - `ConnectionState` exists only in `Connected`; all state transitions happen in `RpcActor::run`.
//! - Connect handshakes run in an owned `JoinHandle` (abortable cleanly without leaking state)
//!   with per-phase deadlines inside `CONNECT_TOTAL_BUDGET`.
//! - A liveness ping task during `Connected` catches RPC-layer wedges SSH keepalive misses.
//! - Close signals coalesce through `mpsc::channel(1)` (`try_send`; first failure wins).
//! - `instance` UUID is fixed at construction and reused for subscription dedupe across reconnects.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kaijutsu_types::{ContextId, KernelId};
use kaijutsu_types::{BlockFilter, BlockId, BlockQuery, BlockSnapshot, InputEdge, Status};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tracing::Instrument;

use crate::constants::{
    BACKOFF_BASE, BACKOFF_MAX, CONNECT_TOTAL_BUDGET, PING_INTERVAL, PING_TIMEOUT,
    RPC_BIND_KERNEL_TIMEOUT, RPC_CALL_TIMEOUT, RPC_JOIN_CONTEXT_TIMEOUT, SSH_DIAL_TIMEOUT,
    SUBSCRIBE_TIMEOUT,
};
/// Depth of the actor-internal queue between a context feed's observer and the
/// consumer's receiver.
///
/// Deep enough that an ordinary streaming burst never backs up into the RPC
/// callback, shallow enough that a consumer which has stopped draining applies
/// backpressure the kernel can see and act on — it terminates a subscriber that
/// cannot keep up rather than dropping events behind its back.
const CONTEXT_FEED_QUEUE: usize = 256;

use crate::rpc::{
    Completion, ContextCluster, ContextInfo, EditorKeysReply, EditorState, HistoryEntry, Identity, InputState,
    KernelInfo, McpResource, PeerInfo, ShellValue, SimilarContext,
    StagedDriftInfo, SubmitResult, ToolSchema, VersionSnapshot,
};
use crate::subscriptions::{
    BlockEventsForwarder, ConnectionStatus, EditorEventsForwarder, LedgerEventsForwarder,
    ResourceEventsForwarder, ServerEvent, TurnEventsForwarder, VfsActivityEventsForwarder,
};
use crate::{ConnectError, KernelHandle, RpcClient, SshConfig, connect_ssh};

// ────────────────────────────────────────────────────────────────────────────
// Capacities
// ────────────────────────────────────────────────────────────────────────────

/// Channel capacity — when 32 commands are queued, callers block on send.
/// This is the natural backpressure: when the actor is saturated (or rejecting
/// commands during reconnect), senders wait.
const CHANNEL_CAPACITY: usize = 32;

/// Broadcast capacity for server events.
const EVENT_BROADCAST_CAPACITY: usize = 1024;

/// Broadcast capacity for connection status events.
const STATUS_BROADCAST_CAPACITY: usize = 16;


// ────────────────────────────────────────────────────────────────────────────
// Errors (public API)
// ────────────────────────────────────────────────────────────────────────────

/// Errors returned by every `ActorHandle` method.
///
/// Variants distinguish *why* a call didn't complete so callers can react
/// appropriately: a poller can quietly skip on `NotReady`, but a user-facing
/// command should surface `PermanentlyFailed` loudly.
#[derive(Debug, Clone, thiserror::Error)]
pub enum CallError {
    /// The actor's FSM is in a state that can't serve this call right now.
    /// Includes the reason so callers can show useful UI ("connecting...",
    /// "next retry in 12s", etc.).
    #[error("not ready: {0}")]
    NotReady(NotReadyReason),

    /// Permanent failure — retries won't help. Auth rejected, host key
    /// mismatch, repeated subscribe wedge with no recovery path. Callers
    /// should surface this to the user.
    #[error("permanently failed: {0}")]
    PermanentlyFailed(String),

    /// RPC was attempted, the pipe was alive, and the kernel returned an
    /// error. Connection is still healthy; retry the call (with different
    /// args, presumably) if the caller wants to.
    #[error("RPC error: {0}")]
    Rpc(String),

    /// The VFS refused, and said why. Kept out of `Rpc` so callers branch on `kind`.
    #[error("{path}: {kind:?}")]
    Vfs {
        kind: kaijutsu_types::VfsErrorKind,
        path: String,
    },

    /// A gate or capability refused the call. Branch on `.kind` rather than retrying blindly.
    #[error("{0}")]
    Refused(kaijutsu_types::Refusal),

    /// Per-call deadline exceeded. Stops waiting for a reply without closing the connection.
    #[error("call timed out after {0:?}")]
    Timeout(Duration),

    /// The actor task is no longer running. Either an unrecoverable bug or
    /// shutdown in progress. Callers should stop sending commands.
    #[error("actor shut down")]
    Shutdown,
}

/// What a console assist call returns when the call itself completed: the
/// value, or the assist being unavailable on this connection.
pub type AssistReply<T> = Result<T, crate::console_assist::Unavailable>;

/// Why the actor declined to serve a call. Returned inside `CallError::NotReady`.
#[derive(Debug, Clone, thiserror::Error)]
pub enum NotReadyReason {
    /// Transient bootstrap state before eager dial starts.
    #[error("idle")]
    Idle,
    /// Handshake in progress.
    #[error("connecting (attempt {attempt})")]
    Connecting { attempt: u32 },
    /// Last attempt failed; waiting before retrying.
    #[error("cooldown until {until_ms} ms (last error: {last_error})")]
    Cooldown {
        /// Unix-epoch milliseconds when the next attempt is allowed.
        until_ms: u64,
        /// Stringified error from the last attempt.
        last_error: String,
    },
    /// Connection is being torn down; reconnect will follow.
    #[error("closing")]
    Closing,
    /// Deliberately suspended by the caller (e.g. mobile app backgrounded).
    #[error("suspended")]
    Suspended,
}

// ────────────────────────────────────────────────────────────────────────────
// Internal state
// ────────────────────────────────────────────────────────────────────────────

/// Internal FSM state. Private — observers use `ConnectionStatus` instead.
#[derive(Debug)]
enum ActorState {
    /// Transient bootstrap state. The run loop dials immediately (eager
    /// connect), so the actor never rests here; it also serves as the
    /// placeholder `finish_closing` swaps in before computing the next state.
    Idle,
    Connecting {
        attempt: u32,
        started_at: Instant,
    },
    Connected {
        since: Instant,
    },
    Closing {
        cause: CloseCause,
        /// The reconnect attempt count carried in from the state we left, so
        /// `finish_closing` can compute the next backoff. 0 when we closed
        /// from a healthy `Connected` (the next reconnect is attempt 1).
        attempt: u32,
    },
    Cooldown {
        next_attempt: u32,
        until: Instant,
        last_error: String,
    },
    /// Parked cleanly by `ActorHandle::suspend()`. No transport or timer runs
    /// until `resume()` or `reconnect_now()`.
    Suspended,
    Terminal {
        reason: String,
    },
}

impl ActorState {
    fn name(&self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Connecting { .. } => "Connecting",
            Self::Connected { .. } => "Connected",
            Self::Closing { .. } => "Closing",
            Self::Cooldown { .. } => "Cooldown",
            Self::Suspended => "Suspended",
            Self::Terminal { .. } => "Terminal",
        }
    }
}

/// Why a Closing transition was initiated. Determines whether the next
/// state is Cooldown (retry) or Terminal (give up).
#[derive(Debug, Clone)]
enum CloseCause {
    /// A child task observed `Disconnected` on the RPC pipe.
    RpcError(String),
    /// Liveness ping deadline exceeded or ping returned an error.
    PingFailed(String),
    /// Server's bound kernel ID changed under us (kernel restart).
    KernelIdChanged { expected: KernelId, got: KernelId },
    /// External shutdown signal (mpsc closed).
    Shutdown,
}

impl CloseCause {
    fn is_terminal(&self) -> bool {
        matches!(self, Self::Shutdown)
    }

    fn to_error_string(&self) -> String {
        match self {
            Self::RpcError(s) => format!("rpc error: {s}"),
            Self::PingFailed(s) => format!("ping failed: {s}"),
            Self::KernelIdChanged { expected, got } => {
                format!("kernel ID changed: expected {expected}, got {got}")
            }
            Self::Shutdown => "shutdown".into(),
        }
    }
}

/// Outcome of the handshake task spawned during `Connecting`.
enum ConnectOutcome {
    Ok(BuiltConnection),
    Transient(String),
    Permanent(String),
}

/// A fully-built, subscribed-and-ready connection produced by the handshake.
///
/// The handshake task returns this; the actor's run loop moves it into
/// `RpcActor::connection` only on the `Ok` arm.
struct BuiltConnection {
    client: RpcClient,
    kernel: KernelHandle,
    kernel_id: KernelId,
    joined_context: Option<ContextId>,
}

/// Wraps the live connection while the actor is in `Connected`.
///
/// The bound kernel ID lives on `RpcActor::bound_kernel_id` so the ping task
/// can capture it without holding a reference to this struct.
struct ConnectionState {
    client: RpcClient,
    kernel: KernelHandle,
}

/// Internal messages spawned child tasks send back to the actor loop.
///
/// Used so a long-running RPC (e.g., `join_context` against a slow kernel)
/// doesn't block the actor's main loop and the loop can still react to
/// close signals like a ping failure in the meantime.
enum InternalMsg {
    /// A `join_context` call returned successfully — update cached context.
    JoinedContext(ContextId),
}

// ────────────────────────────────────────────────────────────────────────────
// RPC commands (internal mpsc payload)
// ────────────────────────────────────────────────────────────────────────────

/// Internal command sent from `ActorHandle` → `RpcActor` via mpsc.
///
/// Each variant carries its arguments and a oneshot reply channel. World-level
/// and FSM-mutating commands are handled inline in the run loop; kernel-level
/// commands are dispatched concurrently via `spawn_local`.
// One mpsc payload per RPC call shape, so variant sizes vary with each
// call's own arguments — boxing the larger ones trades enum size for a
// heap alloc on every dispatch of this actor's hottest path; not a clear
// win either way, left as a design call.
#[allow(clippy::large_enum_variant)]
enum RpcCommand {
    // ── Drift ────────────────────────────────────────────────────────────
    DriftQueue {
        reply: oneshot::Sender<Result<Vec<StagedDriftInfo>, CallError>>,
    },
    DriftCancel {
        staged_id: u64,
        reply: oneshot::Sender<Result<bool, CallError>>,
    },

    // ── Context ──────────────────────────────────────────────────────────
    GetContextId {
        reply: oneshot::Sender<Result<(ContextId, String), CallError>>,
    },
    ListContexts {
        reply: oneshot::Sender<Result<Vec<ContextInfo>, CallError>>,
    },
    ListTracks {
        reply: oneshot::Sender<Result<Vec<crate::rpc::TrackInfo>, CallError>>,
    },
    ListSkills {
        reply: oneshot::Sender<Result<Vec<crate::rpc::SkillMetadata>, CallError>>,
    },
    ReadSkill {
        name_or_uri: String,
        reply: oneshot::Sender<Result<String, CallError>>,
    },
    // ── VFS
    VfsSnapshot {
        path: String,
        depth: u32,
        max_entries: u32,
        reply: oneshot::Sender<Result<crate::rpc::SnapshotResult, CallError>>,
    },
    /// Handled inline by `RpcActor::dispatch` (needs `event_tx`).
    SubscribeVfsActivity {
        interval_ms: u32,
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    RenameContext {
        context_id: ContextId,
        label: String,
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    /// Author one block over RPC — `authorBlock @106`, the path that lets a
    /// client write blocks without authoring or decoding storage-engine
    /// operations.
    AuthorBlock {
        req: Box<crate::rpc::AuthorBlock>,
        reply: oneshot::Sender<Result<BlockId, CallError>>,
    },
    CompleteBlock {
        context_id: ContextId,
        block_id: BlockId,
        status: Status,
        is_error: bool,
        exit_code: Option<i32>,
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    SearchSimilar {
        query: String,
        k: u32,
        reply: oneshot::Sender<Result<Vec<SimilarContext>, CallError>>,
    },
    GetNeighbors {
        context_id: ContextId,
        k: u32,
        reply: oneshot::Sender<Result<Vec<SimilarContext>, CallError>>,
    },
    GetClusters {
        min_cluster_size: u32,
        reply: oneshot::Sender<Result<Vec<ContextCluster>, CallError>>,
    },
    ResolveContextLabel {
        label: String,
        reply: oneshot::Sender<Result<Option<crate::rpc::ContextInfo>, CallError>>,
    },

    // ── Blocks / Change Feed ─────────────────────────────────────────────
    GetBlocks {
        context_id: ContextId,
        query: BlockQuery,
        reply: oneshot::Sender<Result<Vec<BlockSnapshot>, CallError>>,
    },
    /// Follow one context's change feed; actor retains sender and re-subscribes across reconnects.
    SubscribeContext {
        context_id: ContextId,
        sender: mpsc::Sender<crate::context_feed::FeedEvent>,
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    UnsubscribeContext {
        context_id: ContextId,
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    GetBlocksVersioned {
        context_id: ContextId,
        query: BlockQuery,
        reply: oneshot::Sender<Result<(Vec<BlockSnapshot>, u64), CallError>>,
    },
    GetContextVersion {
        context_id: ContextId,
        reply: oneshot::Sender<Result<u64, CallError>>,
    },
    TurnInFlight {
        context_id: ContextId,
        reply: oneshot::Sender<Result<bool, CallError>>,
    },
    CompactContext {
        context_id: ContextId,
        reply: oneshot::Sender<Result<(u64, u64), CallError>>,
    },

    // ── Shell / Execution ────────────────────────────────────────────────
    Execute {
        code: String,
        reply: oneshot::Sender<Result<u64, CallError>>,
    },
    ShellExecute {
        code: String,
        context_id: ContextId,
        user_initiated: bool,
        reply: oneshot::Sender<Result<crate::rpc::ShellSubmission, CallError>>,
    },
    SetBlockExcluded {
        context_id: ContextId,
        block_id: BlockId,
        excluded: bool,
        reply: oneshot::Sender<Result<u64, CallError>>,
    },
    Interrupt {
        exec_id: u64,
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    Complete {
        partial: String,
        cursor: u32,
        reply: oneshot::Sender<Result<Vec<Completion>, CallError>>,
    },
    GetCommandHistory {
        limit: u32,
        reply: oneshot::Sender<Result<Vec<HistoryEntry>, CallError>>,
    },

    // ── Addressed Shell State ───────────────────────────────────────────
    GetContextCwd {
        context_id: ContextId,
        reply: oneshot::Sender<Result<Option<String>, CallError>>,
    },
    SetContextCwd {
        context_id: ContextId,
        path: String,
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    DeclareContextMcpServers {
        context_id: ContextId,
        servers: Vec<crate::rpc::ContextMcpServerDecl>,
        reply: oneshot::Sender<
            Result<Result<Vec<String>, crate::rpc::ContextMcpRefusal>, CallError>,
        >,
    },
    ExecuteKj {
        context_id: ContextId,
        argv: Vec<String>,
        reply: oneshot::Sender<Result<crate::rpc::KjExecutionResult, CallError>>,
    },
    ExecuteKjQuiet {
        context_id: ContextId,
        argv: Vec<String>,
        reply: oneshot::Sender<Result<crate::rpc::KjExecutionResult, CallError>>,
    },
    GetKjCommandCatalog {
        context_id: ContextId,
        reply: oneshot::Sender<Result<Vec<crate::rpc::KjCommandInfo>, CallError>>,
    },

    // ── Approval ledger ──────────────────────────────────────────────────
    ListAsks {
        filter: kaijutsu_types::AskFilter,
        reply: oneshot::Sender<Result<crate::rpc::AskListing, CallError>>,
    },
    GetAsk {
        request_id: String,
        reply: oneshot::Sender<Result<Option<kaijutsu_types::AskDetail>, CallError>>,
    },
    DecideAsk {
        request_id: String,
        verdict: kaijutsu_types::AskVerdict,
        remember: Option<kaijutsu_types::Remember>,
        reply: oneshot::Sender<Result<crate::rpc::AskAnswer, CallError>>,
    },
    EscalateAsk {
        request_id: String,
        to: Option<kaijutsu_types::PrincipalId>,
        reply: oneshot::Sender<Result<crate::rpc::AskAnswer, CallError>>,
    },
    ConsoleAssistStatus {
        console: ContextId,
        reply: oneshot::Sender<Result<AssistReply<crate::console_assist::AssistState>, CallError>>,
    },
    ConsoleAssistSubmit {
        console: ContextId,
        text: String,
        reply: oneshot::Sender<Result<AssistReply<crate::console_assist::Answer<crate::console_assist::Submitted>>, CallError>>,
    },
    ConsoleAssistDecide {
        ask_id: String,
        allow: bool,
        reply: oneshot::Sender<Result<AssistReply<crate::console_assist::Answer<crate::console_assist::Decided>>, CallError>>,
    },
    ConsoleAssistStop {
        console: ContextId,
        reply: oneshot::Sender<Result<AssistReply<crate::console_assist::Answer<crate::console_assist::Stopped>>, CallError>>,
    },

    // ── Kernel-hosted kaish REPL (Ctrl+Z) ────────────────────────────────
    ReplAttach {
        context_id: ContextId,
        client_label: String,
        reply: oneshot::Sender<Result<crate::rpc::ReplSnapshot, CallError>>,
    },
    ReplExec {
        repl_id: u64,
        code: String,
        reply: oneshot::Sender<Result<crate::rpc::ReplExecReply, CallError>>,
    },
    ReplInterrupt {
        repl_id: u64,
        reply: oneshot::Sender<Result<bool, CallError>>,
    },
    ReplReset {
        repl_id: u64,
        reply: oneshot::Sender<Result<crate::rpc::ReplSnapshot, CallError>>,
    },

    // ── Shell Variables ──────────────────────────────────────────────────
    GetShellVar {
        name: String,
        reply: oneshot::Sender<Result<(Option<ShellValue>, bool), CallError>>,
    },
    SetShellVar {
        name: String,
        value: ShellValue,
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    ListShellVars {
        reply: oneshot::Sender<Result<Vec<(String, ShellValue)>, CallError>>,
    },

    // ── Per-client durable view state ──
    SetLastContext {
        client_id: String,
        context_id: ContextId,
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    GetClientView {
        client_id: String,
        reply: oneshot::Sender<Result<Option<ContextId>, CallError>>,
    },

    // ── Input Document ──────────────────────────────────────────────────
    EditInput {
        context_id: ContextId,
        pos: u64,
        insert: String,
        delete: u64,
        reply: oneshot::Sender<Result<u64, CallError>>,
    },
    GetInputState {
        context_id: ContextId,
        reply: oneshot::Sender<Result<InputState, CallError>>,
    },
    SubmitInput {
        context_id: ContextId,
        is_shell: bool,
        edge: Option<InputEdge>,
        reply: oneshot::Sender<Result<SubmitResult, CallError>>,
    },
    ClearInput {
        context_id: ContextId,
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    CommitCapture {
        context_id: ContextId,
        mime: String,
        payload: Vec<u8>,
        reply: oneshot::Sender<Result<BlockId, CallError>>,
    },
    ReportClockEstimate {
        context_id: ContextId,
        beat: f64,
        tempo_bps: f64,
        epoch_ns: u64,
        source: String,
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    ReportMidiPresence {
        device: String,
        present: bool,
        backend: String,
        ports: Vec<(String, String)>,
        epoch_ns: u64,
        /// Display provenance only; the kernel reaps presence by connection.
        sink_host: String,
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    ReportAudioInventory {
        node: String,
        revision: u64,
        observed_epoch_ns: u64,
        report: Vec<u8>,
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    VfsReadAll {
        path: String,
        reply: oneshot::Sender<Result<Vec<u8>, CallError>>,
    },

    // ── Editor (vi) ──────────────────────────────────────────────────────
    EditorKeys {
        session_id: u64,
        keys: String,
        reply: oneshot::Sender<Result<EditorKeysReply, CallError>>,
    },
    EditorInsert {
        session_id: u64,
        text: String,
        reply: oneshot::Sender<Result<EditorState, CallError>>,
    },
    RegistersPut {
        writes: Vec<kaijutsu_types::editor::RegisterWrite>,
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    RegistersGet {
        reply: oneshot::Sender<Result<Vec<kaijutsu_types::editor::RegisterText>, CallError>>,
    },

    // ── Tool Execution ───────────────────────────────────────────────────
    GetToolSchemas {
        reply: oneshot::Sender<Result<Vec<ToolSchema>, CallError>>,
    },
    // ── MCP Resources ────────────────────────────────────────────────────
    ListMcpResources {
        server: String,
        reply: oneshot::Sender<Result<Vec<McpResource>, CallError>>,
    },

    // ── LLM ──────────────────────────────────────────────────────────────
    Prompt {
        content: String,
        context_id: ContextId,
        input_source: Option<String>,
        reply: oneshot::Sender<Result<String, CallError>>,
    },
    GetConfig {
        path: String,
        reply: oneshot::Sender<Result<String, CallError>>,
    },

    // ── Timeline ─────────────────────────────────────────────────────────
    GetContextHistory {
        context_id: ContextId,
        limit: u32,
        reply: oneshot::Sender<Result<Vec<VersionSnapshot>, CallError>>,
    },

    // ── Kernel Info ──────────────────────────────────────────────────────
    GetInfo {
        reply: oneshot::Sender<Result<KernelInfo, CallError>>,
    },

    // ── Interrupt ─────────────────────────────────────────────────────────
    InterruptContext {
        context_id: ContextId,
        immediate: bool,
        reply: oneshot::Sender<Result<bool, CallError>>,
    },
    ListPresets {
        reply: oneshot::Sender<Result<Vec<crate::PresetInfo>, CallError>>,
    },

    // ── World-level (handled inline) ─────────────────────────────────────
    Whoami {
        reply: oneshot::Sender<Result<Identity, CallError>>,
    },
    ListKernels {
        reply: oneshot::Sender<Result<Vec<KernelInfo>, CallError>>,
    },

    // ── Join Context (inline — updates actor state) ─────────────────────
    JoinContext {
        context_id: ContextId,
        reply: oneshot::Sender<Result<ContextId, CallError>>,
    },

    // ── Re-subscribe block events (inline — uses live connection) ───────
    /// Re-issue the block-events subscription scoped to the actor's current
    /// context. Recovers a subscription the server may have reaped after a
    /// sustained callback stall, without a full reconnect.
    ResubscribeBlocks {
        reply: oneshot::Sender<Result<(), CallError>>,
    },

    // ── Watched contexts (inline — updates actor state) ──────────────────
    /// Add/remove contexts from the extra watch set layered on top of the
    /// joined context, then re-issue the block-events subscription to match.
    /// Replies with the resulting watched set.
    WatchContexts {
        add: Vec<ContextId>,
        remove: Vec<ContextId>,
        reply: oneshot::Sender<Result<Vec<ContextId>, CallError>>,
    },

    // ── Peers ────────────────────────────────────────────────────────────
    /// Roster presence; with `audio_tx`, an audio node registration
    /// (`attachAudioNode`) whose kernel requests arrive on that channel.
    AttachPeer {
        config: PeerConfig,
        audio_tx: Option<std::sync::mpsc::Sender<AudioNodeInvocation>>,
        reply: oneshot::Sender<Result<PeerAttachResult, CallError>>,
    },
    ListPeers {
        reply: oneshot::Sender<Result<Vec<PeerInfo>, CallError>>,
    },

    // ── Mobile / explicit connection lifecycle (handled inline) ──────────
    /// Disconnect and park cleanly without reconnecting until resumed.
    Suspend {
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    /// Leave `Suspended` or `Cooldown` and dial immediately.
    Resume {
        reply: oneshot::Sender<Result<(), CallError>>,
    },
    /// Drop any live or stalled transport and dial immediately from attempt 1.
    ReconnectNow {
        reply: oneshot::Sender<Result<(), CallError>>,
    },
}

// ── Client-side peer types ──────────────────────────────────────────────────

/// Configuration for attaching as a peer to the kernel.
#[derive(Debug, Clone, Default)]
pub struct PeerConfig {
    pub nick: String,
    /// Unique-per-process token (a UUID minted once at startup) so two windows
    /// of the same `nick` coexist in the registry. Empty → keyed by nick.
    pub instance: String,
}

/// Result from a successful peer attachment.
#[derive(Debug, Clone)]
pub struct PeerAttachResult {
    pub nick: String,
}

/// A request the kernel sent an audio node daemon over `AudioNodeCommands`.
pub struct AudioNodeInvocation {
    pub action: String,
    pub params: Vec<u8>,
    pub reply: oneshot::Sender<Result<Vec<u8>, String>>,
}

impl RpcCommand {
    /// Send `Err(err)` on the command's reply channel without matching all fields.
    fn reply_err(self, err: CallError) {
        match self {
            Self::DriftQueue { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::DriftCancel { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::GetContextId { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ListContexts { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ListTracks { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ListSkills { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ReadSkill { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::VfsSnapshot { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::SubscribeVfsActivity { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::RenameContext { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::AuthorBlock { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::CompleteBlock { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::SearchSimilar { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::GetNeighbors { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::GetClusters { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ResolveContextLabel { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::GetBlocks { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::GetBlocksVersioned { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::SubscribeContext { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::UnsubscribeContext { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::GetContextVersion { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::TurnInFlight { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::CompactContext { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::Execute { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ShellExecute { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::SetBlockExcluded { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::Interrupt { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::Complete { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::GetCommandHistory { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::GetContextCwd { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::SetContextCwd { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::DeclareContextMcpServers { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ExecuteKj { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ExecuteKjQuiet { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::GetKjCommandCatalog { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ListAsks { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::GetAsk { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::DecideAsk { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::EscalateAsk { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ConsoleAssistStatus { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ConsoleAssistSubmit { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ConsoleAssistDecide { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ConsoleAssistStop { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ReplAttach { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ReplExec { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ReplInterrupt { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ReplReset { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::GetShellVar { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::SetShellVar { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ListShellVars { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::SetLastContext { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::GetClientView { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::EditInput { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::GetInputState { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::SubmitInput { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ClearInput { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::CommitCapture { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ReportClockEstimate { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ReportMidiPresence { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ReportAudioInventory { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::VfsReadAll { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::EditorKeys { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::EditorInsert { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::RegistersPut { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::RegistersGet { reply } => { let _ = reply.send(Err(err)); }
            Self::GetToolSchemas { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ListMcpResources { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::Prompt { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::GetConfig { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::GetContextHistory { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::GetInfo { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::InterruptContext { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ListPresets { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::Whoami { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ListKernels { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::JoinContext { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ResubscribeBlocks { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::WatchContexts { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::AttachPeer { reply, .. } => { let _ = reply.send(Err(err)); }
            Self::ListPeers { reply } => { let _ = reply.send(Err(err)); }
            Self::Suspend { reply } => { let _ = reply.send(Err(err)); }
            Self::Resume { reply } => { let _ = reply.send(Err(err)); }
            Self::ReconnectNow { reply } => { let _ = reply.send(Err(err)); }
        }
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Channel envelope (carries caller span)
// ────────────────────────────────────────────────────────────────────────────

/// Wraps an `RpcCommand` with the caller's tracing span so that actor-side
/// dispatch inherits the correct parent context.
struct ChannelCmd {
    command: RpcCommand,
    span: tracing::Span,
}

// ────────────────────────────────────────────────────────────────────────────
// ActorHandle (Send + Sync public API)
// ────────────────────────────────────────────────────────────────────────────

/// Send+Sync handle to an RPC actor running in a LocalSet.
///
/// Each method sends a command via a bounded mpsc channel and awaits the
/// oneshot reply. Backpressure: when 32 commands are queued, callers block
/// on `.send().await` until slots free up.
#[derive(Clone)]
pub struct ActorHandle {
    tx: mpsc::Sender<ChannelCmd>,
    event_tx: broadcast::Sender<ServerEvent>,
    status_tx: broadcast::Sender<ConnectionStatus>,
    /// Level-readable mirror of `status_tx` (late subscribers won't miss prior edges).
    status_watch_rx: watch::Receiver<ConnectionStatus>,
    /// Increments on each successful connection so callers can reject stale results.
    connection_epoch: Arc<AtomicU64>,
    /// MIDI hardware worker slot shared with block-events forwarders across reconnects.
    midi_exchange: Arc<crate::midi_exchange::MidiExchangeSlot>,
    /// Open asks, kept current by the ledger push (see [`Self::ledger`]).
    ledger_tx: watch::Sender<crate::ledger::LedgerState>,
    /// Client's model of the kernel clock (`docs/time.md`), shared across reconnects.
    clock: crate::KernelClockHandle,
}

/// The receiving end of a [`ActorHandle::never_answers_for_test`] handle's
/// command channel. Hold it for the life of the test: dropping it closes the
/// channel, and every call on the handle then fails fast instead of waiting.
#[doc(hidden)]
pub struct UnansweredCommands(mpsc::Receiver<ChannelCmd>);

impl UnansweredCommands {
    /// Take one issued command off the channel without answering it. The
    /// returned value owns the reply channel, so holding it keeps the
    /// caller waiting and dropping it ends the wait with `Shutdown`.
    pub async fn recv(&mut self) -> Option<impl Send + use<>> {
        self.0.recv().await
    }
}

impl ActorHandle {
    /// Test handle whose command channel accepts commands without answering them.
    #[doc(hidden)]
    pub fn never_answers_for_test() -> (Self, UnansweredCommands) {
        let (handle, commands, _status) = Self::with_status_for_test();
        (handle, commands)
    }

    /// The same, with the sender behind `watch_status`, for a test that walks
    /// a consumer through connection states. Keep the sender alive: the actor
    /// holds its own for as long as it runs.
    #[doc(hidden)]
    pub fn with_status_for_test() -> (Self, UnansweredCommands, watch::Sender<ConnectionStatus>) {
        let (tx, rx) = mpsc::channel::<ChannelCmd>(CHANNEL_CAPACITY);
        let (event_tx, _) = broadcast::channel(EVENT_BROADCAST_CAPACITY);
        let (status_tx, _) = broadcast::channel(STATUS_BROADCAST_CAPACITY);
        let (status_watch_tx, status_watch_rx) = watch::channel(ConnectionStatus::Idle);
        let (ledger_tx, _) = watch::channel(crate::ledger::LedgerState::default());
        let handle = Self {
            tx,
            event_tx,
            status_tx,
            status_watch_rx,
            connection_epoch: Arc::new(AtomicU64::new(0)),
            midi_exchange: crate::midi_exchange::MidiExchangeSlot::new(),
            ledger_tx,
            clock: crate::KernelClockHandle::new(),
        };
        (handle, UnansweredCommands(rx), status_watch_tx)
    }

    /// Generic send helper — creates a oneshot, sends the command, awaits reply.
    async fn send<T: Send + 'static>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T, CallError>>) -> RpcCommand,
    ) -> Result<T, CallError> {
        let (reply, rx) = oneshot::channel();
        let cmd = ChannelCmd {
            command: build(reply),
            span: tracing::Span::current(),
        };
        self.tx.send(cmd).await.map_err(|_| CallError::Shutdown)?;
        rx.await.map_err(|_| CallError::Shutdown)?
    }

    // ── Subscriptions ────────────────────────────────────────────────────

    /// MIDI exchange worker slot; left empty by non-MIDI clients.
    pub fn midi_exchange(&self) -> Arc<crate::midi_exchange::MidiExchangeSlot> {
        self.midi_exchange.clone()
    }

    // ── Kernel clock (`docs/time.md`) ────────────────────────────────────

    /// Current wallclock in the kernel's domain (identity until the first ping lands).
    pub fn kernel_now_ns(&self) -> u64 {
        self.clock.now_ns()
    }

    /// The current state of the clock model — offset, uncertainty, sample
    /// count — for status output and for artifact provenance.
    pub fn kernel_clock(&self) -> kaijutsu_audio::ClockSnapshot {
        self.clock.snapshot()
    }

    /// The shared handle itself, for a thread that stamps without an
    /// `ActorHandle` in reach (the ALSA capture thread).
    pub fn clock_handle(&self) -> crate::KernelClockHandle {
        self.clock.clone()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<ServerEvent> {
        self.event_tx.subscribe()
    }

    /// The open asks, kept current across reconnects. Each (re)connect
    /// lists the queue and subscribes from that listing's generation, and
    /// every push is folded in (`crate::ledger`). Watch it and diff against
    /// what a surface shows; nothing here polls.
    pub fn ledger(&self) -> watch::Receiver<crate::ledger::LedgerState> {
        self.ledger_tx.subscribe()
    }

    pub fn subscribe_status(&self) -> broadcast::Receiver<ConnectionStatus> {
        self.status_tx.subscribe()
    }

    /// The current connection status as a *level* (the latest value), readable
    /// at any time without racing the one-shot transition broadcast. A caller
    /// that comes up after the actor already reached `Connected` still reads
    /// `Connected` here — unlike [`Self::subscribe_status`], which only
    /// delivers transitions that happen after the subscription.
    ///
    /// Because this mirrors only the *latest* value, rapid back-to-back
    /// transitions can coalesce (e.g. the transient `Closing` before `Cooldown`
    /// may never be observed here). For the full transition stream — e.g. to
    /// drive UI through every state — use [`Self::subscribe_status`].
    pub fn current_status(&self) -> ConnectionStatus {
        self.status_watch_rx.borrow().clone()
    }

    /// Monotonic epoch for the live transport. It changes only after a
    /// successful handshake, before that connection is announced as live.
    pub fn connection_epoch(&self) -> u64 {
        self.connection_epoch.load(Ordering::Acquire)
    }

    /// A `watch` receiver for connection status. `watch_status().wait_for(..)`
    /// checks the current value *before* awaiting a change, so a level
    /// condition like "reached Connected" cannot be missed by a late
    /// subscriber. Use this (not `subscribe_status`) to gate on a state.
    ///
    /// Latest-value semantics apply (see [`Self::current_status`]): intermediate
    /// transitions can coalesce, so don't use this to count or observe every
    /// edge — use [`Self::subscribe_status`] for the full stream.
    pub fn watch_status(&self) -> watch::Receiver<ConnectionStatus> {
        self.status_watch_rx.clone()
    }

    /// Tear down any active connection and park the actor without reconnecting.
    ///
    /// Intended for mobile backgrounding / Doze so the actor does not burn
    /// battery retrying in the background. Idempotent when already suspended;
    /// returns `PermanentlyFailed` if the actor is in `Terminal`.
    #[tracing::instrument(skip(self))]
    pub async fn suspend(&self) -> Result<(), CallError> {
        self.send(|reply| RpcCommand::Suspend { reply }).await
    }

    /// Resume a suspended actor (or wake one waiting in cooldown) and dial
    /// immediately. Idempotent when already connecting or connected; returns
    /// `PermanentlyFailed` if the actor is in `Terminal`.
    #[tracing::instrument(skip(self))]
    pub async fn resume(&self) -> Result<(), CallError> {
        self.send(|reply| RpcCommand::Resume { reply }).await
    }

    /// Drop any active or in-flight transport and dial immediately from
    /// attempt 1. Useful after a mobile network handoff (Wi-Fi ↔ cellular or
    /// tailnet reconnect) where an existing socket may be silently wedged.
    /// Returns `PermanentlyFailed` if the actor is in `Terminal`.
    #[tracing::instrument(skip(self))]
    pub async fn reconnect_now(&self) -> Result<(), CallError> {
        self.send(|reply| RpcCommand::ReconnectNow { reply }).await
    }

    // ── Drift ────────────────────────────────────────────────────────────

    #[tracing::instrument(skip(self))]
    pub async fn drift_queue(&self) -> Result<Vec<StagedDriftInfo>, CallError> {
        self.send(|reply| RpcCommand::DriftQueue { reply }).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn drift_cancel(&self, staged_id: u64) -> Result<bool, CallError> {
        self.send(|reply| RpcCommand::DriftCancel { staged_id, reply })
            .await
    }

    // ── Context ──────────────────────────────────────────────────────────

    #[tracing::instrument(skip(self))]
    pub async fn get_context_id(&self) -> Result<(ContextId, String), CallError> {
        self.send(|reply| RpcCommand::GetContextId { reply }).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn list_contexts(&self) -> Result<Vec<ContextInfo>, CallError> {
        self.send(|reply| RpcCommand::ListContexts { reply }).await
    }

    /// List every track's live state. Empty when no tracks exist or no beat scheduler is running.
    #[tracing::instrument(skip(self))]
    pub async fn list_tracks(&self) -> Result<Vec<crate::rpc::TrackInfo>, CallError> {
        self.send(|reply| RpcCommand::ListTracks { reply }).await
    }

    /// List discoverable skills for the connection's active authorized context.
    #[tracing::instrument(skip(self))]
    pub async fn list_skills(&self) -> Result<Vec<crate::rpc::SkillMetadata>, CallError> {
        self.send(|reply| RpcCommand::ListSkills { reply }).await
    }

    /// Read one skill by exact slug or canonical `kj://skills/<slug>/SKILL.md`.
    #[tracing::instrument(skip(self, name_or_uri))]
    pub async fn read_skill(&self, name_or_uri: &str) -> Result<String, CallError> {
        let name_or_uri = name_or_uri.to_string();
        self.send(|reply| RpcCommand::ReadSkill { name_or_uri, reply }).await
    }

    /// Recursive VFS snapshot listing (depth/cap clamped kernel-side).
    #[tracing::instrument(skip(self))]
    pub async fn vfs_snapshot(
        &self,
        path: &str,
        depth: u32,
        max_entries: u32,
    ) -> Result<crate::rpc::SnapshotResult, CallError> {
        let path = path.to_string();
        self.send(|reply| RpcCommand::VfsSnapshot { path, depth, max_entries, reply }).await
    }

    /// Start the VFS activity digest push subscription ([`ServerEvent::VfsActivity`]).
    /// Idempotent on a live connection; best-effort re-subscribed on reconnect.
    #[tracing::instrument(skip(self))]
    pub async fn subscribe_vfs_activity(&self, interval_ms: u32) -> Result<(), CallError> {
        self.send(|reply| RpcCommand::SubscribeVfsActivity { interval_ms, reply })
            .await
    }

    /// Rename a context's human-friendly label.
    #[tracing::instrument(skip(self))]
    pub async fn rename_context(&self, context_id: ContextId, label: &str) -> Result<(), CallError> {
        let label = label.to_string();
        self.send(|reply| RpcCommand::RenameContext { context_id, label, reply }).await
    }

    /// Author one block over RPC. See `crate::rpc::AuthorBlock` for the
    /// field meanings and `docs/change-feed.md`, "The feed is read-only, and
    /// that is the whole client contract", for why this exists.
    pub async fn author_block(
        &self,
        req: crate::rpc::AuthorBlock,
    ) -> Result<BlockId, CallError> {
        self.send(|reply| RpcCommand::AuthorBlock {
            req: Box::new(req),
            reply,
        })
        .await
    }

    /// Complete an already-authored block.
    pub async fn complete_block(
        &self,
        context_id: ContextId,
        block_id: BlockId,
        status: Status,
        is_error: bool,
        exit_code: Option<i32>,
    ) -> Result<(), CallError> {
        self.send(|reply| RpcCommand::CompleteBlock {
            context_id,
            block_id,
            status,
            is_error,
            exit_code,
            reply,
        })
        .await
    }

    /// Semantic search: contexts similar to a free-text query (top `k`).
    #[tracing::instrument(skip(self, query))]
    pub async fn search_similar(
        &self,
        query: &str,
        k: u32,
    ) -> Result<Vec<SimilarContext>, CallError> {
        let query = query.to_string();
        self.send(|reply| RpcCommand::SearchSimilar { query, k, reply }).await
    }

    /// Contexts semantically similar to a given context (top `k` neighbors).
    #[tracing::instrument(skip(self))]
    pub async fn get_neighbors(
        &self,
        context_id: ContextId,
        k: u32,
    ) -> Result<Vec<SimilarContext>, CallError> {
        self.send(|reply| RpcCommand::GetNeighbors { context_id, k, reply }).await
    }

    /// Semantic clusters of contexts (only clusters with ≥ `min_cluster_size`
    /// members; each kernel-labeled).
    #[tracing::instrument(skip(self))]
    pub async fn get_clusters(
        &self,
        min_cluster_size: u32,
    ) -> Result<Vec<ContextCluster>, CallError> {
        self.send(|reply| RpcCommand::GetClusters { min_cluster_size, reply }).await
    }

    /// DB-driven label lookup — see `KernelHandle::resolve_context_label`.
    /// `Ok(None)` means no context currently holds this label.
    #[tracing::instrument(skip(self))]
    pub async fn resolve_context_label(
        &self,
        label: &str,
    ) -> Result<Option<crate::rpc::ContextInfo>, CallError> {
        self.send(|reply| RpcCommand::ResolveContextLabel {
            label: label.into(),
            reply,
        })
        .await
    }

    // ── Blocks / Change Feed ─────────────────────────────────────────────

    #[tracing::instrument(skip(self, query))]
    pub async fn get_blocks_query(
        &self,
        context_id: ContextId,
        query: BlockQuery,
    ) -> Result<Vec<BlockSnapshot>, CallError> {
        self.send(|reply| RpcCommand::GetBlocks {
            context_id,
            query,
            reply,
        })
        .await
    }

    /// Follow one context's change feed.
    ///
    /// The returned receiver outlives reconnects: the actor re-subscribes and
    /// emits [`FeedEvent::Resubscribed`] so consumers can refetch via
    /// [`Self::get_blocks_versioned`]. Subscribing while disconnected queues
    /// until the next connection; subscribing twice replaces the first receiver.
    #[tracing::instrument(skip(self))]
    pub async fn subscribe_context(
        &self,
        context_id: ContextId,
    ) -> Result<mpsc::Receiver<crate::context_feed::FeedEvent>, CallError> {
        let (sender, receiver) = mpsc::channel(CONTEXT_FEED_QUEUE);
        self.send(|reply| RpcCommand::SubscribeContext {
            context_id,
            sender,
            reply,
        })
        .await?;
        Ok(receiver)
    }

    /// Request removal of this feed from the actor’s reconnect list. Drop
    /// the receiver to end the active feed, even if the command queue is full.
    pub fn unsubscribe_context(&self, context_id: ContextId) {
        let (reply, _rx) = oneshot::channel();
        let cmd = ChannelCmd {
            command: RpcCommand::UnsubscribeContext { context_id, reply },
            span: tracing::Span::current(),
        };
        if let Err(e) = self.tx.try_send(cmd) {
            log::warn!(
                "unsubscribe_context({context_id}) not delivered ({e}); the feed is released when its receiver is dropped"
            );
        }
    }

    /// Subscribe to a context's change feed and hydrate a fresh
    /// [`crate::ContextMirror`] over it: subscribe first, fetch a versioned
    /// snapshot (`BlockQuery::All`), then apply the snapshot.
    ///
    /// If fetching or applying the snapshot fails after subscribing, this
    /// calls [`Self::unsubscribe_context`] so no orphaned feed intent stays in
    /// the actor's reconnect table.
    pub async fn hydrate_context(
        &self,
        context_id: ContextId,
    ) -> Result<
        (
            crate::context_feed::ContextMirror,
            mpsc::Receiver<crate::context_feed::FeedEvent>,
        ),
        crate::context_feed::HydrateError,
    > {
        let rx = self
            .subscribe_context(context_id)
            .await
            .map_err(crate::context_feed::HydrateError::Subscribe)?;
        let (blocks, version) = match self.fetch_context_snapshot(context_id).await {
            Ok(snap) => snap,
            Err(e) => {
                self.unsubscribe_context(context_id);
                return Err(crate::context_feed::HydrateError::Snapshot(e));
            }
        };
        let mut mirror = crate::context_feed::ContextMirror::new(context_id);
        if let Err(e) = mirror.apply_snapshot(blocks, version) {
            self.unsubscribe_context(context_id);
            return Err(crate::context_feed::HydrateError::Mirror(e));
        }
        Ok((mirror, rx))
    }

    /// Fetch a versioned full snapshot for `context_id` (used for initial
    /// hydration and `FeedEvent::Resubscribed` / `Desynced` recovery).
    pub async fn fetch_context_snapshot(
        &self,
        context_id: ContextId,
    ) -> Result<(Vec<BlockSnapshot>, u64), CallError> {
        self.get_blocks_versioned(context_id, BlockQuery::All).await
    }

    /// Query blocks and keep the context version they were read at atomically.
    #[tracing::instrument(skip(self, query))]
    pub async fn get_blocks_versioned(
        &self,
        context_id: ContextId,
        query: BlockQuery,
    ) -> Result<(Vec<BlockSnapshot>, u64), CallError> {
        self.send(|reply| RpcCommand::GetBlocksVersioned {
            context_id,
            query,
            reply,
        })
        .await
    }

    #[tracing::instrument(skip(self))]
    pub async fn get_block(
        &self,
        context_id: ContextId,
        block_id: BlockId,
    ) -> Result<Option<BlockSnapshot>, CallError> {
        let mut blocks = self
            .get_blocks_query(context_id, BlockQuery::ByIds(vec![block_id]))
            .await?;
        Ok(blocks.pop())
    }

    #[tracing::instrument(skip(self, block_ids))]
    pub async fn get_blocks(
        &self,
        context_id: ContextId,
        block_ids: Vec<BlockId>,
    ) -> Result<Vec<BlockSnapshot>, CallError> {
        self.get_blocks_query(context_id, BlockQuery::ByIds(block_ids))
            .await
    }

    #[tracing::instrument(skip(self))]
    pub async fn get_all_blocks(
        &self,
        context_id: ContextId,
    ) -> Result<Vec<BlockSnapshot>, CallError> {
        self.get_blocks_query(context_id, BlockQuery::All).await
    }

    #[tracing::instrument(skip(self, filter))]
    pub async fn query_blocks(
        &self,
        context_id: ContextId,
        filter: BlockFilter,
    ) -> Result<Vec<BlockSnapshot>, CallError> {
        self.get_blocks_query(context_id, BlockQuery::ByFilter(filter))
            .await
    }

    /// Projected revision of a context's block document, no oplog bytes.
    #[tracing::instrument(skip(self))]
    pub async fn get_context_version(&self, context_id: ContextId) -> Result<u64, CallError> {
        self.send(|reply| RpcCommand::GetContextVersion { context_id, reply })
            .await
    }

    /// Whether a context has a turn executing right now
    /// (`Kernel::turn_in_flight`). A fallback poll for a caller that cannot
    /// reach the kernel's turn-liveness registry directly, not a primary
    /// signal — the change feed and turn events answer faster.
    #[tracing::instrument(skip(self))]
    pub async fn turn_in_flight(&self, context_id: ContextId) -> Result<bool, CallError> {
        self.send(|reply| RpcCommand::TurnInFlight { context_id, reply })
            .await
    }

    #[tracing::instrument(skip(self))]
    pub async fn compact_context(&self, context_id: ContextId) -> Result<(u64, u64), CallError> {
        self.send(|reply| RpcCommand::CompactContext { context_id, reply })
            .await
    }

    // ── Shell / Execution ────────────────────────────────────────────────

    #[tracing::instrument(skip(self, code))]
    pub async fn execute(&self, code: &str) -> Result<u64, CallError> {
        self.send(|reply| RpcCommand::Execute {
            code: code.into(),
            reply,
        })
        .await
    }

    #[tracing::instrument(skip(self, code))]
    pub async fn shell_execute(
        &self,
        code: &str,
        context_id: ContextId,
        user_initiated: bool,
    ) -> Result<BlockId, CallError> {
        let submission = self.shell_submit(code, context_id, user_initiated).await?;
        match submission.refusal {
            Some(refusal) => Err(CallError::Refused(refusal)),
            None => Ok(submission.command_block_id),
        }
    }

    #[tracing::instrument(skip(self, code))]
    pub async fn shell_submit(
        &self,
        code: &str,
        context_id: ContextId,
        user_initiated: bool,
    ) -> Result<crate::rpc::ShellSubmission, CallError> {
        self.send(|reply| RpcCommand::ShellExecute {
            code: code.into(),
            context_id,
            user_initiated,
            reply,
        })
        .await
    }

    #[tracing::instrument(skip(self))]
    pub async fn set_block_excluded(
        &self,
        context_id: ContextId,
        block_id: &BlockId,
        excluded: bool,
    ) -> Result<u64, CallError> {
        let bid = *block_id;
        self.send(|reply| RpcCommand::SetBlockExcluded {
            context_id,
            block_id: bid,
            excluded,
            reply,
        })
        .await
    }

    #[tracing::instrument(skip(self))]
    pub async fn interrupt(&self, exec_id: u64) -> Result<(), CallError> {
        self.send(|reply| RpcCommand::Interrupt { exec_id, reply })
            .await
    }

    #[tracing::instrument(skip(self, partial))]
    pub async fn complete(
        &self,
        partial: &str,
        cursor: u32,
    ) -> Result<Vec<Completion>, CallError> {
        self.send(|reply| RpcCommand::Complete {
            partial: partial.into(),
            cursor,
            reply,
        })
        .await
    }

    #[tracing::instrument(skip(self))]
    pub async fn get_command_history(&self, limit: u32) -> Result<Vec<HistoryEntry>, CallError> {
        self.send(|reply| RpcCommand::GetCommandHistory { limit, reply })
            .await
    }

    // ── Shell Variables ─────────────────────────────────────────────────

    #[tracing::instrument(skip(self))]
    pub async fn get_context_cwd(
        &self,
        context_id: ContextId,
    ) -> Result<Option<String>, CallError> {
        self.send(|reply| RpcCommand::GetContextCwd { context_id, reply }).await
    }

    #[tracing::instrument(skip(self, path))]
    pub async fn set_context_cwd(
        &self,
        context_id: ContextId,
        path: &str,
    ) -> Result<(), CallError> {
        self.send(|reply| RpcCommand::SetContextCwd {
            context_id,
            path: path.into(),
            reply,
        }).await
    }

    /// Replace this connection's MCP servers for `context_id`; an empty
    /// list withdraws them. The kernel stops them when this connection
    /// closes, so a caller redeclares after a reconnect.
    #[tracing::instrument(skip(self, servers))]
    pub async fn declare_context_mcp_servers(
        &self,
        context_id: ContextId,
        servers: Vec<crate::rpc::ContextMcpServerDecl>,
    ) -> Result<Result<Vec<String>, crate::rpc::ContextMcpRefusal>, CallError> {
        self.send(|reply| RpcCommand::DeclareContextMcpServers { context_id, servers, reply }).await
    }

    #[tracing::instrument(skip(self, argv))]
    pub async fn execute_kj(
        &self,
        context_id: ContextId,
        argv: Vec<String>,
    ) -> Result<crate::rpc::KjExecutionResult, CallError> {
        self.send(|reply| RpcCommand::ExecuteKj { context_id, argv, reply }).await
    }

    /// Run `argv` authoring no blocks (client bookkeeping only, e.g. ledger polling).
    #[tracing::instrument(skip(self, argv))]
    pub async fn execute_kj_quiet(
        &self,
        context_id: ContextId,
        argv: Vec<String>,
    ) -> Result<crate::rpc::KjExecutionResult, CallError> {
        self.send(|reply| RpcCommand::ExecuteKjQuiet { context_id, argv, reply }).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn get_kj_command_catalog(
        &self,
        context_id: ContextId,
    ) -> Result<Vec<crate::rpc::KjCommandInfo>, CallError> {
        self.send(|reply| RpcCommand::GetKjCommandCatalog { context_id, reply }).await
    }

    /// Asks matching `filter`, with the generation they were read at.
    /// [`Self::ledger`] already holds the open asks; this is for history and
    /// filtered views.
    #[tracing::instrument(skip(self))]
    pub async fn list_asks(&self, filter: kaijutsu_types::AskFilter) -> Result<crate::rpc::AskListing, CallError> {
        self.send(|reply| RpcCommand::ListAsks { filter, reply }).await
    }

    /// One ask's full record, or `None` when no such ask exists.
    #[tracing::instrument(skip(self))]
    pub async fn get_ask(&self, request_id: String) -> Result<Option<kaijutsu_types::AskDetail>, CallError> {
        self.send(|reply| RpcCommand::GetAsk { request_id, reply }).await
    }

    /// Answer an ask as this connection's principal. Recorded in the ledger;
    /// no block is authored. The inner `Err` is the ledger declining.
    #[tracing::instrument(skip(self))]
    pub async fn decide_ask(
        &self,
        request_id: String,
        verdict: kaijutsu_types::AskVerdict,
        remember: Option<kaijutsu_types::Remember>,
    ) -> Result<crate::rpc::AskAnswer, CallError> {
        self.send(|reply| RpcCommand::DecideAsk { request_id, verdict, remember, reply }).await
    }

    /// The owner's console assist state. The inner `Err` is the assist being
    /// unavailable (an old kernel, or an answer this client cannot decode);
    /// report it as unavailable and never fall back to another path. On
    /// demand only: nothing here runs on connect or reconnect.
    #[tracing::instrument(skip(self))]
    pub async fn console_assist_status(&self, console: ContextId) -> Result<AssistReply<crate::console_assist::AssistState>, CallError> {
        self.send(|reply| RpcCommand::ConsoleAssistStatus { console, reply }).await
    }

    /// Start one assisted turn. See [`Self::console_assist_status`].
    #[tracing::instrument(skip(self, text))]
    pub async fn console_assist_submit(
        &self,
        console: ContextId,
        text: String,
    ) -> Result<AssistReply<crate::console_assist::Answer<crate::console_assist::Submitted>>, CallError> {
        self.send(|reply| RpcCommand::ConsoleAssistSubmit { console, text, reply }).await
    }

    /// Allow or deny a proposal. See [`Self::console_assist_status`].
    #[tracing::instrument(skip(self))]
    pub async fn console_assist_decide(
        &self,
        ask_id: String,
        allow: bool,
    ) -> Result<AssistReply<crate::console_assist::Answer<crate::console_assist::Decided>>, CallError> {
        self.send(|reply| RpcCommand::ConsoleAssistDecide { ask_id, allow, reply }).await
    }

    /// Stop the assist. See [`Self::console_assist_status`].
    #[tracing::instrument(skip(self))]
    pub async fn console_assist_stop(
        &self,
        console: ContextId,
    ) -> Result<AssistReply<crate::console_assist::Answer<crate::console_assist::Stopped>>, CallError> {
        self.send(|reply| RpcCommand::ConsoleAssistStop { console, reply }).await
    }

    /// Reassign a pending ask; naming yourself takes it over.
    #[tracing::instrument(skip(self))]
    pub async fn escalate_ask(&self, request_id: String, to: Option<kaijutsu_types::PrincipalId>) -> Result<crate::rpc::AskAnswer, CallError> {
        self.send(|reply| RpcCommand::EscalateAsk { request_id, to, reply }).await
    }

    // ── Kernel-hosted kaish REPL (Ctrl+Z) ──

    #[tracing::instrument(skip(self))]
    pub async fn repl_attach(
        &self,
        context_id: ContextId,
        client_label: String,
    ) -> Result<crate::rpc::ReplSnapshot, CallError> {
        self.send(|reply| RpcCommand::ReplAttach { context_id, client_label, reply }).await
    }

    #[tracing::instrument(skip(self, code))]
    pub async fn repl_exec(
        &self,
        repl_id: u64,
        code: String,
    ) -> Result<crate::rpc::ReplExecReply, CallError> {
        self.send(|reply| RpcCommand::ReplExec { repl_id, code, reply }).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn repl_interrupt(&self, repl_id: u64) -> Result<bool, CallError> {
        self.send(|reply| RpcCommand::ReplInterrupt { repl_id, reply }).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn repl_reset(&self, repl_id: u64) -> Result<crate::rpc::ReplSnapshot, CallError> {
        self.send(|reply| RpcCommand::ReplReset { repl_id, reply }).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn get_shell_var(
        &self,
        name: &str,
    ) -> Result<(Option<ShellValue>, bool), CallError> {
        self.send(|reply| RpcCommand::GetShellVar {
            name: name.into(),
            reply,
        })
        .await
    }

    #[tracing::instrument(skip(self, value))]
    pub async fn set_shell_var(&self, name: &str, value: ShellValue) -> Result<(), CallError> {
        self.send(|reply| RpcCommand::SetShellVar {
            name: name.into(),
            value,
            reply,
        })
        .await
    }

    #[tracing::instrument(skip(self))]
    pub async fn list_shell_vars(&self) -> Result<Vec<(String, ShellValue)>, CallError> {
        self.send(|reply| RpcCommand::ListShellVars { reply }).await
    }

    // ── Per-client durable view state ──

    #[tracing::instrument(skip(self))]
    pub async fn set_last_context(
        &self,
        client_id: &str,
        context_id: ContextId,
    ) -> Result<(), CallError> {
        self.send(|reply| RpcCommand::SetLastContext {
            client_id: client_id.into(),
            context_id,
            reply,
        })
        .await
    }

    #[tracing::instrument(skip(self))]
    pub async fn get_client_view(&self, client_id: &str) -> Result<Option<ContextId>, CallError> {
        self.send(|reply| RpcCommand::GetClientView {
            client_id: client_id.into(),
            reply,
        })
        .await
    }

    // ── Input Document ──────────────────────────────────────────────────

    #[tracing::instrument(skip(self, insert))]
    pub async fn edit_input(
        &self,
        context_id: ContextId,
        pos: u64,
        insert: &str,
        delete: u64,
    ) -> Result<u64, CallError> {
        self.send(|reply| RpcCommand::EditInput {
            context_id,
            pos,
            insert: insert.into(),
            delete,
            reply,
        })
        .await
    }

    #[tracing::instrument(skip(self))]
    pub async fn get_input_state(&self, context_id: ContextId) -> Result<InputState, CallError> {
        self.send(|reply| RpcCommand::GetInputState { context_id, reply })
            .await
    }

    /// Submit the input document. Sends no edge — see
    /// [`Self::submit_input_with_edge`] for a caller that can say what it
    /// had shown.
    #[tracing::instrument(skip(self))]
    pub async fn submit_input(
        &self,
        context_id: ContextId,
        is_shell: bool,
    ) -> Result<SubmitResult, CallError> {
        self.submit_input_with_edge(context_id, is_shell, None)
            .await
    }

    /// Submit the input document, optionally attaching the client's edge of seen context.
    #[tracing::instrument(skip(self))]
    pub async fn submit_input_with_edge(
        &self,
        context_id: ContextId,
        is_shell: bool,
        edge: Option<InputEdge>,
    ) -> Result<SubmitResult, CallError> {
        self.send(|reply| RpcCommand::SubmitInput {
            context_id,
            is_shell,
            edge,
            reply,
        })
        .await
    }

    #[tracing::instrument(skip(self))]
    pub async fn clear_input(&self, context_id: ContextId) -> Result<(), CallError> {
        self.send(|reply| RpcCommand::ClearInput { context_id, reply })
            .await
    }

    /// Commit a captured-MIDI batch onto the capture context's track; returns the score block id.
    #[tracing::instrument(skip(self, payload))]
    pub async fn commit_capture(
        &self,
        context_id: ContextId,
        mime: impl Into<String> + std::fmt::Debug,
        payload: Vec<u8>,
    ) -> Result<BlockId, CallError> {
        let mime = mime.into();
        self.send(|reply| RpcCommand::CommitCapture {
            context_id,
            mime,
            payload,
            reply,
        })
        .await
    }

    /// Report a profile-matched MIDI device's presence (`present = false` on unplug). Kernel-global.
    #[tracing::instrument(skip(self, ports))]
    pub async fn report_midi_presence(
        &self,
        device: impl Into<String> + std::fmt::Debug,
        present: bool,
        backend: impl Into<String> + std::fmt::Debug,
        ports: Vec<(String, String)>,
        epoch_ns: u64,
        sink_host: impl Into<String> + std::fmt::Debug,
    ) -> Result<(), CallError> {
        let device = device.into();
        let backend = backend.into();
        let sink_host = sink_host.into();
        self.send(|reply| RpcCommand::ReportMidiPresence {
            device,
            present,
            backend,
            ports,
            epoch_ns,
            sink_host,
            reply,
        })
        .await
    }

    /// Report an audio daemon's inventory (kernel-global; `revision` orders reports per connection).
    #[tracing::instrument(skip(self, report))]
    pub async fn report_audio_inventory(
        &self,
        node: impl Into<String> + std::fmt::Debug,
        revision: u64,
        observed_epoch_ns: u64,
        report: Vec<u8>,
    ) -> Result<(), CallError> {
        let node = node.into();
        self.send(|reply| RpcCommand::ReportAudioInventory {
            node,
            revision,
            observed_epoch_ns,
            report,
            reply,
        })
        .await
    }

    /// Read a whole VFS file through the kernel's `Vfs` capability.
    #[tracing::instrument(skip(self))]
    pub async fn vfs_read_all(&self, path: impl Into<String> + std::fmt::Debug) -> Result<Vec<u8>, CallError> {
        let path = path.into();
        self.send(|reply| RpcCommand::VfsReadAll { path, reply }).await
    }

    /// Ship one observer clock reference (~2 Hz stream).
    #[tracing::instrument(skip(self))]
    pub async fn report_clock_estimate(
        &self,
        context_id: ContextId,
        beat: f64,
        tempo_bps: f64,
        epoch_ns: u64,
        source: impl Into<String> + std::fmt::Debug,
    ) -> Result<(), CallError> {
        let source = source.into();
        self.send(|reply| RpcCommand::ReportClockEstimate {
            context_id,
            beat,
            tempo_bps,
            epoch_ns,
            source,
            reply,
        })
        .await
    }

    // ── Editor (vi) ──────────────────────────────────────────────────────

    /// Feed a vi key sequence (kernel notation: `"i"`, `"<Esc>"`, `"dw"`) to an
    /// open editor session and return the resulting [`EditorState`] with the
    /// text the keys yanked, if any. The push subscription also echoes the
    /// state, so the renderer normally updates from there; the yank comes
    /// only on this reply.
    #[tracing::instrument(skip(self, keys))]
    pub async fn editor_keys(
        &self,
        session_id: u64,
        keys: &str,
    ) -> Result<EditorKeysReply, CallError> {
        self.send(|reply| RpcCommand::EditorKeys {
            session_id,
            keys: keys.into(),
            reply,
        })
        .await
    }

    /// Insert `text` at the cursor (raw paste; refuses while `:` command line is open).
    #[tracing::instrument(skip(self, text))]
    pub async fn editor_insert(
        &self,
        session_id: u64,
        text: &str,
    ) -> Result<EditorState, CallError> {
        self.send(|reply| RpcCommand::EditorInsert {
            session_id,
            text: text.into(),
            reply,
        })
        .await
    }

    /// Send local editor register writes to the kernel (echoed to other connections only).
    #[tracing::instrument(skip(self, writes))]
    pub async fn registers_put(&self, writes: Vec<kaijutsu_types::editor::RegisterWrite>) -> Result<(), CallError> {
        self.send(|reply| RpcCommand::RegistersPut { writes, reply }).await
    }

    /// The caller's text registers as the kernel holds them, for a client
    /// that replaces its own with them (`Registers::replace_text`).
    #[tracing::instrument(skip(self))]
    pub async fn registers_get(&self) -> Result<Vec<kaijutsu_types::editor::RegisterText>, CallError> {
        self.send(|reply| RpcCommand::RegistersGet { reply }).await
    }

    // ── Tool Execution ───────────────────────────────────────────────────

    #[tracing::instrument(skip(self))]
    pub async fn get_tool_schemas(&self) -> Result<Vec<ToolSchema>, CallError> {
        self.send(|reply| RpcCommand::GetToolSchemas { reply })
            .await
    }

    // ── MCP Resources ────────────────────────────────────────────────────

    #[tracing::instrument(skip(self))]
    pub async fn list_mcp_resources(&self, server: &str) -> Result<Vec<McpResource>, CallError> {
        self.send(|reply| RpcCommand::ListMcpResources {
            server: server.into(),
            reply,
        })
        .await
    }

    // ── LLM ──────────────────────────────────────────────────────────────

    #[tracing::instrument(skip(self, content))]
    pub async fn prompt(
        &self,
        content: &str,
        context_id: ContextId,
    ) -> Result<String, CallError> {
        self.prompt_with_source(content, context_id, None).await
    }

    pub async fn prompt_with_source(
        &self,
        content: &str,
        context_id: ContextId,
        input_source: Option<String>,
    ) -> Result<String, CallError> {
        self.send(|reply| RpcCommand::Prompt {
            content: content.into(),
            context_id,
            input_source,
            reply,
        })
        .await
    }

    /// Read a kernel-owned config file's content (e.g. `theme.toml`) over RPC.
    #[tracing::instrument(skip(self))]
    pub async fn get_config(&self, path: String) -> Result<String, CallError> {
        self.send(|reply| RpcCommand::GetConfig { path, reply }).await
    }

    // ── Timeline ─────────────────────────────────────────────────────────

    #[tracing::instrument(skip(self))]
    pub async fn get_context_history(
        &self,
        context_id: ContextId,
        limit: u32,
    ) -> Result<Vec<VersionSnapshot>, CallError> {
        self.send(|reply| RpcCommand::GetContextHistory {
            context_id,
            limit,
            reply,
        })
        .await
    }

    // ── Kernel Info ──────────────────────────────────────────────────────

    #[tracing::instrument(skip(self))]
    pub async fn get_info(&self) -> Result<KernelInfo, CallError> {
        self.send(|reply| RpcCommand::GetInfo { reply }).await
    }

    // ── Interrupt ───────────────────────────────────────────────────────

    /// Keyboard interrupts target active turns. An unconditional interrupt also
    /// closes a yielded continuation. The turn can still end between RPCs.
    pub async fn interrupt_if_active(
        &self,
        context_id: ContextId,
        immediate: bool,
    ) -> Result<bool, CallError> {
        if !self.turn_in_flight(context_id).await? {
            return Ok(false);
        }
        self.interrupt_context(context_id, immediate).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn interrupt_context(
        &self,
        context_id: ContextId,
        immediate: bool,
    ) -> Result<bool, CallError> {
        self.send(|reply| RpcCommand::InterruptContext {
            context_id,
            immediate,
            reply,
        })
        .await
    }

    pub async fn list_presets(&self) -> Result<Vec<crate::PresetInfo>, CallError> {
        self.send(|reply| RpcCommand::ListPresets { reply }).await
    }

    // ── Join Context ─────────────────────────────────────────────────────

    /// Join an existing context. Updates the actor's internal context so
    /// reconnects re-join the same context automatically.
    ///
    /// Note: the `instance` is fixed at actor construction; this method
    /// does NOT accept an `instance` argument anymore.
    #[tracing::instrument(skip(self))]
    pub async fn join_context(
        &self,
        context_id: ContextId,
    ) -> Result<ContextId, CallError> {
        self.send(|reply| RpcCommand::JoinContext {
            context_id,
            reply,
        })
        .await
    }

    /// Re-issue the block-events subscription, scoped to the actor's current
    /// context. Use to recover delivery the server may have reaped after a
    /// sustained callback stall (e.g. after an MCP shell call times out)
    /// without forcing a full reconnect. Best-effort: returns once the actor
    /// has dispatched the re-subscribe.
    #[tracing::instrument(skip(self))]
    pub async fn resubscribe_blocks(&self) -> Result<(), CallError> {
        self.send(|reply| RpcCommand::ResubscribeBlocks { reply })
            .await
    }

    /// Add or remove contexts from this client's extra block-event watch set
    /// (layered on top of the joined context). No-op for kernel-wide clients.
    #[tracing::instrument(skip(self))]
    pub async fn watch_contexts(
        &self,
        add: Vec<ContextId>,
        remove: Vec<ContextId>,
    ) -> Result<Vec<ContextId>, CallError> {
        self.send(|reply| RpcCommand::WatchContexts { add, remove, reply })
            .await
    }

    // ── World-level ──────────────────────────────────────────────────────

    #[tracing::instrument(skip(self))]
    pub async fn whoami(&self) -> Result<Identity, CallError> {
        self.send(|reply| RpcCommand::Whoami { reply }).await
    }

    #[tracing::instrument(skip(self))]
    pub async fn list_kernels(&self) -> Result<Vec<KernelInfo>, CallError> {
        self.send(|reply| RpcCommand::ListKernels { reply }).await
    }

    // ── Peers ────────────────────────────────────────────────────────────

    /// Announce this client on the kernel's roster. Presence only: the kernel
    /// never calls back. The nick belongs to this principal; another
    /// principal's attach under it is refused. Re-attached on every reconnect.
    #[tracing::instrument(skip(self, config))]
    pub async fn attach_peer(&self, config: PeerConfig) -> Result<PeerAttachResult, CallError> {
        self.send(|reply| RpcCommand::AttachPeer {
            config,
            audio_tx: None,
            reply,
        })
        .await
    }

    /// Register as the audio daemon for node `config.nick` (`audio/<host>`)
    /// and serve the kernel's `kj audio` requests on `audio_tx`. Refused unless
    /// this connection authenticated as the character of that name, and by a
    /// kernel too old to know the method. Re-attached on every reconnect, and
    /// a kernel that refuses it then ends the actor in `Terminal`: a daemon
    /// must not read `Connected` while the kernel holds no node for it.
    #[tracing::instrument(skip(self, config, audio_tx))]
    pub async fn attach_audio_node(
        &self,
        config: PeerConfig,
        audio_tx: std::sync::mpsc::Sender<AudioNodeInvocation>,
    ) -> Result<PeerAttachResult, CallError> {
        self.send(|reply| RpcCommand::AttachPeer {
            config,
            audio_tx: Some(audio_tx),
            reply,
        })
        .await
    }

    /// List all peers currently attached to the kernel.
    #[tracing::instrument(skip(self))]
    pub async fn list_peers(&self) -> Result<Vec<PeerInfo>, CallError> {
        self.send(|reply| RpcCommand::ListPeers { reply }).await
    }
}

// ────────────────────────────────────────────────────────────────────────────
// RpcActor (internal, !Send, runs in spawn_local)
// ────────────────────────────────────────────────────────────────────────────

/// Classify a Cap'n Proto error string as "the pipe is broken" vs "the call
/// failed but the pipe is fine." Used to decide whether an RPC error should
/// trigger a Closing transition.
fn is_disconnect_error(msg: &str) -> bool {
    // capnp::Error formats as "<kind>: <reason>". The Disconnected kind is
    // what we care about; "Peer disconnected" is the canonical wording.
    msg.contains("Disconnected") || msg.contains("disconnected")
}

/// Run a single RPC call against an EXPLICIT deadline, mapping the outcome
/// into `CallError`. On disconnect-class errors, signals `close_tx` so the
/// actor can transition to Closing.
///
/// [`run_rpc_call`] is the thin, common-case wrapper over this that supplies
/// the global [`RPC_CALL_TIMEOUT`]. This function exists so a command whose
/// RPC may reach a longer logical wait — today, a gated `shell_write` call
/// blocking on `kj::gate::run_gate` — can override the deadline without
/// touching every other command's behavior. See [`dispatch_deadline!`] and
/// `kaijutsu_types::timeout::gate`.
async fn run_rpc_call_with_deadline<T, F>(
    fut: F,
    close_tx: &mpsc::Sender<CloseCause>,
    deadline: Duration,
) -> Result<T, CallError>
where
    F: std::future::Future<Output = Result<T, crate::RpcError>>,
{
    match tokio::time::timeout(deadline, fut).await {
        Ok(Ok(val)) => Ok(val),
        Ok(Err(e)) => Err(classify_rpc_error(e, close_tx)),
        Err(_) => Err(CallError::Timeout(deadline)),
    }
}

/// Convert `RpcError` to `CallError`, signalling `close_tx` on disconnect.
/// Typed verdicts (`Vfs`, `Refused`) are preserved before stringification and never trigger disconnect.
fn classify_rpc_error(e: crate::RpcError, close_tx: &mpsc::Sender<CloseCause>) -> CallError {
    match e {
        crate::RpcError::Vfs { kind, path } => CallError::Vfs { kind, path },
        crate::RpcError::Refused(refusal) => CallError::Refused(refusal),
        e => {
            let msg = e.to_string();
            if is_disconnect_error(&msg) {
                // Coalesce: first close wins.
                let _ = close_tx.try_send(CloseCause::RpcError(msg.clone()));
            }
            CallError::Rpc(msg)
        }
    }
}

/// Run a single RPC call with the global per-call deadline ([`RPC_CALL_TIMEOUT`]),
/// mapping the outcome into `CallError`. On disconnect-class errors, signals
/// `close_tx` so the actor can transition to Closing.
async fn run_rpc_call<T, F>(
    fut: F,
    close_tx: &mpsc::Sender<CloseCause>,
) -> Result<T, CallError>
where
    F: std::future::Future<Output = Result<T, crate::RpcError>>,
{
    run_rpc_call_with_deadline(fut, close_tx, RPC_CALL_TIMEOUT).await
}

/// Dispatch macro that invokes `run_rpc_call` and forwards the result to the
/// command's oneshot reply.
macro_rules! dispatch {
    ($kernel:ident, $reply:ident, $close_tx:ident, $k:ident, $call:expr) => {{
        let $k = &$kernel;
        let result = run_rpc_call($call, &$close_tx).await;
        let _ = $reply.send(result);
    }};
}

/// Sibling of [`dispatch!`] for commands that may block on a human gate
/// (`kaijutsu_types::timeout::gate::CLIENT_CALL` instead of [`RPC_CALL_TIMEOUT`]).
macro_rules! dispatch_deadline {
    ($kernel:ident, $reply:ident, $close_tx:ident, $k:ident, $deadline:expr, $call:expr) => {{
        let $k = &$kernel;
        let result = run_rpc_call_with_deadline($call, &$close_tx, $deadline).await;
        let _ = $reply.send(result);
    }};
}

/// The actor that holds !Send Cap'n Proto state and runs the FSM.
struct RpcActor {
    // ── configuration ──
    config: SshConfig,
    /// Stable per-actor UUID used for subscribe dedupe and `join_context`.
    /// Set once at construction; the server keys subscriptions on
    /// `(principal, instance)`.
    instance: String,

    // ── state (updated only inside `run`) ──
    state: ActorState,
    /// Server-bound kernel ID from the most recent successful handshake.
    /// `None` until the first Connected transition; mismatch on subsequent
    /// pings triggers a hard reconnect (kernel restart detected).
    bound_kernel_id: Option<KernelId>,
    /// Context the actor will re-join on every reconnect. Set by the
    /// `JoinContext` command and persisted across reconnects.
    context_id: Option<ContextId>,
    /// When true, block-event subscriptions are scoped to `context_id` (the
    /// single context this client cares about) instead of kernel-wide. Set by
    /// single-context clients like the MCP server, whose single-threaded RPC
    /// LocalSet is starved by foreign-context event volume. The multi-context
    /// app leaves this false — it routes every context's block events by
    /// `context_id` into a per-context `DocumentCache`, so it genuinely needs
    /// kernel-wide delivery.
    scope_blocks_to_context: bool,
    /// Contexts a `scope_blocks_to_context` client watches in addition to
    /// `context_id` — a forked child context a delegated turn needs block
    /// events from, for example. Set by `WatchContexts` and persisted like
    /// `context_id`, so a reconnect restores the full watched set, not just
    /// the joined context. Ignored (the resulting filter is always empty)
    /// when `scope_blocks_to_context` is false; see
    /// `watched_filter_contexts`.
    extra_watched_contexts: BTreeSet<ContextId>,
    /// Context returned by the most recent `join_context`.
    joined_context_id: Option<ContextId>,
    /// Peer registration re-established on every reconnect (kernel PeerRegistry resets on restart).
    peer_registration: Option<(PeerConfig, Option<std::sync::mpsc::Sender<AudioNodeInvocation>>)>,
    /// True if peer intent changed after the current handshake snapshot; replayed on Connected.
    peer_attach_pending: bool,
    /// Requested VFS activity digest tick interval; also guards duplicate subscribes.
    vfs_activity_interval_ms: Option<u32>,
    /// Shared with `ActorHandle` and block-events forwarders so sink survives reconnects.
    midi_exchange: Arc<crate::midi_exchange::MidiExchangeSlot>,
    /// Persistent sender behind `ActorHandle::ledger`; reseeded on every reconnect.
    ledger_tx: watch::Sender<crate::ledger::LedgerState>,
    /// Shared clock model; reset only when kernel ID changes.
    clock: crate::KernelClockHandle,

    /// Context change feeds by context. Intent persists across reconnects so
    /// consumers keep their receiver while wire observers are rebuilt.
    context_feeds: HashMap<ContextId, mpsc::Sender<crate::context_feed::FeedEvent>>,

    /// Owned during `Connected`. Replaced atomically on successful handshake.
    connection: Option<ConnectionState>,
    /// Spawned during `Connected` to issue periodic pings; aborted on Closing.
    ping_task: Option<JoinHandle<()>>,
    /// Handshake task spawned during `Connecting`; the actor selects on it.
    connecting_task: Option<JoinHandle<ConnectOutcome>>,

    // ── signaling ──
    /// First-write-wins close signal. Capacity 1; senders use `try_send`.
    close_tx: mpsc::Sender<CloseCause>,
    close_rx: mpsc::Receiver<CloseCause>,
    /// Internal messages from spawned child tasks (e.g., join_context result).
    /// Unbounded so a slow loop doesn't block the spawned task.
    internal_tx: mpsc::UnboundedSender<InternalMsg>,
    internal_rx: mpsc::UnboundedReceiver<InternalMsg>,
    /// Inbound commands from `ActorHandle`.
    rx: mpsc::Receiver<ChannelCmd>,
    /// Outbound: server events.
    event_tx: broadcast::Sender<ServerEvent>,
    /// Outbound: connection status (transition stream).
    status_tx: broadcast::Sender<ConnectionStatus>,
    /// Outbound: connection status (latest-value mirror). Sent alongside
    /// `status_tx` so observers can read the current level without racing the
    /// broadcast's one-shot edges.
    status_watch_tx: watch::Sender<ConnectionStatus>,
    /// Shared with [`ActorHandle`]; bumped before each Connected transition.
    connection_epoch: Arc<AtomicU64>,
}

/// Complete one `subscribeContext` attempt and pump its observer channel into
/// the consumer's channel.
///
/// If the subscribe RPC fails or times out, emits `FeedEvent::Terminated` on
/// `sender` so the consumer recovers rather than sitting on a frozen receiver.
/// When `announce_resubscribe` is true, sends `FeedEvent::Resubscribed` after
/// the subscribe succeeds and strictly before any post-reconnect delivery.
async fn pump_context_feed(
    context_id: ContextId,
    sender: mpsc::Sender<crate::context_feed::FeedEvent>,
    announce_resubscribe: bool,
    sub_result: Result<Result<(), crate::RpcError>, tokio::time::error::Elapsed>,
    mut rx: mpsc::Receiver<crate::context_feed::FeedEvent>,
) {
    match sub_result {
        Ok(Ok(())) => log::debug!("Subscribed to the change feed for {context_id}"),
        Ok(Err(e)) => {
            log::warn!("Context feed subscribe failed for {context_id}: {e}");
            let _ = sender
                .send(crate::context_feed::FeedEvent::Terminated {
                    reason: crate::subscriptions::SubscriptionEndReason::InternalFault,
                    delivered_version: 0,
                })
                .await;
            return;
        }
        Err(_) => {
            log::warn!("Context feed subscribe timed out for {context_id}");
            let _ = sender
                .send(crate::context_feed::FeedEvent::Terminated {
                    reason: crate::subscriptions::SubscriptionEndReason::InternalFault,
                    delivered_version: 0,
                })
                .await;
            return;
        }
    }
    if announce_resubscribe
        && sender
            .send(crate::context_feed::FeedEvent::Resubscribed)
            .await
            .is_err()
    {
        return;
    }
    // Pump the observer's channel into the consumer's. Two channels rather
    // than one because the observer is rebuilt on every reconnect while the
    // consumer's receiver has to survive; the pump ends when either side
    // goes away.
    while let Some(event) = rx.recv().await {
        if sender.send(event).await.is_err() {
            break;
        }
    }
}

impl RpcActor {
    /// Snapshot peer intent for a new handshake. Any later declaration sets
    /// `peer_attach_pending` again and is replayed on the Connected edge.
    fn peer_registration_for_handshake(
        &mut self,
    ) -> Option<(PeerConfig, Option<std::sync::mpsc::Sender<AudioNodeInvocation>>)> {
        self.peer_attach_pending = false;
        self.peer_registration.clone()
    }

    /// Take a declaration that arrived after the handshake snapshot. Taking
    /// makes replay edge-triggered: one declaration produces one attach.
    fn take_pending_peer_registration(
        &mut self,
    ) -> Option<(PeerConfig, Option<std::sync::mpsc::Sender<AudioNodeInvocation>>)> {
        if !self.peer_attach_pending {
            return None;
        }
        self.peer_attach_pending = false;
        self.peer_registration.clone()
    }

    /// Whether the declaration waiting for this connection is an audio node's.
    fn audio_attach_is_pending(&self) -> bool {
        self.peer_attach_pending && matches!(self.peer_registration, Some((_, Some(_))))
    }

    // One argument per independent piece of actor construction state
    // (connection config, session identity, and every channel endpoint the
    // run loop owns) — the actor's whole raison d'être is holding these
    // together, so a params struct would just be this list with a name.
    #[allow(clippy::too_many_arguments)]
    fn new(
        config: SshConfig,
        context_id: Option<ContextId>,
        instance: String,
        scope_blocks_to_context: bool,
        rx: mpsc::Receiver<ChannelCmd>,
        event_tx: broadcast::Sender<ServerEvent>,
        status_tx: broadcast::Sender<ConnectionStatus>,
        status_watch_tx: watch::Sender<ConnectionStatus>,
        connection_epoch: Arc<AtomicU64>,
        midi_exchange: Arc<crate::midi_exchange::MidiExchangeSlot>,
        ledger_tx: watch::Sender<crate::ledger::LedgerState>,
        clock: crate::KernelClockHandle,
    ) -> Self {
        let (close_tx, close_rx) = mpsc::channel(1);
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        Self {
            config,
            instance,
            state: ActorState::Idle,
            bound_kernel_id: None,
            context_id,
            scope_blocks_to_context,
            extra_watched_contexts: BTreeSet::new(),
            joined_context_id: None,
            peer_registration: None,
            peer_attach_pending: false,
            vfs_activity_interval_ms: None,
            midi_exchange,
            ledger_tx,
            clock,
            context_feeds: HashMap::new(),
            connection: None,
            ping_task: None,
            connecting_task: None,
            close_tx,
            close_rx,
            internal_tx,
            internal_rx,
            rx,
            event_tx,
            status_tx,
            status_watch_tx,
            connection_epoch,
        }
    }

    /// Broadcast a `ConnectionStatus` matching the current state.
    fn broadcast_state(&self) {
        let status = match &self.state {
            ActorState::Idle => ConnectionStatus::Idle,
            ActorState::Connecting { attempt, .. } => {
                ConnectionStatus::Connecting { attempt: *attempt }
            }
            ActorState::Connected { since } => ConnectionStatus::Connected {
                kernel_id: self.bound_kernel_id.expect("bound_kernel_id set on Connected"),
                context_id: self.joined_context_id,
                since_ms: since.elapsed().as_millis() as u64,
            },
            ActorState::Closing { cause, .. } => ConnectionStatus::Closing {
                cause: cause.to_error_string(),
            },
            ActorState::Cooldown {
                next_attempt,
                until,
                last_error,
            } => {
                let until_ms = system_now_ms().saturating_add(
                    until.saturating_duration_since(Instant::now()).as_millis() as u64,
                );
                ConnectionStatus::Cooldown {
                    next_attempt: *next_attempt,
                    until_ms,
                    last_error: last_error.clone(),
                }
            }
            ActorState::Suspended => ConnectionStatus::Suspended,
            ActorState::Terminal { reason } => ConnectionStatus::Terminal {
                reason: reason.clone(),
            },
        };
        // Latest-value mirror first so a watcher woken by the broadcast (or a
        // reader racing this call) can't observe a stale level.
        let _ = self.status_watch_tx.send(status.clone());
        let _ = self.status_tx.send(status);
    }

    /// Transition to `Connecting` and spawn the handshake task.
    fn start_connecting(&mut self, attempt: u32) {
        // Fresh close channel per connection generation so late RpcError
        // signals from detached tasks on a torn-down connection can never
        // abort this handshake.
        let (close_tx, close_rx) = mpsc::channel(1);
        self.close_tx = close_tx;
        self.close_rx = close_rx;

        log::info!(
            "Actor connecting to {}:{} (attempt {}, instance={})",
            self.config.host, self.config.port, attempt, self.instance
        );
        self.state = ActorState::Connecting {
            attempt,
            started_at: Instant::now(),
        };
        let peer_registration = self.peer_registration_for_handshake();
        // This handshake now owns the replay for the snapshot above. An
        // AttachPeer arriving while it runs sets this back to true, and the
        // Connected transition replays that newer intent.
        let watched = watched_filter_contexts(
            self.scope_blocks_to_context,
            self.context_id,
            &self.extra_watched_contexts,
        );
        let task = spawn_handshake(
            self.config.clone(),
            self.context_id,
            self.instance.clone(),
            watched,
            self.event_tx.clone(),
            peer_registration,
            self.vfs_activity_interval_ms,
            self.midi_exchange.clone(),
            self.ledger_tx.clone(),
        );
        self.connecting_task = Some(task);
        self.broadcast_state();
    }

    /// Transition to `Connected` with a freshly-built connection.
    fn enter_connected(&mut self, built: BuiltConnection) {
        // Cancel any leftover handshake task (it succeeded — its task handle
        // is what produced `built` — but explicitly drop the handle to free
        // the slot).
        self.connecting_task = None;

        // `bound_kernel_id` is set on first connect and preserved across drops.
        let is_reconnect = self.bound_kernel_id.is_some();

        // Reset clock model only if the kernel identity changed.
        if self.bound_kernel_id.is_some_and(|prior| prior != built.kernel_id) {
            self.clock.reset();
        }

        self.bound_kernel_id = Some(built.kernel_id);
        self.joined_context_id = built.joined_context;
        self.connection = Some(ConnectionState {
            client: built.client,
            kernel: built.kernel.clone(),
        });
        self.state = ActorState::Connected {
            since: Instant::now(),
        };
        self.advance_connection_epoch();

        // Re-issue context feeds and emit Resubscribed so consumers refetch snapshots.
        self.resubscribe_context_feeds();

        // Replay an ordinary peer's AttachPeer that arrived while this
        // handshake was in flight. An audio node's was attached before this
        // point (`on_connect_outcome`).
        if let Some((config, audio_tx)) = self.take_pending_peer_registration() {
            let kernel = built.kernel.clone();
            tokio::task::spawn_local(async move {
                match tokio::time::timeout(
                    RPC_CALL_TIMEOUT,
                    kernel.attach_registration(&config, audio_tx),
                )
                .await
                {
                    Ok(Ok(_)) => log::info!(
                        "Attached peer '{}' after connect-time declaration",
                        config.nick
                    ),
                    Ok(Err(e)) => log::warn!("peer attach replay failed (non-fatal): {e}"),
                    Err(_) => log::warn!("peer attach replay timed out (non-fatal)"),
                }
            });
        }

        // Spawn the liveness pinger. It runs until aborted on Closing.
        let close_tx = self.close_tx.clone();
        let expected_kernel_id = built.kernel_id;
        let kernel = built.kernel;
        let clock = self.clock.clone();
        self.ping_task = Some(tokio::task::spawn_local(async move {
            run_ping_loop(kernel, expected_kernel_id, close_tx, clock).await;
        }));

        log::info!(
            "Actor connected: kernel_id={} context={:?}",
            built.kernel_id, self.joined_context_id,
        );

        if is_reconnect {
            let _ = self.event_tx.send(ServerEvent::Reconnected);
        }

        self.broadcast_state();
    }

    /// Mark a newly installed transport before observers can act on its
    /// Connected notification. Keeping this tiny transition separate makes
    /// the stale-result boundary directly testable without network I/O.
    fn advance_connection_epoch(&self) -> u64 {
        self.connection_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Transition to `Closing` from any state where a connection might be live.
    fn start_closing(&mut self, cause: CloseCause) {
        log::warn!("Actor closing connection: {}", cause.to_error_string());
        // Carry the attempt count from the state we're leaving so the next
        // backoff climbs instead of resetting. `Connected` carries 0 (a fresh
        // drop → next reconnect is attempt 1); a mid-handshake close keeps the
        // in-flight attempt; a cooldown close keeps the pending one.
        let attempt = match &self.state {
            ActorState::Connecting { attempt, .. } => *attempt,
            ActorState::Cooldown { next_attempt, .. } => *next_attempt,
            _ => 0,
        };
        self.state = ActorState::Closing {
            cause: cause.clone(),
            attempt,
        };
        // Abort and drop the live connection immediately so in-flight command
        // tasks holding `RpcClient` clones cannot pin the SSH socket open.
        if let Some(conn) = self.connection.take() {
            conn.client.abort();
        }
        // Abort the ping task; if it was about to fire a duplicate close,
        // that signal is now redundant.
        if let Some(task) = self.ping_task.take() {
            task.abort();
        }
        // If a stray handshake task was still alive (e.g., we got a close
        // while still Connecting), abort it.
        if let Some(task) = self.connecting_task.take() {
            task.abort();
        }
        self.broadcast_state();
    }

    /// Transition out of `Closing` to either `Cooldown` or `Terminal`.
    fn finish_closing(&mut self) {
        let ActorState::Closing { cause, attempt } =
            std::mem::replace(&mut self.state, ActorState::Idle)
        else {
            // Defensive — we should only reach finish_closing from Closing.
            log::error!("finish_closing called from non-Closing state");
            return;
        };

        if cause.is_terminal() {
            self.state = ActorState::Terminal {
                reason: cause.to_error_string(),
            };
            self.broadcast_state();
            return;
        }

        // Compute backoff. The attempt count carries over from the state we
        // closed from (captured in `start_closing`); `self.state` is now the
        // Idle placeholder, so we must use the carried value, not re-read it.
        let next_attempt = attempt.saturating_add(1).max(1);
        let backoff = backoff_for_attempt(next_attempt);
        let until = Instant::now() + backoff;
        log::info!(
            "Actor entering cooldown for {:?} before attempt {}",
            backoff, next_attempt,
        );
        self.state = ActorState::Cooldown {
            next_attempt,
            until,
            last_error: cause.to_error_string(),
        };
        self.broadcast_state();
    }

    /// React to a successful handshake.
    fn on_connect_outcome(&mut self, outcome: ConnectOutcome) {
        let attempt = match &self.state {
            ActorState::Connecting { attempt, .. } => *attempt,
            _ => {
                log::error!(
                    "on_connect_outcome from state {} — ignoring",
                    self.state.name()
                );
                return;
            }
        };
        self.connecting_task = None;
        match outcome {
            // An audio node declared since the handshake took its snapshot
            // attaches before anyone is told the connection is up. The actor
            // stays `Connecting`, inside the same total budget.
            ConnectOutcome::Ok(built) if self.audio_attach_is_pending() => {
                let registration = self.peer_registration_for_handshake();
                self.connecting_task = Some(tokio::task::spawn_local(async move {
                    match reattach_registration(&built.kernel, registration.as_ref()).await {
                        Ok(()) => ConnectOutcome::Ok(built),
                        Err(outcome) => outcome,
                    }
                }));
            }
            ConnectOutcome::Ok(built) => self.enter_connected(built),
            ConnectOutcome::Transient(msg) => {
                let next_attempt = attempt.saturating_add(1);
                let backoff = backoff_for_attempt(next_attempt);
                let until = Instant::now() + backoff;
                log::warn!(
                    "Handshake failed (transient, attempt {}): {} — next attempt in {:?}",
                    attempt, msg, backoff,
                );
                self.state = ActorState::Cooldown {
                    next_attempt,
                    until,
                    last_error: msg,
                };
                self.broadcast_state();
            }
            ConnectOutcome::Permanent(msg) => {
                log::error!("Handshake permanently failed: {}", msg);
                self.state = ActorState::Terminal { reason: msg };
                self.broadcast_state();
            }
        }
    }

    /// Reject a command with the current state's `NotReady` reason.
    ///
    /// Pure-intent subscription commands (`SubscribeContext`,
    /// `UnsubscribeContext`) are recorded/removed immediately and succeed even
    /// while `Connecting` or in `Cooldown`, so the next `Connected` edge
    /// replays them without forcing callers to race the handshake.
    fn reject_not_ready(&mut self, cmd: RpcCommand) {
        match cmd {
            RpcCommand::SubscribeContext {
                context_id,
                sender,
                reply,
            } => {
                self.context_feeds.insert(context_id, sender);
                let _ = reply.send(Ok(()));
                return;
            }
            RpcCommand::UnsubscribeContext { context_id, reply } => {
                self.unsubscribe_context_feed(context_id);
                let _ = reply.send(Ok(()));
                return;
            }
            RpcCommand::AttachPeer {
                ref config,
                ref audio_tx,
                ..
            } => {
                self.peer_registration = Some((config.clone(), audio_tx.clone()));
                self.peer_attach_pending = true;
            }
            _ => {}
        }
        let reason = match &self.state {
            ActorState::Idle => NotReadyReason::Idle,
            ActorState::Connecting { attempt, .. } => NotReadyReason::Connecting {
                attempt: *attempt,
            },
            ActorState::Cooldown {
                until, last_error, ..
            } => NotReadyReason::Cooldown {
                until_ms: system_now_ms().saturating_add(
                    until.saturating_duration_since(Instant::now()).as_millis() as u64,
                ),
                last_error: last_error.clone(),
            },
            ActorState::Closing { .. } => NotReadyReason::Closing,
            ActorState::Suspended => NotReadyReason::Suspended,
            _ => {
                // Caller should not have reached reject_not_ready in
                // Connected/Terminal; if they did, surface as Rpc error.
                cmd.reply_err(CallError::Rpc(format!(
                    "internal: reject from state {}",
                    self.state.name()
                )));
                return;
            }
        };
        cmd.reply_err(CallError::NotReady(reason));
    }

    /// Reject a command with the Terminal reason.
    fn reject_terminal(&self, cmd: RpcCommand) {
        if let ActorState::Terminal { reason } = &self.state {
            cmd.reply_err(CallError::PermanentlyFailed(reason.clone()));
        } else {
            cmd.reply_err(CallError::Rpc("internal: reject_terminal off-state".into()));
        }
    }

    /// Dispatch a command in `Connected`.
    ///
    /// Every command — including `JoinContext` — is spawned as a child task
    /// so the actor loop can keep reacting to close signals while the call
    /// is in flight. `JoinContext` signals back via `internal_tx` so the
    /// loop can update the cached `context_id` without holding `&mut self`
    /// across an await.
    fn dispatch(
        &mut self,
        cmd: RpcCommand,
        close_tx: mpsc::Sender<CloseCause>,
        span: tracing::Span,
    ) {
        let conn = self
            .connection
            .as_ref()
            .expect("dispatch called without Connected connection");

        match cmd {
            RpcCommand::JoinContext { context_id, reply } => {
                let kernel = conn.kernel.clone();
                let instance = self.instance.clone();
                let internal_tx = self.internal_tx.clone();
                tokio::task::spawn_local(
                    async move {
                        let result =
                            run_rpc_call(kernel.join_context(context_id, &instance), &close_tx)
                                .await;
                        if result.is_ok() {
                            // Best-effort: if the actor is shutting down,
                            // the channel is closed and the state update
                            // doesn't matter anyway.
                            let _ = internal_tx.send(InternalMsg::JoinedContext(context_id));
                        }
                        let _ = reply.send(result);
                    }
                    .instrument(span),
                );
            }
            RpcCommand::SubscribeContext {
                context_id,
                sender,
                reply,
            } => {
                // Recorded as intent first, issued second: a subscribe that
                // arrives while disconnected is not an error, it is a feed that
                // starts at the next Connected edge. Re-subscribing an already
                // followed context replaces its sender rather than stacking a
                // second pump onto the same feed.
                self.context_feeds.insert(context_id, sender.clone());
                self.issue_context_feed(context_id, sender, false);
                let _ = reply.send(Ok(()));
            }
            RpcCommand::UnsubscribeContext { context_id, reply } => {
                self.unsubscribe_context_feed(context_id);
                let _ = reply.send(Ok(()));
            }
            RpcCommand::ResubscribeBlocks { reply } => {
                // Inline: uses the live connection's kernel via the actor's
                // own scoped re-subscribe helper. Fire-and-forget on the wire;
                // we ack the caller immediately (the subscription replaces the
                // prior one on the server by (principal, instance)).
                self.resubscribe_blocks();
                let _ = reply.send(Ok(()));
            }
            RpcCommand::WatchContexts { add, remove, reply } => {
                for ctx in remove {
                    self.extra_watched_contexts.remove(&ctx);
                }
                for ctx in add {
                    self.extra_watched_contexts.insert(ctx);
                }
                let watched = watched_filter_contexts(
                    self.scope_blocks_to_context,
                    self.context_id,
                    &self.extra_watched_contexts,
                );
                // Re-issuing carries the same `instance`, so the server
                // replaces the prior subscription for this (principal,
                // instance) instead of stacking one — that is what makes
                // re-issuing on every watch-set change safe.
                self.resubscribe_blocks();
                let _ = reply.send(Ok(watched));
            }
            RpcCommand::SubscribeVfsActivity { interval_ms, reply } => {
                // Guard duplicate subscribes: only the first ask on a live
                // connection actually issues the RPC. There is no wire method
                // to "change interval" on an existing bridge, so a repeat
                // call is a harmless no-op rather than stacking a second
                // server-side timer task.
                if self.vfs_activity_interval_ms.is_some() {
                    let _ = reply.send(Ok(()));
                    return;
                }
                self.vfs_activity_interval_ms = Some(interval_ms);
                let kernel = conn.kernel.clone();
                let event_tx = self.event_tx.clone();
                tokio::task::spawn_local(
                    async move {
                        let forwarder = VfsActivityEventsForwarder { event_tx };
                        let client: crate::kaijutsu_capnp::vfs_activity_events::Client =
                            capnp_rpc::new_client(forwarder);
                        let result = run_rpc_call(
                            kernel.subscribe_vfs_activity(client, interval_ms),
                            &close_tx,
                        )
                        .await;
                        let _ = reply.send(result);
                    }
                    .instrument(span),
                );
            }
            RpcCommand::AttachPeer {
                config,
                audio_tx,
                reply,
            } => {
                // Remember the registration so the actor re-attaches on every
                // reconnect (mirrors how `context_id` drives re-join). Clone for
                // storage, then dispatch the attach itself as usual. Clones of
                // `conn` are taken before the `self` mutation so the immutable
                // borrow is released first.
                let client = conn.client.clone();
                let kernel = conn.kernel.clone();
                self.peer_registration = Some((config.clone(), audio_tx.clone()));
                self.peer_attach_pending = false;
                tokio::task::spawn_local(
                    dispatch_kernel_command(
                        RpcCommand::AttachPeer {
                            config,
                            audio_tx,
                            reply,
                        },
                        client,
                        kernel,
                        close_tx,
                    )
                    .instrument(span),
                );
            }
            other => {
                let client = conn.client.clone();
                let kernel = conn.kernel.clone();
                tokio::task::spawn_local(
                    dispatch_kernel_command(other, client, kernel, close_tx).instrument(span),
                );
            }
        }
    }

    /// Apply an internal state-update message from a spawned child task.
    fn apply_internal(&mut self, msg: InternalMsg) {
        match msg {
            InternalMsg::JoinedContext(ctx) => {
                self.context_id = Some(ctx);
                self.joined_context_id = Some(ctx);
                // For single-context clients, re-scope block events to this
                // context now that we know it. The initial subscription (made
                // at connect, before any context existed) is kernel-wide;
                // leaving it unscoped floods the client with every other
                // context's block events. The re-subscribe carries the same
                // `instance`, so the server replaces the unscoped subscription
                // rather than stacking. Multi-context clients (the app) skip
                // this — they need kernel-wide delivery.
                if self.scope_blocks_to_context {
                    self.resubscribe_blocks();
                }
                self.broadcast_state();
            }
        }
    }

    /// Issue one context feed's `subscribeContext` on the live connection.
    ///
    /// Subscribe runs before announcing `Resubscribed` (and before pumping any
    /// deliveries into `sender`), so a consumer never receives post-reconnect
    /// deltas ahead of `Resubscribed` and never receives a bogus `Resubscribed`
    /// for a subscribe that failed. If the RPC fails or times out, we emit
    /// `FeedEvent::Terminated` so the consumer recovers instead of sitting on a
    /// frozen receiver.
    ///
    /// No-op when not Connected — the intent stays in `context_feeds` and is
    /// replayed on the Connected edge.
    fn issue_context_feed(
        &self,
        context_id: ContextId,
        sender: mpsc::Sender<crate::context_feed::FeedEvent>,
        announce_resubscribe: bool,
    ) {
        let Some(conn) = self.connection.as_ref() else {
            return;
        };
        let kernel = conn.kernel.clone();
        tokio::task::spawn_local(async move {
            let (observer, rx) = crate::context_feed::context_feed_channel(CONTEXT_FEED_QUEUE);
            let sub_result = tokio::time::timeout(
                SUBSCRIBE_TIMEOUT,
                kernel.subscribe_context(context_id, observer),
            )
            .await;
            pump_context_feed(context_id, sender, announce_resubscribe, sub_result, rx).await;
        });
    }

    /// Re-issue every context feed on a new connection, telling each consumer
    /// to rehydrate first. A feed whose receiver was dropped has no consumer
    /// to tell and leaves the table instead.
    fn resubscribe_context_feeds(&mut self) {
        self.context_feeds.retain(|_, sender| !sender.is_closed());
        for (context_id, sender) in &self.context_feeds {
            self.issue_context_feed(*context_id, sender.clone(), true);
        }
    }

    /// Drop one context's feed intent (`RpcCommand::UnsubscribeContext`).
    ///
    /// This is the only place `context_feeds` loses an entry. Nothing else
    /// writes the map after this runs for `context_id`: `issue_context_feed`
    /// never touches `context_feeds` (it only holds the `Sender` its caller
    /// handed it), and `resubscribe_context_feeds` only reads it — so a task
    /// that `issue_context_feed` spawned before this call cannot race the
    /// removal back open. Such a task keeps pumping its own clone of the
    /// sender until the consumer drops the matching receiver, at which point
    /// its `sender.send` fails and it exits on its own, dropping the
    /// observer capability the way any released feed does.
    fn unsubscribe_context_feed(&mut self, context_id: ContextId) {
        self.context_feeds.remove(&context_id);
    }

    /// (Re)issue the block-events subscription scoped to `watched_filter_contexts`,
    /// replacing any prior subscription on `(principal, instance)`. Best-effort.
    fn resubscribe_blocks(&self) {
        let Some(conn) = self.connection.as_ref() else {
            return;
        };
        let kernel = conn.kernel.clone();
        let event_tx = self.event_tx.clone();
        let instance = self.instance.clone();
        let midi_exchange = self.midi_exchange.clone();
        let contexts = watched_filter_contexts(
            self.scope_blocks_to_context,
            self.context_id,
            &self.extra_watched_contexts,
        );
        tokio::task::spawn_local(async move {
            let (block_client, filter) =
                block_events_client_and_filter(&event_tx, contexts, midi_exchange);
            match tokio::time::timeout(
                SUBSCRIBE_TIMEOUT,
                kernel.subscribe_blocks_filtered(block_client, &filter, &instance),
            )
            .await
            {
                Ok(Ok(())) => {
                    log::debug!(
                        "Re-subscribed block events scoped to {:?}",
                        filter.context_ids
                    )
                }
                Ok(Err(e)) => log::warn!("Block re-subscribe failed (non-fatal): {e}"),
                Err(_) => log::warn!("Block re-subscribe timed out (non-fatal)"),
            }
        });
    }

    /// Tear down any live transport/handshake and park cleanly in `Suspended`.
    fn enter_suspended(&mut self) {
        if let Some(conn) = self.connection.take() {
            conn.client.abort();
        }
        self.abort_background_tasks();
        let (close_tx, close_rx) = mpsc::channel(1);
        self.close_tx = close_tx;
        self.close_rx = close_rx;
        if !matches!(self.state, ActorState::Suspended) {
            log::info!("Actor suspended");
            self.state = ActorState::Suspended;
            self.broadcast_state();
        }
    }

    /// Handle explicit mobile lifecycle commands (`Suspend`, `Resume`,
    /// `ReconnectNow`) inline from any non-terminal state. Returns `Some(cmd)`
    /// for all other commands so the caller can dispatch or reject them.
    fn handle_lifecycle_command(&mut self, cmd: RpcCommand) -> Option<RpcCommand> {
        match cmd {
            RpcCommand::Suspend { reply } => {
                self.enter_suspended();
                let _ = reply.send(Ok(()));
                None
            }
            RpcCommand::Resume { reply } => {
                match &self.state {
                    ActorState::Suspended | ActorState::Cooldown { .. } | ActorState::Idle => {
                        self.start_connecting(1);
                    }
                    ActorState::Connecting { .. } | ActorState::Connected { .. } => {}
                    ActorState::Closing { .. } | ActorState::Terminal { .. } => {}
                }
                let _ = reply.send(Ok(()));
                None
            }
            RpcCommand::ReconnectNow { reply } => {
                if let Some(conn) = self.connection.take() {
                    conn.client.abort();
                }
                self.abort_background_tasks();
                self.start_connecting(1);
                let _ = reply.send(Ok(()));
                None
            }
            other => Some(other),
        }
    }

    /// Cancel any running ping/handshake tasks. Used during shutdown.
    fn abort_background_tasks(&mut self) {
        if let Some(t) = self.ping_task.take() {
            t.abort();
        }
        if let Some(t) = self.connecting_task.take() {
            t.abort();
        }
    }

    /// Main FSM loop.
    async fn run(mut self) {
        self.broadcast_state();

        loop {
            // Trace state transitions at debug level so reconnect dynamics
            // are visible in normal logs without enabling trace.
            log::debug!("actor state: {}", self.state.name());

            match &self.state {
                ActorState::Idle => {
                    // Eager connect on startup; Idle is transient.
                    self.start_connecting(1);
                }

                ActorState::Cooldown { until, .. } => {
                    let next_attempt = match self.state {
                        ActorState::Cooldown { next_attempt, .. } => next_attempt,
                        _ => unreachable!(),
                    };
                    let sleep = tokio::time::sleep_until((*until).into());
                    tokio::pin!(sleep);
                    tokio::select! {
                        cmd = self.rx.recv() => {
                            let Some(envelope) = cmd else {
                                self.start_closing(CloseCause::Shutdown);
                                continue;
                            };
                            if let Some(cmd) = self.handle_lifecycle_command(envelope.command) {
                                self.reject_not_ready(cmd);
                            }
                        }
                        _ = &mut sleep => {
                            self.start_connecting(next_attempt);
                        }
                    }
                }

                ActorState::Connecting { started_at, attempt } => {
                    let started_at = *started_at;
                    let attempt = *attempt;
                    let total_deadline =
                        tokio::time::Instant::from_std(started_at + CONNECT_TOTAL_BUDGET);
                    let total_sleep = tokio::time::sleep_until(total_deadline);
                    tokio::pin!(total_sleep);

                    let task = self
                        .connecting_task
                        .as_mut()
                        .expect("connecting_task set in Connecting");

                    enum ConnStep {
                        Reject(RpcCommand),
                        Shutdown,
                        Close(CloseCause),
                        Outcome(ConnectOutcome),
                        TotalBudget,
                    }
                    let step = tokio::select! {
                        cmd = self.rx.recv() => {
                            match cmd {
                                Some(c) => ConnStep::Reject(c.command),
                                None => ConnStep::Shutdown,
                            }
                        }
                        cause = self.close_rx.recv() => {
                            ConnStep::Close(cause.unwrap_or(CloseCause::Shutdown))
                        }
                        outcome = task => {
                            match outcome {
                                Ok(o) => ConnStep::Outcome(o),
                                Err(join_err) => ConnStep::Outcome(
                                    ConnectOutcome::Transient(format!(
                                        "handshake task: {}", join_err
                                    ))
                                ),
                            }
                        }
                        _ = &mut total_sleep => ConnStep::TotalBudget,
                    };
                    match step {
                        ConnStep::Reject(cmd) => {
                            if let Some(cmd) = self.handle_lifecycle_command(cmd) {
                                self.reject_not_ready(cmd);
                            }
                        }
                        ConnStep::Shutdown => self.start_closing(CloseCause::Shutdown),
                        ConnStep::Close(cause) => self.start_closing(cause),
                        ConnStep::Outcome(o) => self.on_connect_outcome(o),
                        ConnStep::TotalBudget => {
                            log::warn!(
                                "Connect exceeded total budget {:?}; forcing cooldown",
                                CONNECT_TOTAL_BUDGET,
                            );
                            if let Some(t) = self.connecting_task.take() {
                                t.abort();
                            }
                            let next_attempt = attempt.saturating_add(1);
                            let backoff = backoff_for_attempt(next_attempt);
                            let until = Instant::now() + backoff;
                            self.state = ActorState::Cooldown {
                                next_attempt,
                                until,
                                last_error: format!(
                                    "connect exceeded total budget ({:?})",
                                    CONNECT_TOTAL_BUDGET
                                ),
                            };
                            self.broadcast_state();
                        }
                    }
                }

                ActorState::Connected { .. } => {
                    let close_tx = self.close_tx.clone();
                    tokio::select! {
                        // `biased` orders the branches deterministically:
                        // close > internal state updates > new commands.
                        // Without bias, a steady stream of commands could
                        // starve the close branch — i.e., we'd never notice
                        // the ping task signalled disconnect.
                        biased;
                        cause = self.close_rx.recv() => {
                            self.start_closing(cause.unwrap_or(CloseCause::Shutdown));
                        }
                        msg = self.internal_rx.recv() => {
                            if let Some(m) = msg {
                                self.apply_internal(m);
                            }
                        }
                        cmd = self.rx.recv() => {
                            match cmd {
                                Some(ChannelCmd { command, span }) => {
                                    if let Some(command) = self.handle_lifecycle_command(command) {
                                        self.dispatch(command, close_tx, span);
                                    }
                                }
                                None => self.start_closing(CloseCause::Shutdown),
                            }
                        }
                    }
                }

                ActorState::Closing { .. } => {
                    // Connection already dropped in start_closing; nothing
                    // else to await here. Transition immediately.
                    self.finish_closing();
                }

                ActorState::Suspended => {
                    match self.rx.recv().await {
                        Some(envelope) => {
                            if let Some(cmd) = self.handle_lifecycle_command(envelope.command) {
                                self.reject_not_ready(cmd);
                            }
                        }
                        None => self.start_closing(CloseCause::Shutdown),
                    }
                }

                ActorState::Terminal { .. } => {
                    // Absorbing state. Reject all incoming commands.
                    tokio::select! {
                        cmd = self.rx.recv() => {
                            let Some(envelope) = cmd else {
                                // mpsc closed — done.
                                break;
                            };
                            self.reject_terminal(envelope.command);
                        }
                    }
                }
            }
        }

        self.abort_background_tasks();
        log::debug!("Actor shutting down: loop exited");
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Handshake task
// ────────────────────────────────────────────────────────────────────────────

/// The set of contexts a block-events subscription should filter to, given
/// the actor's scoping policy, its joined context, and any extra contexts a
/// caller has asked to watch on top of it (`ActorHandle::watch_contexts` —
/// e.g. a forked child context a delegated turn needs events from).
///
/// A kernel-wide client (`scope_blocks_to_context == false`) always gets an
/// empty result: empty is the wire's "unconstrained" filter, and no extra
/// watch can narrow delivery for a client that already gets everything. A
/// scoped client's result is `joined` (when set) plus every id in `extra`,
/// deduplicated and in a stable (sorted) order — stable so the log line and
/// the wire filter don't jitter between equivalent calls.
fn watched_filter_contexts(
    scope_blocks_to_context: bool,
    joined: Option<ContextId>,
    extra: &BTreeSet<ContextId>,
) -> Vec<ContextId> {
    if !scope_blocks_to_context {
        return Vec::new();
    }
    let mut watched = extra.clone();
    if let Some(ctx) = joined {
        watched.insert(ctx);
    }
    watched.into_iter().collect()
}

/// Spawn the connect-handshake task. Returns a JoinHandle the actor can
/// select on. The task runs each step with its own per-phase deadline so
/// the failure mode names the slow phase.
#[allow(clippy::too_many_arguments)] // the handshake's inputs, one per subscription it re-establishes
fn spawn_handshake(
    config: SshConfig,
    context_id: Option<ContextId>,
    instance: String,
    watched: Vec<ContextId>,
    event_tx: broadcast::Sender<ServerEvent>,
    peer_registration: Option<(PeerConfig, Option<std::sync::mpsc::Sender<AudioNodeInvocation>>)>,
    vfs_activity_interval_ms: Option<u32>,
    midi_exchange: Arc<crate::midi_exchange::MidiExchangeSlot>,
    ledger_tx: watch::Sender<crate::ledger::LedgerState>,
) -> JoinHandle<ConnectOutcome> {
    tokio::task::spawn_local(async move {
        connect_handshake(
            config,
            context_id,
            instance,
            watched,
            event_tx,
            peer_registration,
            vfs_activity_interval_ms,
            midi_exchange,
            ledger_tx,
        )
        .await
    })
}

/// Build the block-events callback client + filter (empty filter = kernel-wide).
fn block_events_client_and_filter(
    event_tx: &broadcast::Sender<ServerEvent>,
    contexts: Vec<ContextId>,
    midi_exchange: Arc<crate::midi_exchange::MidiExchangeSlot>,
) -> (
    crate::kaijutsu_capnp::block_events::Client,
    kaijutsu_types::BlockEventFilter,
) {
    let block_fwd = BlockEventsForwarder {
        event_tx: event_tx.clone(),
        midi_exchange,
        last_ordered_seq: std::sync::atomic::AtomicU64::new(0),
        last_timing_seq: std::sync::atomic::AtomicU64::new(0),
        closed: std::sync::atomic::AtomicBool::new(false),
        dropped_since_closed: std::sync::atomic::AtomicU64::new(0),
    };
    let block_client: crate::kaijutsu_capnp::block_events::Client =
        capnp_rpc::new_client(block_fwd);
    let filter = if contexts.is_empty() {
        kaijutsu_types::BlockEventFilter::default()
    } else {
        kaijutsu_types::BlockEventFilter {
            context_ids: contexts,
            ..Default::default()
        }
    };
    (block_client, filter)
}

/// True when `e` is the kernel's own answer to an attach, as opposed to a
/// connection that failed before it answered.
///
/// capnp-rpc prefixes an exception sent by the other side with
/// `remote exception: `. A local transport failure can carry the same `Failed`
/// kind without the prefix, so the kind alone cannot tell them apart.
fn is_attach_refusal(e: &crate::RpcError) -> bool {
    match e {
        crate::RpcError::Capnp(e) => {
            matches!(e.kind, capnp::ErrorKind::Failed | capnp::ErrorKind::Unimplemented)
                && e.extra().starts_with("remote exception: ")
        }
        // `attach_audio_node` reports a kernel without the method as `Other`.
        crate::RpcError::Other(_)
        | crate::RpcError::ServerError(_)
        | crate::RpcError::Refused(_)
        | crate::RpcError::Vfs { .. } => true,
        crate::RpcError::NotInSchema(_)
        | crate::RpcError::Utf8(_)
        | crate::RpcError::NotConnected
        | crate::RpcError::CapabilityLost => false,
    }
}

/// Attach the remembered registration on a connection being built.
///
/// An audio node is the daemon's whole purpose, so the connection counts only
/// with the node on it: a refusal is `Permanent`, and a lost or unanswered
/// attach is `Transient` and dials again. Ordinary presence is best-effort.
async fn reattach_registration(
    kernel: &KernelHandle,
    registration: Option<&(PeerConfig, Option<std::sync::mpsc::Sender<AudioNodeInvocation>>)>,
) -> Result<(), ConnectOutcome> {
    let Some((cfg, audio_tx)) = registration else {
        return Ok(());
    };
    let result =
        tokio::time::timeout(RPC_CALL_TIMEOUT, kernel.attach_registration(cfg, audio_tx.clone())).await;
    let (error, refused) = match result {
        Ok(Ok(_)) => {
            log::info!("Attached '{}' on connect", cfg.nick);
            return Ok(());
        }
        Ok(Err(e)) => (e.to_string(), is_attach_refusal(&e)),
        Err(_) => (format!("no answer within {RPC_CALL_TIMEOUT:?}"), false),
    };
    if audio_tx.is_none() {
        log::warn!("peer re-attach failed (non-fatal): {error}");
        return Ok(());
    }
    Err(if refused {
        ConnectOutcome::Permanent(format!("the kernel refused audio node '{}': {error}", cfg.nick))
    } else {
        ConnectOutcome::Transient(format!("attach audio node '{}': {error}", cfg.nick))
    })
}

#[allow(clippy::too_many_arguments)] // mirrors spawn_handshake's parameter list exactly
async fn connect_handshake(
    config: SshConfig,
    context_id: Option<ContextId>,
    instance: String,
    watched: Vec<ContextId>,
    event_tx: broadcast::Sender<ServerEvent>,
    peer_registration: Option<(PeerConfig, Option<std::sync::mpsc::Sender<AudioNodeInvocation>>)>,
    vfs_activity_interval_ms: Option<u32>,
    midi_exchange: Arc<crate::midi_exchange::MidiExchangeSlot>,
    ledger_tx: watch::Sender<crate::ledger::LedgerState>,
) -> ConnectOutcome {
    // 1. SSH dial + auth + channel open (with per-phase deadline).
    let client = match tokio::time::timeout(SSH_DIAL_TIMEOUT, connect_ssh(config)).await {
        Ok(Ok(c)) => c,
        Ok(Err(ConnectError::Ssh(e))) if e.is_permanent() => {
            return ConnectOutcome::Permanent(format!("ssh: {e}"));
        }
        Ok(Err(e)) => return ConnectOutcome::Transient(format!("ssh: {e}")),
        Err(_) => {
            return ConnectOutcome::Transient(format!(
                "ssh dial exceeded {:?}",
                SSH_DIAL_TIMEOUT
            ));
        }
    };

    // 2. bind_kernel — capability handout. Should be ~1ms.
    let (kernel, kernel_id) = match tokio::time::timeout(
        RPC_BIND_KERNEL_TIMEOUT,
        client.bind_kernel(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            // Non-disconnect bind_kernel errors are server-side logic
            // failures (e.g., kernel state corrupt) — retrying won't help.
            let msg = format!("bind_kernel: {e}");
            return if is_disconnect_error(&msg) {
                ConnectOutcome::Transient(msg)
            } else {
                ConnectOutcome::Permanent(msg)
            };
        }
        Err(_) => {
            return ConnectOutcome::Transient(format!(
                "bind_kernel exceeded {:?}",
                RPC_BIND_KERNEL_TIMEOUT
            ));
        }
    };

    // 3. join_context if a context was specified. Optional.
    let joined_context = if let Some(ctx) = context_id {
        match tokio::time::timeout(
            RPC_JOIN_CONTEXT_TIMEOUT,
            kernel.join_context(ctx, &instance),
        )
        .await
        {
            Ok(Ok(c)) => Some(c),
            Ok(Err(e)) => {
                // join_context returns an application error when the context
                // does not exist (e.g., kernel restart with a fresh db, or
                // the context was deleted). Looping on that produces an
                // infinite reconnect — surface as Permanent so the actor
                // settles in Terminal. Disconnect errors stay Transient.
                let msg = format!("join_context: {e}");
                return if is_disconnect_error(&msg) {
                    ConnectOutcome::Transient(msg)
                } else {
                    ConnectOutcome::Permanent(msg)
                };
            }
            Err(_) => {
                return ConnectOutcome::Transient(format!(
                    "join_context exceeded {:?}",
                    RPC_JOIN_CONTEXT_TIMEOUT
                ));
            }
        }
    } else {
        None
    };

    // 3.5. Re-attach the remembered registration (the kernel's registries
    //      reset on restart).
    if let Err(outcome) = reattach_registration(&kernel, peer_registration.as_ref()).await {
        return outcome;
    }

    // 3.6. Re-subscribe to the VFS activity digest stream if previously requested (best-effort).
    if let Some(interval_ms) = vfs_activity_interval_ms {
        let vfs_activity_fwd = VfsActivityEventsForwarder {
            event_tx: event_tx.clone(),
        };
        let vfs_activity_client: crate::kaijutsu_capnp::vfs_activity_events::Client =
            capnp_rpc::new_client(vfs_activity_fwd);
        match tokio::time::timeout(
            RPC_CALL_TIMEOUT,
            kernel.subscribe_vfs_activity(vfs_activity_client, interval_ms),
        )
        .await
        {
            Ok(Ok(())) => log::info!("Re-subscribed vfs activity on connect"),
            Ok(Err(e)) => log::warn!("vfs activity re-subscribe failed (non-fatal): {e}"),
            Err(_) => log::warn!("vfs activity re-subscribe timed out (non-fatal)"),
        }
    }

    // 3.7. Reseed the open asks and subscribe to the ledger push from the
    //      generation the listing was read at, so nothing between the two
    //      is lost. BEST-EFFORT: a failure leaves the state unsynced and
    //      must not abort an otherwise-healthy handshake.
    {
        ledger_tx.send_modify(|state| state.synced = false);
        match tokio::time::timeout(RPC_CALL_TIMEOUT, kernel.list_asks(&kaijutsu_types::AskFilter::default())).await {
            Ok(Ok(listing)) => {
                let generation = listing.generation;
                ledger_tx.send_replace(crate::ledger::LedgerState::from_listing(generation, listing.asks));
                let sink = ledger_tx.clone();
                let ledger_client: crate::kaijutsu_capnp::ledger_events::Client =
                    capnp_rpc::new_client(LedgerEventsForwarder {
                        on_push: Box::new(move |push| sink.send_modify(|state| state.apply(&push))),
                    });
                match tokio::time::timeout(RPC_CALL_TIMEOUT, kernel.subscribe_ledger_events(ledger_client, generation)).await {
                    Ok(Ok(())) => log::info!("Subscribed ledger push from generation {generation}"),
                    Ok(Err(e)) => {
                        log::warn!("ledger push subscribe failed (non-fatal): {e}");
                        ledger_tx.send_modify(|state| state.synced = false);
                    }
                    Err(_) => {
                        log::warn!("ledger push subscribe timed out (non-fatal)");
                        ledger_tx.send_modify(|state| state.synced = false);
                    }
                }
            }
            Ok(Err(e)) => log::warn!("ledger listing failed (non-fatal): {e}"),
            Err(_) => log::warn!("ledger listing timed out (non-fatal)"),
        }
    }

    // 4. Subscribe to block, resource, editor, and turn events in parallel.
    //    `watched` is precomputed before the handshake; `JoinedContext` re-scopes if needed.
    let (block_client, filter) =
        block_events_client_and_filter(&event_tx, watched, midi_exchange);

    let resource_fwd = ResourceEventsForwarder {
        event_tx: event_tx.clone(),
    };
    let resource_client: crate::kaijutsu_capnp::resource_events::Client =
        capnp_rpc::new_client(resource_fwd);

    // Editor push events ride the same shared `event_tx` ServerEvent broadcast,
    // so `EditorStateChanged`/`EditorClosed` reach the app via the same stream
    // the renderer drains. The editor subscription is kernel-wide (session ids
    // are global; no per-context filter).
    let editor_fwd = EditorEventsForwarder {
        event_tx: event_tx.clone(),
    };
    let editor_client: crate::kaijutsu_capnp::editor_events::Client =
        capnp_rpc::new_client(editor_fwd);

    // Turn outcomes ride the same shared `event_tx`, alongside the editor and
    // block streams. Kernel-wide for the same reason the editor channel is: the
    // event names its own context. Part of the MANDATORY subscription set, not
    // an opt-in like the VFS digest — knowing a turn ended is not decorative,
    // and a client that entered Connected without it would be back to guessing
    // completion from block-status polling.
    let turn_fwd = TurnEventsForwarder {
        event_tx: event_tx.clone(),
    };
    let turn_client: crate::kaijutsu_capnp::turn_events::Client =
        capnp_rpc::new_client(turn_fwd);

    let subscribe_block = kernel.subscribe_blocks_filtered(block_client, &filter, &instance);
    let subscribe_resource = kernel.subscribe_mcp_resources(resource_client, &instance);
    let subscribe_editor = kernel.subscribe_editor(editor_client);
    let subscribe_turns = kernel.subscribe_turn_events(turn_client);

    // `try_join!` short-circuits: if any subscription fails, the others are
    // cancelled and we return immediately. `futures::future::join` would wait
    // for all, eating budget for nothing.
    let subscribe_both = async {
        tokio::try_join!(
            subscribe_block,
            subscribe_resource,
            subscribe_editor,
            subscribe_turns
        )
        .map(|_| ())
        .map_err(|e| format!("subscribe: {e}"))
    };

    match tokio::time::timeout(SUBSCRIBE_TIMEOUT, subscribe_both).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return ConnectOutcome::Transient(e),
        Err(_) => {
            return ConnectOutcome::Transient(format!(
                "subscribe exceeded {:?}",
                SUBSCRIBE_TIMEOUT
            ));
        }
    }

    ConnectOutcome::Ok(BuiltConnection {
        client,
        kernel: kernel.clone(),
        kernel_id,
        joined_context,
    })
}

// ────────────────────────────────────────────────────────────────────────────
// Liveness pinger
// ────────────────────────────────────────────────────────────────────────────

/// Round trips in the connect-time burst. Four samples get a node inside its
/// own uncertainty within a second of connecting, instead of waiting out
/// three 30 s liveness intervals before it can age a stamp.
const CLOCK_BURST_PINGS: usize = 4;

/// Gap between the burst's round trips — long enough that each one sees a
/// different queue state, short enough that the whole burst finishes inside
/// the first second.
const CLOCK_BURST_GAP: Duration = Duration::from_millis(250);

/// Run ping forever until aborted or ping fails (signals `close_tx`).
/// Each round trip also samples the kernel's clock (`docs/time.md`).
async fn run_ping_loop(
    kernel: KernelHandle,
    expected_kernel_id: KernelId,
    close_tx: mpsc::Sender<CloseCause>,
    clock: crate::KernelClockHandle,
) {
    for n in 0..CLOCK_BURST_PINGS {
        if n > 0 {
            tokio::time::sleep(CLOCK_BURST_GAP).await;
        }
        if !ping_once(&kernel, expected_kernel_id, &close_tx, &clock).await {
            return;
        }
    }

    let mut ticker = tokio::time::interval(PING_INTERVAL);
    // Skip the first immediate tick — the burst above just pinged.
    ticker.tick().await;

    loop {
        ticker.tick().await;
        if !ping_once(&kernel, expected_kernel_id, &close_tx, &clock).await {
            return;
        }
    }
}

/// One liveness round trip, which is also one clock sample. Returns `false`
/// when the loop should stop — a close cause has already been signalled.
async fn ping_once(
    kernel: &KernelHandle,
    expected_kernel_id: KernelId,
    close_tx: &mpsc::Sender<CloseCause>,
    clock: &crate::KernelClockHandle,
) -> bool {
    // Sampled as close to the wire as this loop can get: the round trip is
    // measured on the monotonic clock, the wallclock pair brackets it.
    let sent = Instant::now();
    let sent_epoch_ns = crate::local_epoch_ns();
    match tokio::time::timeout(PING_TIMEOUT, kernel.ping()).await {
        Ok(Ok(reply)) => {
            let received = Instant::now();
            let received_epoch_ns = crate::local_epoch_ns();
            if reply.kernel_id != expected_kernel_id {
                log::warn!(
                    "Ping returned kernel_id mismatch: expected {}, got {}",
                    expected_kernel_id, reply.kernel_id
                );
                let _ = close_tx.try_send(CloseCause::KernelIdChanged {
                    expected: expected_kernel_id,
                    got: reply.kernel_id,
                });
                return false;
            }
            observe_clock_sample(
                clock,
                kaijutsu_audio::ClockSample {
                    sent,
                    sent_epoch_ns,
                    kernel_epoch_ns: reply.server_epoch_ns(),
                    received,
                    received_epoch_ns,
                },
            );
            log::trace!("ping ok for kernel_id={}", expected_kernel_id);
            true
        }
        Ok(Err(e)) => {
            log::warn!("ping rpc error: {e}");
            let _ = close_tx.try_send(CloseCause::PingFailed(e.to_string()));
            false
        }
        Err(_) => {
            log::warn!("ping exceeded {:?}", PING_TIMEOUT);
            let _ = close_tx.try_send(CloseCause::PingFailed(format!(
                "timeout {:?}",
                PING_TIMEOUT
            )));
            false
        }
    }
}

/// Fold one round trip into the clock model and publish the result. A sample
/// the model refuses (a kernel too old to carry a wallclock at all) leaves
/// the node stamping with its own clock, which is what it did before the
/// model existed.
fn observe_clock_sample(clock: &crate::KernelClockHandle, sample: kaijutsu_audio::ClockSample) {
    if !clock.observe(sample) {
        return;
    }
    let snapshot = clock.snapshot();
    if let (Some(offset_ns), Some(uncertainty_ns)) =
        (snapshot.offset_ns, snapshot.uncertainty_ns)
    {
        kaijutsu_telemetry::record_clock_offset(
            offset_ns as f64 / 1_000_000.0,
            uncertainty_ns as f64 / 1_000_000.0,
        );
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Kernel-level command dispatch (concurrent child tasks)
// ────────────────────────────────────────────────────────────────────────────

async fn dispatch_kernel_command(
    cmd: RpcCommand,
    client: RpcClient,
    kernel: KernelHandle,
    close_tx: mpsc::Sender<CloseCause>,
) {
    match cmd {
        // ── Drift ──
        RpcCommand::DriftQueue { reply } => {
            dispatch!(kernel, reply, close_tx, k, k.drift_queue());
        }
        RpcCommand::DriftCancel { staged_id, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.drift_cancel(staged_id));
        }

        // ── Context ──
        RpcCommand::GetContextId { reply } => {
            dispatch!(kernel, reply, close_tx, k, k.get_context_id());
        }
        RpcCommand::ListContexts { reply } => {
            dispatch!(kernel, reply, close_tx, k, k.list_contexts());
        }
        RpcCommand::ListTracks { reply } => {
            dispatch!(kernel, reply, close_tx, k, k.list_tracks());
        }
        RpcCommand::ListSkills { reply } => {
            dispatch!(kernel, reply, close_tx, k, k.list_skills());
        }
        RpcCommand::ReadSkill { name_or_uri, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.read_skill(&name_or_uri));
        }
        RpcCommand::VfsSnapshot { path, depth, max_entries, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.vfs_snapshot(&path, depth, max_entries));
        }
        RpcCommand::RenameContext { context_id, label, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.rename_context(context_id, &label));
        }
        RpcCommand::AuthorBlock { req, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.author_block(&req));
        }
        RpcCommand::CompleteBlock { context_id, block_id, status, is_error, exit_code, reply } => {
            dispatch!(
                kernel,
                reply,
                close_tx,
                k,
                k.complete_block(context_id, &block_id, status, is_error, exit_code)
            );
        }
        RpcCommand::SearchSimilar { query, k: topk, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.search_similar(&query, topk));
        }
        RpcCommand::GetNeighbors { context_id, k: topk, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.get_neighbors(context_id, topk));
        }
        RpcCommand::GetClusters { min_cluster_size, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.get_clusters(min_cluster_size));
        }
        RpcCommand::ResolveContextLabel { label, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.resolve_context_label(&label));
        }

        // ── Blocks / Change Feed ──
        RpcCommand::GetBlocks {
            context_id,
            query,
            reply,
        } => {
            dispatch!(kernel, reply, close_tx, k, k.get_blocks(context_id, &query));
        }
        RpcCommand::GetBlocksVersioned {
            context_id,
            query,
            reply,
        } => {
            dispatch!(
                kernel,
                reply,
                close_tx,
                k,
                k.get_blocks_versioned(context_id, &query)
            );
        }
        RpcCommand::GetContextVersion { context_id, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.get_context_version(context_id));
        }
        RpcCommand::TurnInFlight { context_id, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.turn_in_flight(context_id));
        }
        RpcCommand::CompactContext { context_id, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.compact_context(context_id));
        }

        // ── Shell / Execution ──
        RpcCommand::Execute { code, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.execute(&code));
        }
        RpcCommand::ShellExecute {
            code,
            context_id,
            user_initiated,
            reply,
        } => {
            dispatch!(
                kernel, reply, close_tx, k,
                k.shell_submit(&code, context_id, user_initiated)
            );
        }
        RpcCommand::SetBlockExcluded {
            context_id,
            block_id,
            excluded,
            reply,
        } => {
            dispatch!(
                kernel, reply, close_tx, k,
                k.set_block_excluded(context_id, &block_id, excluded)
            );
        }
        RpcCommand::Interrupt { exec_id, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.interrupt(exec_id));
        }
        RpcCommand::Complete {
            partial,
            cursor,
            reply,
        } => {
            dispatch!(kernel, reply, close_tx, k, k.complete(&partial, cursor));
        }
        RpcCommand::GetCommandHistory { limit, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.get_command_history(limit));
        }

        // ── Addressed Shell State ──
        RpcCommand::GetContextCwd { context_id, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.get_context_cwd(context_id));
        }
        RpcCommand::SetContextCwd { context_id, path, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.set_context_cwd(context_id, &path));
        }
        // Structured commands use the gate-aware deadline. The server owns
        // accepted execution; a client timeout only stops this wait.
        // Starting servers spawns processes and waits on each handshake,
        // which can outlast the request tier.
        RpcCommand::DeclareContextMcpServers { context_id, servers, reply } => {
            dispatch_deadline!(
                kernel, reply, close_tx, k,
                kaijutsu_types::timeout::tiers::WORK,
                k.declare_context_mcp_servers(context_id, &servers)
            );
        }
        RpcCommand::ExecuteKj { context_id, argv, reply } => {
            dispatch_deadline!(
                kernel, reply, close_tx, k,
                kaijutsu_types::timeout::gate::CLIENT_CALL,
                k.execute_kj(context_id, &argv)
            );
        }
        // Same deadline as `ExecuteKj`: a quiet run still reaches the gate,
        // it just authors no blocks along the way.
        RpcCommand::ExecuteKjQuiet { context_id, argv, reply } => {
            dispatch_deadline!(
                kernel, reply, close_tx, k,
                kaijutsu_types::timeout::gate::CLIENT_CALL,
                k.execute_kj_quiet(context_id, &argv)
            );
        }
        RpcCommand::ListAsks { filter, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.list_asks(&filter));
        }
        RpcCommand::GetAsk { request_id, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.get_ask(&request_id));
        }
        RpcCommand::DecideAsk { request_id, verdict, remember, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.decide_ask(&request_id, verdict, remember));
        }
        RpcCommand::EscalateAsk { request_id, to, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.escalate_ask(&request_id, to));
        }
        RpcCommand::ConsoleAssistStatus { console, reply } => {
            dispatch!(kernel, reply, close_tx, k, crate::console_assist::split(k.console_assist_status(console)));
        }
        RpcCommand::ConsoleAssistSubmit { console, text, reply } => {
            dispatch!(kernel, reply, close_tx, k, crate::console_assist::split(k.console_assist_submit(console, &text)));
        }
        RpcCommand::ConsoleAssistDecide { ask_id, allow, reply } => {
            dispatch!(kernel, reply, close_tx, k, crate::console_assist::split(k.console_assist_decide(&ask_id, allow)));
        }
        RpcCommand::ConsoleAssistStop { console, reply } => {
            dispatch!(kernel, reply, close_tx, k, crate::console_assist::split(k.console_assist_stop(console)));
        }
        RpcCommand::ReplAttach { context_id, client_label, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.repl_attach(context_id, &client_label));
        }
        RpcCommand::ReplExec { repl_id, code, reply } => {
            dispatch_deadline!(
                kernel,
                reply,
                close_tx,
                k,
                std::time::Duration::from_secs(600),
                k.repl_exec(repl_id, &code)
            );
        }
        RpcCommand::ReplInterrupt { repl_id, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.repl_interrupt(repl_id));
        }
        RpcCommand::ReplReset { repl_id, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.repl_reset(repl_id));
        }
        RpcCommand::GetKjCommandCatalog { context_id, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.get_kj_command_catalog(context_id));
        }
        // ── Shell Variables ──
        RpcCommand::GetShellVar { name, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.get_shell_var(&name));
        }
        RpcCommand::SetShellVar { name, value, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.set_shell_var(&name, &value));
        }
        RpcCommand::ListShellVars { reply } => {
            dispatch!(kernel, reply, close_tx, k, k.list_shell_vars());
        }

        // ── Per-client durable view state ──
        RpcCommand::SetLastContext { client_id, context_id, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.set_last_context(&client_id, context_id));
        }
        RpcCommand::GetClientView { client_id, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.get_client_view(&client_id));
        }

        // ── Input Document ──
        RpcCommand::EditInput {
            context_id,
            pos,
            insert,
            delete,
            reply,
        } => {
            dispatch!(
                kernel, reply, close_tx, k,
                k.edit_input(context_id, pos, &insert, delete)
            );
        }
        RpcCommand::GetInputState { context_id, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.get_input_state(context_id));
        }
        RpcCommand::SubmitInput {
            context_id,
            is_shell,
            edge,
            reply,
        } => {
            dispatch!(
                kernel, reply, close_tx, k,
                k.submit_input_with_edge(context_id, is_shell, edge)
            );
        }
        RpcCommand::ClearInput { context_id, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.clear_input(context_id));
        }
        RpcCommand::CommitCapture { context_id, mime, payload, reply } => {
            dispatch!(
                kernel, reply, close_tx, k,
                k.commit_capture(context_id, &mime, &payload)
            );
        }
        RpcCommand::ReportClockEstimate { context_id, beat, tempo_bps, epoch_ns, source, reply } => {
            dispatch!(
                kernel, reply, close_tx, k,
                k.report_clock_estimate(context_id, beat, tempo_bps, epoch_ns, &source)
            );
        }
        RpcCommand::ReportMidiPresence {
            device, present, backend, ports, epoch_ns, sink_host, reply
        } => {
            dispatch!(
                kernel, reply, close_tx, k,
                k.report_midi_presence(&device, present, &backend, &ports, epoch_ns, &sink_host)
            );
        }
        RpcCommand::ReportAudioInventory { node, revision, observed_epoch_ns, report, reply } => {
            dispatch!(
                kernel, reply, close_tx, k,
                k.report_audio_inventory(&node, revision, observed_epoch_ns, &report)
            );
        }
        RpcCommand::VfsReadAll { path, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.vfs_read_all(&path));
        }

        // ── Editor (vi) ──
        RpcCommand::EditorKeys { session_id, keys, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.editor_keys_reply(session_id, &keys));
        }
        RpcCommand::EditorInsert { session_id, text, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.editor_insert(session_id, &text));
        }
        RpcCommand::RegistersPut { writes, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.registers_put(&writes));
        }
        RpcCommand::RegistersGet { reply } => {
            dispatch!(kernel, reply, close_tx, k, k.registers_get());
        }

        // ── Tool Execution ──
        RpcCommand::GetToolSchemas { reply } => {
            dispatch!(kernel, reply, close_tx, k, k.get_tool_schemas());
        }
        // ── MCP Resources ──
        RpcCommand::ListMcpResources { server, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.list_mcp_resources(&server));
        }

        // ── LLM ──
        RpcCommand::Prompt {
            content, context_id, input_source, reply,
        } => {
            dispatch!(
                kernel, reply, close_tx, k,
                k.prompt_with_source(&content, context_id, input_source.as_deref())
            );
        }
        RpcCommand::GetConfig { path, reply } => {
            dispatch!(kernel, reply, close_tx, k, k.get_config(&path));
        }

        // ── Timeline ──
        RpcCommand::GetContextHistory {
            context_id, limit, reply,
        } => {
            dispatch!(
                kernel, reply, close_tx, k,
                k.get_context_history(context_id, limit)
            );
        }

        // ── Kernel Info ──
        RpcCommand::GetInfo { reply } => {
            dispatch!(kernel, reply, close_tx, k, k.get_info());
        }

        // ── Interrupt ──
        RpcCommand::InterruptContext {
            context_id, immediate, reply,
        } => {
            dispatch!(
                kernel, reply, close_tx, k,
                k.interrupt_context(context_id, immediate)
            );
        }
        RpcCommand::ListPresets { reply } => {
            dispatch!(kernel, reply, close_tx, k, k.list_presets());
        }

        // ── World-level (use client, not kernel) ──
        RpcCommand::Whoami { reply } => {
            let result = run_rpc_call(client.whoami(), &close_tx).await;
            let _ = reply.send(result);
        }
        RpcCommand::ListKernels { reply } => {
            let result = run_rpc_call(client.list_kernels(), &close_tx).await;
            let _ = reply.send(result);
        }
        // ── JoinContext handled inline by RpcActor::dispatch ──
        RpcCommand::JoinContext { reply, .. } => {
            let _ = reply.send(Err(CallError::Rpc(
                "join_context leaked into kernel dispatch (bug)".into(),
            )));
        }

        // ── SubscribeContext handled inline by RpcActor::dispatch ──
        // It has to be: the actor owns the feed registry that survives
        // reconnects, and this dispatcher only sees one live connection.
        RpcCommand::SubscribeContext { reply, .. } => {
            let _ = reply.send(Err(CallError::Rpc(
                "subscribe_context leaked into kernel dispatch (bug)".into(),
            )));
        }

        // ── UnsubscribeContext handled inline by RpcActor::dispatch (mutates
        //    context_feeds, which this dispatcher never sees) ──
        RpcCommand::UnsubscribeContext { reply, .. } => {
            let _ = reply.send(Err(CallError::Rpc(
                "unsubscribe_context leaked into kernel dispatch (bug)".into(),
            )));
        }

        // ── ResubscribeBlocks handled inline by RpcActor::dispatch ──
        RpcCommand::ResubscribeBlocks { reply } => {
            let _ = reply.send(Err(CallError::Rpc(
                "resubscribe_blocks leaked into kernel dispatch (bug)".into(),
            )));
        }

        // ── WatchContexts handled inline by RpcActor::dispatch (mutates
        //    extra_watched_contexts, which this dispatcher never sees) ──
        RpcCommand::WatchContexts { reply, .. } => {
            let _ = reply.send(Err(CallError::Rpc(
                "watch_contexts leaked into kernel dispatch (bug)".into(),
            )));
        }

        // ── SubscribeVfsActivity handled inline by RpcActor::dispatch (needs event_tx) ──
        RpcCommand::SubscribeVfsActivity { reply, .. } => {
            let _ = reply.send(Err(CallError::Rpc(
                "subscribe_vfs_activity leaked into kernel dispatch (bug)".into(),
            )));
        }

        // ── Peers ──
        RpcCommand::AttachPeer {
            config, audio_tx, reply,
        } => {
            // If the attach errors we still want to surface disconnect to the actor.
            let result = match tokio::time::timeout(
                RPC_CALL_TIMEOUT,
                kernel.attach_registration(&config, audio_tx),
            )
            .await
            {
                Ok(Ok(r)) => Ok(r),
                Ok(Err(e)) => Err(classify_rpc_error(e, &close_tx)),
                Err(_) => Err(CallError::Timeout(RPC_CALL_TIMEOUT)),
            };
            let _ = reply.send(result);
        }
        RpcCommand::ListPeers { reply } => {
            dispatch!(kernel, reply, close_tx, k, k.list_peers());
        }
        RpcCommand::Suspend { .. }
        | RpcCommand::Resume { .. }
        | RpcCommand::ReconnectNow { .. } => {
            unreachable!("lifecycle commands are handled inline in RpcActor::run")
        }
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Helpers
// ────────────────────────────────────────────────────────────────────────────

/// Full jitter applied under the exponential-capped envelope. A bounced
/// kernel is a many-clients event (every app window, every MCP session,
/// every peer dials back at once) — without jitter every one of them lands
/// on the same 1s/2s/4s/.../30s clock ticks and the reconnect wave itself
/// becomes a small thundering herd against the kernel that just came back up.
/// `JITTER_FLOOR` keeps a retry from ever collapsing to ~0s (which would
/// defeat backoff entirely): the realized delay is always at least this
/// fraction of the exponential-capped value, uniformly up to the full value.
const JITTER_FLOOR: f64 = 0.5;

fn backoff_for_attempt(attempt: u32) -> Duration {
    backoff_for_attempt_jittered(attempt, || rand::random_range(0.0..1.0))
}

/// Same exponential-capped schedule as `backoff_for_attempt`, but the jitter
/// unit (expected in `[0.0, 1.0)`) comes from `jitter_source` instead of the
/// OS RNG. Lets tests assert exact bounds (e.g. `0.0` / `1.0` sources) rather
/// than asserting on random output — the RNG itself isn't what we're
/// verifying, the *shape* of the jitter envelope is.
fn backoff_for_attempt_jittered(attempt: u32, jitter_source: impl FnOnce() -> f64) -> Duration {
    let base = (BACKOFF_BASE.as_secs_f64() * 2.0_f64.powi(attempt.saturating_sub(1) as i32))
        .min(BACKOFF_MAX.as_secs_f64());
    let unit = jitter_source().clamp(0.0, 1.0);
    let factor = JITTER_FLOOR + unit * (1.0 - JITTER_FLOOR);
    Duration::from_secs_f64(base * factor)
}

fn system_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ────────────────────────────────────────────────────────────────────────────
// Public spawn function
// ────────────────────────────────────────────────────────────────────────────

/// Run the actor's task and publish `Terminal` if it panics.
///
/// A panicked actor is not respawned. `ActorHandle` holds its own status
/// senders, so the channels stay open after the task dies; without this the
/// last published level (often `Connected`) would stand forever.
async fn supervise_actor<F>(
    run: F,
    status_tx: broadcast::Sender<ConnectionStatus>,
    status_watch_tx: watch::Sender<ConnectionStatus>,
) where
    F: std::future::Future<Output = ()> + 'static,
{
    let Err(join_error) = tokio::task::spawn_local(run).await else {
        return;
    };
    let detail = match join_error.try_into_panic() {
        Ok(payload) => match payload.downcast_ref::<&str>() {
            Some(msg) => (*msg).to_string(),
            None => match payload.downcast_ref::<String>() {
                Some(msg) => msg.clone(),
                None => "non-string panic payload".to_string(),
            },
        },
        Err(join_error) => join_error.to_string(),
    };
    let reason = format!("RPC actor panicked and is not respawned: {detail}");
    log::error!("{reason}");
    let status = ConnectionStatus::Terminal { reason };
    let _ = status_watch_tx.send(status.clone());
    let _ = status_tx.send(status);
}

/// Spawn an RPC actor in the current `LocalSet` context.
///
/// `instance` is a per-actor stable UUID — the server uses
/// `(principal, instance)` to dedupe subscriptions across reconnects, so
/// callers should NOT pass a fresh UUID on every spawn unless they want
/// the server to treat them as a brand-new participant.
///
/// `context_id` is the optional context to (re)join on every Connected
/// transition. If `None`, the actor connects but doesn't bind to a context;
/// later calls to `ActorHandle::join_context` set this and persist for
/// future reconnects.
///
/// `scope_blocks_to_context` makes block-event subscriptions track the joined
/// context instead of being kernel-wide. Single-context clients (e.g. the MCP
/// server) should pass `true` — kernel-wide delivery firehoses their
/// single-threaded RPC executor with foreign-context events. Multi-context
/// clients (the app, which routes every context's events into a per-context
/// cache) must pass `false`.
fn build_actor(
    config: SshConfig,
    context_id: Option<ContextId>,
    instance: String,
    scope_blocks_to_context: bool,
) -> (ActorHandle, impl std::future::Future<Output = ()>) {
    let (tx, rx) = mpsc::channel::<ChannelCmd>(CHANNEL_CAPACITY);
    let (event_tx, _) = broadcast::channel(EVENT_BROADCAST_CAPACITY);
    let (status_tx, _) = broadcast::channel(STATUS_BROADCAST_CAPACITY);
    // Seed the level mirror with Idle — the state the actor starts in, before
    // `run()` issues its first `broadcast_state`.
    let (status_watch_tx, status_watch_rx) = watch::channel(ConnectionStatus::Idle);
    let connection_epoch = Arc::new(AtomicU64::new(0));

    // One slot, shared by the actor (which hands it to every block-events
    // forwarder it builds, reconnects included) and the handle (where a
    // MIDI-capable client installs its worker).
    let midi_exchange = crate::midi_exchange::MidiExchangeSlot::new();

    // Created once, outside the reconnect loop, same as `event_tx`/
    // `status_tx` above: `connect_handshake` rebuilds the kernel-side
    // subscription on every (re)connect, but every receiver this sender
    // ever hands out (via `ActorHandle::ledger`) survives
    // a reconnect untouched.
    let (ledger_tx, _) = watch::channel(crate::ledger::LedgerState::default());

    // One model, shared by the actor's pinger (which feeds it) and the handle
    // (which reads it). Outside the reconnect loop for the same reason as
    // `event_tx`: a reconnect to the same kernel must not lose the offset.
    let clock = crate::KernelClockHandle::new();

    let status_watch_tx_supervisor = status_watch_tx.clone();
    let actor = RpcActor::new(
        config,
        context_id,
        instance,
        scope_blocks_to_context,
        rx,
        event_tx.clone(),
        status_tx.clone(),
        status_watch_tx,
        connection_epoch.clone(),
        midi_exchange.clone(),
        ledger_tx.clone(),
        clock.clone(),
    );
    let fut = supervise_actor(actor.run(), status_tx.clone(), status_watch_tx_supervisor);
    let handle = ActorHandle {
        tx,
        event_tx,
        status_tx,
        status_watch_rx,
        connection_epoch,
        midi_exchange,
        ledger_tx,
        clock,
    };
    (handle, fut)
}

pub fn spawn_actor(
    config: SshConfig,
    context_id: Option<ContextId>,
    instance: String,
    scope_blocks_to_context: bool,
) -> ActorHandle {
    let (handle, fut) = build_actor(config, context_id, instance, scope_blocks_to_context);
    tokio::task::spawn_local(fut);
    handle
}

/// Spawn the RPC actor on its own dedicated OS thread with a single-threaded
/// Tokio runtime and `LocalSet`.
///
/// Use this when the caller runs UI rendering or other synchronous work on its
/// main thread (such as `kaijutsu-tui` or `kaijutsu-app`): the Cap'n Proto RPC
/// system, SSH I/O, and liveness pinger never stall behind client drawing. The
/// thread exits cleanly once all [`ActorHandle`] clones are dropped.
pub fn spawn_actor_thread(
    config: SshConfig,
    context_id: Option<ContextId>,
    instance: String,
    scope_blocks_to_context: bool,
) -> std::io::Result<ActorHandle> {
    let (handle_tx, handle_rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("kaijutsu-rpc-actor".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    log::error!("kaijutsu-rpc-actor: failed to build runtime: {e}");
                    return;
                }
            };
            let local = tokio::task::LocalSet::new();
            rt.block_on(async move {
                let (handle, fut) =
                    build_actor(config, context_id, instance, scope_blocks_to_context);
                if handle_tx.send(handle).is_err() {
                    return;
                }
                local.run_until(fut).await;
                // Drop LocalSet inside block_on so russh teardown still has a reactor.
                drop(local);
            });
        })?;
    handle_rx.recv().map_err(|_| {
        std::io::Error::other("kaijutsu-rpc-actor thread exited before initializing")
    })
}

// ────────────────────────────────────────────────────────────────────────────
// Tests
// ────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn turn_liveness_keyboard_interrupt_checks_the_kernel_before_closing_a_continuation() {
        for active in [false, true] {
            let (actor, mut commands) = ActorHandle::never_answers_for_test();
            let id = ContextId::new();
            let task = tokio::spawn(async move { actor.interrupt_if_active(id, true).await });
            let RpcCommand::TurnInFlight { context_id, reply } = commands.0.recv().await.unwrap().command else {
                panic!("an idle interrupt closes the continuation window");
            };
            assert_eq!(context_id, id);
            reply.send(Ok(active)).unwrap();
            if active {
                let RpcCommand::InterruptContext { context_id, immediate, reply } = commands.0.recv().await.unwrap().command else {
                    panic!("expected an interrupt");
                };
                assert_eq!(context_id, id);
                assert!(immediate);
                reply.send(Ok(true)).unwrap();
            }
            assert!(commands.0.recv().await.is_none());
            assert_eq!(task.await.unwrap().unwrap(), active);
        }
    }

    /// A panic in the actor's task reaches both status channels as
    /// `Terminal`, naming the panic.
    #[tokio::test]
    async fn supervised_actor_panic_publishes_terminal() {
        let (status_tx, mut status_rx) = broadcast::channel(STATUS_BROADCAST_CAPACITY);
        let (watch_tx, watch_rx) = watch::channel(ConnectionStatus::Idle);
        let local = tokio::task::LocalSet::new();
        local
            .run_until(supervise_actor(
                async { panic!("actor fell over") },
                status_tx,
                watch_tx,
            ))
            .await;

        let ConnectionStatus::Terminal { reason } = watch_rx.borrow().clone() else {
            panic!("level is {:?}, expected Terminal", watch_rx.borrow());
        };
        assert!(reason.contains("panicked"), "reason: {reason}");
        assert!(reason.contains("actor fell over"), "reason: {reason}");
        assert!(matches!(
            status_rx.try_recv(),
            Ok(ConnectionStatus::Terminal { .. })
        ));
    }

    /// An actor task that returns normally publishes nothing of its own.
    #[tokio::test]
    async fn supervised_actor_clean_exit_publishes_nothing() {
        let (status_tx, mut status_rx) = broadcast::channel(STATUS_BROADCAST_CAPACITY);
        let (watch_tx, watch_rx) = watch::channel(ConnectionStatus::Idle);
        let local = tokio::task::LocalSet::new();
        local
            .run_until(supervise_actor(async {}, status_tx, watch_tx))
            .await;
        assert!(matches!(*watch_rx.borrow(), ConnectionStatus::Idle));
        assert!(status_rx.try_recv().is_err());
    }

    /// A kernel-wide client's filter stays empty regardless of a joined
    /// context or extra watches — an unscoped client's delivery is already
    /// unconstrained, so nothing can narrow it.
    #[test]
    fn watched_filter_kernel_wide_client_stays_empty() {
        let joined = ContextId::new();
        let mut extra = BTreeSet::new();
        extra.insert(ContextId::new());
        assert_eq!(watched_filter_contexts(false, Some(joined), &extra), Vec::new());
    }

    /// A scoped client with a joined context and no extras watches exactly
    /// the joined context.
    #[test]
    fn watched_filter_scoped_client_with_no_extras_watches_joined_only() {
        let joined = ContextId::new();
        let extra = BTreeSet::new();
        assert_eq!(
            watched_filter_contexts(true, Some(joined), &extra),
            vec![joined]
        );
    }

    /// Adding an extra context watches both the joined context and the
    /// extra, deduplicated and in a stable (sorted) order.
    #[test]
    fn watched_filter_adding_an_extra_watches_joined_plus_extra() {
        let joined = ContextId::new();
        let other = ContextId::new();
        let mut extra = BTreeSet::new();
        extra.insert(other);

        let mut expected = vec![joined, other];
        expected.sort();
        assert_eq!(watched_filter_contexts(true, Some(joined), &extra), expected);
    }

    /// Removing an extra takes it back out of the watched set — modeled here
    /// as the caller's `BTreeSet` no longer containing it (the actor-level
    /// `remove` semantics live in `RpcCommand::WatchContexts`'s handler,
    /// which this pure helper doesn't own).
    #[test]
    fn watched_filter_removing_an_extra_drops_it() {
        let joined = ContextId::new();
        let removed = ContextId::new();
        let mut extra = BTreeSet::new();
        extra.insert(removed);
        assert!(watched_filter_contexts(true, Some(joined), &extra).contains(&removed));

        extra.remove(&removed);
        assert!(!watched_filter_contexts(true, Some(joined), &extra).contains(&removed));
    }

    /// Adding the joined context as an extra does not duplicate it in the
    /// watched set.
    #[test]
    fn watched_filter_extra_matching_joined_does_not_duplicate() {
        let joined = ContextId::new();
        let mut extra = BTreeSet::new();
        extra.insert(joined);
        assert_eq!(
            watched_filter_contexts(true, Some(joined), &extra),
            vec![joined]
        );
    }

    /// The joined context is watched by virtue of being joined, not by
    /// membership in `extra` — so it can never be dropped by removing it
    /// from `extra` (there is nothing to remove; `remove` only ever mutates
    /// the extra set, never `context_id`).
    #[test]
    fn watched_filter_joined_context_is_not_extra_and_cannot_be_removed_via_extra() {
        let joined = ContextId::new();
        let extra = BTreeSet::new(); // "removing" joined from extra is a no-op: it was never there
        assert_eq!(
            watched_filter_contexts(true, Some(joined), &extra),
            vec![joined]
        );
    }

    /// The exponential-capped *shape* of the schedule, isolated from jitter
    /// by pinning the jitter source at its top (`1.0` ⇒ `factor == 1.0`, no
    /// reduction) so this test still pins exact values.
    #[test]
    fn backoff_curve_caps_at_max() {
        assert_eq!(backoff_for_attempt_jittered(1, || 1.0).as_secs(), 1);
        assert_eq!(backoff_for_attempt_jittered(2, || 1.0).as_secs(), 2);
        assert_eq!(backoff_for_attempt_jittered(3, || 1.0).as_secs(), 4);
        assert_eq!(backoff_for_attempt_jittered(4, || 1.0).as_secs(), 8);
        assert_eq!(backoff_for_attempt_jittered(5, || 1.0).as_secs(), 16);
        // 32s capped to 30s
        assert_eq!(backoff_for_attempt_jittered(6, || 1.0).as_secs(), 30);
        assert_eq!(backoff_for_attempt_jittered(20, || 1.0).as_secs(), 30);
    }

    /// Jitter never collapses a retry toward zero: the floor keeps every
    /// realized delay at least `JITTER_FLOOR` of the exponential-capped
    /// value, even when the jitter source returns the minimum unit.
    #[test]
    fn jitter_floor_bounds_the_minimum_delay() {
        let base = backoff_for_attempt_jittered(4, || 1.0); // 8s, no reduction
        let floored = backoff_for_attempt_jittered(4, || 0.0); // minimum jitter unit
        assert_eq!(floored.as_secs_f64(), base.as_secs_f64() * JITTER_FLOOR);
    }

    /// Jitter never exceeds the exponential-capped envelope — the unit source
    /// is clamped even if a (misbehaving) source returns something outside
    /// `[0.0, 1.0)`.
    #[test]
    fn jitter_never_exceeds_the_unjittered_envelope() {
        let base = backoff_for_attempt_jittered(6, || 1.0); // at the 30s cap
        let over = backoff_for_attempt_jittered(6, || 5.0); // out-of-range source
        assert_eq!(over.as_secs_f64(), base.as_secs_f64());
    }

    /// Two different jitter units at the same attempt produce two different
    /// delays — this is the actual thundering-herd fix: without jitter every
    /// client reconnecting to the same bounced kernel lands on the identical
    /// 1s/2s/4s/.../30s tick.
    #[test]
    fn jitter_spreads_same_attempt_across_a_range() {
        let a = backoff_for_attempt_jittered(5, || 0.0);
        let b = backoff_for_attempt_jittered(5, || 1.0);
        assert!(a < b, "jitter should spread delays at a fixed attempt: {a:?} vs {b:?}");
    }

    /// The production entry point (`backoff_for_attempt`, OS-RNG-backed)
    /// always stays within the `[floor, envelope]` bounds regardless of what
    /// the RNG draws — run enough samples that a bug producing an
    /// out-of-bounds factor would show up virtually every run.
    #[test]
    fn backoff_for_attempt_stays_within_jitter_bounds() {
        let envelope = backoff_for_attempt_jittered(4, || 1.0).as_secs_f64();
        let floor = envelope * JITTER_FLOOR;
        for _ in 0..200 {
            let d = backoff_for_attempt(4).as_secs_f64();
            assert!(
                (floor..=envelope).contains(&d),
                "backoff {d} outside [{floor}, {envelope}]"
            );
        }
    }

    /// A verdict must survive the one place every dispatch path funnels
    /// through, and must not be mistaken for a lost connection. Both were
    /// live defects: a `Refusal` flattened here became a retryable-looking
    /// string, and each retry minted another durable ask.
    ///
    /// Falsified by moving either typed arm below the catch-all in
    /// `classify_rpc_error`, or by deleting it.
    #[test]
    fn a_verdict_keeps_its_type_and_never_reads_as_a_disconnect() {
        let (close_tx, mut close_rx) = mpsc::channel(4);

        let refusal = kaijutsu_types::Refusal {
            kind: kaijutsu_types::RefusalKind::Pending,
            reason: "the approval gate is waiting on a human".to_string(),
            subject: "shell_write".to_string(),
            ask: Some(kaijutsu_types::AskRef {
                request_id: "01a05d19-0000-7000-8000-000000000000".to_string(),
                status: kaijutsu_types::AskStatus::Pending,
            }),
            remedy: None,
        };
        match classify_rpc_error(crate::RpcError::Refused(refusal), &close_tx) {
            CallError::Refused(r) => {
                assert_eq!(r.ask_id(), Some("01a05d19-0000-7000-8000-000000000000"));
                assert_eq!(r.kind, kaijutsu_types::RefusalKind::Pending);
            }
            other => panic!("a refusal must stay a refusal, got {other:?}"),
        }

        match classify_rpc_error(
            crate::RpcError::Vfs {
                kind: kaijutsu_types::VfsErrorKind::NotFound,
                path: "/v/missing".to_string(),
            },
            &close_tx,
        ) {
            CallError::Vfs { kind, .. } => assert!(kind.is_absent()),
            other => panic!("a VFS verdict must stay typed, got {other:?}"),
        }

        assert!(
            close_rx.try_recv().is_err(),
            "a verdict is not a lost connection and must not tear one down",
        );
    }

    #[test]
    fn is_disconnect_classifier_matches_capnp_kinds() {
        assert!(is_disconnect_error("Disconnected: Peer disconnected"));
        assert!(is_disconnect_error("disconnected from peer"));
        assert!(!is_disconnect_error("Failed: invalid context ID"));
        assert!(!is_disconnect_error("Overloaded: too many requests"));
    }

    /// The deadline `dispatch_deadline!` hands the gate-reaching commands
    /// must clear the broker's cap for the gate-capable instance, or the
    /// client would give up before the broker even has a chance to cancel —
    /// racing the broker's `Timeout` instead of reporting the gate's own
    /// reason. Enforced here rather than left to the shared
    /// `gate_ladder_fires_caller_first` test in `kaijutsu-types`, because
    /// THIS crate is the one that could silently pass the wrong constant to
    /// `dispatch_deadline!` at the call site — a typo'd `RPC_CALL_TIMEOUT`
    /// or `gate::BROKER_CALL` would still compile.
    #[test]
    fn gated_command_deadline_clears_the_broker_call_cap() {
        let deadline = kaijutsu_types::timeout::gate::CLIENT_CALL;
        assert!(
            deadline > kaijutsu_types::timeout::gate::BROKER_CALL,
            "the client's per-call deadline for a gate-capable command must \
             outlast the broker's cap ({:?}), or the client gives up first \
             and destroys the broker's/gate's honest error \
             (client deadline {:?})",
            kaijutsu_types::timeout::gate::BROKER_CALL,
            deadline
        );
        // A genuinely wedged RPC must still report far sooner than the gate
        // deadline would ever be reached — this isn't a blanket raise of
        // every command's timeout, just the two that can reach the gate.
        assert!(
            RPC_CALL_TIMEOUT < deadline,
            "the gated deadline should be strictly longer than the default \
             request-tier RPC_CALL_TIMEOUT, or there was no defect to fix"
        );
    }

    #[test]
    fn close_cause_terminal_distinguishes() {
        assert!(CloseCause::Shutdown.is_terminal());
        assert!(!CloseCause::RpcError("disc".into()).is_terminal());
        assert!(!CloseCause::PingFailed("timeout".into()).is_terminal());
        assert!(!CloseCause::KernelIdChanged {
            expected: KernelId::new(),
            got: KernelId::new(),
        }
        .is_terminal());
    }

    #[test]
    fn call_error_displays_helpfully() {
        let e = CallError::NotReady(NotReadyReason::Connecting { attempt: 3 });
        let s = e.to_string();
        assert!(s.contains("connecting"), "got: {s}");
        assert!(s.contains("3"), "got: {s}");
    }

    /// A ping's clock sample must reach the model the handle reads, and
    /// nothing else: before any ping the handle stamps with the local clock,
    /// after one it stamps in the kernel's domain. The moltar↔zorak skew is
    /// the case that matters — 100.9 s is far larger than every staleness
    /// bound in `kaijutsu-audio::timebase`, so a node that fails to learn it
    /// silently degrades every fold.
    #[test]
    fn a_ping_sample_lands_in_the_clock_the_handle_reads() {
        let (handle, _cmds) = ActorHandle::never_answers_for_test();
        let local = crate::local_epoch_ns();
        assert_eq!(handle.kernel_clock().samples, 0, "unsampled at construction");
        assert!(
            handle.kernel_now_ns().abs_diff(local) < Duration::from_secs(1).as_nanos() as u64,
            "identity before any ping"
        );

        let skew_ns = 100_900_000_000u64;
        let sent = Instant::now();
        observe_clock_sample(
            &handle.clock_handle(),
            kaijutsu_audio::ClockSample {
                sent,
                sent_epoch_ns: local,
                kernel_epoch_ns: local + skew_ns + 1_000_000,
                received: sent + Duration::from_millis(2),
                received_epoch_ns: local + 2_000_000,
            },
        );

        let snapshot = handle.kernel_clock();
        assert_eq!(snapshot.samples, 1, "the sample landed");
        let offset = snapshot.offset_ns.expect("an offset was learned");
        assert!(
            offset.abs_diff(skew_ns as i64) <= 1_000_000,
            "learned the skew within half a round trip, got {offset}"
        );
        assert!(
            handle.kernel_now_ns() > local + skew_ns - Duration::from_secs(1).as_nanos() as u64,
            "the handle now stamps in the kernel's domain"
        );
    }

    /// A kernel too old to carry a wallclock leaves the model unsampled
    /// rather than teaching it an offset of minus fifty-six years.
    #[test]
    fn a_stampless_reply_teaches_the_clock_nothing() {
        let (handle, _cmds) = ActorHandle::never_answers_for_test();
        let local = crate::local_epoch_ns();
        let sent = Instant::now();
        let reply = crate::rpc::PingReply {
            kernel_id: KernelId::new(),
            server_time_ms: 0,
            server_time_ns: 0,
        };
        observe_clock_sample(
            &handle.clock_handle(),
            kaijutsu_audio::ClockSample {
                sent,
                sent_epoch_ns: local,
                kernel_epoch_ns: reply.server_epoch_ns(),
                received: sent + Duration::from_millis(2),
                received_epoch_ns: local + 2_000_000,
            },
        );
        assert_eq!(handle.kernel_clock().samples, 0, "no sample from a stampless reply");
        assert!(
            handle.kernel_now_ns().abs_diff(crate::local_epoch_ns())
                < Duration::from_secs(1).as_nanos() as u64,
            "the node keeps stamping with its own clock"
        );
    }

    /// An old kernel that carries only the millisecond field still gives a
    /// usable sample — the ns field falls back to it.
    #[test]
    fn ping_reply_falls_back_to_the_millisecond_field() {
        let ms_only = crate::rpc::PingReply {
            kernel_id: KernelId::new(),
            server_time_ms: 1_700_000_000_000,
            server_time_ns: 0,
        };
        assert_eq!(ms_only.server_epoch_ns(), 1_700_000_000_000_000_000);
        let both = crate::rpc::PingReply {
            kernel_id: KernelId::new(),
            server_time_ms: 1_700_000_000_000,
            server_time_ns: 1_700_000_000_123_456_789,
        };
        assert_eq!(both.server_epoch_ns(), 1_700_000_000_123_456_789, "ns wins when present");
    }

    /// Build a bare `RpcActor` for state-machine unit tests. No network I/O:
    /// `RpcActor::new` only wires in-memory channels, so the state transition
    /// methods (`start_closing`/`finish_closing`/...) are exercisable without
    /// a live connection.
    fn test_actor() -> RpcActor {
        let (_tx, rx) = mpsc::channel(8);
        let (event_tx, _) = broadcast::channel(8);
        let (status_tx, _) = broadcast::channel(8);
        let (status_watch_tx, _) = watch::channel(ConnectionStatus::Idle);
        let connection_epoch = Arc::new(AtomicU64::new(0));
        let (ledger_tx, _) = watch::channel(crate::ledger::LedgerState::default());
        RpcActor::new(
            SshConfig::default(),
            None,
            "test-actor".to_string(),
            false,
            rx,
            event_tx,
            status_tx,
            status_watch_tx,
            connection_epoch,
            crate::midi_exchange::MidiExchangeSlot::new(),
            ledger_tx,
            crate::KernelClockHandle::new(),
        )
    }

    #[test]
    fn connected_transition_advances_connection_epoch() {
        let actor = test_actor();
        assert_eq!(actor.connection_epoch.load(Ordering::Acquire), 0);
        assert_eq!(actor.advance_connection_epoch(), 1);
        assert_eq!(actor.advance_connection_epoch(), 2);
    }

    /// A released context feed must actually leave `context_feeds`, or
    /// `resubscribe_context_feeds` walks it into the next reconnect and
    /// re-issues a subscribe whose receiver nobody holds. The removal must
    /// also be surgical: unsubscribing one context must not
    /// touch another's live feed.
    #[test]
    fn unsubscribing_a_context_removes_its_feed_before_the_next_reconnect_replay() {
        let mut actor = test_actor();
        let released = ContextId::new();
        let kept = ContextId::new();
        let (released_tx, _released_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);
        let (kept_tx, _kept_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);
        actor.context_feeds.insert(released, released_tx);
        actor.context_feeds.insert(kept, kept_tx);

        actor.unsubscribe_context_feed(released);

        assert!(
            !actor.context_feeds.contains_key(&released),
            "unsubscribe must remove the entry, or the next reconnect's \
             resubscribe_context_feeds would replay it and re-issue a dead \
             subscribe"
        );
        assert!(
            actor.context_feeds.contains_key(&kept),
            "unsubscribe must be surgical: another context's feed must survive"
        );

        // Trigger the reconnect replay itself. `test_actor()` has no live
        // connection, so `issue_context_feed` no-ops for any entry it would
        // still find — but the removed context is no longer even a
        // candidate: the loop only ever visits what's left in the map.
        actor.resubscribe_context_feeds();
        assert!(!actor.context_feeds.contains_key(&released));
    }

    /// A feed whose receiver was dropped (an evicted context, or a dropped
    /// `unsubscribe_context` command) must not be re-issued on a reconnect.
    #[test]
    fn resubscribe_prunes_feeds_whose_receiver_is_gone() {
        let mut actor = test_actor();
        let gone = ContextId::new();
        let held = ContextId::new();
        let (gone_tx, gone_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);
        let (held_tx, _held_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);
        actor.context_feeds.insert(gone, gone_tx);
        actor.context_feeds.insert(held, held_tx);
        drop(gone_rx);

        actor.resubscribe_context_feeds();

        assert!(
            !actor.context_feeds.contains_key(&gone),
            "a feed nobody reads must leave the reconnect table"
        );
        assert!(actor.context_feeds.contains_key(&held), "a live feed stays");
    }

    /// Subscribing or unsubscribing a context feed while the actor is
    /// `Connecting` or in `Cooldown` must record/remove the intent and reply
    /// `Ok(())` rather than failing with `NotReady` — `enter_connected` will
    /// replay the recorded feeds once the connection lands.
    #[test]
    fn subscribe_and_unsubscribe_context_succeed_while_connecting() {
        let mut actor = test_actor();
        actor.state = ActorState::Connecting {
            attempt: 1,
            started_at: Instant::now(),
        };
        let ctx = ContextId::new();
        let (feed_tx, _feed_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);
        let (sub_reply_tx, mut sub_reply_rx) = tokio::sync::oneshot::channel();
        actor.reject_not_ready(RpcCommand::SubscribeContext {
            context_id: ctx,
            sender: feed_tx,
            reply: sub_reply_tx,
        });

        assert!(
            matches!(sub_reply_rx.try_recv(), Ok(Ok(()))),
            "SubscribeContext while Connecting must succeed as recorded intent"
        );
        assert!(
            actor.context_feeds.contains_key(&ctx),
            "SubscribeContext while Connecting must be stored in context_feeds"
        );

        let (unsub_reply_tx, mut unsub_reply_rx) = tokio::sync::oneshot::channel();
        actor.reject_not_ready(RpcCommand::UnsubscribeContext {
            context_id: ctx,
            reply: unsub_reply_tx,
        });
        assert!(
            matches!(unsub_reply_rx.try_recv(), Ok(Ok(()))),
            "UnsubscribeContext while Connecting must succeed"
        );
        assert!(
            !actor.context_feeds.contains_key(&ctx),
            "UnsubscribeContext while Connecting must remove the recorded intent"
        );
    }

    #[tokio::test]
    async fn failed_context_resubscribe_emits_terminated_instead_of_freezing() {
        let ctx = ContextId::new();
        let (sender, mut consumer_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);
        let (_obs_tx, obs_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);

        pump_context_feed(
            ctx,
            sender,
            true,
            Ok(Err(crate::RpcError::ServerError("transient failure".into()))),
            obs_rx,
        )
        .await;

        assert!(
            matches!(
                consumer_rx.try_recv(),
                Ok(crate::context_feed::FeedEvent::Terminated {
                    reason: crate::subscriptions::SubscriptionEndReason::InternalFault,
                    delivered_version: 0,
                })
            ),
            "failed subscribe must emit Terminated (not Resubscribed, not silent exit)"
        );
    }

    #[tokio::test]
    async fn timed_out_context_resubscribe_emits_terminated_instead_of_freezing() {
        let ctx = ContextId::new();
        let (sender, mut consumer_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);
        let (_obs_tx, obs_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);

        let elapsed = tokio::time::timeout(
            Duration::from_nanos(0),
            std::future::pending::<Result<(), crate::RpcError>>(),
        )
        .await;
        pump_context_feed(ctx, sender, true, elapsed, obs_rx).await;

        assert!(
            matches!(
                consumer_rx.try_recv(),
                Ok(crate::context_feed::FeedEvent::Terminated {
                    reason: crate::subscriptions::SubscriptionEndReason::InternalFault,
                    delivered_version: 0,
                })
            ),
            "timed out subscribe must emit Terminated so the consumer recovers"
        );
    }

    #[tokio::test]
    async fn successful_context_resubscribe_announces_resubscribed_before_deltas() {
        let ctx = ContextId::new();
        let (sender, mut consumer_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);
        let (obs_tx, obs_rx) = mpsc::channel(CONTEXT_FEED_QUEUE);

        // Pre-queue a delivery before pumping to prove Resubscribed still lands first.
        obs_tx
            .send(crate::context_feed::FeedEvent::Changed(
                crate::context_feed::ContextDelivery {
                    context_id: ctx,
                    events: Vec::new(),
                    version: 42,
                },
            ))
            .await
            .unwrap();
        drop(obs_tx);

        pump_context_feed(ctx, sender, true, Ok(Ok(())), obs_rx).await;

        assert!(matches!(
            consumer_rx.try_recv(),
            Ok(crate::context_feed::FeedEvent::Resubscribed)
        ));
        assert!(matches!(
            consumer_rx.try_recv(),
            Ok(crate::context_feed::FeedEvent::Changed(d)) if d.version == 42
        ));
    }

    /// `finish_closing` must carry `Closing::attempt` through to `Cooldown::next_attempt`.
    #[test]
    fn finish_closing_carries_attempt_count_from_connecting_through_cooldown() {
        let mut actor = test_actor();
        // Simulate the 3rd handshake attempt in flight when the pipe dies.
        actor.state = ActorState::Connecting {
            attempt: 3,
            started_at: Instant::now(),
        };
        actor.start_closing(CloseCause::RpcError("disconnected".into()));
        assert!(
            matches!(actor.state, ActorState::Closing { attempt: 3, .. }),
            "start_closing should capture the in-flight attempt: {:?}",
            actor.state
        );

        actor.finish_closing();
        match actor.state {
            ActorState::Cooldown { next_attempt, .. } => {
                assert_eq!(
                    next_attempt, 4,
                    "backoff should climb to attempt 4, not reset to 1"
                );
            }
            other => panic!("expected Cooldown, got {other:?}"),
        }
    }

    /// Same carry-through, but leaving from `Cooldown` (a reconnect attempt
    /// itself failed before ever reaching `Connecting` — e.g. the dial threw
    /// immediately). `next_attempt` on the Cooldown we're leaving must carry
    /// forward, not reset.
    #[test]
    fn finish_closing_carries_attempt_count_from_cooldown_through_cooldown() {
        let mut actor = test_actor();
        actor.state = ActorState::Cooldown {
            next_attempt: 5,
            until: Instant::now(),
            last_error: "prior failure".into(),
        };
        actor.start_closing(CloseCause::PingFailed("timeout".into()));
        assert!(
            matches!(actor.state, ActorState::Closing { attempt: 5, .. }),
            "start_closing should carry the pending Cooldown attempt: {:?}",
            actor.state
        );

        actor.finish_closing();
        match actor.state {
            ActorState::Cooldown { next_attempt, .. } => {
                assert_eq!(next_attempt, 6);
            }
            other => panic!("expected Cooldown, got {other:?}"),
        }
    }

    /// Closing from a healthy `Connected` carries attempt 0 — the next
    /// reconnect is attempt 1, not a continuation of some prior backoff.
    #[test]
    fn finish_closing_starts_fresh_backoff_after_a_healthy_connection_drops() {
        let mut actor = test_actor();
        actor.state = ActorState::Connected {
            since: Instant::now(),
        };
        actor.start_closing(CloseCause::RpcError("disconnected".into()));
        assert!(matches!(actor.state, ActorState::Closing { attempt: 0, .. }));

        actor.finish_closing();
        match actor.state {
            ActorState::Cooldown { next_attempt, .. } => assert_eq!(next_attempt, 1),
            other => panic!("expected Cooldown, got {other:?}"),
        }
    }

    /// A terminal cause (`Shutdown`) skips backoff entirely and settles
    /// `Terminal`, regardless of the carried attempt count.
    #[test]
    fn finish_closing_terminal_cause_ignores_attempt_count() {
        let mut actor = test_actor();
        actor.state = ActorState::Connecting {
            attempt: 7,
            started_at: Instant::now(),
        };
        actor.start_closing(CloseCause::Shutdown);
        actor.finish_closing();
        assert!(matches!(actor.state, ActorState::Terminal { .. }));
    }

    /// Transient connect failures stay in `Cooldown`, without settling `Terminal`.
    #[test]
    fn reconnect_never_gives_up_while_the_kernel_stays_down() {
        let mut actor = test_actor();
        for i in 1..=200u32 {
            actor.state = ActorState::Connecting {
                attempt: i,
                started_at: Instant::now(),
            };
            actor.on_connect_outcome(ConnectOutcome::Transient("connection refused".into()));
            match &actor.state {
                ActorState::Cooldown { next_attempt, .. } => {
                    assert_eq!(
                        *next_attempt,
                        i + 1,
                        "attempt count should climb by exactly one per cycle"
                    );
                }
                other => panic!(
                    "reconnect gave up after {i} attempts against a still-down kernel: {other:?}"
                ),
            }
        }
    }

    /// Persistent reconnect state (`peer_registration`, `vfs_activity_interval_ms`, `context_id`)
    /// survives a close -> cooldown cycle so `connect_handshake` can replay it.
    #[test]
    fn reconnect_state_survives_a_full_close_cooldown_cycle() {
        let mut actor = test_actor();
        let (peer_tx, _peer_rx) = std::sync::mpsc::channel();
        actor.peer_registration = Some((
            PeerConfig {
                nick: "amy".into(),
                instance: "inst-1".into(),
            },
            Some(peer_tx),
        ));
        actor.vfs_activity_interval_ms = Some(500);
        actor.context_id = Some(ContextId::new());
        actor.state = ActorState::Connected {
            since: Instant::now(),
        };

        actor.start_closing(CloseCause::RpcError("disconnected".into()));
        actor.finish_closing();

        assert!(
            matches!(actor.state, ActorState::Cooldown { .. }),
            "expected Cooldown, got {:?}",
            actor.state
        );
        assert!(
            actor.peer_registration.is_some(),
            "peer registration must survive close→cooldown so connect_handshake re-attaches"
        );
        assert_eq!(actor.peer_registration.as_ref().unwrap().0.nick, "amy");
        assert_eq!(
            actor.vfs_activity_interval_ms,
            Some(500),
            "VFS activity subscription request must survive close→cooldown"
        );
        assert!(
            actor.context_id.is_some(),
            "context_id must survive close→cooldown so connect_handshake re-joins it"
        );
    }

    #[test]
    fn attach_peer_during_connecting_keeps_intent_and_replays_once() {
        let mut actor = test_actor();
        actor.state = ActorState::Connecting {
            attempt: 2,
            started_at: Instant::now(),
        };
        // The current handshake already took its snapshot, so this declaration
        // must be replayed on the Connected edge instead of waiting for yet
        // another reconnect.
        assert!(actor.peer_registration_for_handshake().is_none());

        let (peer_tx, peer_rx) = std::sync::mpsc::channel();
        let (reply_tx, reply_rx) = oneshot::channel();
        actor.reject_not_ready(RpcCommand::AttachPeer {
            config: PeerConfig {
                nick: "acp/toad".into(),
                instance: "toad-1".into(),
            },
            audio_tx: Some(peer_tx),
            reply: reply_tx,
        });

        assert!(matches!(
            reply_rx.blocking_recv(),
            Ok(Err(CallError::NotReady(NotReadyReason::Connecting { attempt: 2 })))
        ));
        let (config, replay_tx) = actor
            .take_pending_peer_registration()
            .expect("connect-time declaration should replay on Connected");
        assert_eq!(config.nick, "acp/toad");
        assert!(
            actor.take_pending_peer_registration().is_none(),
            "one declaration must not produce duplicate registrations"
        );

        let (invocation_reply, _invocation_result) = oneshot::channel();
        replay_tx
            .expect("an audio node registration keeps its request channel")
            .send(AudioNodeInvocation {
                action: "ping".into(),
                params: vec![],
                reply: invocation_reply,
            })
            .expect("replay must retain the original invocation receiver");
        assert_eq!(peer_rx.recv().unwrap().action, "ping");
    }

    #[test]
    fn attach_peer_during_cooldown_is_owned_by_next_handshake() {
        let mut actor = test_actor();
        actor.state = ActorState::Cooldown {
            next_attempt: 4,
            until: Instant::now(),
            last_error: "kernel restarting".into(),
        };
        let (peer_tx, _peer_rx) = std::sync::mpsc::channel();
        let (reply_tx, reply_rx) = oneshot::channel();
        actor.reject_not_ready(RpcCommand::AttachPeer {
            config: PeerConfig {
                nick: "mcp".into(),
                instance: "mcp-1".into(),
            },
            audio_tx: Some(peer_tx),
            reply: reply_tx,
        });

        assert!(matches!(
            reply_rx.blocking_recv(),
            Ok(Err(CallError::NotReady(NotReadyReason::Cooldown {
                ref last_error,
                ..
            }))) if last_error == "kernel restarting"
        ));
        let (config, _) = actor
            .peer_registration_for_handshake()
            .expect("next handshake should own cooldown declaration");
        assert_eq!(config.nick, "mcp");
        assert!(actor.take_pending_peer_registration().is_none());
    }

    /// Only the kernel's own answer ends a daemon. A connection that dies
    /// during the attach can report the same `Failed` kind.
    #[test]
    fn only_the_kernels_answer_is_an_attach_refusal() {
        use crate::RpcError;
        let remote = |kind| capnp::Error::new(kind, "remote exception: attachAudioNode: no".into());
        for refusal in [
            RpcError::Capnp(remote(capnp::ErrorKind::Failed)),
            RpcError::Capnp(remote(capnp::ErrorKind::Unimplemented)),
            RpcError::Other("this kernel is too old".into()),
        ] {
            assert!(is_attach_refusal(&refusal), "{refusal}");
        }
        for loss in [
            RpcError::Capnp(remote(capnp::ErrorKind::Disconnected)),
            RpcError::Capnp(remote(capnp::ErrorKind::Overloaded)),
            RpcError::Capnp(capnp::Error::disconnected("Peer disconnected.".into())),
            RpcError::Capnp(capnp::Error::failed("connection reset by peer".into())),
            RpcError::NotConnected,
            RpcError::CapabilityLost,
        ] {
            assert!(!is_attach_refusal(&loss), "{loss}");
        }
    }

    /// Only an audio node holds back `Connected`, and only until a handshake
    /// or the attach that follows it takes the declaration.
    #[test]
    fn an_ordinary_peer_declaration_does_not_hold_back_connected() {
        let mut actor = test_actor();
        let config = PeerConfig { nick: "audio/example".into(), instance: "one".into() };
        actor.peer_registration = Some((config.clone(), None));
        actor.peer_attach_pending = true;
        assert!(!actor.audio_attach_is_pending());

        actor.peer_registration = Some((config, Some(std::sync::mpsc::channel().0)));
        assert!(actor.audio_attach_is_pending());
        assert!(actor.peer_registration_for_handshake().is_some());
        assert!(!actor.audio_attach_is_pending(), "one declaration attaches once");
    }

    #[test]
    fn terminal_rejection_does_not_remember_peer_intent() {
        let mut actor = test_actor();
        actor.state = ActorState::Terminal {
            reason: "authentication rejected".into(),
        };
        let (peer_tx, _peer_rx) = std::sync::mpsc::channel();
        let (reply_tx, reply_rx) = oneshot::channel();
        actor.reject_terminal(RpcCommand::AttachPeer {
            config: PeerConfig {
                nick: "acp/toad".into(),
                instance: "toad-1".into(),
            },
            audio_tx: Some(peer_tx),
            reply: reply_tx,
        });

        assert!(matches!(
            reply_rx.blocking_recv(),
            Ok(Err(CallError::PermanentlyFailed(_)))
        ));
        assert!(actor.peer_registration.is_none());
        assert!(!actor.peer_attach_pending);
    }

    /// A `bindKernel` wire-version mismatch settles in `Terminal` rather than retrying.
    #[test]
    fn wire_version_mismatch_reaches_terminal_not_a_retry_loop() {
        let msg = "bind_kernel: client wire version 1, kernel wire version 2 — rebuild the \
                    client (target/debug/kaijutsu-acp is a build artifact and can outlive a \
                    wire change)"
            .to_string();

        // 1. Must classify as non-disconnect, or connect_handshake would
        //    treat it as Transient and retry forever.
        assert!(
            !is_disconnect_error(&msg),
            "a wire-version mismatch must not be misclassified as a disconnect: {msg}"
        );

        // 2. Feeding it through the real outcome handler must land in
        //    Terminal, not Cooldown.
        let mut actor = test_actor();
        actor.state = ActorState::Connecting {
            attempt: 1,
            started_at: Instant::now(),
        };
        actor.on_connect_outcome(ConnectOutcome::Permanent(msg.clone()));
        match &actor.state {
            ActorState::Terminal { reason } => assert_eq!(reason, &msg),
            other => panic!(
                "wire-version mismatch must reach Terminal (no retry), got {other:?}"
            ),
        }

        // 3. A caller's command against that Terminal actor gets
        //    PermanentlyFailed, naming both versions — not NotReady/Cooldown,
        //    which a caller might reasonably wait out.
        let (peer_tx, _peer_rx) = std::sync::mpsc::channel();
        let (reply_tx, reply_rx) = oneshot::channel();
        actor.reject_terminal(RpcCommand::AttachPeer {
            config: PeerConfig {
                nick: "acp/toad".into(),
                instance: "toad-1".into(),
            },
            audio_tx: Some(peer_tx),
            reply: reply_tx,
        });
        match reply_rx.blocking_recv() {
            Ok(Err(CallError::PermanentlyFailed(reason))) => {
                assert!(reason.contains('1'), "should name the client version: {reason}");
                assert!(reason.contains('2'), "should name the kernel version: {reason}");
            }
            other => panic!("expected PermanentlyFailed naming both versions, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn suspend_parks_actor_and_rejects_rpc_with_suspended_reason() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let mut actor = test_actor();
                actor.state = ActorState::Cooldown {
                    next_attempt: 3,
                    until: Instant::now() + Duration::from_secs(30),
                    last_error: "network down".into(),
                };

                let (reply_tx, reply_rx) = oneshot::channel();
                assert!(actor
                    .handle_lifecycle_command(RpcCommand::Suspend { reply: reply_tx })
                    .is_none());
                reply_rx.await.unwrap().expect("suspend succeeds");
                assert!(matches!(actor.state, ActorState::Suspended));

                let (info_tx, info_rx) = oneshot::channel();
                actor.reject_not_ready(RpcCommand::GetInfo { reply: info_tx });
                assert!(matches!(
                    info_rx.await.unwrap(),
                    Err(CallError::NotReady(NotReadyReason::Suspended))
                ));

                // Resume leaves Suspended and dials from attempt 1.
                let (resume_tx, resume_rx) = oneshot::channel();
                assert!(actor
                    .handle_lifecycle_command(RpcCommand::Resume { reply: resume_tx })
                    .is_none());
                resume_rx.await.unwrap().expect("resume succeeds");
                assert!(matches!(actor.state, ActorState::Connecting { attempt: 1, .. }));
                actor.abort_background_tasks();
            })
            .await;
    }

    #[tokio::test]
    async fn reconnect_now_resets_cooldown_and_dials_attempt_one() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let mut actor = test_actor();
                actor.state = ActorState::Cooldown {
                    next_attempt: 5,
                    until: Instant::now() + Duration::from_secs(30),
                    last_error: "wifi switched".into(),
                };

                let (tx, rx) = oneshot::channel();
                assert!(actor
                    .handle_lifecycle_command(RpcCommand::ReconnectNow { reply: tx })
                    .is_none());
                rx.await.unwrap().expect("reconnect_now succeeds");
                assert!(matches!(actor.state, ActorState::Connecting { attempt: 1, .. }));
                actor.abort_background_tasks();
            })
            .await;
    }
}
