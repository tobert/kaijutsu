//! `kj` command dispatcher — unified command interface for kernel operations.
//!
//! Three modalities, one implementation:
//! - kaish builtin (`kj context list --tree`)
//! - MCP tool (`shell("kj context list --tree")`)
//! - Future: standalone CLI binary
//!
//! All commands go through `KjDispatcher`, which holds Arc refs to shared
//! kernel state and is constructed once per server.

mod rate_limit;
mod shadow;
mod slot;
pub mod alias;
pub mod attach;
pub mod audio;
mod audio_capture;
pub mod backend;
pub mod binding;
pub mod ledger;
pub mod block;
pub mod board;
pub mod cache;
pub mod cas;
pub mod cc;
pub mod character;
pub mod reflect;
pub mod cp;
pub mod config;
pub mod context;
mod context_control;
mod context_info;
pub mod council;
pub mod watch;
pub mod db;
pub mod diff;
pub mod doc;
pub mod drift;
pub mod drive;
pub mod ping;
pub mod env_snapshot;
pub mod fork;
pub mod format;
pub mod gate;
pub mod handoff;
pub mod hook;
pub mod hook_gate;
pub(crate) mod house;
pub mod interrupt;
pub mod kaish;
pub mod mcp;
pub mod midi;
pub mod parse;
pub mod plan_clauses;
pub mod play;
pub mod policy;
pub mod preset;
pub mod price;
pub mod embedding;
pub mod vi;
pub mod effect;
pub(crate) mod readonly;
pub(crate) mod gate_policy;
pub mod rc;
pub mod roster;
pub mod model;
pub mod refs;
pub mod search;
#[cfg(test)]
mod edge_tests;
#[cfg(test)]
mod retire_tests;
pub mod shell_gate;
pub mod system;
pub mod stage;
pub mod swap;
pub mod transport;
pub mod vfs;
pub mod wait;
pub mod workspace;

use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use kaijutsu_types::{ContentType, ContextId, KernelId, PrincipalId, SessionId};

use crate::block_store::SharedBlockStore;
use crate::drift::{DEFAULT_DISTILL_INPUT_BYTES, SharedDriftRouter};
use crate::kernel::Kernel;
use crate::kernel_db::{ContextEnvRow, KernelDb};

const DRIFT_WORD_TARGET_ENV: &str = "KJ_DRIFT_WORD_TARGET";
const CONTINUATION_WORD_TARGET_ENV: &str = "KJ_CONTINUATION_WORD_TARGET";
const DISTILL_INPUT_BYTES_ENV: &str = "KJ_DISTILL_INPUT_BYTES";
const DEFAULT_DRIFT_WORD_TARGET: usize = 750;
const DEFAULT_CONTINUATION_WORD_TARGET: usize = 1_500;

#[derive(Clone, Copy)]
enum DistillationPurpose {
    DriftBrief,
    Continuation,
    /// The earlier conversation of a context being rotated with `--compact`.
    /// Its instruction is chosen by the rotation, which passes it in.
    Rotation,
    /// A board topic distilled for `kj board promote --summarize`.
    BoardPromote,
}

/// A one-shot call's open `turns` row. Dropped before [`Self::finish`] (the
/// caller dropped the call, or it panicked), it closes the row as cancelled,
/// as a cancelled turn's row is closed, so no row stays running.
struct OpenTurnRow {
    db: Arc<parking_lot::Mutex<KernelDb>>,
    turn_id: kaijutsu_types::TurnId,
    open: bool,
}

impl OpenTurnRow {
    fn finish(mut self, stop_reason: &str) -> crate::kernel_db::KernelDbResult<()> {
        self.open = false;
        self.db.lock().finish_turn(self.turn_id, kaijutsu_types::now_millis() as i64, stop_reason)
    }
}

impl Drop for OpenTurnRow {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        let cancelled = crate::flows::TurnStopReason::Cancelled { immediate: true }.as_str();
        if let Err(error) = self.db.lock().finish_turn(self.turn_id, kaijutsu_types::now_millis() as i64, cancelled) {
            tracing::error!(turn = %self.turn_id, "a dropped one-shot's turn record could not be closed: {error}");
        }
    }
}

impl DistillationPurpose {
    /// The role the call's `turns` row records.
    fn turn_role(self) -> &'static str {
        match self {
            Self::DriftBrief => crate::model_resolution::DISTILL,
            Self::Continuation => "continuation",
            Self::Rotation => "rotation",
            Self::BoardPromote => "board_promote",
        }
    }

    fn word_target_key(self) -> &'static str {
        match self {
            Self::DriftBrief | Self::BoardPromote => DRIFT_WORD_TARGET_ENV,
            Self::Continuation | Self::Rotation => CONTINUATION_WORD_TARGET_ENV,
        }
    }

    fn default_word_target(self) -> usize {
        match self {
            Self::DriftBrief | Self::BoardPromote => DEFAULT_DRIFT_WORD_TARGET,
            Self::Continuation | Self::Rotation => DEFAULT_CONTINUATION_WORD_TARGET,
        }
    }

    async fn load_system_prompt(self, kernel: &Kernel) -> Result<String, String> {
        match self {
            Self::DriftBrief => crate::config_seed::load_distillation_prompt(kernel.vfs().as_ref())
                .await
                .map_err(|e| format!("drift briefing prompt: {e}")),
            Self::Continuation => crate::config_seed::load_continuation_prompt(kernel.vfs().as_ref())
                .await
                .map_err(|e| format!("continuation prompt: {e}")),
            Self::Rotation => Err("a rotation summary runs under an instruction its caller chose".into()),
            Self::BoardPromote => Ok(
                "You are distilling a board topic into a concise, durable markdown knowledge entry. \
                 Preserve concrete decisions, findings, file paths, symbol names, and open questions. \
                 Omit chatter and repetition. Output markdown directly with no preamble."
                    .to_string(),
            ),
        }
    }
}

fn parse_positive_context_env(
    env: &[ContextEnvRow],
    key: &str,
    default: usize,
    context_id: ContextId,
) -> Result<usize, String> {
    let Some(value) = env.iter().find(|row| row.key == key).map(|row| &row.value) else {
        return Ok(default);
    };
    let parsed = value.parse::<usize>().ok().filter(|value| *value > 0);
    parsed.ok_or_else(|| {
        format!(
            "{key}={value:?} in source context {} must be a positive integer",
            context_id.short()
        )
    })
}

// ============================================================================
// KjCaller — per-invocation identity
// ============================================================================

/// Per-invocation caller identity.
///
/// Constructed from an `ExecContext` at call time — NOT stored on KjDispatcher.
/// The `.` context reference resolves to `context_id`.
#[derive(Debug, Clone)]
pub struct KjCaller {
    pub principal_id: PrincipalId,
    /// Character performing the invocation, independent of its requester.
    pub actor_id: PrincipalId,
    /// Character delegated to review this actor's work.
    pub reviewer_id: Option<PrincipalId>,
    pub context_id: Option<ContextId>,
    pub session_id: SessionId,
    /// True when the caller passed `--confirm` (destructive op confirmed).
    pub confirmed: bool,
    /// Recursion depth from rc lifecycle dispatch. The rc runner increments
    /// this before invoking nested kj from a script, so an rc-driven
    /// `kj context create` runs at depth 1, etc. Capped at MAX_RC_DEPTH to
    /// prevent runaway recursion (see `rc/mod.rs`).
    pub rc_depth: u8,
    /// True when this caller originates from the rc lifecycle's privileged
    /// kaish (the trusted control plane that assigns loadouts). Stamped at
    /// `KjBuiltin` construction by the rc runner — **never** derived from a
    /// shell var like `KJ_RC_DEPTH` (those are agent-settable, forgeable).
    /// Gates binding *writes*: only a privileged or `binding_admin` caller may
    /// widen a loadout; everyone else may only narrow their own.
    pub privileged: bool,
    /// Lifetime owner for work performed inline by this invocation. Nested rc
    /// lifecycles inherit a child token so owner cancellation reaches cleanup
    /// without letting nested work cancel its parent.
    pub cancel: CancellationToken,
}

impl KjCaller {
    pub fn with_actor(mut self, actor_id: PrincipalId, reviewer_id: Option<PrincipalId>) -> Self {
        self.actor_id = actor_id;
        self.reviewer_id = reviewer_id;
        self
    }
    /// Return the active context or a friendly `KjResult::Err` for subcommands that
    /// cannot operate without one. Use with `?` inside any dispatch leaf that reads
    /// `context_id` — the dispatcher's early-return in `dispatch()` normally catches
    /// this case for non-context subcommands, but per-leaf guards document the
    /// invariant and keep the type-system honest.
    pub(crate) fn require_context(&self) -> Result<ContextId, KjResult> {
        self.context_id.ok_or_else(|| {
            KjResult::Err(
                "no active context joined. Use 'kj context switch <label>' to join one."
                    .to_string(),
            )
        })
    }
}

// ============================================================================
// KjResult — command output
// ============================================================================

/// Result from any kj subcommand.
#[derive(Debug, Clone)]
pub enum KjResult {
    /// Success — exit 0, stdout content.
    Ok {
        message: String,
        content_type: ContentType,
        /// When true, a human's command and its output stay out of model
        /// history. A model's own tool call keeps its pair, because the
        /// model already saw it.
        ephemeral: bool,
        /// Optional structured data routed into `ExecResult.data` so that
        /// `for x in $(kj …)` iterates the value and `kaish-last` can read
        /// it. Conventions:
        /// - List commands: JSON array of identifier strings (block ids,
        ///   context labels) so naive iteration prints handles.
        /// - Inspect/info commands: JSON object with the full record.
        ///
        /// Independent of the rendered text — the same call may emit a
        /// human table and an iteration-friendly array.
        data: Option<serde_json::Value>,
    },
    /// Error — exit 1, stderr content.
    Err(String),
    /// Context switch — carries the resolved ContextId for the caller to act on.
    /// The dispatcher resolves the target; the caller (KjBuiltin) updates SharedContextId.
    Switch(ContextId, String),
    /// Destructive op needs confirmation. `KjBuiltin` converts this to an
    /// `ExecResult` at code 2 and stamps the gate onto `ExecResult::baggage`
    /// (`runtime::kj_builtin::latch_result`) — kaish owned this end-to-end
    /// through 0.13 and deleted its latch in 0.14; the gate is kaijutsu policy
    /// and survived, the nonce round-trip did not.
    Latch {
        /// The kj subcommand path (e.g., "kj context archive").
        command: String,
        /// The target label/identifier.
        target: String,
        /// Human-readable summary of what will be affected.
        message: String,
    },
}

impl KjResult {
    pub fn is_ok(&self) -> bool {
        matches!(self, KjResult::Ok { .. } | KjResult::Switch(_, _))
    }

    pub fn is_latch(&self) -> bool {
        matches!(self, KjResult::Latch { .. })
    }

    pub fn message(&self) -> &str {
        match self {
            KjResult::Ok { message, .. }
            | KjResult::Err(message)
            | KjResult::Switch(_, message) => message,
            KjResult::Latch { message, .. } => message,
        }
    }

    /// Convenience: create a plain text Ok result.
    pub fn ok(msg: impl Into<String>) -> Self {
        KjResult::Ok {
            message: msg.into(),
            content_type: ContentType::Plain,
            ephemeral: false,
            data: None,
        }
    }

    /// Convenience: create an Ok result with a content type hint.
    pub fn ok_typed(msg: impl Into<String>, ct: ContentType) -> Self {
        KjResult::Ok {
            message: msg.into(),
            content_type: ct,
            ephemeral: false,
            data: None,
        }
    }

    /// Convenience: create an ephemeral Ok result. A human's command and its
    /// result stay out of model history; a model's own tool call keeps its pair.
    pub fn ok_ephemeral(msg: impl Into<String>, ct: ContentType) -> Self {
        KjResult::Ok {
            message: msg.into(),
            content_type: ct,
            ephemeral: true,
            data: None,
        }
    }

    /// Plain text result with structured data attached. Use a JSON *array*
    /// (e.g. of identifier strings) when callers should iterate the result
    /// in a `for x in $(kj …)` loop — kaish's command-substitution path
    /// spreads array elements per iteration. Use a JSON object for
    /// inspect-style single-record results.
    pub fn ok_with_data(msg: impl Into<String>, data: serde_json::Value) -> Self {
        KjResult::Ok {
            message: msg.into(),
            content_type: ContentType::Plain,
            ephemeral: false,
            data: Some(data),
        }
    }

    /// Typed-content variant of [`ok_with_data`] for commands that render
    /// markdown/JSON text alongside their structured payload.
    pub fn ok_typed_with_data(
        msg: impl Into<String>,
        ct: ContentType,
        data: serde_json::Value,
    ) -> Self {
        KjResult::Ok {
            message: msg.into(),
            content_type: ct,
            ephemeral: false,
            data: Some(data),
        }
    }

    /// Ephemeral result with structured data attached. Used for surfaces
    /// (e.g. `kj cas ls`) where the human text is for the kj prompt only
    /// but the data array remains useful for kaish iteration. Hydration
    /// treats it as [`Self::ok_ephemeral`] does.
    pub fn ok_ephemeral_with_data(
        msg: impl Into<String>,
        ct: ContentType,
        data: serde_json::Value,
    ) -> Self {
        KjResult::Ok {
            message: msg.into(),
            content_type: ct,
            ephemeral: true,
            data: Some(data),
        }
    }
}

// ============================================================================
// KjDispatcher — core dispatcher
// ============================================================================

