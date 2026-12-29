//! Run-control (rc) lifecycle dispatch.
//!
//! Runs at create, fork, attach, drift, tick, rotate, submit, and archive.
//! Scripts under `/config/rc/<rc_dir>/<verb>/[S]XX-name.kai` run in lexical
//! order, where `rc_dir` is the directory the context's performer names
//! (`characters.rc_dir`). A context with no performer runs none.
//! Other files are data. Scripts use the shared runtime constructor
//! with rc authority and `TimeoutPolicy::rc_script_timeout`.
//!
//! ## Failure semantics
//!
//! Scripts run after the context is committed. A script failure inserts a
//! `BlockKind::Error` block into the new context with rc path, sort key,
//! exit code, and captured stderr/stdout. Subsequent scripts continue
//! to run — the new context is "alive but degraded," matching SysV
//! init.d. No rollback. The error block is non-ephemeral so the LLM sees
//! it on next hydrate.
//!
//! ## Recursion guard
//!
//! `KjCaller.rc_depth` is bumped before each rc-driven invocation (via
//! the `KJ_RC_DEPTH` overlay var, read by `KjBuiltin` when constructing
//! its caller). When depth exceeds `MAX_RC_DEPTH`, the script is skipped
//! and an error block is inserted in its place.
//!

use crate::runtime::context_shell::{ShellCwd, ShellIdentity, ShellPolicy};
use crate::runtime::admission::ContextAdmission;
use crate::runtime::embedded_kaish::EmbeddedKaish;
use std::collections::HashMap;
use crate::runtime::synthesis::NoopBlockSource;
use tokio_util::sync::CancellationToken;

use approval_ledger::rc_runs;
use approval_ledger::types::RcOutcome;
use kaijutsu_types::paths;
use kaijutsu_types::{
    BlockId, BlockKind, ContentType, ContextId, DriftKind, ForkKind, PrincipalId, Role, Status,
};

use crate::kj::{KjCaller, KjDispatcher};

pub(crate) mod plan;
pub(crate) mod settlement;
use settlement::ScriptExecution;

mod script_path;
pub(crate) use script_path::{script_alias, script_key};
pub mod rc_toml;
pub use script_path::{RcPathParts, is_rc_script_filename, parse_rc_path};

/// Authority to construct the lifecycle control-plane shell.
///
/// The private field keeps ordinary execution callers from selecting rc policy.
///
/// ```compile_fail
/// use kaijutsu_kernel::rc::RcAuthority;
/// let authority = RcAuthority { _private: () };
/// ```
pub struct RcAuthority {
    _private: (),
}

#[cfg(test)]
impl RcAuthority {
    pub(crate) fn for_test() -> Self { Self { _private: () } }
}

/// One rc script resolved from the `/config/rc` file tree for a single
/// lifecycle run. Bodies are read through the VFS before execution starts.
pub(crate) struct RcScript {
    pub path: String,
    pub content: String,
}

/// Per-drift metadata surfaced to rc scripts via `KJ_DRIFT_INFO`. Built by
/// drift call sites and carried by [`RcInvocation`].
#[derive(Clone, Debug)]
pub struct DriftInfo {
    pub kind: DriftKind,
    pub source_ctx: ContextId,
    pub target_ctx: ContextId,
    pub source_model: Option<String>,
}

/// The facts a chat submit hands its rc scripts. See docs/writing.md,
/// "The submit verb".
#[derive(Clone, Debug)]
pub struct SubmitInfo {
    /// The user block the draft became.
    pub input_block: BlockId,
    /// The newest block the client had shown when the player submitted, if it said.
    pub edge_block: Option<BlockId>,
    /// Characters of `edge_block` shown, if it was still streaming.
    pub edge_shown: Option<u64>,
    /// The newest durable block in the log before `input_block`, if any.
    pub log_tail: Option<BlockId>,
    /// Whether a model turn was running when the submit arrived.
    pub turn_live: bool,
}

impl SubmitInfo {
    /// The script environment: KJ_INPUT_BLOCK, KJ_EDGE_BLOCK, KJ_EDGE_SHOWN,
    /// KJ_LOG_TAIL (each a block key via `BlockId::to_key`, "" when absent),
    /// KJ_TURN_LIVE ("true"/"false"). Every name is always set so a script
    /// can test emptiness without guarding definedness.
    pub fn vars(&self) -> HashMap<String, String> {
        let mut vars = HashMap::new();
        vars.insert("KJ_INPUT_BLOCK".to_string(), self.input_block.to_key());
        vars.insert(
            "KJ_EDGE_BLOCK".to_string(),
            self.edge_block.map(|b| b.to_key()).unwrap_or_default(),
        );
        vars.insert(
            "KJ_EDGE_SHOWN".to_string(),
            self.edge_shown.map(|n| n.to_string()).unwrap_or_default(),
        );
        vars.insert(
            "KJ_LOG_TAIL".to_string(),
            self.log_tail.map(|b| b.to_key()).unwrap_or_default(),
        );
        vars.insert("KJ_TURN_LIVE".to_string(), self.turn_live.to_string());
        vars
    }
}

/// Hard cap on rc-driven recursion depth. A script that hits this limit
/// produces an error block and is skipped — its lifecycle does NOT run.
pub const MAX_RC_DEPTH: u8 = 4;

