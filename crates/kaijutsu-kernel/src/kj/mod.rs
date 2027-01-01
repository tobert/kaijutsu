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
pub mod artifact;
pub mod attach;
pub mod audio;
pub(crate) mod audio_capture;
pub mod backend;
pub(crate) mod catalog;
pub mod binding;
pub mod ledger;
pub mod block;
pub mod board;
mod wait_topic;
mod wait_schedule;
pub mod cache;
pub mod cas;
pub mod cc;
pub mod character;
pub mod reflect;
pub mod cp;
pub mod config;
mod actor;
pub mod context;
mod rotate;
mod context_control;
mod context_info;
mod context_status;
pub mod council;
pub mod gate_cmd;
pub mod watch;
pub mod db;
pub mod decide;
pub mod diff;
mod distill;
pub mod doc;
pub mod drift;
pub mod drive;
pub mod ping;
pub mod session;
pub mod whoami;
pub mod surface;
pub mod xr;
mod skill;
pub mod env_snapshot;
pub mod fork;
pub mod format;
pub mod gate;
pub mod handoff;
pub mod hook;
pub mod hook_gate;
pub(crate) mod matrix;
pub mod interrupt;
pub mod kaish;
pub mod mcp;
pub mod midi;
pub mod parse;
pub mod plan_clauses;
pub mod play;
pub mod policy;
pub mod preset;
mod project_create;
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
mod authority_tests;
#[cfg(test)]
pub(crate) mod edge_tests;
#[cfg(test)]
mod retire_tests;
#[cfg(test)]
mod hint_quoting_tests;
pub mod shell_gate;
pub mod system;
pub mod stage;
pub mod swap;
pub mod tool;
pub mod transport;
pub mod vfs;
pub mod wait;
pub(crate) mod yield_intent;
pub mod workspace;
pub mod person;
#[cfg(test)]
mod matrix_tests;
#[cfg(test)]
mod person_tests;

use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use kaijutsu_types::{ContentType, ContextId, KernelId, PrincipalId};

use crate::block_store::SharedBlockStore;
use crate::drift::SharedDriftRouter;
use crate::kernel::Kernel;
use crate::kernel_db::KernelDb;

/// Per-invocation caller identity (constructed per call; `.` resolves to
/// `inv.context_id`).
#[derive(Debug, Clone)]
pub struct KjCaller {
    pub inv: crate::invocation::Invocation,
    /// Caller passed `--confirm` (destructive op confirmed).
    pub confirmed: bool,
    /// Stamped at `KjBuiltin` construction by the rc runner; never read from shell env.
    /// Gates binding writes so only privileged / `binding_admin` callers widen a loadout.
    pub privileged: bool,
    /// Lifetime owner for inline work; nested rc lifecycles inherit a child token.
    pub cancel: CancellationToken,
}

impl KjCaller {
    /// An unconfirmed, unprivileged caller with a fresh cancellation token.
    pub fn new(inv: crate::invocation::Invocation) -> Self {
        Self { inv, confirmed: false, privileged: false, cancel: CancellationToken::new() }
    }
    pub fn with_actor(mut self, actor_id: PrincipalId, reviewer_id: Option<PrincipalId>) -> Self {
        self.inv = self.inv.with_actor(actor_id, reviewer_id);
        self
    }
    /// No model turn, delegation or rc lifecycle acts for this requester.
    /// The caller still needs the right session key and a live character.
    pub(crate) fn is_direct_request(&self) -> bool {
        let inv = &self.inv;
        !self.privileged && inv.principal_id == inv.actor_id && inv.turn.is_none() && inv.tool_call.is_none()
            && inv.rc_depth == 0 && inv.shell_origin.is_none() && inv.continuation.is_none()
    }

    pub(crate) fn require_context(&self) -> Result<ContextId, KjResult> {
        self.inv.context_id.ok_or_else(|| {
            KjResult::Err(
                "no active context joined. Use `kj context switch '<label>'` to join one."
                    .to_string(),
            )
        })
    }
}

/// An enrolled agent key's own-seat bootstrap authority, held as of one call
/// (`KjDispatcher::enrolled_bootstrap`). It is a fact about the caller, never a
/// loadout: it lends no capability and widens no check but the ones that name it.
#[derive(Debug, Clone)]
pub(crate) struct EnrolledBootstrap {
    /// The agent's own character, which must perform what it makes.
    pub(crate) agent: PrincipalId,
    pub(crate) agent_name: String,
    /// The person whose root console the call is made from.
    pub(crate) owner: PrincipalId,
    pub(crate) console: ContextId,
}