/// Core dispatcher for kj commands.
///
/// Holds Arc refs to shared kernel state. Constructed once per server,
/// shared across all connections.
pub struct KjDispatcher {
    audio_keeps: Arc<audio_capture::KeepJobs>,
    drift: SharedDriftRouter,
    blocks: SharedBlockStore,
    kernel_db: Arc<parking_lot::Mutex<KernelDb>>,
    kernel_id: KernelId,
    kernel: Arc<Kernel>,
    /// The live roster's storage half (`crate::roster`) — one per kernel,
    /// backed by the same `kernel_db`. Held here (not on `Kernel`) because
    /// `KernelDb` itself lives with the dispatcher, not the kernel.
    roster: Arc<crate::roster::RosterStore>,
    /// Self-Weak so internal paths (rc lifecycle, hook kaish) can hand
    /// an `Arc<KjDispatcher>` to `KjBuiltin::new` without forcing every
    /// call site to thread an Arc through. Set via `set_self_arc` after
    /// `Arc::new(KjDispatcher::new(...))`.
    weak_self: parking_lot::RwLock<Option<std::sync::Weak<KjDispatcher>>>,
    /// The semantic index installed by the host after connecting its embedding
    /// service. Contextual shells use it for search and synthesis. `None` means
    /// the index is unavailable, either unconfigured or unable to initialize.
    semantic_index: parking_lot::RwLock<Option<Arc<kaijutsu_index::SemanticIndex>>>,
    /// Per-character sliding-window rate limiter for `open` boards.
    board_rate_limiter: Arc<board::BoardRateLimiter>,
    /// Orders board writes against board state changes: a content write
    /// authorizes and lands under the read side, so a change that holds the
    /// write side cannot land between the two. Always taken before the
    /// document guard and the `KernelDb` guard; never held across an await.
    board_fence: parking_lot::RwLock<()>,
    notes_write: tokio::sync::Mutex<()>,
    /// Per-`(sender, target)` sliding-window rate limiter for `kj ping`.
    ping_rate_limiter: Arc<ping::PingRateLimiter>,
}

impl KjDispatcher {
    pub fn new(
        drift: SharedDriftRouter,
        blocks: SharedBlockStore,
        kernel_db: Arc<parking_lot::Mutex<KernelDb>>,
        kernel: Arc<Kernel>,
    ) -> Self {
        let roster = Arc::new(crate::roster::RosterStore::new(kernel_db.clone()));
        Self::new_with_roster(drift, blocks, kernel_db, kernel, roster)
    }

    /// Same as [`Self::new`] but takes an existing [`crate::roster::RosterStore`]
    /// instead of constructing one internally. Use this whenever something
    /// ELSE also needs to observe the same store's generation counter and
    /// `refreshed_at` boot stamp — most notably a `/run/roster` VFS mount at
    /// server boot, which is set up before `KjDispatcher` exists (mounts
    /// freeze before the dispatcher is constructed). Two independently
    /// constructed `RosterStore`s over the same `kernel_db` would read/write
    /// the same rows correctly but track SEPARATE generation/boot-freshness
    /// state, so a caching reader on one side would never see the other
    /// side's bumps — the exact kind of drift a shared generation stamp
    /// exists to prevent. `Self::new` remains the right choice for any
    /// caller that never mounts a roster VFS view (most tests).
    pub fn new_with_roster(
        drift: SharedDriftRouter,
        blocks: SharedBlockStore,
        kernel_db: Arc<parking_lot::Mutex<KernelDb>>,
        kernel: Arc<Kernel>,
        roster: Arc<crate::roster::RosterStore>,
    ) -> Self {
        let kernel_id = kernel_db
            .lock()
            .kernel_id()
            .expect("KernelDb singleton row must exist");
        drop(effect::cached_kj_args_command());
        warm_command::<context::ContextArgs>();
        warm_command::<alias::AliasArgs>();
        warm_command::<attach::AttachArgs>();
        warm_command::<config::ConfigArgs>();
        warm_command::<kaish::KaishArgs>();
        warm_command::<price::PriceArgs>();
        warm_command::<block::BlockArgs>();
        warm_command::<swap::SwapArgs>();
        warm_command::<cc::CcArgs>();
        warm_command::<cas::CasArgs>();
        warm_command::<backend::BackendArgs>();
        warm_command::<drive::DriveArgs>();
        warm_command::<council::CouncilArgs>();
        warm_command::<db::DbArgs>();
        warm_command::<cp::CpArgs>();
        warm_command::<binding::BindingArgs>();
        warm_command::<policy::PolicyArgs>();
        warm_command::<diff::DiffArgs>();
        warm_command::<embedding::EmbeddingArgs>();
        warm_command::<handoff::HandoffArgs>();
        warm_command::<cache::CacheArgs>();
        warm_command::<doc::DocArgs>();
        warm_command::<character::CharacterArgs>();
        warm_command::<board::BoardArgs>();
        warm_command::<roster::RosterArgs>();
        warm_command::<interrupt::InterruptArgs>();
        warm_command::<watch::WatchArgs>();
        warm_command::<midi::MidiArgs>();
        warm_command::<mcp::McpArgs>();
        warm_command::<ledger::LedgerArgs>();
        warm_command::<ping::PingArgs>();
        warm_command::<drift::DriftArgs>();
        warm_command::<preset::PresetArgs>();
        warm_command::<audio::AudioArgs>();
        warm_command::<rc::RcArgs>();
        warm_command::<stage::StageArgs>();
        warm_command::<vi::EditorArgs>();
        warm_command::<system::SystemArgs>();
        warm_command::<hook::HookArgs>();
        warm_command::<search::SearchArgs>();
        warm_command::<play::PlayArgs>();
        warm_command::<workspace::WorkspaceArgs>();
        warm_command::<fork::ForkArgs>();
        warm_command::<shadow::ShadowArgs>();
        warm_command::<transport::TransportArgs>();
        warm_command::<vfs::VfsArgs>();
        warm_command::<wait::WaitArgs>();
        Self {
            audio_keeps: Arc::new(audio_capture::KeepJobs::default()),
            drift,
            blocks,
            kernel_db,
            kernel_id,
            kernel,
            roster,
            weak_self: parking_lot::RwLock::new(None),
            semantic_index: parking_lot::RwLock::new(None),
            board_rate_limiter: Arc::new(board::BoardRateLimiter::new(
                board::DEFAULT_BOARD_RATE_LIMIT,
                board::DEFAULT_BOARD_RATE_WINDOW_MS,
            )),
            board_fence: parking_lot::RwLock::new(()),
            notes_write: tokio::sync::Mutex::new(()),
            ping_rate_limiter: Arc::new(ping::PingRateLimiter::new(
                ping::DEFAULT_PING_RATE_LIMIT,
                ping::DEFAULT_PING_RATE_WINDOW_MS,
            )),
        }
    }

    /// Sliding-window rate limiter for `open` boards.
    pub(crate) fn board_rate_limiter(&self) -> &board::BoardRateLimiter {
        &self.board_rate_limiter
    }

    /// The fence that orders board writes against board state changes.
    pub(crate) fn board_fence(&self) -> &parking_lot::RwLock<()> {
        &self.board_fence
    }

    /// Sliding-window rate limiter for `kj ping`.
    pub(crate) fn ping_rate_limiter(&self) -> &ping::PingRateLimiter {
        &self.ping_rate_limiter
    }

    /// The live roster's storage half.
    pub(crate) fn roster(&self) -> &Arc<crate::roster::RosterStore> {
        &self.roster
    }

    /// Wire a `Weak<Self>` so internal paths can construct `KjBuiltin`
    /// (which needs `Arc<KjDispatcher>`). Call once after `Arc::new`.
    pub fn set_self_arc(self: &Arc<Self>) {
        *self.weak_self.write() = Some(Arc::downgrade(self));
    }

    /// Install the host's service-backed semantic index at bootstrap.
    /// Pass `None` when unavailable; consumers must report unavailability or
    /// select a supported non-semantic operation.
    pub fn set_semantic_index(&self, index: Option<Arc<kaijutsu_index::SemanticIndex>>) {
        *self.semantic_index.write() = index;
    }

    /// The installed semantic index, if any. Read by in-kernel shell
    /// materialization so the model's `kj search`/synthesis tools work.
    pub fn semantic_index(&self) -> Option<Arc<kaijutsu_index::SemanticIndex>> {
        self.semantic_index.read().clone()
    }

    /// A real `BlockSource` over this dispatcher's block store — hands the
    /// synthesis tools a context's block snapshots (DB-hydrating on a miss).
    /// The model shell pairs this with [`Self::semantic_index`]; rc/hook paths
    /// deliberately pass a `NoopBlockSource` instead.
    pub fn block_source(&self) -> Arc<dyn kaijutsu_index::BlockSource> {
        Arc::new(crate::runtime::synthesis::BlockStoreSource(self.blocks.clone()))
    }

    /// Upgrade the stored `Weak<Self>` to `Arc<Self>`. Returns `None`
    /// if `set_self_arc` was never called (e.g. tests that build a bare
    /// dispatcher without wrapping it).
    pub fn self_arc(&self) -> Option<Arc<Self>> {
        self.weak_self.read().as_ref().and_then(|w| w.upgrade())
    }