pub const VERB_CREATE: &str = "create";
pub const VERB_FORK: &str = "fork";
pub const VERB_ATTACH: &str = "attach";
pub const VERB_DRIFT: &str = "drift";
/// The beat verb: fired by the kernel beat scheduler on a context's coarse OODA
/// cadence (e.g. every N bars for a musician). Its scripts are the per-beat work
/// hook — typically `kj drive` to request the next OODA turn. Materialized the
/// same throwaway-kaish way the other verbs are; no new runtime.
pub const VERB_TICK: &str = "tick";
/// The page-turn verb: fired by the beat scheduler when a context hits its rotate
/// horizon (`phrase % rotate_every == 0`). The scheduler has ALREADY detached the
/// context synchronously, so the rotate scripts (`kj context rotate`) run
/// race-free: the successor's `create` rc attaches it to the same track
/// (`docs/musician.md`).
pub const VERB_ROTATE: &str = "rotate";
/// The submit verb: fired by the server after a chat submit has promoted the
/// player's draft to a durable user block. Scripts see the submit facts as
/// `KJ_*` variables ([`SubmitInfo::vars`]). Turn startup awaits script execution
/// and settlement before starting provider work.
pub const VERB_SUBMIT: &str = "submit";

/// The archive verb: fired before a context is archived, while it still
/// admits work, so scripts can write a summary into it or archive the
/// contexts it owns (a coder archives its judge shadows). A failing script
/// is recorded and the archive still commits.
pub const VERB_ARCHIVE: &str = "archive";

/// The done verb: fired by the kernel after an autonomous turn ends, whether
/// the model called `done` or the turn stopped another way. Scripts see how it
/// ended as `KJ_DONE_*` variables ([`DoneInfo::vars`]) and typically tell the
/// context's supervisor. A turn a person prompted and a cancelled turn fire
/// nothing. The context stays live, so the supervisor may drive it again.
pub const VERB_DONE: &str = "done";

/// Canonical verbs shared by lifecycle dispatch and script path validation.
pub const RC_VERBS: &[&str] = &[
    VERB_CREATE,
    VERB_FORK,
    VERB_ATTACH,
    VERB_DRIFT,
    VERB_TICK,
    VERB_ROTATE,
    VERB_SUBMIT,
    VERB_ARCHIVE,
    VERB_DONE,
];

/// What the model said when it called `done`: one of `done`, `blocked`,
/// `gave_up`, `refused`, and its free-form feedback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoneReport {
    pub status: String,
    pub feedback: String,
}

/// How an autonomous turn ended, as the `done` verb's scripts see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoneInfo {
    pub turn_id: kaijutsu_types::TurnId,
    /// The model's reported status, else `ended`, `max_tokens`,
    /// `max_iterations`, `declined`, or `failed`.
    pub status: String,
    /// The model's feedback, or the failure's message; empty otherwise.
    pub feedback: String,
    pub output_block: Option<BlockId>,
}

impl DoneInfo {
    /// The facts for a turn's last event, or `None` when the verb should not
    /// fire: a turn a person prompted, and a cancelled turn. A rotation's
    /// signoff report is the exception ([`Self::from_signoff`]).
    ///
    /// `refused` says the provider declined the turn's request: it reports
    /// `declined` with no feedback, so the provider's words stay out of the
    /// context that hears of it.
    pub fn from_ending(
        event: &crate::flows::TurnFlow,
        origin: crate::flows::TurnOrigin,
        report: Option<DoneReport>,
        refused: bool,
    ) -> Option<Self> {
        use crate::flows::{TurnFlow, TurnOrigin, TurnStopReason};
        if origin != TurnOrigin::Autonomous {
            return None;
        }
        match event {
            TurnFlow::Completed { turn_id, output_block_id, reason, .. } => {
                let (status, feedback) = match (report, reason) {
                    (_, TurnStopReason::Cancelled { .. }) => return None,
                    (Some(report), _) => (report.status, report.feedback),
                    (None, TurnStopReason::EndTurn) => ("ended".to_string(), String::new()),
                    (None, TurnStopReason::MaxTokens) => ("max_tokens".to_string(), String::new()),
                    (None, TurnStopReason::MaxIterations) => ("max_iterations".to_string(), String::new()),
                };
                Some(Self { turn_id: *turn_id, status, feedback, output_block: *output_block_id })
            }
            TurnFlow::Failed { turn_id, .. } if refused => Some(Self {
                turn_id: *turn_id, status: "declined".to_string(), feedback: String::new(), output_block: None,
            }),
            TurnFlow::Failed { turn_id, error, .. } => Some(Self {
                turn_id: *turn_id, status: "failed".to_string(), feedback: error.to_string(), output_block: None,
            }),
            _ => None,
        }
    }

    /// The report of a rotation's signoff call.
    ///
    /// `done` in that call is the leaving context's last word to its supervisor, so
    /// its verb runs even in a turn a person prompted — the one case
    /// [`Self::from_ending`] suppresses. Otherwise the mapping is the same: a
    /// report with an `EndTurn` ending, and nothing for a cancelled turn.
    pub fn from_signoff(event: &crate::flows::TurnFlow, report: DoneReport) -> Option<Self> {
        Self::from_ending(event, crate::flows::TurnOrigin::Autonomous, Some(report), false)
    }

    /// The script environment: KJ_DONE_STATUS, KJ_DONE_FEEDBACK, KJ_TURN_ID,
    /// KJ_OUTPUT_BLOCK (a block key, "" when the turn left no output). Every
    /// name is always set.
    pub fn vars(&self) -> HashMap<String, String> {
        HashMap::from([
            ("KJ_DONE_STATUS".to_string(), self.status.clone()),
            ("KJ_DONE_FEEDBACK".to_string(), self.feedback.clone()),
            ("KJ_TURN_ID".to_string(), self.turn_id.to_string()),
            ("KJ_OUTPUT_BLOCK".to_string(), self.output_block.map(|b| b.to_key()).unwrap_or_default()),
        ])
    }
}