/// Result from any kj subcommand.
#[derive(Debug, Clone)]
pub enum KjResult {
    Ok {
        message: String,
        content_type: ContentType,
        /// When true, a human's command and output stay out of model history.
        ephemeral: bool,
        /// Structured data routed into `ExecResult.data` (JSON array of handles for
        /// list commands so `for x in $(kj ...)` iterates; JSON object for inspect).
        data: Option<serde_json::Value>,
    },
    Err(String),
    /// Context switch; caller (`KjBuiltin`) updates `SharedContextId`.
    Switch(ContextId, String),
    /// Destructive op needs `--confirm`; `KjBuiltin` maps to exit code 2.
    Latch {
        command: String,
        target: String,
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
    /// (e.g. `kj cas list`) where the human text is for the kj prompt only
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

/// Core dispatcher for kj commands, constructed once per server.
pub struct KjDispatcher {
    audio_keeps: Arc<audio_capture::KeepJobs>,
    drift: SharedDriftRouter,
    blocks: SharedBlockStore,
    kernel_db: Arc<parking_lot::Mutex<KernelDb>>,
    kernel_id: KernelId,
    kernel: Arc<Kernel>,
    roster: Arc<crate::roster::RosterStore>,
    /// Self-Weak so internal paths (rc lifecycle, hook kaish) can construct `KjBuiltin`.
    weak_self: parking_lot::RwLock<Option<std::sync::Weak<KjDispatcher>>>,
    semantic_index: parking_lot::RwLock<Option<Arc<kaijutsu_index::SemanticIndex>>>,
    board_rate_limiter: Arc<board::BoardRateLimiter>,
    /// Orders board writes against board state changes: a content write
    /// authorizes and lands under the read side, so a change that holds the
    /// write side cannot land between the two. Always taken before the
    /// document guard and the `KernelDb` guard; never held across an await.
    board_fence: parking_lot::RwLock<()>,
    notes_write: tokio::sync::Mutex<()>,
    /// Serializes `kj session attach`: the create it may run spans an rc
    /// lifecycle, which no database lock can.
    session_attach: tokio::sync::Mutex<()>,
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

    /// Like [`Self::new`], sharing an existing [`crate::roster::RosterStore`]
    /// (needed when `/run/roster` is mounted before `KjDispatcher` exists so both
    /// observe the same generation counter and boot stamp).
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
            session_attach: tokio::sync::Mutex::new(()),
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

    pub(crate) fn session_attach_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.session_attach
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
        self.kernel().broker().set_kj_dispatcher_if_unlocked(self);
        // A turn that ends without settling its deferred rotation reports it
        // here; this is the kernel-owned task that abandons it.
        if tokio::runtime::Handle::try_current().is_err() {
            tracing::warn!("no tokio runtime at set_self_arc: an unsettled rotation waits for the next rotation or restart");
        } else if let Some(mut unsettled) = self.kernel().turns().take_unsettled_rotations() {
            let dispatcher = Arc::downgrade(self);
            tokio::spawn(async move {
                while let Some(rotation) = unsettled.recv().await {
                    let Some(dispatcher) = dispatcher.upgrade() else { break };
                    dispatcher.abandon_unsettled_rotation(&rotation);
                }
            });
        }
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

    /// Object-level preflight run before returning a `Destroy` latch. Ring 1
    /// caller scope and Ring 2 capability checks already passed in
    /// [`Self::dispatch_allowed`].
    fn destroy_preflight(&self, cmd: &str, argv: &[String], caller: &KjCaller) -> Option<KjResult> {
        match cmd {
            "doc" => self.doc_destroy_refusal(&argv[1..], caller),
            "character" => self.character_destroy_refusal(&argv[1..], caller),
            "context" | "ctx" => self.context_destroy_refusal(&argv[1..], caller),
            "actor" => self.actor_destroy_refusal(&argv[1..], caller),
            _ => None,
        }
    }

    /// True when `session attach --subagent ...` targets the caller's own live
    /// client-placed session context (without crossing to another character).
    fn is_subagent_own_session(&self, matches: &clap::ArgMatches, caller: &KjCaller) -> bool {
        let subagent = matches.try_get_one::<String>("subagent").ok().flatten().map(String::as_str);
        let agent = matches.try_get_one::<String>("agent").ok().flatten().map(String::as_str);
        let session = matches.try_get_one::<String>("session").ok().flatten().map(String::as_str);
        let (Some(subagent), Some(agent), Some(session)) = (subagent, agent, session) else {
            return false;
        };
        if subagent.is_empty() || agent.is_empty() || session.is_empty() {
            return false;
        }
        let requested_char = matches
            .try_get_one::<String>("character")
            .ok()
            .flatten()
            .map(String::as_str);
        let bound_ctx = {
            let db = self.kernel_db().lock();
            let Some(row) = db.get_agent_session(agent, session, "").ok().flatten() else {
                return false;
            };
            if caller.inv.context_id != Some(row.context_id) {
                return false;
            }
            let Some(ctx_row) = db.get_context(row.context_id).ok().flatten() else {
                return false;
            };
            let is_live = !ctx_row.is_archived()
                && ctx_row.context_state == kaijutsu_types::ContextState::Live
                && ctx_row.concluded_at.is_none();
            if !is_live {
                return false;
            }
            if !matches!(
                db.context_placement(row.context_id),
                Ok(crate::kernel_db::ContextPlacement::Client)
            ) {
                return false;
            }
            if let Some(ch) = requested_char {
                let matches_performer = ctx_row
                    .performer
                    .and_then(|p| db.get_character(p).ok().flatten())
                    .is_some_and(|sheet| sheet.retired_at.is_none() && sheet.name == ch);
                if !matches_performer {
                    return false;
                }
            }
            row.context_id
        };
        matches!(self.holds_context_authority(caller, bound_ctx), Ok(true))
    }

    /// Enforce Ring 1 caller scope (`spec.caller_scope`) before Ring 2 loadout
    /// evaluation. Returns `Ok(true)` when an enrolled-bootstrap or
    /// sidecar-driver exemption matched so Ring 2 skips ordinary loadout caps.
    fn check_caller_scope(
        &self,
        spec: &matrix::VerbSpec,
        matches: &clap::ArgMatches,
        argv: &[String],
        caller: &KjCaller,
    ) -> Result<bool, KjResult> {
        use clap::parser::ValueSource;
        let top = matrix::canonical_top_verb(argv.first().map(String::as_str).unwrap_or(""));
        // Returns `Ok(true)` when caller holds context authority (or bypasses),
        // `Ok(false)` when caller lacks authority on `caller.inv.context_id`,
        // and `Err(db_err)` on any KernelDb fault.
        let check_own_state = || -> Result<bool, String> {
            let Some(ctx) = caller.inv.context_id else {
                return Ok(true);
            };
            if caller.privileged {
                return Ok(true);
            }
            let is_live_root = !self.kernel().session_holds_other_key(caller.inv.session_id)
                && self
                    .kernel_db()
                    .lock()
                    .get_character(caller.inv.actor_id)
                    .map_err(|e| e.to_string())?
                    .is_some_and(|c| c.is_live_root());
            if is_live_root {
                return Ok(true);
            }
            self.holds_context_authority(caller, ctx)
        };
        let check_own = || -> Result<(), KjResult> {
            match check_own_state() {
                Ok(true) => Ok(()),
                Ok(false) => {
                    let ctx = caller.inv.context_id.expect("Ok(false) only when context_id is Some");
                    if !matrix::verb_visible_in_help(top, &crate::mcp::ContextToolBinding::default()) {
                        Err(KjResult::Err(format!(
                            "kj {top}: not part of this context's work. `kj help` lists the commands this context uses."
                        )))
                    } else {
                        Err(KjResult::Err(format!(
                            "kj {top}: denied — context {} is not one this caller performs or owns, so its loadout grants this caller nothing",
                            ctx.short()
                        )))
                    }
                }
                Err(e) => Err(KjResult::Err(format!(
                    "kj {top}: authorization unavailable: {e}. The context could not be read, so the verb is refused."
                ))),
            }
        };
        match spec.caller_scope {
            matrix::CallerScope::ContextFree => Ok(false),
            matrix::CallerScope::OwnContext => check_own().map(|()| false),
            matrix::CallerScope::FlagOwnContext { flag } => {
                let given = matches.try_contains_id(flag).unwrap_or(false)
                    && matches.value_source(flag) == Some(ValueSource::CommandLine);
                if given {
                    check_own().map(|()| false)
                } else {
                    Ok(false)
                }
            }
            matrix::CallerScope::GovernedTarget { target_arg, act } => {
                if caller.privileged {
                    return Ok(false);
                }
                let target_str = target_arg.and_then(|arg| {
                    matches
                        .try_get_one::<String>(arg)
                        .ok()
                        .flatten()
                        .map(String::as_str)
                });
                match act {
                    matrix::GovernedAct::Configure => {
                        let resolved = {
                            let db = self.kernel_db().lock();
                            refs::resolve_context_arg(target_str, caller, &db)
                        };
                        let Ok(target_id) = resolved else {
                            // Let the handler report target resolution / not-found errors.
                            return Ok(false);
                        };
                        let holds_own = self.holds_context_authority(caller, target_id).map_err(|e| {
                            KjResult::Err(format!(
                                "kj {}: authorization unavailable: {e}.",
                                spec.leaf
                            ))
                        })?;
                        if holds_own {
                            return Ok(false);
                        }
                        let governed = {
                            let db = self.kernel_db().lock();
                            match db.context_authority(
                                target_id,
                                caller.inv.actor_id,
                                crate::kernel_db::GovernedAct::Move,
                            ) {
                                Ok(Ok(crate::kernel_db::Authority::LineageRoot)) => {
                                    !self.kernel().session_holds_other_key(caller.inv.session_id)
                                }
                                Ok(Ok(_)) => true,
                                Ok(Err(_)) => false,
                                Err(e) => {
                                    return Err(KjResult::Err(format!(
                                        "kj {}: authorization unavailable: {e}.",
                                        spec.leaf
                                    )));
                                }
                            }
                        };
                        if governed {
                            Ok(false)
                        } else {
                            Err(KjResult::Err(format!(
                                "kj {}: denied — context {} is outside this caller's governed lineage",
                                spec.leaf,
                                target_id.short()
                            )))
                        }
                    }
                    matrix::GovernedAct::Drive => {
                        let resolved = {
                            let db = self.kernel_db().lock();
                            refs::resolve_context_arg_from(target_str, caller.inv.context_id, &db)
                        };
                        let Ok(target_id) = resolved else {
                            return Ok(false);
                        };
                        if self.holds_context_authority(caller, target_id).map_err(|e| {
                            KjResult::Err(format!(
                                "kj {}: authorization unavailable: {e}.",
                                spec.leaf
                            ))
                        })? {
                            return Ok(false);
                        }
                        let (is_own_supervisor, is_direct_actor) = {
                            let db = self.kernel_db().lock();
                            let own_sup = match caller.inv.context_id {
                                Some(own) => db.supervisor_of(own).map_err(|e| {
                                    KjResult::Err(format!(
                                        "kj {}: authorization unavailable: {e}.",
                                        spec.leaf
                                    ))
                                })?,
                                None => None,
                            };
                            let target_sup = db.supervisor_of(target_id).map_err(|e| {
                                KjResult::Err(format!(
                                    "kj {}: authorization unavailable: {e}.",
                                    spec.leaf
                                ))
                            })?;
                            (
                                own_sup == Some(target_id),
                                caller.inv.context_id.is_some()
                                    && target_sup == caller.inv.context_id,
                            )
                        };
                        if is_own_supervisor
                            || is_direct_actor
                            || self.require_cap(caller, crate::mcp::Capability::Operator, top).is_ok()
                        {
                            Ok(false)
                        } else {
                            // Preserve missing-capability denial when caller lacks Drive/Supervise altogether
                            // on its own seat; otherwise refuse cross-lineage target at Ring 1.
                            if let Ok(Some(binding)) = self.verb_restrictions(caller)
                                && !matrix::eval_cap(&spec.capability, &binding, matrix::CapEvalContext::default())
                            {
                                return Ok(false);
                            }
                            Err(KjResult::Err(format!(
                                "kj {top}: this seat may {top} itself and its supervisor, and its direct actors with the `supervise` \
                                 capability; context {} is none of these (the `operator` capability reaches any context)",
                                target_id.short()
                            )))
                        }
                    }
                }
            }
            matrix::CallerScope::SidecarDriver => {
                if self.is_sidecar_driver_call(argv, caller) {
                    Ok(true)
                } else {
                    Err(KjResult::Err(format!(
                        "kj {top}: not part of this context's work. `kj help` lists the commands this context uses."
                    )))
                }
            }
            matrix::CallerScope::EnrolledOrOwn(_) => {
                match self.is_enrolled_seat_bootstrap_checked(argv, caller) {
                    Ok(true) => Ok(true),
                    Ok(false) => match check_own_state() {
                        Ok(true) => Ok(false),
                        Ok(false) => Err(KjResult::Err(format!(
                            "kj {top}: denied — not part of this context's work. `kj help` lists the commands this context uses."
                        ))),
                        Err(e) => Err(KjResult::Err(format!(
                            "kj {top}: authorization unavailable: {e}. The context could not be read, so the verb is refused."
                        ))),
                    },
                    Err(e) => Err(KjResult::Err(format!(
                        "kj {top}: authorization unavailable: {e}."
                    ))),
                }
            }
            matrix::CallerScope::PersonDirect => {
                // `PersonDirect` requires a direct, unprivileged, non-delegated,
                // non-turn, non-rc request (`caller.is_direct_request()`) from a
                // live person (not on a non-user key).
                let direct = if !caller.is_direct_request() {
                    Ok(false)
                } else {
                    self.person_at_hand(caller)
                };
                match direct {
                    Ok(true) => Ok(false),
                    Ok(false) => Err(KjResult::Err(format!(
                        "kj {}: requires a live person directly; nothing was run",
                        spec.leaf
                    ))),
                    Err(e) => Err(KjResult::Err(format!(
                        "kj {}: authorization unavailable: {e}.",
                        spec.leaf
                    ))),
                }
            }
        }
    }

    /// Run Ring 1 (`CallerScope`) and Ring 2 (`CapExpr`) matrix checks for an
    /// invocation handled outside `KjDispatcher::dispatch_allowed` (specifically
    /// `kj synth` in `KjBuiltin`, which needs the shell's semantic index and
    /// block source).
    pub(crate) async fn check_matrix_gate(&self, argv: &[String], caller: &KjCaller) -> Result<(), KjResult> {
        let argv_owned = parse::normalize_trailing_help(argv);
        let argv = argv_owned.as_slice();
        if argv.is_empty() || effect::is_help_request(argv) {
            return Ok(());
        }
        let cmd = argv[0].as_str();
        let top = matrix::canonical_top_verb(cmd);
        let Some((spec, leaf_matches)) = matrix::resolve_parsed_spec(argv) else {
            return Ok(());
        };
        let scope_exempt = self.check_caller_scope(spec, &leaf_matches, argv, caller)?;
        if !scope_exempt {
            let binding = self.verb_restrictions(caller).map_err(|e| {
                KjResult::Err(format!(
                    "kj {cmd}: authorization unavailable: {e}. The loadout could not be read, so the verb is refused."
                ))
            })?;
            if let Some(binding) = binding {
                let cap_ctx = matrix::CapEvalContext::default();
                if !matrix::eval_cap(&spec.capability, &binding, cap_ctx) {
                    if !matrix::verb_visible_in_help(top, &binding) {
                        return Err(KjResult::Err(format!(
                            "kj {cmd}: not part of this context's work. `kj help` lists the commands this context uses."
                        )));
                    }
                    let need = matrix::missing_cap_label(&spec.capability, &binding, cap_ctx);
                    return Err(KjResult::Err(format!(
                        "kj {}: denied — missing required capability: context lacks the '{need}' capability",
                        spec.leaf
                    )));
                }
            }
        }
        Ok(())
    }

    /// Dispatch a parsed argv to the appropriate subcommand.
    ///
    /// Expected argv: `["context", "list", "--tree"]` (no leading "kj").
    #[tracing::instrument(
        skip(self, argv, caller),
        fields(
            cmd = argv.first().map(|s| s.as_str()).unwrap_or(""),
            ctx = caller.inv.context_id.map(|c| c.short()).as_deref().unwrap_or("-"),
            rc_depth = caller.inv.rc_depth,
        ),
    )]
    pub async fn dispatch(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        self.dispatch_allowed(argv, caller, false).await
    }

    /// [`Self::dispatch`], where `person_allowed` says a person allowed a
    /// command whose text held this exact call, so it is not asked again
    /// about anything that text showed.
    pub(crate) async fn dispatch_allowed(&self, argv: &[String], caller: &KjCaller, person_allowed: bool) -> KjResult {
        self.dispatch_allowed_with_price_stdin(argv, caller, person_allowed, Ok(None)).await
    }