    /// Dispatch a parsed argv to the appropriate subcommand.
    ///
    /// Expected argv: `["context", "list", "--tree"]` (no leading "kj").
    #[tracing::instrument(
        skip(self, argv, caller),
        fields(
            cmd = argv.first().map(|s| s.as_str()).unwrap_or(""),
            ctx = caller.context_id.map(|c| c.short()).as_deref().unwrap_or("-"),
            rc_depth = caller.rc_depth,
        ),
    )]
    pub async fn dispatch(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        if argv.is_empty() {
            return KjResult::Err(self.help_for(caller));
        }

        // Footgun guard: a trailing bare `help` (e.g. `kj context create help`)
        // would otherwise bind as a positional (the character "help"). Rewrite it to `--help` so clap renders the leaf's help. Flag
        // values (`--name help`) and non-trailing positionals are left intact.
        let argv_owned = parse::normalize_trailing_help(argv);
        let argv = argv_owned.as_slice();

        let cmd = argv[0].as_str();

        // Async handlers are awaited through `boxed`: an unoptimized build
        // gives every awaited handler future a slot in this frame, and
        // `dispatch` is re-entered from rc scripts, so the slots would stack
        // up on a 2 MB thread.
        // `dispatch_future_stays_small` pins the sizes.
        // Commands that don't strictly require an active context
        if cmd == "help" || cmd == "--help" || cmd == "-h" {
            return KjResult::ok_ephemeral(self.help_for(caller), ContentType::Markdown);
        }

        // House and senpai verbs are refused here, before any handler (or the
        // destructive-verb latch) runs.
        if house::is_house_verb(cmd) {
            if let Err(refusal) = self.require_house(caller, cmd) {
                return refusal;
            }
        } else if house::is_senpai_verb(cmd) {
            if let Err(refusal) = self.require_senpai_or_house(caller, cmd) {
                return refusal;
            }
        }

        // Verb class: kj/effect.rs. A Destroy verb latches here,
        // the one place, instead of a handler-local `caller.confirmed`
        // check — no handler for a Destroy verb runs before this. A
        // classify failure (help flags, unknown verb, an argument that
        // doesn't fit its slot) falls through: the domain dispatcher's own
        // clap error/help rendering stays the user-facing answer.
        if let Ok(effect::Effect::Destroy) = effect::classify(argv)
            && !caller.confirmed
        {
            let (command, target) = match effect::leaf_path(argv) {
                Some((path, target)) => (format!("kj {path}"), target.unwrap_or_default()),
                None => (format!("kj {cmd}"), String::new()),
            };
            let message = if target.is_empty() {
                format!("{command} is permanent; re-run with --confirm")
            } else {
                format!("{command} {target} is permanent; re-run with --confirm")
            };
            return KjResult::Latch {
                command,
                target,
                message,
            };
        }

        // Most context/workspace/preset subcommands work without an active context
        if cmd == "context" || cmd == "ctx" {
            return boxed(|| self.dispatch_context(&argv[1..], caller)).await;
        }
        if cmd == "workspace" || cmd == "ws" {
            return self.dispatch_workspace(&argv[1..], caller);
        }
        if cmd == "preset" {
            return self.dispatch_preset(&argv[1..], caller);
        }
        // Model configuration is SQL-native and kernel-global — `kj backend`
        // and `kj alias` address rows by name, never a context, so they're
        // exempt from the active-context gate below (same rationale as
        // `kj config`, which they replaced for this surface).
        if cmd == "backend" {
            return boxed(|| self.dispatch_backend(&argv[1..], caller)).await;
        }
        // Prices address (backend, model) pairs, never a context.
        if cmd == "price" {
            return boxed(|| self.dispatch_price(&argv[1..], caller)).await;
        }
        if cmd == "alias" {
            return boxed(|| self.dispatch_alias(&argv[1..], caller)).await;
        }
        // The embedding model is kernel-global, like a backend.
        if cmd == "embedding" {
            return boxed(|| self.dispatch_embedding(&argv[1..], caller)).await;
        }
        // `kj character` addresses the sheet table by name, never a
        // context — same exemption rationale as `kj backend`.
        if cmd == "character" {
            return boxed(|| self.dispatch_character(&argv[1..], caller)).await;
        }
        // `kj handoff` addresses a character's log by name, never a
        // context — same exemption rationale as `kj character`.
        if cmd == "handoff" {
            return boxed(|| self.dispatch_handoff(&argv[1..], caller)).await;
        }
        // `kj board` addresses character boards and topics without requiring
        // an active context; `.` and `.senpai` check `caller.context_id`.
        if cmd == "board" {
            return boxed(|| self.dispatch_board(&argv[1..], caller)).await;
        }
        if cmd == "cas" {
            return self.dispatch_cas(&argv[1..], caller);
        }
        // `kj db` operates on the whole kernel database (backup/checkpoint),
        // not a context — same exemption rationale as `kj cas`.
        if cmd == "db" {
            return self.dispatch_db(&argv[1..], caller);
        }
        // `kj audio` operates on a host filesystem path (like `kj play`/
        // `kj cas put`), not a context — same exemption rationale.
        if cmd == "audio" {
            return boxed(|| self.dispatch_audio(&argv[1..], caller)).await;
        }
        // `kj midi` reads the device profile library by name/path, not by
        // context — same exemption rationale as `kj audio`/`kj config`.
        if cmd == "midi" {
            return boxed(|| self.dispatch_midi(&argv[1..], caller)).await;
        }
        // `kj roster` posts/reads the live roster; identity is stamped from
        // `caller`, not from an active context — works with or without one
        // (a human at the shell has no context to require).
        if cmd == "roster" {
            return boxed(|| self.dispatch_roster(&argv[1..], caller)).await;
        }
        // `kj cc` reads Claude Code's own on-disk session registry
        // (~/.claude/sessions/) — a host-filesystem roster, not a kaijutsu
        // context — same exemption rationale as `kj audio`/`kj midi`.
        // `send` additionally blocks on the approval ledger (`kj/gate.rs`),
        // hence the async dispatch.
        if cmd == "cc" {
            return boxed(|| self.dispatch_cc(&argv[1..], caller)).await;
        }
        // `kj ledger` answers approval-ledger asks — it reads the kernel
        // DB, not a context, and a human must be able to reach it from a
        // shell with no context joined (that is the point of the gate).
        if cmd == "ledger" {
            return boxed(|| self.dispatch_ledger(&argv[1..], caller)).await;
        }
        // `kj cp` addresses both ends by VFS path, not by context — same
        // exemption rationale as `kj cas`/`kj vfs`.
        if cmd == "cp" {
            return boxed(|| self.dispatch_cp(&argv[1..], caller)).await;
        }
        // `kj vfs` is a structural read query addressed by VFS path, not by
        // context — same exemption rationale as `kj cas` get/ls/info.
        if cmd == "vfs" {
            return boxed(|| self.dispatch_vfs(&argv[1..], caller)).await;
        }
        // `kj play` resolves its own target via `--context <ref>` (falling
        // back to the caller's active context, same as `kj transport`), so
        // it's exempt from the active-context gate below.
        if cmd == "play" {
            return self.dispatch_play(&argv[1..], caller);
        }
        if cmd == "rc" {
            return boxed(|| self.dispatch_rc(&argv[1..], caller)).await;
        }
        // `kj vi` drives kernel-owned editor sessions by path; the session
        // binds to whatever block owns the path, so no active context is needed
        // (same exemption as `kj rc`).
        if cmd == "vi" {
            return boxed(|| self.dispatch_vi(&argv[1..], caller)).await;
        }
        // `kj swap` addresses a recovered file buffer by path, same as
        // `kj vi`/`kj diff` — no active context needed to look one up.
        if cmd == "swap" {
            return boxed(|| self.dispatch_swap(&argv[1..], caller)).await;
        }
        if cmd == "config" {
            return boxed(|| self.dispatch_config(&argv[1..], caller)).await;
        }
        // `kj diff` addresses both sides by VFS path (and, for history, by that
        // path's own oplog), never by context — same exemption rationale as
        // `kj vfs`/`kj cp`.
        if cmd == "diff" {
            return boxed(|| self.dispatch_diff(&argv[1..], caller)).await;
        }
        // `kj block` operates by --context ref when given one, so it can
        // run without an active context.
        if cmd == "block" {
            return self.dispatch_block(&argv[1..], caller);
        }
        // `kj shadow` names its source with `--context` and defaults to the
        // active context, like `kj block`.
        if cmd == "shadow" {
            return boxed(|| self.dispatch_shadow(&argv[1..], caller)).await;
        }
        // `kj binding` / `kj policy` take an optional <ctx>/<instance> arg and
        // default to the active context, so rc scripts (which run with an
        // active context) and external callers both reach them without a
        // mandatory join.
        if cmd == "binding" {
            return boxed(|| self.dispatch_binding(&argv[1..], caller)).await;
        }
        if cmd == "policy" {
            return boxed(|| self.dispatch_policy(&argv[1..], caller)).await;
        }
        // `kj mcp list/reload` is a broker-wide admin surface (external MCP
        // servers from mcp.toml), not scoped to any context — same
        // exemption rationale as `kj policy`/`kj config`.
        if cmd == "mcp" {
            return boxed(|| self.dispatch_mcp(&argv[1..], caller)).await;
        }
        // `kj hook` administers the broker's hook tables directly
        // (`Broker::persist_hook_insert`/`persist_hook_delete` + the
        // in-memory `HookTables`), never through `Broker::call_tool`/
        // `evaluate_phase` — the recovery path for a self-inflicted
        // `PreCall Deny("*")` lockout that would otherwise deny
        // `builtin.hooks`' own admin tools. Broker-wide, not scoped to any context — same
        // exemption rationale as `kj mcp`/`kj policy`.
        if cmd == "hook" {
            return boxed(|| self.dispatch_hook(&argv[1..], caller)).await;
        }
        // `kj search` accepts --context ref or --all, no active context
        // required. Same exemption rationale as `kj block`.
        if cmd == "search" {
            return self.dispatch_search(&argv[1..], caller);
        }
        // `kj doc` operates on the storage layer (all documents, not just
        // contexts). No active context required — list/create/delete take
        // explicit ids.
        if cmd == "doc" {
            return self.dispatch_doc(&argv[1..], caller);
        }
        // `kj attach <ctx>` brings an existing context into the current
        // session and fires the rc `attach` lifecycle on it. Like
        // `kj context switch`, the user need not have an active context
        // to attach to one.
        if cmd == "attach" {
            return boxed(|| self.dispatch_attach(&argv[1..], caller)).await;
        }
        // `kj transport <play|pause|stop|tempo|ooda>` controls a context's beat.
        // Exempt from the active-context gate so `--context <ref>` works from a
        // session with no joined context (the beat scheduler is global).
        if cmd == "transport" {
            return boxed(|| self.dispatch_transport(&argv[1..], caller)).await;
        }
        // `kj models` is pure discovery against the LLM registry — no context.
        if cmd == "models" {
            return boxed(|| self.dispatch_models(&argv[1..])).await;
        }
        // `kj kaish primer` composes audience-general kaish guidance
        // (kaish-help) — no context needed, same exemption rationale as
        // `kj models`.
        if cmd == "kaish" {
            return self.dispatch_kaish(&argv[1..]);
        }

        // Everything else requires an active context
        if caller.context_id.is_none() {
            return KjResult::Err("no active context joined. Use 'kj context switch <label>' to join one.".to_string());
        }

        match cmd {
            "fork" => boxed(|| self.dispatch_fork(&argv[1..], caller)).await,
            "drive" => boxed(|| self.dispatch_drive(&argv[1..], caller)).await,
            "ping" => boxed(|| self.dispatch_ping(&argv[1..], caller)).await,
            "system" => boxed(|| self.dispatch_system(&argv[1..], caller)).await,
            "wait" => boxed(|| self.dispatch_wait(&argv[1..], caller)).await,
            "interrupt" => boxed(|| self.dispatch_interrupt(&argv[1..], caller)).await,
            "stage" => boxed(|| self.dispatch_stage(&argv[1..], caller)).await,
            "drift" => boxed(|| self.dispatch_drift(&argv[1..], caller)).await,
            "cache" => self.dispatch_cache(&argv[1..], caller),
            "council" => boxed(|| self.dispatch_council(&argv[1..], caller)).await,
            "watch" => boxed(|| self.dispatch_watch(&argv[1..], caller)).await,
            other => KjResult::Err(format!(
                "kj: unknown command '{}'\n\n{}",
                other,
                self.help_for(caller)
            )),
        }
    }

    /// The `kj help` text for `caller`: house seats see all verbs, senpai seats
    /// see worker + senpai verbs, and workers see worker verbs only.
    fn help_for(&self, caller: &KjCaller) -> String {
        let full = include_str!("../../docs/help/kj.md");
        let has_house = self.holds_house(caller).unwrap_or(false);
        let has_senpai = has_house || self.holds_senpai(caller).unwrap_or(false);
        house::filter_help(full, has_house, has_senpai)
    }

    /// Whether `caller` holds the `house` capability. A privileged caller
    /// (the rc lifecycle) holds it, and so does a caller with no joined
    /// context: house verbs such as `kj ledger` and `kj character` take no
    /// context so that a person at a bare shell can run them, and a seat that
    /// is narrowed always has a context. A live root actor, a person, holds
    /// it in any context: the narrowing is for a seat's model performer, and
    /// the app, the tui, and the mcp bridge poll the ledger in whatever
    /// context they are joined to. Otherwise a context with no loadout or an
    /// empty one is denied, as in [`Self::require_cap`]. A KernelDb read
    /// failure is an error, never a no.
    fn holds_house(&self, caller: &KjCaller) -> Result<bool, String> {
        self.holds_seat_cap(caller, &crate::mcp::Capability::House)
    }

    /// Whether `caller` holds the `senpai` capability (or is privileged / root / bare shell).
    fn holds_senpai(&self, caller: &KjCaller) -> Result<bool, String> {
        self.holds_seat_cap(caller, &crate::mcp::Capability::Senpai)
    }

    fn holds_seat_cap(&self, caller: &KjCaller, cap: &crate::mcp::Capability) -> Result<bool, String> {
        if caller.privileged {
            return Ok(true);
        }
        let Some(ctx) = caller.context_id else {
            return Ok(true);
        };
        let db = self.kernel_db();
        let db = db.lock();
        if db.get_character(caller.actor_id).map_err(|e| e.to_string())?.is_some_and(|c| c.is_live_root()) {
            return Ok(true);
        }
        db.get_context_binding(ctx)
            .map(|b| b.is_some_and(|b| b.allows(cap)))
            .map_err(|e| e.to_string())
    }

    /// Refuse a house verb to a context without the `house` capability. The
    /// message says the verb is outside this context's work and does not say
    /// how to widen the loadout: a worker is not meant to go looking.
    fn require_house(&self, caller: &KjCaller, verb: &str) -> Result<(), KjResult> {
        match self.holds_house(caller) {
            Ok(true) => Ok(()),
            Ok(false) => Err(KjResult::Err(format!(
                "kj {verb}: not part of this context's work. `kj help` lists the commands this context uses."
            ))),
            Err(e) => Err(KjResult::Err(format!(
                "kj {verb}: authorization unavailable: {e}. The loadout could not be read, \
                 so the verb is refused."
            ))),
        }
    }

    /// Refuse a senpai orchestration verb to a context without `senpai` or
    /// `house`. For `drive`, a seat that explicitly holds `drive` (such as a
    /// kohai waking `.senpai`) is also allowed through to `dispatch_drive`'s
    /// own scope check.
    fn require_senpai_or_house(&self, caller: &KjCaller, verb: &str) -> Result<(), KjResult> {
        let allowed = match self.holds_house(caller) {
            Ok(true) => Ok(true),
            Ok(false) => match self.holds_senpai(caller) {
                Ok(true) => Ok(true),
                Ok(false) if verb == "drive" => {
                    self.holds_seat_cap(caller, &crate::mcp::Capability::Drive)
                }
                other => other,
            },
            Err(e) => Err(e),
        };
        match allowed {
            Ok(true) => Ok(()),
            Ok(false) => Err(KjResult::Err(format!(
                "kj {verb}: not part of this context's work. `kj help` lists the commands this context uses."
            ))),
            Err(e) => Err(KjResult::Err(format!(
                "kj {verb}: authorization unavailable: {e}. The loadout could not be read, \
                 so the verb is refused."
            ))),
        }
    }

    // Accessors for subcommand modules
    pub(crate) fn drift_router(&self) -> &SharedDriftRouter {
        &self.drift
    }

    pub(crate) fn block_store(&self) -> &SharedBlockStore {
        &self.blocks
    }

    pub fn kernel_db(&self) -> &Arc<parking_lot::Mutex<KernelDb>> {
        &self.kernel_db
    }

    pub fn kernel_id(&self) -> KernelId {
        self.kernel_id
    }

    pub(crate) fn kernel(&self) -> &Arc<Kernel> {
        &self.kernel
    }

    /// Gate an escalation-relevant `kj` verb on the **caller's** loadout.
    ///
    /// `kj` is a kaish builtin that bypasses the broker `call_tool` / facade
    /// gates entirely, so without this check a context that can merely reach a
    /// shell could drive turns, fork, merge drift, etc. regardless of its
    /// binding. This is the third enforcement surface alongside the broker and
    /// the facade gate, and like them it is **deny-by-default**.
    ///
    /// The capability is checked against the caller's *own* context binding —
    /// the loadout the actor operates under (so a musician's `drive` grant
    /// gates its OODA tick even when it drives a sibling). The authoritative
    /// binding is read from `KernelDb` (which `broker.set_binding` always
    /// writes through), keeping this synchronous so both the sync and async
    /// dispatch leaves can call it.
    ///
    /// Privileged callers (the rc lifecycle's trusted kaish) bypass: the
    /// control plane assigns and exercises loadouts.
    pub(crate) fn require_cap(
        &self,
        caller: &KjCaller,
        cap: crate::mcp::Capability,
        verb: &str,
    ) -> Result<(), KjResult> {
        if caller.privileged {
            return Ok(());
        }
        let label = binding::cap_label(&cap);
        let Some(ctx) = caller.context_id else {
            return Err(KjResult::Err(format!(
                "kj {verb}: denied — no active context to authorize against; \
                 this verb requires the '{label}' capability"
            )));
        };
        // Three outcomes, kept distinct on purpose. The old `.ok().flatten()`
        // collapsed them: a KernelDb read *failure* became indistinguishable
        // from an ordinary missing grant, which is the same defect
        // `Broker::binding_checked` already fixed — this was the remaining
        // copy. And every denial pointed at `kj binding allow`, a door that is
        // locked for exactly the caller who lands here:
        // `binding::authorize_binding_write` refuses widening from any caller
        // that is neither privileged nor binding-admin.
        match self.kernel_db().lock().get_context_binding(ctx) {
            Err(e) => Err(KjResult::Err(format!(
                "kj {verb}: denied — authorization unavailable for context {}: {e}. \
                 This is a KernelDb read failure, not a missing grant: the loadout \
                 could not be read at all, so deny-by-default applies.",
                ctx.short()
            ))),
            // No row and a row that grants nothing are the same *outcome* —
            // no usable loadout — so they get the same answer. Gate on the
            // outcome, never on which rc script failed to produce it.
            Ok(None) => Err(unbound_denial(verb, ctx, "has no loadout", &label)),
            Ok(Some(b)) if b.is_empty() => {
                Err(unbound_denial(verb, ctx, "holds an empty loadout", &label))
            }
            Ok(Some(b)) if b.allows(&cap) => Ok(()),
            Ok(Some(_)) => Err(KjResult::Err(format!(
                "kj {verb}: denied — context {ctx_short} lacks the '{label}' capability. \
                 A context cannot widen its own loadout: grant it from a binding-admin \
                 context with `kj binding allow \"{label}\" {ctx_short}`.",
                ctx_short = ctx.short()
            ))),
        }
    }

    /// "Did this context end up with a usable loadout?" — the outcome question
    /// `kj context create` reports on and `kj context rebind` gates on.
    ///
    /// A missing binding row and a row that grants nothing answer the same: no.
    /// That is deliberate. Keying on *which rc script failed* instead would
    /// hard-code rc layout into the kernel and would miss the second case — a
    /// binding step that ran to completion and bound nothing.
    ///
    /// A DB read failure is an error, never a `false`: "we could not tell" and
    /// "it has none" are different answers and callers must not conflate them.
    pub(crate) fn has_usable_loadout(&self, ctx: ContextId) -> Result<bool, String> {
        self.kernel_db()
            .lock()
            .get_context_binding(ctx)
            .map(|b| b.is_some_and(|b| !b.is_empty()))
            .map_err(|e| e.to_string())
    }

    /// The context's `model` slot, for provenance. `None` when the context
    /// has no `model` slot or it cannot be read.
    pub(crate) fn bound_model_name(&self, context_id: ContextId) -> Option<String> {
        match crate::model_resolution::context_model(&self.kernel_db().lock(), context_id) {
            Ok(crate::model_resolution::ContextModelLookup::Model(m)) => Some(m.model),
            Ok(crate::model_resolution::ContextModelLookup::None(_)) => None,
            Err(e) => {
                tracing::warn!(context = %context_id, "model binding unreadable: {e}");
                None
            }
        }
    }

    /// Summarize a context's blocks via LLM, on the `distill` slot of the
    /// binding the context itself runs on.
    ///
    /// Used by `drift push --summarize`. A binding with no `distill` slot
    /// refuses, naming the character and the fix.
    pub(crate) async fn summarize(
        &self,
        context_id: ContextId,
        directed_prompt: Option<&str>,
    ) -> Result<String, String> {
        self.summarize_for_caller_purpose(
            context_id,
            directed_prompt,
            Some(context_id),
            DistillationPurpose::DriftBrief,
        )
        .await
    }

    /// Summarize a context for compact-fork continuation.
    ///
    /// This is deliberately separate from drift briefing: continuation has a
    /// structured handoff instruction and its own source-context word target.
    /// The forking context's instance pays: its `distill` slot runs it.
    pub(crate) async fn summarize_for_continuation(
        &self,
        context_id: ContextId,
    ) -> Result<String, String> {
        self.summarize_for_caller_purpose(
            context_id,
            None,
            Some(context_id),
            DistillationPurpose::Continuation,
        )
        .await
    }

    /// Summarize `context_id` on the `distill` slot of the CALLER's binding,
    /// which differs from the source for `drift pull`: the caller asked for
    /// the summary and pays for it, so a cheap caller can pull from an
    /// expensive context.
    pub(crate) async fn summarize_for_caller(
        &self,
        context_id: ContextId,
        directed_prompt: Option<&str>,
        caller_context_id: Option<ContextId>,
    ) -> Result<String, String> {
        self.summarize_for_caller_purpose(
            context_id,
            directed_prompt,
            caller_context_id,
            DistillationPurpose::DriftBrief,
        )
        .await
    }

    /// Summarize the earlier conversation of a context being rotated with
    /// `--compact`: the newest of `blocks` that fit `KJ_DISTILL_INPUT_BYTES`,
    /// under `instruction`, on the `distill` slot of the rotated context.
    /// Returns the summary and how many of the oldest turn groups the bound
    /// left out.
    pub(crate) async fn summarize_for_rotation(
        &self,
        context_id: ContextId,
        blocks: Vec<kaijutsu_types::BlockSnapshot>,
        instruction: String,
    ) -> Result<(String, usize), String> {
        self.summarize_blocks_for_purpose(
            context_id,
            blocks,
            None,
            Some(context_id),
            DistillationPurpose::Rotation,
            Some(instruction),
        )
        .await
    }

    /// Summarize a board topic's visible blocks on the caller context's `distill`
    /// slot for `kj board promote --summarize`.
    pub(crate) async fn summarize_board_topic(
        &self,
        caller_context_id: ContextId,
        blocks: Vec<kaijutsu_types::BlockSnapshot>,
        topic_title: &str,
    ) -> Result<String, String> {
        let directed = format!(
            "Distill board topic \"{topic_title}\" into a concise, self-contained knowledge entry."
        );
        self.summarize_blocks_for_purpose(
            caller_context_id,
            blocks,
            Some(&directed),
            Some(caller_context_id),
            DistillationPurpose::BoardPromote,
            None,
        )
        .await
        .map(|(summary, _)| summary)
    }

    async fn summarize_for_caller_purpose(
        &self,
        context_id: ContextId,
        directed_prompt: Option<&str>,
        caller_context_id: Option<ContextId>,
        purpose: DistillationPurpose,
    ) -> Result<String, String> {
        let blocks = self
            .blocks
            .block_snapshots(context_id)
            .map_err(|e| e.to_string())?;
        self.summarize_blocks_for_purpose(context_id, blocks, directed_prompt, caller_context_id, purpose, None)
            .await
            .map(|(summary, _)| summary)
    }

    /// Distill `blocks`, which come from `context_id`: its env sets the word
    /// target and input bound. `instruction` replaces the purpose's own
    /// system instruction. Returns the summary and how many of the oldest
    /// turn groups the input bound left out.
    async fn summarize_blocks_for_purpose(
        &self,
        context_id: ContextId,
        blocks: Vec<kaijutsu_types::BlockSnapshot>,
        directed_prompt: Option<&str>,
        caller_context_id: Option<ContextId>,
        purpose: DistillationPurpose,
        instruction: Option<String>,
    ) -> Result<(String, usize), String> {
        if blocks.is_empty() {
            return Err("context has no blocks to summarize".into());
        }

        let (word_target, input_bytes) = self.distillation_limits(context_id, purpose)?;
        let length_guidance = format!("about {word_target} words");
        let (user_prompt, omitted) = crate::drift::bounded_distillation_prompt(
            &blocks,
            directed_prompt,
            input_bytes,
            Some(&length_guidance),
        )?;
        let system_prompt = match instruction {
            Some(instruction) => instruction,
            None => purpose.load_system_prompt(self.kernel()).await?,
        };

        // The model comes from the `distill` slot of the caller's context and
        // nowhere else. No registry default or the source's model stands in.
        let caller = caller_context_id.unwrap_or(context_id);
        let bound = {
            let db = self.kernel_db().lock();
            crate::model_resolution::role_slot(&db, caller, crate::model_resolution::DISTILL)
                .map_err(|e| format!("could not read the distill slot: {e}"))?
        };
        let bound = match bound {
            crate::model_resolution::RoleSlot::Slot(bound) if bound.is_gate_only() => {
                return Err(crate::model_resolution::NoModel::no_max_tokens(&bound, crate::model_resolution::DISTILL)
                    .refusal_as("cannot distill"));
            }
            crate::model_resolution::RoleSlot::Slot(bound) => bound,
            crate::model_resolution::RoleSlot::None(none) => return Err(none.refusal_as("cannot distill")),
        };
        let max_tokens = bound.request_max_tokens(crate::model_resolution::DISTILL).map_err(|e| e.to_string())?;
        let provider_name = bound.backend.clone();
        let model = bound.slot.model.clone();
        let provider = self.kernel.llm().read().await.get(&provider_name).ok_or_else(|| {
            format!(
                "distillation: backend '{provider_name}' of the distill slot is not registered \
                 (missing key? see `kj backend show {provider_name}`)"
            )
        })?;

        // The call is a turn on the caller's context: the caller pays, and a
        // call that cannot be recorded does not run.
        let db = self.kernel_db().clone();
        let performer = db.lock().get_context(caller)
            .map_err(|e| format!("could not read the context that pays for the distillation: {e}"))?
            .and_then(|row| row.performer)
            .ok_or_else(|| format!("cannot distill: context {} has no performer to record the call against", caller.short()))?;
        let turn_id = kaijutsu_types::TurnId::new();
        let row = db.lock().begin_turn(&crate::TurnStart {
            turn_id,
            context_id: caller,
            performer,
            role: purpose.turn_role().to_string(),
            provider: provider_name.clone(),
            model: model.clone(),
            started_at: kaijutsu_types::now_millis() as i64,
        }).map(|()| OpenTurnRow { db: db.clone(), turn_id, open: true })
            .map_err(|e| format!("could not write the distillation's turn record: {e}. The call was not made."))?;

        // The slot's tunables ride on the request; with no effort and no
        // thinking style, the one-shot turns thinking off.
        let slot = &bound.slot;
        let tunables = crate::llm::SlotTunables {
            max_tokens: None,
            temperature: slot.temperature,
            top_p: slot.top_p,
            effort: slot.effort.clone(),
            thinking_budget: slot.thinking_budget.and_then(|v| u64::try_from(v).ok()),
            thinking_style: slot.thinking_style.clone(),
            verbosity: None,
            reasoning_summary: None, replay_phase: None,
            decide: None,
        };
        let opts = crate::llm::apply_tunables(
            crate::llm::BuildOpts::with_output_limit(&model, max_tokens).with_system(&system_prompt),
            &tunables,
        );
        let reply = provider.prompt_with_system(opts, &user_prompt).await;
        // A failed call that reported counts still spent them.
        let (usage, stop_reason) = match &reply {
            Ok(reply) => (
                Some(&reply.usage),
                crate::runtime::llm_stream::turn_stop_reason(reply.stop_reason.as_deref()).as_str(),
            ),
            Err(failed) => (failed.usage.as_ref(), "failed"),
        };
        let recorded = usage.map_or(Ok(()), |usage| {
            crate::runtime::llm_stream::record_turn_spend(
                &db, Some(turn_id), provider.name(), &model,
                usage.input_tokens, usage.output_tokens, &usage.extra,
            ).map(|_| ())
        });
        let finished = row.finish(stop_reason);
        let record = recorded
            .and(finished)
            .map_err(|e| format!("could not write the distillation's turn record: {e}"));
        if let Err(error) = &record {
            tracing::error!(context = %caller, turn = %turn_id, "{error}");
        }
        let reply = reply.map_err(|e| format!("LLM summarization failed on {provider_name}/{model}: {e}"))?;
        record?;
        Ok((reply.text, omitted))
    }

    fn distillation_limits(
        &self,
        context_id: ContextId,
        purpose: DistillationPurpose,
    ) -> Result<(usize, usize), String> {
        let env = self
            .kernel_db()
            .lock()
            .get_context_env(context_id)
            .map_err(|e| format!("read distillation context_env for {}: {e}", context_id.short()))?;
        let word_target = parse_positive_context_env(
            &env,
            purpose.word_target_key(),
            purpose.default_word_target(),
            context_id,
        )?;
        let input_bytes = parse_positive_context_env(
            &env,
            DISTILL_INPUT_BYTES_ENV,
            DEFAULT_DISTILL_INPUT_BYTES,
            context_id,
        )?;
        Ok((word_target, input_bytes))
    }
}

