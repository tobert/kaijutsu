//! The Kernel: core primitive of kaijutsu.
//!
//! A kernel owns:
//! - A VFS (MountTable)
//! - Durable context and block state
//! - Tools (execution engines)
//! - LLM providers (for model access)

use async_trait::async_trait;
use kaijutsu_types::{ContextId, PrincipalId};
use std::path::Path;
use std::sync::Arc;
use std::sync::OnceLock;
use tokio::sync::RwLock;

use kaijutsu_cas::FileStore;

use crate::audio_nodes::AudioNodeRegistry;
use crate::surface_registry::SurfaceRegistry;
use crate::xr_registry::XrRegistry;
use crate::peers::{PeerConfig, PeerError, PeerInfo, PeerRegistry, peer_key};
use crate::drift::{SharedDriftRouter, shared_drift_router};
use crate::execution::ExecResult;
use crate::mcp::CallContext;
use crate::flows::{
    SharedBlockFlowBus, SharedEditorFlowBus, SharedLedgerFlowBus, SharedTurnFlowBus,
    SharedWeatherFlowBus, shared_block_flow_bus, shared_editor_flow_bus, shared_ledger_flow_bus,
    shared_turn_flow_bus, shared_weather_flow_bus,
};
use crate::llm::{LlmRegistry, Provider};
use crate::mcp::Broker;
use crate::vfs::{DirEntry, FileAttr, MountTable, SetAttr, StatFs, VfsOps, VfsResult};

mod editor_recovery;
mod editor_registers;
pub use editor_recovery::{
    RecoverableFile, RecoverableList, age_label, render_recoverable_lists,
};
use editor_recovery::join_notes;

/// Outcome of [`Kernel::interrupt_context`]: whether a running turn was
/// stopped and whether an open continuation epoch was closed to automatic
/// resume. The two are independent — a caller with neither true made no
/// change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterruptOutcome {
    pub turn_interrupted: bool,
    pub continuation_closed: bool,
}

/// How much a kernel expects of the people at its prompts. Set once when the
/// kernel is built (`kaijutsu-server --headless`) and fixed for its
/// lifetime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum KernelMode {
    /// A person reads each reply and answers it. A turn they prompted ends
    /// on a text-only reply.
    #[default]
    Interactive,
    /// The kernel runs with little input from people, as under a harness:
    /// every turn in a context offered `done` runs until it calls `done`,
    /// prompted turns included.
    Headless,
}

/// Asks whether an agent character has a live enrolled key for a person.
pub type AgentEnrollmentCheck = Arc<dyn Fn(kaijutsu_types::PrincipalId, kaijutsu_types::PrincipalId) -> bool + Send + Sync>;

/// Live keyring queries registered by the server at boot so exact-admission
/// replay and `enrolled_bootstrap` can distinguish `Ok(false)` from database
/// errors and verify exact SSH key fingerprints.
pub trait KeyAdmissionCheck: Send + Sync {
    /// Whether `fingerprint` is currently a `KeyRole::User` key bound to `principal`.
    fn is_user_key(&self, principal: kaijutsu_types::PrincipalId, fingerprint: &str) -> Result<bool, String>;
    /// Whether `fingerprint` is currently bound to `principal`.
    fn is_bound_key(&self, principal: kaijutsu_types::PrincipalId, fingerprint: &str) -> Result<bool, String>;
    /// Whether `fingerprint` is currently bound to `agent` and enrolled to `owner`.
    fn is_enrolled_key(
        &self,
        agent: kaijutsu_types::PrincipalId,
        owner: kaijutsu_types::PrincipalId,
        fingerprint: &str,
    ) -> Result<bool, String>;
    /// Whether any key bound to `agent` is currently enrolled to `owner`.
    fn is_agent_enrolled(
        &self,
        agent: kaijutsu_types::PrincipalId,
        owner: kaijutsu_types::PrincipalId,
    ) -> Result<bool, String>;
}

/// Version tag stored with every `kj context status` cursor. Bumping it
/// invalidates old opaque cursor IDs cleanly.
pub(crate) const CONTEXT_STATUS_CURSOR_VERSION: u32 = 1;

/// Cap on stored status baselines and opaque cursors. Entries fall off in
/// insertion order; a cursor that fell off fails cleanly and is never reused.
const CONTEXT_STATUS_CAPACITY: usize = 512;

/// What a `kj context status` baseline or cursor is bound to: the caller's
/// context, the effective ledger subject, and the normalized target scope.
#[derive(Clone, Debug)]
pub(crate) struct ContextStatusBinding {
    pub caller_context_id: Option<ContextId>,
    pub subject: String,
    pub scope: String,
    pub scope_ids: Vec<ContextId>,
}

#[derive(Clone, Debug)]
struct StoredStatusCursor {
    version: u32,
    binding: ContextStatusBinding,
    snapshot: String,
}

#[derive(Default)]
struct ContextStatusInner {
    cursors: std::collections::HashMap<String, StoredStatusCursor>,
    cursor_order: std::collections::VecDeque<String>,
    baselines: std::collections::HashMap<String, String>,
    baseline_order: std::collections::VecDeque<String>,
}

impl ContextStatusInner {
    fn insert_cursor(&mut self, token: String, stored: StoredStatusCursor) {
        if self.cursors.insert(token.clone(), stored).is_none() {
            self.cursor_order.push_back(token);
        }
        while self.cursors.len() > CONTEXT_STATUS_CAPACITY {
            let Some(old) = self.cursor_order.pop_front() else { break };
            if self.cursors.remove(&old).is_some() {
                self.remove_baselines_for_cursor(&old);
            }
        }
    }

    fn remove_baselines_for_cursor(&mut self, token: &str) {
        let stale: Vec<String> = self
            .baselines
            .iter()
            .filter(|(_, cursor)| cursor.as_str() == token)
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            self.remove_baseline(&key);
        }
    }

    fn remove_baseline(&mut self, key: &str) {
        if self.baselines.remove(key).is_some() {
            let baselines = &self.baselines;
            self.baseline_order.retain(|k| baselines.contains_key(k));
        }
    }

    fn set_baseline(&mut self, key: String, token: String) {
        if self.baselines.insert(key.clone(), token).is_none() {
            self.baseline_order.push_back(key);
        }
        while self.baselines.len() > CONTEXT_STATUS_CAPACITY {
            let Some(old) = self.baseline_order.pop_front() else { break };
            self.baselines.remove(&old);
        }
    }
}

/// In-memory baselines and opaque cursors for `kj context status --delta`,
/// plus a watch signal bumped when context membership or status changes.
/// Baselines are intentionally ephemeral: after a restart the first
/// `--delta` reports `[baseline]`.
pub(crate) struct ContextStatusState {
    inner: parking_lot::Mutex<ContextStatusInner>,
    membership: tokio::sync::watch::Sender<u64>,
    #[cfg(test)]
    rescans: std::sync::atomic::AtomicU64,
}