fn verb_is_wired(verb: &str) -> bool {
    RC_VERBS.contains(&verb)
}

/// The words that open the error of a create lifecycle refused for
/// [`ExpectedCreate`], and of `kj context create` refused before any write.
pub(crate) const STALE_TEMPLATE: &str = "stale template";

/// What a caller reviewed about a `create` lifecycle before asking for it: the
/// performer, its rc directory, and the `(script file name, sha256 of its
/// content)` list that directory held. The lifecycle checks the scripts it
/// loaded against this before it runs any of them, so a script added, removed
/// or edited after the review runs nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExpectedCreate {
    pub performer: PrincipalId,
    pub rc_dir: String,
    pub scripts: Vec<(String, String)>,
}

/// Facts captured for one lifecycle run. Extra variables are scoped to this run.
pub struct RcInvocation<'a> {
    pub verb: &'a str,
    /// Proof that the lifecycle trigger was accepted while the context was live.
    pub admission: &'a ContextAdmission,
    pub parent: Option<ContextId>,
    pub fork_kind: Option<ForkKind>,
    pub drift: Option<DriftInfo>,
    pub vars: HashMap<String, String>,
    /// Signals active execution and stops discovery or later scripts.
    pub cancel: CancellationToken,
}

impl<'a> RcInvocation<'a> {
    pub fn new(
        verb: &'a str,
        admission: &'a ContextAdmission,
        owner: &CancellationToken,
    ) -> Self {
        Self {
            verb,
            admission,
            parent: None,
            fork_kind: None,
            drift: None,
            vars: HashMap::new(),
            cancel: owner.child_token(),
        }
    }
}

/// The rc directory a context performed by `sheet` runs: the character's
/// `rc_dir`. A character with none, or an empty one, is an error that names
/// the fix.
pub(crate) fn performer_rc_dir(sheet: &crate::kernel_db::CharacterRow) -> Result<String, String> {
    sheet.rc_dir.clone().filter(|dir| !dir.is_empty()).ok_or_else(|| format!(
        "{name} names no rc directory, so a context it performs cannot run its lifecycle; \
         `kj character set '{name}' --rc '<dir>'` names one",
        name = sheet.name,
    ))
}

/// The rc directory a context's lifecycle runs and the character it runs
/// for ([`performer_rc_dir`]), or `None` for a context with no performer. A
/// performer with no sheet is an error.
pub(crate) fn lifecycle_dir(
    db: &crate::kernel_db::KernelDb,
    row: &crate::kernel_db::ContextRow,
) -> Result<Option<(String, String)>, String> {
    let Some(performer) = row.performer else { return Ok(None) };
    let sheet = match db.get_character(performer) {
        Ok(Some(sheet)) => sheet,
        Ok(None) => return Err(format!(
            "rc lifecycle: context {} is performed by {}, which has no character sheet, so no rc directory can run",
            row.context_id.short(), performer.short()
        )),
        Err(e) => return Err(format!("rc lifecycle: {e}")),
    };
    let dir = performer_rc_dir(&sheet)
        .map_err(|e| format!("rc lifecycle for context {}: {e}", row.context_id.short()))?;
    Ok(Some((dir, sheet.name)))
}

/// Run the performer's rc scripts after the triggering state change is committed.
/// Script failures are recorded and later scripts continue. Cancellation stops
/// the lifecycle after active execution cleans up. Invalid verbs, unavailable
/// context state, and discovery or settlement failures return an error.
#[tracing::instrument(
    skip(dispatcher, invocation, caller),
    fields(verb = %invocation.verb, ctx = %invocation.admission.context().short(), rc_depth = caller.inv.rc_depth),
)]
pub async fn run(
    dispatcher: &KjDispatcher,
    invocation: RcInvocation<'_>,
    caller: &KjCaller,
) -> Result<(), String> {
    run_expecting(dispatcher, invocation, caller, None).await
}

#[cfg(test)]
tokio::task_local! {
    /// Marks the currently executing `rc::run_expecting` task so tests can
    /// prove nested RC runs trampoline onto a fresh top-level task instead of
    /// recursing inline inside the parent future.
    static RC_TASK_DEPTH: u8;
}

#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct RcProbe {
    pub context_id: ContextId,
    pub caller_rc_depth: u8,
    pub saw_parent_task_local: Option<u8>,
    pub caller_principal: PrincipalId,
    pub caller_actor: PrincipalId,
    pub caller_reviewer: Option<PrincipalId>,
    pub caller_context: Option<ContextId>,
    pub caller_session: kaijutsu_types::SessionId,
    pub caller_privileged: bool,
    pub caller_confirmed: bool,
    pub caller_trace: crate::invocation::TraceContext,
    pub caller_tool_call: Option<BlockId>,
}

#[cfg(test)]
fn rc_probes() -> &'static parking_lot::Mutex<Vec<RcProbe>> {
    static PROBES: std::sync::OnceLock<parking_lot::Mutex<Vec<RcProbe>>> = std::sync::OnceLock::new();
    PROBES.get_or_init(|| parking_lot::Mutex::new(Vec::new()))
}

#[cfg(test)]
pub(crate) fn take_rc_probes_for_session(session: kaijutsu_types::SessionId) -> Vec<RcProbe> {
    let mut all = rc_probes().lock();
    let mut matched = Vec::new();
    let mut i = 0;
    while i < all.len() {
        if all[i].caller_session == session {
            matched.push(all.swap_remove(i));
        } else {
            i += 1;
        }
    }
    matched.sort_by_key(|probe| probe.caller_rc_depth);
    matched
}