/// The denial a context with no usable loadout gets — the state an rc `create`
/// lifecycle leaves behind when its binding step fails (or succeeds without
/// binding anything). Such a context is inert: deny-by-default grants it
/// nothing, and it cannot widen itself.
///
/// It is *not* locked in, and the point of this message is to say so. Reading
/// and navigation stay ungated by design (`kj/context.rs`), so the escape is
/// always available and the Error blocks explaining the failure are always
/// readable in place. Before this existed the exit was oral tradition and the
/// denial pointed at `kj binding allow`, which this caller can never use.
fn unbound_denial(verb: &str, ctx: ContextId, state: &str, label: &str) -> KjResult {
    KjResult::Err(format!(
        "kj {verb}: denied — context {ctx_short} {state}: its rc create lifecycle \
         did not bind it, so it grants nothing (including the '{label}' capability \
         this verb needs) and cannot widen itself. \
         Read this context's Error blocks for why it failed. \
         Repair: `kj context rebind`. Or leave it: `kj context scratch` \
         then `kj context switch scratch` (both ungated), and \
         `kj context archive {ctx_short}` from there.",
        ctx_short = ctx.short()
    ))
}

/// Render the auto-generated clap help text for a parser without going
/// through `try_parse_from`. Used by the clap-migrated subcommands when argv
/// is empty so we return the command's full help instead of clap's parse-error
/// for a missing subcommand. Shared across `kj` subcommand modules.
pub(crate) fn clap_help_for<T: clap::CommandFactory>() -> KjResult {
    let mut cmd = T::command();
    KjResult::ok_ephemeral(cmd.render_help().to_string(), ContentType::Plain)
}

/// Box the future `make` returns, building it in this frame rather than the
/// caller's.
///
/// An unoptimized build gives every awaited future its own slot in the
/// awaiting frame, so a handler with many large arms pays for all of them
/// at once. Constructing each through here leaves the caller holding only a
/// pointer; the slot is freed when this returns.
#[inline(never)]
pub(crate) fn boxed<'a, F: std::future::Future + Send + 'a>(
    make: impl FnOnce() -> F,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = F::Output> + Send + 'a>> {
    Box::pin(make())
}

/// `T::try_parse_from(argv)` over a clap `Command` built once per parser type.
///
/// Deriving a large `Command` (`kj context`'s is about half a MiB of stack in
/// one unoptimized frame) on every parse stacks that frame under every rc nest.
/// Build it once, clone it per parse; [`warm_command`] builds it ahead of time
/// from a shallow stack.
pub(crate) fn try_parse_cached<T, I, A>(argv: I) -> Result<T, clap::Error>
where
    T: clap::Parser + 'static,
    I: IntoIterator<Item = A>,
    A: Into<std::ffi::OsString> + Clone,
{
    let cmd = cached_command::<T>();
    let mut matches = cmd.clone().try_get_matches_from(argv)?;
    <T as clap::FromArgMatches>::from_arg_matches_mut(&mut matches).map_err(|err| {
        let mut cmd = cmd;
        err.format(&mut cmd)
    })
}

fn command_cache() -> &'static std::sync::Mutex<std::collections::HashMap<std::any::TypeId, clap::Command>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<std::any::TypeId, clap::Command>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn cached_command<T: clap::CommandFactory + 'static>() -> clap::Command {
    let id = std::any::TypeId::of::<T>();
    if let Some(cmd) = command_cache().lock().unwrap().get(&id) {
        return cmd.clone();
    }
    let cmd = T::command();
    command_cache().lock().unwrap().insert(id, cmd.clone());
    cmd
}

/// Build the cached `Command` for `T` now, so the first parse does not.
pub(crate) fn warm_command<T: clap::CommandFactory + 'static>() {
    if !command_cache().lock().unwrap().contains_key(&std::any::TypeId::of::<T>()) {
        drop(cached_command::<T>());
    }
}

