//! The Kernel: core primitive of kaijutsu.
//!
//! A kernel owns:
//! - A VFS (MountTable)
//! - Durable context and block state
//! - Tools (execution engines)
//! - LLM providers (for model access)

use crate::runtime::context_shell::ShellIdentity;
use async_trait::async_trait;
use kaijutsu_types::{ContextId, PrincipalId};
use std::path::Path;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::RwLock;

use kaijutsu_cas::FileStore;

use crate::peers::{InvokeRequest, PeerConfig, PeerError, PeerInfo, PeerRegistry};
use crate::drift::{SharedDriftRouter, shared_drift_router};
use crate::execution::{ExecContext, ExecResult};
use crate::flows::{
    SharedBlockFlowBus, SharedEditorFlowBus, SharedLedgerFlowBus, SharedTurnFlowBus,
    shared_block_flow_bus, shared_editor_flow_bus, shared_ledger_flow_bus, shared_turn_flow_bus,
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

/// The Kernel: fundamental primitive of kaijutsu.
///
/// Everything is a kernel. A kernel:
/// - Owns `/` in its VFS
/// - Can mount worktrees, repos, other kernels
/// - Holds contexts and their block logs
pub struct Kernel {
    /// Stable kernel identity — set at construction from the KernelDb
    /// singleton row, immutable thereafter. Used by the wire layer for
    /// `ping`/`bind_kernel` so clients can detect kernel changes.
    id: kaijutsu_types::KernelId,
    /// VFS mount table.
    vfs: Arc<MountTable>,
    /// Human-readable kernel name.
    name: RwLock<String>,
    /// LLM provider registry (behind RwLock for interior mutability).
    llm: RwLock<LlmRegistry>,
    /// Peer registry. A synchronous lock: the registry never awaits while
    /// held, and a connection's `Drop` detaches through it.
    peers: parking_lot::RwLock<PeerRegistry>,
    /// FlowBus for block events.
    block_flows: SharedBlockFlowBus,
    /// FlowBus for autonomous turn requests (headless drive). Kernel-side
    /// callers publish here; the server drains it and runs the LLM turn.
    turn_flows: SharedTurnFlowBus,
    /// DriftRouter for cross-context communication.
    drift: SharedDriftRouter,
    /// Content-addressed store for binary blobs (images, etc.).
    cas: Arc<FileStore>,
    /// `/r` client-shares registry (`docs/slash-r.md`) — session-scoped,
    /// in-memory bookkeeping of live reverse-SFTP sessions. Shared between
    /// the `ShareFs` `VfsOps` backend mounted at `/r` (routing/serving) and
    /// the SSH server's `kaijutsu-share` subsystem arm (registration on
    /// channel-up, unregistration on channel-down) — one `Arc`, two
    /// consumers, no other coupling between them.
    share_registry: Arc<crate::vfs::ShareRegistry>,
    /// Sink-fed MIDI presence (`docs/midi-next.md` "Presence is sink-fed").
    /// **Ephemeral on purpose**: in-memory only, so a restarted kernel with no
    /// sinks connected truthfully knows nothing about what is plugged in.
    /// Written solely by `reportMidiPresence` (the app matches, the kernel
    /// records); read by `kj midi list/show` and, through the read-only
    /// `MidiPresenceFs` mounted at `/run/midi`, by kaish/kai/file tools.
    midi_presence: Arc<crate::midi_presence::MidiPresenceStore>,
    /// Sink-fed audio inventory (`docs/audio-daemon.md` "One inventory
    /// owner"). Ephemeral on purpose, same reasoning as `midi_presence`.
    /// Written solely by `reportAudioInventory` (the daemon observes, the
    /// kernel records); read by, through the read-only `AudioInventoryFs`
    /// mounted at `/run/audio`, kaish/kai/file tools and the app's patch bay.
    audio_inventory: Arc<crate::audio_inventory::AudioInventoryStore>,
    /// Connection → MIDI exchange channel (`docs/midi-next.md` "SysEx: the
    /// exchange pattern"). The addressed counterpart to `midi_presence`'s
    /// records: presence says WHICH connection has a device, this says how to
    /// ask that connection a question. Ephemeral and connection-bound for the
    /// same reason — a sink that goes away can't answer.
    midi_exchange: Arc<crate::midi_exchange::MidiExchangeRegistry>,
    /// Image generation backend registry.
    image_backends: RwLock<crate::image::ImageBackendRegistry>,
    /// MCP-centric tool broker (Phase 1; sits alongside the old `tools`
    /// registry until M4 swaps call sites).
    broker: Arc<Broker>,
    /// MCP servers connected clients declared for one context each
    /// (`docs/acp.md`, "Client-declared MCP servers"). Ephemeral: they live
    /// only as long as a declaring connection.
    context_mcp: crate::mcp::ContextMcpServers,
    /// Kernel-wide timeout policy: kaish-script bounds, LLM streaming,
    /// MCP connect/handshake. Per-instance MCP `call_timeout` overrides live
    /// on `InstancePolicy`.
    timeouts: kaijutsu_types::TimeoutPolicy,
    /// Interactive or headless; fixed at construction (`with_mode`).
    mode: KernelMode,
    /// The kernel's block store. Owned at construction (`new`/`with_flows`
    /// take it as a parameter) rather than wired in after the fact — a
    /// `Kernel` that hands out `file_cache()` before anything else can reach
    /// it is structurally impossible, since both are built together in the
    /// constructor. `blocks()` exposes it so callers take the kernel's
    /// instance instead of building a second one.
    blocks: crate::block_store::SharedBlockStore,
    /// Shared file-document cache, built at construction over `blocks` +
    /// the kernel VFS + the `KernelDb` handle passed to `new`/`with_flows`.
    /// Both the MCP `builtin.file` tools and the kaish `MountBackend`
    /// resolve through this one instance so a single real file maps to a
    /// single kernel document regardless of surface — there is exactly one
    /// `FileDocumentCache` per kernel, never a lazily-built second one.
    file_cache: Arc<crate::file_tools::FileDocumentCache>,
    /// Direct handle to the same `KernelDb` that `blocks` and `file_cache`
    /// are built over — a clone of the one `Arc<Mutex<>>` passed to
    /// `new`/`with_flows`, not a second store. Exposed so a mount like
    /// `/v/swap` (docs/file-buffers.md) that needs a durable-table query
    /// neither `blocks()` nor `file_cache()` surface (`list_dirty_file_buffers`)
    /// can reach it without opening its own connection.
    db: Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>,
    /// Per-context hyoushigi timelines — the live open future for contexts that
    /// own a beat (musician, audio). A context is **armed** by inserting it here;
    /// a context with no entry (every coder) has no timeline and costs nothing.
    /// The beat scheduler in `kaijutsu-server` pumps these; the turn-completion
    /// handler schedules cells onto them. Sharded by `ContextId`, each behind a
    /// sync mutex (see [`SharedTimeline`]).
    timelines: dashmap::DashMap<kaijutsu_types::ContextId, crate::hyoushigi::SharedTimeline>,
    /// Per-**track** hyoushigi timelines — (`docs/tracks.md`): the clock's
    /// open future + committed score live on the TRACK now, not the producing
    /// context, so the timeline never leaves when a producer detaches/rotates
    /// (continuity is free) and N producers attached to one track share one open
    /// future serialized at this `SharedTimeline`'s lock (the per-track sequencer).
    /// Armed once on track creation; survives context detach; dropped only on track
    /// teardown. Coexists with `timelines` (per-context, for coders) during the
    /// Stage-2 cut. Keyed by `TrackId` like `timelines` is by `ContextId`.
    track_timelines: dashmap::DashMap<kaijutsu_types::TrackId, crate::hyoushigi::SharedTimeline>,
    /// Ingress to the beat scheduler. Installed by the server at startup (the
    /// scheduler lives there, since it needs the block store too). Kernel-side rc
    /// code arms/disarms musician contexts by sending here; absent in embedded /
    /// test setups with no scheduler, where sends are simply no-ops.
    beat_ingress: OnceLock<tokio::sync::mpsc::UnboundedSender<crate::hyoushigi::BeatRequest>>,
    /// RAII guard for a `new_ephemeral()` data dir: removes the throwaway dir
    /// when the kernel drops, so repeated test runs don't accumulate `kj-eph-*`
    /// dirs (each holding a full CAS + DB) in `/tmp`. `None` for kernels rooted
    /// at a caller-provided `data_dir` (production, embedded). `Arc` keeps the dir
    /// alive until the last clone of this guard drops.
    temp_cleanup: Option<std::sync::Arc<TempDirGuard>>,
    /// What the council server is believed to hold (`council/sync.rs`).
    council_sync: crate::council::sync::CouncilSync,
    /// Each model endpoint's limit, in-flight slots, and cooldown, shared by
    /// every provider and council call (`llm/endpoint.rs`).
    endpoints: crate::llm::endpoint::Endpoints,
    /// Signed-in model credentials; see [`Self::credentials`].
    credentials: Arc<crate::llm::chatgpt::credentials::Credentials>,
    /// Open in-app editor sessions (`vi`/`kj vi`). The registry is
    /// kernel-owned so any peer can drive it and the app renders it. Behind a
    /// sync mutex because every editor op is synchronous — modalkit's `!Send`
    /// `EditorCore` never crosses an await (see [`crate::editor::SendSessions`]).
    editor_sessions: parking_lot::Mutex<crate::editor::SendSessions>,
    /// Board-backed editor sessions (`kj board edit|reply|post --vi`).
    /// Sessions present here bypass `file_cache` pin/dirty/flush/unpin and
    /// commit to the board on `:w` instead, dropping their scratch document on close.
    board_editors: parking_lot::Mutex<
        std::collections::HashMap<crate::editor::EditorSessionId, crate::editor::BoardEditorBinding>,
    >,
    /// FlowBus for editor-session state changes — the push channel the app
    /// renders from. `editor_keys`/`editor_save` publish `StateChanged`,
    /// `editor_quit` publishes `Closed`; the server's `subscribe_editor` bridge
    /// serializes these onto the `EditorEvents` capnp callback.
    editor_flows: SharedEditorFlowBus,
    /// FlowBus for approval-ledger change notifications — the push channel
    /// that replaces polling `kj ledger list` and hoping. Published by
    /// [`Self::notify_ledger_changed`] after a ledger mutation commits;
    /// the server's `subscribe_ledger_events` bridge coalesces and forwards
    /// them onto the `LedgerEvents` capnp callback.
    ///
    /// Its own bus rather than a topic on `block_flows` because a ledger
    /// change belongs to no context — the whole reason `subscribeLedgerEvents`
    /// is kernel-wide — and the context feed's delivery filter drops anything
    /// that cannot name one.
    ledger_flows: SharedLedgerFlowBus,
    /// Durable shell receipts and context-owned kaish jobs.
    shell_operations: Arc<crate::shell_operations::ShellOperationRegistry>,
    /// Durable rc results and the live owners of post-execution write faults.
    rc_settlements: crate::rc::settlement::RcSettlements,
    turn_state: Arc<crate::runtime::turn_state::TurnState>,
    /// Model turns waiting on their own asks (`runtime/held_asks.rs`).
    held_asks: crate::runtime::held_asks::HeldAsks,
    /// The worker pool that runs commands, model turns, rc lifecycle runs and
    /// approval delivery. Started at construction: the beat's clock thread
    /// reaches the funnel through `beat::fire_lifecycle`, and starting a thread
    /// there would make the pulse wait. A start failure is kept and returned by
    /// every `spawn_runtime_task`.
    runtime_pool: Result<crate::runtime::worker::RuntimePool, String>,
    approval_delivery: OnceLock<Result<(), String>>,
    /// The pool's one cancellation token. Every task holds a child of it, so a
    /// failed task on any thread stops admission on all of them.
    runtime_worker_shutdown: tokio_util::sync::CancellationToken,
    /// The bound Claude Code peer inbox (`cc_inbox.rs`, `docs/cc-peer.md`
    /// "Order from here: kernel wiring of the inbox"). `OnceLock` like
    /// `beat_ingress`/`file_cache`: the server binds the real socket and
    /// installs it once at startup, after the kernel exists, so no test
    /// kernel binds one unless it explicitly asks — a socket bind on every
    /// `new`/`new_ephemeral`/`with_flows` call would race dozens of
    /// concurrently-running test kernels over the same runtime directory.
    cc_inbox: OnceLock<Arc<crate::cc_inbox::CcInboxHandle>>,
    /// The host file watcher behind `kj watch`.
    path_watcher: crate::path_watch::PathWatcher,
    /// Ephemeral per-context HUD telemetry (`hud.rs`).
    hud: crate::hud::KernelHudStore,
}

/// Removes its directory on drop. A tiny owned guard so `new_ephemeral()` test
/// kernels self-clean their throwaway data dir instead of leaking it for the
/// process lifetime (the `/tmp` inode accumulation that bites repeated local
/// test runs).
struct TempDirGuard(std::path::PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        // Best-effort: a failed cleanup must never panic a dropping kernel.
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

/// Per-subscription lossless queue depth for the kernel's flow buses.
///
/// Resolved once per kernel from [`crate::flows::FLOW_QUEUE_DEPTH_ENV`], falling
/// back to [`crate::flows::DEFAULT_ORDERED_QUEUE_DEPTH`]. It is the one knob on
/// the backpressure story: how much memory a stalled subscriber may hold before
/// it is cut off (see `flows.rs` for the sizing rationale).
fn default_flow_capacity() -> usize {
    crate::flows::configured_queue_depth()
}

/// How one key batch of `Kernel::editor_keys_checked` ended.
enum EditorBatchEnd {
    /// The batch closed the session; the last state before close.
    Closed(crate::editor::EditorState, Option<kaijutsu_editor::Yank>),
    /// The session is open. `go` is a move the batch requested, and `rest`
    /// the keys after the intent that ended the batch, which run next in the
    /// current buffer (the one a move landed on).
    Open {
        message: Option<String>,
        go: Option<(kaijutsu_editor::ArgMove, bool)>,
        rest: Option<kaijutsu_editor::PendingKeys>,
        yank: Option<kaijutsu_editor::Yank>,
    },
}

/// The answer to a key batch: the session's state, and the text the keys
/// yanked, if they did. The yank goes to the player that sent the keys, who
/// writes it to their system clipboard; it is never published on the
/// session's push channel.
#[derive(Debug, Clone)]
pub struct EditorKeysReply {
    pub state: crate::editor::EditorState,
    pub yank: Option<kaijutsu_editor::Yank>,
}

/// The vi status-line text for a failed editor flush. One source for all three
/// editor flush sites (`editor_keys`' `Updated` and `Closed` arms,
/// `editor_save`) — the strings are published text a model and a human both
/// read, and three hand-copied versions drift.
///
/// W12 is vim's "changed since reading it": disk moved past the buffer's load
/// generation, so a plain `:w` refuses and `:w!` overrides.
/// `UnacknowledgedSwap` and `NotCached` each get their own message — every
/// non-W12 case used to collapse into one "E212: Can't open file for
/// writing" that also interpolated the `FlushError`'s own text, which for
/// `UnacknowledgedSwap` and `NotCached` names internal call sites
/// (`docs/audits/2026-08-20-editor-fileio.md` "BUGS B2"). Only `Backend`
/// (a genuine write/store failure) still reads as E212. `kernel_id` names
/// the `/v/swap` mount this kernel's own recovered buffers live under. See
/// `docs/file-buffers.md`.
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
             (docs/file-buffers.md) — `kj swap ack {path}` keeps it and allows \
             the write, or `kj swap discard {path}` drops it",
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
    /// Resolve the CAS base path from a data_dir.
    fn cas_for_data_dir(data_dir: &Path) -> Arc<FileStore> {
        Arc::new(FileStore::at_path(data_dir.join("cas")))
    }

    /// Create a new kernel with the given name.
    ///
    /// `data_dir` is the kernel's on-disk data directory; the frontend owns
    /// resolving it (XDG, config flag, etc.) — the kernel never defaults it,
    /// so a process can't accidentally write into the user's real store. CAS
    /// lives at `{data_dir}/cas/` and creates directories lazily on first write.
    ///
    /// `blocks` and `db` are the kernel's block store and `KernelDb` handle —
    /// the caller builds them (so `blocks` can share a `FlowBus` with other
    /// components; see [`Self::with_flows`]) and `Kernel` owns them from this
    /// point on, using them to build the one [`FileDocumentCache`](crate::file_tools::FileDocumentCache)
    /// every surface shares (`file_cache()`).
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

    /// Create a kernel rooted at a throwaway, per-call temp directory.
    ///
    /// For tests and short-lived tooling that need a real on-disk `data_dir`
    /// but must never touch the user's XDG store or share CAS state with any
    /// other kernel. Each call mints a unique `kj-eph-<id>/` under the system
    /// temp dir, isolating every kernel from every other. The dir is removed
    /// when the kernel drops (a `TempDirGuard` on `temp_cleanup`), so repeated
    /// test runs don't accumulate `kj-eph-*` dirs in `/tmp`.
    ///
    /// Opens a real file-backed `KernelDb` under that same temp dir via
    /// `KernelDb::open` directly (never `KernelDb::temporary()` — this
    /// function already mints and owns the temp dir, so calling `temporary()`
    /// too would only nest a second, redundant one inside it) and builds its
    /// own block store over it, so callers that just want a working kernel
    /// need no db plumbing of their own. `blocks()`/`file_cache()` expose
    /// them for callers that need to share the same instances.
    pub async fn new_ephemeral(name: impl Into<String>) -> Self {
        Self::new_ephemeral_with_threads(name, crate::runtime::worker::default_pool_threads()).await
    }

    /// [`Self::new_ephemeral`] with the worker pool sized explicitly. Tests that
    /// observe dispatch across threads, or that want one thread, state the
    /// count here; everything else takes the default.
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

    /// Create a new kernel with a shared FlowBus.
    ///
    /// Use this when you need to share the flow bus with other components
    /// (like BlockStore) before creating the kernel. `blocks` and `db` are the
    /// same pair `new` takes — the caller builds the block store (sharing
    /// `block_flows` with it), then builds the kernel with it.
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

    /// [`Self::with_flows`] with the worker pool sized explicitly. The pool
    /// starts here, so the count is a construction parameter rather than a
    /// builder: a kernel never runs without its pool.
    pub async fn with_flows_and_threads(
        id: kaijutsu_types::KernelId,
        name: impl Into<String>,
        block_flows: SharedBlockFlowBus,
        data_dir: &Path,
        blocks: crate::block_store::SharedBlockStore,
        db: Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>,
        runtime_threads: usize,
    ) -> Self {
        let name = name.into();
        let vfs = Arc::new(MountTable::new());
        let file_cache = Arc::new(crate::file_tools::FileDocumentCache::new(
            blocks.clone(),
            vfs.clone(),
            db.clone(),
        ));
        let rc_settlements = crate::rc::settlement::RcSettlements::new(
            db.clone(),
            blocks.clone(),
        );
        let runtime_worker_shutdown = tokio_util::sync::CancellationToken::new();
        let runtime_pool = crate::runtime::worker::RuntimePool::start(
            runtime_threads, runtime_worker_shutdown.clone());

        let kernel = Self {
            id,
            vfs,
            name: RwLock::new(name),
            llm: RwLock::new(LlmRegistry::new()),
            peers: parking_lot::RwLock::new(PeerRegistry::new()),
            block_flows,
            turn_flows: shared_turn_flow_bus(default_flow_capacity()),
            drift: shared_drift_router(),
            cas: Self::cas_for_data_dir(data_dir),
            share_registry: Arc::new(crate::vfs::ShareRegistry::new()),
            midi_presence: Arc::new(crate::midi_presence::MidiPresenceStore::new()),
            audio_inventory: Arc::new(crate::audio_inventory::AudioInventoryStore::new()),
            midi_exchange: Arc::new(crate::midi_exchange::MidiExchangeRegistry::new()),
            image_backends: RwLock::new(crate::image::ImageBackendRegistry::new()),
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
            temp_cleanup: None,
            council_sync: crate::council::sync::CouncilSync::default(),
            endpoints: crate::llm::endpoint::Endpoints::default(),
            credentials: Arc::new(crate::llm::chatgpt::credentials::Credentials::at(data_dir.join("credentials"))),
            editor_sessions: parking_lot::Mutex::new(crate::editor::SendSessions({
                let mut sessions = crate::editor::EditorSessions::new();
                sessions.set_register_loader(Self::register_loader(db.clone()));
                sessions
            })),
            board_editors: parking_lot::Mutex::new(std::collections::HashMap::new()),
            editor_flows: shared_editor_flow_bus(default_flow_capacity()),
            ledger_flows: shared_ledger_flow_bus(default_flow_capacity()),
            shell_operations: {
                let operations = crate::shell_operations::ShellOperationRegistry::new(db.clone())
                    .expect("initialize shell operation registry");
                operations.recover_result_reviews().expect("recover interrupted result reviews");
                Arc::new(operations)
            },
            rc_settlements,
            turn_state: Arc::new(crate::runtime::turn_state::TurnState::default()),
            held_asks: Default::default(),
            runtime_pool,
            approval_delivery: OnceLock::new(),
            runtime_worker_shutdown,
            cc_inbox: OnceLock::new(),
            path_watcher: Default::default(),
            hud: Default::default(),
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

    /// Model turns waiting on their own asks.
    pub(crate) fn held_asks(&self) -> &crate::runtime::held_asks::HeldAsks { &self.held_asks }

    /// Fail a model's gated call at once with `reason` instead of holding its
    /// turn, for a kernel where nobody can answer an ask.
    pub fn refuse_holds(&self, reason: &'static str) { self.held_asks.refuse(reason) }

    pub(crate) fn rc_settlements(&self) -> &crate::rc::settlement::RcSettlements {
        &self.rc_settlements
    }

    /// Admit a task to the worker pool. Work submitted from a pool thread runs
    /// on that same thread. Shutdown cancels its token and joins the task; each
    /// owner must finish its settlement before returning.
    pub(crate) fn spawn_runtime_task<F, W>(&self, work: W) -> Result<(), String>
    where F: std::future::Future<Output = ()> + 'static, W: FnOnce(tokio_util::sync::CancellationToken) -> F + Send + 'static {
        self.runtime_pool.as_ref().map_err(Clone::clone)?.submit(work)
    }

    /// Reserve a place in the worker pool before writing anything durable
    /// (`docs/resource-admission.md`, rule 1): a caller that must create an
    /// input block, consume a draft, register a receipt, or mint a
    /// `ContextAdmission` ahead of its own admitted work takes this first, does
    /// the write, then spends the held [`crate::runtime::RuntimeSlot`] with
    /// [`crate::runtime::RuntimeSlot::spawn`]. `pub` so the beat scheduler
    /// (`kaijutsu-server`) can hold one across `fire_lifecycle`'s own
    /// admission read and hand it to `runtime::rc_lifecycle::submit`. A
    /// refusal is immediate — this never waits.
    pub fn reserve_runtime_slot(&self) -> Result<crate::runtime::RuntimeSlot, String> {
        self.runtime_pool.as_ref().map_err(Clone::clone)?.reserve()
    }

    /// Exhaust the worker pool's admission for a test: every thread occupied
    /// and no reservation left, so a top-level submission attempted
    /// afterward is refused immediately. `pub` (behind `test-util`, like
    /// [`crate::kernel_db::KernelDb::temporary`]) so an integration test in
    /// another crate (`kaijutsu-server`) can reach it — `kj::test_helpers`
    /// is `pub(crate)` and stops at this crate's boundary. Send or drop the
    /// returned releases to free the pool. See `docs/resource-admission.md`.
    #[cfg(any(test, feature = "test-util"))]
    pub async fn fill_runtime_pool_for_test(&self) -> Vec<std::sync::mpsc::Sender<()>> {
        let mut releases = Vec::new();
        for _ in 0..self.runtime_threads() {
            let (entered, ready) = tokio::sync::oneshot::channel();
            let (release, held) = std::sync::mpsc::channel::<()>();
            self.spawn_runtime_task(move |_| async move {
                entered.send(()).unwrap();
                let _ = held.recv();
            }).expect("the worker pool must accept a parking task");
            ready.await.expect("a parking task must reach its thread");
            releases.push(release);
        }
        // Every thread is occupied, so each further reservation sits queued
        // behind one. Queue them until admission refuses; the count left
        // depends on long-lived occupants such as approval delivery, so the
        // loop reads the refusal rather than computing it.
        loop {
            let (release, held) = std::sync::mpsc::channel::<()>();
            if self.spawn_runtime_task(move |_| async move { let _ = held.recv(); }).is_err() {
                break;
            }
            releases.push(release);
        }
        releases
    }

    /// Threads in the worker pool, or zero when the pool failed to start.
    /// A test that must hold the pool busy parks one task on each thread;
    /// production code never chooses work by thread.
    pub fn runtime_threads(&self) -> usize {
        self.runtime_pool.as_ref().map(|pool| pool.worker_threads()).unwrap_or(0)
    }

    /// Start exactly one approval delivery subscription on the worker pool.
    /// Subscription and backlog reads finish before this returns.
    /// `run_delivery`'s unlocked state — the `woken` set and its check of a
    /// turn in flight before it seeds one — is correct only because this is the
    /// process's only delivery task. The pool must never start a second.
    pub fn start_approval_delivery(self: &Arc<Self>) -> Result<(), String> {
        if self.runtime_worker_shutdown.is_cancelled() {
            return Err("kernel runtime is shut down".into());
        }
        self.approval_delivery.get_or_init(|| crate::runtime::approval_resume::start(self)).clone()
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
        let joined = match &self.runtime_pool {
            Ok(pool) => pool.join().await,
            Err(error) => Err(error.clone()),
        };
        let retried = crate::runtime::command::retry_retained_outcomes(self, usize::MAX);
        let rc_retried = self.rc_settlements.retry_pending();
        let mut failures = self.shell_operations().retention_failures();
        failures.extend(self.rc_settlements.unresolved_failures());
        if let Err(error) = joined { failures.push(error); }
        if let Err(error) = retried { failures.push(error); }
        if let Err(error) = rc_retried { failures.push(error); }
        if failures.is_empty() { Ok(()) }
        else { Err(format!("kernel shutdown has unresolved work: {}", failures.join("; "))) }
    }

    /// Stable kernel identity.
    pub fn id(&self) -> kaijutsu_types::KernelId {
        self.id
    }

    /// Get the MCP tool broker (Phase 1).
    pub fn broker(&self) -> &Arc<Broker> {
        &self.broker
    }

    /// MCP servers connected clients declared for one context each.
    pub fn context_mcp(&self) -> &crate::mcp::ContextMcpServers {
        &self.context_mcp
    }

    /// The host `PATH` this kernel process started with — the `$PATH` seed for
    /// exec-granted shells (kaish never reads OS env itself; see
    /// `ExternalExec`). Captured once on first use and frozen: the kernel
    /// process env is stable, and a snapshot keeps every materialized shell
    /// seeing the same search path for the kernel's lifetime.
    pub fn host_path(&self) -> Option<&str> {
        static HOST_PATH: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        HOST_PATH
            .get_or_init(|| std::env::var("PATH").ok())
            .as_deref()
    }

    /// Kernel-wide timeout policy: the defaults. The LLM pair
    /// (`llm_request_timeout`, `llm_idle_timeout`) is overridden per backend
    /// by `kj backend set --request-timeout/--idle-timeout`; the rest is
    /// read-only today.
    pub fn timeouts(&self) -> &kaijutsu_types::TimeoutPolicy {
        &self.timeouts
    }

    /// Builder-style override for the kernel-wide timeout policy. **Must be
    /// called pre-`Arc::new`** — consumes `self` so the type system rejects
    /// post-wrap mutation (production code holds `Arc<Kernel>` and can't get
    /// `&mut`, so a setter method would be unreachable in practice and
    /// misleading to future maintainers).
    ///
    /// Used today by `KjDispatcher::test_dispatcher_with_timeouts`; a config
    /// load for the non-LLM timeouts would use the same construction shape.
    pub fn with_timeouts(mut self, policy: kaijutsu_types::TimeoutPolicy) -> Self {
        self.timeouts = policy;
        self
    }

    /// Whether this kernel runs interactive or headless.
    pub fn mode(&self) -> KernelMode {
        self.mode
    }

    /// Builder-style mode. Must be called pre-`Arc::new`, like
    /// `with_timeouts`: the mode is fixed for the kernel's lifetime.
    pub fn with_mode(mut self, mode: KernelMode) -> Self {
        self.mode = mode;
        self
    }

    /// Builder-style attach of a throwaway-dir cleanup guard (test support).
    /// The given dir is removed when the kernel drops — use it to root a kernel
    /// (and any sibling test scaffolding, e.g. a mounted `/config/rc` tree) under
    /// one temp dir that self-cleans, instead of leaking it for the process
    /// lifetime. Must be called pre-`Arc::new` (consumes `self`, like
    /// `with_timeouts`). `new_ephemeral` sets this for you; this is for tests
    /// that root a kernel via `new`/`with_flows` at their own temp dir.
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
        tool_ctx: &ExecContext,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ExecResult, crate::mcp::McpError> {
        use crate::mcp::{CallContext, KernelCallParams, McpError, ToolContent, TraceContext};

        // Deny-by-default: use whatever binding the context has (assigned by
        // its rc `create`/`fork` lifecycle). No first-touch permissive seeding
        // — an unbound context grants nothing.
        let broker = self.broker.clone();
        let seed_ctx = CallContext::new(
            tool_ctx.principal_id,
            tool_ctx.context_id,
            tool_ctx.session_id,
            tool_ctx.kernel_id,
        )
        .with_actor(tool_ctx.actor_id, tool_ctx.reviewer_id);

        // Surface a genuine binding-fetch failure (a real DB read error) as
        // this call's own error instead of letting it silently collapse to
        // an empty (deny-all) binding — that used to surface later as a
        // confusing `ToolNotFound` for a tool the loadout actually grants,
        // naming a typo instead of a storage fault. This also warms the same
        // in-memory binding cache `list_visible_tools` reads below, so the
        // happy path pays no extra DB round trip for the check.
        broker.binding_checked(&tool_ctx.context_id).await?;

        // The resolver needs the sticky `name_map` populated/refreshed
        // against the current binding — kick `list_visible_tools` and
        // resolve straight from its output (the same `name_map` entries
        // `ContextToolBinding::resolve` would read) instead of re-fetching
        // the binding a second time.
        let visible = broker
            .list_visible_tools(tool_ctx.context_id, &seed_ctx)
            .await?;
        // Names visible to this context, captured before `visible` is
        // consumed below — both error branches on the `None` arm need them
        // to tell the caller what it could call instead.
        let visible_names: Vec<String> = visible.iter().map(|(name, _)| name.clone()).collect();
        let (instance, tool) = match visible
            .into_iter()
            .find(|(visible_name, _)| visible_name == tool_name)
        {
            Some((_, kt)) => (kt.instance, kt.name),
            None => {
                // `tool_name` isn't visible to this context. That's either a
                // typo/hallucinated name (never existed anywhere) or a real,
                // registered tool this context's loadout/binding just
                // doesn't grant — deny-by-default filtering makes both look
                // identical here. Check the unfiltered registry (a handful
                // of servers, walked only on this error path) so the caller
                // learns which, instead of a bare "not found" that reads
                // like a typo when it was really a capability decision.
                let known = self
                    .list_all_registered_tools()
                    .await
                    .into_iter()
                    .any(|(name, _, _, _)| name == tool_name);
                let (available, total) = crate::mcp::error::tool_name_list(visible_names);
                return Err(if known {
                    McpError::LoadoutDenied {
                        context: tool_ctx.context_id,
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
                });
            }
        };

        let arguments: serde_json::Value = if params_json.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(params_json).map_err(McpError::InvalidParams)?
        };

        let mut call_ctx = CallContext::new(
            tool_ctx.principal_id,
            tool_ctx.context_id,
            tool_ctx.session_id,
            tool_ctx.kernel_id,
        )
        .with_actor(tool_ctx.actor_id, tool_ctx.reviewer_id)
        .with_trace(TraceContext::from_current_span());
        call_ctx.publishes_pair = tool_ctx.publishes_pair;
        call_ctx.tool_call = tool_ctx.tool_call;
        if let Some(cwd) = tool_ctx.cwd.clone() {
            call_ctx = call_ctx.with_cwd(cwd);
        }

        let result = broker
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
            // A tool that produced a body said what went wrong in it — the
            // body IS the report, and moving it to the stderr slot invites
            // the caller to prefix it ("Error: {stderr}"), which corrupts a
            // structured body like the shell envelope
            // (`docs/shell-envelope.md`). Keep the body where a body goes and
            // let the exit code carry the failure. A tool with nothing to say
            // still reports through stderr, unchanged.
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

    /// Enumerate every tool currently registered on the broker, without
    /// binding filtering. Returns `(tool_name, instance, schema,
    /// description)` quadruples. Dispatch uses this global list only to
    /// distinguish an unknown name from a tool omitted by the loadout.
    async fn list_all_registered_tools(
        &self,
    ) -> Vec<(String, crate::mcp::InstanceId, serde_json::Value, Option<String>)> {
        use crate::mcp::CallContext;
        let broker = self.broker.clone();
        let ctx = CallContext::new(
            PrincipalId::system(),
            kaijutsu_types::ContextId::new(),
            kaijutsu_types::SessionId::new(),
            kaijutsu_types::KernelId::new(),
        );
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
    /// Auto-populates the binding on first call. Returns `(name, schema,
    /// description)` triples suitable for LLM tool-definition construction.
    ///
    /// Propagates a broker failure rather than swallowing it into an empty
    /// `Vec` — a broken binding used to silently present the LLM a
    /// tool-less context with no log, indistinguishable from a context that
    /// legitimately has no grants. Both production callers
    /// (`get_tool_schemas` RPC, `llm_stream::build_tool_definitions`) are
    /// already set up to fail their request/turn loudly on a broker error,
    /// so propagating here was the contained fix — no new fallback path to
    /// invent at either call site.
    pub async fn list_tool_defs_via_broker(
        &self,
        context_id: kaijutsu_types::ContextId,
        principal_id: PrincipalId,
    ) -> crate::mcp::McpResult<Vec<(String, serde_json::Value, Option<String>)>> {
        use crate::mcp::CallContext;

        // Deny-by-default: list whatever the context's binding (assigned by its
        // rc lifecycle) allows. No first-touch permissive seeding.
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
        Ok(visible
            .into_iter()
            .map(|(visible_name, kt)| (visible_name, kt.input_schema, kt.description))
            .collect())
    }

    /// Register the Phase 1 builtin virtual MCP servers
    /// (`BlockToolsServer`, `FileToolsServer`, `KernelInfoServer`) on the
    /// broker.
    ///
    /// Callers pass the `SharedBlockStore` + `FileDocumentCache` they already
    /// have (the kernel does not own a `BlockStore`). Safe to call multiple
    /// times — subsequent calls replace the previous registrations.
    ///
    /// Registered under: `builtin.block`, `builtin.file`, `builtin.kernel_info`.
    pub async fn register_builtin_mcp_servers(
        &self,
        documents: crate::block_store::SharedBlockStore,
        file_cache: Arc<crate::file_tools::FileDocumentCache>,
        workspace_guard: Option<crate::file_tools::WorkspaceGuard>,
        kernel_db: Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>,
    ) -> crate::mcp::McpResult<()> {
        use crate::mcp::servers::{
            BlockToolsServer, BuiltinBindingsServer, BuiltinHooksServer, BuiltinResourcesServer,
            BuiltinTasksServer, BuiltinTurnServer, FileToolsServer, KernelInfoServer,
            notes::BuiltinNotesServer,
        };
        use crate::mcp::servers::bindings_builtin::KERNEL_TOOLS_URI;
        use crate::mcp::{InstancePolicy, KernelNotification};
        use crate::mcp::server_like::ServerNotification;

        // Wire the block store into the broker so Phase 2 notification
        // emission can reach bound contexts (D-37). Done before registering
        // so the initial tool snapshots are captured but `register_silently`
        // suppresses the bootstrap ToolAdded noise (D-38).
        self.broker.set_documents(documents.clone()).await;

        // Wire the kernel DB so `ContextToolBinding`s persist (and survive
        // restart) and so binding reads (e.g. fork inheritance via
        // `get_context_binding`) see what `set_binding` wrote.
        self.broker.set_db(kernel_db.clone()).await;

        self.broker
            .register_silently(
                Arc::new(BlockToolsServer::new(documents.clone(), self.cas.clone(), self.vfs.clone())),
                InstancePolicy::for_kernel(self),
            )
            .await?;

        // builtin.tasks — task/plan grooming (household-agent arc,
        // docs/tasks.md): task_create/update/complete/cancel/list. A
        // sibling of builtin.block, not an extension — see tasks.rs's
        // module doc for why it's a separate curated instance.
        self.broker
            .register_silently(
                Arc::new(BuiltinTasksServer::new(documents.clone())),
                InstancePolicy::for_kernel(self),
            )
            .await?;

        self.broker
            .register_silently(
                Arc::new(FileToolsServer::new(
                    file_cache,
                    self.vfs.clone(),
                    workspace_guard,
                    crate::mcp::servers::ImageStore { documents, cas: self.cas.clone(), turns: self.turn_state.clone() },
                )),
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

        // builtin.turn — `done`, which ends a task. Opt-in: `*` does not
        // cover it (`binding::OPT_IN_INSTANCES`).
        self.broker
            .register_silently(Arc::new(BuiltinTurnServer::new().with_kernel_db(kernel_db.clone())), InstancePolicy::for_kernel(self))
            .await?;

        // Phase 3 (D-41): builtin.resources admin server. Weak<Broker> avoids
        // the Arc cycle (broker owns the instance arc, instance refers back).
        self.broker
            .register_silently(
                Arc::new(BuiltinResourcesServer::new(Arc::downgrade(&self.broker))),
                InstancePolicy::for_kernel(self),
            )
            .await?;

        // Phase 4: builtin.hooks admin server. Same Weak<Broker> pattern.
        // Exposes hook_add / hook_remove / hook_list / hook_inspect so
        // every admin path (LLM / kaish / kj CLI) speaks MCP (D-14).
        self.broker
            .register_silently(
                Arc::new(BuiltinHooksServer::new(Arc::downgrade(&self.broker))),
                InstancePolicy::for_kernel(self),
            )
            .await?;

        // Phase 5 (D-55): builtin.bindings admin server + kj://kernel/tools
        // resource. The bridge task subscribes to kernel-level ToolsChanged
        // events (fired by `register_inner`/`unregister`) and forwards them
        // to the bindings server's notif channel as `ResourceUpdated`, so
        // subscribers to `kj://kernel/tools` see a child Resource block via
        // the Phase 3 coalescer pipeline. Subscribe BEFORE the bindings
        // server registers so no ToolsChanged event from its own
        // registration is lost; the bridge task is spawned immediately so
        // the receiver drains the broadcast channel as events arrive.
        let bindings_server = Arc::new(BuiltinBindingsServer::new(Arc::downgrade(&self.broker)));
        let bridge_rx = self.broker.notifications();
        let bridge_tx = bindings_server.resource_update_sender();
        tokio::spawn(async move {
            let mut rx = bridge_rx;
            loop {
                match rx.recv().await {
                    Ok(KernelNotification::ToolsChanged { .. }) => {
                        // Drop-on-no-subscribers is fine: if nobody has read
                        // kj://kernel/tools, there's no resource parent to
                        // thread a child under.
                        let _ = bridge_tx.send(ServerNotification::ResourceUpdated {
                            uri: KERNEL_TOOLS_URI.to_string(),
                        });
                    }
                    Ok(_) => {} // other KernelNotification variants irrelevant
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                }
            }
        });
        self.broker
            .register_silently(bindings_server, InstancePolicy::for_kernel(self))
            .await?;

        // M3-D2: builtin.tool_search — keyword search across the calling
        // context's visible tools. Holds Weak<Broker> to avoid cycles.
        let tool_search_server = Arc::new(
            crate::mcp::servers::BuiltinToolSearchServer::new(Arc::downgrade(&self.broker)),
        );
        self.broker
            .register_silently(tool_search_server, InstancePolicy::for_kernel(self))
            .await?;

        // M3-D5: builtin.policy — get/set per-instance InstancePolicy.
        let policy_server = Arc::new(
            crate::mcp::servers::BuiltinPolicyServer::new(Arc::downgrade(&self.broker)),
        );
        self.broker
            .register_silently(policy_server, InstancePolicy::for_kernel(self))
            .await?;

        // builtin.shell — the in-kernel projection of the `shell` facade as a
        // broker tool (`ShellServer::new`, tool name `shell`), giving the
        // native LLM agent the writable shell. Gated by `facade:shell` via
        // FACADE_PROJECTED_INSTANCES so one capability covers RPC, MCP, and
        // broker tool calls. Both shell instances use
        // `InstancePolicy::for_shell` so the broker cap sits above the longest
        // command a call may request.
        let shell_server = Arc::new(
            crate::mcp::servers::ShellServer::new(Arc::downgrade(&self.broker)),
        );
        self.broker
            .register_silently(shell_server, InstancePolicy::for_shell(self))
            .await?;

        // builtin.shell_readonly — the read-only twin
        // (`ShellServer::new_read_only`, tool name `shell_readonly`) for roles
        // that must not mutate state or spawn host commands (`toolie`,
        // `companion` check-ins). Projected by `facade:shell_readonly`. Each
        // shipped character grants one shell facade, never both.
        let shell_readonly_server = Arc::new(
            crate::mcp::servers::ShellServer::new_read_only(Arc::downgrade(&self.broker)),
        );
        self.broker
            .register_silently(shell_readonly_server, InstancePolicy::for_shell(self))
            .await?;

        // Context-owned shell operation inspection and cancellation.
        let background_server = Arc::new(
            crate::mcp::servers::ShellOperationsServer::new(Arc::downgrade(&self.broker)),
        );
        self.broker
            .register_silently(background_server, InstancePolicy::for_kernel(self))
            .await?;

        Ok(())
    }

    /// Get the block flows bus.
    pub fn block_flows(&self) -> &SharedBlockFlowBus {
        &self.block_flows
    }

    /// Get the editor flows bus — the editor-state push channel. The server's
    /// `subscribe_editor` bridge subscribes here and forwards to a client.
    pub fn editor_flows(&self) -> &SharedEditorFlowBus {
        &self.editor_flows
    }

    /// Get the turn flows bus (autonomous turn requests).
    pub fn turn_flows(&self) -> &SharedTurnFlowBus {
        &self.turn_flows
    }

    /// Get the approval-ledger flows bus. The server's
    /// `subscribe_ledger_events` bridge subscribes here; the publishing side
    /// is [`crate::kj::gate::announce_ledger_change`], which lives with the
    /// `KernelDb` handle it needs to read the committed generation back.
    pub fn ledger_flows(&self) -> &SharedLedgerFlowBus {
        &self.ledger_flows
    }

    /// Get the drift router.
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

    /// Interrupt a context: record the durable interrupt fact first, then
    /// stop any accepted turn. DB-first so a shell completion racing this
    /// call cannot claim an automatic resume once this returns — see
    /// `docs/issues.md`, "An interrupt does not end a continuation". `by`
    /// is the principal recorded as having interrupted the continuation;
    /// it never overwrites `signed_off_at`, which is the performer's own
    /// `kj handoff signoff` close. Both `kj interrupt` and the RPC
    /// `interruptContext` call this one method.
    pub fn interrupt_context(
        &self,
        context_id: kaijutsu_types::ContextId,
        immediate: bool,
        by: kaijutsu_types::PrincipalId,
    ) -> Result<InterruptOutcome, String> {
        let now = kaijutsu_types::now_millis() as i64;
        let continuation_closed = self
            .kernel_db()
            .lock()
            .record_continuation_interrupt(context_id, by, now)
            .map_err(|e| e.to_string())?;
        let turn_interrupted = self.turn_state.interrupt(context_id, immediate);
        Ok(InterruptOutcome { turn_interrupted, continuation_closed })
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

    /// Get the content-addressed store.
    pub fn cas(&self) -> &Arc<FileStore> {
        &self.cas
    }

    /// Where an external MCP server attaches the images it returns: this
    /// kernel's CAS and block store.
    pub fn image_store(&self) -> crate::mcp::servers::ImageStore {
        crate::mcp::servers::ImageStore {
            documents: self.blocks().clone(),
            cas: self.cas.clone(),
            turns: self.turn_state.clone(),
        }
    }

    /// The sink-fed MIDI presence store (`docs/midi-next.md` "Presence is
    /// sink-fed") — ephemeral, in-memory, `/run/midi`'s backing state.
    pub fn midi_presence(&self) -> &Arc<crate::midi_presence::MidiPresenceStore> {
        &self.midi_presence
    }

    /// The sink-fed audio inventory store (`docs/audio-daemon.md` "One
    /// inventory owner") — ephemeral, in-memory, `/run/audio`'s backing
    /// state.
    pub fn audio_inventory(&self) -> &Arc<crate::audio_inventory::AudioInventoryStore> {
        &self.audio_inventory
    }

    /// The MIDI exchange registry (`docs/midi-next.md` "SysEx: the exchange
    /// pattern") — how the kernel asks ONE sink a bounded question.
    pub fn midi_exchange(&self) -> &Arc<crate::midi_exchange::MidiExchangeRegistry> {
        &self.midi_exchange
    }

    /// Get the `/r` client-shares registry (`docs/slash-r.md`).
    pub fn share_registry(&self) -> &Arc<crate::vfs::ShareRegistry> {
        &self.share_registry
    }

    /// Get durable shell receipts and their context-owned kaish jobs.
    pub fn shell_operations(&self) -> &Arc<crate::shell_operations::ShellOperationRegistry> {
        &self.shell_operations
    }

    pub fn context_job_manager(&self, context_id: ContextId) -> Arc<kaish_kernel::scheduler::JobManager> {
        self.shell_operations.context_job_manager(context_id)
    }

    /// Get the image backend registry.
    pub fn image_backends(&self) -> &RwLock<crate::image::ImageBackendRegistry> {
        &self.image_backends
    }

    // ========================================================================
    // Hyoushigi timelines (the beat substrate)
    // ========================================================================

    /// Arm a context with a hyoushigi timeline driven by `clock`, registering
    /// the production resolvers onto it and seeding its playhead to `seed`.
    /// Idempotent: a context already armed keeps its live timeline (we never
    /// clobber an open future), so re-arming is a no-op that returns the existing
    /// handle.
    ///
    /// `seed` positions the playhead so musical time stays globally monotone per
    /// context across restarts/rotations (design §4). It is applied **inside**
    /// `or_insert_with` — only on the freshly-constructed (virgin-by-construction)
    /// timeline — so an idempotent re-arm of a LIVE timeline never re-seeds or
    /// rewinds the playhead, preserving the "never clobber an open future"
    /// contract above. `seed_playhead` is virgin-only and `.expect()`s here
    /// because the timeline is brand new; a non-virgin seed would be a kernel bug
    /// (crash over corruption), not a recoverable condition.
    ///
    /// Arming is the *only* thing that gives a context a timeline — a coder is
    /// never armed, so it has no entry and the beat scheduler never wakes for
    /// it ("paused is no heap entry").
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
                // Virgin by construction: this closure only fires when the entry
                // is absent, so the seed always lands on a fresh timeline. A
                // re-arm hits the existing entry and skips this block entirely —
                // that is exactly how re-arm avoids re-seeding a live playhead.
                tl.seed_playhead(seed)
                    .expect("freshly-constructed timeline must be virgin for seed_playhead");
                Arc::new(parking_lot::Mutex::new(tl))
            })
            .clone()
    }

    /// Look up a context's timeline, if it is armed. Returns `None` for every
    /// un-armed context (lookup never arms).
    pub fn timeline(
        &self,
        context_id: kaijutsu_types::ContextId,
    ) -> Option<crate::hyoushigi::SharedTimeline> {
        self.timelines.get(&context_id).map(|e| e.value().clone())
    }

    /// Disarm a context: drop its timeline and its open future. Used when a
    /// context is archived. The beat scheduler skips a context with no entry.
    pub fn disarm_timeline(&self, context_id: kaijutsu_types::ContextId) {
        self.timelines.remove(&context_id);
    }

    // --- per-track timeline registry (docs/tracks.md) ---------------
    //
    // The clock + open future + committed score live on the TRACK now. These are
    // the `TrackId`-keyed twins of the per-context arm/lookup/disarm above. The
    // beat scheduler arms a track once (on first attach / track creation), pumps
    // it each beat, and disarms it only on track teardown — NOT on context
    // detach, so the timeline (and continuity) never leaves when a producer
    // rotates out. Model score admission and materialization route here via
    // the cell's/attachment's `TrackId`.

    /// Arm a track's timeline: idempotent create-and-seed, keyed by `TrackId`.
    /// First call constructs a fresh, resolver-registered timeline and seeds its
    /// playhead (virgin by construction, like [`arm_timeline`]); a re-arm hits the
    /// existing entry and leaves the live playhead untouched. Returns the shared
    /// handle either way.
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

    /// Look up a track's timeline, if it is armed. Returns `None` for an un-armed
    /// track (lookup never arms).
    pub fn track_timeline(
        &self,
        track_id: &kaijutsu_types::TrackId,
    ) -> Option<crate::hyoushigi::SharedTimeline> {
        self.track_timelines.get(track_id).map(|e| e.value().clone())
    }

    /// Disarm a track: drop its timeline and its open future. Used on **track
    /// teardown**, never on a context detach (the whole point of moving the clock
    /// onto the track is that it outlives any one producer).
    pub fn disarm_track_timeline(&self, track_id: &kaijutsu_types::TrackId) {
        self.track_timelines.remove(track_id);
    }

    /// Install the beat-scheduler ingress. Called once by the server at startup.
    /// Returns whether it was set (false if already installed).
    pub fn set_beat_ingress(
        &self,
        tx: tokio::sync::mpsc::UnboundedSender<crate::hyoushigi::BeatRequest>,
    ) -> bool {
        self.beat_ingress.set(tx).is_ok()
    }

    /// Install the bound Claude Code peer inbox. Called once by the server at
    /// startup, after a successful [`crate::cc_inbox::CcInboxHandle::bind`].
    /// Returns whether it was set (`false` if already installed) — same
    /// once-only shape as [`Self::set_beat_ingress`].
    pub fn set_cc_inbox(&self, handle: Arc<crate::cc_inbox::CcInboxHandle>) -> bool {
        self.cc_inbox.set(handle).is_ok()
    }

    /// The bound Claude Code peer inbox, if the server installed one.
    /// `None` in every test/embedded kernel and in a production kernel whose
    /// bind attempt failed (logged loudly at bind time, never silently) —
    /// callers must treat absence as "no inbox this run", not as an error.
    pub fn cc_inbox(&self) -> Option<&Arc<crate::cc_inbox::CcInboxHandle>> {
        self.cc_inbox.get()
    }

    /// Send a fire-and-forget command to the beat scheduler, if one is installed.
    /// Returns whether it was delivered — `false` when no scheduler is wired
    /// (embedded/test) or the scheduler has shut down. Callers decide whether
    /// that's fatal; arming a musician with no scheduler simply means it never
    /// beats (no silent corruption, just no beat). Use [`send_beat_request`] when
    /// you need to know whether the scheduler actually applied the command.
    ///
    /// [`send_beat_request`]: Self::send_beat_request
    pub fn send_beat_command(&self, cmd: crate::hyoushigi::BeatCommand) -> bool {
        match self.beat_ingress.get() {
            Some(tx) => tx.send(cmd.into()).is_ok(),
            None => false,
        }
    }

    /// Send a command and get a receiver for the scheduler's [`BeatAck`] — the
    /// truthful outcome (`Ok` applied, `Err(reason)` no-op, e.g. not armed). The
    /// scheduler owns the armed map, so this is how `kj transport` reports what
    /// really happened instead of blindly claiming success. `None` when no
    /// scheduler is wired or it has shut down (same meaning as `send_beat_command`
    /// returning `false`).
    ///
    /// [`BeatAck`]: crate::hyoushigi::BeatAck
    pub fn send_beat_request(
        &self,
        cmd: crate::hyoushigi::BeatCommand,
    ) -> Option<tokio::sync::oneshot::Receiver<crate::hyoushigi::BeatAck>> {
        let tx = self.beat_ingress.get()?;
        let (reply, reply_rx) = tokio::sync::oneshot::channel();
        let request = crate::hyoushigi::BeatRequest::Command { command: cmd, reply: Some(reply) };
        match tx.send(request) {
            Ok(()) => Some(reply_rx),
            Err(_) => None, // scheduler dropped its receiver
        }
    }

    /// Forward one clock reference to the beat scheduler (`docs/midi.md` M3
    /// — the `reportClockEstimate` wire verb). Fire-and-forget: returns
    /// whether it was delivered, same contract as [`send_beat_command`].
    ///
    /// [`send_beat_command`]: Self::send_beat_command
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
                .send(crate::hyoushigi::BeatRequest::ClockEstimate {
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

    /// Ship a captured-MIDI batch to the beat scheduler for commit onto the
    /// capture context's track (`docs/midi.md` M2 — the `commitCapture` wire
    /// verb). The scheduler owns the quantization anchor, so the work happens
    /// there; the receiver yields the landed block id or a loud refusal.
    /// `None` when no scheduler is wired (embedded/test) or it has shut down.
    pub fn send_capture_commit(
        &self,
        context_id: kaijutsu_types::ContextId,
        payload: Vec<u8>,
        played_by: kaijutsu_types::PrincipalId,
    ) -> Option<tokio::sync::oneshot::Receiver<Result<kaijutsu_types::BlockId, String>>> {
        let tx = self.beat_ingress.get()?;
        let (reply, reply_rx) = tokio::sync::oneshot::channel();
        let request = crate::hyoushigi::BeatRequest::CommitCapture {
            context_id,
            payload,
            played_by,
            reply,
        };
        match tx.send(request) {
            Ok(()) => Some(reply_rx),
            Err(_) => None, // scheduler dropped its receiver
        }
    }

    /// Ask the beat scheduler for a live snapshot of every track (the
    /// `listTracks` wire surface reads this — the in-memory truth, not the
    /// lagging persisted row). `None` when no scheduler is wired
    /// (embedded/test) or it has shut down.
    pub fn request_track_snapshot(
        &self,
    ) -> Option<tokio::sync::oneshot::Receiver<Vec<crate::hyoushigi::TrackSnapshot>>> {
        let tx = self.beat_ingress.get()?;
        let (reply, reply_rx) = tokio::sync::oneshot::channel();
        match tx.send(crate::hyoushigi::BeatRequest::Snapshot { reply }) {
            Ok(()) => Some(reply_rx),
            Err(_) => None, // scheduler dropped its receiver
        }
    }

    // ========================================================================
    // Identity
    // ========================================================================

    /// Get the kernel name.
    pub async fn name(&self) -> String {
        self.name.read().await.clone()
    }

    /// Set the kernel name.
    pub async fn set_name(&self, name: impl Into<String>) {
        *self.name.write().await = name.into();
    }

    // ========================================================================
    // VFS
    // ========================================================================

    /// Get the VFS mount table.
    pub fn vfs(&self) -> &Arc<MountTable> {
        &self.vfs
    }

    /// Recursive snapshot listing with generation stamps — FSN world
    /// stage-0/1 plumbing (`docs/scenes/vfs.md`). Thin delegate to
    /// [`MountTable::snapshot`], which documents caps, error policy,
    /// generation policy, and the `ignored` classification's known gaps.
    pub async fn snapshot(
        &self,
        path: &Path,
        depth: u32,
        max_entries: u32,
    ) -> VfsResult<crate::vfs::SnapshotResult> {
        self.vfs.snapshot(path, depth, max_entries).await
    }

    /// The kernel's block store, built at construction. Callers that need a
    /// `SharedBlockStore` paired with this kernel should take this one rather
    /// than building a second instance over the same documents.
    pub fn blocks(&self) -> &crate::block_store::SharedBlockStore {
        &self.blocks
    }

    /// The shared file-document cache, built at construction over `blocks()`
    /// + the kernel VFS + the `KernelDb` handle passed to `new`/`with_flows`.
    /// There is exactly one instance for the kernel's lifetime.
    pub fn file_cache(&self) -> &Arc<crate::file_tools::FileDocumentCache> {
        &self.file_cache
    }

    /// Each model endpoint's limit, in-flight slots, and cooldown. Every
    /// outbound model request takes a slot here first.
    pub fn endpoints(&self) -> &crate::llm::endpoint::Endpoints {
        &self.endpoints
    }

    /// Signed-in model credentials (`chatgpt` backends), kept under the
    /// kernel's data directory.
    pub fn credentials(&self) -> &Arc<crate::llm::chatgpt::credentials::Credentials> {
        &self.credentials
    }

    /// What the council server is believed to hold for this kernel.
    pub(crate) fn council_sync(&self) -> &crate::council::sync::CouncilSync {
        &self.council_sync
    }

    /// Builds and pins the council v2 seats the gate config names, in the
    /// background, and lets each pinner forget the seats nothing current
    /// reaches before it sends its set (`docs/council.md`, "Council v2
    /// seats"). A serving kernel calls it once at startup; failures are
    /// logged, and the first decision builds what is missing.
    pub fn start_council_seats(self: &Arc<Self>) {
        self.council_sync.serve(self);
        let kernel = self.clone();
        tokio::spawn(async move { crate::council::sync::build_seats(&kernel).await });
    }

    /// The kernel's `KernelDb` handle — the same instance `blocks()` and
    /// `file_cache()` are built over, not a second connection. Callers that
    /// need a durable-table query neither of those surfaces exposes (e.g.
    /// `list_dirty_file_buffers` for `/v/swap`, docs/file-buffers.md) take
    /// this rather than opening their own `KernelDb`.
    pub fn kernel_db(&self) -> &Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>> {
        &self.db
    }

    /// The host file watcher behind `kj watch`.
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
                caller.actor_id,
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
                self.board_editors.lock().insert(id, binding);
                self.signal_open_editor(id, &state, None).await;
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

    /// Open an in-app editor on `path`, binding to the kernel file-doc that
    /// owns its text. Returns the session handle + initial state; fails loud
    /// if the path names no editable document.
    pub async fn editor_open(
        &self,
        path: &str,
    ) -> Result<(crate::editor::EditorSessionId, crate::editor::EditorState), String> {
        self.editor_open_as(path, None).await
    }

    /// Open an editor recording the [`EditorOpener`](crate::editor::EditorOpener)
    /// on the session, so `fg` can re-foreground it for that principal and
    /// `:r !cmd` can shell out in the opener's context. The signaled front doors
    /// (`vi`, `kj vi`) pass the caller here.
    ///
    /// Pins the file-document cache entry for the session's lifetime (P1,
    /// `docs/issues.md` "Tech-debt audits, 2026-08-20"; `docs/file-buffers.md`).
    /// Before this, a session held no reference into the cache, so unrelated
    /// reads of *other* paths could evict its entry while the buffer sat
    /// clean — `mark_dirty`/`flush_one` then silently no-op'd on the
    /// now-uncached path, so `:w` reported success and wrote nothing.
    /// `editor_keys`' `Closed` arm and [`editor_quit`](Self::editor_quit)
    /// release the pin when the session closes.
    pub async fn editor_open_as(
        &self,
        path: &str,
        opener: Option<crate::editor::EditorOpener>,
    ) -> Result<(crate::editor::EditorSessionId, crate::editor::EditorState), String> {
        self.editor_open_list(&[path.to_string()], opener).await
    }

    /// Open an editor over the argument list `paths` (`vi a b c`). The first
    /// file loads now; the others load when first visited.
    ///
    /// One session per file, per person: when one of `paths` is already in a
    /// session the same opener principal opened, that session is joined on
    /// the first such file instead, and the other paths are appended to its
    /// list. A dirty current buffer stays dirty and hidden, as with `:n!`.
    /// Another principal's session, or a headless one, is never joined. See
    /// `docs/vi.md`, "The argument list".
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
            state.message = join_notes(state.message.take(), self.recovery_notice(paths));
            state.message = join_notes(state.message.take(), self.write_editor_recovery(id));
        }
        Ok((id, state))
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
        let message = join_notes(message, self.recovery_notice(paths));
        let message = join_notes(message, self.write_editor_recovery(id));
        let state = self.publish_current_editor_state(id, message)?;
        Ok((id, state))
    }

    /// Move a session through its argument list (`:n`, `:N`, `:first`,
    /// `:last`, `:e`), resolving and pinning a file on its first visit. The
    /// resolve is the async step and runs outside the sessions lock.
    ///
    /// The outer `Err` is a session or infrastructure failure. The inner
    /// `Err` is a refusal for the status line: a dirty buffer without `!`,
    /// a move past either end, or a file that cannot be opened; nothing
    /// moved. The inner `Ok` carries a notice that other sessions hold the
    /// file just loaded.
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

    /// Feed keys to an open session, mirroring the edits onto the kernel block.
    /// Publishes the new state on the editor push channel so every renderer of
    /// this session updates. A `ZZ`/`ZQ` in the batch saves/discards and closes
    /// the session (modalkit disambiguates it from an inserted `ZZ`), publishing
    /// `Closed` instead — so a key forwarder never needs to detect quit itself.
    ///
    /// For a **file-backed** session (`docs/file-buffers.md`): an edit that
    /// leaves the buffer dirty records the durable swap marker
    /// (`file_cache.mark_dirty`) so unsaved work survives a restart; a batch
    /// that executed a checkpoint (`:w`/`:wq`/`:x`/`ZZ`) flushes to disk
    /// (`file_cache.flush_one_guarded`) instead — refusing on the W12
    /// changed-under-us condition unless `:w!` set `update.forced`.
    ///
    /// Unrestricted (`can_write: true`) — the shape every caller in this
    /// crate outside `kj/vi.rs` uses. See
    /// [`editor_keys_checked`](Self::editor_keys_checked) for the gated
    /// entry point.
    pub async fn editor_keys(
        &self,
        id: crate::editor::EditorSessionId,
        keys: &str,
        actor: PrincipalId,
    ) -> Result<crate::editor::EditorState, String> {
        Ok(self.editor_keys_checked(id, keys, actor, true).await?.state)
    }

    /// [`editor_keys`](Self::editor_keys) with the yank the keys made: the
    /// latest one from any part of a batch the kernel split at a `:` line.
    pub async fn editor_keys_reply(
        &self,
        id: crate::editor::EditorSessionId,
        keys: &str,
        actor: PrincipalId,
    ) -> Result<EditorKeysReply, String> {
        self.editor_keys_checked(id, keys, actor, true).await
    }

    /// [`editor_keys`](Self::editor_keys), gated: `can_write` is the caller's
    /// `Capability::Editor` check, computed once by the caller (`kj vi
    /// keys`) and carried through. A write intent in this batch refuses
    /// inside [`EditorSessions::keys_checked`] when `can_write` is false — the
    /// buffer stays dirty and open, and its message names the missing
    /// capability — so this function's flush/checkpoint logic below is
    /// unreachable for a refused batch: `update.saved` only comes back true
    /// when the pure layer actually let a write through. See `docs/vi.md`.
    pub(crate) async fn editor_keys_checked(
        &self,
        id: crate::editor::EditorSessionId,
        keys: &str,
        actor: PrincipalId,
        can_write: bool,
    ) -> Result<EditorKeysReply, String> {
        // A batch stops at each intent for the kernel (a `:` line, `ZZ`,
        // `ZQ`): the kernel acts on it here — a move after the batch's write
        // landed — and the keys after it run as a further batch in the
        // current buffer, the one a move landed on. A status message from a
        // later step replaces an earlier one; one state is published at the
        // end.
        let mut input = crate::editor::BatchInput::Keys(keys);
        let mut message = None;
        let mut yank = None;
        loop {
            match self.editor_batch(id, input, actor, can_write).await? {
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

    /// One key batch of [`editor_keys_checked`](Self::editor_keys_checked):
    /// feed it, fulfill a `:r`, mark the swap row, flush a write, and close.
    async fn editor_batch(
        &self,
        id: crate::editor::EditorSessionId,
        input: crate::editor::BatchInput<'_>,
        actor: PrincipalId,
        can_write: bool,
    ) -> Result<EditorBatchEnd, String> {
        let blocks = self.blocks();
        // Feed the keys under one lock — a ZZ/ZQ in the batch drops the
        // session, so the outcome carries the path it ran in. A `:r` read
        // intent is taken here too (only when the session is still open),
        // then fulfilled below: the async fetch happens *outside* the lock,
        // so the `!Send` `EditorCore` never crosses an await (the
        // `SendSessions` invariant); only the fetched `String` does.
        let (outcome, io, io_cursor, io_opener, register_error) = {
            let mut sessions = self.editor_sessions.lock();
            let mut outcome = sessions.0.batch(id, input, blocks, actor, can_write)?;
            // The batch's register writes go to the table under the same
            // lock, so no other write lands between the batch and its row.
            let register_batch = match &mut outcome {
                crate::editor::KeysOutcome::Updated(u) | crate::editor::KeysOutcome::Closed(u) => {
                    std::mem::take(&mut u.registers)
                }
            };
            let register_error = self.commit_batch_registers(&mut sessions.0, actor, register_batch);
            let io = if matches!(outcome, crate::editor::KeysOutcome::Updated(_)) {
                sessions.0.take_io(id)
            } else {
                None
            };
            // Capture the buffer and cursor NOW (at `:r` submit), so a
            // keystroke or a move while the fetch awaits can't make the read
            // land at the wrong place (the "wandering cursor" race).
            let io_cursor = io.as_ref().and_then(|_| sessions.0.session_cursor(id));
            // The opener context, captured at submit too — `:r !cmd` shells out
            // in it (the caller's context/capabilities, not the edited block's).
            let io_opener = io.as_ref().and_then(|_| sessions.0.session_opener(id));
            (outcome, io, io_cursor, io_opener, register_error)
        };

        // No cache invalidation here. An editor edit lands *through* the
        // file cache, so the cached entry is the authority, not a stale
        // shadow of one — and `invalidate_document` deletes the backing
        // document, taking an unflushed edit with it. Invalidation is for
        // writes that bypass the cache (`kj rc add/rm`, `kj config reset`);
        // see `invalidate_config_file_cache`.
        match outcome {
            crate::editor::KeysOutcome::Updated(update) => {
                let fp = update.path.as_str();
                let mut message = join_notes(update.state.message.clone(), register_error);
                let mut go = update.go;
                // Fulfill a `:r` read: fetch the content, then splice it at
                // the buffer and cursor captured above. A failed fetch
                // (missing file, failed/denied command, no opener) is a
                // dialect-level failure: it reports on the `:` status line
                // and keeps the session open — same channel as an unknown
                // command or a bad `:s` regex. Hard errors out of here stay
                // reserved for session and infrastructure failures (no such
                // session, a block mirror failure); the app's session-lost
                // detection keys on exactly that distinction.
                if let Some(io) = io {
                    let (index, at) = io_cursor.ok_or_else(|| {
                        format!("{}: lost during ':r'", crate::editor::NO_SUCH_SESSION)
                    })?;
                    match self.fetch_editor_io(io, io_opener).await {
                        Ok(content) => {
                            self.editor_sessions
                                .lock()
                                .0
                                .insert_text(id, index, &content, at, blocks, actor)?;
                        }
                        Err(msg) => message = Some(msg),
                    }
                }
                let is_board = self.is_board_editor(id);
                if !is_board && self.editor_sessions.lock().0.buffer_dirty(id, update.buffer)? {
                    self.file_cache
                        .mark_dirty(fp)
                        .map_err(|e| format!("editor keys: failed to mark {fp} dirty: {e}"))?;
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
                // The session is already gone (ZZ/`:wq`/`:x`/ZQ dropped it
                // inside `EditorSessions::keys`, checkpointing before it did —
                // see `run_commands`) — there is no open session left to
                // report a flush failure on the status line, so it surfaces
                // as a hard error instead. This is the "infrastructure
                // failure" class `docs/vi.md` reserves for exactly this: the
                // app's session-lost detection keys on it, and here the
                // session genuinely IS lost — closed, with the write it
                // promised never landing. The swap row is left alone on
                // failure (same reasoning as the `Updated` arm above), so a
                // fresh `vi` on the path recovers the lost edit as a swap
                // instead of losing it.
                //
                // Same fix as the `Updated` arm above: a same-batch edit +
                // close (`ZZ`, `:wq`, `:x`) must mark the entry dirty before
                // this flush attempt runs, or `flush_one` finds a clean
                // entry and silently no-ops — the "gone either way" cleanup
                // below still must run, so a `mark_dirty` failure here folds
                // into the same reported-error path as a flush failure
                // rather than an early `?` return.
                //
                // `update.quit.rolled_back` marks dirty on top of
                // `update.saved`: a discard (`ZQ`, `:q!`) that actually
                // rewrote a block — it held unsaved changes at quit time —
                // rolls back via a raw `edit_text` call the file cache's
                // flush pipeline never sees, so the block can end up
                // disagreeing with disk with nothing tracking it
                // (docs/file-buffers.md). A discard never flushes, only
                // writes: nothing to send to disk, but the entry must become
                // a recoverable swap.
                let fp = update.path.as_str();
                let mark = update
                    .saved
                    .then_some(fp)
                    .into_iter()
                    .chain(update.quit.rolled_back.iter().map(String::as_str));
                let mut mark_err = None;
                for path in mark {
                    if let Err(e) = self.file_cache.mark_dirty(path) {
                        mark_err = Some(format!(
                            "editor keys: failed to mark {path} dirty before close: {e}"
                        ));
                        break;
                    }
                }
                let flush_err = if mark_err.is_none()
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

    /// Insert `text` at a session's cursor — the paste target
    /// (`crates/kaijutsu-tui/src/run.rs`'s alternate-screen paste; a paste on
    /// the draft or the `:` bar never reaches here). Mirrors the produced
    /// edit onto the kernel block and publishes the new state, same as
    /// [`editor_keys`](Self::editor_keys)'s plain-edit path.
    ///
    /// A paste carries no write intent (`ZZ`/`:w`/`:wq`), so there is
    /// nothing to gate on `Capability::Editor` and nothing to flush — only a
    /// dirty file-backed session records its swap marker, exactly like a
    /// plain keystroke edit. See
    /// [`EditorSessions::insert_at_cursor`](crate::editor::EditorSessions::insert_at_cursor)
    /// for the mode-preserving insert and the command-line refusal.
    pub fn editor_insert(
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
            && state.dirty
        {
            self.file_cache
                .mark_dirty(fp)
                .map_err(|e| format!("editor insert: failed to mark {fp} dirty: {e}"))?;
        }
        let state = self.publish_current_editor_state(id, state.message)?;
        Ok(state)
    }

    /// Fetch complete text before an editor splice. Shell reads run in the
    /// opener's context on the kernel runtime; failures leave the buffer intact.
    async fn fetch_editor_io(
        &self,
        io: kaijutsu_editor::EditorIo,
        opener: Option<crate::editor::EditorOpener>,
    ) -> Result<String, String> {
        match io {
            kaijutsu_editor::EditorIo::ReadFile(path) => self
                .file_cache()
                .try_read_content(&path)
                .await
                .map_err(|e| e.to_string()),
            kaijutsu_editor::EditorIo::ReadShell(cmd) => {
                // Headless opens cannot infer a working context or identity.
                let opener = opener.ok_or_else(|| {
                    format!(
                        "editor: ':r !{cmd}' needs an opener context — open via \
                         vi, or use Ctrl+Z to the shell"
                    )
                })?;
                let dispatcher = self.broker.kj_dispatcher().await.ok_or_else(|| {
                    "editor: ':r !cmd' unavailable — kj dispatcher not wired".to_string()
                })?;
                crate::runtime::editor_read::read_shell(dispatcher, ShellIdentity {
                    requester: opener.principal, performer: opener.performer, reviewer: opener.reviewer,
                    context: opener.context_id, session: opener.session_id,
                }, cmd.clone()).await.map_err(|e| format!("editor: ':r !{cmd}' failed: {e}"))
            }
        }
    }

    /// Current state of an open session.
    pub fn editor_state(
        &self,
        id: crate::editor::EditorSessionId,
    ) -> Result<crate::editor::EditorState, String> {
        self.editor_sessions.lock().0.state(id)
    }

    /// A census of every open editor session — `kj vi list`'s data source.
    pub fn editor_list(&self) -> Vec<crate::editor::EditorSessionInfo> {
        self.editor_sessions.lock().0.list()
    }

    /// `ZZ` (direct call) — flush to disk FIRST (`docs/file-buffers.md`) and
    /// only advance the checkpoint once the bytes land. The flush is
    /// W12-guarded and unforced (this call
    /// carries no `:w!` bang), so it refuses if disk moved under the buffer.
    /// Publishes the resulting state so renderers reflect it — clean on
    /// success, still dirty on failure.
    ///
    /// The session stays open on a flush failure: this is the direct-call
    /// path (the wire `editorSave`, `kj vi save`), not a `ZZ`/`:wq` that
    /// already dropped the session — so, unlike `editor_keys`' `Closed` arm,
    /// there is somewhere to report it. Mirrors `run_commands`' `Quit{force}`
    /// dialect-level refusal: the status line gets the message and the call
    /// still returns `Ok`. The swap row and cache entry are left alone on
    /// failure — see `editor_keys`'s `Updated` arm for why this differs from
    /// `mount_backend.rs`'s *external*-write rollback.
    ///
    /// **Not gated by `can_write` here.** `kj vi save` is the only
    /// production caller and it already denies at the dispatcher
    /// (`kj::vi::dispatch_vi`'s `Save` arm calls `require_cap` and
    /// returns before ever reaching the kernel), and the wire `editorSave`
    /// calls this unrestricted too — so a `can_write: false` path through
    /// this function was unreachable in practice. `editor_keys` earns its own
    /// `can_write` plumbing because one batch can mix a plain edit (ungated)
    /// with a write intent (`:w`, `ZZ`) discovered only once the key stream
    /// is parsed — there's no such ambiguity here: every call to `save` is
    /// itself the write intent, so gating once at the dispatcher, before the
    /// call, is the whole check. (There used to be a
    /// `pub(crate) editor_save_checked(id, can_write)` split mirroring
    /// `editor_keys`/`editor_keys_checked` — deleted as dead code once
    /// grepping every caller confirmed `can_write` was always `true`.)
    pub async fn editor_save(
        &self,
        id: crate::editor::EditorSessionId,
    ) -> Result<crate::editor::EditorState, String> {
        // The current file at the call: a move while the flush awaits must
        // not checkpoint a different buffer.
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
        } else if let Err(e) = self.file_cache.flush_one_guarded(&fp, false).await {
            Some(flush_error_message(&fp, &e, self.id()))
        } else {
            self.editor_sessions.lock().0.save_at(id, index)?;
            self.write_editor_recovery(id)
        };
        self.publish_current_editor_state(id, message)
    }

    /// `ZQ` — roll every loaded file back to its checkpoint and close the
    /// session. Publishes `Closed` so renderers drop the session. Returns
    /// what the close did: every loaded file and the ones rolled back.
    ///
    /// A rollback that actually rewrote the block (`EditorSessions::quit`'s
    /// `rolled_back` return) marks the file-cache entry dirty afterward
    /// (kaibo review of `d45e0484`/`4369bd77`/`f02f3688`, the `ack`-then-`ZQ`
    /// divergence): the rewrite lands via a raw `blocks.edit_text` call that
    /// bypasses the cache's own flush pipeline entirely, so without this the
    /// entry can be left claiming `dirty: false` while the block no longer
    /// matches what's on disk — e.g. after a `kj swap ack` flushed a *later*
    /// edit than the one this discard rolls back to. A stale `dirty: false`
    /// here isn't just wrong bookkeeping: it makes the rolled-back content
    /// permanently unflushable (`flush_one` on a clean entry silently
    /// no-ops) and, on a cold restart, drops the durable
    /// `dirty_file_buffers` row that this rollback's content needs to be
    /// recovered as a swap rather than quietly lost. `docs/file-buffers.md`
    /// rule 2 ("a dirty buffer is a swap file") only holds if every path
    /// that changes the block without flushing marks it dirty — this is one
    /// of them. Only fires when the block genuinely changed — a no-op
    /// rollback must not spuriously dirty an already-clean entry.
    pub fn editor_quit(
        &self,
        id: crate::editor::EditorSessionId,
        actor: PrincipalId,
    ) -> Result<crate::editor::QuitReport, String> {
        let mut report = self.editor_sessions.lock().0.quit(id, self.blocks(), actor)?;
        if let Some(binding) = self.board_editors.lock().remove(&id) {
            let _ = self.blocks().delete_document(binding.scratch_doc);
            report.rolled_back.clear();
            self.editor_flows.publish(crate::flows::EditorFlow::Closed {
                session_id: id.as_u64(),
            });
            return Ok(report);
        }
        // Any close deletes the session's recovery record.
        report.recovery_error = report.recovery.and_then(|rid| self.delete_editor_recovery(rid));
        let mut mark_err = None;
        for fp in &report.rolled_back {
            if let Err(e) = self.file_cache.mark_dirty(fp) {
                mark_err = Some(format!(
                    "editor quit: rollback landed but failed to mark {fp} dirty: {e}"
                ));
                break;
            }
        }
        // The session is gone — release the pin each file took when it
        // loaded (`editor_open_list`, `editor_move`; docs/file-buffers.md
        // P1) so eviction can reclaim the entries.
        for fp in &report.loaded {
            self.file_cache.unpin(fp, id.as_u64());
        }
        // Deliberately no cache invalidation — see `editor_keys`. The
        // unpin above is what used to let it through: `invalidate_document`
        // then deleted the document that had just received the rollback,
        // while the `dirty_file_buffers` row survived pointing at it.
        self.editor_flows.publish(crate::flows::EditorFlow::Closed {
            session_id: id.as_u64(),
        });
        match mark_err {
            Some(e) => Err(e),
            None => Ok(report),
        }
    }

    /// Close a session and settle what the close rolled back: the one close
    /// sequence `kj vi quit` and the wire `editorQuit` share.
    /// [`editor_quit`](Self::editor_quit) closes and marks; then each rolled
    /// back file whose text equals its disk text ends clean
    /// ([`editor_settle_rolled_back`](Self::editor_settle_rolled_back)). A
    /// settle failure is an `Err` after the session closed.
    pub async fn editor_close(
        &self,
        id: crate::editor::EditorSessionId,
        actor: PrincipalId,
    ) -> Result<crate::editor::QuitReport, String> {
        let report = self.editor_quit(id, actor)?;
        self.editor_settle_rolled_back(&report.rolled_back).await?;
        Ok(report)
    }

    /// After a close rolled buffers back: a file whose text now equals its
    /// text on disk ends clean with no swap marker, as after a flush. A file
    /// that differs from disk (it moved, or an acknowledged flush wrote later
    /// text) stays dirty, recoverable as a swap. `kj vi quit` and a `ZQ` batch
    /// call this after [`editor_quit`](Self::editor_quit)'s marking.
    pub async fn editor_settle_rolled_back(&self, paths: &[String]) -> Result<(), String> {
        for path in paths {
            self.file_cache
                .settle_if_disk_matches(path)
                .await
                .map_err(|e| format!("editor quit: rollback landed but {e}"))?;
        }
        Ok(())
    }

    /// Invalidate the shared [`FileDocumentCache`] shadow for a **config**
    /// path after a write that bypassed the cache entirely (`kj rc add/rm`,
    /// `kj config reset` — a raw VFS write straight to the host file).
    ///
    /// The cache's disk-generation staleness check (`try_get_or_load`) can't
    /// self-heal this: an rc write through a composition symlink doesn't
    /// necessarily move the mtime the check reads. Every such writer calls
    /// this so the next read reloads. A no-op for non-config paths.
    ///
    /// Returns the cache's refusal when an editor session holds the path
    /// (it may be a hidden file of the session's argument list): the copy
    /// stays as it was and reads keep serving it. The caller reports that to
    /// its own caller; the refusal is logged here as well.
    pub fn invalidate_config_file_cache(&self, path: &str) -> Result<(), String> {
        // Called from an open editor session and from callers with no
        // session in scope (`kj rc`/`kj config`, always on their own trees)
        // alike — the latter is why this stays a path predicate rather than
        // taking the fact as a parameter. `is_config_doc_root` is the one
        // place that predicate lives; see `docs/file-buffers.md`.
        if kaijutsu_types::paths::is_config_doc_root(path)
            && let Err(e) = self.file_cache.invalidate_document(path)
        {
            // The cache shadow is now inconsistent with the written config block;
            // a later kaish `cat` could serve stale text. Loud, not swallowed.
            tracing::warn!("failed to invalidate file cache for {path}: {e}");
            return Err(e);
        }
        Ok(())
    }

    /// Publish a session's state on the editor push channel, read and
    /// published under one hold of the sessions lock.
    ///
    /// Every `StateChanged` goes out this way, so the order of publications
    /// for a session is the order of its states: a state computed earlier
    /// (before a database write, a flush, or a `:r` fetch) never reaches a
    /// renderer after a newer one. `message` carries the transient status
    /// line of the caller's batch, which a fresh read does not have. The
    /// publish is a non-blocking send, safe under the lock. Returns the
    /// state that was published.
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
            });
        Ok(state)
    }

    /// Reconcile open editor sessions after a block's text changed underneath
    /// them (a sibling session, MCP edit, or streaming turn wrote it), and push
    /// the new state for every session that actually moved. Driven by the
    /// server's editor-reconciler task off the block flow; a no-op when nothing
    /// is bound to this block (the common case). A session's *own* mirror write
    /// is skipped (its buffer already matches), so this never echoes a
    /// self-edit. This is the remote-merge half of the push channel — the reason
    /// the editor channel is push, not poll (docs/vi.md step 1b).
    pub fn editor_reconcile_block(
        &self,
        context_id: kaijutsu_types::ContextId,
        block_id: kaijutsu_types::BlockId,
    ) {
        // Publish under the sessions lock, like every edit path
        // ([`publish_current_editor_state`](Self::publish_current_editor_state)).
        let mut sessions = self.editor_sessions.lock();
        let changed = sessions.0.reconcile_block(context_id, block_id, self.blocks());
        for (id, state) in &changed {
            self.editor_flows
                .publish(crate::flows::EditorFlow::StateChanged {
                    session_id: id.as_u64(),
                    state: state.clone(),
                });
        }
    }

    /// Mount a filesystem at the given path.
    /// Returns false if the mount table is frozen.
    pub async fn mount(
        &self,
        path: impl Into<std::path::PathBuf>,
        fs: impl VfsOps + 'static,
    ) -> bool {
        self.vfs.mount(path, fs).await
    }

    /// Mount a filesystem (already wrapped in Arc) at the given path.
    /// Returns false if the mount table is frozen.
    pub async fn mount_arc(
        &self,
        path: impl Into<std::path::PathBuf>,
        fs: Arc<dyn VfsOps>,
    ) -> bool {
        self.vfs.mount_arc(path, fs).await
    }

    /// Unmount a filesystem.
    pub async fn unmount(&self, path: impl AsRef<Path>) -> bool {
        self.vfs.unmount(path).await
    }

    /// Freeze the mount table — no more mount/unmount after this.
    pub fn freeze_mounts(&self) {
        self.vfs.freeze();
    }

    /// List all mounts.
    pub async fn list_mounts(&self) -> Vec<crate::vfs::MountInfo> {
        self.vfs.list_mounts().await
    }

    // ========================================================================
    // LLM Providers
    // ========================================================================

    /// Register an LLM provider.
    pub async fn register_llm(&self, name: impl Into<String>, provider: Arc<Provider>) {
        self.llm.write().await.register(name, provider);
    }

    /// Get the LLM registry (for direct access).
    pub fn llm(&self) -> &RwLock<LlmRegistry> {
        &self.llm
    }

    /// List registered LLM providers.
    pub async fn list_llm_providers(&self) -> Vec<String> {
        self.llm
            .read()
            .await
            .list()
            .into_iter()
            .map(|s| s.to_string())
            .collect()
    }

    // ========================================================================
    // Peers (drift navigation transport)
    // ========================================================================

    /// Attach a peer to this kernel.
    ///
    /// The optional `invoke_sender` enables kernel → peer invocation.
    pub async fn attach_peer(
        &self,
        config: PeerConfig,
        invoke_sender: Option<tokio::sync::mpsc::Sender<InvokeRequest>>,
    ) -> Result<PeerInfo, PeerError> {
        self.peers.write().attach(config, invoke_sender)
    }

    /// Invoke a peer by nick.
    ///
    /// Dispatches the request to the peer's registered channel and awaits
    /// the response. The kernel-side timeout (30s) is a safety net — the
    /// client-side timeout (15s) should fire first, producing a clean
    /// `Disconnected` rather than `Timeout`.
    pub async fn invoke_peer(
        &self,
        nick: &str,
        action: &str,
        params: Vec<u8>,
    ) -> Result<Vec<u8>, PeerError> {
        let sender = {
            let registry = self.peers.read();
            registry
                .get_invoke_sender(nick)
                .ok_or_else(|| PeerError::NotFound(nick.to_string()))?
        };
        // RwLock released before the async send
        let result = Self::send_invoke(&sender, action, params, nick).await;
        if matches!(result, Err(PeerError::Disconnected(_))) {
            // The bridge task is gone — the connection's drop should have
            // detached it, but reap as a backstop so a dead window can't
            // linger in the registry (and out of fan-out).
            self.peers.write().reap_closed();
        }
        result
    }

    /// Send one invoke request to an already-resolved peer channel and await the
    /// reply. Shared by [`invoke_peer`](Self::invoke_peer) (single nick target)
    /// and [`signal_open_editor`](Self::signal_open_editor) (principal fan-out).
    /// `label` is only for error context.
    async fn send_invoke(
        sender: &tokio::sync::mpsc::Sender<InvokeRequest>,
        action: &str,
        params: Vec<u8>,
        label: &str,
    ) -> Result<Vec<u8>, PeerError> {
        // Outermost hop of the peer ladder — see
        // `kaijutsu_types::timeout::peer`. The client and server bounds fire
        // before this one, by tested contract.
        const PEER_INVOKE_TIMEOUT: Duration = kaijutsu_types::timeout::peer::KERNEL_WAIT;

        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let request = InvokeRequest {
            action: action.to_string(),
            params,
            reply: reply_tx,
        };

        if sender.send(request).await.is_err() {
            return Err(PeerError::Disconnected(format!("{label}: channel closed")));
        }

        let response = tokio::time::timeout(PEER_INVOKE_TIMEOUT, reply_rx)
            .await
            .map_err(|_| {
                PeerError::Timeout(format!(
                    "{label}: no reply after {}s",
                    PEER_INVOKE_TIMEOUT.as_secs()
                ))
            })?
            .map_err(|_| PeerError::Disconnected(format!("{label}: handler dropped reply")))?;

        response.result.map_err(PeerError::InvocationFailed)
    }

    /// Signal app renderers to open on `session`/`path` — the `open_editor` peer
    /// nudge that pops a `Screen::Editor`. **Submitter-aware:** fans out to the
    /// submitter principal's app windows (the server-stamped principal — the
    /// app-id addressing infra), falling back to the well-known
    /// [`APP_PEER_NICK`](crate::editor::APP_PEER_NICK) when that principal owns
    /// no window (e.g. a model running `vi` headless).
    ///
    /// Best-effort: the editor session is already open, so a missing or
    /// unreachable renderer is **logged, never fatal** — a headless driver
    /// (`kj vi keys …`) needs no app. Observable (a warn line), not silent.
    ///
    /// Exact-window targeting (by the submitter's `instance`) is a follow-up:
    /// the app's `instance` is not yet threaded onto the execute path
    /// (`ConnectionState`→`ExecContext`), so principal fan-out is the current
    /// precision. See `docs/vi.md`.
    pub async fn signal_open_editor(
        &self,
        session: crate::editor::EditorSessionId,
        state: &crate::editor::EditorState,
        submitter: Option<kaijutsu_types::PrincipalId>,
    ) {
        // Carry the initial state in the signal so the renderer has text to draw
        // the instant it lands — no fetch, no race against the first push. Reuses
        // the shared `EditorState::to_json` shape, which carries the current
        // path; subsequent `editor.state_changed` pushes carry updates.
        let params_json = state.to_json(session);
        let params = match serde_json::to_vec(&params_json) {
            Ok(p) => p,
            Err(e) => {
                tracing::error!("open_editor: failed to encode signal params: {e}");
                return;
            }
        };

        // Target the submitter's app windows; fall back to the well-known nick.
        let targets = {
            let reg = self.peers.read();
            let by_principal = submitter
                .map(|p| reg.senders_by_principal(p))
                .unwrap_or_default();
            if by_principal.is_empty() {
                reg.get_invoke_sender(crate::editor::APP_PEER_NICK)
                    .into_iter()
                    .collect()
            } else {
                by_principal
            }
        };

        if targets.is_empty() {
            tracing::warn!(
                "open_editor: no app peer to signal for session {} (headless?) — \
                 the session is open; drive it with `kj vi keys {0} …`",
                session.as_u64()
            );
            return;
        }

        for sender in &targets {
            if let Err(e) = Self::send_invoke(sender, "open_editor", params.clone(), "open_editor").await
            {
                tracing::warn!("open_editor: signal to an app window failed (non-fatal): {e}");
            }
        }
    }

    /// [`editor_open`](Self::editor_open) **plus** the `open_editor` peer signal
    /// to the submitter's app windows. The ergonomic front doors (`vi`,
    /// `kj vi open`) use this so a human's `vi foo` pops a
    /// renderer; the wire `editorOpen` handler and tests call the plain
    /// `editor_open` (they are the renderer / a driver and need no nudge). One
    /// signal site, threaded the submitter principal from each door's caller.
    ///
    /// Takes the argument list `paths`; a joined session is the one signaled
    /// (`editor_open_list`).
    pub async fn editor_open_signaled(
        &self,
        paths: &[String],
        opener: Option<crate::editor::EditorOpener>,
    ) -> Result<(crate::editor::EditorSessionId, crate::editor::EditorState), String> {
        // Record the full opener so `fg` and `:r !cmd` can find the caller's
        // session + context later; the open_editor signal fans only to their
        // app windows, so it needs just the principal.
        let submitter = opener.map(|o| o.principal);
        let (id, state) = self.editor_open_list(paths, opener).await?;
        self.signal_open_editor(id, &state, submitter).await;
        Ok((id, state))
    }

    /// `fg` — re-foreground the submitter's most-recently-opened editor session
    /// (job-control resume after a Ctrl+Z suspend). Re-fires the existing
    /// `open_editor` signal with the session's *current* state, so the app pops
    /// back to `Screen::Editor` via the same landing handler. Fails loud with
    /// "no editor session" when the principal has nothing suspended (so the shell
    /// reports it like bash's `fg: no current job`).
    pub async fn resume_editor(
        &self,
        submitter: Option<kaijutsu_types::PrincipalId>,
    ) -> Result<(crate::editor::EditorSessionId, crate::editor::EditorState), String> {
        let (id, state) = {
            let mut sessions = self.editor_sessions.lock();
            // Prefer the caller's own most-recent session — now that the opener
            // is captured at construction on every materialized-shell front door,
            // this is the normal path. The most-recent-of-any fallback remains a
            // shared-trust safety net for a caller with no recorded session (a
            // headless / context-less open) — single-user "the editor" is
            // unambiguous; precise multi-user targeting is a later refinement.
            let found = submitter
                .and_then(|p| sessions.0.latest_session_for(p))
                .or_else(|| sessions.0.latest_session_any());
            let (id, _) = found.ok_or_else(|| "fg: no editor session".to_string())?;
            let state = sessions.0.state(id)?;
            (id, state)
        };
        self.signal_open_editor(id, &state, submitter).await;
        Ok((id, state))
    }

    /// Detach a peer from this kernel.
    pub async fn detach_peer(&self, nick: &str) -> Option<PeerInfo> {
        self.peers.write().detach(nick)
    }

    /// Detach a peer by key only if it still carries `attach_id` — the
    /// attaching connection's teardown, safe against a re-attach having
    /// replaced the entry. Synchronous so a `Drop` can call it. Returns
    /// whether it removed anything.
    pub fn detach_peer_attachment(&self, key: &str, attach_id: u64) -> bool {
        self.peers.write().detach_attachment(key, attach_id)
    }

    /// Get information about an attached peer.
    pub async fn get_peer(&self, nick: &str) -> Option<PeerInfo> {
        self.peers.read().get(nick).cloned()
    }

    /// List all attached peers.
    pub async fn list_peers(&self) -> Vec<PeerInfo> {
        self.peers
            .read()
            .list()
            .into_iter()
            .cloned()
            .collect()
    }

    /// Get the peer registry (for direct access). The lock is synchronous:
    /// the registry never awaits while held, and a connection's `Drop` must
    /// be able to detach through it.
    pub fn peers(&self) -> &parking_lot::RwLock<PeerRegistry> {
        &self.peers
    }

    /// Count of attached peers.
    pub async fn peer_count(&self) -> usize {
        self.peers.read().count()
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

    /// A kernel with `/config/rc` mounted as an ordinary `LocalBackend` over a
    /// tempdir — the production shape (`docs/config-namespace.md`). The
    /// tempdir must stay alive for the test's duration: `:r`/`:w` continue to
    /// touch the real files, not just an initial load.
    async fn kernel_with_rc_dir() -> (Kernel, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tmpdir");
        let kernel = Kernel::new_ephemeral("test").await;
        kernel
            .mount(RC_ROOT, crate::vfs::LocalBackend::new(dir.path()))
            .await;
        (kernel, dir)
    }

    /// Write one rc script into a `kernel_with_rc_dir` tempdir at its
    /// canonical relative path, creating parent directories as needed.
    fn write_rc_file(dir: &tempfile::TempDir, rel: &str, content: &[u8]) {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().expect("rel has a parent"))
            .expect("create rc script parent dir");
        std::fs::write(path, content).expect("write rc script");
    }

    /// Drive the kernel-owned editor surface end to end: open an rc block, type,
    /// observe state, roll back. Proves the methods + the `!Send` registry
    /// integration work through the shared kernel.
    #[tokio::test]
    async fn editor_session_roundtrip_through_kernel() {
        let (kernel, dir) = kernel_with_rc_dir().await;
        write_rc_file(&dir, "coder/create/S00.kai", b"hello");
        let path = "/config/rc/coder/create/S00.kai";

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

    // ── `editor_insert` — a paste lands at the cursor, not as keystrokes ────
    // (docs/vi.md; the tui's `editor_keys` notation cannot carry a literal
    // `<`, so a paste needs its own insert-text call over the wire).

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

        let st = kernel.editor_insert(id, "PASTE", kaijutsu_types::PrincipalId::system()).unwrap();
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

        let st = kernel.editor_insert(id, "PASTE", kaijutsu_types::PrincipalId::system()).unwrap();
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
        let st = kernel.editor_insert(id, "one\ntwo\nthree\n", kaijutsu_types::PrincipalId::system()).unwrap();
        assert_eq!(st.text, "one\ntwo\nthree\nend");
    }

    #[tokio::test]
    async fn editor_insert_mirrors_onto_the_block_like_a_key_batch() {
        let (kernel, dir) = kernel_with_rc_dir().await;
        write_rc_file(&dir, "coder/create/S00.kai", b"ab");
        let path = "/config/rc/coder/create/S00.kai";

        let (id, _) = kernel.editor_open(path).await.unwrap();
        let st = kernel.editor_insert(id, "X", kaijutsu_types::PrincipalId::system()).unwrap();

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

        let st = kernel.editor_insert(id, "PASTE", kaijutsu_types::PrincipalId::system()).unwrap();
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
    async fn editor_colon_r_reads_a_file_into_the_buffer() {
        // `:r <file>` slurps a file's contents at the cursor — the async fetch
        // (try_read_content via the FileDocumentCache) happens inside Kernel::editor_keys
        // *outside* the session lock; the result mirrors onto the editor's block.
        let (kernel, dir) = kernel_with_rc_dir().await;
        // The block we'll edit, and a separate file we'll read into it.
        write_rc_file(&dir, "coder/create/S00.kai", b"AB");
        write_rc_file(&dir, "coder/create/snippet.kai", b"INSERTED");
        let edit_path = "/config/rc/coder/create/S00.kai";
        let read_path = "/config/rc/coder/create/snippet.kai";

        let (id, st) = kernel.editor_open(edit_path).await.unwrap();
        assert_eq!(st.text, "AB");

        // Move the cursor one char right (between A and B), then `:r` the file.
        kernel.editor_keys(id, "l", kaijutsu_types::PrincipalId::system()).await.unwrap();
        let after = kernel
            .editor_keys(id, &format!(":r {read_path}<CR>"), kaijutsu_types::PrincipalId::system())
            .await
            .unwrap();
        assert_eq!(after.text, "AINSERTEDB", "file content spliced at the cursor");
        assert!(after.dirty, ":r dirties the buffer");
    }

    #[tokio::test]
    async fn resume_editor_finds_the_opener_session_or_fails_loud() {
        // `fg`: with nothing suspended → fail loud; after a signaled open for a
        // principal → resume_editor returns that session's current state.
        use kaijutsu_types::{ContextId, PrincipalId};

        let (kernel, dir) = kernel_with_rc_dir().await;
        write_rc_file(&dir, "coder/create/S00.kai", b"hello");
        let path = "/config/rc/coder/create/S00.kai";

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
        let (resumed_id, st) = kernel.resume_editor(Some(me)).await.unwrap();
        assert_eq!(resumed_id, id, "fg foregrounds the principal's session");
        assert_eq!(st.text, "hello");

        // Shared-trust fallback: even a caller with no recorded session (or no
        // principal at all — e.g. an opener-less open via the external MCP path)
        // resumes the most-recent editor.
        let (fallback_id, _) = kernel.resume_editor(None).await.unwrap();
        assert_eq!(fallback_id, id, "fg falls back to the most-recent editor");
    }

    #[tokio::test]
    async fn editor_colon_r_shell_runs_in_the_opener_context() {
        // `:r !cmd` materializes a kaish in the *opener's* context and splices the
        // command's stdout at the cursor. Wire the dispatcher into the broker (the
        // production shape — `set_self_arc` + `broker().set_kj_dispatcher`) so
        // `fetch_editor_io` can reach it.
        use crate::kj::test_helpers::{
            install_rc_script_file, register_context, test_dispatcher_rc,
        };
        use kaijutsu_types::PrincipalId;
        use kaijutsu_types::SessionId;

        let d = Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        let kernel = d.kernel();

        let path = "/config/rc/vitest/create/S00-foo.kai";
        install_rc_script_file(&d, path, "hello").await;

        // A real registered context for `:r !cmd` to run in.
        let principal = PrincipalId::system();
        let context_id = register_context(&d, Some("vi-r"), None, principal);
        let opener = crate::editor::EditorOpener {
            principal, performer: principal, reviewer: None,
            context_id,
            session_id: SessionId::new(),
        };

        let (id, _) = kernel
            .editor_open_as(path, Some(opener))
            .await
            .unwrap();
        // `:r !echo hi` splices the command's stdout at the cursor (buffer top).
        let state = kernel
            .editor_keys(id, ":r !echo hi<CR>", kaijutsu_types::PrincipalId::system())
            .await
            .unwrap();
        assert!(
            state.text.contains("hi"),
            "':r !echo' must splice command stdout: {:?}",
            state.text
        );
    }

    #[tokio::test]
    async fn editor_colon_r_shell_rejects_invalid_utf8_before_splicing() {
        use crate::kj::test_helpers::{install_rc_script_file, register_context, test_dispatcher_rc};
        let d = Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        let principal = PrincipalId::system();
        let context_id = register_context(&d, Some("vi-binary"), None, principal);
        let path = "/config/rc/vitest/create/S00-foo.kai";
        install_rc_script_file(&d, path, "unchanged").await;
        let opener = crate::editor::EditorOpener { principal, performer: principal, reviewer: None, context_id, session_id: kaijutsu_types::SessionId::new() };
        let (id, _) = d.kernel().editor_open_as(path, Some(opener)).await.unwrap();
        let state = d.kernel().editor_keys(id, ":r !echo '/w==' | base64 -d<CR>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert_eq!(state.text, "unchanged", "invalid UTF-8 must not become replacement characters");
        assert!(state.message.as_deref().unwrap_or("").contains("UTF-8"), "{:?}", state.message);
        assert!(!state.dirty);
    }

    #[tokio::test]
    async fn editor_colon_r_shell_refuses_after_runtime_shutdown() {
        use crate::kj::test_helpers::{install_rc_script_file, register_context, test_dispatcher_rc};
        let d = Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        let principal = PrincipalId::system();
        let context_id = register_context(&d, Some("vi-shutdown"), None, principal);
        let path = "/config/rc/vitest/create/S00-foo.kai";
        install_rc_script_file(&d, path, "unchanged").await;
        let opener = crate::editor::EditorOpener { principal, performer: principal, reviewer: None, context_id, session_id: kaijutsu_types::SessionId::new() };
        let (id, _) = d.kernel().editor_open_as(path, Some(opener)).await.unwrap();
        d.kernel().shutdown_runtime_worker().await.unwrap();
        let state = d.kernel().editor_keys(id, ":r !echo must-not-run<CR>", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert_eq!(state.text, "unchanged", "shutdown forbids new editor shell execution");
        assert!(state.message.as_deref().unwrap_or("").contains("shut down"), "{:?}", state.message);
        assert!(!state.dirty);
    }

    #[tokio::test]
    async fn editor_colon_r_shell_without_opener_reports_on_the_status_line() {
        // A headless open (no opener) has no context to shell out in — `:r !cmd`
        // must fail loud pointing at the interactive shell, never silently no-op.
        // "Loud" means the `:` status line (the dialect-level channel), NOT an
        // RPC error: the session stays open and the message rides the state.
        let (kernel, dir) = kernel_with_rc_dir().await;
        write_rc_file(&dir, "coder/create/S00.kai", b"hi");

        // `editor_open` records no opener.
        let (id, _) = kernel
            .editor_open("/config/rc/coder/create/S00.kai")
            .await
            .unwrap();
        let state = kernel
            .editor_keys(id, ":r !date<CR>", kaijutsu_types::PrincipalId::system())
            .await
            .expect("a failed :r does not error the RPC");
        let msg = state.message.as_deref().expect("the failure reports on the status line");
        assert!(msg.contains("needs an opener context"), "got: {msg}");
        assert_eq!(state.text, "hi", "the buffer is untouched");
        assert!(
            kernel.editor_state(id).is_ok(),
            "the session survives a failed :r"
        );
    }

    #[tokio::test]
    async fn editor_colon_r_missing_file_reports_on_the_status_line() {
        // `:r <missing>` is a dialect-level failure: the fetch error rides the
        // `:` status line and the session stays open — never a silent no-op,
        // never an RPC error the GUI can't display.
        let (kernel, dir) = kernel_with_rc_dir().await;
        write_rc_file(&dir, "coder/create/S00.kai", b"hi");

        let (id, _) = kernel
            .editor_open("/config/rc/coder/create/S00.kai")
            .await
            .unwrap();
        let state = kernel
            .editor_keys(id, ":r /nope/missing.txt<CR>", kaijutsu_types::PrincipalId::system())
            .await
            .expect("a missing :r file does not error the RPC");
        assert!(
            state.message.is_some(),
            "the fetch failure reports on the status line"
        );
        assert_eq!(state.text, "hi", "the buffer is untouched");
        // The session is alive and the message is transient.
        let state = kernel.editor_keys(id, "l", kaijutsu_types::PrincipalId::system()).await.unwrap();
        assert!(state.message.is_none(), "message clears on the next batch");
    }

    // ── The gap: the editor never touched the file-document cache ───────────
    // (docs/file-buffers.md). These cover the fix: an edit to a file-backed
    // session records the durable swap marker, and `:w`/`:wq`/`ZZ` flush to
    // disk through the same cache every other writer uses.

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
            if let crate::flows::EditorFlow::StateChanged { session_id, state } = msg.payload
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
                .editor_insert(a, "MINE", kaijutsu_types::PrincipalId::system())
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

    // ── A discard through `editor_keys` must mark a content-changing
    // rollback dirty, same as `Kernel::editor_quit` already does
    // (docs/file-buffers.md, the `kj swap ack`-then-`ZQ` divergence)
    // ────────────────────────────────────────────────────────────────────

    /// Opens `/mem/note.txt` = "hello", edits it to "Xhello", then flushes
    /// the file cache directly — bypassing the session's own checkpoint —
    /// the way `kj swap ack` does: the cache entry and its swap row go
    /// clean, but the *session*'s checkpoint stays at "hello" because
    /// nothing routed through `EditorSessions::save`. Disk now holds
    /// "Xhello" while the still-open session believes it is discarding back
    /// to "hello". Returns the session id; the caller drives the ZQ.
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

        // `kj swap ack` flushes whatever the cache entry currently holds and
        // clears the row — same primitive, called directly rather than
        // through the `kj` verb, exactly as the existing `editor_quit`
        // fix's doc comment already names.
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

    /// A separate `editor_keys(id, "ZQ")` call, after the divergence above:
    /// the session still thinks it is discarding "Xhello" back to "hello",
    /// but disk (and the swap row) no longer agree. `EditorSessions::quit`
    /// reports `rolled_back: true` (the block content the discard rewrote
    /// really did change), and that must reach the file cache as a fresh
    /// dirty mark — a block that now disagrees with disk needs a swap row
    /// to be recoverable. Without the fix, `saved` on a discard is always
    /// `false`, so `Kernel::editor_keys_checked`'s `Closed` arm never calls
    /// `mark_dirty`, and the divergence is left untracked.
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

    /// The batched form: the edit and the `ZQ` arrive in one `editor_keys`
    /// call, after the same divergence — so the kernel layer never sees an
    /// intermediate `Updated` outcome to mark dirty on; the whole batch
    /// resolves straight to `Closed`.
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

    /// The `:q!<CR>` form: reaches `EditorSessions::quit` through
    /// `run_commands`'s `Quit` arm, a different `KeysUpdate` construction
    /// site than the raw `ZQ` close-request arm above.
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
        // Regression coverage for the class of bug docs/vi.md already records
        // (`create_or_replace` once deleted BYTE count instead of CHAR count
        // and panicked on multi-byte content) — reusing the same characters
        // (改善, an em-dash) through the *new* flush path.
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

    /// W12 (`docs/file-buffers.md` rule 3, slice 3): a plain `:w` refuses
    /// once disk has moved under the buffer since it was loaded, keeps the
    /// session open and dirty, and never touches disk; `:w!` overrides.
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
        kernel.unmount("/mem").await;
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

    // ── P1: an evicted editor buffer must not make `:w` report success and
    // write nothing (docs/issues.md "Tech-debt audits, 2026-08-20";
    // docs/audits/2026-08-20-editor-fileio.md "BUGS B2") ─────────────────────

    /// Before the fix, an editor session held no reference into the file
    /// cache, so ordinary reads of *other* paths (every MCP read/kaish `cat`
    /// inserts a cache entry) could evict the session's own clean entry
    /// while it sat idle between open and its first edit. `mark_dirty` and
    /// `flush_one` then silently no-op'd on the now-uncached path — `:w`
    /// reported success while nothing reached disk.
    ///
    /// Reproduces the real eviction pressure (not a hand-rolled removal):
    /// open a session, then read 80 unrelated files through the *same*
    /// shared `FileDocumentCache` — well past `DEFAULT_MAX_CACHED` (64) —
    /// exactly the "64 other files get read" scenario the bug report
    /// describes. The fix (`editor_open_as` pins the session's entry) must
    /// make it survive that pressure, so the eventual `:w` actually reaches
    /// disk.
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

        // The pin (not a fallback reload) is the fix: `:w` must succeed
        // outright, never merely fail loud instead of silently no-op'ing.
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

    /// The pin releases when the session closes: after `:wq`, the same path
    /// is just an ordinary clean cache entry again and ordinary eviction
    /// pressure can reclaim it. Guards against the fix leaking a pin forever.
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

    /// A failed rollback retains the editor session and its file-cache pin.
    /// Deleting the backing document forces that failure; the player must
    /// still be able to inspect the session, and invalidation must refuse
    /// while its pin remains held.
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

        // Session side: still open, still answers `editor_state` — not the
        // "no such session" a leaked-pin caller would get after the old
        // unconditional removal.
        assert!(
            kernel.editor_state(id).is_ok(),
            "a failed quit must not drop the session — that's how the pin \
             used to leak with nothing left to release it"
        );

        // Pin side: still held. `invalidate` refuses on a pinned entry
        // (`docs/file-buffers.md`) — this is the observable proof the pin
        // was never released, matching the session that's still open.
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


    // ── The argument list (`vi a b c`, `:n`, `:N`, `:e`) ──────────────────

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
        for line in [":n<CR>", ":last<CR>", ":e /mem/c.txt<CR>"] {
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
    async fn two_reads_in_one_batch_both_land() {
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc()[..1], None).await.unwrap();
        let st = kernel.editor_keys(id, "G$:r /mem/b.txt<CR>:r /mem/c.txt<CR>", me).await.unwrap();
        assert!(st.text.contains("beta") && st.text.contains("gamma"), "{:?}", st.text);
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

        let reply = kernel.editor_keys_reply(id, "yy:w<CR>", me).await.unwrap();
        assert_eq!(reply.yank, Some(Yank::lines("alpha")), "the yank before the split");
        let reply = kernel.editor_keys_reply(id, "j:args<CR>", me).await.unwrap();
        assert_eq!(reply.yank, None, "nothing yanked");
        let reply = kernel.editor_keys_reply(id, "dd", me).await.unwrap();
        assert_eq!(reply.yank, None, "a delete is not a yank");
        let reply = kernel.editor_keys_reply(id, "yw:args<CR>yy", me).await.unwrap();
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

        let reply = kernel.editor_keys_reply(id, "yy:n<CR>", me).await.unwrap();
        assert_eq!(reply.state.path, "/mem/b.txt");
        assert_eq!(reply.yank, Some(Yank::lines("alpha")), "yanked in a.txt, reported after the move");
        let reply = kernel.editor_keys_reply(id, "yy:n<CR>j", me).await.unwrap();
        assert_eq!(reply.state.path, "/mem/c.txt");
        assert_eq!(reply.yank, Some(Yank::lines("beta")), "a later part that yanks nothing keeps the yank");
        let reply = kernel.editor_keys_reply(id, ":N<CR>j:n<CR>yw", me).await.unwrap();
        assert_eq!(reply.state.path, "/mem/c.txt");
        assert_eq!(reply.yank, Some(Yank { text: "three".into(), linewise: false }), "yanked after the move, in c.txt");
        let reply = kernel.editor_keys_reply(id, ":N<CR>", me).await.unwrap();
        assert_eq!(reply.yank, None, "moving alone yanks nothing");
    }

    /// A yank before a closing `:q` still reaches the caller.
    #[tokio::test]
    async fn a_yank_before_a_closing_colon_q_is_reported() {
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc(), None).await.unwrap();
        let reply = kernel.editor_keys_reply(id, "yy:q<CR>", me).await.unwrap();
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

    #[tokio::test]
    async fn colon_e_appends_a_new_path_and_moves_to_a_listed_one() {
        let kernel = kernel_with_three_files().await;
        let me = PrincipalId::system();
        let (id, _) = kernel.editor_open_list(&abc()[..2], None).await.unwrap();
        let st = kernel.editor_keys(id, ":e /mem/c.txt<CR>", me).await.unwrap();
        assert_eq!((st.path.as_str(), st.arg_index, st.arg_count), ("/mem/c.txt", 2, 3));
        assert_eq!(st.text, "gamma\nthree");
        let st = kernel.editor_keys(id, ":e /mem/a.txt<CR>", me).await.unwrap();
        assert_eq!((st.path.as_str(), st.arg_index, st.arg_count), ("/mem/a.txt", 0, 3));

        let st = kernel.editor_keys(id, ":e /mem/missing.txt<CR>", me).await.unwrap();
        assert!(st.message.as_deref().is_some_and(|m| m.contains("missing.txt")), "{st:?}");
        assert_eq!((st.path.as_str(), st.arg_count), ("/mem/a.txt", 3), "a failed :e adds nothing");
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
        let (amy, model) = (PrincipalId::new(), PrincipalId::new());
        let (first, _) = kernel.editor_open_list(&abc()[..2], Some(opener_for(amy))).await.unwrap();

        let paths = vec!["/mem/c.txt".to_string(), "/mem/b.txt".to_string()];
        let (joined, st) = kernel.editor_open_signaled(&paths, Some(opener_for(amy))).await.unwrap();
        assert_eq!(joined, first, "the open lands on the existing session");
        assert_eq!((st.path.as_str(), st.arg_index, st.arg_count), ("/mem/b.txt", 1, 3));
        let st = kernel.editor_keys(joined, ":args<CR>", amy).await.unwrap();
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
        let amy = PrincipalId::new();
        let (id, _) = kernel.editor_open_list(&abc(), Some(opener_for(amy))).await.unwrap();
        kernel.editor_keys(id, "x", amy).await.unwrap();
        let (joined, st) =
            kernel.editor_open_list(&["/mem/c.txt".to_string()], Some(opener_for(amy))).await.unwrap();
        assert_eq!((joined, st.path.as_str()), (id, "/mem/c.txt"));
        let st = kernel.editor_keys(id, ":first<CR>", amy).await.unwrap();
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