    /// Kaish may supply CSV for a price preview without adding it to argv.
    pub(crate) async fn dispatch_allowed_with_price_stdin(
        &self, argv: &[String], caller: &KjCaller, person_allowed: bool,
        preview_stdin: Result<Option<Vec<u8>>, String>,
    ) -> KjResult {
        if argv.is_empty() {
            return KjResult::Err(self.help_for(caller));
        }

        // Step 1: Parse and help. Normalize aliases and trailing `help`.
        let argv_owned = parse::normalize_trailing_help(argv);
        let argv = argv_owned.as_slice();
        let cmd = argv[0].as_str();
        let top = matrix::canonical_top_verb(cmd);

        if cmd == "help" || cmd == "--help" || cmd == "-h" {
            return KjResult::ok_ephemeral(self.help_for(caller), ContentType::Markdown);
        }

        // Check expanded argv in the context this invocation actually runs in.
        use crate::invocation::ConsoleVerbScope;
        let scope = caller.inv.console_verb_scope;
        if !matches!(scope, ConsoleVerbScope::Unrestricted)
            && let Some(leaf) = person::requires_console_subsystem(argv)
        {
            match scope {
                ConsoleVerbScope::Ui if !caller.privileged => return KjResult::Err(format!(
                    "kj {leaf} requires the kaijutsu-console subsystem and cannot run on kaijutsu-ui"
                )),
                ConsoleVerbScope::OwnRootDraft(_) if !caller.inv.has_live_console_draft_standing(self.kernel()) => {
                    return KjResult::Err(format!(
                        "kj {leaf} from a console draft requires the original live root console and a live user key"
                    ));
                }
                _ => {}
            }
        }

        if effect::is_help_request(argv)
            && !self.is_enrolled_seat_bootstrap(argv, caller)
            && !self.is_sidecar_driver_call(argv, caller)
        {
            match self.verb_restrictions(caller) {
                Ok(Some(binding)) if !matrix::verb_visible_in_help(top, &binding) => {
                    return KjResult::Err(format!(
                        "kj {cmd}: not part of this context's work. `kj help` lists the commands this context uses."
                    ));
                }
                Err(e) => {
                    return KjResult::Err(format!(
                        "kj {cmd}: authorization unavailable: {e}. The loadout could not be read, so the verb is refused."
                    ));
                }
                _ => {}
            }
        } else if let Some((spec, leaf_matches)) = matrix::resolve_parsed_spec(argv) {
            // Step 2: Ring 1 caller scope.
            let scope_exempt = match self.check_caller_scope(spec, &leaf_matches, argv, caller) {
                Ok(exempt) => exempt,
                Err(denied) => return denied,
            };
            // Step 3: Ring 2 capability expression over effective binding.
            if !scope_exempt {
                let binding = match self.verb_restrictions(caller) {
                    Ok(b) => b,
                    Err(e) => {
                        return KjResult::Err(format!(
                            "kj {cmd}: authorization unavailable: {e}. The loadout could not be read, so the verb is refused."
                        ));
                    }
                };
                if let Some(binding) = binding {
                    let mut cap_ctx = matrix::CapEvalContext::default();
                    if spec.leaf == "backend model set"
                        && !matrix::eval_cap(&spec.capability, &binding, cap_ctx)
                        && binding.allows(&crate::mcp::Capability::Catalog)
                    {
                        match self.check_catalog_inert_model_set(&leaf_matches).await {
                            Ok(ok) => cap_ctx.catalog_inert_edit = ok,
                            Err(refusal) => return refusal,
                        }
                    }
                    if spec.leaf == "session attach" {
                        cap_ctx.subagent_own_session = self.is_subagent_own_session(&leaf_matches, caller);
                    }
                    if !matrix::eval_cap(&spec.capability, &binding, cap_ctx) {
                        if binding.allows(&crate::mcp::Capability::Catalog)
                            && matches!(top, "price" | "backend" | "character" | "rc" | "config" | "gate")
                        {
                            let detail = if spec.leaf == "backend model set" {
                                " (requires an existing non-guardian model and inert flags only)"
                            } else {
                                ""
                            };
                            return KjResult::Err(format!(
                                "kj {}: this operation is outside the catalog grant{detail}; nothing was run",
                                spec.leaf
                            ));
                        }
                        if !matrix::verb_visible_in_help(top, &binding)
                            && !(binding.allows(&crate::mcp::Capability::House)
                                && matches!(top, "drive" | "interrupt"))
                        {
                            return KjResult::Err(format!(
                                "kj {cmd}: not part of this context's work. `kj help` lists the commands this context uses."
                            ));
                        }
                        let need = matrix::missing_cap_label(&spec.capability, &binding, cap_ctx);
                        return KjResult::Err(format!(
                            "kj {}: denied — missing required capability: context lacks the '{need}' capability",
                            spec.leaf
                        ));
                    }
                }
            }
        } else if !self.is_enrolled_seat_bootstrap(argv, caller)
            && !self.is_sidecar_driver_call(argv, caller)
        {
            // Unparsed argv (e.g. missing required args on a restricted verb)
            // still respects top-level help visibility so restricted verbs fail
            // with the standard refusal rather than leaking usage hints.
            match self.verb_restrictions(caller) {
                Ok(Some(binding)) if !matrix::verb_visible_in_help(top, &binding) => {
                    return KjResult::Err(format!(
                        "kj {cmd}: not part of this context's work. `kj help` lists the commands this context uses."
                    ));
                }
                Err(e) => {
                    return KjResult::Err(format!(
                        "kj {cmd}: authorization unavailable: {e}. The loadout could not be read, so the verb is refused."
                    ));
                }
                _ => {}
            }
        }

        // Step 4: Destroy latch (after Ring 1 and Ring 2 already passed).
        if let Ok(effect::Effect::Destroy) = effect::classify(argv)
            && !caller.confirmed
        {
            if let Some(refused) = self.destroy_preflight(cmd, argv, caller) {
                return refused;
            }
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

        // Step 5: Ring 0 person rule (kj/person.rs).
        let pinned;
        let mut catalog_bypass = false;
        let argv = match Box::pin(self.hold_for_person(argv, caller, None, person_allowed)).await {
            person::Hold::Run => argv,
            person::Hold::RunCatalogInert => {
                catalog_bypass = true;
                argv
            }
            person::Hold::RunAs(words) => {
                pinned = words;
                pinned.as_slice()
            }
            person::Hold::Held(held) => return held,
        };

        // Verbs that operate globally or take an explicit target without an active context.
        // Large handler futures are `Box::pin`'d to keep `dispatch`'s stack frame under 8 KB
        // when re-entered from rc scripts (`dispatch_future_stays_small` pins this).
        if cmd == "context" || cmd == "ctx" {
            return boxed(|| self.dispatch_context(&argv[1..], caller)).await;
        }
        if cmd == "workspace" || cmd == "ws" {
            return boxed(|| self.dispatch_workspace(&argv[1..], caller)).await;
        }
        if cmd == "preset" {
            return self.dispatch_preset(&argv[1..], caller);
        }
        if cmd == "backend" {
            return boxed(|| self.dispatch_backend(&argv[1..], caller, catalog_bypass)).await;
        }
        if cmd == "catalog" {
            return boxed(|| self.dispatch_catalog(&argv[1..])).await;
        }
        if cmd == "decide" {
            return boxed(|| self.dispatch_decide(&argv[1..], caller)).await;
        }
        if cmd == "price" {
            return boxed(|| self.dispatch_price(&argv[1..], caller, preview_stdin)).await;
        }
        if cmd == "alias" {
            return boxed(|| self.dispatch_alias(&argv[1..], caller)).await;
        }
        if cmd == "embedding" {
            return boxed(|| self.dispatch_embedding(&argv[1..], caller)).await;
        }
        if cmd == "character" {
            return boxed(|| self.dispatch_character(&argv[1..], caller)).await;
        }
        if cmd == "handoff" {
            return boxed(|| self.dispatch_handoff(&argv[1..], caller)).await;
        }
        if cmd == "actor" {
            return boxed(|| self.dispatch_actor(&argv[1..], caller)).await;
        }
        if cmd == "board" {
            return boxed(|| self.dispatch_board(&argv[1..], caller)).await;
        }
        if cmd == "artifact" {
            return boxed(|| self.dispatch_artifact(&argv[1..], caller)).await;
        }
        if cmd == "cas" {
            return boxed(|| self.dispatch_cas(&argv[1..], caller)).await;
        }
        if cmd == "db" {
            return boxed(|| self.dispatch_db(&argv[1..], caller)).await;
        }
        if cmd == "audio" {
            return boxed(|| self.dispatch_audio(&argv[1..], caller)).await;
        }
        if cmd == "midi" {
            return boxed(|| self.dispatch_midi(&argv[1..], caller)).await;
        }
        if cmd == "roster" {
            return boxed(|| self.dispatch_roster(&argv[1..], caller)).await;
        }
        if cmd == "cc" {
            return boxed(|| self.dispatch_cc(&argv[1..], caller)).await;
        }
        if cmd == "ledger" {
            return boxed(|| self.dispatch_ledger(&argv[1..], caller)).await;
        }
        if cmd == "cp" {
            return boxed(|| self.dispatch_cp(&argv[1..], caller)).await;
        }
        if cmd == "vfs" {
            return boxed(|| self.dispatch_vfs(&argv[1..], caller)).await;
        }
        if cmd == "play" {
            return boxed(|| self.dispatch_play(&argv[1..], caller)).await;
        }
        if cmd == "rc" {
            return boxed(|| self.dispatch_rc(&argv[1..], caller)).await;
        }
        if cmd == "vi" {
            return boxed(|| self.dispatch_vi(&argv[1..], caller)).await;
        }
        if cmd == "swap" {
            return boxed(|| self.dispatch_swap(&argv[1..], caller)).await;
        }
        if cmd == "config" {
            return boxed(|| self.dispatch_config(&argv[1..], caller)).await;
        }
        if cmd == "diff" {
            return boxed(|| self.dispatch_diff(&argv[1..], caller)).await;
        }
        if cmd == "block" {
            return boxed(|| self.dispatch_block(&argv[1..], caller)).await;
        }
        if cmd == "shadow" {
            return boxed(|| self.dispatch_shadow(&argv[1..], caller)).await;
        }
        if cmd == "binding" {
            return boxed(|| self.dispatch_binding(&argv[1..], caller)).await;
        }
        if cmd == "tool" {
            return boxed(|| self.dispatch_tool(&argv[1..], caller)).await;
        }
        if cmd == "policy" {
            return boxed(|| self.dispatch_policy(&argv[1..], caller)).await;
        }
        if cmd == "mcp" {
            return boxed(|| self.dispatch_mcp(&argv[1..], caller)).await;
        }
        // Administers hook tables directly (bypasses `Broker::call_tool`) so a
        // self-inflicted `PreCall Deny("*")` lockout remains recoverable.
        if cmd == "hook" {
            return boxed(|| self.dispatch_hook(&argv[1..], caller)).await;
        }
        if cmd == "search" {
            return self.dispatch_search(&argv[1..], caller);
        }
        if cmd == "skill" {
            return boxed(|| self.dispatch_skill(&argv[1..], caller)).await;
        }
        if cmd == "doc" {
            return self.dispatch_doc(&argv[1..], caller);
        }
        if cmd == "attach" {
            return boxed(|| self.dispatch_attach(&argv[1..], caller)).await;
        }
        if cmd == "transport" {
            return boxed(|| self.dispatch_transport(&argv[1..], caller)).await;
        }
        if cmd == "models" {
            return boxed(|| self.dispatch_models(&argv[1..])).await;
        }
        if cmd == "kaish" {
            return self.dispatch_kaish(&argv[1..]);
        }
        // `kj whoami` answers with no context too: it says so.
        if cmd == "whoami" {
            return self.dispatch_whoami(&argv[1..], caller);
        }
        if cmd == "gate" {
            return boxed(|| self.dispatch_gate(&argv[1..], caller)).await;
        }

        // Everything else requires an active context
        if caller.inv.context_id.is_none() {
            return KjResult::Err("no active context joined. Use `kj context switch '<label>'` to join one.".to_string());
        }

        match cmd {
            "fork" => boxed(|| self.dispatch_fork(&argv[1..], caller)).await,
            "drive" => boxed(|| self.dispatch_drive(&argv[1..], caller)).await,
            "ping" => boxed(|| self.dispatch_ping(&argv[1..], caller)).await,
            "session" => boxed(|| self.dispatch_session(&argv[1..], caller)).await,
            "system" => boxed(|| self.dispatch_system(&argv[1..], caller)).await,
            "wait" => boxed(|| self.dispatch_wait(&argv[1..], caller)).await,
            "interrupt" => boxed(|| self.dispatch_interrupt(&argv[1..], caller)).await,
            "xr" => boxed(|| self.dispatch_xr(&argv[1..], caller)).await,
            "surface" => boxed(|| self.dispatch_surface(&argv[1..], caller)).await,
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

    fn help_for(&self, caller: &KjCaller) -> String {
        let full = include_str!("../../docs/help/kj.md");
        match self.verb_restrictions(caller) {
            Ok(None) => full.to_string(),
            Ok(Some(binding)) => matrix::filter_help(full, &binding),
            Err(_) => matrix::filter_help(full, &crate::mcp::ContextToolBinding::default()),
        }
    }

    /// Only privileged callers, bare shells and live root actors bypass the
    /// top-level filter. A missing binding, or a context the caller neither
    /// performs nor owns with a user key, grants no restricted verbs.
    fn verb_restrictions(&self, caller: &KjCaller) -> Result<Option<crate::mcp::ContextToolBinding>, String> {
        let Some(ctx) = caller.inv.context_id else {
            return Ok(None);
        };
        if caller.privileged {
            return Ok(None);
        }
        if !self.kernel().session_holds_other_key(caller.inv.session_id) {
            let db = self.kernel_db().lock();
            if db.get_character(caller.inv.actor_id).map_err(|e| e.to_string())?.is_some_and(|c| c.is_live_root()) {
                return Ok(None);
            }
        }
        // Naming a context does not lend its loadout (as in `require_cap`):
        // a caller that neither performs it nor owns it on a user key gets
        // the restrictions of a context with no binding.
        if !self.holds_context_authority(caller, ctx)? {
            return Ok(Some(crate::mcp::ContextToolBinding::default()));
        }
        self.kernel_db()
            .lock()
            .get_context_binding(ctx)
            .map(|binding| Some(binding.unwrap_or_default()))
            .map_err(|e| e.to_string())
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

    /// Refuse a host path a verb writes without the VFS (`--out`): the
    /// kernel's own state for everyone, a `/config` tree outside the caller's
    /// reach (`vfs::config_writes::refuse_host_write`).
    pub(crate) async fn refuse_host_write(&self, caller: &KjCaller, out: &str) -> Result<(), String> {
        let writes = self.config_writes(caller);
        crate::vfs::config_writes::refuse_host_write(self.kernel().vfs(), &writes, std::path::Path::new(out))
            .await
            .map_err(|e| e.to_string())
    }

    /// Refuse a host path a verb reads without the VFS (`kj cas put`): the
    /// kernel's own state and host-only grant files, for everyone.
    pub(crate) async fn refuse_host_read(&self, source: &str) -> Result<(), String> {
        crate::vfs::config_writes::refuse_host_read(self.kernel().vfs(), std::path::Path::new(source))
            .await
            .map_err(|e| e.to_string())
    }

    /// The caller's `/config` reach (`vfs::config_writes`): the rc lifecycle
    /// writes every tree; anyone else only within the actor's reach.
    pub(crate) fn config_writes(&self, caller: &KjCaller) -> crate::vfs::ConfigWrites {
        if caller.privileged {
            crate::vfs::ConfigWrites::Open
        } else {
            self.kernel_db().lock().config_writes_for(caller.inv.actor_id)
        }
    }

    /// Gate an escalation-relevant `kj` verb on the caller's `KernelDb` loadout
    /// (deny-by-default; privileged rc callers bypass).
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
        let Some(ctx) = caller.inv.context_id else {
            return Err(KjResult::Err(format!(
                "kj {verb}: denied — no active context to authorize against; \
                 this verb requires the '{label}' capability"
            )));
        };
        // The loadout of a context the caller only names is not the caller's
        // authority: only its performer, or the person who owns it with a
        // verified user key, may spend it.
        let holds = self.holds_context_authority(caller, ctx).map_err(|e| KjResult::Err(format!(
            "kj {verb}: authorization unavailable: {e}. The context could not be read, so the verb is refused."
        )))?;
        if !holds {
            return Err(KjResult::Err(format!(
                "kj {verb}: denied — context {} is not one this caller performs or owns, so its loadout \
                 grants this caller nothing; this verb requires the '{label}' capability",
                ctx.short()
            )));
        }
        // Keep DB read error, missing/empty loadout, and missing grant distinct.
        let loaded = self.kernel_db().lock().get_context_binding(ctx);
        match loaded {
            Err(e) => Err(KjResult::Err(format!(
                "kj {verb}: denied — authorization unavailable for context {}: {e}. \
                 This is a KernelDb read failure, not a missing grant: the loadout \
                 could not be read at all, so deny-by-default applies.",
                ctx.short()
            ))),
            // No row and a row that grants nothing are the same *outcome* —
            // no usable loadout — so they get the same answer. Name the
            // character, placement, and `authority.toml` rather than blaming
            // RC create scripts.
            Ok(None) => Err(self.unbound_denial(verb, ctx, "has no loadout", &label)),
            Ok(Some(b)) if b.is_empty() => {
                Err(self.unbound_denial(verb, ctx, "holds an empty loadout", &label))
            }
            Ok(Some(b)) if b.allows(&cap) => Ok(()),
            Ok(Some(_)) => {
                let origin = self.kernel_db().lock().authority_origin(ctx);
                match origin {
                    Ok(Some(origin)) => Err(KjResult::Err(format!(
                        "kj {verb}: denied — context {ctx_short} lacks the '{label}' capability. \
                         Its grants come from {origin}; no `kj binding allow` adds one. \
                         Add it to that file's grants (or optional) and refresh the context.",
                        ctx_short = ctx.short()
                    ))),
                    _ => Err(KjResult::Err(format!(
                        "kj {verb}: denied — context {ctx_short} lacks the '{label}' capability. \
                         A context cannot widen its own loadout: grant it from a binding-admin \
                         context with `kj binding allow '{label}' '{ctx_short}'`.",
                        ctx_short = ctx.short()
                    ))),
                }
            }
        }
    }

    /// Whether the caller may spend `ctx`'s loadout: the caller's actor performs
    /// `ctx`, or `ctx`'s live lineage root is the caller's principal on a
    /// session whose key is a verified `user` key. A context that is not there
    /// reads as no; a failed read of it is an `Err`, so a database fault is not
    /// mistaken for a plain refusal.
    pub(crate) fn holds_context_authority(&self, caller: &KjCaller, ctx: ContextId) -> Result<bool, String> {
        match self.kernel_db().lock().get_context(ctx).map_err(|e| e.to_string())? {
            Some(row) if row.performer == Some(caller.inv.actor_id) => return Ok(true),
            Some(_) => {}
            None => return Ok(false),
        }
        Ok(self.owns_with_user_key(caller, ctx))
    }

    /// Check the recipient's live declaration, not the sender's directory or
    /// the label used to address it. A flush must account for the original
    /// author as well: the person flushing a queue does not endorse its text.
    pub(crate) async fn check_context_input(&self, target: ContextId, author: PrincipalId, caller: &KjCaller) -> Result<(), String> {
        let performer = gate_policy::performer_of(&self.kernel_db().lock(), Some(target))?;
        let Some(dir) = performer.and_then(|p| p.rc_dir) else { return Ok(()) };
        if !crate::rc::rc_toml::declaration(self, &dir).await?.human_only {
            return Ok(());
        }
        let inv = &caller.inv;
        if caller.is_direct_request() && author == inv.actor_id && self.kernel().session_acts_as_owner(inv.session_id)
            && self.kernel_db().lock().get_character(author).map_err(|e| e.to_string())?.is_some_and(|c| c.is_live_root())
        {
            return Ok(());
        }
        Err(format!("context {} accepts input only from a person ({}: input.human_only = true)",
            target.short(), crate::rc::rc_toml::rc_toml_path(&dir)))
    }

    /// The authority of an agent key an operator enrolled to work for a person,
    /// to make and end its own seat from that person's root console: nothing
    /// else, and no loadout, role or operator. `Some` only when the caller is
    /// an unprivileged live non-root character acting as itself from a root
    /// console whose live root performer is an owner some key bound to that
    /// character is enrolled to work for, as of this call. The caller names the
    /// seat's shape; [`EnrolledBootstrap::shapes`] and the sites that ask
    /// ([`Self::context_create_expecting`], `context archive`, `session list` and
    /// `show`) hold it to its own seat.
    /// Like [`Self::enrolled_bootstrap`], preserving DB/keyring errors so
    /// callers (`session list|show|attach`) fail closed instead of treating a
    /// read error as unrestricted.
    pub(crate) fn enrolled_bootstrap_checked(&self, caller: &KjCaller) -> Result<Option<EnrolledBootstrap>, String> {
        if caller.privileged || caller.inv.actor_id != caller.inv.principal_id {
            return Ok(None);
        }
        let Some(console) = caller.inv.context_id else { return Ok(None) };
        let (agent_name, owner) = {
            let db = self.kernel_db().lock();
            let Some(agent) = db
                .get_character(caller.inv.actor_id)
                .map_err(|e| format!("could not read caller character sheet: {e}"))?
                .filter(|row| !row.root && row.retired_at.is_none())
            else {
                return Ok(None);
            };
            let Some(owner) = db
                .get_context(console)
                .map_err(|e| format!("could not read caller context: {e}"))?
                .and_then(|row| row.performer)
            else {
                return Ok(None);
            };
            let Some(person) = db
                .get_character(owner)
                .map_err(|e| format!("could not read console owner sheet: {e}"))?
                .filter(|row| row.root && row.retired_at.is_none())
            else {
                return Ok(None);
            };
            if db
                .root_console(person.principal_id)
                .map_err(|e| format!("could not check root console: {e}"))?
                != Some(console)
            {
                return Ok(None);
            }
            (agent.name, owner)
        };
        let enrolled = self.kernel().agent_enrolled_to_checked(caller.inv.actor_id, owner)?;
        Ok(enrolled.then_some(EnrolledBootstrap {
            agent: caller.inv.actor_id,
            agent_name,
            owner,
            console,
        }))
    }

    pub(crate) fn enrolled_bootstrap(&self, caller: &KjCaller) -> Option<EnrolledBootstrap> {
        self.enrolled_bootstrap_checked(caller).ok().flatten()
    }

    /// Whether `argv` is a verb shape of an enrolled agent key's own-seat
    /// bootstrap: `session attach`, `session list`, `session show`,
    /// `character show` of its own character, `context create` of its own
    /// character, or `context archive <id> --confirm`, as
    /// [`effect::seat_bootstrap`] reads them.
    fn is_enrolled_seat_bootstrap_checked(&self, argv: &[String], caller: &KjCaller) -> Result<bool, String> {
        let Some(bootstrap) = self.enrolled_bootstrap_checked(caller)? else {
            return Ok(false);
        };
        let matches_shape = |words: &[String]| {
            matches!(
                effect::seat_bootstrap(words, &bootstrap.agent_name),
                Some(
                    effect::SeatBootstrap::SessionAttach
                        | effect::SeatBootstrap::SessionRead
                        | effect::SeatBootstrap::CharacterShow
                        | effect::SeatBootstrap::ContextCreate
                        | effect::SeatBootstrap::ContextArchive { .. }
                )
            )
        };
        if matches_shape(argv) {
            return Ok(true);
        }
        // `KjBuiltin` strips `--confirm` into `caller.confirmed` before dispatch.
        if caller.confirmed && argv.len() == 3 && !argv.iter().any(|w| w == "--confirm") {
            let mut with_confirm = argv.to_vec();
            with_confirm.push("--confirm".to_string());
            return Ok(matches_shape(&with_confirm));
        }
        Ok(false)
    }

    fn is_enrolled_seat_bootstrap(&self, argv: &[String], caller: &KjCaller) -> bool {
        self.is_enrolled_seat_bootstrap_checked(argv, caller).unwrap_or(false)
    }

    /// Whether `argv` is one of the five `kj session` sidecar-driver verbs run
    /// inside a client-placed context by its attached driver principal (or
    /// live lineage root). A sidecar context holds no `supervise` capability,
    /// so these five shapes pass the top-level supervisor-verb filter and
    /// still meet [`Self::require_sidecar_caller`] in `session.rs`.
    fn is_sidecar_driver_call(&self, argv: &[String], caller: &KjCaller) -> bool {
        let Some(sub) = argv.get(1).map(String::as_str) else { return false };
        if argv.first().map(String::as_str) != Some("session")
            || !matches!(sub, "claim-turn" | "wait-interrupt" | "settle-turn" | "gate-tool" | "abandon-ask")
        {
            return false;
        }
        let Some(ctx) = caller.inv.context_id else { return false };
        let db = self.kernel_db().lock();
        matches!(db.context_placement(ctx), Ok(crate::kernel_db::ContextPlacement::Client))
            && self.kernel().sidecars().is_driver_principal(&db, ctx, caller.inv.principal_id)
    }

    /// Whether `ctx`'s live lineage root is the caller's principal, on a session
    /// whose key is a verified `user` key now, or the host's own offline `kj`:
    /// the person's own hands.
    pub(crate) fn owns_with_user_key(&self, caller: &KjCaller, ctx: ContextId) -> bool {
        let owned = matches!(
            self.kernel_db().lock().live_lineage_root(ctx),
            Ok(Some(root)) if root == caller.inv.principal_id
        );
        owned && self.kernel().session_acts_as_owner(caller.inv.session_id)
    }

    /// Whether `ctx` has a non-empty binding row (DB fault returns `Err`).
    pub(crate) fn has_usable_loadout(&self, ctx: ContextId) -> Result<bool, String> {
        self.kernel_db()
            .lock()
            .get_context_binding(ctx)
            .map(|b| b.is_some_and(|b| !b.is_empty()))
            .map_err(|e| e.to_string())
    }

    /// How many tools `ctx` is bound to when none of them is loaded: the
    /// "bound, none loaded" refusal of a turn (`docs/tools.md`), not the
    /// "loaded but instance not running" one. `None` when it has no bound
    /// tools or has loaded one. `has_usable_loadout` reads only the binding.
    pub(crate) async fn bound_with_nothing_loaded(
        &self,
        ctx: ContextId,
        principal: PrincipalId,
    ) -> Result<Option<usize>, String> {
        let bound = self.kernel().list_bound_tools(ctx, principal).await.map_err(|e| e.to_string())?;
        if bound.is_empty() {
            return Ok(None);
        }
        let blocks = self.block_store().block_snapshots(ctx).map_err(|e| e.to_string())?;
        let loaded = crate::mcp::loaded::loaded_set(&blocks);
        let any = bound.iter().any(|(_, kt)| loaded.contains(&(kt.instance.clone(), kt.name.clone())));
        Ok((!any).then_some(bound.len()))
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

    /// Denial message for an unbound or empty-loadout context, naming the
    /// character, placement, and `authority.toml` rather than blaming RC
    /// create scripts.
    fn unbound_denial(&self, verb: &str, ctx: ContextId, state: &str, label: &str) -> KjResult {
        let origin = self.kernel_db().lock().authority_origin(ctx).ok().flatten();
        let source = match origin {
            Some(origin) => format!(
                "its grants come from {origin}; check that file and run `kj binding refresh '{ctx_short}'`",
                ctx_short = ctx.short()
            ),
            None => format!(
                "no authority file (rc/<character>/authority.toml) governs context {ctx_short}",
                ctx_short = ctx.short()
            ),
        };
        KjResult::Err(format!(
            "kj {verb}: denied — context {ctx_short} {state}, so it grants nothing \
             (including the '{label}' capability this verb needs) and cannot widen itself: {source}. \
             Repair: `kj context rebind`. Or leave it: `kj context scratch` \
             then `kj context switch scratch` (both ungated), and \
             `kj context archive '{ctx_short}'` from there.",
            ctx_short = ctx.short()
        ))
    }
}

/// Render `T`'s help, the answer to a bare verb or subcommand.
pub(crate) fn clap_help_for<T: clap::CommandFactory + 'static>() -> KjResult {
    let mut cmd = cached_command::<T>();
    KjResult::ok_ephemeral(cmd.render_help().to_string(), ContentType::Plain)
}

/// `argv` parsed by `T`, or what to answer instead: `T`'s help, or the parse
/// error under `kj {verb}`. A verb whose bare form is its help calls
/// [`parse_or_help`].
pub(crate) fn parse_args<T: clap::Parser + 'static>(verb: &str, argv: &[String]) -> Result<T, KjResult> {
    use clap::error::ErrorKind::{DisplayHelp, DisplayHelpOnMissingArgumentOrSubcommand};
    try_parse_cached::<T, _, _>(argv).map_err(|e| match e.kind() {
        DisplayHelp | DisplayHelpOnMissingArgumentOrSubcommand => {
            KjResult::ok_ephemeral(e.to_string(), ContentType::Plain)
        }
        _ => KjResult::Err(format!("kj {verb}: {e}")),
    })
}

/// [`parse_args`], answering an empty `argv` with `T`'s help.
pub(crate) fn parse_or_help<T: clap::Parser + 'static>(verb: &str, argv: &[String]) -> Result<T, KjResult> {
    if argv.is_empty() {
        return Err(clap_help_for::<T>());
    }
    parse_args(verb, argv)
}

/// Build and box the future in this frame. In debug builds this keeps
/// the large futures from each dispatch arm out of the caller’s stack frame.
#[inline(never)]
pub(crate) fn boxed<'a, F: std::future::Future + Send + 'a>(
    make: impl FnOnce() -> F,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = F::Output> + Send + 'a>> {
    Box::pin(make())
}

/// `T::try_parse_from(argv)` over a clap `Command` built once per parser type.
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

/// Deriving a large `Command` (`kj context`'s is about half a MiB of stack in
/// one unoptimized frame) on the caller's stack puts that frame under every rc
/// nest, so each one is built on a thread of its own, once.
fn cached_command<T: clap::CommandFactory + 'static>() -> clap::Command {
    let id = std::any::TypeId::of::<T>();
    if let Some(cmd) = command_cache().lock().unwrap().get(&id) {
        return cmd.clone();
    }
    let cmd = crate::spawn_kaish_thread("kj-clap-build", T::command)
        .expect("spawn the clap build thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    command_cache().lock().unwrap().insert(id, cmd.clone());
    cmd
}

#[cfg(test)]
mod parse_tests {
    use super::*;
    use crate::kj::test_helpers::argv;

