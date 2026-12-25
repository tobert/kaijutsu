//! # kaijutsu-kernel
//!
//! Core kernel crate with VFS abstraction for kaijutsu.
//!
//! The kernel is the fundamental primitive. Everything is a kernel.
//! A kernel:
//! - Owns `/` in its VFS (virtual filesystem)
//! - Can mount worktrees, repos, other kernels at paths like `/mnt/project`
//! - Holds durable contexts and their block logs
//! - Has a DriftRouter for cross-context communication

mod adaptive_timer;
pub mod ansi_ingest;
pub mod audio_inventory;
pub mod audio_nodes;
#[cfg(test)]
mod performance;
#[cfg(test)]
mod rehearsal;
pub mod shell_operations;
pub mod block_store;
pub mod blocks;
pub mod block_tools;
pub mod buffers_db;
pub mod cc_inbox;
pub mod image;
pub mod config_seed;
pub mod continuation;
pub(crate) mod council;
pub mod drift;
pub mod editor;
pub mod execution;
pub mod file_read_event;
pub mod file_tools;
pub mod flows;
pub mod hud;
pub mod hyoushigi;
pub mod invocation;
pub mod approval_identity;
pub mod authority;
pub mod kernel;
pub mod kernel_db;
pub mod kj;
pub mod ledger_view;
pub mod llm;
pub mod mcp;
#[cfg(feature = "monty-experiment")]
pub mod monty;
pub mod midi_exchange;
pub mod midi_identity;
pub mod midi_presence;
pub mod midi_seed;
pub mod model_resolution;
pub mod path_watch;
pub mod peers;
mod price_csv;
pub mod pricing;
pub mod order_repair;
pub mod roster;
pub mod roster_sources;
pub mod rc;
pub mod repl;
pub mod runtime;
pub mod secret_source;
pub mod seed_presets;
pub mod seed_scripts;
pub mod seed_skills;
pub mod skills;
#[cfg(test)]
pub(crate) mod test_logs;

#[cfg(test)]
pub(crate) mod test_backends;
pub mod vfs;

/// Stack size for any thread that drives rc lifecycles (the server's beat
/// scheduler and SSH session threads; the equivalent test harnesses).
///
/// An rc verb re-enters kaish many levels deep on a single stack — a `rotate`
/// page-turn nests `kj fork` → the forked child's fork+attach rc →
/// `kj transport attach`/`play`, every `kj` re-entering the interpreter through
/// `.await`, so the whole nest accumulates on one stack frame chain. The default
/// 2 MiB thread stack overflows that depth with kaish's interpreter and SIGABRTs
/// the thread (taking, e.g., the scheduler down with it). 16 MiB is virtual
/// address space reserved up front but committed page-by-page only as touched,
/// so the headroom is effectively free. Threads that run rc must opt into it.
pub const KAISH_RC_THREAD_STACK: usize = 16 * 1024 * 1024;

/// Spawn an OS thread sized for kaish.
///
/// Any thread that can run kaish — an rc lifecycle, a hook, a tool call, the
/// runtime worker, gate resume, the beat scheduler, or an SSH session thread —
/// is spawned through this, never through `std::thread::Builder` directly, so
/// none of them can regress to the default 2 MiB stack and abort the server
/// on a deep rc nest. See [`KAISH_RC_THREAD_STACK`].
pub fn spawn_kaish_thread<T: Send + 'static>(
    name: impl Into<String>,
    f: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<T>> {
    std::thread::Builder::new()
        .name(name.into())
        .stack_size(KAISH_RC_THREAD_STACK)
        .spawn(f)
}

/// Run a test body on a thread sized like production's kaish threads, and
/// re-raise its panic on the calling test thread.
///
/// Every test that hosts a kernel (an in-process kernel, a server under test,
/// an rc lifecycle, `kj` from a `.kai` script) runs its runtime through this.
/// Do not use `RUST_MIN_STACK` or a raw `std::thread::spawn` instead.
///
/// Pin: an unoptimized test build needs about 2.1 MiB of stack for one
/// `kj context rotate` nest, so the 2 MiB libtest thread overflows and aborts
/// the whole test binary. Most of that stack is kaijutsu's own frames, not
/// kaish's. Remove this pin when a rotate nest fits in the default test stack;
/// see `docs/issues.md`, "Test stacks: the kaish-sized test thread".
#[cfg(any(test, feature = "test-util"))]
pub fn run_test_on_kaish_thread<T: Send + 'static>(body: impl FnOnce() -> T + Send + 'static) -> T {
    let handle = spawn_kaish_thread("kaish-test-thread", body).expect("spawn the kaish-sized test thread");
    handle.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// Run an async test body on a current-thread runtime on a kaish-sized
/// thread. See [`run_test_on_kaish_thread`].
#[cfg(test)]
pub(crate) fn on_rc_thread<F: std::future::Future<Output = ()> + 'static>(body: fn() -> F) {
    run_test_on_kaish_thread(move || {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(body());
    });
}