/// Compose the full `kj` clap `Command` tree from every subcommand's derived
/// `*Args`. Used **only** for schema reflection (`KjBuiltin::schema`) — routing
/// stays in `dispatch`. The single-source guarantee holds at the leaf level
/// because each `dispatch_*` parses the same `*Args`. The top-level name/alias
/// list below must mirror `dispatch`'s match arms (see
/// docs/monday-clap-upgrades.md §2.1). Aliases (`ctx`, `ws`) ride on the
/// respective `*Args` as `visible_alias` so kaish's leaf-walker matches them.
pub fn kj_command() -> clap::Command {
    effect::cached_kj_args_command()
}

#[cfg(test)]
mod distillation_tests {
    use super::*;
    use crate::kj::test_helpers::{register_context, test_dispatcher};

    #[tokio::test]
    async fn invalid_distillation_budget_fails_before_provider_selection() {
        let d = test_dispatcher().await;
        let context_id = register_context(&d, Some("budget-source"), None, PrincipalId::new());
        d.kernel_db()
            .lock()
            .set_context_env(context_id, DRIFT_WORD_TARGET_ENV, "not-a-number")
            .unwrap();

        let err = d
            .distillation_limits(context_id, DistillationPurpose::DriftBrief)
            .unwrap_err();
        assert!(err.contains(DRIFT_WORD_TARGET_ENV));
        assert!(err.contains("not-a-number"));
        assert!(err.contains(&context_id.short()));
    }

    #[test]
    fn absent_distillation_settings_use_the_operation_defaults() {
        let context_id = ContextId::new();
        assert_eq!(
            parse_positive_context_env(
                &[],
                DRIFT_WORD_TARGET_ENV,
                DEFAULT_DRIFT_WORD_TARGET,
                context_id,
            )
            .unwrap(),
            750
        );
        assert_eq!(
            parse_positive_context_env(
                &[],
                CONTINUATION_WORD_TARGET_ENV,
                DEFAULT_CONTINUATION_WORD_TARGET,
                context_id,
            )
            .unwrap(),
            1_500
        );
    }
}

#[cfg(test)]
pub(crate) mod test_helpers {
    use super::*;
    use crate::block_store::shared_block_store_with_db;
    use crate::drift::shared_drift_router;
    use crate::kernel_db::KernelDb;
    use kaijutsu_types::paths::{CLIENT_ROOT, CONFIG_ROOT, MIDI_ROOT, MIDI_RUN_ROOT, RC_ROOT};

    /// Create a KjDispatcher with a temporary database and journaled blocks.
    ///
    /// Must be called from an async context (e.g., `#[tokio::test]`).
    pub async fn test_dispatcher() -> KjDispatcher {
        test_dispatcher_with_timeouts(kaijutsu_types::TimeoutPolicy::default()).await
    }

    /// Variant of `test_dispatcher` that installs a custom `TimeoutPolicy`
    /// before the kernel is wrapped in `Arc`. Used by tests that need
    /// per-call bounds (rc, hooks) tighter than the production defaults.
    pub async fn test_dispatcher_with_timeouts(
        policy: kaijutsu_types::TimeoutPolicy,
    ) -> KjDispatcher {
        test_dispatcher_configured(policy).await
    }

    /// Exercise receipt/journal transactions against the same database.
    pub async fn test_dispatcher_persistent() -> KjDispatcher {
        test_dispatcher().await
    }

    /// A dispatcher whose seeded rc tree has no `person` bucket at all — as
    /// if the host rc tree never had one. For boot-refusal tests: a live
    /// root character's `create` lifecycle has no scripts to run
    /// (`load_scripts` reads the absent directory as zero scripts, not a
    /// failure), so it binds nothing, and the boot-refusal path must say so
    /// loudly rather than serve an inert root.
    pub async fn test_dispatcher_no_root_bucket() -> KjDispatcher {
        test_dispatcher_configured_ex(kaijutsu_types::TimeoutPolicy::default(), Some("person")).await
    }

    /// Occupy every worker-pool thread with a task that blocks its thread, so
    /// work submitted afterwards stays queued and unstarted. Use this wherever
    /// a test needs the pool to hold a submission back; one parked task is not
    /// enough, because the pool has more than one thread. Send or drop the
    /// returned releases to free the pool.
    pub async fn park_runtime_pool(kernel: &Kernel) -> Vec<std::sync::mpsc::Sender<()>> {
        let mut releases = Vec::with_capacity(kernel.runtime_threads());
        for _ in 0..kernel.runtime_threads() {
            let (entered, ready) = tokio::sync::oneshot::channel();
            let (release, held) = std::sync::mpsc::channel::<()>();
            kernel.spawn_runtime_task(move |_| async move {
                entered.send(()).unwrap();
                let _ = held.recv();
            }).expect("the worker pool must accept a parking task");
            ready.await.expect("a parking task must reach its thread");
            releases.push(release);
        }
        releases
    }

    async fn test_dispatcher_configured(
        policy: kaijutsu_types::TimeoutPolicy,
    ) -> KjDispatcher {
        test_dispatcher_configured_ex(policy, None).await
    }