/// [`run`] for a lifecycle someone reviewed: with `expect`, no script runs
/// unless the performer, the rc directory and the scripts loaded are exactly
/// the reviewed ones ([`ExpectedCreate`]).
///
/// Nested RC invocations (`caller.inv.rc_depth >= 1`) trampoline onto a fresh
/// top-level `Burst` task via [`crate::runtime::rc_lifecycle::run_trampolined`]
/// instead of recursing inline on the parent `LocalSet` stack, preserving the
/// invoking `KjCaller`, linked `child_token()` cancellation, drop cleanup, and
/// `MAX_RC_DEPTH`.
#[tracing::instrument(
    skip(dispatcher, invocation, caller, expect),
    fields(verb = %invocation.verb, ctx = %invocation.admission.context().short(), rc_depth = caller.inv.rc_depth),
)]
pub(crate) async fn run_expecting(
    dispatcher: &KjDispatcher,
    invocation: RcInvocation<'_>,
    caller: &KjCaller,
    expect: Option<&ExpectedCreate>,
) -> Result<(), String> {
    if caller.inv.rc_depth >= 1 {
        let dispatcher_arc = dispatcher.self_arc().ok_or_else(|| {
            format!(
                "rc lifecycle {}: cannot trampoline nested run at rc_depth={} (dispatcher self_arc is not set)",
                invocation.verb, caller.inv.rc_depth
            )
        })?;
        let owned = crate::runtime::rc_lifecycle::OwnedRcInvocation {
            verb: invocation.verb.to_string(),
            admission: invocation.admission.share(),
            parent: invocation.parent,
            fork_kind: invocation.fork_kind,
            drift: invocation.drift,
            vars: invocation.vars,
            expect: expect.cloned(),
            cancel: invocation.cancel,
        };
        return crate::runtime::rc_lifecycle::run_trampolined(
            dispatcher_arc,
            owned,
            caller.clone(),
        )
        .await;
    }
    run_expecting_local(dispatcher, invocation, caller, expect).await
}

/// Run an RC lifecycle on the current task (called directly at `rc_depth == 0`,
/// and as the fresh top-level `Burst` task entry point for trampolined nested
/// runs).
pub(crate) async fn run_expecting_local(
    dispatcher: &KjDispatcher,
    invocation: RcInvocation<'_>,
    caller: &KjCaller,
    expect: Option<&ExpectedCreate>,
) -> Result<(), String> {
    #[cfg(test)]
    {
        let saw_parent_task_local = RC_TASK_DEPTH.try_with(|d| *d).ok();
        rc_probes().lock().push(RcProbe {
            context_id: invocation.admission.context(),
            caller_rc_depth: caller.inv.rc_depth,
            saw_parent_task_local,
            caller_principal: caller.inv.principal_id,
            caller_actor: caller.inv.actor_id,
            caller_reviewer: caller.inv.reviewer_id,
            caller_context: caller.inv.context_id,
            caller_session: caller.inv.session_id,
            caller_privileged: caller.privileged,
            caller_confirmed: caller.confirmed,
            caller_trace: caller.inv.trace.clone(),
            caller_tool_call: caller.inv.tool_call,
        });
        return RC_TASK_DEPTH
            .scope(caller.inv.rc_depth, run_expecting_inner(dispatcher, invocation, caller, expect))
            .await;
    }
    #[cfg(not(test))]
    {
        run_expecting_inner(dispatcher, invocation, caller, expect).await
    }
}

async fn run_expecting_inner(
    dispatcher: &KjDispatcher,
    invocation: RcInvocation<'_>,
    caller: &KjCaller,
    expect: Option<&ExpectedCreate>,
) -> Result<(), String> {
    let mut invocation = invocation;
    let verb = invocation.verb;
    let new_id = invocation.admission.context();
    if !verb_is_wired(verb) {
        return Err(format!("rc lifecycle: unknown verb '{verb}'; expected {}", RC_VERBS.join(", ")));
    }

    dispatcher.kernel().rc_settlements().retry_pending()?;

    // An internal actor's contexts run no rc verb, whatever its character
    // row names for an rc directory: the assist context is made and driven
    // by `console_assist` alone.
    if dispatcher.kernel_db().lock().context_performed_by_internal_actor(new_id)
        .map_err(|e| format!("rc lifecycle: {e}"))?
    {
        tracing::debug!(context = %new_id, verb, "rc lifecycle skipped for a console assist context");
        return Ok(());
    }

    // Lifecycle diagnostics belong to the context creator. Commands inside
    // scripts author their blocks as the invoking performer.
    let (resolved, owner) = {
        let db = dispatcher.kernel_db().lock();
        // Every lifecycle of a client-driven context, a rebind included,
        // tells its scripts so. Information only: grants follow the stored
        // placement (`kj binding profile`).
        match db.context_placement(new_id) {
            Ok(crate::kernel_db::ContextPlacement::Client) => {
                invocation.vars.insert("KJ_PLACEMENT".to_string(), "session".to_string());
            }
            Ok(crate::kernel_db::ContextPlacement::Kernel) => {}
            Err(e) => return Err(format!("rc lifecycle: {e}")),
        }
        match db.get_context(new_id) {
            Ok(Some(row)) => (lifecycle_dir(&db, &row), row.created_by),
            Ok(None) => {
                return Err(format!(
                    "rc lifecycle: context {} not found",
                    new_id.short()
                ));
            }
            Err(e) => return Err(format!("rc lifecycle: {e}")),
        }
    };

    // The run records the directory that runs; a context with no performer,
    // or one whose directory cannot be resolved, records none.
    let recorded_dir = match &resolved {
        Ok(Some((dir, _))) => dir.as_str(),
        Ok(None) | Err(_) => "",
    };
    let run_id = {
        let db = dispatcher.kernel_db().lock();
        rc_runs::start_run(db.conn_for_ledger(), new_id.as_bytes(), recorded_dir, verb)
            .map_err(|error| format!("rc lifecycle {verb}: could not record admission: {error}"))?
    };
    let mut guard = RunGuard::new(dispatcher, run_id.clone());
    let result = run_lifecycle(dispatcher, &invocation, caller, resolved, owner, &run_id, expect).await;
    let outcome = result.as_ref().copied().unwrap_or(RcOutcome::Failed);
    let settled = guard.finish(outcome);
    match (result, settled) {
        (Ok(_), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(settlement)) => Err(format!("{error}; {settlement}")),
    }
}