    /// Records the thread its `Command` was built on.
    struct StackProbe;
    static BUILT_ON: std::sync::Mutex<Option<std::thread::ThreadId>> = std::sync::Mutex::new(None);

    impl clap::CommandFactory for StackProbe {
        fn command() -> clap::Command {
            *BUILT_ON.lock().unwrap() = Some(std::thread::current().id());
            clap::Command::new("probe")
        }
        fn command_for_update() -> clap::Command {
            Self::command()
        }
    }

    /// Deriving a large `Command` takes more stack than a nested rc lifecycle
    /// has left, so no caller's stack ever pays for it.
    #[test]
    fn a_command_is_built_off_the_callers_stack() {
        drop(cached_command::<StackProbe>());
        let built_on = BUILT_ON.lock().unwrap().expect("the command was built");
        assert_ne!(built_on, std::thread::current().id());
    }

    #[derive(clap::Parser, Debug)]
    #[command(name = "flat", no_binary_name = true)]
    struct FlatArgs {
        target: String,
    }

    #[derive(clap::Parser, Debug)]
    #[command(name = "nested", no_binary_name = true)]
    struct NestedArgs {
        #[command(subcommand)]
        _command: NestedCommand,
    }

    #[derive(clap::Subcommand, Debug)]
    enum NestedCommand {
        Go,
    }