    /// Like [`test_dispatcher_configured`], but when `strip_rc_bucket` names
    /// a top-level rc bucket (e.g. `"person"`), that bucket's directory is
    /// removed from the seeded rc tree before it is mounted — as if the host
    /// rc tree never had it. For boot-refusal tests
    /// (`ensure_root_contexts` and root-character creation must refuse
    /// loudly, never leave an inert root behind).
    async fn test_dispatcher_configured_ex(
        policy: kaijutsu_types::TimeoutPolicy,
        strip_rc_bucket: Option<&str>,
    ) -> KjDispatcher {
        let drift = shared_drift_router();
        let kernel_db = Arc::new(parking_lot::Mutex::new(
            KernelDb::temporary().expect("temporary KernelDb"),
        ));
        // Create default workspace for test contexts
        {
            let db = kernel_db.lock();
            db.get_or_create_default_workspace(PrincipalId::system())
                .unwrap();
            let reviewer = test_reviewer_principal();
            db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("person".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: reviewer,
                name: "amy".to_string(),
                created_at: 0,
                retired_at: None,
                handoff_ctx: None, root_ctx: None, root: true,
            })
            .unwrap();
            seed_test_performer(&db);
        }
        let workspace = kernel_db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let blocks = shared_block_store_with_db(kernel_db.clone(), workspace, PrincipalId::system());
        // One throwaway root holds BOTH the kernel data_dir and the seeded
        // /config/rc tree, so the kernel's cleanup guard removes them together when
        // the dispatcher (and its kernel) drops — no leaked `/tmp` dirs across
        // repeated test runs. `Kernel::new` takes a required data_dir (no XDG
        // fallback), so a test can never resolve CAS to the user's real store.
        let root = std::env::temp_dir().join(format!("kj-test-{}", ContextId::new().to_hex()));
        let kernel_data = root.join("kernel");
        let rc_tmp = root.join("rc");
        std::fs::create_dir_all(&kernel_data).expect("create kernel data dir");
        std::fs::create_dir_all(&rc_tmp).expect("create rc test dir");
        seed_test_rc(&rc_tmp, false);
        if let Some(bucket) = strip_rc_bucket {
            std::fs::remove_dir_all(rc_tmp.join(bucket))
                .expect("remove rc bucket for test");
        }
        let kernel = Arc::new(
            Kernel::new("test", &kernel_data, blocks.clone(), kernel_db.clone())
                .await
                .with_timeouts(policy)
                .with_temp_cleanup(root.clone()),
        );
        // Rc uses real host files; every accepted block mutation is journaled.
        kernel
            .mount(RC_ROOT, crate::vfs::LocalBackend::new(&rc_tmp))
            .await;
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).expect("create config test dir");
        crate::config_seed::seed_entries_into_dir(
            CONFIG_ROOT,
            crate::config_seed::config_seed_files(),
            &config_dir,
        )
        .expect("seed config test files");
        kernel
            .mount(CONFIG_ROOT, crate::vfs::LocalBackend::new(&config_dir))
            .await;
        KjDispatcher::new(drift, blocks, kernel_db, kernel)
    }

    /// A dispatcher whose four config trees (`/config/rc`, `/config/kernel`,
    /// `/config/client`, `/config/midi`) are ordinary host directories
    /// (`LocalBackend`), each seeded from its embedded defaults — the
    /// production wiring (`docs/config-namespace.md`). Use this for `kj rc` /
    /// `kj config` / `kj midi` / lifecycle tests that must exercise the real
    /// mount end-to-end, not just the backend-agnostic kj layer.
    ///
    /// Like `test_dispatcher`, this journals accepted block mutations in the
    /// kernel database. Its additional mounts exercise the production config
    /// namespace; host execution remains denied unless explicitly enabled.
    pub async fn test_dispatcher_rc() -> KjDispatcher {
        test_dispatcher_rc_configured(false).await
    }

    /// Create an rc test dispatcher with host subprocess execution enabled.
    pub async fn test_dispatcher_rc_with_host_exec() -> KjDispatcher {
        test_dispatcher_rc_configured(true).await
    }

    async fn test_dispatcher_rc_configured(host_exec: bool) -> KjDispatcher {
        let drift = shared_drift_router();
        let kernel_db = Arc::new(parking_lot::Mutex::new(
            KernelDb::temporary().expect("temporary KernelDb"),
        ));
        let ws_id = {
            let db = kernel_db.lock();
            seed_test_performer(&db);
            db.get_or_create_default_workspace(PrincipalId::system())
                .unwrap()
        };
        let blocks =
            shared_block_store_with_db(kernel_db.clone(), ws_id, PrincipalId::system());
        let root = std::env::temp_dir().join(format!("kj-rc-test-{}", ContextId::new().to_hex()));
        let kernel_data = root.join("kernel");
        std::fs::create_dir_all(&kernel_data).expect("create kernel data dir");
        let kernel = Arc::new(
            Kernel::new("test", &kernel_data, blocks.clone(), kernel_db.clone())
                .await
                .with_temp_cleanup(root.clone()),
        );
        let rc_dir = root.join("rc");
        std::fs::create_dir_all(&rc_dir).expect("create rc dir");
        seed_test_rc(&rc_dir, host_exec);
        kernel.mount(RC_ROOT, crate::vfs::LocalBackend::new(&rc_dir)).await;
        // Config files live on the same host-directory shape at /config/kernel
        // — seed it too so `kj config` tests exercise the real path.
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).expect("create config dir");
        crate::config_seed::seed_entries_into_dir(
            CONFIG_ROOT,
            crate::config_seed::config_seed_files(),
            &config_dir,
        )
        .expect("seed config into the tree");
        kernel.mount(CONFIG_ROOT, crate::vfs::LocalBackend::new(&config_dir)).await;
        // Per-client config lives on the same host-directory shape at
        // /config/client (mirrors production's mount trio) — seed and mount
        // it too so `kj config list` tests exercise the real path.
        let client_dir = root.join("client");
        std::fs::create_dir_all(&client_dir).expect("create client dir");
        crate::config_seed::seed_entries_into_dir(
            CLIENT_ROOT,
            crate::config_seed::client_seed_files(),
            &client_dir,
        )
        .expect("seed client config into the tree");
        kernel.mount(CLIENT_ROOT, crate::vfs::LocalBackend::new(&client_dir)).await;
        // MIDI device profiles live on the same host-directory shape at
        // /config/midi (docs/midi-next.md "Storage and identity") — seed and
        // mount it too so `kj midi list/show` tests exercise the real path.
        let midi_dir = root.join("midi");
        std::fs::create_dir_all(&midi_dir).expect("create midi dir");
        crate::config_seed::seed_entries_into_dir(
            MIDI_ROOT,
            crate::midi_seed::seed_files(),
            &midi_dir,
        )
        .expect("seed midi devices into the tree");
        kernel.mount(MIDI_ROOT, crate::vfs::LocalBackend::new(&midi_dir)).await;
        // The ephemeral, sink-fed presence view over the same kernel's store
        // (docs/midi-next.md "Presence is sink-fed") — mounted here too so
        // `kj midi list`'s presence column reads the real `/run/midi` path.
        let presence_fs =
            crate::midi_presence::MidiPresenceFs::new(kernel.midi_presence().clone());
        kernel.mount(MIDI_RUN_ROOT, presence_fs).await;
        // The live roster's read-only view, over the SAME `RosterStore`
        // instance `KjDispatcher` uses (`new_with_roster` — see its doc for
        // why a second, independently-constructed store would be a bug) so
        // `kj roster status`/`list` and `/run/roster` tests observe one
        // shared generation counter, matching production wiring.
        let roster = std::sync::Arc::new(crate::roster::RosterStore::new(kernel_db.clone()));
        kernel
            .mount(kaijutsu_types::paths::ROSTER_RUN_ROOT, crate::vfs::RosterFs::new(roster.clone()))
            .await;
        KjDispatcher::new_with_roster(drift, blocks, kernel_db, kernel, roster)
    }

    /// Seed a temporary rc tree and choose whether its role bindings may grant
    /// host subprocess execution.
    fn seed_test_rc(rc_root: &std::path::Path, host_exec: bool) {
        crate::seed_scripts::ensure_rc_seed_files(rc_root).expect("seed rc test files");
        if host_exec {
            return;
        }

        let prefix = format!("{RC_ROOT}/");
        for (canonical, body) in crate::seed_scripts::seed_files() {
            if !matches!(
                canonical.as_str(),
                "/config/rc/person/create/S10-binding.kai"
                    | "/config/rc/banto/create/S10-binding.kai"
                    | "/config/rc/senpai/create/S10-binding.kai"
                    | "/config/rc/coder/create/S10-binding.kai"
                    | "/config/rc/kohai/create/S10-binding.kai"
                    | "/config/rc/lib/create/S10-binding.kai"
            ) {
                continue;
            }
            let rel = canonical
                .strip_prefix(&prefix)
                .expect("every seed path lives under the rc root");
            assert!(
                body.contains("kj binding allow \"exec\"\n"),
                "test rc seed {canonical} lacks its exec grant"
            );
            std::fs::write(
                rc_root.join(rel),
                body.replace("kj binding allow \"exec\"\n", ""),
            )
            .expect("remove host-exec grant from test rc seed");
        }
    }

    /// Install an rc script in the mounted `/config/rc` tree, through the same
    /// VFS-direct path `kj rc` uses (write straight to the mounted host
    /// backend, no FileDocumentCache mirror).
    pub async fn install_rc_script_file(dispatcher: &KjDispatcher, path: &str, content: &str) {
        use crate::vfs::VfsOps;
        dispatcher
            .kernel()
            .vfs()
            .write_all(std::path::Path::new(path), content.as_bytes())
            .await
            .expect("write rc script file");
    }

    /// Create a KjCaller with fresh IDs for testing.
    ///
    /// Privileged by default: this stands in for the trusted control plane in
    /// verb-mechanics tests (its context_id is a fresh, unregistered id with no
    /// binding, so it would otherwise be denied by the kj capability gates).
    /// Capability tests construct non-privileged callers explicitly via
    /// [`caller_with_context`].
    pub fn test_caller() -> KjCaller {
        let principal_id = PrincipalId::new();
        KjCaller {
            principal_id,
            actor_id: principal_id,
            reviewer_id: Some(test_reviewer_principal()),
            context_id: Some(ContextId::new()),
            session_id: SessionId::new(),
            confirmed: false,
            rc_depth: 0,
            privileged: true,
            cancel: CancellationToken::new(),
        }
    }

    /// The assigned reviewer for ordinary gate/ledger fixtures. Keeping one
    /// stable identity lets a second test seat represent the director who
    /// reviews work from otherwise fresh test callers.
    pub fn test_reviewer_principal() -> PrincipalId {
        static REVIEWER: std::sync::OnceLock<PrincipalId> = std::sync::OnceLock::new();
        *REVIEWER.get_or_init(PrincipalId::new)
    }

    /// The live, non-root character `kj context create` assigns in tests; its
    /// rc directory is `coder`.
    pub const TEST_PERFORMER: &str = "kohai-tester";

    /// Insert [`TEST_PERFORMER`] unless it exists.
    pub fn seed_test_performer(db: &KernelDb) -> PrincipalId {
        if let Some(sheet) = db.get_character_by_name(TEST_PERFORMER).unwrap() {
            return sheet.principal_id;
        }
        let principal_id = PrincipalId::new();
        db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".to_string()), console_ctx: None, mcp_hub_ctx: None,
            principal_id, name: TEST_PERFORMER.to_string(), created_at: 0, retired_at: None,
            handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        principal_id
    }

    /// The character `rc-<dir>`, whose rc directory is `dir`, inserted on
    /// first use. `kj context create rc-<dir>` makes a context
    /// that runs `/config/rc/<dir>/`. Returns its name.
    pub fn rc_dir_performer(db: &KernelDb, dir: &str) -> String {
        let name = format!("rc-{dir}");
        if db.get_character_by_name(&name).unwrap().is_none() {
            db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some(dir.to_string()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: PrincipalId::new(), name: name.clone(), created_at: 0,
                retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        name
    }

    /// [`rc_dir_performer`] through the dispatcher, with the lock released
    /// before it returns.
    pub fn rc_performer(dispatcher: &KjDispatcher, dir: &str) -> String {
        rc_dir_performer(&dispatcher.kernel_db().lock(), dir)
    }

    /// Make `ctx` run `/config/rc/<dir>/`. A context with no performer is given [`rc_dir_performer`]; one that has a
    /// performer keeps it, and that character's rc directory becomes `dir`.
    pub fn perform_with_rc_dir(dispatcher: &KjDispatcher, ctx: ContextId, dir: &str) {
        let db = dispatcher.kernel_db().lock();
        match db.get_context(ctx).unwrap().expect("perform_with_rc_dir: the context exists").performer {
            Some(performer) => match db.get_character(performer).unwrap() {
                Some(_) => db.set_character_rc_dir(performer, Some(dir)).unwrap(),
                None => db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some(dir.to_string()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id: performer, name: format!("performer-{}", performer.short()), created_at: 0,
                    retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
                }).unwrap(),
            },
            None => {
                let name = rc_dir_performer(&db, dir);
                let performer = db.get_character_by_name(&name).unwrap().unwrap().principal_id;
                db.update_performer(ctx, Some(performer)).unwrap();
            }
        }
    }

    /// Register a context played by `created_by` whose context character
    /// copies the slots of a character giving each of `roles` the model `mock-model` on the
    /// `mock` backend. The character is created when absent.
    pub fn register_context_with_model(
        dispatcher: &KjDispatcher,
        label: Option<&str>,
        forked_from: Option<ContextId>,
        created_by: PrincipalId,
        roles: &[&str],
    ) -> ContextId {
        let entries: Vec<(&str, &str, &str)> = roles.iter().map(|role| (*role, "mock", "mock-model")).collect();
        register_context_with_models(dispatcher, label, forked_from, created_by, &entries)
    }

    /// Like [`register_context_with_model`], with a `(role, backend, model)`
    /// per slot.
    pub fn register_context_with_models(
        dispatcher: &KjDispatcher,
        label: Option<&str>,
        forked_from: Option<ContextId>,
        created_by: PrincipalId,
        entries: &[(&str, &str, &str)],
    ) -> ContextId {
        {
            let db = dispatcher.kernel_db().lock();
            if db.get_character(created_by).unwrap().is_none() {
                db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id: created_by, name: format!("model-{}", created_by.short()), created_at: 0,
                    retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
                }).unwrap();
            }
            db.seed_test_slot_entries(created_by, entries).unwrap();
        }
        let context = register_context(dispatcher, label, forked_from, created_by);
        dispatcher.kernel_db().lock().assign_stand_in_character(context, created_by).unwrap();
        context
    }

    /// The test reviewer's root context, registered on first use: labeled
    /// `amy`, played by the root character `amy`, with no parent. `amy` is
    /// the lineage root of every context registered under it.
    pub fn register_root_context(dispatcher: &KjDispatcher) -> ContextId {
        let amy = test_reviewer_principal();
        if let Some(root) = dispatcher.kernel_db().lock().find_context_by_label("amy").unwrap() {
            return root.context_id;
        }
        let root = register_context(dispatcher, Some("amy"), None, amy);
        dispatcher.kernel_db().lock().assign_test_review(root, Some(amy), None).unwrap();
        root
    }

    /// Register a context under `amy`'s root context, so `amy` reviews its
    /// asks through the walk.
    pub fn register_rooted_context(dispatcher: &KjDispatcher, label: Option<&str>, created_by: PrincipalId) -> ContextId {
        let root = register_root_context(dispatcher);
        let context = register_context(dispatcher, label, Some(root), created_by);
        // The creator runs it, as a context character under `amy`'s console.
        dispatcher.kernel_db().lock().assign_stand_in_character(context, created_by).unwrap();
        context
    }

    /// Create a caller with a specific context_id.
    pub fn caller_with_context(context_id: ContextId) -> KjCaller {
        let principal_id = PrincipalId::new();
        KjCaller {
            principal_id,
            actor_id: principal_id,
            reviewer_id: Some(test_reviewer_principal()),
            context_id: Some(context_id),
            session_id: SessionId::new(),
            confirmed: false,
            rc_depth: 0,
            privileged: false,
            cancel: CancellationToken::new(),
        }
    }

    /// A normal gate caller whose context exists under `amy`'s root context,
    /// so its asks resolve `amy` as reviewer through the walk.
    pub fn registered_caller(dispatcher: &KjDispatcher) -> KjCaller {
        let mut caller = test_caller();
        let root = register_root_context(dispatcher);
        let context = register_context(dispatcher, None, Some(root), caller.principal_id);
        dispatcher.kernel_db().lock().assign_stand_in_character(context, caller.principal_id).unwrap();
        caller.context_id = Some(context);
        caller
    }

    /// Create a confirmed caller (for testing destructive ops post-latch).
    /// Privileged for the same reason as [`test_caller`]: it's a trusted
    /// control-plane fixture, and some destructive-op tests target unregistered
    /// contexts that carry no binding.
    pub fn confirmed_caller(context_id: ContextId) -> KjCaller {
        let principal_id = PrincipalId::new();
        KjCaller {
            principal_id,
            actor_id: principal_id,
            reviewer_id: None,
            context_id: Some(context_id),
            session_id: SessionId::new(),
            confirmed: true,
            rc_depth: 0,
            privileged: true,
            cancel: CancellationToken::new(),
        }
    }

    /// Give `caller`'s actor a live character sheet if it has none, so it may
    /// `kj context create` (`docs/senpai-kohai.md`, "Creating, forking, rotating").
    ///
    /// A caller's registered context that has no context character gets one
    /// of the actor, so the caller's `kj context create` has a context to answer
    /// to.
    pub fn give_character(dispatcher: &KjDispatcher, caller: &KjCaller) {
        let db = dispatcher.kernel_db().lock();
        if db.get_character(caller.actor_id).unwrap().is_none() {
            db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: caller.actor_id, name: format!("caller-{}", caller.actor_id.short()), created_at: 0,
                retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        if let Some(context) = caller.context_id
            && db.get_context(context).unwrap().is_some()
            && db.context_character(context).unwrap().is_none()
        {
            db.assign_stand_in_character(context, caller.actor_id).unwrap();
        }
    }

    /// A confirmed caller acting as a new live character that performs
    /// `context`, so it holds the senpai of every kohai of `context` and has
    /// authority over them (`docs/senpai-kohai.md`, "Authority"). Contexts
    /// already registered under `context` become its kohai.
    pub fn confirmed_holder_caller(dispatcher: &KjDispatcher, context: ContextId) -> KjCaller {
        let caller = confirmed_caller(context);
        let db = dispatcher.kernel_db().lock();
        db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: caller.actor_id, name: format!("holder-{}", caller.actor_id.short()), created_at: 0,
            retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        db.update_performer(context, Some(caller.actor_id)).unwrap();
        // Contexts registered under `context` are its kohai, each run by a
        // stand-in character.
        let children: Vec<ContextId> = db.list_all_contexts().unwrap().into_iter()
            .filter(|row| row.forked_from == Some(context) && row.context_id != context)
            .map(|row| row.context_id)
            .collect();
        for child in children {
            if db.context_character(child).unwrap().is_none() {
                db.assign_stand_in_character(child, PrincipalId::new()).unwrap();
            }
        }
        caller
    }

    /// A new live root character: a person's hands, whose uncovered shell
    /// statements run without an ask. For tests that are not about the ask.
    pub fn root_character(dispatcher: &KjDispatcher) -> PrincipalId {
        let principal = PrincipalId::new();
        dispatcher.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("person".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: principal, name: format!("root-{principal}"), created_at: 0, retired_at: None,
            handoff_ctx: None, root_ctx: None, root: true,
        }).unwrap();
        principal
    }

    /// Register a context in both KernelDb and DriftRouter.
    pub fn register_context(
        dispatcher: &KjDispatcher,
        label: Option<&str>,
        forked_from: Option<ContextId>,
        created_by: PrincipalId,
    ) -> ContextId {
        let id = ContextId::new();
        let _kernel_id = dispatcher.kernel_id();

        // Insert document + context into KernelDb
        {
            let mut db = dispatcher.kernel_db().lock();
            let ws_id = db
                .get_or_create_default_workspace(created_by)
                .unwrap();

            // Document row first (contexts FK to documents)
            db.insert_document(&crate::kernel_db::DocumentRow {
                document_id: id,
                workspace_id: ws_id,
                doc_kind: kaijutsu_types::DocKind::Conversation,
                language: None,
                path: None,
                created_at: kaijutsu_types::now_millis() as i64,
                created_by,
            })
            .unwrap();

            let row = crate::kernel_db::ContextRow {
                context_id: id,
                label: label.map(|s| s.to_string()),
                system_prompt: None,
                context_state: kaijutsu_types::ContextState::Live,
                created_at: kaijutsu_types::now_millis() as i64,
                created_by,
                forked_from,
                fork_kind: forked_from.map(|_| kaijutsu_types::ForkKind::Full),
                archived_at: None,
                workspace_id: None,
                preset_id: None,
                concluded_at: None,
                last_activity_at: None,
                promoted_at: None,
                demoted_at: None,
                paused_at: None,
                origin_host: None,
                performer: None, senpai_ctx: None, persona: None, board_id: None,
                // A context registered under a parent answers to it, as a create or a fork would.
            };
            db.insert_context(&row).unwrap();
            // A context registered under a parent answers to it once both
            // have instances, as a create or a fork would.
            db.note_senpai_intent(id, forked_from).unwrap();

            // Grant test contexts a fully-capable loadout by default so the kj
            // capability gates don't trip verb-*mechanics* tests. Capability
            // tests (kj::binding, the *_denied gate tests) clear or narrow this
            // explicitly via `broker().clear_binding` / `set_binding`. Written
            // straight to the DB (the authoritative source `require_cap` reads).
            let mut binding = crate::mcp::ContextToolBinding::new();
            binding.grant(crate::mcp::Capability::AllInstances);
            binding.grant(crate::mcp::Capability::AllFacades);
            binding.grant(crate::mcp::Capability::Admin);
            binding.grant(crate::mcp::Capability::Drive);
            binding.grant(crate::mcp::Capability::Fork);
            binding.grant(crate::mcp::Capability::Drift);
            binding.grant(crate::mcp::Capability::Transport);
            binding.grant(crate::mcp::Capability::Operator);
            binding.grant(crate::mcp::Capability::ConfigWrite);
            binding.grant(crate::mcp::Capability::House);
            db.upsert_context_binding(id, &binding).unwrap();
        }

        // Register in DriftRouter
        dispatcher
            .drift_router()
            .write()
            .register(id, label, forked_from, created_by)
            .unwrap();

        id
    }
}

#[cfg(test)]
mod unjoined_context_tests {
    //! Regression tests for the "no active context joined" guards.
    //!
    //! These tests exist to catch future refactors that remove either the
    //! dispatcher early-return in `dispatch()` or the per-leaf `require_context()`
    //! guards in `fork.rs` / `stage.rs` / `drift.rs` / `prompt.rs`. Without them,
    //! a caller with `context_id: None` would panic inside the kernel instead
    //! of receiving a friendly error.

    use super::test_helpers::*;
    use super::*;

    fn s(v: &str) -> String {
        v.to_string()
    }