/// Record a failure that happened before any script ran as an Error block in
/// the context, then return it. The ordinary script path ensures the
/// in-memory document later, so this creates it, and the diagnostic survives
/// context creation and makes `rebind` actionable instead of disappearing
/// into tracing.
fn fail_before_scripts(
    dispatcher: &KjDispatcher,
    new_id: ContextId,
    rc_path: &str,
    error: String,
    owner: PrincipalId,
) -> Result<RcOutcome, String> {
    match dispatcher
        .block_store()
        .create_document(new_id, kaijutsu_types::DocKind::Conversation, None)
    {
        Ok(()) | Err(crate::block_store::BlockStoreError::DocumentAlreadyExists(_)) => {
            insert_rc_failure_block(dispatcher, new_id, rc_path, "load", None, error.clone(), owner)?;
            Err(error)
        }
        Err(document_error) => Err(format!(
            "{error}; could not create the document for its diagnostic: {document_error}"
        )),
    }
}

async fn run_lifecycle(
    dispatcher: &KjDispatcher,
    invocation: &RcInvocation<'_>,
    caller: &KjCaller,
    resolved: Result<Option<(String, String)>, String>,
    owner: PrincipalId,
    run_id: &str,
    expect: Option<&ExpectedCreate>,
) -> Result<RcOutcome, String> {
    let verb = invocation.verb;
    let new_id = invocation.admission.context();
    if invocation.cancel.is_cancelled() {
        return Err(format!("rc lifecycle {verb} cancelled before script discovery"));
    }

    let (rc_dir, character) = match resolved {
        Ok(Some(found)) => found,
        // No performer: no scripts, recorded as an empty bucket is.
        Ok(None) => {
            let db = dispatcher.kernel_db().lock();
            rc_runs::set_run_script_count(db.conn_for_ledger(), run_id, 0)
                .map_err(|error| format!("rc lifecycle {verb}: could not record script count: {error}"))?;
            return Ok(RcOutcome::Ok);
        }
        Err(e) => return fail_before_scripts(dispatcher, new_id, paths::RC_ROOT, e, owner),
    };
    let rc_dir = rc_dir.as_str();

    let scripts = match tokio::select! {
        biased;
        _ = invocation.cancel.cancelled() => {
            return Err(format!("rc lifecycle {verb} cancelled during script discovery"));
        }
        scripts = load_scripts(dispatcher.kernel().vfs(), rc_dir, verb) => scripts,
    } {
        Ok(s) => s,
        Err(e) => return fail_before_scripts(dispatcher, new_id, &paths::rc_dir(rc_dir, verb), e, owner),
    };

    // The scripts compared here are the bytes that run below: this check and
    // the loop that runs them share one loaded list.
    if let Some(expected) = expect {
        let performer = dispatcher.kernel_db().lock().get_context(new_id)
            .map_err(|e| format!("rc lifecycle: {e}"))?.and_then(|row| row.performer);
        let loaded = script_pin(&scripts);
        let stale = if performer != Some(expected.performer) {
            Some("the context's performer is not the one reviewed".to_string())
        } else if rc_dir != expected.rc_dir {
            Some(format!("the performer's rc directory is '{rc_dir}', reviewed as '{}'", expected.rc_dir))
        } else if loaded != expected.scripts {
            Some(format!("the scripts in '{rc_dir}/create' differ from the ones reviewed"))
        } else {
            None
        };
        if let Some(why) = stale {
            return fail_before_scripts(
                dispatcher, new_id, &paths::rc_dir(rc_dir, verb),
                format!("{STALE_TEMPLATE}: {why}; no create script ran"), owner,
            );
        }
    }

    // The count records the snapshotted source set before execution. Readers
    // compare it with begun script rows to distinguish an early stop from a
    // completed lifecycle whose scripts returned nonzero exits.
    {
        let db = dispatcher.kernel_db().lock();
        rc_runs::set_run_script_count(db.conn_for_ledger(), run_id, scripts.len())
            .map_err(|error| format!("rc lifecycle {verb}: could not record script count: {error}"))?;
    }

    if invocation.cancel.is_cancelled() {
        return Err(format!("rc lifecycle {verb} cancelled after script discovery"));
    }

    if scripts.is_empty() {
        return Ok(RcOutcome::Ok);
    }

    // The BlockStore document for this context may not exist yet —
    // context_create commits the KernelDb document but doesn't seed
    // the in-memory BlockStore (LLM stream / RPC handler creates it
    // lazily on first block). rc scripts insert blocks, so we
    // must ensure the BlockStore doc exists.
    match dispatcher
        .block_store()
        .create_document(new_id, kaijutsu_types::DocKind::Conversation, None)
    {
        Ok(()) => {}
        Err(crate::block_store::BlockStoreError::DocumentAlreadyExists(_)) => {}
        Err(e) => return Err(format!("rc lifecycle: could not prepare the context document: {e}")),
    }

    if caller.inv.rc_depth >= MAX_RC_DEPTH {
        insert_rc_failure_block(
            dispatcher,
            new_id,
            "<recursion-guard>",
            "S00",
            None,
            format!(
                "rc depth limit exceeded ({} >= {}); refusing to run {}/* scripts",
                caller.inv.rc_depth,
                MAX_RC_DEPTH,
                paths::rc_dir(rc_dir, verb)
            ),
            owner,
        )?;
        // The recursion guard already inserted a failure block and ran
        // NO scripts — that is a failed run, not a no-op.
        return Ok(RcOutcome::Failed);
    }

    let mut any_script_failed = false;

    for script in &scripts {
        if invocation.cancel.is_cancelled() {
            return Err(format!(
                "rc lifecycle {verb} cancelled before {}",
                script.path
            ));
        }
        let script_started_at = now_millis();
        let seq = {
            let db = dispatcher.kernel_db().lock();
            rc_runs::begin_run_script(db.conn_for_ledger(), run_id, &script.path, &script.content, script_started_at)
                .map_err(|error| format!("rc lifecycle {verb}: could not record {} before execution: {error}", script.path))?
        };
        let ctx_id = invocation.admission.context();
        let settlements = dispatcher.kernel().rc_settlements();
        settlements.clear_active_skip(ctx_id);
        let mut result = run_kai_script(dispatcher, invocation, rc_dir, &character, script, caller, owner).await;
        if let Some(_reason) = settlements.take_active_skip(ctx_id)
            && !result.failed()
            && let settlement::ScriptExecution::Completed { result: exec, .. } = &mut result
        {
            exec.code = settlement::RC_EXIT_SKIP;
            exec.original_code = None;
        }
        let cancelled = result.cancelled();
        any_script_failed |= result.failed();
        settlements.retain_and_project(run_id, seq, result)?;
        if cancelled {
            return Err(format!("rc lifecycle {verb} cancelled while running {}", script.path));
        }
        if invocation.cancel.is_cancelled() {
            return Err(format!("rc lifecycle {verb} cancelled after {}", script.path));
        }
    }

    // Ordinary script failures do not stop later scripts. Settlement faults do.
    Ok(if any_script_failed { RcOutcome::Failed } else { RcOutcome::Ok })
}