    fn assert_help<T: std::fmt::Debug>(answer: Result<T, KjResult>) {
        match answer {
            Err(KjResult::Ok { message, ephemeral: true, content_type: ContentType::Plain, .. }) => {
                assert!(message.contains("Usage:"), "{message}")
            }
            other => panic!("expected help, got {other:?}"),
        }
    }

    #[test]
    fn a_parse_answers_help_or_names_its_verb_in_the_error() {
        assert_eq!(parse_args::<FlatArgs>("flat", &argv(&["x"])).unwrap().target, "x");
        assert_help(parse_args::<FlatArgs>("flat", &argv(&["--help"])));
        assert_help(parse_or_help::<FlatArgs>("flat", &[]));
        // A missing subcommand is help; a missing argument is an error.
        assert_help(parse_args::<NestedArgs>("nested", &[]));
        for answer in [parse_args::<FlatArgs>("flat", &[]), parse_or_help::<FlatArgs>("flat", &argv(&["--nope"]))] {
            match answer {
                Err(KjResult::Err(message)) => assert!(message.starts_with("kj flat: error:"), "{message}"),
                other => panic!("expected an error, got {other:?}"),
            }
        }
    }
}

/// Clone the cached `kj` command tree for help and schema reflection.
pub fn kj_command() -> clap::Command {
    effect::cached_kj_args_command()
}

#[cfg(test)]
pub(crate) mod test_helpers {
    use super::*;
    use crate::block_store::shared_block_store_with_db;
    use crate::drift::shared_drift_router;
    use crate::kernel_db::KernelDb;
    use kaijutsu_types::paths::{CLIENT_ROOT, CONFIG_ROOT, MIDI_ROOT, MIDI_RUN_ROOT, RC_ROOT};

    /// One `kj` argument.
    pub fn s(v: &str) -> String {
        v.to_string()
    }