impl Default for ContextStatusState {
    fn default() -> Self {
        let (membership, _) = tokio::sync::watch::channel(0u64);
        Self {
            inner: parking_lot::Mutex::new(ContextStatusInner::default()),
            membership,
            #[cfg(test)]
            rescans: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

/// The Kernel: fundamental primitive of kaijutsu.
///
/// Everything is a kernel. A kernel:
/// - Owns `/` in its VFS
/// - Can mount worktrees, repos, other kernels
/// - Holds contexts and their block logs
pub struct Kernel {
    execution: Arc<crate::execution::Registry>,
    /// Stable kernel identity — set at construction from KernelDb, immutable thereafter.
    id: kaijutsu_types::KernelId,
    /// VFS mount table.
    vfs: Arc<MountTable>,
    /// Human-readable kernel name.
    name: RwLock<String>,
    /// LLM provider registry.
    llm: RwLock<LlmRegistry>,
    /// Peer registry. Sync lock: never await while held (connection Drop detaches through it).
    peers: parking_lot::RwLock<PeerRegistry>,
    /// Sidecar driver registry for client-placed contexts (`driver/<ctx>`).
    sidecars: Arc<crate::runtime::sidecar::SidecarRegistry>,
    /// Audio daemons `kj audio` reaches. Sync lock: never await while held.
    audio_nodes: parking_lot::RwLock<AudioNodeRegistry>,
    /// Attached `kaijutsu-xr` headsets `kj xr` reaches. Sync lock: never await while held.
    xr_registry: parking_lot::RwLock<XrRegistry>,
    /// Attached `kaijutsu-surface` devices `kj surface` reaches. Sync lock: never await while held.
    surface_registry: parking_lot::RwLock<SurfaceRegistry>,
    /// FlowBus for block events.
    block_flows: SharedBlockFlowBus,
    /// FlowBus for autonomous turn requests; drained by the server.
    turn_flows: SharedTurnFlowBus,
    /// DriftRouter for cross-context communication.
    drift: SharedDriftRouter,
    /// Content-addressed store for binary blobs.
    cas: Arc<FileStore>,
    /// Session-scoped in-memory registry of live `/r` reverse-SFTP client shares.
    share_registry: Arc<crate::vfs::ShareRegistry>,
    /// Ephemeral sink-fed MIDI presence backing `/run/midi`.
    midi_presence: Arc<crate::midi_presence::MidiPresenceStore>,
    /// Ephemeral sink-fed audio inventory backing `/run/audio`.
    audio_inventory: Arc<crate::audio_inventory::AudioInventoryStore>,
    /// Ephemeral connection-bound MIDI SysEx exchange channels.
    midi_exchange: Arc<crate::midi_exchange::MidiExchangeRegistry>,
    /// MCP tool broker.
    broker: Arc<Broker>,
    /// Ephemeral client-declared per-context MCP servers.
    context_mcp: crate::mcp::ContextMcpServers,
    /// Kernel-wide timeout policy (per-instance overrides live on `InstancePolicy`).
    timeouts: kaijutsu_types::TimeoutPolicy,
    /// Interactive or headless; fixed at construction.
    mode: KernelMode,
    /// Kernel's block store, built alongside `file_cache` at construction.
    blocks: crate::block_store::SharedBlockStore,
    /// Shared file-document cache shared by MCP file tools and kaish `MountBackend`.
    file_cache: Arc<crate::file_tools::FileDocumentCache>,
    /// Shared `KernelDb` handle backing `blocks` and `file_cache`.
    db: Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>,
    /// Per-context hyoushigi timelines for armed contexts (musician, audio).
    timelines: dashmap::DashMap<kaijutsu_types::ContextId, crate::hyoushigi::SharedTimeline>,
    /// Per-track hyoushigi timelines; survives context detach and drops only on track teardown.
    track_timelines: dashmap::DashMap<kaijutsu_types::TrackId, crate::hyoushigi::SharedTimeline>,
    /// Bounded ingress to the server's beat scheduler (`None` in embedded/test setups).
    beat_ingress: OnceLock<crate::hyoushigi::BeatIngress>,
    /// Explicit shutdown token for `BeatScheduler::run` so shutdown joins
    /// `"beat-materializer"` even while `Kernel` still holds `beat_ingress`.
    beat_shutdown: tokio_util::sync::CancellationToken,
    /// RAII guard that removes `new_ephemeral()`'s temp dir on drop.
    temp_cleanup: Option<std::sync::Arc<TempDirGuard>>,
    /// Synced council server state.
    council_sync: crate::council::sync::CouncilSync,
    /// Shared model endpoint limits, in-flight slots, and cooldowns.
    endpoints: crate::llm::endpoint::Endpoints,
    /// Signed-in model credentials (`chatgpt` backends).
    credentials: Arc<crate::llm::chatgpt::credentials::Credentials>,
    /// Signed-in MCP server grants (`oauth` servers in mcp.toml).
    mcp_oauth: Arc<crate::mcp::McpOAuthRegistry>,
    /// Open in-app editor sessions. Sync mutex because `!Send` `EditorCore` cannot cross an await.
    editor_sessions: parking_lot::Mutex<crate::editor::SendSessions>,
    /// Board-backed editor sessions that commit to the board on `:w` instead of `file_cache`.
    board_editors: parking_lot::Mutex<
        std::collections::HashMap<crate::editor::EditorSessionId, crate::editor::BoardEditorBinding>,
    >,
    /// FlowBus for editor session state changes.
    editor_flows: SharedEditorFlowBus,
    /// Kernel-wide FlowBus for approval-ledger change notifications.
    ledger_flows: SharedLedgerFlowBus,
    /// Kernel-wide FlowBus for off-clock operational weather updates (`Timing` lane).
    weather_flows: SharedWeatherFlowBus,
    /// Latest off-clock operational weather snapshot backing `/run/pulse/weather.json`.
    weather_store: Arc<crate::weather::WeatherStore>,
    /// Lock-free atomic histogram of `KernelDb` mutex acquisition wait times.
    db_lock_wait: Arc<crate::weather::LockWaitHistogram>,
    /// What a connection's session says about its key right now: whether it
    /// is a verified `user` key. Registered by the server for each live
    /// connection and asked at decision time, so a demotion takes effect on
    /// the next answer. A session nobody registered holds no user key.
    session_user_keys: parking_lot::Mutex<std::collections::HashMap<kaijutsu_types::SessionId, Arc<dyn Fn() -> bool + Send + Sync>>>,
    /// Exact SSH key fingerprint behind each live RPC session.
    session_key_fingerprints: parking_lot::Mutex<std::collections::HashMap<kaijutsu_types::SessionId, String>>,
    /// Sessions that run for another: a REPL's own session, and the
    /// connection whose statement it last ran.
    session_callers: parking_lot::Mutex<std::collections::HashMap<kaijutsu_types::SessionId, kaijutsu_types::SessionId>>,
    /// Whether some key bound to an agent character is enrolled to work for a
    /// person right now: `(agent, owner)`. Registered once by the server and
    /// asked at each use, so a revocation, rebind or role change shows on the
    /// next one. Unregistered, nobody is enrolled.
    agent_enrollment: parking_lot::RwLock<Option<AgentEnrollmentCheck>>,
    /// Checked keyring queries for exact-admission replay and fail-closed
    /// enrollment reads.
    key_admission: parking_lot::RwLock<Option<Arc<dyn KeyAdmissionCheck>>>,
    /// Configurable label prefixes hidden from default `context list` /
    /// `session list` output (`--all` reveals to `OwnerUserKey` only).
    private_label_prefixes: parking_lot::RwLock<Vec<String>>,
    /// Configurable label prefixes automatically marked `isolated`.
    isolated_label_prefixes: parking_lot::RwLock<Vec<String>>,
    /// Sessions the host's own offline `kj` runs as: same-uid administration of
    /// the kernel's files, which is not a verified `user` key. Only the offline
    /// command registers one; a connection never does.
    host_admin_sessions: parking_lot::Mutex<std::collections::HashSet<kaijutsu_types::SessionId>>,
    /// Durable shell receipts and context-owned kaish jobs.
    shell_operations: Arc<crate::shell_operations::ShellOperationRegistry>,
    /// Persistent kernel-hosted kaish REPL sessions (`Ctrl+Z`).
    repls: crate::repl::ReplManager,
    /// Durable rc results and live owners of post-execution write faults.
    rc_settlements: crate::rc::settlement::RcSettlements,
    turn_state: Arc<crate::runtime::turn_state::TurnState>,
    /// Model turns waiting on their own asks.
    held_asks: crate::runtime::held_asks::HeldAsks,
    /// Class-split worker pool for model turns, latency-critical bursts, and
    /// sheddable background work.
    runtime_pool: Result<crate::runtime::worker::RuntimePool, String>,
    /// Dedicated supervised approval-delivery task (holds zero pool permits).
    approval_delivery: OnceLock<Result<crate::runtime::approval_resume::ApprovalDeliveryHandle, String>>,
    /// Pool-wide cancellation token; every runtime task holds a child.
    runtime_worker_shutdown: tokio_util::sync::CancellationToken,
    /// Bound Claude Code peer inbox installed by the server at startup.
    cc_inbox: OnceLock<Arc<crate::cc_inbox::CcInboxHandle>>,
    /// Host file watcher behind `kj watch`.
    path_watcher: crate::path_watch::PathWatcher,
    /// Ephemeral per-context HUD telemetry.
    hud: crate::hud::KernelHudStore,
    /// Rate limiter, concurrency bound, and attempted-block memory for UI glosses.
    summarizer: crate::runtime::summarizer::SummarizerState,
    /// Ephemeral status baselines and membership wake signal for `kj context status`.
    context_status: ContextStatusState,
    /// Startup confinement decision and launch policy provider.
    confinement: kaijutsu_confinement::ConfinementHandle,
}

/// Removes its directory on drop.
struct TempDirGuard(std::path::PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl std::fmt::Debug for Kernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Kernel")
            .field("vfs", &self.vfs)
            .field("state", &"<locked>")
            .field("tools", &"<locked>")
            .field("llm", &"<locked>")
            .field("drift", &"<shared>")
            .finish()
    }
}

/// Per-subscription queue depth for the kernel's flow buses.
fn default_flow_capacity() -> usize {
    crate::flows::configured_queue_depth()
}

enum EditorBatchEnd {
    Closed(crate::editor::EditorState, Option<kaijutsu_editor::Yank>),
    /// Open session; `go` is a requested move and `rest` the remaining keys to run next.
    Open {
        message: Option<String>,
        go: Option<(kaijutsu_editor::ArgMove, bool)>,
        rest: Option<kaijutsu_editor::PendingKeys>,
        yank: Option<kaijutsu_editor::Yank>,
    },
}

/// State after a key batch, plus any text yanked (returned to the caller for clipboard, not broadcast).
#[derive(Debug, Clone)]
pub struct EditorKeysReply {
    pub state: crate::editor::EditorState,
    pub yank: Option<kaijutsu_editor::Yank>,
}

/// Vi status-line text for a failed editor flush.
fn flush_error_message(
    path: &str,
    err: &crate::file_tools::cache::FlushError,
    kernel_id: kaijutsu_types::KernelId,
) -> String {
    use crate::file_tools::cache::FlushError;
    match err {
        FlushError::DiskChanged { .. } => {
            format!("W12: {path} changed on disk since it was read (add ! to override)")
        }
        FlushError::UnacknowledgedSwap { .. } => format!(
            "{path}: a recovered unsaved buffer is waiting at {}/{}{path} \
             (docs/input.md, \"File buffers and swap recovery\") — `kj swap ack '{path}'` keeps it and allows \
             the write, or `kj swap discard '{path}'` drops it",
            kaijutsu_types::paths::SWAP_ROOT,
            kernel_id.to_hex(),
        ),
        FlushError::NotCached { .. } => format!(
            "{path}: the buffer was evicted from the file cache before this write \
             reached it — the edit was NOT saved; reopen the file and redo the change"
        ),
        FlushError::Backend(_) => format!("E212: Can't open file for writing: {path}: {err}"),
    }
}
impl Kernel {
    pub fn execution(&self) -> &crate::execution::Registry {
        &self.execution
    }

    pub fn execution_arc(&self) -> Arc<crate::execution::Registry> {
        Arc::clone(&self.execution)
    }

    /// Resolve the CAS base path from a data_dir.
    fn cas_for_data_dir(data_dir: &Path) -> Arc<FileStore> {
        Arc::new(FileStore::at_path(data_dir.join("cas")))
    }

    /// Create a new kernel with the given name. CAS lives at `{data_dir}/cas/`.
    pub async fn new(
        name: impl Into<String>,
        data_dir: &Path,
        blocks: crate::block_store::SharedBlockStore,
        db: Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>,
    ) -> Self {
        Self::with_flows(
            kaijutsu_types::KernelId::new(),
            name,
            shared_block_flow_bus(default_flow_capacity()),
            data_dir,
            blocks,
            db,
        ).await
    }

    /// Create an ephemeral kernel rooted at a unique temp dir (removed on drop).
    pub async fn new_ephemeral(name: impl Into<String>) -> Self {
        Self::new_ephemeral_with_threads(name, crate::runtime::worker::default_pool_threads()).await
    }

    /// [`Self::new_ephemeral`] with an explicit worker-pool thread count.
    pub async fn new_ephemeral_with_threads(name: impl Into<String>, runtime_threads: usize) -> Self {
        let dir = std::env::temp_dir()
            .join(format!("kj-eph-{}", kaijutsu_types::KernelId::new().to_hex()));
        std::fs::create_dir_all(&dir).expect("create ephemeral kernel data dir");
        let db = Arc::new(parking_lot::Mutex::new(
            crate::kernel_db::KernelDb::open(dir.join("kernel.db"))
                .expect("open ephemeral kernel db"),
        ));
        let principal = PrincipalId::system();
        let ws = db
            .lock()
            .get_or_create_default_workspace(principal)
            .expect("create ephemeral kernel default workspace");
        let blocks = crate::block_store::shared_block_store_with_db(db.clone(), ws, principal);
        let mut kernel = Self::with_flows_and_threads(
            kaijutsu_types::KernelId::new(),
            name,
            shared_block_flow_bus(default_flow_capacity()),
            &dir,
            blocks,
            db,
            runtime_threads,
        ).await;
        kernel.temp_cleanup = Some(std::sync::Arc::new(TempDirGuard(dir)));
        kernel
    }

    /// Create a new kernel sharing a pre-built `FlowBus` with `blocks`.
    pub async fn with_flows(
        id: kaijutsu_types::KernelId,
        name: impl Into<String>,
        block_flows: SharedBlockFlowBus,
        data_dir: &Path,
        blocks: crate::block_store::SharedBlockStore,
        db: Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>,
    ) -> Self {
        Self::with_flows_and_threads(id, name, block_flows, data_dir, blocks, db,
            crate::runtime::worker::default_pool_threads()).await
    }

    /// [`Self::with_flows`] with an explicit worker-pool thread count.
    ///
    /// Panics when `buffers.db` cannot be opened; a server uses
    /// [`Self::try_with_flows`] so that failure is a start-up error.
    pub async fn with_flows_and_threads(
        id: kaijutsu_types::KernelId,
        name: impl Into<String>,
        block_flows: SharedBlockFlowBus,
        data_dir: &Path,
        blocks: crate::block_store::SharedBlockStore,
        db: Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>,
        runtime_threads: usize,
    ) -> Self {
        let buffers = crate::file_tools::FileDocumentCache::open_buffers(&db).expect("cannot open buffers.db");
        Self::with_flows_threads_and_buffers(id, name, block_flows, data_dir, blocks, db, runtime_threads, buffers).await
    }

    /// [`Self::with_flows`], returning the failure to open `buffers.db`
    /// (unopenable, corrupt, or written by a newer build) instead of
    /// panicking.
    pub async fn try_with_flows(
        id: kaijutsu_types::KernelId,
        name: impl Into<String>,
        block_flows: SharedBlockFlowBus,
        data_dir: &Path,
        blocks: crate::block_store::SharedBlockStore,
        db: Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>,
    ) -> Result<Self, String> {
        let buffers = crate::file_tools::FileDocumentCache::open_buffers(&db)?;
        Ok(Self::with_flows_threads_and_buffers(
            id, name, block_flows, data_dir, blocks, db,
            crate::runtime::worker::default_pool_threads(), buffers,
        ).await)
    }

    async fn with_flows_threads_and_buffers(
        id: kaijutsu_types::KernelId,
        name: impl Into<String>,
        block_flows: SharedBlockFlowBus,
        data_dir: &Path,
        blocks: crate::block_store::SharedBlockStore,
        db: Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>,
        runtime_threads: usize,
        buffers: crate::buffers_db::BuffersDb,
    ) -> Self {
        let name = name.into();
        let vfs = Arc::new(MountTable::new());
        // Verbs that write host paths without the VFS refuse the data dir.
        vfs.set_kernel_state([data_dir.to_path_buf()]);
        let file_cache = Arc::new(crate::file_tools::FileDocumentCache::with_buffers(
            blocks.clone(),
            vfs.clone(),
            db.clone(),
            buffers,
        ));
        let rc_settlements = crate::rc::settlement::RcSettlements::new(
            db.clone(),
            blocks.clone(),
        );
        let runtime_worker_shutdown = tokio_util::sync::CancellationToken::new();
        let runtime_pool = crate::runtime::worker::RuntimePool::start(
            runtime_threads, runtime_worker_shutdown.clone());

        let kernel = Self {
            execution: Arc::new(crate::execution::Registry::default()),
            id,
            vfs,
            name: RwLock::new(name),
            llm: RwLock::new(LlmRegistry::new()),
            peers: parking_lot::RwLock::new(PeerRegistry::new()),
            sidecars: Arc::new(crate::runtime::sidecar::SidecarRegistry::new()),
            audio_nodes: parking_lot::RwLock::new(AudioNodeRegistry::new()),
            xr_registry: parking_lot::RwLock::new(XrRegistry::new()),
            surface_registry: parking_lot::RwLock::new(SurfaceRegistry::new()),
            block_flows,
            turn_flows: shared_turn_flow_bus(default_flow_capacity()),
            drift: shared_drift_router(),
            cas: Self::cas_for_data_dir(data_dir),
            share_registry: Arc::new(crate::vfs::ShareRegistry::new()),
            midi_presence: Arc::new(crate::midi_presence::MidiPresenceStore::new()),
            audio_inventory: Arc::new(crate::audio_inventory::AudioInventoryStore::new()),
            midi_exchange: Arc::new(crate::midi_exchange::MidiExchangeRegistry::new()),
            broker: Arc::new({
                let b = Broker::new();
                b.engage_unbound_deny();
                b
            }),
            context_mcp: crate::mcp::ContextMcpServers::new(),
            timeouts: kaijutsu_types::TimeoutPolicy::default(),
            mode: KernelMode::default(),
            blocks,
            file_cache,
            db: db.clone(),
            timelines: dashmap::DashMap::new(),
            track_timelines: dashmap::DashMap::new(),
            beat_ingress: OnceLock::new(),
            beat_shutdown: tokio_util::sync::CancellationToken::new(),
            temp_cleanup: None,
            council_sync: crate::council::sync::CouncilSync::default(),
            endpoints: crate::llm::endpoint::Endpoints::default(),
            credentials: Arc::new(crate::llm::chatgpt::credentials::Credentials::at(data_dir.join("credentials"))),
            mcp_oauth: Arc::new(crate::mcp::McpOAuthRegistry::at(data_dir.join("credentials").join("mcp"))),
            editor_sessions: parking_lot::Mutex::new(crate::editor::SendSessions({
                let mut sessions = crate::editor::EditorSessions::new();
                sessions.set_register_loader(Self::register_loader(db.clone()));
                sessions
            })),
            board_editors: parking_lot::Mutex::new(std::collections::HashMap::new()),
            editor_flows: shared_editor_flow_bus(default_flow_capacity()),
            ledger_flows: shared_ledger_flow_bus(default_flow_capacity()),
            weather_flows: shared_weather_flow_bus(default_flow_capacity()),
            weather_store: Arc::new(crate::weather::WeatherStore::default()),
            db_lock_wait: Arc::new(crate::weather::LockWaitHistogram::new()),
            session_user_keys: parking_lot::Mutex::new(std::collections::HashMap::new()),
            session_key_fingerprints: parking_lot::Mutex::new(std::collections::HashMap::new()),
            session_callers: Default::default(),
            agent_enrollment: parking_lot::RwLock::new(None),
            key_admission: parking_lot::RwLock::new(None),
            private_label_prefixes: parking_lot::RwLock::new(vec!["private-".to_string()]),
            isolated_label_prefixes: parking_lot::RwLock::new(vec!["isolated-".to_string()]),
            host_admin_sessions: parking_lot::Mutex::new(std::collections::HashSet::new()),
            shell_operations: {
                let operations = crate::shell_operations::ShellOperationRegistry::new(db.clone())
                    .expect("initialize shell operation registry");
                operations.recover_result_reviews().expect("recover interrupted result reviews");
                Arc::new(operations)
            },
            repls: crate::repl::ReplManager::new(),
            rc_settlements,
            turn_state: Arc::new(crate::runtime::turn_state::TurnState::default()),
            held_asks: Default::default(),
            runtime_pool,
            approval_delivery: OnceLock::new(),
            runtime_worker_shutdown,
            cc_inbox: OnceLock::new(),
            path_watcher: Default::default(),
            hud: Default::default(),
            summarizer: Default::default(),
            context_status: Default::default(),
            confinement: kaijutsu_confinement::ConfinementHandle::noop_for_tests(),
        };
        crate::runtime::command::recover_settlements(&kernel).expect("recover shell command projections");
        kernel.rc_settlements.recover().expect("recover rc lifecycle settlements");
        crate::runtime::approval_resume::recover_unpublished_pairs(&kernel).expect("retire unpublished approval invocations");
        crate::runtime::command::recover_unfinished(&kernel).expect("settle interrupted shell operations");
        crate::runtime::completion_notice::recover(&kernel).expect("recover execution completion notifications");
        // A watcher that cannot start leaves watches recording nothing; it does
        // not stop the kernel.
        if let Err(e) = kernel.path_watcher.sync(&kernel.db) {
            tracing::error!(error = %e, "kj watch: the host file watcher did not start; watches record no changes");
        }
        kernel
    }

    /// Conversation ownership and interrupts shared by all model entry paths.
    pub fn turns(&self) -> &crate::runtime::turn_state::TurnState { &self.turn_state }

    /// Ephemeral per-context HUD telemetry.
    pub fn hud(&self) -> &crate::hud::KernelHudStore { &self.hud }

    /// Background UI gloss limiter and attempted-block memory.
    pub(crate) fn summarizer(&self) -> &crate::runtime::summarizer::SummarizerState { &self.summarizer }

    /// Return `(snapshot_json, cursor_id)` for the caller's stored baseline.
    pub(crate) fn context_status_baseline(&self, key: &str) -> Option<(String, String)> {
        let inner = self.context_status.inner.lock();
        let token = inner.baselines.get(key)?.clone();
        let stored = inner.cursors.get(&token)?;
        Some((stored.snapshot.clone(), token))
    }

    fn issue_context_status_cursor_locked(
        inner: &mut ContextStatusInner,
        binding: ContextStatusBinding,
        snapshot: String,
    ) -> String {
        let token = format!("status-{}", ContextId::new().to_hex());
        inner.insert_cursor(
            token.clone(),
            StoredStatusCursor { version: CONTEXT_STATUS_CURSOR_VERSION, binding, snapshot },
        );
        token
    }

    /// Replace the baseline under `key` with `snapshot`, returning a fresh
    /// opaque cursor ID bound to `binding`.
    pub(crate) fn store_context_status_baseline(
        &self,
        key: String,
        binding: ContextStatusBinding,
        snapshot: String,
    ) -> String {
        let mut inner = self.context_status.inner.lock();
        let token = Self::issue_context_status_cursor_locked(&mut inner, binding, snapshot);
        inner.set_baseline(key, token.clone());
        token
    }

    /// Insert a baseline only when none exists for `key`; `None` means a
    /// concurrent call already stored one.
    pub(crate) fn insert_context_status_baseline_if_absent(
        &self,
        key: String,
        binding: ContextStatusBinding,
        snapshot: String,
    ) -> Option<String> {
        let mut inner = self.context_status.inner.lock();
        if inner.baselines.contains_key(&key) {
            return None;
        }
        let token = Self::issue_context_status_cursor_locked(&mut inner, binding, snapshot);
        inner.set_baseline(key, token.clone());
        Some(token)
    }

    /// Advance a stateful baseline only if it still points at
    /// `expected_cursor`; `None` means a concurrent call already advanced it.
    pub(crate) fn advance_context_status_baseline(
        &self,
        key: &str,
        expected_cursor: &str,
        binding: ContextStatusBinding,
        snapshot: String,
    ) -> Option<String> {
        let mut inner = self.context_status.inner.lock();
        if inner.baselines.get(key).map(String::as_str) != Some(expected_cursor) {
            return None;
        }
        let token = Self::issue_context_status_cursor_locked(&mut inner, binding, snapshot);
        inner.set_baseline(key.to_string(), token.clone());
        Some(token)
    }

    /// Issue a standalone opaque cursor ID for a snapshot without touching
    /// any stateful baseline (used by explicit `--since` callers).
    pub(crate) fn issue_context_status_cursor(
        &self,
        binding: ContextStatusBinding,
        snapshot: String,
    ) -> String {
        let mut inner = self.context_status.inner.lock();
        Self::issue_context_status_cursor_locked(&mut inner, binding, snapshot)
    }

    /// Validate an opaque cursor against the current caller binding and return
    /// `(snapshot_json, cursor_id)`. Unknown, expired, version-mismatched,
    /// foreign-caller, or wrong-scope cursors fail with a description.
    pub(crate) fn validate_context_status_cursor(
        &self,
        token: &str,
        binding: &ContextStatusBinding,
    ) -> Result<(String, String), String> {
        self.validate_scoped_snapshot_cursor(token, binding, "kj context status --delta")
    }

    pub(crate) fn validate_scoped_snapshot_cursor(
        &self,
        token: &str,
        binding: &ContextStatusBinding,
        baseline_command: &str,
    ) -> Result<(String, String), String> {
        let inner = self.context_status.inner.lock();
        let Some(stored) = inner.cursors.get(token) else {
            return Err(format!("is unknown or expired; run `{baseline_command}` for a fresh baseline"));
        };
        if stored.version != CONTEXT_STATUS_CURSOR_VERSION {
            return Err(format!(
                "was issued with version {} but this kernel expects version {CONTEXT_STATUS_CURSOR_VERSION}; run `{baseline_command}` for a fresh baseline",
                stored.version
            ));
        }
        if stored.binding.caller_context_id != binding.caller_context_id {
            return Err("belongs to a different caller context".into());
        }
        if stored.binding.subject != binding.subject {
            return Err("belongs to a different caller".into());
        }
        if stored.binding.scope != binding.scope {
            return Err("was issued for a different target scope".into());
        }
        Ok((stored.snapshot.clone(), token.to_string()))
    }

    /// Drop stored baselines/cursors whose caller context or scope includes
    /// `context`; called when a context is archived.
    pub(crate) fn prune_context_status_for_context(&self, context: ContextId) {
        let mut inner = self.context_status.inner.lock();
        let removed: Vec<String> = inner
            .cursors
            .iter()
            .filter(|(_, stored)| {
                stored.binding.caller_context_id == Some(context)
                    || stored.binding.scope_ids.contains(&context)
            })
            .map(|(token, _)| token.clone())
            .collect();
        for token in removed {
            inner.cursors.remove(&token);
        }
        let valid: std::collections::HashSet<String> = inner.cursors.keys().cloned().collect();
        inner.baselines.retain(|_, token| valid.contains(token));
        let ContextStatusInner { cursors, cursor_order, baselines, baseline_order } = &mut *inner;
        cursor_order.retain(|token| cursors.contains_key(token));
        baseline_order.retain(|key| baselines.contains_key(key));
    }

    pub(crate) fn notify_context_membership_changed(&self) {
        self.context_status
            .membership
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }

    pub(crate) fn subscribe_context_membership(&self) -> tokio::sync::watch::Receiver<u64> {
        self.context_status.membership.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn context_status_storage_sizes(&self) -> (usize, usize, usize, usize) {
        let inner = self.context_status.inner.lock();
        (
            inner.cursors.len(),
            inner.cursor_order.len(),
            inner.baselines.len(),
            inner.baseline_order.len(),
        )
    }

    #[cfg(test)]
    pub(crate) fn note_context_status_rescan(&self) {
        self.context_status
            .rescans
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn context_status_rescan_count(&self) -> u64 {
        self.context_status
            .rescans
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Model turns waiting on their own asks.
    pub(crate) fn held_asks(&self) -> &crate::runtime::held_asks::HeldAsks { &self.held_asks }

    /// Fail a model's gated call at once with `reason` instead of holding its
    /// turn, for a kernel where nobody can answer an ask.
    pub fn refuse_holds(&self, reason: &'static str) { self.held_asks.refuse(reason) }

    pub(crate) fn rc_settlements(&self) -> &crate::rc::settlement::RcSettlements {
        &self.rc_settlements
    }

    pub(crate) fn runtime_worker_shutdown_token(&self) -> &tokio_util::sync::CancellationToken {
        &self.runtime_worker_shutdown
    }

    /// Admit a `Burst` task to the worker pool. Work submitted from a pool
    /// thread runs as a fresh top-level task on that same thread. Shutdown
    /// cancels its token and joins the task; each owner must finish its
    /// settlement before returning.
    pub(crate) fn spawn_runtime_task<F, W>(&self, work: W) -> Result<(), String>
    where F: std::future::Future<Output = ()> + 'static, W: FnOnce(tokio_util::sync::CancellationToken) -> F + Send + 'static {
        self.runtime_pool.as_ref().map_err(Clone::clone)?.submit(work)
    }

    /// Admit a long-lived `Turn` task to the worker pool.
    pub(crate) fn spawn_turn_task<F, W>(&self, work: W) -> Result<(), String>
    where F: std::future::Future<Output = ()> + 'static, W: FnOnce(tokio_util::sync::CancellationToken) -> F + Send + 'static {
        self.reserve_turn_slot()?.spawn(work)
    }

    /// Reserve a default (`Burst`) slot in the worker pool before writing
    /// durable state ahead of spawning work. Fails immediately when full.
    pub fn reserve_runtime_slot(&self) -> Result<crate::runtime::RuntimeSlot, String> {
        self.reserve_burst_slot()
    }

    /// Reserve a `Turn` slot for long-lived model inference.
    pub fn reserve_turn_slot(&self) -> Result<crate::runtime::RuntimeSlot, String> {
        self.runtime_pool.as_ref().map_err(Clone::clone)?.reserve_turn()
    }

    /// Reserve a `Burst` slot for latency-critical short work (`tick`,
    /// `rotate`, `done`, hooks, nested RC trampolines, foreground `kj`).
    pub fn reserve_burst_slot(&self) -> Result<crate::runtime::RuntimeSlot, String> {
        self.runtime_pool.as_ref().map_err(Clone::clone)?.reserve_burst()
    }

    /// Reserve a top-level counted `Burst` slot even when called from inside a
    /// pool thread, for detached burst work (such as `fire_done`) that no parent
    /// task awaits.
    pub(crate) fn reserve_burst_admitted_slot(&self) -> Result<crate::runtime::RuntimeSlot, String> {
        self.runtime_pool.as_ref().map_err(Clone::clone)?.reserve_admitted(crate::runtime::PoolClass::Burst)
    }

    /// Reserve a `Background` slot for sheddable work (`reviewer_wake`,
    /// glossing, indexing/GC passes).
    pub fn reserve_background_slot(&self) -> Result<crate::runtime::RuntimeSlot, String> {
        self.runtime_pool.as_ref().map_err(Clone::clone)?.reserve_background()
    }

    /// Reserve a top-level counted `Background` slot even when called from
    /// inside a pool thread, for detached background tasks that no parent turn
    /// awaits.
    pub(crate) fn reserve_background_admitted_slot(&self) -> Result<crate::runtime::RuntimeSlot, String> {
        self.runtime_pool.as_ref().map_err(Clone::clone)?.reserve_admitted(crate::runtime::PoolClass::Background)
    }

    /// Zero-lock snapshot of per-class pool queue depths, active counts,
    /// total dispatches, and capacity refusals (for `SystemWeather`).
    pub fn runtime_queue_depths(&self) -> crate::runtime::PoolQueueDepths {
        self.runtime_pool
            .as_ref()
            .map(crate::runtime::worker::RuntimePool::queue_depths)
            .unwrap_or_default()
    }

    /// Occupy all worker pool threads and class reservations for tests so
    /// subsequent admissions fail immediately. Drop or send on the returned
    /// senders to release.
    #[cfg(any(test, feature = "test-util"))]
    pub async fn fill_runtime_pool_for_test(&self) -> Vec<std::sync::mpsc::Sender<()>> {
        let mut releases = Vec::new();
        let threads = self.runtime_threads();
        let burst_reserved = usize::from(threads >= 2);
        // Park the reserved Burst thread(s) with Burst tasks and the general
        // threads with Turn tasks (matching `dispatch_class` confinement).
        let burst_parks = if threads == 0 { 0 } else { burst_reserved.max(1) };
        for _ in 0..burst_parks {
            let (entered, ready) = tokio::sync::oneshot::channel();
            let (release, held) = std::sync::mpsc::channel::<()>();
            self.spawn_runtime_task(move |_| async move {
                entered.send(()).unwrap();
                let _ = held.recv();
            }).expect("the worker pool must accept a burst parking task");
            ready.await.expect("a burst parking task must reach its thread");
            releases.push(release);
        }
        for _ in burst_parks..threads {
            let (entered, ready) = tokio::sync::oneshot::channel();
            let (release, held) = std::sync::mpsc::channel::<()>();
            self.spawn_turn_task(move |_| async move {
                entered.send(()).unwrap();
                let _ = held.recv();
            }).expect("the worker pool must accept a turn parking task");
            ready.await.expect("a turn parking task must reach its thread");
            releases.push(release);
        }
        // Drain remaining Burst, Turn, and Background admission capacities.
        for class in [
            crate::runtime::PoolClass::Burst,
            crate::runtime::PoolClass::Turn,
            crate::runtime::PoolClass::Background,
        ] {
            loop {
                let (release, held) = std::sync::mpsc::channel::<()>();
                let res = self.runtime_pool
                    .as_ref()
                    .map_err(Clone::clone)
                    .and_then(|pool| pool.reserve_admitted(class))
                    .and_then(|slot| slot.spawn(move |_| async move { let _ = held.recv(); }));
                if res.is_err() {
                    break;
                }
                releases.push(release);
            }
        }
        releases
    }

    /// Threads in the worker pool, or zero if the pool failed to start.
    pub fn runtime_threads(&self) -> usize {
        self.runtime_pool.as_ref().map(|pool| pool.worker_threads()).unwrap_or(0)
    }

    /// Start the singleton approval-delivery task on its own dedicated
    /// supervised thread (holding zero `RuntimePool` permits).
    /// `run_delivery`'s unlocked state relies on only one delivery task existing.
    pub fn start_approval_delivery(self: &Arc<Self>) -> Result<(), String> {
        if self.runtime_worker_shutdown.is_cancelled() {
            return Err("kernel runtime is shut down".into());
        }
        self.approval_delivery
            .get_or_init(|| crate::runtime::approval_resume::start(self))
            .as_ref()
            .map(|_| ())
            .map_err(Clone::clone)
    }

    /// Signal commands, model turns, and approval delivery to stop before the
    /// pool exits. This does not wait for the pool; transport disconnects do
    /// not stop it.
    pub fn stop_runtime_worker(&self) {
        self.runtime_worker_shutdown.cancel();
    }

    /// Stop accepting work and join commands, turns, and approval delivery on
    /// every pool thread.
    pub async fn shutdown_runtime_worker(&self) -> Result<(), String> {
        self.stop_runtime_worker();
        let _ = self.approval_delivery.set(Err("kernel runtime is shut down".into()));
        let delivery_joined = match self.approval_delivery.get() {
            Some(Ok(handle)) => handle.join().await,
            // Startup refusal was already returned from `start_approval_delivery`,
            // and no delivery thread exists to join.
            Some(Err(_)) | None => Ok(()),
        };
        let joined = match &self.runtime_pool {
            Ok(pool) => pool.join().await,
            Err(error) => Err(error.clone()),
        };
        let retried = crate::runtime::command::retry_retained_outcomes(self, usize::MAX);
        let rc_retried = self.rc_settlements.retry_pending();
        let mut failures = self.shell_operations().retention_failures();
        failures.extend(self.rc_settlements.unresolved_failures());
        if let Err(error) = delivery_joined { failures.push(error); }
        if let Err(error) = joined { failures.push(error); }
        if let Err(error) = retried { failures.push(error); }
        if let Err(error) = rc_retried { failures.push(error); }
        if failures.is_empty() { Ok(()) }
        else { Err(format!("kernel shutdown has unresolved work: {}", failures.join("; "))) }
    }

    pub fn id(&self) -> kaijutsu_types::KernelId {
        self.id
    }

    pub fn broker(&self) -> &Arc<Broker> {
        &self.broker
    }

    pub fn context_mcp(&self) -> &crate::mcp::ContextMcpServers {
        &self.context_mcp
    }

    /// Host `PATH` snapshotted once for exec-granted shells (kaish does not read OS env).
    pub fn host_path(&self) -> Option<&str> {
        static HOST_PATH: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        HOST_PATH
            .get_or_init(|| std::env::var("PATH").ok())
            .as_deref()
    }

    /// Kernel-wide default timeout policy.
    pub fn timeouts(&self) -> &kaijutsu_types::TimeoutPolicy {
        &self.timeouts
    }

    /// Pre-`Arc` builder override for [`Self::timeouts`].
    pub fn with_timeouts(mut self, policy: kaijutsu_types::TimeoutPolicy) -> Self {
        self.timeouts = policy;
        self
    }

    pub fn mode(&self) -> KernelMode {
        self.mode
    }

    /// Pre-`Arc` builder override for [`Self::mode`].
    pub fn with_mode(mut self, mode: KernelMode) -> Self {
        self.mode = mode;
        self
    }

    /// Startup confinement decision and child-launch policy provider.
    pub fn confinement(&self) -> &kaijutsu_confinement::ConfinementHandle {
        &self.confinement
    }

    /// Pre-`Arc` builder override for [`Self::confinement`].
    pub fn with_confinement(mut self, confinement: kaijutsu_confinement::ConfinementHandle) -> Self {
        self.confinement = confinement;
        self
    }

    /// Pre-`Arc` builder to remove `dir` when this kernel drops (for tests).
    pub fn with_temp_cleanup(mut self, dir: std::path::PathBuf) -> Self {
        self.temp_cleanup = Some(std::sync::Arc::new(TempDirGuard(dir)));
        self
    }

    /// Resolve a tool through the context's binding and execute it with the
    /// invocation's cancellation token. Flatten its content for command and
    /// model consumers; a failed tool's body remains on stdout.
    pub async fn dispatch_tool_via_broker_with_cancel(
        &self,
        tool_name: &str,
        params_json: &str,
        tool_ctx: &CallContext,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ExecResult, crate::mcp::McpError> {
        let (instance, tool) = self.resolve_bound_tool(tool_name, tool_ctx).await?;
        self.call_resolved_tool(instance, tool, params_json, tool_ctx, cancel).await
    }

    /// Resolve a visible tool name through the context's binding to the server
    /// and tool it names. Pass both to [`Self::call_resolved_tool`], so what a
    /// caller concludes from them holds for the call that runs.
    pub(crate) async fn resolve_bound_tool(
        &self,
        tool_name: &str,
        tool_ctx: &CallContext,
    ) -> Result<(crate::mcp::InstanceId, String), crate::mcp::McpError> {
        use crate::mcp::{McpError, TraceContext};

        // Deny-by-default: only use the context's existing binding.
        let broker = self.broker.clone();
        let context = tool_ctx.require_context()?;
        // Listing sees who asks and where; the call's trace and tool call
        // stay with the call.
        let seed_ctx = CallContext::of(
            crate::invocation::Invocation {
                tool_call: None,
                trace: TraceContext::empty(),
                ..tool_ctx.inv.clone()
            },
            tool_ctx.kernel_id,
        );

        // Surface DB binding-fetch errors rather than collapsing to an empty binding.
        // Also warms the in-memory binding cache read by `list_visible_tools`.
        broker.binding_checked(&context).await?;

        let visible = broker
            .list_visible_tools(context, &seed_ctx)
            .await?;
        let visible_names: Vec<String> = visible.iter().map(|(name, _)| name.clone()).collect();
        match visible
            .into_iter()
            .find(|(visible_name, _)| visible_name == tool_name)
        {
            Some((_, kt)) => Ok((kt.instance, kt.name)),
            None => {
                // Distinguish a missing grant (`LoadoutDenied`) from an unknown name.
                let known = self
                    .list_all_registered_tools()
                    .await
                    .into_iter()
                    .any(|(name, _, _, _)| name == tool_name);
                let (available, total) = crate::mcp::error::tool_name_list(visible_names);
                Err(if known {
                    McpError::LoadoutDenied {
                        context,
                        tool: tool_name.to_string(),
                        available,
                        total,
                    }
                } else {
                    McpError::UnknownToolName {
                        tool: tool_name.to_string(),
                        available,
                        total,
                    }
                })
            }
        }
    }

    /// Execute a tool [`Self::resolve_bound_tool`] resolved, and flatten its
    /// content as [`Self::dispatch_tool_via_broker_with_cancel`] describes.
    pub(crate) async fn call_resolved_tool(
        &self,
        instance: crate::mcp::InstanceId,
        tool: String,
        params_json: &str,
        tool_ctx: &CallContext,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ExecResult, crate::mcp::McpError> {
        use crate::mcp::{KernelCallParams, McpError, ToolContent, TraceContext};

        let arguments: serde_json::Value = if params_json.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(params_json).map_err(McpError::InvalidParams)?
        };

        let call_ctx = tool_ctx.clone().with_trace(TraceContext::from_current_span());

        let result = self
            .broker
            .call_tool(
                KernelCallParams {
                    instance,
                    tool,
                    arguments,
                },
                &call_ctx,
                cancel,
            )
            .await?;

        // Flatten KernelToolResult → ExecResult. Preserve the is_error →
        // success=false convention so the existing llm_stream result arm
        // keeps working without modification.
        let mut text = String::new();
        for c in &result.content {
            match c {
                ToolContent::Text(s) => text.push_str(s),
                ToolContent::Json(v) => text.push_str(&v.to_string()),
            }
        }
        if let Some(s) = &result.structured
            && text.is_empty()
        {
            text = serde_json::to_string_pretty(s).unwrap_or_default();
        }
        if result.is_error {
            // Keep non-empty error bodies on stdout so structured envelopes aren't prefixed.
            if text.is_empty() {
                Ok(ExecResult::failure(1, text))
            } else {
                Ok(ExecResult {
                    stdout: text,
                    stderr: String::new(),
                    exit_code: 1,
                    success: false,
                    output: None,
                })
            }
        } else {
            Ok(ExecResult::success(text))
        }
    }

    /// Enumerate all tools registered on the broker without binding filtering.
    async fn list_all_registered_tools(
        &self,
    ) -> Vec<(String, crate::mcp::InstanceId, serde_json::Value, Option<String>)> {
        use crate::mcp::CallContext;
        let broker = self.broker.clone();
        let ctx = CallContext::system();
        let mut out = Vec::new();
        for instance in broker.list_instances().await {
            // Snapshot the server Arc to avoid holding the registry lock
            // across the list_tools await.
            let server = {
                let instances_guard = broker.instances_snapshot().await;
                instances_guard.get(&instance).cloned()
            };
            if let Some(server) = server
                && let Ok(tools) = server.list_tools(&ctx).await
            {
                for kt in tools {
                    out.push((
                        kt.name.clone(),
                        kt.instance.clone(),
                        kt.input_schema,
                        kt.description,
                    ));
                }
            }
        }
        out
    }

    /// List tool definitions visible to a context via the broker.
    pub async fn list_tool_defs_via_broker(
        &self,
        context_id: kaijutsu_types::ContextId,
        principal_id: PrincipalId,
    ) -> crate::mcp::McpResult<Vec<(String, serde_json::Value, Option<String>)>> {
        Ok(self
            .list_bound_tools(context_id, principal_id)
            .await?
            .into_iter()
            .map(|(visible_name, kt)| (visible_name, kt.input_schema, kt.description))
            .collect())
    }

    /// Every tool `context_id` is bound to, by visible name, with the
    /// instance each came from (`docs/tools.md`: the bound view).
    pub async fn list_bound_tools(
        &self,
        context_id: kaijutsu_types::ContextId,
        principal_id: PrincipalId,
    ) -> crate::mcp::McpResult<Vec<(String, crate::mcp::KernelTool)>> {
        use crate::mcp::CallContext;

        let broker = self.broker.clone();
        let ctx = CallContext::new(
            principal_id,
            context_id,
            kaijutsu_types::SessionId::new(),
            kaijutsu_types::KernelId::new(),
        );
        let visible = broker.list_visible_tools(context_id, &ctx).await.map_err(|e| {
            tracing::error!(
                context_id = %context_id,
                error = %e,
                "list_tool_defs_via_broker: broker.list_visible_tools failed — \
                 propagating instead of presenting a silently tool-less context",
            );
            e
        })?;
        Ok(visible)
    }

    /// The `<loadable-tools>` entries for `context_id`: the instances it is
    /// bound to ([`crate::mcp::Broker::loadable_instances`]), each external
    /// one with its `mcp.toml` description. A turn and `kj context prompt`
    /// both use this.
    ///
    /// External servers and descriptions are those the last reconcile of
    /// `mcp.toml` accepted; an edit shows after `kj mcp reload`. A failed
    /// binding read is an error.
    pub(crate) async fn loadable_tools(
        &self,
        context_id: kaijutsu_types::ContextId,
    ) -> crate::mcp::McpResult<Vec<crate::llm::LoadableInstance>> {
        let mut configured = self.broker.external_mcp_catalog().await;
        let names: Vec<String> = configured.keys().cloned().collect();
        let instances = self.broker.loadable_instances(context_id, names).await?;
        Ok(instances.into_iter()
            .map(|instance| {
                let description = instance.strip_prefix("external.")
                    .and_then(|name| configured.remove(name).flatten());
                crate::llm::LoadableInstance { instance, description }
            })
            .collect())
    }

    /// Register builtin virtual MCP servers on the broker (idempotent).
    pub async fn register_builtin_mcp_servers(
        &self,
        documents: crate::block_store::SharedBlockStore,
        file_cache: Arc<crate::file_tools::FileDocumentCache>,
        workspace_guard: Option<crate::file_tools::WorkspaceGuard>,
        kernel_db: Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>,
    ) -> crate::mcp::McpResult<()> {
        use crate::mcp::servers::{
            BlockToolsServer, BuiltinBindingsServer, BuiltinResourcesServer,
            BuiltinConsoleServer, BuiltinTasksServer, BuiltinTurnServer, FileToolsServer, KernelInfoServer,
            notes::BuiltinNotesServer,
        };
        use crate::mcp::servers::bindings_builtin::KERNEL_TOOLS_URI;
        use crate::mcp::{InstancePolicy, KernelNotification};
        use crate::mcp::server_like::ServerNotification;

        // Wire documents and DB before registering so snapshots and bindings work;
        // `register_silently` suppresses bootstrap ToolAdded noise.
        self.broker.set_documents(documents.clone()).await;
        kernel_db
            .lock()
            .set_authority(Arc::new(crate::authority::AuthorityService::from_mounts(self.vfs.clone())));
        self.broker.set_db(kernel_db.clone()).await;

        self.broker
            .register_silently(
                Arc::new(BlockToolsServer::new(documents.clone(), self.cas.clone(), self.vfs.clone())),
                InstancePolicy::for_kernel(self),
            )
            .await?;

        self.broker
            .register_silently(
                Arc::new(BuiltinTasksServer::new(documents.clone())),
                InstancePolicy::for_kernel(self),
            )
            .await?;

        self.broker
            .register_silently(
                Arc::new(
                    FileToolsServer::new(
                        file_cache,
                        self.vfs.clone(),
                        workspace_guard,
                        kernel_db.clone(),
                        crate::mcp::servers::ImageStore { documents: documents.clone(), cas: self.cas.clone(), turns: self.turn_state.clone() },
                    )
                    .with_execution(Arc::clone(&self.execution)),
                ),
                InstancePolicy::for_kernel(self),
            )
            .await?;

        self.broker
            .register_silently(
                Arc::new(KernelInfoServer::new(self.drift.clone(), kernel_db.clone())),
                InstancePolicy::for_kernel(self),
            )
            .await?;

        self.broker
            .register_silently(Arc::new(BuiltinNotesServer::new(Arc::downgrade(&self.broker))), InstancePolicy::for_kernel(self))
            .await?;

        // Opt-in: `*` does not cover `builtin.turn`.
        self.broker
            .register_silently(Arc::new(BuiltinTurnServer::new().with_kernel_db(kernel_db.clone())), InstancePolicy::for_kernel(self))
            .await?;

        // Opt-in: `*` does not cover `builtin.console`.
        self.broker
            .register_silently(Arc::new(BuiltinConsoleServer::new(kernel_db.clone(), self.vfs.clone())), InstancePolicy::for_kernel(self))
            .await?;

        // Weak<Broker> avoids Arc cycles (broker owns instances).
        self.broker
            .register_silently(
                Arc::new(BuiltinResourcesServer::new(Arc::downgrade(&self.broker))),
                InstancePolicy::for_kernel(self),
            )
            .await?;

        // Subscribe before registering `builtin.bindings` so its own registration event isn't missed.
        let bindings_server = Arc::new(BuiltinBindingsServer::new(Arc::downgrade(&self.broker)));
        let bridge_rx = self.broker.notifications();
        let bridge_tx = bindings_server.resource_update_sender();
        tokio::spawn(async move {
            let mut rx = bridge_rx;
            loop {
                match rx.recv().await {
                    Ok(KernelNotification::ToolsChanged { .. }) => {
                        let _ = bridge_tx.send(ServerNotification::ResourceUpdated {
                            uri: KERNEL_TOOLS_URI.to_string(),
                        });
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                }
            }
        });
        self.broker
            .register_silently(bindings_server, InstancePolicy::for_kernel(self))
            .await?;

        let tool_search_server = Arc::new(
            crate::mcp::servers::BuiltinToolSearchServer::new(Arc::downgrade(&self.broker), documents),
        );
        self.broker
            .register_silently(tool_search_server, InstancePolicy::for_kernel(self))
            .await?;

        let policy_server = Arc::new(
            crate::mcp::servers::BuiltinPolicyServer::new(Arc::downgrade(&self.broker)),
        );
        self.broker
            .register_silently(policy_server, InstancePolicy::for_kernel(self))
            .await?;

        // `InstancePolicy::for_shell` caps above the longest shell call timeout.
        let shell_server = Arc::new(
            crate::mcp::servers::ShellServer::new(Arc::downgrade(&self.broker)),
        );
        self.broker
            .register_silently(shell_server, InstancePolicy::for_shell(self))
            .await?;

        let shell_readonly_server = Arc::new(
            crate::mcp::servers::ShellServer::new_read_only(Arc::downgrade(&self.broker)),
        );
        self.broker
            .register_silently(shell_readonly_server, InstancePolicy::for_shell(self))
            .await?;

        let shell_check_server = Arc::new(
            crate::mcp::servers::ShellCheckServer::new(Arc::downgrade(&self.broker)),
        );
        self.broker
            .register_silently(shell_check_server, InstancePolicy::for_kernel(self))
            .await?;

        let background_server = Arc::new(
            crate::mcp::servers::ShellOperationsServer::new(Arc::downgrade(&self.broker)),
        );
        self.broker
            .register_silently(background_server, InstancePolicy::for_kernel(self))
            .await?;

        Ok(())
    }

    pub fn block_flows(&self) -> &SharedBlockFlowBus {
        &self.block_flows
    }

    pub fn editor_flows(&self) -> &SharedEditorFlowBus {
        &self.editor_flows
    }

    pub fn turn_flows(&self) -> &SharedTurnFlowBus {
        &self.turn_flows
    }

    pub fn ledger_flows(&self) -> &SharedLedgerFlowBus {
        &self.ledger_flows
    }

    pub fn weather_flows(&self) -> &SharedWeatherFlowBus {
        &self.weather_flows
    }

    /// Ephemeral operational-weather snapshot store backing `/run/pulse/weather.json`.
    pub fn weather_store(&self) -> &Arc<crate::weather::WeatherStore> {
        &self.weather_store
    }

    /// Lock-free atomic histogram of `KernelDb` lock-acquisition wait times.
    pub fn db_lock_wait(&self) -> &Arc<crate::weather::LockWaitHistogram> {
        &self.db_lock_wait
    }

    /// Acquire `KernelDb` while recording mutex wait duration into [`Self::db_lock_wait`].
    pub fn lock_db(&self) -> parking_lot::MutexGuard<'_, crate::kernel_db::KernelDb> {
        self.db_lock_wait.lock_timed(&self.db)
    }

    pub fn drift(&self) -> &SharedDriftRouter {
        &self.drift
    }

    /// Whether any accepted turn is queued or running in this context.
    pub fn turn_in_flight(&self, context_id: kaijutsu_types::ContextId) -> bool {
        self.turn_state.active_count(context_id) != 0
    }

    /// Outstanding contexts, ordered by their oldest accepted turn.
    pub fn turns_in_flight(&self) -> Vec<(kaijutsu_types::ContextId, std::time::Duration)> {
        self.turn_state.in_flight()
    }

    /// Interrupt a context: record the durable interrupt before stopping the
    /// turn so a racing shell completion cannot auto-resume. Does not overwrite
    /// `signed_off_at`.
    ///
    /// A console assist context is stopped first, in one transaction that
    /// abandons its undecided proposals, so no interrupt of one (this method
    /// is the RPC path too) leaves a proposal an owner could still allow.
    pub fn interrupt_context(
        &self,
        context_id: kaijutsu_types::ContextId,
        immediate: bool,
        by: kaijutsu_types::PrincipalId,
    ) -> Result<InterruptOutcome, String> {
        self.interrupt_context_reporting_stop(context_id, immediate, by).map(|(outcome, _)| outcome)
    }

    /// [`Self::interrupt_context`], also returning what stopping the console
    /// assist did when `context_id` is one.
    pub(crate) fn interrupt_context_reporting_stop(
        &self,
        context_id: kaijutsu_types::ContextId,
        immediate: bool,
        by: kaijutsu_types::PrincipalId,
    ) -> Result<(InterruptOutcome, Option<crate::kernel_db::StoppedAssist>), String> {
        let stopped = {
            let db = self.kernel_db().lock();
            match db.console_assist_for_context(context_id).map_err(|e| e.to_string())? {
                Some(_) => Some(db.stop_console_assist(context_id).map_err(|e| e.to_string())?),
                None => None,
            }
        };
        let now = kaijutsu_types::now_millis() as i64;
        let continuation_closed = self
            .kernel_db()
            .lock()
            .record_continuation_interrupt(context_id, by, now)
            .map_err(|e| e.to_string())?;
        let turn_interrupted = self.turn_state.interrupt(context_id, immediate);
        Ok((InterruptOutcome { turn_interrupted, continuation_closed }, stopped))
    }

    /// Softly interrupt a context as [`Self::interrupt_context`] does, but
    /// leave every ask its turns hold pending: the turns stop waiting and
    /// end, and an allow lets the approval worker run each stored command
    /// once and settle its call's result in place. A council report on an
    /// autonomous seat stops it this way (`council::report_stop`).
    pub(crate) fn interrupt_context_keeping_asks(
        &self,
        context_id: kaijutsu_types::ContextId,
        by: kaijutsu_types::PrincipalId,
    ) -> Result<InterruptOutcome, String> {
        let now = kaijutsu_types::now_millis() as i64;
        let continuation_closed = self
            .kernel_db()
            .lock()
            .record_continuation_interrupt(context_id, by, now)
            .map_err(|e| e.to_string())?;
        let turn_interrupted = self.turn_state.interrupt_keeping_asks(context_id);
        Ok(InterruptOutcome { turn_interrupted, continuation_closed })
    }

    pub fn cas(&self) -> &Arc<FileStore> {
        &self.cas
    }

    pub fn image_store(&self) -> crate::mcp::servers::ImageStore {
        crate::mcp::servers::ImageStore {
            documents: self.blocks().clone(),
            cas: self.cas.clone(),
            turns: self.turn_state.clone(),
        }
    }

    pub fn midi_presence(&self) -> &Arc<crate::midi_presence::MidiPresenceStore> {
        &self.midi_presence
    }

    pub fn audio_inventory(&self) -> &Arc<crate::audio_inventory::AudioInventoryStore> {
        &self.audio_inventory
    }

    pub fn midi_exchange(&self) -> &Arc<crate::midi_exchange::MidiExchangeRegistry> {
        &self.midi_exchange
    }

    pub fn share_registry(&self) -> &Arc<crate::vfs::ShareRegistry> {
        &self.share_registry
    }

    pub fn shell_operations(&self) -> &Arc<crate::shell_operations::ShellOperationRegistry> {
        &self.shell_operations
    }

    pub fn repls(&self) -> &crate::repl::ReplManager {
        &self.repls
    }

    pub fn context_job_manager(&self, context_id: ContextId) -> Arc<kaish_kernel::scheduler::JobManager> {
        self.shell_operations.context_job_manager(context_id)
    }

    // Hyoushigi timelines

    /// Arm a context with a hyoushigi timeline (idempotent: existing live timelines are kept).
    pub fn arm_timeline(
        &self,
        context_id: kaijutsu_types::ContextId,
        clock: kaijutsu_hyoushigi::TickClock,
        seed: kaijutsu_types::Tick,
    ) -> crate::hyoushigi::SharedTimeline {
        self.timelines
            .entry(context_id)
            .or_insert_with(|| {
                let mut tl = kaijutsu_hyoushigi::Timeline::new(clock);
                crate::hyoushigi::register_resolvers(&mut tl, self.cas.clone());
                // Only runs when absent, so the timeline is virgin and re-arming won't rewind.
                tl.seed_playhead(seed)
                    .expect("freshly-constructed timeline must be virgin for seed_playhead");
                Arc::new(parking_lot::Mutex::new(tl))
            })
            .clone()
    }

    pub fn timeline(
        &self,
        context_id: kaijutsu_types::ContextId,
    ) -> Option<crate::hyoushigi::SharedTimeline> {
        self.timelines.get(&context_id).map(|e| e.value().clone())
    }

    pub fn disarm_timeline(&self, context_id: kaijutsu_types::ContextId) {
        self.timelines.remove(&context_id);
    }

    /// Arm a track's hyoushigi timeline (idempotent; survives context detach).
    pub fn arm_track_timeline(
        &self,
        track_id: kaijutsu_types::TrackId,
        clock: kaijutsu_hyoushigi::TickClock,
        seed: kaijutsu_types::Tick,
    ) -> crate::hyoushigi::SharedTimeline {
        self.track_timelines
            .entry(track_id)
            .or_insert_with(|| {
                let mut tl = kaijutsu_hyoushigi::Timeline::new(clock);
                crate::hyoushigi::register_resolvers(&mut tl, self.cas.clone());
                tl.seed_playhead(seed)
                    .expect("freshly-constructed track timeline must be virgin for seed_playhead");
                Arc::new(parking_lot::Mutex::new(tl))
            })
            .clone()
    }

    pub fn track_timeline(
        &self,
        track_id: &kaijutsu_types::TrackId,
    ) -> Option<crate::hyoushigi::SharedTimeline> {
        self.track_timelines.get(track_id).map(|e| e.value().clone())
    }

    pub fn disarm_track_timeline(&self, track_id: &kaijutsu_types::TrackId) {
        self.track_timelines.remove(track_id);
    }

    /// Collect every `ContentHash` currently referenced by any live context or
    /// track `hyoushigi::Timeline` (pins, RAM CAS, retained committed cells,
    /// and `UseLastGood` cache). Used by pin-safe CAS mark-and-sweep GC.
    pub fn all_live_timeline_cas_hashes(&self) -> Vec<kaijutsu_cas::ContentHash> {
        let mut out = Vec::new();
        for entry in self.timelines.iter() {
            out.extend(entry.value().lock().live_cas_hashes());
        }
        for entry in self.track_timelines.iter() {
            out.extend(entry.value().lock().live_cas_hashes());
        }
        out
    }

    /// Install the bounded beat-scheduler ingress once at startup. Returns false if already set.
    pub fn set_beat_ingress(&self, tx: crate::hyoushigi::BeatIngress) -> bool {
        self.beat_ingress.set(tx).is_ok()
    }

    /// Number of `BeatRequest`s shed because the bounded beat ingress was full.
    pub fn beat_backpressure_drops(&self) -> u64 {
        self.beat_ingress.get().map_or(0, crate::hyoushigi::BeatIngress::backpressure_drops)
    }

    /// Shutdown token observed by `BeatScheduler::run`.
    pub fn beat_shutdown_token(&self) -> tokio_util::sync::CancellationToken {
        self.beat_shutdown.clone()
    }

    /// Signal the server's beat scheduler loop to exit cleanly and join its
    /// `"beat-materializer"` worker thread, even while `Kernel` retains `beat_ingress`.
    pub fn stop_beat_scheduler(&self) {
        self.beat_shutdown.cancel();
    }

    /// Install the bound Claude Code peer inbox once at startup. Returns false if already set.
    pub fn set_cc_inbox(&self, handle: Arc<crate::cc_inbox::CcInboxHandle>) -> bool {
        self.cc_inbox.set(handle).is_ok()
    }

    pub fn cc_inbox(&self) -> Option<&Arc<crate::cc_inbox::CcInboxHandle>> {
        self.cc_inbox.get()
    }

    /// Fire-and-forget beat scheduler command; returns false if no scheduler is wired or queue is full.
    pub fn send_beat_command(&self, cmd: crate::hyoushigi::BeatCommand) -> bool {
        match self.beat_ingress.get() {
            Some(tx) => tx.try_send(cmd.into()).is_ok(),
            None => false,
        }
    }

    /// Send a beat command and return a receiver for the scheduler's ack.
    pub fn send_beat_request(
        &self,
        cmd: crate::hyoushigi::BeatCommand,
    ) -> Result<tokio::sync::oneshot::Receiver<crate::hyoushigi::BeatAck>, crate::hyoushigi::BeatSendError> {
        let tx = self.beat_ingress.get().ok_or(crate::hyoushigi::BeatSendError::NotWired)?;
        let (reply, reply_rx) = tokio::sync::oneshot::channel();
        let request = crate::hyoushigi::BeatRequest::Command { command: cmd, reply: Some(reply) };
        tx.try_send(request)?;
        Ok(reply_rx)
    }

    /// Forward a clock reference to the beat scheduler.
    pub fn send_clock_estimate(
        &self,
        context_id: kaijutsu_types::ContextId,
        beat: f64,
        tempo_bps: f64,
        epoch_ns: u64,
        source: String,
    ) -> bool {
        match self.beat_ingress.get() {
            Some(tx) => tx
                .try_send(crate::hyoushigi::BeatRequest::ClockEstimate {
                    context_id,
                    beat,
                    tempo_bps,
                    epoch_ns,
                    source,
                })
                .is_ok(),
            None => false,
        }
    }

    /// Send a captured-MIDI batch to the beat scheduler for quantization and commit.
    pub fn send_capture_commit(
        &self,
        context_id: kaijutsu_types::ContextId,
        payload: Vec<u8>,
        played_by: kaijutsu_types::PrincipalId,
    ) -> Result<
        tokio::sync::oneshot::Receiver<Result<kaijutsu_types::BlockId, String>>,
        crate::hyoushigi::BeatSendError,
    > {
        let tx = self.beat_ingress.get().ok_or(crate::hyoushigi::BeatSendError::NotWired)?;
        let (reply, reply_rx) = tokio::sync::oneshot::channel();
        let request = crate::hyoushigi::BeatRequest::CommitCapture {
            context_id,
            payload,
            played_by,
            reply,
        };
        tx.try_send(request)?;
        Ok(reply_rx)
    }

    /// Request a live snapshot of all tracks from the beat scheduler.
    pub fn request_track_snapshot(
        &self,
    ) -> Result<
        tokio::sync::oneshot::Receiver<Vec<crate::hyoushigi::TrackSnapshot>>,
        crate::hyoushigi::BeatSendError,
    > {
        let tx = self.beat_ingress.get().ok_or(crate::hyoushigi::BeatSendError::NotWired)?;
        let (reply, reply_rx) = tokio::sync::oneshot::channel();
        tx.try_send(crate::hyoushigi::BeatRequest::Snapshot { reply })?;
        Ok(reply_rx)
    }

    // Identity

    pub async fn name(&self) -> String {
        self.name.read().await.clone()
    }

    pub async fn set_name(&self, name: impl Into<String>) {
        *self.name.write().await = name.into();
    }

    // VFS

    pub fn vfs(&self) -> &Arc<MountTable> {
        &self.vfs
    }

    pub async fn snapshot(
        &self,
        path: &Path,
        depth: u32,
        max_entries: u32,
    ) -> VfsResult<crate::vfs::SnapshotResult> {
        self.vfs.snapshot(path, depth, max_entries).await
    }

    pub fn blocks(&self) -> &crate::block_store::SharedBlockStore {
        &self.blocks
    }

    pub fn file_cache(&self) -> &Arc<crate::file_tools::FileDocumentCache> {
        &self.file_cache
    }

    pub fn endpoints(&self) -> &crate::llm::endpoint::Endpoints {
        &self.endpoints
    }

    pub fn credentials(&self) -> &Arc<crate::llm::chatgpt::credentials::Credentials> {
        &self.credentials
    }

    pub fn mcp_oauth(&self) -> &Arc<crate::mcp::McpOAuthRegistry> {
        &self.mcp_oauth
    }

    pub(crate) fn council_sync(&self) -> &crate::council::sync::CouncilSync {
        &self.council_sync
    }

    /// Start the council sync task and build/pin configured seats in the background.
    pub fn start_council_seats(self: &Arc<Self>) {
        self.council_sync.serve(self);
        let kernel = self.clone();
        tokio::spawn(async move { crate::council::sync::build_seats(&kernel).await });
    }

    /// Whether `ctx` may be read as `as_`; see
    /// [`crate::runtime::console_assist::may_read_context`].
    pub fn may_read_context(
        &self, ctx: kaijutsu_types::ContextId, as_: &crate::runtime::console_assist::ReadAs,
    ) -> Result<(), crate::runtime::console_assist::ReadRefusal> {
        crate::runtime::console_assist::may_read_context(&self.kernel_db().lock(), ctx, as_)
    }

    /// Whether the body of `block` of `ctx` may be read as `as_`; see
    /// [`crate::runtime::console_assist::may_read_held`].
    pub fn may_read_held(
        &self, ctx: kaijutsu_types::ContextId, block: &kaijutsu_types::BlockSnapshot,
        as_: &crate::runtime::console_assist::ReadAs,
    ) -> bool {
        !crate::runtime::console_assist::is_held_candidate(block)
            || crate::runtime::console_assist::may_read_held(&self.kernel_db().lock(), ctx, block, as_)
    }

    /// Replace the body of each held console drift in `blocks` that `as_`
    /// may not read with a placeholder. Cheap when no block is a candidate.
    pub fn withhold_held_bodies(
        &self, ctx: kaijutsu_types::ContextId, blocks: &mut [kaijutsu_types::BlockSnapshot],
        as_: &crate::runtime::console_assist::ReadAs,
    ) {
        for block in blocks.iter_mut() {
            if !self.may_read_held(ctx, block, as_) {
                crate::runtime::console_assist::withhold_body(block);
            }
        }
    }

    /// Withhold a drift ask's copy of its body from a reader who may not read
    /// the held drift block it carries: an ask for a drift into a console
    /// states the drift's text in its description. The first line (the sender
    /// and kind) stays. An ask whose block cannot be found or read is
    /// withheld; one whose block was released, or is not a private held drift,
    /// is left as it is.
    pub fn conceal_ask_body(
        &self, ask: &mut kaijutsu_types::AskSummary, as_: &crate::runtime::console_assist::ReadAs,
    ) {
        crate::ledger_view::conceal_asks(&self.kernel_db().lock(), std::slice::from_mut(ask), as_);
        if ask.context_id.is_none() {
            return;
        }
        if ask.origin != kaijutsu_types::AskOrigin::Drift {
            return;
        }
        let readable = (|| {
            let block = self.kernel_db().lock().approval_drift_block(&ask.request_id).ok().flatten()?;
            if !self.blocks().contains(block.context_id) {
                self.blocks().load_one_from_db(block.context_id).ok()?;
            }
            let snapshot = self.blocks().get_block_snapshot(block.context_id, &block).ok().flatten()?;
            Some(self.may_read_held(block.context_id, &snapshot, as_))
        })()
        .unwrap_or(false);
        if !readable {
            let header = ask.description.lines().next().unwrap_or("");
            ask.description = format!("{header}\n{}", crate::runtime::console_assist::HELD_PLACEHOLDER);
        }
    }

    /// [`Self::conceal_ask_body`] for `kj`, which holds no user key: the
    /// placeholder says where the body can be read.
    pub fn conceal_ask_body_for_kj(&self, ask: &mut kaijutsu_types::AskSummary) {
        use crate::runtime::console_assist::{HELD_KJ_PLACEHOLDER, HELD_PLACEHOLDER, ReadAs};
        self.conceal_ask_body(ask, &ReadAs::Other);
        if let Some(header) = ask.description.strip_suffix(HELD_PLACEHOLDER) {
            ask.description = format!("{header}{HELD_KJ_PLACEHOLDER}");
        }
    }

    /// Whether the person behind `key` may type into `ctx`; see
    /// [`crate::runtime::console_assist::may_input`].
    pub fn may_input(
        &self, ctx: kaijutsu_types::ContextId, key: &crate::runtime::console_assist::OwnerUserKey,
    ) -> Result<(), crate::runtime::console_assist::InputRefusal> {
        crate::runtime::console_assist::may_input(&self.kernel_db().lock(), ctx, key)
    }

    /// Record how to ask whether `session`'s key is a verified `user` key now.
    /// The server registers each connection; `check` re-reads the role.
    pub fn register_session_user_key(&self, session: kaijutsu_types::SessionId, check: Arc<dyn Fn() -> bool + Send + Sync>) {
        self.session_user_keys.lock().insert(session, check);
    }

    /// `session` runs statements for the connection `caller` from here on:
    /// what a key allows is asked of `caller`.
    pub fn run_session_for(&self, session: kaijutsu_types::SessionId, caller: kaijutsu_types::SessionId) {
        self.session_callers.lock().insert(session, caller);
    }

    /// Forget a session [`Self::run_session_for`] named.
    pub fn end_session(&self, session: kaijutsu_types::SessionId) {
        self.session_callers.lock().remove(&session);
    }

    fn caller_of(&self, session: kaijutsu_types::SessionId) -> kaijutsu_types::SessionId {
        self.session_callers.lock().get(&session).copied().unwrap_or(session)
    }

    /// Forget a closed connection's session.
    pub fn forget_session_user_key(&self, session: kaijutsu_types::SessionId) {
        self.session_user_keys.lock().remove(&session);
        self.session_key_fingerprints.lock().remove(&session);
    }

    /// Record the exact SSH key fingerprint behind `session`.
    pub fn register_session_key_fingerprint(&self, session: kaijutsu_types::SessionId, fingerprint: String) {
        self.session_key_fingerprints.lock().insert(session, fingerprint);
    }

    /// Look up the SSH key fingerprint behind `session`, if any.
    pub fn session_key_fingerprint(&self, session: kaijutsu_types::SessionId) -> Option<String> {
        let session = self.caller_of(session);
        self.session_key_fingerprints.lock().get(&session).cloned()
    }

    /// Register live keyring queries for exact-admission replay and fail-closed
    /// enrollment checks.
    pub fn register_key_admission(&self, check: Arc<dyn KeyAdmissionCheck>) {
        *self.key_admission.write() = Some(check);
    }

    /// Borrow the registered [`KeyAdmissionCheck`], if any.
    pub fn key_admission(&self) -> Option<Arc<dyn KeyAdmissionCheck>> {
        self.key_admission.read().clone()
    }

    /// Record how to ask whether a key bound to `agent` is enrolled to work
    /// for `owner` at this moment. The server registers it once; `check` reads
    /// the keyring each time and answers no on any fault.
    pub fn register_agent_enrollment(&self, check: AgentEnrollmentCheck) {
        *self.agent_enrollment.write() = Some(check);
    }

    /// Whether a key bound to `agent` is enrolled to work for `owner` right now.
    /// Only the own-seat bootstrap of `kj` asks it ([`crate::kj`]).
    pub fn agent_enrolled_to(&self, agent: kaijutsu_types::PrincipalId, owner: kaijutsu_types::PrincipalId) -> bool {
        self.agent_enrolled_to_checked(agent, owner).unwrap_or(false)
    }

    /// Like [`Self::agent_enrolled_to`], preserving keyring/DB read errors so
    /// callers can fail closed instead of treating an error as unenrolled.
    pub fn agent_enrolled_to_checked(
        &self,
        agent: kaijutsu_types::PrincipalId,
        owner: kaijutsu_types::PrincipalId,
    ) -> Result<bool, String> {
        if let Some(admission) = self.key_admission.read().clone() {
            return admission.is_agent_enrolled(agent, owner);
        }
        let check = self.agent_enrollment.read().clone();
        Ok(check.is_some_and(|check| check(agent, owner)))
    }

    /// Snapshot the configured private list-filter prefixes (default `["private-"]`).
    pub fn private_label_prefixes(&self) -> Vec<String> {
        self.private_label_prefixes.read().clone()
    }

    /// Whether `label` matches a configured private list-filter prefix
    /// (default `private-`).
    pub fn is_private_label(&self, label: &str) -> bool {
        self.private_label_prefixes.read().iter().any(|prefix| !prefix.is_empty() && label.starts_with(prefix))
    }

    /// Replace the configured private list-filter prefixes.
    pub fn set_private_label_prefixes(&self, prefixes: Vec<String>) {
        *self.private_label_prefixes.write() = prefixes;
    }

    /// Whether `label` matches a configured isolated context prefix
    /// (default `isolated-`).
    pub fn is_isolated_label(&self, label: &str) -> bool {
        self.isolated_label_prefixes.read().iter().any(|prefix| !prefix.is_empty() && label.starts_with(prefix))
    }

    /// Replace the configured isolated context prefixes (kept in sync with
    /// [`KernelDb::set_isolated_label_prefixes`](crate::kernel_db::KernelDb::set_isolated_label_prefixes)).
    pub fn set_isolated_label_prefixes(&self, prefixes: Vec<String>) {
        self.db.lock().set_isolated_label_prefixes(prefixes.clone());
        *self.isolated_label_prefixes.write() = prefixes;
    }

    /// Whether `session` belongs to a connection whose key is a verified
    /// `user` key at this moment. A session that is not registered, such as
    /// a model's turn or an rc script, holds none.
    pub fn session_holds_user_key(&self, session: kaijutsu_types::SessionId) -> bool {
        let session = self.caller_of(session);
        let check = self.session_user_keys.lock().get(&session).cloned();
        check.is_some_and(|check| check())
    }

    /// Whether `session` is a connection whose key is not its principal's
    /// `user` key now: a bridge or tool acting under that name. `false` for a
    /// session no connection registered.
    pub fn session_holds_other_key(&self, session: kaijutsu_types::SessionId) -> bool {
        let session = self.caller_of(session);
        let check = self.session_user_keys.lock().get(&session).cloned();
        check.is_some_and(|check| !check())
    }

    /// Record `session` as the host's own offline `kj`: whoever can run it can
    /// edit the key database and the kernel's files directly, so it acts as the
    /// person it names. It is not a `user` key: [`Self::session_holds_user_key`]
    /// stays false for it, and no read that asks whether a caller is a verified
    /// key holder (a private context, an assist) counts it. Called only by the
    /// offline command; a test pins that no connection path calls it.
    pub fn register_host_admin_session(&self, session: kaijutsu_types::SessionId) {
        self.host_admin_sessions.lock().insert(session);
    }

    /// Whether `session` is the host's own offline `kj`.
    pub fn session_is_host_admin(&self, session: kaijutsu_types::SessionId) -> bool {
        self.host_admin_sessions.lock().contains(&session)
    }

    /// Whether `session` may act as the owner of the contexts its principal
    /// roots: a connection whose key is a verified `user` key now, or the
    /// host's own offline `kj`. Context authority and the answers to held
    /// asks ask this; reading private content does not.
    pub fn session_acts_as_owner(&self, session: kaijutsu_types::SessionId) -> bool {
        self.session_holds_user_key(session) || self.session_is_host_admin(session)
    }

    /// True only when `session` holds a positively verified live `OwnerUserKey`
    /// or is the host's offline admin CLI session. Never inferred from the
    /// absence of a non-user key or from `privileged` (rc lifecycle) flags.
    /// `KernelDb::is_verified_owner_audit` additionally verifies live-person
    /// identity and `performer == requester`.
    pub fn session_may_audit_as_owner(&self, session: kaijutsu_types::SessionId) -> bool {
        self.session_holds_user_key(session) || self.session_is_host_admin(session)
    }

    /// Whether `principal` performs `ctx` itself; see
    /// [`crate::runtime::console_assist::own_seat`].
    pub fn own_seat(
        &self, ctx: kaijutsu_types::ContextId, principal: kaijutsu_types::PrincipalId,
    ) -> Result<crate::runtime::console_assist::OwnSeat, crate::runtime::console_assist::InputRefusal> {
        crate::runtime::console_assist::own_seat(&self.kernel_db().lock(), ctx, principal)
    }

    pub fn kernel_db(&self) -> &Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>> {
        &self.db
    }

    pub fn path_watcher(&self) -> &crate::path_watch::PathWatcher {
        &self.path_watcher
    }

    // ── Editor sessions ───────────────────────────────────────────────────

    /// Open an in-app vi session backed by an ephemeral scratch buffer that
    /// commits to a board post/reply/topic on `:w` / `:wq` / `ZZ` and drops
    /// the scratch document on close.
    pub(crate) async fn editor_open_board_signaled(
        &self,
        display_path: &str,
        initial_text: &str,
        target: crate::editor::BoardEditorTarget,
        caller: crate::kj::KjCaller,
        opener: Option<crate::editor::EditorOpener>,
    ) -> Result<(crate::editor::EditorSessionId, crate::editor::EditorState), String> {
        let scratch_doc = ContextId::new();
        let scratch_block = self
            .blocks()
            .create_document_with_block(
                scratch_doc,
                caller.inv.actor_id,
                kaijutsu_types::DocKind::File,
                None,
                kaijutsu_types::Role::User,
                kaijutsu_types::BlockKind::Text,
                initial_text.to_string(),
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Markdown,
            )
            .map_err(|e| format!("open board editor: {e}"))?;
        let editor_target = crate::editor::EditorTarget {
            context_id: scratch_doc,
            block_id: scratch_block,
        };
        let paths = [display_path.to_string()];
        let (id, state) = match self
            .editor_sessions
            .lock()
            .0
            .open(&paths, editor_target, self.blocks(), opener)
        {
            Ok(pair) => pair,
            Err(e) => {
                let _ = self.blocks().delete_document(scratch_doc);
                return Err(e);
            }
        };
        if opener.is_none() {
            // A context-less open has no opener to type for it: its caller does.
            self.editor_sessions.lock().0.set_owner(id, &[caller.inv.principal_id, caller.inv.actor_id])?;
        }
        self.board_editors.lock().insert(
            id,
            crate::editor::BoardEditorBinding {
                scratch_doc,
                scratch_block,
                target,
                caller,
            },
        );
        self.signal_open_editor(id, &state, opener.map(|o| o.principal))
            .await;
        Ok((id, state))
    }

    fn is_board_editor(&self, id: crate::editor::EditorSessionId) -> bool {
        self.board_editors.lock().contains_key(&id)
    }

    /// Commit a board-backed editor buffer's current text, updating the binding
    /// target on first publish so subsequent `:w` calls edit the created post
    /// instead of duplicating it.
    async fn flush_board_editor(
        &self,
        id: crate::editor::EditorSessionId,
        text: &str,
    ) -> Result<String, String> {
        let binding = self
            .board_editors
            .lock()
            .get(&id)
            .cloned()
            .ok_or_else(|| "board editor session missing binding".to_string())?;
        let (msg, next_target) = self.commit_board_editor_binding(&binding, text).await?;
        if let Some(next) = next_target
            && let Some(entry) = self.board_editors.lock().get_mut(&id)
        {
            entry.target = next;
        }
        Ok(msg)
    }

    /// A board commit failed as the session closed: reopen a session on the
    /// scratch document so the draft survives, and return `error` with the
    /// new session's id. When no session can open, the scratch document is
    /// kept and named instead.
    async fn keep_board_draft(
        &self,
        binding: crate::editor::BoardEditorBinding,
        display_path: &str,
        error: String,
    ) -> String {
        let scratch_doc = binding.scratch_doc;
        let editor_target = crate::editor::EditorTarget {
            context_id: scratch_doc,
            block_id: binding.scratch_block,
        };
        let opened = self.editor_sessions.lock().0.open(
            &[display_path.to_string()],
            editor_target,
            self.blocks(),
            None,
        );
        match opened {
            Ok((id, state)) => {
                // The reopened draft belongs to whoever opened the one that
                // just closed: its requester and its performer.
                let (requester, performer) = (binding.caller.inv.principal_id, binding.caller.inv.actor_id);
                if let Err(e) = self.editor_sessions.lock().0.set_owner(id, &[requester, performer]) {
                    return format!("{error}; the reopened draft could not be assigned an owner: {e}");
                }
                self.board_editors.lock().insert(id, binding);
                self.signal_open_editor(id, &state, Some(requester)).await;
                format!("{error}; the draft is kept open as vi session {}", id.as_u64())
            }
            Err(open_err) => format!(
                "{error}; the draft stays in document {} (could not reopen it: {open_err})",
                scratch_doc.to_hex()
            ),
        }
    }

    async fn commit_board_editor_binding(
        &self,
        binding: &crate::editor::BoardEditorBinding,
        text: &str,
    ) -> Result<(String, Option<crate::editor::BoardEditorTarget>), String> {
        use crate::editor::BoardEditorTarget;
        let dispatcher = self
            .broker
            .kj_dispatcher()
            .await
            .ok_or_else(|| "kj dispatcher is not registered".to_string())?;
        match &binding.target {
            BoardEditorTarget::EditPost { post_ref } => {
                match dispatcher.board_edit(post_ref, text, &binding.caller).await {
                    crate::kj::KjResult::Ok { message, .. } => Ok((message, None)),
                    crate::kj::KjResult::Err(e) => Err(e),
                    other => Err(other.message().to_string()),
                }
            }
            BoardEditorTarget::NewReply { topic_ref, to } => {
                match dispatcher
                    .board_reply(topic_ref, *to, text, &binding.caller)
                    .await
                {
                    crate::kj::KjResult::Ok { message, data, .. } => {
                        let next = data.as_ref().and_then(|d| {
                            if d.get("held").and_then(|v| v.as_bool()) == Some(true) {
                                let ask_id = d.get("ask_id")?.as_str()?.to_string();
                                Some(BoardEditorTarget::SubmittedForReview { ask_id })
                            } else {
                                let short = d.get("short_id")?.as_str()?;
                                let num = d.get("post_number")?.as_u64()?;
                                Some(BoardEditorTarget::EditPost {
                                    post_ref: format!("{short}#{num}"),
                                })
                            }
                        });
                        Ok((message, next))
                    }
                    crate::kj::KjResult::Err(e) => Err(e),
                    other => Err(other.message().to_string()),
                }
            }
            BoardEditorTarget::NewTopic {
                board_ref,
                title,
                tags,
            } => {
                match dispatcher
                    .board_post(board_ref, title, tags.clone(), text, &binding.caller)
                    .await
                {
                    crate::kj::KjResult::Ok { message, data, .. } => {
                        let next = data.as_ref().and_then(|d| {
                            if d.get("held").and_then(|v| v.as_bool()) == Some(true) {
                                let ask_id = d.get("ask_id")?.as_str()?.to_string();
                                Some(BoardEditorTarget::SubmittedForReview { ask_id })
                            } else {
                                let short = d.get("short_id")?.as_str()?;
                                Some(BoardEditorTarget::EditPost {
                                    post_ref: format!("{short}#1"),
                                })
                            }
                        });
                        Ok((message, next))
                    }
                    crate::kj::KjResult::Err(e) => Err(e),
                    other => Err(other.message().to_string()),
                }
            }
            BoardEditorTarget::NewNote { track, performer, opened, phrase_start, score } => {
                match dispatcher.board_add_note(Some(track), Some(performer), Some(*opened), *phrase_start, score.as_deref(), false, text, &binding.caller).await {
                    crate::kj::KjResult::Ok { message, data, .. } => {
                        let next = data.as_ref().and_then(|d| {
                            if d.get("held").and_then(|v| v.as_bool()) == Some(true) {
                                Some(BoardEditorTarget::SubmittedForReview { ask_id: d.get("ask_id")?.as_str()?.to_string() })
                            } else {
                                let short = d.get("short_id")?.as_str()?;
                                let num = d.get("post_number").and_then(|v| v.as_u64()).unwrap_or(1);
                                Some(BoardEditorTarget::EditNote { post_ref: format!("{short}#{num}"), track: track.clone(), opened: *opened, phrase_start: *phrase_start, score: score.clone() })
                            }
                        });
                        Ok((message, next))
                    }
                    crate::kj::KjResult::Err(e) => Err(e),
                    other => Err(other.message().to_string()),
                }
            }
            BoardEditorTarget::EditNote { post_ref, track, opened, phrase_start, score } => {
                let track = kaijutsu_types::TrackId::new(track).map_err(|e| e.to_string())?;
                let sent = self.track_timeline(&track).map(|t| t.lock().playhead().get())
                    .ok_or_else(|| format!("track '{}' has no live playhead", track.as_str()))?;
                let body = crate::editor::track_note_body(*opened, sent, *phrase_start, score.as_deref(), text);
                match dispatcher.board_edit(post_ref, &body, &binding.caller).await {
                    crate::kj::KjResult::Ok { message, .. } => Ok((message, None)),
                    crate::kj::KjResult::Err(e) => Err(e),
                    other => Err(other.message().to_string()),
                }
            }
            BoardEditorTarget::SubmittedForReview { ask_id } => Err(format!(
                "already submitted for review (ask '{ask_id}'); close with :q!"
            )),
        }
    }

    /// Open an editor session on `path` without recording an opener.
    pub async fn editor_open(
        &self,
        path: &str,
    ) -> Result<(crate::editor::EditorSessionId, crate::editor::EditorState), String> {
        self.editor_open_as(path, None).await
    }

    /// Record who may type into a session opened with no [`EditorOpener`].
    pub fn editor_set_owner(
        &self,
        id: crate::editor::EditorSessionId,
        typists: &[PrincipalId],
    ) -> Result<(), String> {
        self.editor_sessions.lock().0.set_owner(id, typists)
    }

    /// Open a headless editor session on `path` that only `owner` may type
    /// into: the wire `editorOpen`, which has no joined context to record as
    /// an [`EditorOpener`](crate::editor::EditorOpener).
    pub async fn editor_open_owned(
        &self,
        path: &str,
        owner: PrincipalId,
    ) -> Result<(crate::editor::EditorSessionId, crate::editor::EditorState), String> {
        let (id, state) = self.editor_open(path).await?;
        self.editor_sessions.lock().0.set_owner(id, &[owner])?;
        Ok((id, state))
    }

    /// Open an editor session on `path` with an optional opener for `fg`,
    /// pinning the file-cache entry for the session's lifetime.
    pub async fn editor_open_as(
        &self,
        path: &str,
        opener: Option<crate::editor::EditorOpener>,
    ) -> Result<(crate::editor::EditorSessionId, crate::editor::EditorState), String> {
        self.editor_open_list(&[path.to_string()], opener).await
    }

    /// Open an editor over `paths`, joining an existing session if the same
    /// opener principal already has one of those files open.
    pub async fn editor_open_list(
        &self,
        paths: &[String],
        opener: Option<crate::editor::EditorOpener>,
    ) -> Result<(crate::editor::EditorSessionId, crate::editor::EditorState), String> {
        let first = paths.first().ok_or_else(|| "open editor: no path given".to_string())?;
        if let Some(principal) = opener.map(|o| o.principal) {
            let joinable = self.editor_sessions.lock().0.find_joinable(principal, paths);
            if let Some((id, path)) = joinable {
                return self.editor_join(id, &path, paths).await;
            }
        }
        let blocks = self.blocks();
        let file_cache = self.file_cache().clone();
        // Resolve (the only async step) BEFORE taking the sync mutex, so the
        // `!Send` `EditorCore` never coexists with an await.
        let target = crate::editor::resolve_editor_target(first, &file_cache).await?;
        self.log_editor_read(first, &target, opener);
        let (id, mut state) = self.editor_sessions.lock().0.open(paths, target, blocks, opener)?;
        if let Err(e) = file_cache.pin(first, id.as_u64()) {
            // Unpinned, the entry could be evicted under the session: drop
            // the session nobody has typed in yet, and fail.
            let recovery = self.editor_sessions.lock().0.forget(id);
            if let Some(recovery) = recovery {
                self.delete_editor_recovery(recovery);
            }
            return Err(e);
        }
        if opener.is_some() {
            // A plain open of a path a recoverable list holds says so; the
            // new session then writes its own record.
            state.message = join_notes(
                state.message.take(),
                self.recovery_notice(paths, &opener.map(|o| vec![o.principal, o.performer]).unwrap_or_default()),
            );
            state.message = join_notes(state.message.take(), self.write_editor_recovery(id));
        }
        Ok((id, state))
    }

    /// The read event for an editor loading `path`'s buffer. The text is the
    /// buffer the editor will show, which is disk or the unsaved edit.
    fn log_editor_read(
        &self,
        path: &str,
        target: &crate::editor::EditorTarget,
        opener: Option<crate::editor::EditorOpener>,
    ) {
        if !crate::file_read_event::enabled() {
            return;
        }
        let Ok(Some(snapshot)) = self.blocks().get_block_snapshot(target.context_id, &target.block_id) else {
            return;
        };
        crate::file_read_event::emit(&crate::file_read_event::FileRead {
            route: crate::file_read_event::ReadRoute::EditorOpen,
            path,
            served: snapshot.content.as_bytes(),
            range: None,
            performer: opener.map(|o| o.performer),
            requester: opener.map(|o| o.principal),
            context: None,
            generation: None,
        });
    }

    /// Join an open session on `path`, appending the other `paths` to its
    /// argument list, and publish the moved state to its renderers.
    async fn editor_join(
        &self,
        id: crate::editor::EditorSessionId,
        path: &str,
        paths: &[String],
    ) -> Result<(crate::editor::EditorSessionId, crate::editor::EditorState), String> {
        let to = kaijutsu_editor::ArgMove::Edit(path.to_string());
        let message = self
            .editor_move(id, &to, true)
            .await?
            .map_err(|e| format!("open editor: cannot join session {}: {e}", id.as_u64()))?;
        self.editor_sessions.lock().0.append(id, paths)?;
        let who = self.editor_sessions.lock().0.session_typists(id);
        let message = join_notes(message, self.recovery_notice(paths, &who));
        let message = join_notes(message, self.write_editor_recovery(id));
        let state = self.publish_current_editor_state(id, message)?;
        Ok((id, state))
    }

    /// Move a session through its argument list. Outer `Err` is a session/IO
    /// failure; inner `Err` is a status-line refusal (e.g. dirty buffer without `!`).
    async fn editor_move(
        &self,
        id: crate::editor::EditorSessionId,
        to: &kaijutsu_editor::ArgMove,
        force: bool,
    ) -> Result<Result<Option<String>, String>, String> {
        use crate::editor::{LoadStep, MoveStep};
        let step = self.editor_sessions.lock().0.begin_move(id, to, force)?;
        let path = match step {
            MoveStep::Refused(msg) => return Ok(Err(msg)),
            MoveStep::Moved => return Ok(Ok(None)),
            MoveStep::Load { path } => path,
        };
        let file_cache = self.file_cache().clone();
        let target = match crate::editor::resolve_editor_target(&path, &file_cache).await {
            Ok(target) => target,
            Err(e) => return Ok(Err(e)),
        };
        // A move names no opener, so this read has no identity.
        self.log_editor_read(&path, &target, None);
        // A file a recovery brought back loads against its disk text when it
        // has a swap: the buffer is the swap's text, unsaved.
        let recovering = self.editor_sessions.lock().0.is_recovering(id, &path);
        let swapped = recovering
            && self
                .db
                .lock()
                .get_dirty_file_buffer(&path)
                .map_err(|e| format!("cannot read the swap marker of {path}: {e}"))?
                .is_some();
        let disk_text = if swapped {
            match file_cache.read_disk_text(&path).await {
                Ok(text) => Some(text),
                Err(e) => return Ok(Err(e)),
            }
        } else {
            None
        };
        file_cache.pin(&path, id.as_u64())?;
        let loaded = self
            .editor_sessions
            .lock()
            .0
            .finish_load_over(id, &path, target, force, self.blocks(), disk_text.as_deref());
        match loaded {
            Ok(LoadStep::Loaded { message }) => {
                if swapped {
                    file_cache.acknowledge_swap(&path);
                }
                Ok(Ok(message))
            }
            Ok(LoadStep::AlreadyLoaded) => {
                file_cache.unpin(&path, id.as_u64());
                Ok(Ok(None))
            }
            Ok(LoadStep::Refused(msg)) => {
                file_cache.unpin(&path, id.as_u64());
                Ok(Err(msg))
            }
            Err(e) => {
                file_cache.unpin(&path, id.as_u64());
                Err(e)
            }
        }
    }

    /// Feed keys to an open session with no owner check: a test entry. The
    /// client-facing ingresses ([`editor_keys_reply`](Self::editor_keys_reply),
    /// `kj vi keys`) refuse anyone but the session's typists. Unrestricted
    /// (`can_write: true`).
    #[cfg(test)]
    pub async fn editor_keys(
        &self,
        id: crate::editor::EditorSessionId,
        keys: &str,
        actor: PrincipalId,
    ) -> Result<crate::editor::EditorState, String> {
        Ok(self.editor_keys_run(id, keys, actor, true).await?.state)
    }

    /// Key ingress for the `editorKeys` RPC: only the session's opener may type
    /// into it ([`require_editor_opener`](Self::require_editor_opener)), and
    /// `can_write` (`Capability::Editor` or verified user key) plus live
    /// `ConfigReach` are enforced BEFORE mutating the shared
    /// `FileDocumentCache` buffer. Also returns the latest yank in the batch.
    pub async fn editor_keys_reply(
        &self,
        id: crate::editor::EditorSessionId,
        keys: &str,
        actor: PrincipalId,
    ) -> Result<EditorKeysReply, String> {
        self.editor_keys_guarded(id, keys, actor, true, None).await
    }

    /// Key ingress enforcing `require_editor_opener`, `can_write`, and
    /// `ConfigReach` (plus optional `cap_refusal` when the caller lacks
    /// `Capability::Editor`) BEFORE mutating shared `FileDocumentCache` buffers.
    pub async fn editor_keys_guarded(
        &self,
        id: crate::editor::EditorSessionId,
        keys: &str,
        actor: PrincipalId,
        can_write: bool,
        cap_refusal: Option<&str>,
    ) -> Result<EditorKeysReply, String> {
        self.require_editor_opener(id, actor)?;
        self.editor_keys_run_guarded(id, keys, actor, can_write, cap_refusal).await
    }

    /// Key ingress for `kj vi keys`: the opener check, then the batch gated by
    /// `can_write` (`Capability::Editor`) and live `ConfigReach`. Refuses
    /// mutating shared `FileDocumentCache` buffers before any edit lands.
    pub(crate) async fn editor_keys_checked(
        &self,
        id: crate::editor::EditorSessionId,
        keys: &str,
        actor: PrincipalId,
        can_write: bool,
    ) -> Result<EditorKeysReply, String> {
        self.require_editor_opener(id, actor)?;
        let cap_refusal = (!can_write).then_some(crate::editor::WRITE_CAPABILITY_REFUSED);
        self.editor_keys_run_guarded(id, keys, actor, can_write, cap_refusal).await
    }

    /// Refuse `actor` unless it opened session `id`: the opener's requester or
    /// performer, or an owner a headless open recorded. Both client ingresses
    /// (keys and paste, over RPC and `kj vi`) call this, so a player in another
    /// context, an agent included, cannot drive someone else's editor. A
    /// headless session nobody owns takes input from no one. The save and quit
    /// ingresses (`kj vi save`/`quit`, `editorSave`/`editorQuit`) call it too:
    /// a stranger could otherwise flush or roll back someone else's buffer.
    pub fn require_editor_opener(
        &self,
        id: crate::editor::EditorSessionId,
        actor: PrincipalId,
    ) -> Result<(), String> {
        let typists = self.editor_sessions.lock().0.session_typists(id);
        if typists.contains(&actor) {
            return Ok(());
        }
        // `no_session` for an unknown id.
        self.editor_sessions.lock().0.state(id)?;
        if typists.is_empty() {
            Err(format!(
                "editor session {} has no opener — only its opener can type into it",
                id.as_u64()
            ))
        } else {
            Err(format!("editor session {}: only its opener can type into it", id.as_u64()))
        }
    }

    /// The batch loop behind every key entry, after any owner check.
    #[cfg(test)]
    async fn editor_keys_run(
        &self,
        id: crate::editor::EditorSessionId,
        keys: &str,
        actor: PrincipalId,
        can_write: bool,
    ) -> Result<EditorKeysReply, String> {
        self.editor_keys_run_guarded(id, keys, actor, can_write, None).await
    }

    async fn editor_keys_run_guarded(
        &self,
        id: crate::editor::EditorSessionId,
        keys: &str,
        actor: PrincipalId,
        can_write: bool,
        cap_refusal: Option<&str>,
    ) -> Result<EditorKeysReply, String> {
        // Split at kernel-handled intents (`:` lines, `ZZ`, `ZQ`), acting on
        // each before running trailing keys in the resulting buffer.
        let mut input = crate::editor::BatchInput::Keys(keys);
        let mut message = None;
        let mut yank = None;
        loop {
            // Recompute `/config` reach per iteration so in-batch `:n`/`:N`/
            // `:first`/`:last` moves cannot inherit the previous file's allowance.
            let config_refusal = self.editor_current_config_refusal(id).await;
            let buffer_edit_refusal = cap_refusal.map(str::to_owned).or(config_refusal);
            let effective_write = can_write && buffer_edit_refusal.is_none();
            match self.editor_batch_guarded(id, input, actor, effective_write, buffer_edit_refusal.as_deref()).await? {
                EditorBatchEnd::Closed(state, closing_yank) => {
                    return Ok(EditorKeysReply { state, yank: closing_yank.or(yank) });
                }
                EditorBatchEnd::Open { message: batch_message, go, rest, yank: batch_yank } => {
                    if batch_yank.is_some() {
                        yank = batch_yank;
                    }
                    if batch_message.is_some() {
                        message = batch_message;
                    }
                    if let Some((to, force)) = go {
                        let mut moved = true;
                        match self.editor_move(id, &to, force).await? {
                            Ok(None) => {}
                            Ok(Some(notice)) => message = Some(notice),
                            Err(notice) => {
                                message = Some(notice);
                                moved = false;
                            }
                        }
                        if moved {
                            // The move changed the index and the list, and the
                            // cursor of the buffer it left is final.
                            message = join_notes(message, self.write_editor_recovery(id));
                        }
                    }
                    match rest {
                        Some(rest) => input = crate::editor::BatchInput::Pending(rest),
                        None => break,
                    }
                }
            }
        }
        let state = self.publish_current_editor_state(id, message)?;
        Ok(EditorKeysReply { state, yank })
    }

    /// One key batch of [`editor_keys_run`](Self::editor_keys_run):
    /// feed it, mark the swap row, flush a write, and close.
    async fn editor_batch_guarded(
        &self,
        id: crate::editor::EditorSessionId,
        input: crate::editor::BatchInput<'_>,
        actor: PrincipalId,
        can_write: bool,
        buffer_edit_refusal: Option<&str>,
    ) -> Result<EditorBatchEnd, String> {
        let blocks = self.blocks();
        let (outcome, register_error, typists, recorded) = {
            let mut sessions = self.editor_sessions.lock();
            // Before the batch: a closing batch removes the session.
            let typists = sessions.0.session_typists(id);
            let recorded = sessions.0.config_reach(id);
            let mut outcome = sessions.0.batch_guarded(id, input, blocks, actor, can_write, buffer_edit_refusal)?;
            let register_batch = match &mut outcome {
                crate::editor::KeysOutcome::Updated(u) | crate::editor::KeysOutcome::Closed(u) => {
                    std::mem::take(&mut u.registers)
                }
            };
            let register_error = self.commit_batch_registers(&mut sessions.0, actor, register_batch);
            (outcome, register_error, typists, recorded)
        };

        // Do not invalidate `file_cache`: editor edits go through it, so invalidation would discard unflushed work.
        match outcome {
            crate::editor::KeysOutcome::Updated(update) => {
                let fp = update.path.as_str();
                let mut message = join_notes(update.state.message.clone(), register_error);
                let mut go = update.go;
                let is_board = self.is_board_editor(id);
                if !is_board {
                    self.editor_mark_edited(fp).map_err(|e| format!("editor keys: {e}"))?;
                }
                if update.saved {
                    if is_board {
                        let text = self.editor_sessions.lock().0.state(id)?.text;
                        match self.flush_board_editor(id, &text).await {
                            Ok(saved_msg) => {
                                self.editor_sessions.lock().0.save_at(id, update.buffer)?;
                                message = join_notes(message, Some(saved_msg));
                            }
                            Err(e) => {
                                message = Some(e);
                                go = None;
                            }
                        }
                    } else if let Some(refused) = self.editor_config_refusal(id, fp).await {
                        message = Some(refused);
                        go = None;
                    } else if let Err(e) = self.file_cache.flush_one_guarded(fp, update.forced).await {
                        message = Some(flush_error_message(fp, &e, self.id()));
                        go = None;
                    } else {
                        self.editor_sessions.lock().0.save_at(id, update.buffer)?;
                        message = join_notes(message, self.write_editor_recovery(id));
                    }
                }
                Ok(EditorBatchEnd::Open { message, go, rest: update.rest, yank: update.yank })
            }
            crate::editor::KeysOutcome::Closed(update) => {
                let board_binding = self.board_editors.lock().remove(&id);
                if let Some(binding) = board_binding {
                    let flush_err = if update.saved {
                        self.commit_board_editor_binding(&binding, &update.state.text)
                            .await
                            .err()
                    } else {
                        None
                    };
                    self.editor_flows.publish(crate::flows::EditorFlow::Closed {
                        session_id: id.as_u64(),
                        typists: typists.clone(),
                    });
                    return match flush_err {
                        Some(e) => Err(self.keep_board_draft(binding, &update.path, e).await),
                        None => {
                            let _ = self.blocks().delete_document(binding.scratch_doc);
                            let mut state = update.state;
                            state.message = join_notes(state.message.take(), register_error);
                            Ok(EditorBatchEnd::Closed(state, update.yank))
                        }
                    };
                }
                // Session is already closed; mark before the flush so swap recovery tracks the
                // text if the flush fails or is skipped.
                let fp = update.path.as_str();
                let mark_err = self
                    .mark_closed_files(&update.quit)
                    .err()
                    .map(|e| format!("editor keys: before close: {e}"));
                let refused = if mark_err.is_none() && update.saved {
                    self.config_refusal_for(recorded.clone(), &typists, fp).await
                } else {
                    None
                };
                let flush_err = if refused.is_some() {
                    refused
                } else if mark_err.is_none()
                    && update.saved
                    && let Err(e) = self.file_cache.flush_one_guarded(fp, update.forced).await
                {
                    Some(flush_error_message(fp, &e, self.id()))
                } else {
                    None
                };
                let settle_err = if mark_err.is_none() {
                    self.editor_settle_rolled_back(&update.quit.rolled_back).await.err()
                } else {
                    None
                };
                // The session is gone either way — release the pins taken
                // when each file loaded (`editor_open_list`, `editor_move`)
                // so eviction can reclaim the entries.
                for path in &update.quit.loaded {
                    self.file_cache.unpin(path, id.as_u64());
                }
                self.editor_flows.publish(crate::flows::EditorFlow::Closed {
                    session_id: id.as_u64(),
                    typists,
                });
                // Any close deletes the session's recovery record.
                let recovery_error = update.quit.recovery.and_then(|rid| self.delete_editor_recovery(rid));
                match mark_err.or(flush_err).or(settle_err) {
                    Some(e) => Err(e),
                    None => {
                        let mut state = update.state;
                        state.message = join_notes(state.message.take(), recovery_error);
                        state.message = join_notes(state.message.take(), register_error);
                        Ok(EditorBatchEnd::Closed(state, update.yank))
                    }
                }
            }
        }
    }

    /// Paste ingress (`editorInsert`, `kj vi insert`): the opener check
    /// ([`require_editor_opener`](Self::require_editor_opener)), then the
    /// insert.
    pub fn editor_insert(
        &self,
        id: crate::editor::EditorSessionId,
        text: &str,
        actor: PrincipalId,
    ) -> Result<crate::editor::EditorState, String> {
        self.require_editor_opener(id, actor)?;
        self.editor_insert_run(id, text, actor)
    }

    /// Async paste ingress enforcing `require_editor_opener`, optional
    /// `Capability::Editor` refusal, and live `ConfigReach` BEFORE mutating
    /// shared `FileDocumentCache` buffers.
    pub async fn editor_insert_guarded(
        &self,
        id: crate::editor::EditorSessionId,
        text: &str,
        actor: PrincipalId,
        cap_refusal: Option<&str>,
    ) -> Result<crate::editor::EditorState, String> {
        self.require_editor_opener(id, actor)?;
        if let Some(reason) = cap_refusal {
            return Err(reason.to_string());
        }
        if let Some(refused) = self.editor_current_config_refusal(id).await {
            return Err(refused);
        }
        self.editor_insert_run(id, text, actor)
    }

    /// Current file's `/config` refusal for editor session `id`, if any.
    async fn editor_current_config_refusal(&self, id: crate::editor::EditorSessionId) -> Option<String> {
        if self.is_board_editor(id) {
            return None;
        }
        let fp = self.editor_sessions.lock().0.session_path(id)?;
        self.editor_config_refusal(id, &fp).await
    }

    /// [`editor_insert`](Self::editor_insert) with no owner check, for tests.
    #[cfg(test)]
    pub fn editor_insert_unchecked(
        &self,
        id: crate::editor::EditorSessionId,
        text: &str,
        actor: PrincipalId,
    ) -> Result<crate::editor::EditorState, String> {
        self.editor_insert_run(id, text, actor)
    }

    /// Insert `text` at the session's cursor (for alternate-screen paste) and
    /// mirror to the block, after any owner check.
    fn editor_insert_run(
        &self,
        id: crate::editor::EditorSessionId,
        text: &str,
        actor: PrincipalId,
    ) -> Result<crate::editor::EditorState, String> {
        let blocks = self.blocks();
        let mut sessions = self.editor_sessions.lock();
        let file_path = sessions.0.session_path(id);
        let state = sessions.0.insert_at_cursor(id, text, blocks, actor)?;
        drop(sessions);
        if !self.is_board_editor(id)
            && let Some(fp) = file_path.as_deref()
        {
            self.editor_mark_edited(fp).map_err(|e| format!("editor insert: {e}"))?;
        }
        let state = self.publish_current_editor_state(id, state.message)?;
        Ok(state)
    }

    /// Mark `path` dirty if its buffer holds text disk does not. A save asks
    /// too: it can land between another caller's edit and that edit's mark,
    /// and a flush of an unmarked buffer writes nothing.
    fn editor_mark_edited(&self, path: &str) -> Result<(), String> {
        if self.file_cache.needs_mark(path)? {
            self.file_cache
                .mark_dirty(path)
                .map_err(|e| format!("failed to mark {path} dirty: {e}"))?;
        }
        Ok(())
    }

    /// Mark what a closed session leaves unsaved, before its pins are
    /// released: every loaded file whose buffer holds text disk does not. That
    /// covers a file the close is about to flush, one it rolled back past what
    /// disk holds, and one `quit` detached from without a rollback, where the
    /// closing batch's own edit stays on the block. A buffer equal to disk gets
    /// no marker, which a refused flush would leave behind as a swap. A failure
    /// does not stop the remaining marks; the first one is returned.
    fn mark_closed_files(&self, quit: &crate::editor::QuitReport) -> Result<(), String> {
        let mut result = Ok(());
        for path in &quit.loaded {
            result = result.and(self.editor_mark_edited(path));
        }
        result
    }

    /// Current state of an open session, whoever asks. Test inspection only:
    /// callers acting for someone use [`Self::editor_state_for`].
    #[cfg(test)]
    pub fn editor_state(
        &self,
        id: crate::editor::EditorSessionId,
    ) -> Result<crate::editor::EditorState, String> {
        self.editor_sessions.lock().0.state(id)
    }

    /// Current state of an open session, for `actor`, one of its typists. A
    /// session's text reaches only the people who type into it.
    pub fn editor_state_for(
        &self,
        id: crate::editor::EditorSessionId,
        actor: PrincipalId,
    ) -> Result<crate::editor::EditorState, String> {
        self.require_editor_opener(id, actor)?;
        self.editor_sessions.lock().0.state(id)
    }

    /// A census of every open editor session. Test inspection only: `kj vi
    /// list` uses [`Self::editor_list_for`].
    #[cfg(test)]
    pub fn editor_list(&self) -> Vec<crate::editor::EditorSessionInfo> {
        self.editor_sessions.lock().0.list()
    }

    /// The open editor sessions `actor` types into — `kj vi list`'s data
    /// source. Another person's sessions, paths included, are not shown.
    pub fn editor_list_for(&self, actor: PrincipalId) -> Vec<crate::editor::EditorSessionInfo> {
        let sessions = self.editor_sessions.lock();
        sessions
            .0
            .list()
            .into_iter()
            .filter(|s| {
                sessions
                    .0
                    .session_typists(crate::editor::EditorSessionId::from_u64(s.session))
                    .contains(&actor)
            })
            .collect()
    }

    /// Flush the current editor buffer to disk (W12-guarded, unforced) and
    /// advance the checkpoint on success. Keeps the session open on failure.
    pub async fn editor_save(
        &self,
        id: crate::editor::EditorSessionId,
    ) -> Result<crate::editor::EditorState, String> {
        // Snapshot the current file before awaiting flush.
        let (fp, index) = self.editor_sessions.lock().0.current_file(id)?;
        let message = if self.is_board_editor(id) {
            let text = self.editor_sessions.lock().0.state(id)?.text;
            match self.flush_board_editor(id, &text).await {
                Ok(saved_msg) => {
                    self.editor_sessions.lock().0.save_at(id, index)?;
                    Some(saved_msg)
                }
                Err(e) => Some(e),
            }
        } else if let Some(refused) = self.editor_config_refusal(id, &fp).await {
            Some(refused)
        } else if let Err(e) = self.editor_mark_edited(&fp) {
            Some(e)
        } else if let Err(e) = self.file_cache.flush_one_guarded(&fp, false).await {
            Some(flush_error_message(&fp, &e, self.id()))
        } else {
            self.editor_sessions.lock().0.save_at(id, index)?;
            self.write_editor_recovery(id)
        };
        self.publish_current_editor_state(id, message)
    }

    /// The refusal for saving `path` from editor session `id`, when it lands
    /// in a `/config` tree outside the reach of any of the session's typists
    /// (`vfs::config_writes`). A save writes for everyone who opened it.
    async fn editor_config_refusal(&self, id: crate::editor::EditorSessionId, path: &str) -> Option<String> {
        let (recorded, typists) = {
            let sessions = self.editor_sessions.lock();
            (sessions.0.config_reach(id), sessions.0.session_typists(id))
        };
        self.config_refusal_for(recorded, &typists, path).await
    }

    /// A session opened over the wire meets the reach recorded for its
    /// connection ([`Self::editor_set_config_writes`]); any other meets each
    /// typist's character.
    async fn config_refusal_for(
        &self, recorded: Option<crate::editor::ConfigReach>, typists: &[PrincipalId], path: &str,
    ) -> Option<String> {
        let reaches = match recorded {
            Some(reach) => vec![reach()],
            None => typists.iter().map(|typist| self.kernel_db().lock().config_writes_for(*typist)).collect(),
        };
        for writes in reaches {
            if let Err(e) = writes.check(&self.vfs, Path::new(path), crate::vfs::Reach::Follow).await {
                return Some(e.to_string());
            }
        }
        None
    }

    /// Record how to ask the `/config` reach of the connection that opened
    /// session `id` over the wire; each save meets that reach as it is then.
    pub fn editor_set_config_writes(
        &self, id: crate::editor::EditorSessionId, reach: crate::editor::ConfigReach,
    ) -> Result<(), String> {
        self.editor_sessions.lock().0.set_config_writes(id, reach)
    }

    /// Roll loaded files back to their checkpoints, close the session, and mark
    /// any content-changing rollbacks dirty in `file_cache` so they stay tracked.
    pub fn editor_quit(
        &self,
        id: crate::editor::EditorSessionId,
        actor: PrincipalId,
    ) -> Result<crate::editor::QuitReport, String> {
        let (mut report, typists) = {
            let mut sessions = self.editor_sessions.lock();
            let typists = sessions.0.session_typists(id);
            (sessions.0.quit(id, self.blocks(), actor)?, typists)
        };
        if let Some(binding) = self.board_editors.lock().remove(&id) {
            let _ = self.blocks().delete_document(binding.scratch_doc);
            report.rolled_back.clear();
            self.editor_flows.publish(crate::flows::EditorFlow::Closed {
                session_id: id.as_u64(),
                typists,
            });
            return Ok(report);
        }
        // Any close deletes the session's recovery record.
        report.recovery_error = report.recovery.and_then(|rid| self.delete_editor_recovery(rid));
        let mark_err = self.mark_closed_files(&report).err().map(|e| format!("editor quit: {e}"));
        // Release pins taken when each file loaded.
        for fp in &report.loaded {
            self.file_cache.unpin(fp, id.as_u64());
        }
        self.editor_flows.publish(crate::flows::EditorFlow::Closed {
            session_id: id.as_u64(),
            typists,
        });
        match mark_err {
            Some(e) => Err(e),
            None => Ok(report),
        }
    }

    /// Close a session and settle rolled-back files whose text still matches disk.
    pub async fn editor_close(
        &self,
        id: crate::editor::EditorSessionId,
        actor: PrincipalId,
    ) -> Result<crate::editor::QuitReport, String> {
        let report = self.editor_quit(id, actor)?;
        self.editor_settle_rolled_back(&report.rolled_back).await?;
        Ok(report)
    }

    /// Clear swap markers on rolled-back paths whose text equals disk; leave
    /// differing files dirty as recoverable swaps.
    pub async fn editor_settle_rolled_back(&self, paths: &[String]) -> Result<(), String> {
        for path in paths {
            self.file_cache
                .settle_if_disk_matches(path)
                .await
                .map_err(|e| format!("editor quit: rollback landed but {e}"))?;
        }
        Ok(())
    }

    /// Bring the [`FileDocumentCache`] buffer of a config path up to date
    /// after an out-of-band VFS write (e.g. `kj rc add/rm`, `kj config
    /// reset`). A buffer with unsaved text is kept and reported as the error
    /// ([`FileDocumentCache::refresh_after_direct_write`]).
    pub async fn invalidate_config_file_cache(&self, path: &str) -> Result<(), String> {
        if kaijutsu_types::paths::is_config_doc_root(path)
            && let Err(e) = self.file_cache.refresh_after_direct_write(path).await
        {
            tracing::warn!("the file cache does not follow the write to {path}: {e}");
            return Err(e);
        }
        Ok(())
    }

    /// Publish a session's state under the sessions lock so publication order
    /// matches state order.
    fn publish_current_editor_state(
        &self,
        id: crate::editor::EditorSessionId,
        message: Option<String>,
    ) -> Result<crate::editor::EditorState, String> {
        let mut sessions = self.editor_sessions.lock();
        let mut state = sessions.0.state(id)?;
        state.message = message;
        self.editor_flows
            .publish(crate::flows::EditorFlow::StateChanged {
                session_id: id.as_u64(),
                state: state.clone(),
                typists: sessions.0.session_typists(id),
            });
        Ok(state)
    }

    /// Reconcile open editor sessions after an external edit to `block_id`
    /// and push updated states for any sessions that changed.
    pub fn editor_reconcile_block(
        &self,
        context_id: kaijutsu_types::ContextId,
        block_id: kaijutsu_types::BlockId,
    ) {
        let mut sessions = self.editor_sessions.lock();
        let changed = sessions.0.reconcile_block(context_id, block_id, self.blocks());
        for (id, state) in &changed {
            self.editor_flows
                .publish(crate::flows::EditorFlow::StateChanged {
                    session_id: id.as_u64(),
                    state: state.clone(),
                    typists: sessions.0.session_typists(*id),
                });
        }
    }

    /// Mount a filesystem at `path`. Returns false if the mount table is frozen.
    pub async fn mount(
        &self,
        path: impl Into<std::path::PathBuf>,
        fs: impl VfsOps + 'static,
    ) -> bool {
        self.vfs.mount(path, fs).await
    }

    /// Mount an `Arc`-wrapped filesystem at `path`. Returns false if frozen.
    pub async fn mount_arc(
        &self,
        path: impl Into<std::path::PathBuf>,
        fs: Arc<dyn VfsOps>,
    ) -> bool {
        self.vfs.mount_arc(path, fs).await
    }

    pub fn freeze_mounts(&self) {
        self.vfs.freeze();
    }

    // LLM Providers

    pub async fn register_llm(&self, name: impl Into<String>, provider: Arc<Provider>) {
        self.llm.write().await.register(name, provider);
    }

    pub fn llm(&self) -> &RwLock<LlmRegistry> {
        &self.llm
    }

    pub async fn list_llm_providers(&self) -> Vec<String> {
        self.llm
            .read()
            .await
            .list()
            .into_iter()
            .map(|s| s.to_string())
            .collect()
    }

    // Peers (roster presence)

    /// Registry of attached `driver/<ctx>` sidecars.
    pub fn sidecars(&self) -> &Arc<crate::runtime::sidecar::SidecarRegistry> {
        &self.sidecars
    }

    pub async fn attach_peer(&self, config: PeerConfig) -> Result<PeerInfo, PeerError> {
        if let Some(rest) = config.nick.strip_prefix(crate::peers::DRIVER_NICK_PREFIX) {
            let invalid = |reason: String| PeerError::InvalidDriverTarget {
                nick: config.nick.clone(),
                reason,
            };
            if rest.len() != 32 || !rest.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid(
                    "expected driver/<full-32-hex-context-id>".to_string(),
                ));
            }
            let context_id = ContextId::parse(rest)
                .map_err(|e| invalid(format!("invalid context id: {e}")))?;
            let Some(principal) = config.principal else {
                return Err(invalid("an authenticated principal is required".to_string()));
            };
            {
                let db = self.kernel_db().lock();
                let row = db
                    .get_context(context_id)
                    .map_err(|e| invalid(format!("could not read context: {e}")))?
                    .ok_or_else(|| invalid("context not found".to_string()))?;
                if row.is_archived()
                    || row.context_state != kaijutsu_types::ContextState::Live
                    || row.concluded_at.is_some()
                {
                    return Err(invalid("context must be live and not archived".to_string()));
                }
                match db.context_placement(context_id) {
                    Ok(crate::kernel_db::ContextPlacement::Client) => {}
                    Ok(crate::kernel_db::ContextPlacement::Kernel) => {
                        return Err(invalid("context placement must be client".to_string()));
                    }
                    Err(e) => {
                        return Err(invalid(format!("could not read context placement: {e}")));
                    }
                }
                let authorized = crate::runtime::console_assist::own_seat(&db, context_id, principal).is_ok()
                    || (matches!(db.live_lineage_root(context_id), Ok(Some(root)) if root == principal)
                        && matches!(
                            db.get_character(principal),
                            Ok(Some(sheet)) if sheet.root && sheet.retired_at.is_none()
                        ));
                if !authorized {
                    return Err(invalid(
                        "principal must perform this context or be its live lineage root".to_string(),
                    ));
                }
            }
            let key = peer_key(&config.nick, &config.instance);
            let mut peers = self.peers.write();
            self.sidecars.check_can_attach(context_id, &key)?;
            let info = peers.attach(config)?;
            self.sidecars.register(context_id, key, info.attach_id, principal)?;
            return Ok(info);
        }
        self.peers.write().attach(config)
    }

    /// Ask `submitter`'s editor subscriptions to take the screen for `session`.
    ///
    /// Published on the editor feed with the opener's principal; the server
    /// delivers it only to subscriptions whose connection principal matches.
    /// There is no fallback: with no opener nobody is signalled (the session
    /// stays open; `kj vi keys` drives it), and an opener with no subscribed
    /// renderer simply has none to pop.
    pub async fn signal_open_editor(
        &self,
        session: crate::editor::EditorSessionId,
        state: &crate::editor::EditorState,
        submitter: Option<kaijutsu_types::PrincipalId>,
    ) {
        let Some(principal) = submitter else {
            tracing::warn!(
                "open_editor: session {} has no opener to signal; drive it with \
                 `kj vi keys '{0}' …`",
                session.as_u64()
            );
            return;
        };
        self.editor_flows.publish(crate::flows::EditorFlow::OpenRequested {
            principal,
            session_id: session.as_u64(),
            state: state.clone(),
        });
    }

    /// Open `paths` and signal the opener's renderers to display the session.
    pub async fn editor_open_signaled(
        &self,
        paths: &[String],
        opener: Option<crate::editor::EditorOpener>,
    ) -> Result<(crate::editor::EditorSessionId, crate::editor::EditorState), String> {
        let submitter = opener.map(|o| o.principal);
        let (id, state) = self.editor_open_list(paths, opener).await?;
        self.signal_open_editor(id, &state, submitter).await;
        Ok((id, state))
    }

    /// Return the submitter's most recent open editor session (id and path), if any.
    pub fn most_recent_editor(
        &self,
        submitter: kaijutsu_types::PrincipalId,
    ) -> Option<(crate::editor::EditorSessionId, String)> {
        let sessions = self.editor_sessions.lock();
        sessions.0.latest_session_for(submitter)
    }

    /// Re-foreground the submitter's most recent editor session. A principal
    /// that owns none gets an error, never another principal's session.
    pub async fn resume_editor(
        &self,
        submitter: Option<kaijutsu_types::PrincipalId>,
    ) -> Result<(crate::editor::EditorSessionId, crate::editor::EditorState), String> {
        let (id, state) = {
            let mut sessions = self.editor_sessions.lock();
            let found = submitter.and_then(|p| sessions.0.latest_session_for(p));
            let (id, _) = found.ok_or_else(|| "fg: no editor session".to_string())?;
            let state = sessions.0.state(id)?;
            (id, state)
        };
        self.signal_open_editor(id, &state, submitter).await;
        Ok((id, state))
    }

    /// Detach every peer `principal` holds under `nick`; refused when another
    /// principal holds it.
    pub async fn detach_peer(
        &self,
        nick: &str,
        principal: kaijutsu_types::PrincipalId,
    ) -> Result<Vec<PeerInfo>, PeerError> {
        let (removed, orphaned) = {
            let mut peers = self.peers.write();
            let removed = peers.detach_owned(nick, principal)?;
            let orphaned: Vec<_> = removed
                .iter()
                .flat_map(|info| {
                    let key = peer_key(&info.nick, &info.instance);
                    self.sidecars.on_peer_detached(&key, info.attach_id)
                })
                .collect();
            (removed, orphaned)
        };
        for turn in orphaned {
            turn.report_disconnect();
        }
        Ok(removed)
    }

    /// Detach a peer synchronously if it still carries `attach_id` (safe in `Drop`).
    pub fn detach_peer_attachment(&self, key: &str, attach_id: u64) -> bool {
        let (removed, orphaned) = {
            let mut peers = self.peers.write();
            let removed = peers.detach_attachment(key, attach_id);
            let orphaned = if removed {
                self.sidecars.on_peer_detached(key, attach_id)
            } else {
                Vec::new()
            };
            (removed, orphaned)
        };
        for turn in orphaned {
            turn.report_disconnect();
        }
        removed
    }

    pub async fn list_peers(&self) -> Vec<PeerInfo> {
        self.peers
            .read()
            .list()
            .into_iter()
            .cloned()
            .collect()
    }

    /// Sync peer registry lock: never await while held.
    pub fn peers(&self) -> &parking_lot::RwLock<PeerRegistry> {
        &self.peers
    }

    /// Attach an audio node: its roster entry (the one place an `audio/` nick
    /// may be held) and its request channel. The newest attach of a node by
    /// the same principal displaces older instances. The caller has checked
    /// that `principal` is the character named `node`.
    pub fn attach_audio_node(
        &self,
        node: &str,
        instance: &str,
        principal: PrincipalId,
        sender: tokio::sync::mpsc::Sender<crate::audio_nodes::AudioRequest>,
    ) -> Result<(PeerInfo, crate::audio_nodes::AudioNodeInfo), String> {
        // Both registries change in one critical section (audio_nodes, then
        // peers, the only order either is nested in): two attaches of the
        // same instance must not interleave, or the roster would keep one
        // attach's token and the node the other's, and either connection's
        // teardown would leave a node without presence or presence without
        // a node.
        let mut audio = self.audio_nodes.write();
        let mut peers = self.peers.write();
        let presence = peers
            .attach_audio_presence(PeerConfig {
                nick: node.to_string(),
                instance: instance.to_string(),
                principal: Some(principal),
            })
            .map_err(|e| e.to_string())?;
        let info = match audio.attach(node, instance, principal, sender) {
            Ok(info) => info,
            Err(e) => {
                peers.detach_attachment(&peer_key(node, instance), presence.attach_id);
                return Err(e.to_string());
            }
        };
        for old in audio.displace_siblings(&info) {
            peers.detach_instance(node, &old.instance);
        }
        Ok((presence, info))
    }

    /// The audio-node registry. Sync lock: never await while held.
    pub fn audio_nodes(&self) -> &parking_lot::RwLock<AudioNodeRegistry> {
        &self.audio_nodes
    }

    /// The attached XR headset registry. Sync lock: never await while held.
    pub fn xr_registry(&self) -> &parking_lot::RwLock<XrRegistry> {
        &self.xr_registry
    }

    /// The attached interactive surface registry. Sync lock: never await while held.
    pub fn surface_registry(&self) -> &parking_lot::RwLock<SurfaceRegistry> {
        &self.surface_registry
    }

    /// Detach an audio node synchronously if it still carries `attach_id`
    /// (safe in `Drop`).
    pub fn detach_audio_node_attachment(&self, instance: &str, attach_id: u64) -> bool {
        self.audio_nodes.write().detach_attachment(instance, attach_id)
    }
}

// Delegate VfsOps to the mount table
#[async_trait]
impl VfsOps for Kernel {
    async fn getattr(&self, path: &Path) -> VfsResult<FileAttr> {
        self.vfs.getattr(path).await
    }

    async fn readdir(&self, path: &Path) -> VfsResult<Vec<DirEntry>> {
        self.vfs.readdir(path).await
    }

    async fn read(&self, path: &Path, offset: u64, size: u32) -> VfsResult<Vec<u8>> {
        self.vfs.read(path, offset, size).await
    }

    async fn readlink(&self, path: &Path) -> VfsResult<std::path::PathBuf> {
        self.vfs.readlink(path).await
    }

    async fn write(&self, path: &Path, offset: u64, data: &[u8]) -> VfsResult<u32> {
        self.vfs.write(path, offset, data).await
    }

    async fn create(&self, path: &Path, mode: u32) -> VfsResult<FileAttr> {
        self.vfs.create(path, mode).await
    }

    async fn mkdir(&self, path: &Path, mode: u32) -> VfsResult<FileAttr> {
        self.vfs.mkdir(path, mode).await
    }

    async fn unlink(&self, path: &Path) -> VfsResult<()> {
        self.vfs.unlink(path).await
    }

    async fn rmdir(&self, path: &Path) -> VfsResult<()> {
        self.vfs.rmdir(path).await
    }

    async fn rename(&self, from: &Path, to: &Path) -> VfsResult<()> {
        self.vfs.rename(from, to).await
    }

    async fn truncate(&self, path: &Path, size: u64) -> VfsResult<()> {
        self.vfs.truncate(path, size).await
    }

    async fn setattr(&self, path: &Path, attr: SetAttr) -> VfsResult<FileAttr> {
        self.vfs.setattr(path, attr).await
    }

    async fn symlink(&self, path: &Path, target: &Path) -> VfsResult<FileAttr> {
        self.vfs.symlink(path, target).await
    }

    async fn link(&self, oldpath: &Path, newpath: &Path) -> VfsResult<FileAttr> {
        self.vfs.link(oldpath, newpath).await
    }

    fn read_only(&self) -> bool {
        self.vfs.read_only()
    }

    async fn statfs(&self) -> VfsResult<StatFs> {
        self.vfs.statfs().await
    }

    async fn real_path(&self, path: &Path) -> VfsResult<Option<std::path::PathBuf>> {
        self.vfs.real_path(path).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::paths::RC_ROOT;

    #[tokio::test]
    async fn test_kernel_creation() {
        let kernel = Kernel::new_ephemeral("test").await;
        assert_eq!(kernel.name().await, "test");
    }

    async fn kernel_with_rc_dir() -> (Kernel, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tmpdir");
        let kernel = Kernel::new_ephemeral("test").await;
        kernel
            .mount(RC_ROOT, crate::vfs::LocalBackend::new(dir.path()))
            .await;
        (kernel, dir)
    }

    fn write_rc_file(dir: &tempfile::TempDir, rel: &str, content: &[u8]) {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().expect("rel has a parent"))
            .expect("create rc script parent dir");
        std::fs::write(path, content).expect("write rc script");
    }

    #[tokio::test]
    async fn editor_session_roundtrip_through_kernel() {
        let (kernel, _dir) = kernel_with_rc_dir().await;
        let work_dir = tempfile::tempdir().unwrap();
        kernel.mount("/work", crate::vfs::LocalBackend::new(work_dir.path())).await;
        std::fs::write(work_dir.path().join("S00.kai"), b"hello").unwrap();
        let path = "/work/S00.kai";

        // Open → type → state reflects, all through the kernel surface.
        let (id, st) = kernel.editor_open(path).await.unwrap();
        assert_eq!(st.text, "hello");
        let st = kernel.editor_keys(id, "iX<Esc>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert_eq!(st.text, "Xhello");
        assert!(st.dirty);
        assert_eq!(kernel.editor_state(id).unwrap().text, "Xhello");

        // ZQ rolls the block back and closes the session.
        kernel.editor_quit(id, kaijutsu_types::PrincipalId::system()).unwrap();
        let err = kernel.editor_keys(id, "x", kaijutsu_types::PrincipalId::system()).await.unwrap_err();
        assert!(err.contains("no such session"), "got: {err}");
    }

    // editor_insert (paste at cursor)

    #[tokio::test]
    async fn editor_insert_in_insert_mode_keeps_insert_mode() {
        let (kernel, dir) = kernel_with_rc_dir().await;
        write_rc_file(&dir, "coder/create/S00.kai", b"ab");
        let path = "/config/rc/coder/create/S00.kai";

        let (id, st) = kernel.editor_open(path).await.unwrap();
        assert_eq!(st.text, "ab");

        // Enter insert mode (no Esc) before the paste lands.
        let st = kernel.editor_keys(id, "i", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert_eq!(st.mode.as_deref(), Some("-- INSERT --"));

        let st = kernel.editor_insert_unchecked(id, "PASTE", kaijutsu_types::PrincipalId::system()).unwrap();
        assert_eq!(st.text, "PASTEab", "the text lands at the cursor");
        assert_eq!(
            st.mode.as_deref(),
            Some("-- INSERT --"),
            "a paste in insert mode must not leave insert mode"
        );
        assert!(st.dirty);
    }

    #[tokio::test]
    async fn editor_insert_in_normal_mode_keeps_normal_mode() {
        let (kernel, dir) = kernel_with_rc_dir().await;
        write_rc_file(&dir, "coder/create/S00.kai", b"ab");
        let path = "/config/rc/coder/create/S00.kai";

        let (id, st) = kernel.editor_open(path).await.unwrap();
        assert_eq!(st.mode, None, "starts in normal mode");

        let st = kernel.editor_insert_unchecked(id, "PASTE", kaijutsu_types::PrincipalId::system()).unwrap();
        assert_eq!(st.text, "PASTEab", "the text lands at the cursor");
        assert_eq!(
            st.mode, None,
            "a paste in normal mode must not enter insert mode"
        );
    }

    #[tokio::test]
    async fn editor_insert_multiline_text_lands_as_lines() {
        let (kernel, dir) = kernel_with_rc_dir().await;
        write_rc_file(&dir, "coder/create/S00.kai", b"end");
        let path = "/config/rc/coder/create/S00.kai";

        let (id, _) = kernel.editor_open(path).await.unwrap();
        let st = kernel.editor_insert_unchecked(id, "one\ntwo\nthree\n", kaijutsu_types::PrincipalId::system()).unwrap();
        assert_eq!(st.text, "one\ntwo\nthree\nend");
    }

    #[tokio::test]
    async fn editor_insert_mirrors_onto_the_block_like_a_key_batch() {
        let (kernel, dir) = kernel_with_rc_dir().await;
        write_rc_file(&dir, "coder/create/S00.kai", b"ab");
        let path = "/config/rc/coder/create/S00.kai";

        let (id, _) = kernel.editor_open(path).await.unwrap();
        let st = kernel.editor_insert_unchecked(id, "X", kaijutsu_types::PrincipalId::system()).unwrap();

        let info = kernel
            .editor_list()
            .into_iter()
            .find(|i| i.session == id.as_u64())
            .expect("session listed");
        let context_id = kaijutsu_types::ContextId::parse(&info.context_id)
            .expect("valid context id");
        let content = kernel
            .blocks()
            .get_content(context_id)
            .expect("document exists");
        assert_eq!(
            content, st.text,
            "editor_insert must mirror onto the block the same way a key batch does"
        );
    }

    #[tokio::test]
    async fn editor_insert_refuses_while_the_command_line_is_active() {
        let (kernel, dir) = kernel_with_rc_dir().await;
        write_rc_file(&dir, "coder/create/S00.kai", b"ab");
        let path = "/config/rc/coder/create/S00.kai";

        let (id, _) = kernel.editor_open(path).await.unwrap();
        // Open the ':' bar without submitting.
        let st = kernel.editor_keys(id, ":", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert_eq!(st.command_line.as_deref(), Some(":"));

        let st = kernel.editor_insert_unchecked(id, "PASTE", kaijutsu_types::PrincipalId::system()).unwrap();
        assert_eq!(st.text, "ab", "the buffer is untouched while ':' is open");
        assert!(
            st.message.is_some(),
            "the refusal reports on the status line"
        );
        assert_eq!(
            st.command_line.as_deref(),
            Some(":"),
            "the bar stays open"
        );
    }

    #[tokio::test]
    async fn resume_editor_finds_the_opener_session_or_fails_loud() {
        // `fg`: with nothing suspended → fail loud; after a signaled open for a
        // principal → resume_editor returns that session's current state.
        use kaijutsu_types::{ContextId, PrincipalId};

        let (kernel, _dir) = kernel_with_rc_dir().await;
        let work_dir = tempfile::tempdir().unwrap();
        kernel.mount("/work", crate::vfs::LocalBackend::new(work_dir.path())).await;
        std::fs::write(work_dir.path().join("S00.kai"), b"hello").unwrap();
        let path = "/work/S00.kai";

        // Nothing open at all → fail loud (no session to foreground).
        let me = PrincipalId::system();
        assert!(
            kernel.resume_editor(Some(me)).await.is_err(),
            "fg with nothing open fails loud"
        );
        assert!(kernel.resume_editor(None).await.is_err(), "...regardless of principal");

        // Open as `me` (records the opener), then resume finds it by principal.
        let me_opener = crate::editor::EditorOpener {
            principal: me, performer: me, reviewer: None,
            context_id: ContextId::new(),
            session_id: kaijutsu_types::SessionId::new(),
        };
        let (id, _) = kernel
            .editor_open_as(path, Some(me_opener))
            .await
            .unwrap();
        let mut open_flow = kernel.editor_flows().subscribe("editor.open_requested");
        let (resumed_id, st) = kernel.resume_editor(Some(me)).await.unwrap();
        assert_eq!(resumed_id, id, "fg foregrounds the principal's session");
        assert_eq!(st.text, "hello");
        let msg = tokio::time::timeout(std::time::Duration::from_millis(500), open_flow.recv())
            .await
            .expect("fg publishes an open")
            .expect("flow open");
        match msg.payload {
            crate::flows::EditorFlow::OpenRequested { principal, session_id, .. } => {
                assert_eq!((principal, session_id), (me, id.as_u64()));
            }
            other => panic!("expected OpenRequested, got {other:?}"),
        }

        // `fg` never hands a principal another principal's session, nor a
        // headless one to a caller with no principal, and signals nobody.
        assert!(
            kernel.resume_editor(Some(PrincipalId::new())).await.is_err(),
            "fg for a principal that owns no editor fails loud"
        );
        assert!(kernel.resume_editor(None).await.is_err(), "fg without a principal fails loud");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), open_flow.recv()).await.is_err(),
            "a refused fg publishes no OpenRequested"
        );
    }

    fn owned_by(principal: PrincipalId) -> crate::editor::EditorOpener {
        crate::editor::EditorOpener {
            principal,
            performer: principal,
            reviewer: None,
            context_id: kaijutsu_types::ContextId::new(),
            session_id: kaijutsu_types::SessionId::new(),
        }
    }

    #[tokio::test]
    async fn only_the_opener_can_type_into_a_session() {
        use kaijutsu_types::PrincipalId;
        let (kernel, _dir) = kernel_with_rc_dir().await;
        let work_dir = tempfile::tempdir().unwrap();
        kernel.mount("/work", crate::vfs::LocalBackend::new(work_dir.path())).await;
        std::fs::write(work_dir.path().join("S00.kai"), b"hello").unwrap();
        let path = "/work/S00.kai";
        let ann = PrincipalId::new();
        let model = PrincipalId::new();
        let (id, _) = kernel.editor_open_as(path, Some(owned_by(ann))).await.unwrap();

        for (what, err) in [
            ("editor_keys_reply", kernel.editor_keys_reply(id, "iX<Esc>", model).await.err()),
            ("editor_keys_checked", kernel.editor_keys_checked(id, "iX<Esc>", model, true).await.err()),
            ("editor_insert", kernel.editor_insert(id, "PASTE", model).err()),
        ] {
            let err = err.unwrap_or_else(|| panic!("{what} from a non-opener must be refused"));
            assert!(err.contains("only its opener"), "{what}: {err}");
        }
        assert_eq!(kernel.editor_state(id).unwrap().text, "hello", "refused input leaves the buffer alone");

        let st = kernel.editor_keys_reply(id, "iX<Esc>", ann).await.unwrap().state;
        assert_eq!(st.text, "Xhello", "the opener types freely");
        let st = kernel.editor_insert(id, "P", ann).unwrap();
        assert!(st.text.contains('P'));
    }

    /// A model working in a person's context opens `vi` as requester = the
    /// person, performer = the model. Both may type; a player from another
    /// context may not.
    #[tokio::test]
    async fn a_model_that_opened_in_a_persons_context_types_and_strangers_do_not() {
        use kaijutsu_types::PrincipalId;
        let (kernel, _dir) = kernel_with_rc_dir().await;
        let work_dir = tempfile::tempdir().unwrap();
        kernel.mount("/work", crate::vfs::LocalBackend::new(work_dir.path())).await;
        std::fs::write(work_dir.path().join("S00.kai"), b"hello").unwrap();
        let path = "/work/S00.kai";
        let (ann, model, stranger) = (PrincipalId::new(), PrincipalId::new(), PrincipalId::new());
        let opener = crate::editor::EditorOpener { performer: model, ..owned_by(ann) };
        let (id, _) = kernel.editor_open_as(path, Some(opener)).await.unwrap();

        let st = kernel.editor_keys_checked(id, "iM<Esc>", model, true).await.unwrap().state;
        assert_eq!(st.text, "Mhello", "the performer that opened the session types into it");
        let st = kernel.editor_keys_reply(id, "0iA<Esc>", ann).await.unwrap().state;
        assert_eq!(st.text, "AMhello", "so does the person it opened for");
        let err = kernel.editor_keys_checked(id, "iS<Esc>", stranger, true).await.unwrap_err();
        assert!(err.contains("only its opener"), "{err}");
        let err = kernel.editor_insert(id, "S", stranger).unwrap_err();
        assert!(err.contains("only its opener"), "{err}");
        assert_eq!(kernel.editor_state(id).unwrap().text, "AMhello");
    }

    #[tokio::test]
    async fn an_ownerless_session_takes_no_key_ingress_input() {
        use kaijutsu_types::PrincipalId;
        let (kernel, dir) = kernel_with_rc_dir().await;
        write_rc_file(&dir, "coder/create/S00.kai", b"hello");
        let (id, _) = kernel.editor_open("/config/rc/coder/create/S00.kai").await.unwrap();
        let who = PrincipalId::new();
        let err = kernel.editor_keys_reply(id, "iX<Esc>", who).await.unwrap_err();
        assert!(err.contains("no opener"), "{err}");
        let err = kernel.editor_insert(id, "P", who).unwrap_err();
        assert!(err.contains("no opener"), "{err}");
        assert_eq!(kernel.editor_state(id).unwrap().text, "hello");
    }

    // ── Writes go through the file-document cache ───────────────────────────
    // An edit to a file-backed session records the durable swap marker, and
    // `:w`/`:wq`/`ZZ` flush to disk through the cache every other writer uses
    // (`docs/input.md`, "File buffers and swap recovery").

    /// Mount an ordinary `MemoryBackend` so `resolve_editor_target` routes
    /// through `FileDocumentCache::try_get_or_load`, same as every other
    /// editor target.
    async fn kernel_with_mem_fs() -> Kernel {
        use crate::vfs::backends::MemoryBackend;
        let kernel = Kernel::new_ephemeral("test").await;
        kernel.mount("/mem", MemoryBackend::new()).await;
        kernel
    }

    /// Open two sessions on one file, then run `edit` (an edit of session A)
    /// on a second thread while this thread holds the file cache's entry
    /// table, which parks `mark_dirty`. The edit has already been applied to A's
    /// buffer when it parks, so a peer's merge landing now is exactly the
    /// reconciler racing an edit's publication. Returns the states published
    /// for A, in arrival order.
    async fn editor_states_published_while_an_edit_waits_to_mark_dirty(
        edit: impl FnOnce(&Kernel, crate::editor::EditorSessionId) + Send,
    ) -> Vec<crate::editor::EditorState> {
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let kernel = kernel_with_mem_fs().await;
        kernel.vfs().write_all(Path::new("/mem/note.txt"), b"hello").await.unwrap();
        let (a, _) = kernel.editor_open("/mem/note.txt").await.unwrap();
        let (b, _) = kernel.editor_open("/mem/note.txt").await.unwrap();
        let target = crate::editor::resolve_editor_target("/mem/note.txt", kernel.file_cache())
            .await
            .unwrap();
        let mut sub = kernel.editor_flows().subscribe("editor.*");
        let actor = kaijutsu_types::PrincipalId::system();

        let held = kernel.file_cache().hold_entry_table_for_test();
        std::thread::scope(|scope| {
            let editing = scope.spawn(|| edit(&kernel, a));
            // A's buffer changes under the sessions lock before the edit
            // reaches `mark_dirty`, which cannot pass while we hold the table.
            while !kernel.editor_sessions.lock().0.state(a).unwrap().dirty {
                std::thread::yield_now();
            }
            // A peer's edit lands on the block and the reconciler merges it
            // into A, publishing the merged state.
            kernel
                .editor_sessions
                .lock()
                .0
                .keys(b, "iPEER<Esc>", kernel.blocks(), actor)
                .unwrap();
            kernel.editor_reconcile_block(target.context_id, target.block_id);
            drop(held);
            editing.join().unwrap();
        });

        let mut published = Vec::new();
        while let Ok(Some(msg)) =
            tokio::time::timeout(std::time::Duration::from_millis(50), sub.recv()).await
        {
            if let crate::flows::EditorFlow::StateChanged { session_id, state, .. } = msg.payload
                && session_id == a.as_u64()
            {
                published.push(state);
            }
        }
        published
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn editor_insert_never_publishes_a_state_older_than_a_peer_merge() {
        let published = editor_states_published_while_an_edit_waits_to_mark_dirty(|kernel, a| {
            kernel
                .editor_insert_unchecked(a, "MINE", kaijutsu_types::PrincipalId::system())
                .unwrap();
        })
        .await;
        let last = published.last().expect("A had states published");
        assert!(
            last.text.contains("PEER") && last.text.contains("MINE"),
            "the last published state must carry both edits, got {:?} (all: {:?})",
            last.text,
            published.iter().map(|s| s.text.as_str()).collect::<Vec<_>>()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn editor_keys_never_publishes_a_state_older_than_a_peer_merge() {
        let handle = tokio::runtime::Handle::current();
        let published = editor_states_published_while_an_edit_waits_to_mark_dirty(|kernel, a| {
            handle
                .block_on(kernel.editor_keys(a, "iMINE<Esc>", kaijutsu_types::PrincipalId::system()))
                .unwrap();
        })
        .await;
        let last = published.last().expect("A had states published");
        assert!(
            last.text.contains("PEER") && last.text.contains("MINE"),
            "the last published state must carry both edits, got {:?} (all: {:?})",
            last.text,
            published.iter().map(|s| s.text.as_str()).collect::<Vec<_>>()
        );
    }

    /// An edit that brings the buffer back to the session's checkpoint still
    /// has to be saved when disk has moved on through another writer: `:w`
    /// writes it, not nothing.
    #[tokio::test]
    async fn an_edit_back_to_the_checkpoint_is_still_written() {
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let kernel = kernel_with_mem_fs().await;
        let me = kaijutsu_types::PrincipalId::system();
        let path = "/mem/note.txt";
        kernel.vfs().write_all(Path::new(path), b"hello\n").await.unwrap();
        let (id, _) = kernel.editor_open(path).await.unwrap();

        let cache = kernel.file_cache();
        cache.create_or_replace(path, "Xhello\n", me).await.unwrap();
        cache.mark_dirty(path).unwrap();
        cache.flush_one(path).await.unwrap();
        let target = crate::editor::resolve_editor_target(path, cache).await.unwrap();
        kernel.editor_reconcile_block(target.context_id, target.block_id);

        let st = kernel.editor_keys(id, "0x", me).await.unwrap();
        assert_eq!((st.text.as_str(), st.dirty), ("hello", false), "back at the checkpoint");
        kernel.editor_keys(id, ":w<CR>", me).await.unwrap();
        assert_eq!(kernel.vfs().read_all(Path::new(path)).await.unwrap(), b"hello\n");
    }

    /// A save that lands between an edit and its `mark_dirty` writes the edit.
    #[tokio::test]
    async fn a_save_before_the_edit_is_marked_writes_it() {
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let kernel = kernel_with_mem_fs().await;
        let path = "/mem/note.txt";
        kernel.vfs().write_all(Path::new(path), b"hello\n").await.unwrap();
        let (id, _) = kernel.editor_open(path).await.unwrap();
        // The first half of a key batch: the session and its block, no mark.
        kernel
            .editor_sessions
            .lock()
            .0
            .keys(id, "iX<Esc>", kernel.blocks(), kaijutsu_types::PrincipalId::system())
            .unwrap();
        let st = kernel.editor_save(id).await.unwrap();
        assert!(!st.dirty, "{:?}", st.message);
        assert_eq!(kernel.vfs().read_all(Path::new(path)).await.unwrap(), b"Xhello\n");
    }

    /// A close that may not roll back, because another session holds the file
    /// or a peer wrote it, leaves the closing batch's own edit on the block.
    /// That text is unsaved and needs its swap marker.
    #[tokio::test]
    async fn a_close_that_keeps_its_edit_marks_it() {
        use crate::vfs::VfsOps as _;

        let me = kaijutsu_types::PrincipalId::system();
        let path = "/mem/note.txt";
        for peer in ["session", "write"] {
            for close in ["ZQ", "quit"] {
                let kernel = kernel_with_mem_fs().await;
                kernel.vfs().write_all(std::path::Path::new(path), b"hello\n").await.unwrap();
                let (id, _) = kernel.editor_open(path).await.unwrap();
                let kept = if peer == "session" {
                    kernel.editor_open(path).await.unwrap();
                    "Xhello\n"
                } else {
                    let cache = kernel.file_cache();
                    cache.create_or_replace(path, "hello\npeer\n", me).await.unwrap();
                    cache.mark_dirty(path).unwrap();
                    cache.flush_one(path).await.unwrap();
                    let target = crate::editor::resolve_editor_target(path, cache).await.unwrap();
                    kernel.editor_reconcile_block(target.context_id, target.block_id);
                    "Xhello\npeer\n"
                };
                let marked = || {
                    let rows = kernel.kernel_db().lock().list_dirty_file_buffers().unwrap();
                    rows.iter().any(|r| r.path == path)
                };
                assert!(!marked(), "{peer}/{close}: precondition: nothing unsaved");
                if close == "ZQ" {
                    kernel.editor_keys(id, "iX<Esc>ZQ", me).await.unwrap();
                } else {
                    // The first half of a key batch: the block, no mark.
                    kernel.editor_sessions.lock().0.keys(id, "iX<Esc>", kernel.blocks(), me).unwrap();
                    kernel.editor_quit(id, me).unwrap();
                }
                assert_eq!(kernel.file_cache().try_read_content(path).await.unwrap(), kept, "{peer}/{close}");
                assert!(marked(), "{peer}/{close}: the kept edit has no swap marker");
            }
        }
    }

    /// `ZZ` on an untouched buffer whose flush is refused leaves no swap
    /// marker: there is nothing to recover.
    #[tokio::test]
    async fn a_refused_close_of_an_unchanged_buffer_leaves_no_marker() {
        let me = kaijutsu_types::PrincipalId::system();
        let (kernel, _dir) = kernel_with_readonly_fs(b"hello").await;
        let (id, _) = kernel.editor_open("/mem/note.txt").await.unwrap();
        let _ = kernel.editor_keys(id, "ZZ", me).await;
        assert!(kernel.kernel_db().lock().list_dirty_file_buffers().unwrap().is_empty());
    }

    /// Moving the cursor in an unchanged buffer leaves no swap marker.
    #[tokio::test]
    async fn a_motion_in_an_unchanged_buffer_marks_nothing() {
        use crate::vfs::VfsOps as _;

        let kernel = kernel_with_mem_fs().await;
        kernel.vfs().write_all(std::path::Path::new("/mem/note.txt"), b"hello\n").await.unwrap();
        let (id, _) = kernel.editor_open("/mem/note.txt").await.unwrap();
        kernel.editor_keys(id, "l", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert!(!kernel.file_cache().needs_mark("/mem/note.txt").unwrap());
    }

    /// A file keeps its count of final newlines through open, edit, paste at
    /// the end and `:w`.
    #[tokio::test]
    async fn a_saved_file_keeps_its_final_newlines() {
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let me = kaijutsu_types::PrincipalId::system();
        for tail in ["", "\n", "\n\n", "\n\n\n"] {
            let kernel = kernel_with_mem_fs().await;
            let path = Path::new("/mem/note.txt");
            kernel.vfs().write_all(path, format!("one{tail}").as_bytes()).await.unwrap();
            let (id, _) = kernel.editor_open("/mem/note.txt").await.unwrap();
            kernel.editor_keys(id, "A!", me).await.unwrap();
            kernel.editor_insert_unchecked(id, "?", me).unwrap();
            let st = kernel.editor_keys(id, "<Esc>:w<CR>", me).await.unwrap();
            assert!(!st.dirty, "{tail:?}: {:?}", st.message);
            assert_eq!(
                String::from_utf8(kernel.vfs().read_all(path).await.unwrap()).unwrap(),
                format!("one!?{tail}")
            );
        }
    }

    #[tokio::test]
    async fn editor_edit_marks_a_file_backed_session_dirty_in_the_cache() {
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let kernel = kernel_with_mem_fs().await;
        let path = Path::new("/mem/note.txt");
        kernel.vfs().write_all(path, b"hello").await.unwrap();

        let (id, st) = kernel.editor_open("/mem/note.txt").await.unwrap();
        assert_eq!(st.text, "hello");
        assert!(
            kernel
                .kernel_db()
                .lock()
                .list_dirty_file_buffers()
                .unwrap()
                .is_empty(),
            "opening clean must not mark anything dirty"
        );

        kernel.editor_keys(id, "iX<Esc>", kaijutsu_types::PrincipalId::system()).await.unwrap();

        let rows = kernel.kernel_db().lock().list_dirty_file_buffers().unwrap();
        assert!(
            rows.iter().any(|r| r.path == "/mem/note.txt"),
            "an edit to a file-backed session must record a dirty_file_buffers \
             row — unsaved editor work must survive a restart, got rows: {rows:?}"
        );
    }

    /// The vi path records the buffer's text in `buffers.db` once per key
    /// batch (the same point that records the swap marker), and `:w` removes
    /// the row with the marker.
    #[tokio::test]
    async fn editor_edits_record_the_buffer_text_in_buffers_db_until_written() {
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let kernel = kernel_with_mem_fs().await;
        kernel.vfs().write_all(Path::new("/mem/note.txt"), "hello 改善".as_bytes()).await.unwrap();
        let row_text = |kernel: &Kernel| {
            kernel.file_cache().buffers_for_test().lock().get("/mem/note.txt").unwrap().and_then(|r| r.text)
        };

        let (id, _) = kernel.editor_open("/mem/note.txt").await.unwrap();
        assert_eq!(row_text(&kernel), None, "opening clean records nothing");
        kernel.editor_keys(id, "iX<Esc>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert_eq!(row_text(&kernel).as_deref(), Some("Xhello 改善"));
        kernel.editor_keys(id, "AY<Esc>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert_eq!(row_text(&kernel).as_deref(), Some("Xhello 改善Y"));
        // A batch that only moves the cursor writes nothing to buffers.db.
        let changes = || kernel.file_cache().buffers_for_test().lock().total_changes_for_test();
        let before = changes();
        kernel.editor_keys(id, "hh0<Esc>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert_eq!(changes(), before, "cursor movement must not rewrite the whole text");
        assert_eq!(row_text(&kernel).as_deref(), Some("Xhello 改善Y"));
        kernel.editor_keys(id, ":w<CR>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert_eq!(row_text(&kernel), None, ":w deletes the row with the marker");
    }

    #[tokio::test]
    async fn colon_w_flushes_a_file_backed_session_to_disk_and_clears_the_swap_row() {
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let kernel = kernel_with_mem_fs().await;
        let path = Path::new("/mem/note.txt");
        kernel.vfs().write_all(path, b"hello").await.unwrap();

        let (id, _) = kernel.editor_open("/mem/note.txt").await.unwrap();
        kernel.editor_keys(id, "iX<Esc>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        // Not on disk yet — only `:w` flushes.
        assert_eq!(
            kernel.vfs().read_all(path).await.unwrap(),
            b"hello",
            "an edit alone must not reach disk"
        );

        let st = kernel.editor_keys(id, ":w<CR>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert!(!st.dirty, ":w clears the editor's own dirty flag");
        assert_eq!(
            String::from_utf8(kernel.vfs().read_all(path).await.unwrap()).unwrap(),
            "Xhello",
            ":w must write the buffer to disk through the VFS"
        );
        assert!(
            !kernel
                .kernel_db()
                .lock()
                .list_dirty_file_buffers()
                .unwrap()
                .iter()
                .any(|r| r.path == "/mem/note.txt"),
            "a flushed buffer's swap row must be gone"
        );
    }

    #[tokio::test]
    async fn colon_wq_and_zz_flush_a_file_backed_session_before_closing() {
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let kernel = kernel_with_mem_fs().await;

        // `:wq`
        let path_a = Path::new("/mem/a.txt");
        kernel.vfs().write_all(path_a, b"hello").await.unwrap();
        let (id_a, _) = kernel.editor_open("/mem/a.txt").await.unwrap();
        kernel.editor_keys(id_a, "iX<Esc>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        kernel.editor_keys(id_a, ":wq<CR>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert_eq!(
            String::from_utf8(kernel.vfs().read_all(path_a).await.unwrap()).unwrap(),
            "Xhello",
            ":wq must flush before closing the session"
        );

        // `ZZ`
        let path_b = Path::new("/mem/b.txt");
        kernel.vfs().write_all(path_b, b"hello").await.unwrap();
        let (id_b, _) = kernel.editor_open("/mem/b.txt").await.unwrap();
        kernel.editor_keys(id_b, "iY<Esc>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        kernel.editor_keys(id_b, "ZZ", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert_eq!(
            String::from_utf8(kernel.vfs().read_all(path_b).await.unwrap()).unwrap(),
            "Yhello",
            "ZZ must flush before closing the session"
        );

        assert!(
            kernel
                .kernel_db()
                .lock()
                .list_dirty_file_buffers()
                .unwrap()
                .is_empty(),
            "both sessions flushed cleanly — no swap rows left"
        );
    }

    // Swap tracking on discard/quit

    /// Open a file, edit it, and flush directly (bypassing the session checkpoint)
    /// so the session's checkpoint diverges from disk.
    async fn kernel_with_a_session_diverged_from_an_acked_flush() -> (Kernel, crate::editor::EditorSessionId) {
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let kernel = kernel_with_mem_fs().await;
        let path = Path::new("/mem/note.txt");
        kernel.vfs().write_all(path, b"hello").await.unwrap();

        let (id, _) = kernel.editor_open("/mem/note.txt").await.unwrap();
        kernel.editor_keys(id, "iX<Esc>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert!(
            kernel
                .kernel_db()
                .lock()
                .list_dirty_file_buffers()
                .unwrap()
                .iter()
                .any(|r| r.path == "/mem/note.txt"),
            "precondition: the edit must have recorded a swap row"
        );

        // An unforced flush of what the entry holds, as `kj swap ack` does; it
        // clears the row.
        kernel
            .file_cache()
            .flush_one_guarded("/mem/note.txt", false)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(kernel.vfs().read_all(path).await.unwrap()).unwrap(),
            "Xhello",
            "precondition: the ack-flush must have reached disk"
        );
        assert!(
            kernel
                .kernel_db()
                .lock()
                .list_dirty_file_buffers()
                .unwrap()
                .is_empty(),
            "precondition: the ack-flush must have cleared the swap row"
        );

        (kernel, id)
    }

    #[tokio::test]
    async fn editor_keys_zq_after_an_acked_flush_marks_the_rolled_back_buffer_dirty() {
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let (kernel, id) = kernel_with_a_session_diverged_from_an_acked_flush().await;

        kernel.editor_keys(id, "ZQ", kaijutsu_types::PrincipalId::system()).await.unwrap();

        assert_eq!(
            String::from_utf8(
                kernel
                    .vfs()
                    .read_all(Path::new("/mem/note.txt"))
                    .await
                    .unwrap()
            )
            .unwrap(),
            "Xhello",
            "the discard must not itself touch disk — only the block rolls back"
        );
        assert!(
            kernel
                .kernel_db()
                .lock()
                .list_dirty_file_buffers()
                .unwrap()
                .iter()
                .any(|r| r.path == "/mem/note.txt"),
            "a ZQ that rolled the block back past what disk holds must leave a \
             recoverable swap row — the block ('hello') and disk ('Xhello') now \
             disagree with nothing tracking it"
        );
    }

    #[tokio::test]
    async fn editor_keys_batched_edit_then_zq_after_an_acked_flush_marks_the_rolled_back_buffer_dirty()
    {
        let (kernel, id) = kernel_with_a_session_diverged_from_an_acked_flush().await;

        kernel.editor_keys(id, "aY<Esc>ZQ", kaijutsu_types::PrincipalId::system()).await.unwrap();

        assert!(
            kernel
                .kernel_db()
                .lock()
                .list_dirty_file_buffers()
                .unwrap()
                .iter()
                .any(|r| r.path == "/mem/note.txt"),
            "a batched edit+ZQ that rolled the block back past what disk holds \
             must leave a recoverable swap row"
        );
    }

    #[tokio::test]
    async fn editor_keys_colon_q_bang_after_an_acked_flush_marks_the_rolled_back_buffer_dirty() {
        let (kernel, id) = kernel_with_a_session_diverged_from_an_acked_flush().await;

        kernel.editor_keys(id, ":q!<CR>", kaijutsu_types::PrincipalId::system()).await.unwrap();

        assert!(
            kernel
                .kernel_db()
                .lock()
                .list_dirty_file_buffers()
                .unwrap()
                .iter()
                .any(|r| r.path == "/mem/note.txt"),
            "a :q! that rolled the block back past what disk holds must leave a \
             recoverable swap row"
        );
    }

    #[tokio::test]
    async fn colon_w_round_trips_multibyte_content_to_disk() {
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let kernel = kernel_with_mem_fs().await;
        let path = Path::new("/mem/kanji.txt");
        kernel
            .vfs()
            .write_all(path, "改善—work".as_bytes())
            .await
            .unwrap();

        let (id, st) = kernel.editor_open("/mem/kanji.txt").await.unwrap();
        assert_eq!(st.text, "改善—work");

        kernel.editor_keys(id, "iX<Esc>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        let st = kernel.editor_keys(id, ":w<CR>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert_eq!(st.text, "X改善—work");

        let disk = String::from_utf8(kernel.vfs().read_all(path).await.unwrap()).unwrap();
        assert_eq!(
            disk, "X改善—work",
            "multi-byte content must round-trip through :w intact"
        );
    }

    #[tokio::test]
    async fn colon_w_refuses_when_disk_moved_then_colon_w_bang_overrides() {
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let kernel = kernel_with_mem_fs().await;
        let path = Path::new("/mem/note.txt");
        kernel.vfs().write_all(path, b"hello").await.unwrap();

        let (id, _) = kernel.editor_open("/mem/note.txt").await.unwrap();
        kernel.editor_keys(id, "iX<Esc>", kaijutsu_types::PrincipalId::system()).await.unwrap();

        // An external writer moves disk out from under the open buffer.
        kernel
            .vfs()
            .write_all(path, b"external-edit")
            .await
            .unwrap();

        let st = kernel.editor_keys(id, ":w<CR>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert!(
            st.dirty,
            "a refused :w must leave the buffer dirty — the checkpoint must not advance"
        );
        let msg = st.message.expect("a refused :w must report on the status line");
        assert!(
            msg.starts_with("W12:") && msg.contains("add ! to override"),
            "expected a W12 message naming the override, got: {msg}"
        );
        assert_eq!(
            String::from_utf8(kernel.vfs().read_all(path).await.unwrap()).unwrap(),
            "external-edit",
            "a refused :w must not touch disk"
        );
        assert!(
            kernel
                .kernel_db()
                .lock()
                .list_dirty_file_buffers()
                .unwrap()
                .iter()
                .any(|r| r.path == "/mem/note.txt"),
            "a refused :w must not clear the swap row"
        );

        // `:w!` overrides the refusal.
        let st = kernel.editor_keys(id, ":w!<CR>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert!(!st.dirty, ":w! must clear the editor's dirty flag once it lands");
        assert_eq!(
            String::from_utf8(kernel.vfs().read_all(path).await.unwrap()).unwrap(),
            "Xhello",
            ":w! must overwrite disk with the buffer's content"
        );
    }

    // ── A failed `:w` must report the failure, not clean, and a retry must
    // not surface a stale error ─────────────────────────────────────────────

    /// A file-backed session over a read-only host mount: `flush_one`'s VFS
    /// write genuinely fails (`VfsError::ReadOnly`), the honest way to
    /// provoke the failure without a test-only injection hook. The seed file
    /// is written directly to the host path before mounting, since the mount
    /// itself refuses writes.
    async fn kernel_with_readonly_fs(initial: &[u8]) -> (Kernel, tempfile::TempDir) {
        use crate::vfs::backends::LocalBackend;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), initial).unwrap();
        let kernel = Kernel::new_ephemeral("test").await;
        kernel.mount("/mem", LocalBackend::read_only(dir.path())).await;
        (kernel, dir)
    }

    #[tokio::test]
    async fn failed_w_leaves_the_buffer_dirty_and_q_still_refuses() {
        let (kernel, _dir) = kernel_with_readonly_fs(b"hello").await;

        let (id, st) = kernel.editor_open("/mem/note.txt").await.unwrap();
        assert_eq!(st.text, "hello");

        kernel.editor_keys(id, "iX<Esc>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        let st = kernel.editor_keys(id, ":w<CR>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert!(
            st.dirty,
            "a flush that failed must not let the buffer read clean"
        );

        // `st.message` is the formatted status line, not the typed error —
        // `starts_with("E212")` alone can't tell a genuine write failure
        // apart from another `FlushError` variant whose formatting happens
        // to share the prefix. Reproduce the same failure through
        // `flush_one_guarded` directly (idempotent: the earlier `:w` never
        // reached disk, so retrying sees the identical read-only mount) to
        // get the typed value and assert on that.
        let typed_err = kernel
            .file_cache()
            .flush_one_guarded("/mem/note.txt", false)
            .await
            .expect_err("the read-only mount must still refuse the retry");
        assert!(
            matches!(typed_err, crate::file_tools::cache::FlushError::Backend(_)),
            "expected the typed Backend failure, got: {:?}",
            typed_err
        );
        assert_eq!(
            st.message,
            Some(flush_error_message(
                "/mem/note.txt",
                &typed_err,
                kernel.id()
            )),
            "the status line must be exactly the Backend-variant formatting"
        );

        // The swap row must survive the failed flush — a following `:q`
        // still refuses with vim's E37, exactly as if `:w` had never run.
        let st = kernel.editor_keys(id, ":q<CR>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert!(
            st.message
                .as_deref()
                .unwrap_or_default()
                .contains("No write since last change"),
            "got: {:?}",
            st.message
        );
        assert!(kernel.editor_state(id).is_ok(), "the session must still be open");
        assert!(
            kernel
                .kernel_db()
                .lock()
                .list_dirty_file_buffers()
                .unwrap()
                .iter()
                .any(|r| r.path == "/mem/note.txt"),
            "the swap row must survive a failed flush"
        );
    }

    #[tokio::test]
    async fn failed_w_then_a_successful_retry_clears_the_row_without_a_swap_error() {
        use crate::vfs::backends::LocalBackend;
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let (kernel, dir) = kernel_with_readonly_fs(b"hello").await;

        let (id, _) = kernel.editor_open("/mem/note.txt").await.unwrap();
        kernel.editor_keys(id, "iX<Esc>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        let st = kernel.editor_keys(id, ":w<CR>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert!(st.dirty, "first :w must fail against the read-only mount");

        // Whatever caused the failure clears (permissions restored, disk
        // space freed) — remount the same host directory read-write.
        kernel.mount("/mem", LocalBackend::new(dir.path())).await;

        let st = kernel.editor_keys(id, ":w<CR>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert!(
            st.message.is_none(),
            "a retry must not report the swap-acknowledgement error, got: {:?}",
            st.message
        );
        assert!(!st.dirty, "the successful retry must clear dirty");
        assert_eq!(
            String::from_utf8(kernel.vfs().read_all(Path::new("/mem/note.txt")).await.unwrap())
                .unwrap(),
            "Xhello",
            "the retried write must land"
        );
        assert!(
            kernel
                .kernel_db()
                .lock()
                .list_dirty_file_buffers()
                .unwrap()
                .iter()
                .all(|r| r.path != "/mem/note.txt"),
            "the swap row must clear once the retry lands"
        );
    }

    // Pinning and eviction under cache pressure

    #[tokio::test]
    async fn editor_session_survives_cache_pressure_that_would_have_evicted_it() {
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let kernel = kernel_with_mem_fs().await;
        let path = Path::new("/mem/note.txt");
        kernel.vfs().write_all(path, b"hello").await.unwrap();

        let (id, _) = kernel.editor_open("/mem/note.txt").await.unwrap();

        for i in 0..80 {
            let other = format!("/mem/other{i}.txt");
            kernel
                .vfs()
                .write_all(Path::new(&other), b"x")
                .await
                .unwrap();
            kernel.file_cache().try_read_content(&other).await.unwrap();
        }

        kernel.editor_keys(id, "iX<Esc>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        let st = kernel.editor_keys(id, ":w<CR>", kaijutsu_types::PrincipalId::system()).await.unwrap();

        // The pin keeps the entry, so `:w` succeeds outright; a refusal that
        // reports the missing entry is not enough.
        assert!(
            !st.dirty,
            "the session's cache entry must survive eviction pressure from \
             unrelated reads — :w reported a failure instead of succeeding: {:?}",
            st.message
        );
        assert_eq!(
            String::from_utf8(kernel.vfs().read_all(path).await.unwrap()).unwrap(),
            "Xhello",
            ":w reported clean but the edit never reached disk — the P1 \
             evicted-buffer bug"
        );
    }

    #[tokio::test]
    async fn editor_quit_releases_the_pin_so_the_entry_can_be_evicted_again() {
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let kernel = kernel_with_mem_fs().await;
        let path = Path::new("/mem/note.txt");
        kernel.vfs().write_all(path, b"hello").await.unwrap();

        let (id, _) = kernel.editor_open("/mem/note.txt").await.unwrap();
        kernel.editor_keys(id, "iX<Esc>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        kernel.editor_keys(id, ":wq<CR>", kaijutsu_types::PrincipalId::system()).await.unwrap();

        for i in 0..80 {
            let other = format!("/mem/other{i}.txt");
            kernel
                .vfs()
                .write_all(Path::new(&other), b"x")
                .await
                .unwrap();
            kernel.file_cache().try_read_content(&other).await.unwrap();
        }

        // A fresh mark_dirty on the (now unpinned, possibly evicted) path
        // must fail — proving the released entry is treated the same as any
        // other uncached path, not left permanently pinned.
        let err = kernel
            .file_cache()
            .mark_dirty("/mem/note.txt")
            .expect_err(
                "an uncached path (evicted after the pin released) must \
                 refuse mark_dirty, not silently succeed",
            );
        assert!(err.contains("note.txt"), "error must name the path: {err}");
    }

    #[tokio::test]
    async fn editor_quit_does_not_leak_the_pin_when_rollback_fails() {
        use crate::vfs::VfsOps as _;
        use std::path::Path;

        let kernel = kernel_with_mem_fs().await;
        let path = "/mem/note.txt";
        kernel.vfs().write_all(Path::new(path), b"hello").await.unwrap();

        let (id, _) = kernel.editor_open(path).await.unwrap();
        kernel.editor_keys(id, "iX<Esc>", kaijutsu_types::PrincipalId::system()).await.unwrap();

        // Delete the file-document the session is bound to — forces the
        // rollback's `block_text` read to fail.
        let ctx_id = crate::file_tools::cache::file_context_id(path);
        kernel.blocks().delete_document(ctx_id).unwrap();

        let err = kernel
            .editor_quit(id, kaijutsu_types::PrincipalId::system())
            .expect_err("quit must fail when the rollback can't read the block");
        assert!(err.contains("not found"), "got: {err}");

        // The session is still open and still answers `editor_state`.
        assert!(
            kernel.editor_state(id).is_ok(),
            "a failed quit must not drop the session — that's how the pin \
             used to leak with nothing left to release it"
        );

        // Pin remains held while the session is open.
        let inv_err = kernel
            .file_cache()
            .invalidate(path)
            .expect_err("the pin must still be held while the session is open");
        assert!(inv_err.contains(path), "error must name the path: {inv_err}");
    }

    #[tokio::test]
    async fn test_llm_provider() {
        let kernel = Kernel::new_ephemeral("test").await;

        // Register a provider (uses fake key, won't actually call API)
        let provider = Arc::new(Provider::Claude(crate::llm::claude::Client::new("fake-key").unwrap()));
        kernel.register_llm("anthropic", provider).await;

        // Check provider is listed
        let providers = kernel.list_llm_providers().await;
        assert_eq!(providers, vec!["anthropic"]);
    }

    #[tokio::test]
    async fn ending_one_turn_preserves_another_turn_in_the_same_context() {
        let kernel = Kernel::new_ephemeral("overlapping-turns").await;
        let context = kaijutsu_types::ContextId::new();
        let first = kernel.turns().begin(context);
        let second = kernel.turns().begin(context);
        drop(first);
        assert!(kernel.turn_in_flight(context), "the second turn still owns liveness");
        drop(second);
        assert!(!kernel.turn_in_flight(context));
    }


    // ── The argument list (`vi a b c`, `:n`, `:N`) ──────────────────

    /// A kernel with `/mem/a.txt`, `/mem/b.txt` and `/mem/c.txt` holding
    /// `alpha`, `beta` and `gamma` on their own lines.
    async fn kernel_with_three_files() -> Kernel {
        use crate::vfs::VfsOps as _;
        let kernel = kernel_with_mem_fs().await;
        for (name, text) in [("a", "alpha\none"), ("b", "beta\ntwo"), ("c", "gamma\nthree")] {
            let path = format!("/mem/{name}.txt");
            kernel.vfs().write_all(Path::new(&path), text.as_bytes()).await.unwrap();
        }
        kernel
    }

    fn abc() -> Vec<String> {
        ["a", "b", "c"].iter().map(|n| format!("/mem/{n}.txt")).collect()
    }

    fn opener_for(principal: PrincipalId) -> crate::editor::EditorOpener {
        crate::editor::EditorOpener {
            principal,
            performer: principal,
            reviewer: None,
            context_id: kaijutsu_types::ContextId::new(),
            session_id: kaijutsu_types::SessionId::new(),
        }
    }

    async fn disk(kernel: &Kernel, path: &str) -> String {
        use crate::vfs::VfsOps as _;
        String::from_utf8(kernel.vfs().read_all(Path::new(path)).await.unwrap()).unwrap()
    }

    /// Opening an editor is a read: one event naming the route, the path, the
    /// buffer's bytes and the opener's identities. The opener carries no
    /// context into the event.
    #[tokio::test(flavor = "current_thread")]
    async fn opening_an_editor_emits_one_read_event_with_the_openers_identity() {
        let kernel = kernel_with_three_files().await;
        let who = PrincipalId::new();
        let (captured, _guard) = crate::file_read_event::capture::install();

        // Another test's thread may be the first to reach the event.
        std::thread::spawn(crate::file_read_event::enabled).join().unwrap();
        kernel.editor_open_as("/mem/a.txt", Some(opener_for(who))).await.unwrap();

        let events = captured.events();
        assert_eq!(events.len(), 1, "{events:?}");
        let e = &events[0];
        assert_eq!(e["route"], "editor open");
        assert_eq!(e["path"], "/mem/a.txt");
        assert_eq!(e["size"], "9");
        assert_eq!(e["content_hash"], kaijutsu_cas::ContentHash::from_data(b"alpha\none").to_string());
        assert_eq!(e["requester"], who.to_hex());
        assert_eq!(e["performer"], who.to_hex());
        assert!(!e.contains_key("context"), "{e:?}");
    }

    #[tokio::test]
    async fn vi_over_three_files_opens_one_session_and_n_moves_through_them() {
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, st) = kernel.editor_open_list(&abc(), None).await.unwrap();
        assert_eq!((st.path.as_str(), st.arg_index, st.arg_count), ("/mem/a.txt", 0, 3));
        assert_eq!(st.text, "alpha\none");

        let st = kernel.editor_keys(id, ":n<CR>", me).await.unwrap();
        assert_eq!((st.path.as_str(), st.arg_index, st.text.as_str()), ("/mem/b.txt", 1, "beta\ntwo"));
        let st = kernel.editor_keys(id, ":next<CR>", me).await.unwrap();
        assert_eq!(st.path, "/mem/c.txt");
        let st = kernel.editor_keys(id, ":N<CR>", me).await.unwrap();
        assert_eq!(st.path, "/mem/b.txt");
        let st = kernel.editor_keys(id, ":first<CR>", me).await.unwrap();
        assert_eq!(st.path, "/mem/a.txt");
        let st = kernel.editor_keys(id, ":last<CR>", me).await.unwrap();
        assert_eq!(st.path, "/mem/c.txt");
        let st = kernel.editor_keys(id, ":2N<CR>", me).await.unwrap();
        assert_eq!(st.path, "/mem/a.txt");
        let st = kernel.editor_keys(id, ":2n<CR>", me).await.unwrap();
        assert_eq!(st.path, "/mem/c.txt");
        let st = kernel.editor_keys(id, ":rew<CR>", me).await.unwrap();
        assert_eq!(st.path, "/mem/a.txt");
        assert_eq!(kernel.editor_list().len(), 1, "one session over the list");
    }

    #[tokio::test]
    async fn moving_past_either_end_refuses_with_vims_message() {
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();
        let st = kernel.editor_keys(id, ":N<CR>", me).await.unwrap();
        assert_eq!(st.message.as_deref(), Some("Cannot go before first file"));
        assert_eq!(st.path, "/mem/a.txt");
        let st = kernel.editor_keys(id, ":3n<CR>", me).await.unwrap();
        assert_eq!(st.message.as_deref(), Some("Cannot go beyond last file"));
        assert_eq!(st.path, "/mem/a.txt");
    }

    /// A visited buffer keeps its core: undo history and cursor are there
    /// when the list comes back to it.
    #[tokio::test]
    async fn a_visited_buffer_keeps_its_undo_and_cursor() {
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();
        kernel.editor_keys(id, "jx", me).await.unwrap();
        let st = kernel.editor_keys(id, ":w<CR>", me).await.unwrap();
        assert_eq!(st.text, "alpha\nne");
        let cursor = st.cursor;
        kernel.editor_keys(id, ":n<CR>", me).await.unwrap();
        let st = kernel.editor_keys(id, ":N<CR>", me).await.unwrap();
        assert_eq!(st.cursor, cursor, "the cursor is where it was left");
        let st = kernel.editor_keys(id, "u", me).await.unwrap();
        assert_eq!(st.text, "alpha\none", "undo history survives the round trip");
    }

    #[tokio::test]
    async fn leaving_a_dirty_buffer_refuses_and_the_bang_keeps_it_dirty() {
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();
        kernel.editor_keys(id, "x", me).await.unwrap();
        for line in [":n<CR>", ":last<CR>"] {
            let st = kernel.editor_keys(id, line, me).await.unwrap();
            assert_eq!(
                st.message.as_deref(),
                Some(crate::editor::NO_WRITE_SINCE_LAST_CHANGE),
                "{line}"
            );
            assert_eq!(st.path, "/mem/a.txt", "{line} must not move");
        }

        let st = kernel.editor_keys(id, ":n!<CR>", me).await.unwrap();
        assert_eq!(st.path, "/mem/b.txt");
        let st = kernel.editor_keys(id, ":N<CR>", me).await.unwrap();
        assert_eq!(st.path, "/mem/a.txt");
        assert_eq!(st.text, "lpha\none", ":n! keeps the edit, it does not discard");
        assert!(st.dirty, "the hidden buffer stayed dirty");
        assert_eq!(disk(&kernel, "/mem/a.txt").await, "alpha\none", "and nothing was written");

        // The same refusal toward a file already loaded.
        let st = kernel.editor_keys(id, ":n<CR>", me).await.unwrap();
        assert_eq!(st.message.as_deref(), Some(crate::editor::NO_WRITE_SINCE_LAST_CHANGE));
        assert_eq!(st.path, "/mem/a.txt");
    }

    /// A load that finds its file already loaded (another batch got there
    /// while this one resolved) moves to that buffer and never replaces it.
    #[tokio::test]
    async fn a_racing_load_keeps_the_buffer_another_batch_loaded() {
        use crate::editor::LoadStep;
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();
        kernel.editor_keys(id, ":n<CR>x:N!<CR>", me).await.unwrap();
        let target = crate::editor::resolve_editor_target("/mem/b.txt", kernel.file_cache()).await.unwrap();
        let loaded = kernel.editor_sessions.lock().0.finish_load(id, "/mem/b.txt", target, true, kernel.blocks());
        assert_eq!(loaded, Ok(LoadStep::AlreadyLoaded));
        let st = kernel.editor_state(id).unwrap();
        assert_eq!((st.path.as_str(), st.text.as_str(), st.dirty), ("/mem/b.txt", "eta\ntwo", true));
    }

    /// Each `:` line of a batch runs: a write before a move lands, and the
    /// move happens too.
    #[tokio::test]
    async fn a_write_then_a_move_in_one_batch_both_run() {
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();
        kernel.editor_keys(id, "x", me).await.unwrap();
        let st = kernel.editor_keys(id, ":w<CR>:n<CR>", me).await.unwrap();
        assert_eq!(disk(&kernel, "/mem/a.txt").await, "lpha\none", "the :w landed");
        assert_eq!(st.path, "/mem/b.txt", "and the :n moved");
        let st = kernel.editor_keys(id, ":N<CR>", me).await.unwrap();
        assert!(!st.dirty, "the first file was checkpointed");
    }

    #[tokio::test]
    async fn args_then_a_move_in_one_batch_keeps_the_list_message() {
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();
        let st = kernel.editor_keys(id, ":args<CR>:n<CR>", me).await.unwrap();
        assert_eq!(st.path, "/mem/b.txt");
        assert_eq!(st.message.as_deref(), Some("[/mem/a.txt] /mem/b.txt /mem/c.txt"));
    }

    /// A buffer dirtied while the next file resolves still refuses the move:
    /// the load re-checks, and loads nothing.
    #[tokio::test]
    async fn a_buffer_dirtied_while_the_next_file_resolves_still_refuses() {
        use crate::editor::{LoadStep, MoveStep};
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();
        let step = kernel.editor_sessions.lock().0.begin_move(id, &kaijutsu_editor::ArgMove::Next(1), false);
        assert_eq!(step, Ok(MoveStep::Load { path: "/mem/b.txt".to_string() }));
        kernel.editor_keys(id, "x", me).await.unwrap();
        let target = crate::editor::resolve_editor_target("/mem/b.txt", kernel.file_cache()).await.unwrap();
        let loaded = kernel.editor_sessions.lock().0.finish_load(id, "/mem/b.txt", target, false, kernel.blocks());
        assert_eq!(loaded, Ok(LoadStep::Refused(crate::editor::NO_WRITE_SINCE_LAST_CHANGE.to_string())));
        assert_eq!(kernel.editor_state(id).unwrap().path, "/mem/a.txt");
    }

    /// A yank in a batch the `:` line splits is reported once, with the
    /// text of the latest yank in any part; a later batch that yanks nothing
    /// reports nothing, and a delete is not a yank.
    #[tokio::test]
    async fn a_yank_survives_a_batch_split_by_a_colon_line() {
        use kaijutsu_editor::Yank;
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();

        let reply = kernel.editor_keys_run(id, "yy:w<CR>", me, true).await.unwrap();
        assert_eq!(reply.yank, Some(Yank::lines("alpha")), "the yank before the split");
        let reply = kernel.editor_keys_run(id, "j:args<CR>", me, true).await.unwrap();
        assert_eq!(reply.yank, None, "nothing yanked");
        let reply = kernel.editor_keys_run(id, "dd", me, true).await.unwrap();
        assert_eq!(reply.yank, None, "a delete is not a yank");
        let reply = kernel.editor_keys_run(id, "yw:args<CR>yy", me, true).await.unwrap();
        assert_eq!(reply.yank, Some(Yank::lines("alpha")), "the latest yank of the parts");
    }

    /// Registers belong to the player: a yank before `:n` is reported when
    /// the batch crosses to another file, and a yank after it too.
    #[tokio::test]
    async fn a_yank_is_reported_across_a_move_in_the_argument_list() {
        use kaijutsu_editor::Yank;
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();

        let reply = kernel.editor_keys_run(id, "yy:n<CR>", me, true).await.unwrap();
        assert_eq!(reply.state.path, "/mem/b.txt");
        assert_eq!(reply.yank, Some(Yank::lines("alpha")), "yanked in a.txt, reported after the move");
        let reply = kernel.editor_keys_run(id, "yy:n<CR>j", me, true).await.unwrap();
        assert_eq!(reply.state.path, "/mem/c.txt");
        assert_eq!(reply.yank, Some(Yank::lines("beta")), "a later part that yanks nothing keeps the yank");
        let reply = kernel.editor_keys_run(id, ":N<CR>j:n<CR>yw", me, true).await.unwrap();
        assert_eq!(reply.state.path, "/mem/c.txt");
        assert_eq!(reply.yank, Some(Yank { text: "three".into(), linewise: false }), "yanked after the move, in c.txt");
        let reply = kernel.editor_keys_run(id, ":N<CR>", me, true).await.unwrap();
        assert_eq!(reply.yank, None, "moving alone yanks nothing");
    }

    /// A yank before a closing `:q` still reaches the caller.
    #[tokio::test]
    async fn a_yank_before_a_closing_colon_q_is_reported() {
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();
        let reply = kernel.editor_keys_run(id, "yy:q<CR>", me, true).await.unwrap();
        assert!(reply.yank.is_some());
    }

    #[tokio::test]
    async fn args_shows_the_list_with_the_current_file_bracketed() {
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();
        kernel.editor_keys(id, ":n<CR>", me).await.unwrap();
        let st = kernel.editor_keys(id, ":args<CR>", me).await.unwrap();
        assert_eq!(st.message.as_deref(), Some("/mem/a.txt [/mem/b.txt] /mem/c.txt"));
    }

    #[tokio::test]
    async fn wn_writes_then_moves_and_on_the_last_file_writes_then_refuses() {
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();
        kernel.editor_keys(id, "x", me).await.unwrap();
        let st = kernel.editor_keys(id, ":wn<CR>", me).await.unwrap();
        assert_eq!(st.path, "/mem/b.txt");
        assert_eq!(disk(&kernel, "/mem/a.txt").await, "lpha\none");

        kernel.editor_keys(id, ":last<CR>", me).await.unwrap();
        kernel.editor_keys(id, "x", me).await.unwrap();
        let st = kernel.editor_keys(id, ":wn<CR>", me).await.unwrap();
        assert_eq!(st.message.as_deref(), Some("Cannot go beyond last file"));
        assert_eq!(st.path, "/mem/c.txt");
        assert!(!st.dirty, "the write landed and checkpointed");
        assert_eq!(disk(&kernel, "/mem/c.txt").await, "amma\nthree");

        kernel.editor_keys(id, "x", me).await.unwrap();
        let st = kernel.editor_keys(id, ":wN<CR>", me).await.unwrap();
        assert_eq!(st.path, "/mem/b.txt");
        assert_eq!(disk(&kernel, "/mem/c.txt").await, "mma\nthree");
    }

    /// The keys after a move run in the buffer it landed on.
    #[tokio::test]
    async fn keys_after_a_move_in_one_batch_edit_the_next_file() {
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();
        let st = kernel.editor_keys(id, ":n<CR>dd", me).await.unwrap();
        assert_eq!((st.path.as_str(), st.text.as_str()), ("/mem/b.txt", "two"));
        let st = kernel.editor_keys(id, ":N!<CR>", me).await.unwrap();
        assert_eq!(st.text, "alpha\none", "the first file is untouched");
    }

    #[tokio::test]
    async fn q_refuses_while_a_hidden_buffer_is_dirty_and_q_bang_rolls_back_every_file() {
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();
        kernel.editor_keys(id, "x:n!<CR>", me).await.unwrap();
        kernel.editor_keys(id, "x", me).await.unwrap();
        kernel.editor_keys(id, ":w<CR>", me).await.unwrap();
        let st = kernel.editor_keys(id, ":q<CR>", me).await.unwrap();
        assert_eq!(
            st.message.as_deref(),
            Some("No write since last change for buffer \"/mem/a.txt\"")
        );
        assert_eq!(kernel.editor_list().len(), 1, ":q must not close");

        kernel.editor_keys(id, "x", me).await.unwrap();
        kernel.editor_keys(id, ":q!<CR>", me).await.unwrap();
        assert!(kernel.editor_list().is_empty());
        assert_eq!(kernel.file_cache().try_read_content("/mem/a.txt").await.unwrap(), "alpha\none");
        assert_eq!(kernel.file_cache().try_read_content("/mem/b.txt").await.unwrap(), "eta\ntwo");
    }

    #[tokio::test]
    async fn zz_saves_but_keeps_the_session_open_while_another_file_is_dirty() {
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();
        kernel.editor_keys(id, "x:n!<CR>x", me).await.unwrap();
        for close in ["ZZ", ":wq<CR>", ":x<CR>"] {
            kernel.editor_keys(id, "x", me).await.unwrap();
            let st = kernel.editor_keys(id, close, me).await.unwrap();
            assert_eq!(
                st.message.as_deref(),
                Some("No write since last change for buffer \"/mem/a.txt\""),
                "{close}"
            );
            assert!(!st.dirty, "{close} saved the current file");
            assert_eq!(kernel.editor_list().len(), 1, "{close} must not close");
        }
        assert_eq!(disk(&kernel, "/mem/b.txt").await, "\ntwo", "each close form wrote its edit");

        kernel.editor_keys(id, ":N<CR>:w<CR>", me).await.unwrap();
        kernel.editor_keys(id, "ZZ", me).await.unwrap();
        assert!(kernel.editor_list().is_empty(), "ZZ closes once nothing else is dirty");
        assert_eq!(disk(&kernel, "/mem/a.txt").await, "lpha\none");
    }

    /// One session per file, per person: `vi` on a file already in one of
    /// the person's sessions joins it there and appends the rest.
    #[tokio::test]
    async fn opening_a_file_in_your_own_session_joins_it_and_appends_the_rest() {
        let kernel = kernel_with_three_files().await;
        let (ann, model) = (PrincipalId::new(), PrincipalId::new());
        let (first, _) = kernel.editor_open_list(&abc()[..2], Some(opener_for(ann))).await.unwrap();

        let paths = vec!["/mem/c.txt".to_string(), "/mem/b.txt".to_string()];
        let (joined, st) = kernel.editor_open_signaled(&paths, Some(opener_for(ann))).await.unwrap();
        assert_eq!(joined, first, "the open lands on the existing session");
        assert_eq!((st.path.as_str(), st.arg_index, st.arg_count), ("/mem/b.txt", 1, 3));
        let st = kernel.editor_keys(joined, ":args<CR>", ann).await.unwrap();
        assert_eq!(st.message.as_deref(), Some("/mem/a.txt [/mem/b.txt] /mem/c.txt"));

        let (other, _) = kernel.editor_open_list(&abc()[1..2], Some(opener_for(model))).await.unwrap();
        assert_ne!(other, first, "another player's session is never joined");
        let (headless, _) = kernel.editor_open_list(&abc()[1..2], None).await.unwrap();
        assert_ne!(headless, first, "a headless open joins nothing");
        assert_eq!(kernel.editor_list().len(), 3);
    }

    /// Joining moves off a dirty buffer without discarding it.
    #[tokio::test]
    async fn joining_keeps_a_dirty_current_buffer_hidden() {
        let kernel = kernel_with_three_files().await;
        let ann = PrincipalId::new();
        let (id, _) = kernel.editor_open_list(&abc(), Some(opener_for(ann))).await.unwrap();
        kernel.editor_keys(id, "x", ann).await.unwrap();
        let (joined, st) =
            kernel.editor_open_list(&["/mem/c.txt".to_string()], Some(opener_for(ann))).await.unwrap();
        assert_eq!((joined, st.path.as_str()), (id, "/mem/c.txt"));
        let st = kernel.editor_keys(id, ":first<CR>", ann).await.unwrap();
        assert_eq!((st.text.as_str(), st.dirty), ("lpha\none", true));
    }

    /// Each visited file is pinned in the file cache while the session
    /// holds it, and every pin is released on close.
    #[tokio::test]
    async fn every_visited_file_is_pinned_until_the_session_closes() {
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();
        kernel.editor_keys(id, ":n<CR>", me).await.unwrap();
        for path in ["/mem/a.txt", "/mem/b.txt"] {
            assert!(
                kernel.file_cache().invalidate_document(path).is_err(),
                "{path} is pinned while the session holds it"
            );
        }
        kernel.editor_keys(id, ":q<CR>", me).await.unwrap();
        assert!(kernel.editor_list().is_empty());
        for path in ["/mem/a.txt", "/mem/b.txt"] {
            kernel
                .file_cache()
                .invalidate_document(path)
                .unwrap_or_else(|e| panic!("{path} must be unpinned after close: {e}"));
        }
    }

    /// A peer's write merges into a hidden buffer too, so the file shows it
    /// when visited, and the entanglement guard keeps `:q!` off it.
    #[tokio::test]
    async fn a_hidden_buffer_merges_a_peers_write_and_q_bang_leaves_it() {
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();
        kernel.editor_keys(id, ":n<CR>", me).await.unwrap();

        let (peer, _) = kernel.editor_open("/mem/a.txt").await.unwrap();
        kernel.editor_keys(peer, "iPEER<Esc>", me).await.unwrap();
        kernel.editor_keys(peer, ":q!<CR>", me).await.unwrap();
        let target = crate::editor::resolve_editor_target("/mem/a.txt", kernel.file_cache())
            .await
            .unwrap();
        kernel.editor_reconcile_block(target.context_id, target.block_id);

        let st = kernel.editor_keys(id, ":N<CR>", me).await.unwrap();
        assert_eq!(st.text, "PEERalpha\none", "the hidden buffer merged the peer's write");
        kernel.editor_keys(id, ":q!<CR>", me).await.unwrap();
        assert_eq!(
            kernel.file_cache().try_read_content("/mem/a.txt").await.unwrap(),
            "PEERalpha\none",
            "a :q! never retracts a peer's work"
        );
    }
}