/// Load the rc scripts for `(rc_dir, verb)` from the `/config/rc`
/// file tree, ordered lexically by filename (which is exactly
/// `(sort_key, name)` order). A missing directory means "no scripts for
/// this verb" — the common case — and returns empty, not an error. A
/// read failure on a present file returns an error; it cannot mean an empty
/// lifecycle.
async fn load_scripts(
    vfs: &crate::vfs::MountTable,
    rc_dir: &str,
    verb: &str,
) -> Result<Vec<RcScript>, String> {
    use crate::vfs::{VfsError, VfsOps};

    let dir = paths::rc_dir(rc_dir, verb);
    let entries = match vfs.readdir(std::path::Path::new(&dir)).await {
        Ok(e) => e,
        // Directory absent → no scripts for this (rc_dir, verb).
        Err(VfsError::NotFound(_)) | Err(VfsError::NoMountPoint(_)) => {
            return Ok(Vec::new());
        }
        Err(e) => return Err(format!("rc lifecycle: readdir {dir}: {e}")),
    };

    // Include symlinks alongside regular files: an init.d-style link
    // (`coder/create/S10-binding.kai → lib/create/binding.kai`) composes a
    // shared script into this verb directory. The link name governs ordering;
    // read_all follows the link to capture the executable body.
    let candidates = entries
        .into_iter()
        .filter(|e| e.kind.is_file() || e.kind.is_symlink())
        .map(|e| e.name)
        .filter(|n| n.ends_with(".kai"));

    // Reject invalid executable names before running anything. Other files,
    // including Markdown, are ordinary data and are not read by discovery.
    let mut names: Vec<String> = Vec::new();
    for name in candidates {
        if !is_rc_script_filename(&name) {
            return Err(format!(
                "rc lifecycle: {dir}/{name} is not a valid rc script name; \
                 expected [S]XX-name.kai — use another extension for data"
            ));
        }
        names.push(name);
    }
    names.sort_by(|a, b| script_key(a).cmp(script_key(b)).then(a.cmp(b)));
    for pair in names.windows(2) {
        if script_key(&pair[0]) == script_key(&pair[1]) {
            return Err(format!("rc lifecycle: duplicate script aliases in {dir}: {} and {}", pair[0], pair[1]));
        }
    }

    let mut scripts = Vec::with_capacity(names.len());
    for name in names {
        let path = paths::rc_script_path(rc_dir, verb, &name);
        // Read straight through the VFS to the host rc tree (no
        // FileDocumentCache mirror). Any read failure on a file we just enumerated is
        // corruption — boot WITHOUT the stance is worse than failing loud
        // (stance = the model's ethical posture), so this stays fatal.
        let bytes = match vfs.read_all(std::path::Path::new(&path)).await {
            Ok(b) => b,
            Err(e) => return Err(format!("rc lifecycle: read {path}: {e}")),
        };
        let content = String::from_utf8(bytes)
            .map_err(|e| format!("rc lifecycle: read {path}: not valid UTF-8: {e}"))?;
        scripts.push(RcScript {
            path,
            content,
        });
    }
    Ok(scripts)
}

/// `(file name, sha256 of content)` for each loaded script, in run order.
fn script_pin(scripts: &[RcScript]) -> Vec<(String, String)> {
    use sha2::{Digest, Sha256};
    scripts.iter().map(|script| (
        script.path.rsplit('/').next().unwrap_or(&script.path).to_string(),
        format!("{:x}", Sha256::digest(script.content.as_bytes())),
    )).collect()
}