    /// A caller with no joined context — the state the kernel sees when the
    /// shell dispatches `kj <cmd>` before the user has run `kj context switch`.
    fn unjoined_caller() -> KjCaller {
        let principal_id = PrincipalId::new();
        KjCaller {
            principal_id,
            actor_id: principal_id,
            reviewer_id: None,
            context_id: None,
            session_id: SessionId::new(),
            confirmed: false,
            rc_depth: 0,
            privileged: false,
            cancel: CancellationToken::new(),
        }
    }

    fn assert_unjoined_error(result: &KjResult, cmd: &str) {
        match result {
            KjResult::Err(msg) => assert!(
                msg.contains("no active context joined"),
                "{cmd}: expected friendly unjoined error, got: {msg}"
            ),
            other => panic!("{cmd}: expected KjResult::Err, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn require_context_returns_friendly_err() {
        let caller = unjoined_caller();
        let err = caller.require_context().unwrap_err();
        assert_unjoined_error(&err, "require_context");
    }

    #[tokio::test]
    async fn fork_without_context_errors_friendly() {
        let d = test_dispatcher().await;
        let caller = unjoined_caller();
        let result = d
            .dispatch(&[s("fork"), s("--name"), s("foo")], &caller)
            .await;
        assert_unjoined_error(&result, "kj fork");
    }

    #[tokio::test]
    async fn stage_status_without_context_errors_friendly() {
        let d = test_dispatcher().await;
        let caller = unjoined_caller();
        let result = d.dispatch(&[s("stage"), s("status")], &caller).await;
        assert_unjoined_error(&result, "kj stage status");
    }

    #[tokio::test]
    async fn drift_push_without_context_errors_friendly() {
        let d = test_dispatcher().await;
        let caller = unjoined_caller();
        let result = d
            .dispatch(&[s("drift"), s("push"), s("some-target"), s("body")], &caller)
            .await;
        assert_unjoined_error(&result, "kj drift push");
    }

    #[tokio::test]
    async fn help_without_context_still_works() {
        let d = test_dispatcher().await;
        let caller = unjoined_caller();
        let result = d.dispatch(&[s("help")], &caller).await;
        assert!(
            matches!(result, KjResult::Ok { .. }),
            "kj help should succeed without a joined context, got {result:?}"
        );
    }
}

#[cfg(test)]
mod help_footgun_tests {
    //! Regression: a trailing bare `help` after a creative/destructive verb must
    //! render the leaf's clap help, NOT bind as a positional value (which used to
    //! silently mint a context named "help").

    use super::test_helpers::*;
    use super::*;

    fn s(v: &str) -> String {
        v.to_string()
    }

    #[tokio::test]
    async fn context_create_help_shows_help_and_creates_nothing() {
        let d = test_dispatcher().await;
        let caller = test_caller();

        let result = d
            .dispatch(&[s("context"), s("create"), s("help")], &caller)
            .await;

        // It rendered help (ephemeral Ok), not a creation/switch result.
        match &result {
            KjResult::Ok {
                message,
                ephemeral,
                ..
            } => {
                assert!(*ephemeral, "help output should be ephemeral: {result:?}");
                assert!(
                    message.to_lowercase().contains("usage"),
                    "expected clap help text, got: {message}"
                );
            }
            other => panic!("expected help Ok, got {other:?}"),
        }

        // The headline guarantee: no context named "help" was born.
        let created = d
            .kernel_db()
            .lock()
            .find_context_by_label("help")
            .expect("db query ok");
        assert!(
            created.is_none(),
            "`kj context create help` must not mint a context labelled 'help'"
        );
    }

    #[tokio::test]
    async fn context_bare_help_shows_subcommand_help() {
        let d = test_dispatcher().await;
        let caller = test_caller();
        let result = d.dispatch(&[s("context"), s("help")], &caller).await;
        assert!(
            matches!(&result, KjResult::Ok { ephemeral: true, .. }),
            "`kj context help` should render context help, got {result:?}"
        );
    }

    #[tokio::test]
    async fn name_flag_value_help_is_not_treated_as_help_request() {
        // `--name help` is a deliberate label, not a help request — the context
        // is actually created.
        let d = test_dispatcher().await;
        let parent = register_context(&d, Some("parent"), None, PrincipalId::new());
        let caller = caller_with_context(parent);
        crate::kj::test_helpers::give_character(&d, &caller);
        let result = d
            .dispatch(&[s("context"), s("create"), s("kohai-tester"), s("--name"), s("help")], &caller)
            .await;
        assert!(
            !matches!(&result, KjResult::Ok { message, .. } if message.to_lowercase().contains("usage")),
            "`--name help` must not trigger help rendering, got {result:?}"
        );
        let created = d
            .kernel_db()
            .lock()
            .find_context_by_label("help")
            .expect("db query ok");
        assert!(
            created.is_some(),
            "`kj context create --name help` should mint a context labelled 'help'"
        );
    }
}

#[cfg(test)]
mod require_cap_outcome_tests {
    //! The authz gate has three outcomes and they must stay three.
    //!
    //! `require_cap` used to collapse them with `.ok().flatten()`: a KernelDb
    //! read *failure* was indistinguishable from an ordinary missing grant, and
    //! every denial advised `kj binding allow` — a door
    //! `binding::authorize_binding_write` holds shut against exactly the caller
    //! who reads the message (widening needs privileged or binding-admin).
    //! Each test below fails if one of those distinctions collapses again.

    use super::test_helpers::*;
    use super::*;
    use crate::mcp::{Capability, ContextToolBinding};

    fn denial(result: Result<(), KjResult>) -> String {
        match result {
            Ok(()) => panic!("expected a denial, got Ok"),
            Err(k) => k.message().to_string(),
        }
    }

    /// "We could not read the loadout" must never be phrased as "you lack the
    /// capability" — the operator would go hunting for a grant that isn't the
    /// problem while a DB fault goes unreported.
    #[tokio::test]
    async fn db_read_failure_does_not_masquerade_as_a_missing_grant() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("poisoned"), None, PrincipalId::new());
        // Drop a binding detail table out from under a context that still has
        // its parent row, so `get_context_binding` fails partway through.
        d.kernel_db()
            .lock()
            .poison_context_binding_detail_table_for_test()
            .expect("poison the binding detail table");

        let msg = denial(d.require_cap(&caller_with_context(ctx), Capability::Operator, "test"));
        assert!(
            msg.contains("authorization unavailable"),
            "a DB read failure should say so: {msg}"
        );
        assert!(
            !msg.contains("lacks the"),
            "a DB failure must not read as a missing grant: {msg}"
        );
        assert!(
            !msg.contains("no loadout"),
            "a DB failure must not read as an unbound context: {msg}"
        );
    }

    /// The locked-door regression: an unbound context cannot widen itself, so
    /// the denial must name the exits that are actually ungated.
    #[tokio::test]
    async fn unbound_context_is_told_an_exit_that_works() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("unbound"), None, PrincipalId::new());
        d.kernel_db()
            .lock()
            .delete_context_binding(ctx)
            .expect("delete the binding row");

        let msg = denial(d.require_cap(&caller_with_context(ctx), Capability::Operator, "test"));
        assert!(msg.contains("no loadout"), "should name the state: {msg}");
        assert!(
            msg.contains("'operator' capability"),
            "should still name the capability the verb needed: {msg}"
        );
        assert!(
            msg.contains("kj context rebind"),
            "should offer the repair: {msg}"
        );
        assert!(
            msg.contains("kj context switch"),
            "should offer the ungated exit: {msg}"
        );
        assert!(
            !msg.contains("kj binding allow"),
            "this caller can never widen itself — advising it is the bug: {msg}"
        );
    }

    /// Outcome, not row presence: a binding row that grants nothing leaves the
    /// context every bit as inert as a missing row, and gets the same answer.
    #[tokio::test]
    async fn empty_binding_reads_as_unbound_not_as_a_missing_grant() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("empty"), None, PrincipalId::new());
        d.kernel_db()
            .lock()
            .upsert_context_binding(ctx, &ContextToolBinding::new())
            .expect("write an empty binding");

        let msg = denial(d.require_cap(&caller_with_context(ctx), Capability::Operator, "test"));
        assert!(
            msg.contains("empty loadout") && msg.contains("kj context rebind"),
            "an empty loadout is the same outcome as none: {msg}"
        );
    }

    /// A context that *is* bound but lacks one capability is a different case:
    /// it keeps the capability-named denial, but the remedy is routed to a
    /// binding-admin context, because no context may widen itself.
    #[tokio::test]
    async fn bound_context_missing_one_cap_is_pointed_at_a_binding_admin() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("narrow"), None, PrincipalId::new());
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::AllInstances); // non-empty, but no `operator`
        d.kernel_db()
            .lock()
            .upsert_context_binding(ctx, &binding)
            .expect("write a narrow binding");

        let msg = denial(d.require_cap(&caller_with_context(ctx), Capability::Operator, "test"));
        assert!(
            msg.contains("lacks the 'operator' capability"),
            "should still name the missing capability: {msg}"
        );
        assert!(
            msg.contains("binding-admin"),
            "the remedy belongs to a binding-admin context: {msg}"
        );
        assert!(
            !msg.contains("no loadout") && !msg.contains("empty loadout"),
            "a bound context is not the unbound case: {msg}"
        );
    }

    /// The gate still passes what it should — these messages are only reached
    /// on denial.
    #[tokio::test]
    async fn a_granted_capability_still_passes() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("granted"), None, PrincipalId::new());
        assert!(
            d.require_cap(&caller_with_context(ctx), Capability::Operator, "test")
                .is_ok(),
            "register_context grants operator"
        );
    }

    /// `has_usable_loadout` answers "we could not tell" as an error, never as a
    /// `false` — `kj context rebind` gates on it, and a DB fault must not look
    /// like an invitation to re-run the create lifecycle.
    #[tokio::test]
    async fn has_usable_loadout_reports_db_failure_rather_than_false() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("poisoned"), None, PrincipalId::new());
        assert_eq!(
            d.has_usable_loadout(ctx),
            Ok(true),
            "the seeded test loadout is usable"
        );

        d.kernel_db()
            .lock()
            .poison_context_binding_detail_table_for_test()
            .expect("poison the binding detail table");
        assert!(
            d.has_usable_loadout(ctx).is_err(),
            "a DB read failure is not the same answer as 'has no loadout'"
        );
    }
}

/// The published-prose test: `kj` help is shipped to models, so it is checked
/// like any other product surface.
///
/// AGENTS.md "Writing style", "Published text" is the rule this enforces. Every
/// `///` on a clap struct reaches an agent through [`kj_command`] reflection,
/// which makes an internal module path a dead end for its reader and an
/// undocumented positional a guess. Both are cheap to introduce and invisible
/// without a test, because nothing else reads this prose back.
#[cfg(test)]
mod published_prose {
    use super::kj_command;

    /// Walk every command and subcommand, yielding `(path, kind, text)` for
    /// each piece of published prose: the command's own `about`, and each
    /// argument's help.
    fn published_text(cmd: &clap::Command, path: &str, out: &mut Vec<(String, String, String)>) {
        let here = if path.is_empty() {
            cmd.get_name().to_string()
        } else {
            format!("{path} {}", cmd.get_name())
        };
        if let Some(about) = cmd.get_about() {
            out.push((here.clone(), "about".to_string(), about.to_string()));
        }
        if let Some(long_about) = cmd.get_long_about() {
            out.push((here.clone(), "long_about".to_string(), long_about.to_string()));
        }
        for arg in cmd.get_arguments() {
            if matches!(arg.get_id().as_str(), "help" | "version" | "json") {
                continue;
            }
            let help = arg.get_help().map(|h| h.to_string()).unwrap_or_default();
            let kind = if arg.is_positional() { "positional" } else { "flag" };
            out.push((
                format!("{here} <{}>", arg.get_id()),
                kind.to_string(),
                help,
            ));
        }
        for sub in cmd.get_subcommands() {
            published_text(sub, &here, out);
        }
    }

    /// A Rust path (`some_crate::some_module`) in published help is
    /// unresolvable to the agent reading it. Rationale belongs in a `//`
    /// comment, which reflection never publishes.
    fn looks_like_a_rust_path(text: &str) -> bool {
        // A `kj ...` example is the one legitimate `::`-free-form exception;
        // everything else carrying `::` is a Rust path. Type-qualified paths
        // (`ContextRow::paused_at`) count — an earlier version of this check
        // required a lowercase first letter and let every one of them through.
        text.split_whitespace().any(|word| {
            let w = word.trim_matches(|c: char| !c.is_alphanumeric() && c != ':' && c != '_');
            w.contains("::") && !w.starts_with("kj")
        })
    }