pub use peers::{
    PeerConfig, PeerError, PeerInfo, PeerRegistry,
    SharedPeerRegistry, peer_key, shared_peer_registry,
};
pub use block_store::DocumentKind;
pub use block_store::{
    BlockStore, BlockStoreError, BlockStoreResult, DbHandle, SharedBlockStore, shared_block_store,
};

// Re-exported because `KernelDb::undelivered_answers` hands these out and a
// caller outside this crate has to be able to read the answer.
pub use approval_ledger::ask::UndeliveredAnswer;
pub use approval_ledger::types::{ApprovalStatus, PairOwner};
pub use kaijutsu_types::DocKind;
pub use kernel::{AgentEnrollmentCheck, InterruptOutcome, Kernel, KernelMode};
pub use llm::{
    // Default model
    // Configuration (SQL-native: kernel_db is the source of truth)
    BackendConfig,
    BackendKind,
    EmbeddingModelConfig,
    // Core types
    LlmError,
    LlmRegistry,
    LlmResult,
    Message as LlmMessage,
    ModelAlias,
    ModelInfo,
    ResponseBlock,
    SlotTunables,
    // Provider dispatch (replaces rig-shaped RigProvider/RigStreamAdapter)
    Provider,
    ProviderStream,
    Role as LlmRole,
    // Streaming
    BuildOpts,
    StreamEvent,
    // Tool definitions
    ToolDefinition as LlmToolDefinition,
    Usage as LlmUsage,
    // Conversation session
    ConversationMailbox,
    // Hydration
    estimate_tokens,
    hydrate_from_blocks,
    resolve_media_blocks_from_cas,
    // System prompt assembly
    SituationalContext,
    SupervisorFact,
    CharacterIdentity,
    build_system_prompt,
    extract_system_prompt_sections,
    read_system_prompt_sections,
    build_llm_registry,
    load_embedding_config,
};
pub use model_resolution::{ContextModel, ContextModelLookup, NoModel, RoleSlot, context_model, role_slot};
pub use execution::ExecResult;
pub use vfs::{
    ActivityCursor, ActivityDigest, DirEntry, FileAttr, FileType, MountTable, SHARE_OP_TIMEOUT,
    SetAttr, ShareFs, ShareRegisterError, ShareRegistry, ShareRow, SnapshotNode, SnapshotResult,
    StatFs, VfsError, VfsOps, VfsResult,
    backends::{AuthorityGuard, LocalBackend, MemoryBackend},
};

pub use drift::{
    ContextHandle,
    DriftError,
    DriftRouter,
    SharedDriftRouter,
    StagedDrift,
    build_distillation_prompt,
    shared_drift_router,
};
pub use file_tools::FileDocumentCache;

// Non-MCP flow buses (block / config). The MCP-specific buses (Resource /
// Progress / Logging / Elicitation) were removed in Phase 1 M5 per D-32;
// external MCP notifications now ride the ServerNotification broadcast on
// each ExternalMcpServer.
pub use flows::{
    BlockFlow,
    FlowBus,
    FlowMessage,
    HasSubject,
    OpSource,
    SharedBlockFlowBus,
    Subscription,
    shared_block_flow_bus,
};
pub use kernel_db::{
    ContextEdgeRow, ContextEnvRow, ContextRow, ContextShellRow, ContextUsageRow, DocSnapshotRow,
    DocumentRow, KernelDb, KernelDbError, KernelDbResult, PresetRow, RawUsage, TurnRow, TurnStart,
    TurnTotals, WorkspacePathRow, WorkspaceRow, context_used_pct,
};
pub use kj::{KjCaller, KjDispatcher, KjResult};

// Re-export the CAS trait so downstream crates (kaijutsu-server) can
// pass `kernel.cas()` into helpers like `resolve_media_blocks_from_cas`
// without taking a direct dependency on `kaijutsu-cas`.
pub use kaijutsu_cas::ContentStore;