/// The create scripts `rc_dir` would run now, as `(file name, sha256)` in run
/// order, read the way the lifecycle reads them ([`load_scripts`]): through
/// the VFS, following links.
pub(crate) async fn create_script_pin(
    vfs: &crate::vfs::MountTable,
    rc_dir: &str,
) -> Result<Vec<(String, String)>, String> {
    Ok(script_pin(&load_scripts(vfs, rc_dir, VERB_CREATE).await?))
}

/// Whether `(rc_dir, "create")`'s rc bucket lists at least one
/// candidate script: an entry that is a file or a symlink whose name ends in
/// `.kai`. This is `load_scripts`' first pass — name-filtering only, before
/// canonical-name validation or content reads — so a bucket holding an
/// invalid script name or a dangling symlink still counts as populated here;
/// that is a discovery failure for `load_scripts` to report against the
/// committed context, not an empty bucket. A missing directory reads as
/// empty, the same as `load_scripts`.
///
/// `kj context create` calls this with the performer's directory before
/// committing a context row: a directory whose `create` bucket is missing or
/// holds no candidate script would bind no loadout and commit the context
/// inert (deny-by-default). Other verbs keep `load_scripts`' "missing
/// directory is zero scripts, not a failure" rule — an empty `attach` or
/// `fork` bucket is a legitimate shape for a directory that has no work to do
/// at that verb.
pub async fn create_bucket_has_candidates(
    dispatcher: &KjDispatcher,
    rc_dir: &str,
) -> Result<bool, String> {
    use crate::vfs::{VfsError, VfsOps};

    let dir = paths::rc_dir(rc_dir, VERB_CREATE);
    let vfs = dispatcher.kernel().vfs();
    let entries = match vfs.readdir(std::path::Path::new(&dir)).await {
        Ok(e) => e,
        Err(VfsError::NotFound(_)) | Err(VfsError::NoMountPoint(_)) => return Ok(false),
        Err(e) => return Err(format!("rc lifecycle: readdir {dir}: {e}")),
    };
    Ok(entries
        .into_iter()
        .any(|e| (e.kind.is_file() || e.kind.is_symlink()) && e.name.ends_with(".kai")))
}

#[allow(clippy::too_many_arguments)]
async fn run_kai_script(
    dispatcher: &KjDispatcher,
    invocation: &RcInvocation<'_>,
    rc_dir: &str,
    character: &str,
    script: &RcScript,
    caller: &KjCaller,
    principal: PrincipalId,
) -> ScriptExecution {
    let new_id = invocation.admission.context();
    let parent_id = invocation.parent;
    let fork_kind = invocation.fork_kind;
    let drift_info = invocation.drift.as_ref();
    let verb = invocation.verb;
    let child_depth = caller.inv.rc_depth + 1;
    let extra_vars = &invocation.vars;

    if invocation.cancel.is_cancelled() {
        return ScriptExecution::NotRun { message: "rc lifecycle cancelled before contextual shell construction".into(), cancelled: true };
    }

    // Each rc script runs in its own single-use context shell — a snapshot of
    // the context's durable state (env + cwd). Scripts evolve durable state
    // only through the explicit `kj context set` channel, so later scripts in
    // the phase see earlier ones' deliberate writes, never their transients.
    // rc uses the bare kj surface (no semantic index): `NoopBlockSource`.
    let kaish = match tokio::select! {
        biased;
        _ = invocation.cancel.cancelled() => {
            return ScriptExecution::NotRun { message: "rc lifecycle cancelled during contextual shell construction".into(), cancelled: true };
        }
        kaish = EmbeddedKaish::for_context(
            dispatcher,
            "rc",
            ShellIdentity {
                requester: principal, performer: caller.inv.actor_id, reviewer: caller.inv.reviewer_id,
                context: new_id, session: caller.inv.session_id,
            },
            ShellPolicy::Rc(RcAuthority { _private: () }), ShellCwd::Context,
            None,
            std::sync::Arc::new(NoopBlockSource),
        ) => kaish,
    } {
        Ok(k) => k,
        Err(e) => return ScriptExecution::NotRun { message: format!("rc lifecycle: kaish init failed: {e}"), cancelled: false },
    };

    let mut vars: HashMap<String, kaish_kernel::ast::Value> = HashMap::new();
    vars.insert(
        "KJ_CONTEXT".into(),
        kaish_kernel::ast::Value::String(new_id.to_hex()),
    );
    vars.insert(
        "KJ_VERB".into(),
        kaish_kernel::ast::Value::String(verb.to_string()),
    );
    vars.insert(
        "KJ_CHARACTER".into(),
        kaish_kernel::ast::Value::String(character.to_string()),
    );
    vars.insert(
        "KJ_RC_DIR".into(),
        kaish_kernel::ast::Value::String(rc_dir.to_string()),
    );
    let mut child = caller.inv.clone();
    child.rc_depth = child_depth;
    // An rc lifecycle runs outside any turn (often on a different context),
    // so never carry the triggering caller's turn into it.
    child.turn = None;
    vars.extend(child.shell_vars());
    if let Some(pid) = parent_id {
        vars.insert(
            "KJ_PARENT_CONTEXT".into(),
            kaish_kernel::ast::Value::String(pid.to_hex()),
        );
    }
    if let Some(fk) = fork_kind {
        let json = serde_json::json!({
            "kind": fk.as_str(),
            "parent": parent_id.map(|p| p.to_hex()),
        });
        vars.insert(
            "KJ_FORK_INFO".into(),
            kaish_kernel::ast::Value::String(json.to_string()),
        );
        // Parent's block count at fork time = the number of blocks
        // copied into the child (for shallow/full forks; for compact
        // forks the child has a summary, so this is the
        // pre-summarization size). rc-on-fork scripts use it to
        // compute `MessageIndex(KJ_PARENT_BLOCK_COUNT - 1)` for the
        // fork-point cache breakpoint without parsing JSON. Captured
        // from the *parent's* BlockStore because the child's count
        // already includes the fork-marker block injected before
        // this rc hook fires (see kj/fork.rs:274).
        if let Some(pid) = parent_id {
            let count = dispatcher
                .block_store()
                .block_snapshots(pid)
                .map(|b| b.len())
                .unwrap_or(0);
            vars.insert(
                "KJ_PARENT_BLOCK_COUNT".into(),
                kaish_kernel::ast::Value::String(count.to_string()),
            );
        }
    }
    if let Some(di) = drift_info {
        let json = serde_json::json!({
            "kind": di.kind.as_str(),
            "source": di.source_ctx.to_hex(),
            "target": di.target_ctx.to_hex(),
            "source_model": di.source_model,
        });
        vars.insert(
            "KJ_DRIFT_INFO".into(),
            kaish_kernel::ast::Value::String(json.to_string()),
        );
    }

    // Invocation overlays include transport and submit facts. Supplied values
    // take precedence over the standard lifecycle variables.
    for (k, v) in extra_vars {
        vars.insert(k.clone(), kaish_kernel::ast::Value::String(v.clone()));
    }

    kaish.set_positional(&script.path, Vec::new()).await;

    if invocation.cancel.is_cancelled() {
        return ScriptExecution::NotRun { message: "rc lifecycle cancelled before script execution".into(), cancelled: true };
    }

    // Apply the kernel's rc timeout independently to each script.
    let timeout = kaish.timeouts().rc_script_timeout;
    let opts = kaish_kernel::ExecuteOptions::new()
        .with_vars(vars)
        .with_cancel_token(invocation.cancel.clone())
        .with_timeout(timeout);
    // Do not select cancellation against this future: kaish owns child cleanup
    // (TERM, grace, KILL) and must finish it before the lifecycle reports done.
    let execution = kaish.execute_with_options(&script.content, opts).await;
    let cancelled = invocation.cancel.is_cancelled();
    match execution {
        Ok(result) => ScriptExecution::Completed { result, cancelled },
        Err(error) => ScriptExecution::Fault { message: format!("rc kaish exec error: {error}"), cancelled },
    }
}