    #[test]
    fn published_help_does_not_leak_internal_rust_paths() {
        let cmd = kj_command();
        let mut all = Vec::new();
        published_text(&cmd, "", &mut all);

        let leaks: Vec<_> = all
            .iter()
            .filter(|(_, _, text)| looks_like_a_rust_path(text))
            .collect();

        assert!(
            leaks.is_empty(),
            "published `kj` help must not name internal Rust paths — move the \
             reference into a `//` comment (AGENTS.md \"Writing style\", \
             \"Published text\"). Found {}:\n{}",
            leaks.len(),
            leaks
                .iter()
                .map(|(path, kind, text)| format!("  {path} ({kind}): {text}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    /// A required positional with no help is the opposite failure from a wordy
    /// one, and worse: the reader cannot even guess what to pass.
    #[test]
    fn every_required_positional_publishes_a_description() {
        let cmd = kj_command();
        let mut all = Vec::new();
        published_text(&cmd, "", &mut all);

        let undocumented: Vec<_> = all
            .iter()
            .filter(|(_, kind, text)| kind == "positional" && text.trim().is_empty())
            .collect();

        assert!(
            undocumented.is_empty(),
            "every published positional needs a description saying what to pass \
             and where to get it (AGENTS.md \"Writing style\", \"Published \
             text\"). Found {}:\n{}",
            undocumented.len(),
            undocumented
                .iter()
                .map(|(path, _, _)| format!("  {path}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
}

#[cfg(test)]
mod destroy_latches_at_dispatch_tests {
    //! `dispatch()` latches every `Destroy`
    //! verb itself, before routing to a handler. Proven on every reflected
    //! leaf rather than the seven verbs by name, so a future `Destroy` verb
    //! is covered without a new test: a handler that ran would return `Err`
    //! for a nonexistent target, never a `Latch`.

    use super::test_helpers::*;
    use super::*;

    #[tokio::test]
    async fn every_destroy_clause_latches_unconfirmed() {
        let d = test_dispatcher().await;
        let caller = test_caller();
        let leaves = reflect::reflect_leaves();

        let mut destroy_clauses = 0;
        let mut failed = Vec::new();
        for leaf in &leaves {
            let clause = reflect::synthesize_clause(&leaf);
            let argv = reflect::clause_argv(&clause);
            if !matches!(effect::classify(&argv), Ok(effect::Effect::Destroy)) {
                continue;
            }
            destroy_clauses += 1;
            let result = d.dispatch(&argv, &caller).await;
            if !result.is_latch() {
                failed.push(format!("{clause}: {result:?}"));
            }
        }
        assert!(
            destroy_clauses > 0,
            "no Destroy clause found among reflected leaves — this test would pass vacuously"
        );
        assert!(
            failed.is_empty(),
            "{} Destroy clause(s) did not latch unconfirmed (a handler ran):\n{}",
            failed.len(),
            failed.join("\n")
        );
    }
}

#[cfg(test)]
mod dispatch_size_tests {
    //! `dispatch` is re-entered from rc scripts through kaish, so its frame
    //! repeats on one thread's stack (2 MB for a test thread or a tokio
    //! worker).

    use super::test_helpers::*;

    /// Bound on the `dispatch` future. When this trips, await the new large
    /// handler through `boxed(|| ...)` as `dispatch` does for
    /// every async verb, instead of raising the bound.
    const DISPATCH_FUTURE_MAX_BYTES: usize = 8 * 1024;

    #[tokio::test]
    async fn dispatch_future_stays_small() {
        let d = test_dispatcher().await;
        let caller = test_caller();
        let argv: Vec<String> = Vec::new();
        let future = d.dispatch(&argv, &caller);
        let size = std::mem::size_of_val(&future);
        assert!(
            size <= DISPATCH_FUTURE_MAX_BYTES,
            "the kj dispatch future is {size} bytes, over {DISPATCH_FUTURE_MAX_BYTES}; \
             await the new large handler through boxed(|| ...) in dispatch"
        );
    }
}

#[cfg(test)]
mod house_verb_tests {
    //! House verbs need the `house` capability (`kj/house.rs`). A worker
    //! context is refused them before the handler runs and does not see them in
    //! `kj help`.

    use super::test_helpers::*;
    use super::*;
    use crate::mcp::{Capability, ContextToolBinding};

    const REFUSAL: &str = "not part of this context's work";

    /// The loadout shape `coder` ships: tools and the worker authorities,
    /// no `house`, no `operator`.
    fn worker_binding() -> ContextToolBinding {
        let mut b = ContextToolBinding::new();
        b.grant(Capability::Facade("shell_write".into()));
        b.grant(Capability::Instance(crate::mcp::InstanceId::new("builtin.file")));
        b.grant(Capability::Drift);
        b.grant(Capability::Fork);
        b.grant(Capability::Exec);
        b.grant(Capability::Editor);
        b
    }

    fn caller_bound(d: &KjDispatcher, label: &str, binding: &ContextToolBinding) -> KjCaller {
        let ctx = register_context(d, Some(label), None, PrincipalId::new());
        d.kernel_db().lock().upsert_context_binding(ctx, binding).unwrap();
        caller_with_context(ctx)
    }

    fn house_binding() -> ContextToolBinding {
        let mut b = worker_binding();
        b.grant(Capability::House);
        b.grant(Capability::Operator);
        b
    }

    fn s(v: &str) -> String {
        v.to_string()
    }

    #[test]
    fn every_top_level_verb_is_classified_exactly_once() {
        let mut missing = Vec::new();
        let mut doubled = Vec::new();
        for sub in kj_command().get_subcommands() {
            let name = sub.get_name();
            let count = usize::from(house::HOUSE_VERBS.contains(&name))
                + usize::from(house::SENPAI_VERBS.contains(&name))
                + usize::from(house::WORKER_VERBS.contains(&name));
            if count == 0 {
                missing.push(name.to_string());
            } else if count > 1 {
                doubled.push(name.to_string());
            }
        }
        assert!(missing.is_empty(), "verbs in none of HOUSE_VERBS, SENPAI_VERBS, WORKER_VERBS: {missing:?}");
        assert!(doubled.is_empty(), "verbs in more than one list: {doubled:?}");
    }

    #[test]
    fn every_listed_verb_is_a_real_verb() {
        let cmd = kj_command();
        let real: Vec<&str> = cmd.get_subcommands().map(|s| s.get_name()).collect();
        for v in house::HOUSE_VERBS.iter().chain(house::SENPAI_VERBS).chain(house::WORKER_VERBS) {
            // `help` is answered before routing, so it has no clap subcommand.
            assert!(*v == "help" || real.contains(v), "{v} is listed but is not a kj verb");
        }
        for (alias, verb) in house::VERB_ALIASES {
            assert!(real.contains(verb), "alias {alias} names {verb}, which is not a kj verb");
        }
    }

    #[tokio::test]
    async fn worker_seat_is_refused_house_verbs() {
        let d = test_dispatcher().await;
        let caller = caller_bound(&d, "worker", &worker_binding());
        for line in ["ledger list", "rc list", "binding list", "ledger --help", "character list", "ledger help"] {
            let result = d.dispatch(&line.split_whitespace().map(String::from).collect::<Vec<_>>(), &caller).await;
            assert!(matches!(result, KjResult::Err(_)), "{line}: expected a refusal, got {result:?}");
            let msg = result.message().to_string();
            assert!(msg.contains(REFUSAL), "{line}: {msg}");
            assert!(msg.contains(line.split_whitespace().next().unwrap()), "{line}: should name the verb: {msg}");
            assert!(!msg.contains("binding allow") && !msg.contains("house"), "{line}: must not say how to get it: {msg}");
        }
    }

    /// The worker narrowing applies to the seat's model performer, not to a
    /// person: a live root character acting in a worker context keeps the
    /// house verbs, since the app, the tui, and the mcp bridge poll the
    /// ledger in whatever context they are joined to. A model character in
    /// the same context is refused.
    ///
    /// Falsified by a check that reads only the context's loadout: the
    /// person's `kj ledger list` is refused.
    #[tokio::test]
    async fn a_person_in_a_worker_seat_keeps_house_verbs() {
        let d = test_dispatcher().await;
        let worker = caller_bound(&d, "worker", &worker_binding());
        let character = |name: &str, root: bool| {
            let principal_id = PrincipalId::new();
            d.kernel_db()
                .lock()
                .insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some(if root { "person" } else { "coder" }.into()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id,
                    name: name.to_string(),
                    created_at: 0,
                    retired_at: None,
                    handoff_ctx: None,
                    root_ctx: None,
                    root,
                })
                .expect("insert character");
            principal_id
        };
        let person = character("person", true);
        let model = character("coder-model", false);
        let argv: Vec<String> = ["ledger", "list"].iter().map(|v| v.to_string()).collect();
        let as_person = d.dispatch(&argv, &worker.clone().with_actor(person, None)).await;
        assert!(!as_person.message().contains(REFUSAL), "a person was refused: {}", as_person.message());
        let as_model = d.dispatch(&argv, &worker.with_actor(model, None)).await;
        assert!(as_model.message().contains(REFUSAL), "the model performer was not refused: {}", as_model.message());
    }

    #[tokio::test]
    async fn worker_seat_keeps_worker_verbs() {
        let d = test_dispatcher().await;
        let caller = caller_bound(&d, "worker", &worker_binding());
        for line in ["wait", "block list", "drift queue", "context list", "stage status", "models", "search foo"] {
            let result = d.dispatch(&line.split_whitespace().map(String::from).collect::<Vec<_>>(), &caller).await;
            assert!(!result.message().contains(REFUSAL), "{line} was refused as a house verb: {}", result.message());
        }
    }

    #[tokio::test]
    async fn house_seat_runs_house_verbs() {
        let d = test_dispatcher().await;
        let caller = caller_bound(&d, "house", &house_binding());
        for line in ["ledger list", "rc list", "binding show"] {
            let result = d.dispatch(&line.split_whitespace().map(String::from).collect::<Vec<_>>(), &caller).await;
            assert!(!result.message().contains(REFUSAL), "{line} was refused: {}", result.message());
        }
    }

    #[tokio::test]
    async fn privileged_caller_bypasses_the_house_gate() {
        let d = test_dispatcher().await;
        let caller = test_caller();
        let result = d.dispatch(&[s("ledger"), s("list")], &caller).await;
        assert!(!result.message().contains(REFUSAL), "{}", result.message());
    }

    #[tokio::test]
    async fn a_caller_with_no_joined_context_may_run_house_verbs() {
        let d = test_dispatcher().await;
        let mut caller = caller_with_context(ContextId::new());
        caller.context_id = None;
        let result = d.dispatch(&[s("ledger"), s("list")], &caller).await;
        assert!(!result.message().contains(REFUSAL), "{}", result.message());
    }

    #[tokio::test]
    async fn unbound_context_is_refused_house_verbs() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("unbound"), None, PrincipalId::new());
        d.kernel_db().lock().delete_context_binding(ctx).unwrap();
        let result = d.dispatch(&[s("ledger"), s("list")], &caller_with_context(ctx)).await;
        assert!(result.message().contains(REFUSAL), "{}", result.message());
    }

    /// The first word of every unindented line inside the fences of the
    /// `## Commands` section, the way `house::without_house_verbs` reads it.
    fn verbs_listed(help: &str) -> Vec<String> {
        let mut in_commands = false;
        let mut in_fence = false;
        let mut out = Vec::new();
        for line in help.lines() {
            if line.starts_with("## ") {
                in_commands = line.trim_end() == "## Commands";
            } else if in_commands && line.starts_with("```") {
                in_fence = !in_fence;
            } else if in_commands && in_fence && !line.starts_with([' ', '\t']) && !line.is_empty() {
                out.push(line.split_whitespace().next().unwrap().to_string());
            }
        }
        out
    }

    /// `kj help` stays within 4 KiB, so a model reads the whole map cheaply,
    /// with room for several verbs' `--help` under the model-facing preview
    /// limit in the same shell call.
    const HELP_BUDGET_BYTES: usize = 4 * 1024;
    const _: () = assert!(HELP_BUDGET_BYTES <= crate::runtime::embedded_kaish::PreviewLimit::DEFAULT.bytes() / 2);

    #[tokio::test]
    async fn help_fits_the_model_preview_for_every_seat() {
        let d = test_dispatcher().await;
        for (label, binding) in [("house", house_binding()), ("worker", worker_binding())] {
            let caller = caller_bound(&d, label, &binding);
            let help = d.dispatch(&[s("help")], &caller).await;
            let len = help.message().len();
            assert!(
                len <= HELP_BUDGET_BYTES,
                "{label} `kj help` is {len} bytes, over the {HELP_BUDGET_BYTES}-byte budget; \
                 move detail down to `kj <command> --help`"
            );
        }
    }

    #[tokio::test]
    async fn help_names_every_verb_the_command_tree_has() {
        let d = test_dispatcher().await;
        let caller = caller_bound(&d, "house", &house_binding());
        let listed = verbs_listed(d.dispatch(&[s("help")], &caller).await.message());
        let missing: Vec<String> = kj_command()
            .get_subcommands()
            .map(|sub| sub.get_name().to_string())
            .filter(|name| !listed.contains(name))
            .collect();
        assert!(missing.is_empty(), "`kj help` lacks verbs {missing:?}; listed: {listed:?}");
    }

    #[tokio::test]
    async fn help_leaves_house_verbs_out_for_a_worker_seat() {
        let d = test_dispatcher().await;
        let caller = caller_bound(&d, "worker", &worker_binding());
        for argv in [vec!["help"], vec!["--help"], vec!["-h"], vec![]] {
            let argv: Vec<String> = argv.into_iter().map(String::from).collect();
            let result = d.dispatch(&argv, &caller).await;
            let listed = verbs_listed(result.message());
            assert!(!listed.is_empty(), "{argv:?}: no verbs parsed from help:\n{}", result.message());
            for hidden in house::HOUSE_VERBS.iter().chain(&["ledger", "rc", "binding"]) {
                assert!(!listed.iter().any(|v| v == hidden), "{argv:?}: help still lists {hidden}");
            }
            for kept in ["block", "drift", "fork", "wait", "context"] {
                assert!(listed.iter().any(|v| v == kept), "{argv:?}: help lost worker verb {kept}: {listed:?}");
            }
        }
    }

    #[tokio::test]
    async fn help_lists_house_verbs_for_a_house_seat() {
        let d = test_dispatcher().await;
        let caller = caller_bound(&d, "house", &house_binding());
        let listed = verbs_listed(d.dispatch(&[s("help")], &caller).await.message());
        for verb in house::HOUSE_VERBS.iter().chain(&["ledger", "rc", "binding"]) {
            assert!(listed.iter().any(|v| v == verb), "house help lacks {verb}: {listed:?}");
        }
    }

    #[tokio::test]
    async fn senpai_seat_runs_senpai_verbs_and_is_refused_house_verbs() {
        let d = test_dispatcher().await;
        let mut binding = worker_binding();
        binding.grant(Capability::Senpai);
        binding.grant(Capability::Drive);
        let caller = caller_bound(&d, "senpai", &binding);

        for line in ["ledger list", "character list"] {
            let result = d.dispatch(&line.split_whitespace().map(String::from).collect::<Vec<_>>(), &caller).await;
            assert!(!result.message().contains(REFUSAL), "{line} was refused: {}", result.message());
        }
        for line in ["rc list", "binding show", "config list", "transport list"] {
            let result = d.dispatch(&line.split_whitespace().map(String::from).collect::<Vec<_>>(), &caller).await;
            assert!(matches!(result, KjResult::Err(_)), "{line}: expected refusal, got {result:?}");
            assert!(result.message().contains(REFUSAL), "{line}: {}", result.message());
        }

        let listed = verbs_listed(d.dispatch(&[s("help")], &caller).await.message());
        for kept in ["ledger", "character", "drive", "interrupt", "context", "drift"] {
            assert!(listed.iter().any(|v| v == kept), "senpai help lacks {kept}: {listed:?}");
        }
        for hidden in ["rc", "binding", "config", "transport", "system", "backend"] {
            assert!(!listed.iter().any(|v| v == hidden), "senpai help still lists house verb {hidden}");
        }
    }
}