    /// The argv of one `kj` command.
    pub fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| part.to_string()).collect()
    }

    /// A live character: no rc directory, no contexts, created at 0.
    pub fn character_row(principal_id: PrincipalId, name: impl Into<String>) -> crate::kernel_db::CharacterRow {
        crate::kernel_db::CharacterRow {
            principal_id,
            name: name.into(),
            rc_dir: None,
            console_ctx: None,
            mcp_hub_ctx: None,
            created_at: 0,
            retired_at: None,
            handoff_ctx: None,
            root_ctx: None,
            root: false,
        }
    }

    /// A live, unlabelled context row with no lineage, created now.
    pub fn context_row(context_id: ContextId, created_by: PrincipalId) -> crate::kernel_db::ContextRow {
        crate::kernel_db::ContextRow {
            context_id,
            label: None,
            system_prompt: None,
            context_state: kaijutsu_types::ContextState::Live,
            created_at: kaijutsu_types::now_millis() as i64,
            created_by,
            forked_from: None,
            fork_kind: None,
            archived_at: None,
            workspace_id: None,
            preset_id: None,
            concluded_at: None,
            last_activity_at: None,
            promoted_at: None,
            pinned_slot: None,
            demoted_at: None,
            paused_at: None,
            origin_host: None,
            performer: None,
            supervisor_ctx: None,
            persona: None,
            board_id: None,
        }
    }

    /// A hook ask for one `test` statement, described and labelled "pending".
    pub fn pending_spec() -> crate::kj::gate::GateSpec {
        crate::kj::gate::GateSpec {
            publishes_pair: false,
            tool_call: None,
            origin: approval_ledger::types::Origin::Hook,
            instance: "test".into(),
            tool: "test".into(),
            hook_id: None,
            description: "pending".into(),
            authorized_label: "pending".into(),
            statements: vec![crate::kj::gate::GatedStatement {
                rendered: "pending".into(),
                statement_kind: "test".into(),
                vars: vec![],
                source_index: None,
            }],
            exec_source: None,
            exec_stdin: None,
            planned: vec![],
        }
    }

    /// [`register_context`] with an empty conversation document.
    pub fn register_context_with_doc(dispatcher: &KjDispatcher, label: Option<&str>, principal: PrincipalId) -> ContextId {
        let ctx = register_context(dispatcher, label, None, principal);
        dispatcher
            .block_store()
            .create_document(ctx, kaijutsu_types::DocKind::Conversation, None)
            .expect("create_document");
        ctx
    }

    /// Append a finished user text block to `ctx`.
    pub fn insert_text_block(dispatcher: &KjDispatcher, ctx: ContextId, content: &str) -> kaijutsu_types::BlockId {
        dispatcher
            .block_store()
            .insert_block_as(
                ctx,
                None,
                None,
                kaijutsu_types::Role::User,
                kaijutsu_types::BlockKind::Text,
                content,
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
                None,
            )
            .expect("insert_block_as")
    }

    /// A tracing layer that keeps the fields of every span of one name, as
    /// they are created and recorded.
    #[derive(Clone)]
    pub struct SpanCapture {
        name: &'static str,
        spans: Arc<std::sync::Mutex<std::collections::HashMap<u64, SpanFields>>>,
    }

    #[derive(Default)]
    pub struct SpanFields(std::collections::HashMap<String, String>);

    impl SpanCapture {
        pub fn named(name: &'static str) -> Self {
            Self { name, spans: Arc::default() }
        }

        pub fn clear(&self) {
            self.spans.lock().unwrap().clear();
        }

        /// The fields of each captured span.
        pub fn fields(&self) -> Vec<std::collections::HashMap<String, String>> {
            self.spans.lock().unwrap().values().map(|fields| fields.0.clone()).collect()
        }
    }

    impl tracing::field::Visit for SpanFields {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.0.insert(field.name().to_string(), value.to_string());
        }
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().to_string(), format!("{value:?}"));
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SpanCapture {
        fn register_callsite(&self, _metadata: &'static tracing::Metadata<'static>) -> tracing::subscriber::Interest {
            tracing::subscriber::Interest::sometimes()
        }
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            id: &tracing::span::Id,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if attrs.metadata().name() != self.name {
                return;
            }
            let mut fields = SpanFields::default();
            attrs.record(&mut fields);
            self.spans.lock().unwrap().insert(id.into_u64(), fields);
        }
        fn on_record(
            &self,
            id: &tracing::span::Id,
            values: &tracing::span::Record<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if let Some(fields) = self.spans.lock().unwrap().get_mut(&id.into_u64()) {
                values.record(fields);
            }
        }
    }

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
        test_dispatcher_configured_ex(kaijutsu_types::TimeoutPolicy::default(), Some("person"), None).await
    }

    /// Share the block publisher's bus with the kernel, as the server does.
    pub async fn test_dispatcher_with_block_flows(capacity: usize) -> KjDispatcher {
        test_dispatcher_configured_ex(kaijutsu_types::TimeoutPolicy::default(), None, Some(capacity)).await
    }

    /// Occupy every worker-pool thread with a task that blocks its thread, so
    /// work submitted afterwards stays queued and unstarted. Use this wherever
    /// a test needs the pool to hold a submission back; one parked task is not
    /// enough, because the pool has more than one thread. Send or drop the
    /// returned releases to free the pool.
    pub async fn park_runtime_pool(kernel: &Kernel) -> Vec<std::sync::mpsc::Sender<()>> {
        let threads = kernel.runtime_threads();
        let burst_reserved = usize::from(threads >= 2);
        let burst_parks = if threads == 0 { 0 } else { burst_reserved.max(1) };
        let mut releases = Vec::with_capacity(threads);
        for _ in 0..burst_parks {
            let (entered, ready) = tokio::sync::oneshot::channel();
            let (release, held) = std::sync::mpsc::channel::<()>();
            kernel.spawn_runtime_task(move |_| async move {
                entered.send(()).unwrap();
                let _ = held.recv();
            }).expect("the worker pool must accept a burst parking task");
            ready.await.expect("a burst parking task must reach its thread");
            releases.push(release);
        }
        for _ in burst_parks..threads {
            let (entered, ready) = tokio::sync::oneshot::channel();
            let (release, held) = std::sync::mpsc::channel::<()>();
            kernel.spawn_turn_task(move |_| async move {
                entered.send(()).unwrap();
                let _ = held.recv();
            }).expect("the worker pool must accept a turn parking task");
            ready.await.expect("a turn parking task must reach its thread");
            releases.push(release);
        }
        releases
    }

    async fn test_dispatcher_configured(
        policy: kaijutsu_types::TimeoutPolicy,
    ) -> KjDispatcher {
        test_dispatcher_configured_ex(policy, None, None).await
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
        block_flow_capacity: Option<usize>,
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
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("person".into()),
                root: true,
                ..character_row(reviewer, "ann")
            })
            .unwrap();
            seed_test_performer(&db);
        }
        let workspace = kernel_db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let block_flows = block_flow_capacity.map(crate::flows::shared_block_flow_bus);
        let blocks = match &block_flows {
            Some(flows) => Arc::new(crate::block_store::BlockStore::with_db_and_flows(
                kernel_db.clone(), workspace, PrincipalId::system(), flows.clone(),
            )),
            None => shared_block_store_with_db(kernel_db.clone(), workspace, PrincipalId::system()),
        };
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
        let kernel = match block_flows {
            Some(flows) => Kernel::with_flows(KernelId::new(), "test", flows, &kernel_data, blocks.clone(), kernel_db.clone()).await,
            None => Kernel::new("test", &kernel_data, blocks.clone(), kernel_db.clone()).await,
        };
        let kernel = Arc::new(kernel.with_timeouts(policy).with_temp_cleanup(root.clone()));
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

    /// A dispatcher whose `/config/rc`, `/config/kernel`, `/config/client`, `/config/midi`,
    /// `/run/midi`, and `/run/roster` mounts are backed by seeded `LocalBackend` dirs.
    pub async fn test_dispatcher_rc() -> KjDispatcher {
        test_dispatcher_rc_configured(false).await
    }

    /// Create an rc test dispatcher with shipped `exec` capability grants in
    /// temporary rc files (in-kernel `EmbeddedKaish` still keeps `ExternalExec::Deny`).
    pub async fn test_dispatcher_rc_with_exec_capability() -> KjDispatcher {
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
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).expect("create config dir");
        crate::config_seed::seed_entries_into_dir(
            CONFIG_ROOT,
            crate::config_seed::config_seed_files(),
            &config_dir,
        )
        .expect("seed config into the tree");
        kernel.mount(CONFIG_ROOT, crate::vfs::LocalBackend::new(&config_dir)).await;
        let client_dir = root.join("client");
        std::fs::create_dir_all(&client_dir).expect("create client dir");
        crate::config_seed::seed_entries_into_dir(
            CLIENT_ROOT,
            crate::config_seed::client_seed_files(),
            &client_dir,
        )
        .expect("seed client config into the tree");
        kernel.mount(CLIENT_ROOT, crate::vfs::LocalBackend::new(&client_dir)).await;
        let midi_dir = root.join("midi");
        std::fs::create_dir_all(&midi_dir).expect("create midi dir");
        crate::config_seed::seed_entries_into_dir(
            MIDI_ROOT,
            crate::midi_seed::seed_files(),
            &midi_dir,
        )
        .expect("seed midi devices into the tree");
        kernel.mount(MIDI_ROOT, crate::vfs::LocalBackend::new(&midi_dir)).await;
        let presence_fs =
            crate::midi_presence::MidiPresenceFs::new(kernel.midi_presence().clone());
        kernel.mount(MIDI_RUN_ROOT, presence_fs).await;
        // Share one RosterStore with KjDispatcher so `/run/roster` observes the same generation counter.
        let roster = std::sync::Arc::new(crate::roster::RosterStore::new(kernel_db.clone()));
        kernel
            .mount(kaijutsu_types::paths::ROSTER_RUN_ROOT, crate::vfs::RosterFs::new(roster.clone()))
            .await;
        KjDispatcher::new_with_roster(drift, blocks, kernel_db, kernel, roster)
    }

    /// Seed a temporary rc tree and its host-only `authority.toml` templates,
    /// choosing whether `exec` is included.
    fn seed_test_rc(rc_root: &std::path::Path, host_exec: bool) {
        crate::seed_scripts::ensure_rc_seed_files(rc_root).expect("seed rc test files");
        let strip_exec = |body: &str| {
            if host_exec {
                body.to_string()
            } else {
                body.replace("    \"exec\",\n", "").replace("\"exec\", ", "").replace(", \"exec\"", "").replace("\"exec\"", "")
            }
        };
        for (name, body) in crate::authority_seed::authority_templates() {
            let text = strip_exec(body);
            crate::authority_seed::write_authority_file_if_absent(rc_root, name, &text)
                .expect("seed test authority.toml");
            crate::authority_seed::write_authority_file_if_absent(rc_root, &format!("rc-{name}"), &text)
                .expect("seed test rc-<dir> authority.toml");
        }
        if let Some(person) = crate::authority_seed::authority_template("person") {
            let text = strip_exec(person);
            crate::authority_seed::write_authority_file_if_absent(rc_root, "ann", &text)
                .expect("seed test root authority.toml");
        }
        if let Some(actor) = crate::authority_seed::authority_template("actor") {
            let text = strip_exec(actor);
            crate::authority_seed::write_authority_file_if_absent(rc_root, TEST_PERFORMER, &text)
                .expect("seed test performer authority.toml");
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
            privileged: true,
            ..KjCaller::new(crate::invocation::Invocation::new(principal_id, Some(ContextId::new()), kaijutsu_types::SessionId::new()).with_actor(principal_id, Some(test_reviewer_principal())))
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
    /// rc directory is `kohai`.
    pub const TEST_PERFORMER: &str = "kohai-tester";

    /// Insert [`TEST_PERFORMER`] unless it exists.
    pub fn seed_test_performer(db: &KernelDb) -> PrincipalId {
        if let Some(sheet) = db.get_character_by_name(TEST_PERFORMER).unwrap() {
            return sheet.principal_id;
        }
        let principal_id = PrincipalId::new();
        db.insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("actor".to_string()),
            ..character_row(principal_id, TEST_PERFORMER.to_string())
        }).unwrap();
        principal_id
    }

    /// The character `rc-<dir>`, whose rc directory is `dir`, inserted on
    /// first use. `kj context create rc-<dir>` makes a context
    /// that runs `/config/rc/<dir>/`. Returns its name.
    pub fn rc_dir_performer(db: &KernelDb, dir: &str) -> String {
        let name = format!("rc-{dir}");
        if db.get_character_by_name(&name).unwrap().is_none() {
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some(dir.to_string()),
                ..character_row(PrincipalId::new(), name.clone())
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
                None => db.insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: Some(dir.to_string()),
                    ..character_row(performer, format!("performer-{}", performer.short()))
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
                db.insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: Some("actor".into()),
                    ..character_row(created_by, format!("model-{}", created_by.short()))
                }).unwrap();
            }
            db.seed_test_slot_entries(created_by, entries).unwrap();
        }
        let context = register_context(dispatcher, label, forked_from, created_by);
        dispatcher.kernel_db().lock().assign_stand_in_character(context, created_by).unwrap();
        context
    }

    /// The test reviewer's root context, registered on first use: labeled
    /// `ann`, played by the root character `ann`, with no parent. `ann` is
    /// the lineage root of every context registered under it.
    pub fn register_root_context(dispatcher: &KjDispatcher) -> ContextId {
        let ann = test_reviewer_principal();
        if let Some(root) = dispatcher.kernel_db().lock().find_context_by_label("ann").unwrap() {
            return root.context_id;
        }
        let root = register_context(dispatcher, Some("ann"), None, ann);
        dispatcher.kernel_db().lock().assign_test_review(root, Some(ann), None).unwrap();
        root
    }

    /// Register a context under `ann`'s root context, so `ann` reviews its
    /// asks through the walk.
    pub fn register_rooted_context(dispatcher: &KjDispatcher, label: Option<&str>, created_by: PrincipalId) -> ContextId {
        let root = register_root_context(dispatcher);
        let context = register_context(dispatcher, label, Some(root), created_by);
        // The creator runs it, as a context character under `ann`'s console.
        dispatcher.kernel_db().lock().assign_stand_in_character(context, created_by).unwrap();
        context
    }

    /// Create a caller with a specific context_id.
    pub fn caller_with_context(context_id: ContextId) -> KjCaller {
        let principal_id = PrincipalId::new();
        KjCaller::new(crate::invocation::Invocation::new(principal_id, Some(context_id), kaijutsu_types::SessionId::new()).with_actor(principal_id, Some(test_reviewer_principal())))
    }

    /// A non-privileged caller whose actor performs `context`, so the context's
    /// loadout is its own to spend. A context with no performer gets a fresh one;
    /// the caller is that performer, as [`caller_with_context`] makes its
    /// requester its actor.
    pub fn performer_caller(dispatcher: &KjDispatcher, context: ContextId) -> KjCaller {
        let existing = dispatcher.kernel_db().lock().get_context(context).unwrap().map(|row| row.performer);
        match existing {
            Some(Some(performer)) => as_performer(caller_with_context(context), performer),
            Some(None) => {
                let performer = PrincipalId::new();
                perform(dispatcher, context, performer);
                as_performer(caller_with_context(context), performer)
            }
            None => caller_with_context(context),
        }
    }

    /// Like [`performer_caller`], with `performer` as the character that performs
    /// `context`, for tests that need to know the performer's identity.
    pub fn performer_caller_as(dispatcher: &KjDispatcher, context: ContextId, performer: PrincipalId) -> KjCaller {
        perform(dispatcher, context, performer);
        let mut caller = caller_with_context(context);
        caller.inv.actor_id = performer;
        caller
    }

    /// Make `performer` perform `context`, keeping a supervisor it was given since it
    /// was registered: the fixture writes the performance under the registered intent.
    fn perform(dispatcher: &KjDispatcher, context: ContextId, performer: PrincipalId) {
        let db = dispatcher.kernel_db().lock();
        if let Some(supervisor) = db.get_context(context).unwrap().and_then(|row| row.supervisor_ctx) {
            db.note_supervisor_intent(context, Some(supervisor)).unwrap();
        }
        db.update_performer(context, Some(performer)).unwrap();
    }

    fn as_performer(mut caller: KjCaller, performer: PrincipalId) -> KjCaller {
        caller.inv.principal_id = performer;
        caller.inv.actor_id = performer;
        caller
    }

    /// A normal gate caller whose context exists under `ann`'s root context,
    /// so its asks resolve `ann` as reviewer through the walk.
    pub fn registered_caller(dispatcher: &KjDispatcher) -> KjCaller {
        let mut caller = test_caller();
        let root = register_root_context(dispatcher);
        let context = register_context(dispatcher, None, Some(root), caller.inv.principal_id);
        dispatcher.kernel_db().lock().assign_stand_in_character(context, caller.inv.principal_id).unwrap();
        caller.inv.context_id = Some(context);
        caller
    }

    /// Create a confirmed caller (for testing destructive ops post-latch).
    /// Privileged for the same reason as [`test_caller`]: it's a trusted
    /// control-plane fixture, and some destructive-op tests target unregistered
    /// contexts that carry no binding.
    pub fn confirmed_caller(context_id: ContextId) -> KjCaller {
        let principal_id = PrincipalId::new();
        KjCaller {
            confirmed: true,
            privileged: true,
            ..KjCaller::new(crate::invocation::Invocation::new(principal_id, Some(context_id), kaijutsu_types::SessionId::new()))
        }
    }

    /// Give `caller`'s actor a live character sheet if it has none so it may `kj context create`.
    pub fn give_character(dispatcher: &KjDispatcher, caller: &KjCaller) {
        let db = dispatcher.kernel_db().lock();
        if db.get_character(caller.inv.actor_id).unwrap().is_none() {
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                ..character_row(caller.inv.actor_id, format!("caller-{}", caller.inv.actor_id.short()))
            }).unwrap();
        }
        if let Some(context) = caller.inv.context_id
            && db.get_context(context).unwrap().is_some()
            && db.context_character(context).unwrap().is_none()
        {
            db.assign_stand_in_character(context, caller.inv.actor_id).unwrap();
        }
    }

    /// A confirmed caller acting as a new live character performing `context`.
    pub fn confirmed_holder_caller(dispatcher: &KjDispatcher, context: ContextId) -> KjCaller {
        let caller = confirmed_caller(context);
        let db = dispatcher.kernel_db().lock();
        db.insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("actor".into()),
            ..character_row(caller.inv.actor_id, format!("holder-{}", caller.inv.actor_id.short()))
        }).unwrap();
        db.update_performer(context, Some(caller.inv.actor_id)).unwrap();
        // Contexts registered under `context` are its actor, each run by a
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
        dispatcher.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("person".into()),
            root: true,
            ..character_row(principal, format!("root-{principal}"))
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
                label: label.map(|s| s.to_string()),
                forked_from,
                fork_kind: forked_from.map(|_| kaijutsu_types::ForkKind::Full),
                ..context_row(id, created_by)
            };
            db.insert_context(&row).unwrap();
            // A context registered under a parent answers to it once both
            // have instances, as a create or a fork would.
            db.note_supervisor_intent(id, forked_from).unwrap();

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

    /// A caller with no joined context — the state the kernel sees when the
    /// shell dispatches `kj <cmd>` before the user has run `kj context switch`.
    fn unjoined_caller() -> KjCaller {
        let principal_id = PrincipalId::new();
        KjCaller::new(crate::invocation::Invocation::new(principal_id, None, kaijutsu_types::SessionId::new()))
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
    //! Explicit help runs nothing; positional values belong to their verb.

    use super::test_helpers::*;
    use super::*;

    #[tokio::test]
    async fn context_create_help_shows_help_and_creates_nothing() {
        let d = test_dispatcher().await;
        let caller = test_caller();

        let result = d
            .dispatch(&[s("context"), s("create"), s("help"), s("--help")], &caller)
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
            "`kj context create 'help' --help` must not create a context"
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

        let msg = denial(d.require_cap(&performer_caller(&d, ctx), Capability::Operator, "test"));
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

        let msg = denial(d.require_cap(&performer_caller(&d, ctx), Capability::Operator, "test"));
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

        let msg = denial(d.require_cap(&performer_caller(&d, ctx), Capability::Operator, "test"));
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

        let msg = denial(d.require_cap(&performer_caller(&d, ctx), Capability::Operator, "test"));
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
            d.require_cap(&performer_caller(&d, ctx), Capability::Operator, "test")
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
mod destroy_refuses_before_latch_tests {
    //! A caller who may not run a Destroy verb, or whose target a rule
    //! keeps, is told why and is not asked to confirm. `preset`, `workspace`
    //! and `actor` carry their own.

    use super::test_helpers::*;
    use super::*;

    fn argv(words: &str) -> Vec<String> {
        words.split(' ').map(str::to_string).collect()
    }

    async fn refused(d: &KjDispatcher, caller: &KjCaller, words: &str, why: &str) {
        let result = d.dispatch(&argv(words), caller).await;
        assert!(!result.is_latch(), "{words}: asked to confirm: {result:?}");
        assert!(result.message().contains(why), "{words}: {result:?}");
    }

    /// A seat that holds the house commands and no mutating capability.
    fn house_caller(d: &KjDispatcher) -> KjCaller {
        let ctx = register_context(d, Some("house"), None, PrincipalId::new());
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(crate::mcp::Capability::House);
        d.kernel_db().lock().upsert_context_binding(ctx, &binding).unwrap();
        performer_caller(d, ctx)
    }

    #[tokio::test]
    async fn doc_delete_checks_the_capability_before_the_latch() {
        let d = test_dispatcher().await;
        let c = house_caller(&d);
        refused(&d, &c, "doc delete 0123456789abcdef0123456789abcdef", "'operator' capability").await;
    }

    #[tokio::test]
    async fn doc_delete_refuses_a_retained_history_before_the_latch() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("kept"), None, PrincipalId::new());
        refused(&d, &test_caller(), &format!("doc delete {}", ctx.to_hex()), "context history is retained").await;
    }

    #[tokio::test]
    async fn character_retire_checks_the_capability_before_the_latch() {
        let d = test_dispatcher().await;
        let c = house_caller(&d);
        refused(&d, &c, "character retire anyone", "'config-write' capability").await;
    }

    #[tokio::test]
    async fn character_retire_refuses_a_person_to_a_non_person_before_the_latch() {
        let d = test_dispatcher().await;
        let (root, _) = d.kernel_db().lock().seed_test_root_console().unwrap();
        let name = d.kernel_db().lock().get_character(root).unwrap().unwrap().name;
        refused(&d, &test_caller(), &format!("character retire {name}"), "only a live person").await;
    }

    #[tokio::test]
    async fn context_retag_checks_the_capability_before_the_latch() {
        let d = test_dispatcher().await;
        let c = house_caller(&d);
        refused(&d, &c, "context retag name .", "'operator' capability").await;
    }

    #[tokio::test]
    async fn context_archive_checks_the_capability_before_the_latch() {
        let d = test_dispatcher().await;
        let c = house_caller(&d);
        register_context(&d, Some("other"), None, PrincipalId::new());
        refused(&d, &c, "context archive other", "'operator' capability").await;
        refused(&d, &c, "context archive --children", "'operator' capability").await;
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
        performer_caller(d, ctx)
    }

    fn house_binding() -> ContextToolBinding {
        let mut b = worker_binding();
        b.grant(Capability::House);
        b.grant(Capability::Operator);
        b
    }

    #[test]
    fn every_top_level_verb_is_classified_exactly_once() {
        let mut missing = Vec::new();
        for sub in kj_command().get_subcommands() {
            let name = sub.get_name();
            if !matrix::VERB_MATRIX.iter().any(|spec| spec.leaf.split(' ').next() == Some(name)) {
                missing.push(name.to_string());
            }
        }
        assert!(missing.is_empty(), "verbs missing from VERB_MATRIX: {missing:?}");
    }

    #[test]
    fn every_listed_verb_is_a_real_verb() {
        let cmd = kj_command();
        let real: Vec<&str> = cmd.get_subcommands().map(|s| s.get_name()).collect();
        for spec in matrix::VERB_MATRIX {
            let top = spec.leaf.split(' ').next().unwrap_or("");
            assert!(real.contains(&top), "{} names {top}, which is not a kj verb", spec.leaf);
        }
        for (alias, verb) in matrix::VERB_ALIASES {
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

    #[tokio::test]
    async fn a_person_in_a_worker_seat_keeps_house_verbs() {
        let d = test_dispatcher().await;
        let worker = caller_bound(&d, "worker", &worker_binding());
        let character = |name: &str, root: bool| {
            let principal_id = PrincipalId::new();
            d.kernel_db()
                .lock()
                .insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: Some(if root { "person" } else { "actor" }.into()),
                    root,
                    ..character_row(principal_id, name.to_string())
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

    /// Naming a context is not holding it: a house loadout is lent only to its
    /// performer, or to the person who owns it on a verified user key.
    #[tokio::test]
    async fn naming_a_house_context_does_not_lend_its_verbs() {
        let d = test_dispatcher().await;
        let root = register_root_context(&d);
        let house = register_context(&d, Some("lent-house"), Some(root), PrincipalId::new());
        d.kernel_db().lock().upsert_context_binding(house, &house_binding()).unwrap();
        let argv = [s("ledger"), s("list")];

        let stranger = caller_with_context(house);
        let result = d.dispatch(&argv, &stranger).await;
        assert!(result.message().contains(REFUSAL), "a stranger naming the context got its verbs: {}", result.message());
        assert!(!verbs_listed(&d.help_for(&stranger)).contains(&s("ledger")), "help lists the named context's verbs");

        let performer = performer_caller_as(&d, house, PrincipalId::new());
        let result = d.dispatch(&argv, &performer).await;
        assert!(!result.message().contains(REFUSAL), "the performer was refused: {}", result.message());
        assert!(verbs_listed(&d.help_for(&performer)).contains(&s("ledger")));

        let ann = test_reviewer_principal();
        let mut owner = caller_with_context(house);
        owner.inv.principal_id = ann;
        let result = d.dispatch(&argv, &owner).await;
        assert!(result.message().contains(REFUSAL), "an owner without a user key got the verbs: {}", result.message());
        d.kernel().register_session_user_key(owner.inv.session_id, std::sync::Arc::new(|| true));
        let result = d.dispatch(&argv, &owner).await;
        assert!(!result.message().contains(REFUSAL), "the user-key owner was refused: {}", result.message());
        assert!(verbs_listed(&d.help_for(&owner)).contains(&s("ledger")));
    }

    /// A database fault while reading the context is not "not part of this
    /// context's work": the refusal says authorization is unavailable.
    #[tokio::test]
    async fn a_database_fault_reading_the_context_is_authorization_unavailable() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let d = test_dispatcher().await;
        let caller = caller_bound(&d, "faulted", &house_binding());
        d.kernel_db().lock().conn_for_test_mut().authorizer(Some(|auth: AuthContext<'_>| match auth.action {
            AuthAction::Read { table_name: "contexts", column_name: "persona" } => Authorization::Deny,
            _ => Authorization::Allow,
        })).unwrap();
        let result = d.dispatch(&[s("ledger"), s("list")], &caller).await;
        d.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();
        assert!(result.message().contains("authorization unavailable"), "{}", result.message());
        assert!(!result.message().contains(REFUSAL), "a fault must not read as the ordinary refusal: {}", result.message());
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
        caller.inv.context_id = None;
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
        let mut full = house_binding();
        full.grant(Capability::System);
        full.grant(Capability::Drive);
        let caller = caller_bound(&d, "house", &full);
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
        let worker = worker_binding();
        let caller = caller_bound(&d, "worker", &worker);
        for argv in [vec!["help"], vec!["--help"], vec!["-h"], vec![]] {
            let argv: Vec<String> = argv.into_iter().map(String::from).collect();
            let result = d.dispatch(&argv, &caller).await;
            let listed = verbs_listed(result.message());
            assert!(!listed.is_empty(), "{argv:?}: no verbs parsed from help:\n{}", result.message());
            for hidden in ["ledger", "rc", "binding", "alias", "backend", "mcp", "hook", "db", "policy"] {
                assert!(!listed.iter().any(|v| v == hidden), "{argv:?}: help still lists {hidden}");
            }
            for kept in ["block", "drift", "fork", "wait", "context", "transport"] {
                assert!(listed.iter().any(|v| v == kept), "{argv:?}: help lost visible verb {kept}: {listed:?}");
            }
        }
    }

    #[tokio::test]
    async fn help_lists_house_verbs_for_a_house_seat() {
        let d = test_dispatcher().await;
        let caller = caller_bound(&d, "house", &house_binding());
        let listed = verbs_listed(d.dispatch(&[s("help")], &caller).await.message());
        for verb in ["ledger", "rc", "binding", "alias", "backend", "mcp", "hook", "db", "policy", "audio", "midi"] {
            assert!(listed.iter().any(|v| v == verb), "house help lacks {verb}: {listed:?}");
        }
    }

    #[tokio::test]
    async fn cc_requires_cc_or_house_for_help_and_dispatch() {
        let d = test_dispatcher().await;
        for (label, grants, visible) in [
            ("worker", &[][..], false),
            ("lead", &[Capability::Supervise], false),
            ("driver", &[Capability::Drive], false),
            ("both", &[Capability::Supervise, Capability::Drive], false),
            ("house", &[Capability::House], true),
            ("conductor", &[Capability::Transport], false),
            ("peer", &[Capability::Cc], true),
        ] {
            let mut binding = ContextToolBinding::new();
            for grant in grants {
                binding.grant(grant.clone());
            }
            let caller = caller_bound(&d, label, &binding);
            let listed = verbs_listed(d.dispatch(&[s("help")], &caller).await.message());
            assert_eq!(listed.iter().any(|v| v == "cc"), visible, "{label}");
            for line in ["cc --help", "cc list --help", "cc send --help"] {
                let result = d.dispatch(&line.split_whitespace().map(String::from).collect::<Vec<_>>(), &caller).await;
                assert!(result.message().contains(if visible { "Usage:" } else { REFUSAL }), "{label} {line}: {result:?}");
            }
            // Exercise dispatch without reading host sessions or sending a message.
            for line in ["cc list --invalid", "cc send"] {
                let result = d.dispatch(&line.split_whitespace().map(String::from).collect::<Vec<_>>(), &caller).await;
                assert!(result.message().contains(if visible { "kj cc:" } else { REFUSAL }), "{label} {line}: {result:?}");
            }
            if label == "house" {
                let help = d.dispatch(&[s("binding"), s("allow"), s("--help")], &caller).await;
                assert!(help.message().split_whitespace().any(|word| word == "cc"), "{help:?}");
            }
            if label == "peer" {
                for verb in ["binding", "backend", "ledger", "drive"] {
                    assert!(!listed.iter().any(|v| v == verb), "{verb}");
                    assert!(d.dispatch(&[s(verb), s("--help")], &caller).await.message().contains(REFUSAL), "{verb}");
                }
                assert!(!d.dispatch(&[s("transport"), s("play")], &caller).await.is_ok(), "transport write denied");
            }
        }
    }

    #[tokio::test]
    async fn music_grants_expose_only_their_entry_points() {
        let d = test_dispatcher().await;
        for (label, grant, midi) in [("listener", Capability::Listen, true), ("renderer", Capability::Render, false)] {
            let mut binding = ContextToolBinding::new();
            binding.grant(grant);
            let caller = caller_bound(&d, label, &binding);
            let listed = verbs_listed(d.dispatch(&[s("help")], &caller).await.message());
            for (verb, visible) in [("audio", true), ("midi", midi), ("play", false), ("transport", true), ("binding", false)] {
                assert_eq!(listed.iter().any(|v| v == verb), visible, "{label}: {verb}");
                let result = d.dispatch(&[s(verb), s("--help")], &caller).await;
                assert_eq!(!result.message().contains(REFUSAL), visible, "{label}: {verb}");
            }
            assert!(!d.dispatch(&[s("transport"), s("play")], &caller).await.is_ok(), "{label}: transport write denied");
        }
    }

    #[tokio::test]
    async fn transport_grant_exposes_only_transport_without_house() {
        let d = test_dispatcher().await;
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Transport);
        let caller = caller_bound(&d, "conductor", &binding);
        let tempo = d.dispatch(&[s("transport"), s("tempo"), s("0")], &caller).await;
        assert!(tempo.message().contains("positive BPM"), "{}", tempo.message());
        let listed = verbs_listed(d.dispatch(&[s("help")], &caller).await.message());
        assert!(listed.iter().any(|v| v == "transport"));
        for verb in ["audio", "play", "system", "backend", "ledger", "drive", "interrupt"] {
            assert!(!listed.iter().any(|v| v == verb), "{verb}");
            assert!(d.dispatch(&[s(verb), s("--help")], &caller).await.message().contains(REFUSAL), "{verb}");
        }
    }

    #[tokio::test]
    async fn house_visibility_does_not_grant_transport_control() {
        let d = test_dispatcher().await;
        let caller = caller_bound(&d, "house", &house_binding());
        let tempo = d.dispatch(&[s("transport"), s("tempo"), s("0")], &caller).await;
        assert!(tempo.message().contains("lacks the 'transport' capability"), "{}", tempo.message());
    }

    #[tokio::test]
    async fn drive_alone_exposes_drive_and_interrupt_but_not_transport_writes() {
        let d = test_dispatcher().await;
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Drive);
        let caller = caller_bound(&d, "driver", &binding);
        let listed = verbs_listed(d.dispatch(&[s("help")], &caller).await.message());
        // `transport list` / `transport work` are Open reads in VERB_MATRIX, so
        // `transport` appears in help while transport writes remain denied and
        // `ledger` stays hidden.
        for verb in ["drive", "interrupt", "transport", "ledger"] {
            let visible = matches!(verb, "drive" | "interrupt" | "transport");
            assert_eq!(listed.iter().any(|v| v == verb), visible, "{verb}");
            let result = d.dispatch(&[s(verb), s("--help")], &caller).await;
            assert_eq!(!result.message().contains(REFUSAL), visible, "{verb}");
        }
        let play = d.dispatch(&[s("transport"), s("play")], &caller).await;
        assert!(!play.is_ok(), "transport write must remain denied without transport cap: {play:?}");
    }

    #[tokio::test]
    async fn supervisor_seat_runs_supervisor_verbs_and_is_refused_house_verbs() {
        let d = test_dispatcher().await;
        let mut binding = worker_binding();
        binding.grant(Capability::Supervise);
        binding.grant(Capability::Drive);
        let caller = caller_bound(&d, "senpai", &binding);

        for line in ["ledger list", "character list", "transport list"] {
            let result = d.dispatch(&line.split_whitespace().map(String::from).collect::<Vec<_>>(), &caller).await;
            assert!(!result.message().contains(REFUSAL), "{line} was refused: {}", result.message());
        }
        for line in ["rc list", "binding show", "config list"] {
            let result = d.dispatch(&line.split_whitespace().map(String::from).collect::<Vec<_>>(), &caller).await;
            assert!(matches!(result, KjResult::Err(_)), "{line}: expected refusal, got {result:?}");
            assert!(result.message().contains(REFUSAL), "{line}: {}", result.message());
        }
        let play = d.dispatch(&[s("transport"), s("play")], &caller).await;
        assert!(!play.is_ok(), "transport play must be denied to supervisor without transport cap: {play:?}");

        let listed = verbs_listed(d.dispatch(&[s("help")], &caller).await.message());
        for kept in ["ledger", "character", "drive", "interrupt", "context", "drift", "transport"] {
            assert!(listed.iter().any(|v| v == kept), "senpai help lacks {kept}: {listed:?}");
        }
        for hidden in ["rc", "binding", "config", "system", "backend"] {
            assert!(!listed.iter().any(|v| v == hidden), "senpai help still lists house verb {hidden}");
        }
    }
}