/// Capture script start time before execution rather than at result insertion.
fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Finish only after script results are retained and projected. The kernel keeps
/// ownership of failed settlement writes; dropping execution records abandonment.
struct RunGuard<'a> {
    dispatcher: &'a KjDispatcher,
    run_id: Option<String>,
}

impl<'a> RunGuard<'a> {
    fn new(dispatcher: &'a KjDispatcher, run_id: String) -> Self {
        Self { dispatcher, run_id: Some(run_id) }
    }

    fn finish(&mut self, outcome: RcOutcome) -> Result<(), String> {
        let Some(run_id) = self.run_id.take() else { return Ok(()); };
        self.dispatcher.kernel().rc_settlements().finish_run(&run_id, outcome)
    }
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.finish(RcOutcome::Abandoned) {
            tracing::error!("rc lifecycle abandonment remains unsettled: {error}");
        }
    }
}

fn insert_rc_failure_block(
    dispatcher: &KjDispatcher,
    new_id: ContextId,
    rc_path: &str,
    sort_key: &str,
    exit_code: Option<i32>,
    detail: String,
    principal: PrincipalId,
) -> Result<(), String> {
    // Pre-execution diagnostics have no parent command block. Keep them as
    // plain Error blocks; executed-script results use retained settlement.
    let summary = match exit_code {
        Some(code) => format!(
            "rc {sort_key} exit {code}: {rc_path}\nrc_path: {rc_path}\nsort_key: {sort_key}\nexit_code: {code}\n\n{detail}"
        ),
        None => format!(
            "rc {sort_key} failed: {rc_path}\nrc_path: {rc_path}\nsort_key: {sort_key}\nexit_code: n/a\n\n{detail}"
        ),
    };
    insert_rc_output_block(
        dispatcher,
        new_id,
        BlockKind::Error,
        summary,
        Status::Error,
        principal,
        rc_path,
        "failure",
    )
}

/// Commit a pre-execution diagnostic and any ANSI provenance together.
#[allow(clippy::too_many_arguments)]
fn insert_rc_output_block(
    dispatcher: &KjDispatcher,
    new_id: ContextId,
    kind: BlockKind,
    summary: String,
    status: Status,
    principal: PrincipalId,
    rc_path: &str,
    what: &str,
) -> Result<(), String> {
    let projection = crate::ansi_ingest::project(summary.as_bytes());
    let content = projection.as_ref().map_or_else(|| summary.clone(), |value| value.text.clone());
    let ansi = projection.as_ref().map(|value| (value.spans.clone(), summary.as_bytes()));
    dispatcher.block_store().append_block_recorded(new_id,
        crate::block_store::RecordedBlockInsert {
            role: Role::System, kind, content, status, content_type: ContentType::Plain,
            author: principal, ansi, shell: None,
        }, |_, _| Ok(())
    ).map(|_| ()).map_err(|error| format!(
        "{summary}\nrc lifecycle: could not retain {what} diagnostic for {rc_path}: {error}"
    ))
}

#[cfg(test)]
mod tests;