#[cfg(test)]
mod verb_help_table_tests {
    use super::test_helpers::*;
    use super::*;

    /// Bare `kj <verb>` does something other than print help.
    const BARE_ACTS: &[&str] = &[
        "binding", "decide", "drive", "fork", "interrupt", "models", "ping", "stage",
        "synth", "transport", "wait", "whoami",
    ];
    /// `kj <verb> --help` is refused in a shell that has joined no context.
    const HELP_NEEDS_CONTEXT: &[&str] = &[
        "cache", "council", "decide", "drift", "drive", "fork", "interrupt", "ping", "session",
        "stage", "surface", "synth", "system", "wait", "watch", "xr",
    ];
    /// Not answered by `dispatch` for a privileged joined caller: `synth` runs
    /// in the shell builtin, and `decide` refuses a privileged caller.
    const HELP_ELSEWHERE: &[&str] = &["decide", "synth"];

    fn is_help(result: &KjResult) -> bool {
        matches!(result, KjResult::Ok { ephemeral: true, .. }) && result.message().contains("Usage:")
    }

    #[tokio::test]
    async fn every_verb_answers_bare_and_help() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let ctx = register_context(&d, Some("help-table"), None, kaijutsu_types::PrincipalId::new());
        let mut joined = caller_with_context(ctx);
        joined.privileged = true;
        let unjoined = KjCaller::new(crate::invocation::Invocation::new(
            kaijutsu_types::PrincipalId::new(), None, kaijutsu_types::SessionId::new(),
        ));

        let mut wrong = Vec::new();
        for verb in kj_command().get_subcommands().map(|sub| sub.get_name().to_string()) {
            let name = verb.as_str();
            let bare = vec![verb.clone()];
            let help = vec![verb.clone(), "--help".to_string()];

            if !HELP_ELSEWHERE.contains(&name) && !is_help(&d.dispatch(&help, &joined).await) {
                wrong.push(format!("joined `kj {name} --help` printed no help"));
            }
            if !BARE_ACTS.contains(&name) && !is_help(&d.dispatch(&bare, &joined).await) {
                wrong.push(format!("joined bare `kj {name}` printed no help"));
            }
            let answered = is_help(&d.dispatch(&help, &unjoined).await);
            if answered == HELP_NEEDS_CONTEXT.contains(&name) {
                wrong.push(format!("unjoined `kj {name} --help`: help printed = {answered}"));
            }
            if !BARE_ACTS.contains(&name) && !HELP_NEEDS_CONTEXT.contains(&name)
                && !is_help(&d.dispatch(&bare, &unjoined).await)
            {
                wrong.push(format!("unjoined bare `kj {name}` printed no help"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }
}
