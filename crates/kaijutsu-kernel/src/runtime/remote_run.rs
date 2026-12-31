//! A program of a context bound to a remote workspace: what the kernel sends
//! to its provider, what an ask records of it, and running an approved one
//! there (`docs/shell-envelope.md`).
//!
//! The kernel can hold what it sends: the provider binding, the directory
//! under the workspace root, and the variables. It cannot hold what is on the
//! provider's host, so no script there is pinned.

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

use kaijutsu_types::{ContextId, PrincipalId, WorkspaceId};
use kaijutsu_types::kaishd::{
    DEFAULT_OUTPUT_LIMIT_BYTES, EnvVar, Profile, RunKaishReply, RunKaishRequest, Termination,
};
use kaish_kernel::PlannedStatement;
use tokio_util::sync::CancellationToken;

use super::command_outcome::{CommandExecution, CommandOutcome};
use super::commit_guard::{self, Review};
use crate::execution::{Binding, RunError};
use crate::kernel_db::KernelDb;
use crate::kj::env_snapshot::AskEnvEntry;

/// Names of the `approval_env` rows a bound context's ask records. None is a
/// shell variable name.
const BINDING_ROW: &str = "kj.remote:binding";
const CWD_ROW: &str = "kj.remote:cwd";
const MODE_ROW: &str = "kj.remote:mode";
const ENV_ROW: &str = "kj.remote.env:";
const PROJECT_ROW: &str = "kj.remote:project";

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectEvidence {
    workspace_id: WorkspaceId,
    admitted_revision: i64,
    grant_id: uuid::Uuid,
}

impl From<&crate::kernel_db::ProjectAccess> for ProjectEvidence {
    fn from(access: &crate::kernel_db::ProjectAccess) -> Self {
        Self {
            workspace_id: access.workspace_id,
            admitted_revision: access.admitted_revision,
            grant_id: access.grant_id,
        }
    }
}

/// A project limits what the caller can do with an export. It does not
/// supply a tool grant. Check both before review and again at enqueue.
pub(crate) fn authorize_project_shell(
    db: &KernelDb,
    execution: &crate::execution::Registry,
    context: ContextId,
    actor: PrincipalId,
    read_only: bool,
) -> Result<(), String> {
    use crate::mcp::{Capability, InstanceId, servers::ShellServer};
    let unread = |e| format!("could not check project shell access: {e}");
    let Some(project) = db.project_access(context).map_err(unread)? else { return Ok(()) };
    let pin = project.pinned_export.ok_or("this project has no execution provider; nothing ran")?;
    let (instance, tool) = if read_only {
        (ShellServer::INSTANCE_READONLY, ShellServer::TOOL_READONLY)
    } else {
        (ShellServer::INSTANCE, ShellServer::TOOL)
    };
    let writable = !read_only && pin.accepted_profile == Profile::Exec;
    // Native programs on a writable export can read and write files too.
    let required = if writable { 7 } else { 1 };
    if project.operations & required != required || db.context_holder(context).map_err(unread)? != Some(actor)
        || !db.get_context_binding(context).map_err(unread)?.is_some_and(|binding| {
            binding.allows_tool(&InstanceId::new(instance), tool) && (!writable || binding.allows(&Capability::Exec))
        })
    {
        return Err(format!("project access does not permit this {tool} call; nothing ran"));
    }
    if pin.online(execution).is_none() {
        return Err("the project provider is unavailable or no longer matches its export; nothing ran".into());
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum RemoteRequestMode {
    Background {}, // Reject any timeout field on stored background requests.
    Foreground { timeout_ms: NonZeroU64 },
    GuardedCommit { timeout_ms: NonZeroU64, review: Review },
}

impl RemoteRequestMode {
    pub(crate) fn with_review(self, review: Option<Review>) -> Result<Self, String> {
        match (self, review) {
            (Self::Foreground { timeout_ms }, Some(review)) => Ok(Self::GuardedCommit { timeout_ms, review }),
            (mode, None) => Ok(mode),
            _ => Err("git commit requires a foreground shell call; nothing ran".into()),
        }
    }

    pub(crate) fn review(self) -> Option<Review> {
        match self {
            Self::GuardedCommit { review, .. } => Some(review),
            _ => None,
        }
    }

    /// The provider profile limits filesystem writes and native execution.
    /// A foreground `shell` can still move its own context on a read-only
    /// export. Only `shell_readonly` and background jobs discard the move.
    pub(crate) fn persists_cwd(self, read_only_shell: bool) -> bool {
        !matches!(self, Self::Background {}) && !read_only_shell
    }

    pub(crate) fn recorded(
        rows: &[approval_ledger::types::AskEnvRow],
        max_timeout: Duration,
    ) -> Result<Self, String> {
        let invalid = || "this ask has no valid remote execution mode, so nothing ran. Send the command again.".to_string();
        let mut modes = rows.iter().filter(|row| row.name == MODE_ROW);
        let value = modes.next().and_then(|row| row.value.as_deref()).ok_or_else(invalid)?;
        if modes.next().is_some() {
            return Err(invalid());
        }
        match serde_json::from_str(value).map_err(|_| invalid())? {
            Self::Foreground { timeout_ms } | Self::GuardedCommit { timeout_ms, .. }
                if Duration::from_millis(timeout_ms.get()) > max_timeout => Err(invalid()),
            Self::GuardedCommit { review, .. } if review.fingerprint.validate().is_err() => Err(invalid()),
            mode => Ok(mode),
        }
    }
}

/// What goes to the provider with a program, apart from its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemoteSubmission {
    pub(crate) binding: Binding,
    pub(super) project: Option<crate::kernel_db::ProjectAccess>,
    /// The directory under the workspace root.
    pub(crate) rel_cwd: String,
    /// The context's variables.
    pub(crate) env: BTreeMap<String, String>,
}

impl RemoteSubmission {
    /// What a submission from `context` would send now; `None` for a context
    /// that is not bound.
    pub(crate) fn capture(db: &KernelDb, context: ContextId) -> Result<Option<Self>, String> {
        let unread = |e: crate::kernel_db::KernelDbError| format!("the context's execution binding could not be read: {e}");
        let project = db.project_access(context).map_err(unread)?;
        let Some((binding, rel_cwd)) = db.execution_binding_with_cwd(context).map_err(unread)? else {
            if project.is_some() {
                return Err("this project has no execution provider; nothing ran".into());
            }
            return Ok(None);
        };
        let env = db.get_context_exports(context).map_err(unread)?.into_iter().map(|row| (row.key, row.value)).collect();
        Ok(Some(Self { binding, project, rel_cwd, env }))
    }

    /// The rows an ask keeps: where it runs, and each variable `planned`
    /// names, unset ones included.
    pub(crate) fn rows(&self, planned: &[PlannedStatement], mode: RemoteRequestMode) -> Result<Vec<AskEnvEntry>, String> {
        let binding = serde_json::to_string(&self.binding).map_err(|e| e.to_string())?;
        let mode = serde_json::to_string(&mode).map_err(|e| e.to_string())?;
        let mut rows = vec![
            AskEnvEntry { name: BINDING_ROW.into(), value: Some(binding) },
            AskEnvEntry { name: CWD_ROW.into(), value: Some(self.rel_cwd.clone()) },
            AskEnvEntry { name: MODE_ROW.into(), value: Some(mode) },
        ];
        if let Some(project) = &self.project {
            let value = serde_json::to_string(&ProjectEvidence::from(project)).map_err(|e| e.to_string())?;
            rows.push(AskEnvEntry { name: PROJECT_ROW.into(), value: Some(value) });
        }
        for name in crate::council::evidence::named(planned) {
            rows.push(AskEnvEntry { name: format!("{ENV_ROW}{name}"), value: self.env.get(name).cloned() });
        }
        Ok(rows)
    }

    /// Whether `other` matches what an ask for `planned` pins: the same
    /// execution binding, relative cwd, and values for variables `planned` names.
    pub(crate) fn matches_for(&self, other: &Self, planned: &[PlannedStatement]) -> bool {
        self.binding == other.binding
            && self.project == other.project
            && self.rel_cwd == other.rel_cwd
            && crate::council::evidence::named(planned)
                .into_iter()
                .all(|name| self.env.get(name) == other.env.get(name))
    }

    /// Ordinary operator runs restore recorded inputs. Projects and guarded
    /// commits require the original placement and inputs to still match.
    pub(crate) fn approved(
        now: Option<Self>,
        rows: &[approval_ledger::types::AskEnvRow],
        source: &str,
        max_timeout: Duration,
    ) -> Result<Option<(Self, RemoteRequestMode)>, String> {
        let changed = "the approved workspace, directory or variables no longer match; nothing ran. Send the command again.";
        let mut projects = rows.iter().filter(|row| row.name == PROJECT_ROW);
        let mut bindings = rows.iter().filter(|row| row.name == BINDING_ROW);
        let Some(row) = bindings.next() else {
            return if rows.iter().any(|row| Self::is_row(&row.name)) { Err(changed.into()) } else { Ok(None) };
        };
        let mode = RemoteRequestMode::recorded(rows, max_timeout)?;
        if bindings.next().is_some() {
            return Err("this ask recorded duplicate execution bindings, so nothing ran. Send the command again.".into());
        }
        let recorded: Binding = serde_json::from_str(row.value.as_deref().unwrap_or(""))
            .map_err(|e| format!("the recorded execution binding does not read, so nothing ran: {e}"))?;
        let mut now = now
            .filter(|now| now.binding == recorded)
            .ok_or("the context's execution provider changed since this was approved, so nothing ran. Send the command again.")?;
        let mut cwds = rows.iter().filter(|row| row.name == CWD_ROW);
        let rel_cwd = cwds
            .next()
            .and_then(|row| row.value.as_deref())
            .ok_or("this ask recorded no valid execution directory, so nothing ran. Send the command again.")?;
        if cwds.next().is_some() {
            return Err("this ask recorded duplicate execution directories, so nothing ran. Send the command again.".into());
        }
        if let Some(access) = &now.project {
            let recorded = projects.next().and_then(|row| row.value.as_deref())
                .and_then(|json| serde_json::from_str::<ProjectEvidence>(json).ok());
            if recorded != Some(ProjectEvidence::from(access)) {
                return Err(changed.into());
            }
        }
        if projects.next().is_some() {
            return Err(changed.into());
        }
        if now.project.is_some() || mode.review().is_some() {
            if now.rel_cwd != rel_cwd {
                return Err(changed.into());
            }
            let planned = kaish_kernel::plan_program(source).map_err(|_| changed)?;
            let names = crate::council::evidence::named(&planned);
            let mut pinned = BTreeMap::new();
            for row in rows {
                if let Some(name) = row.name.strip_prefix(ENV_ROW)
                    && pinned.insert(name, row.value.as_ref()).is_some()
                {
                    return Err(changed.into());
                }
            }
            if pinned.len() != names.len() || names.iter().any(|&name| pinned.get(name) != Some(&now.env.get(name))) {
                return Err(changed.into());
            }
            return Ok(Some((now, mode)));
        }
        now.rel_cwd = rel_cwd.to_string();
        for row in rows {
            if let Some(name) = row.name.strip_prefix(ENV_ROW) {
                match &row.value {
                    Some(value) => now.env.insert(name.to_string(), value.clone()),
                    None => now.env.remove(name),
                };
            }
        }
        Ok(Some((now, mode)))
    }

    /// How an ask's description names the variable a row records.
    pub(crate) fn variable(row: &AskEnvEntry) -> Option<String> {
        let name = row.name.strip_prefix(ENV_ROW)?;
        Some(match &row.value {
            Some(value) => format!("{name}={:?}", crate::council::secrets::shown_value(name, value)),
            None => format!("{name} unset"),
        })
    }

    /// Whether an ask's `env` row belongs to a remote run.
    pub(crate) fn is_row(name: &str) -> bool {
        matches!(name, BINDING_ROW | CWD_ROW | MODE_ROW | PROJECT_ROW) || name.starts_with(ENV_ROW)
    }

    /// Admission and enqueue share the database guard. A future waiting for
    /// the daemon holds neither the database nor the registry lock.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn dispatch(
        &self,
        kernel: &crate::Kernel,
        context: ContextId,
        actor: PrincipalId,
        read_only: bool,
        request: RunKaishRequest,
        mode: RemoteRequestMode,
        approved_ask: Option<&str>,
        ready: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<RunKaishReply, RunError> {
        let review = mode.review();
        let planned_commit = if !request.read_only || review.is_some() {
            commit_guard::verified_request(kernel, context, actor, self, &request, review).await
                .map_err(RunError::Unavailable)?
        } else {
            None
        };
        let guarded = match (planned_commit, review) {
            (Some(commit), Some(review)) => Some((commit, review)),
            (None, None) => None,
            _ => return Err(RunError::Unavailable("the command does not match its commit review; nothing ran".into())),
        };
        let planned = self.project.as_ref().filter(|_| guarded.is_none())
            .map(|_| kaish_kernel::plan_program(&request.program));
        let reply: futures::future::BoxFuture<'_, Result<RunKaishReply, RunError>> = {
            let db = kernel.kernel_db().lock();
            let changed = || RunError::Unavailable("execution placement or inputs changed; nothing ran".into());
            if let Some((commit, review)) = guarded {
                let _admission = super::admission::ContextAdmission::acquire(&db, context).map_err(|_| changed())?;
                commit_guard::authorize(kernel, &db, context, actor, self).map_err(RunError::Unavailable)?;
                if let Some(ask) = approved_ask {
                    super::approval_resume::verify_commit_admission(kernel, &db, ask, context, actor, &commit.run.program, mode)
                        .map_err(RunError::Unavailable)?;
                }
                let current = kernel.execution().info_for_binding(&self.binding).ok_or_else(changed)?;
                let expected = match &self.project {
                    Some(project) => {
                        let pin = project.pinned_export.as_ref().ok_or_else(changed)?;
                        (pin.accepted_root.as_str(), pin.accepted_profile)
                    }
                    None => (current.workspace_root.as_str(), Profile::Exec),
                };
                Box::pin(kernel.execution().queue_guarded_commit(
                    &self.binding, commit, Some(expected), review.boot_id, review.fingerprint,
                )?)
            } else {
                let expected = if let Some(planned) = planned {
                    authorize_project_shell(&db, kernel.execution(), context, actor, read_only).map_err(RunError::Unavailable)?;
                    let now = Self::capture(&db, context).map_err(RunError::Unavailable)?.ok_or_else(changed)?;
                    let pin = self.project.as_ref().and_then(|p| p.pinned_export.as_ref()).ok_or_else(changed)?;
                    if !self.matches_for(&now, &planned.map_err(|_| changed())?)
                        || request.read_only != (read_only || pin.accepted_profile == Profile::ReadOnly)
                    {
                        return Err(changed());
                    }
                    Some((pin.accepted_root.as_str(), pin.accepted_profile))
                } else {
                    if db.has_project(context).map_err(|_| changed())?
                        || db.execution_binding(context).map_err(|_| changed())?.as_ref() != Some(&self.binding)
                    {
                        return Err(changed());
                    }
                    None
                };
                Box::pin(kernel.execution().queue_kaish(&self.binding, request, expected)?)
            }
        };
        if let Some(ready) = ready { let _ = ready.send(()); }
        reply.await
    }

    pub(crate) fn request(
        &self,
        op_id: String,
        program: String,
        stdin: Option<String>,
        read_only: bool,
        mode: RemoteRequestMode,
    ) -> RunKaishRequest {
        let (timeout_ms, background) = match mode {
            RemoteRequestMode::Background {} => (0, true),
            RemoteRequestMode::Foreground { timeout_ms } | RemoteRequestMode::GuardedCommit { timeout_ms, .. } => (timeout_ms.get(), false),
        };
        RunKaishRequest {
            op_id,
            workspace: self.binding.workspace.clone(),
            generation: self.binding.generation.clone(),
            cwd: self.rel_cwd.clone(),
            program,
            stdin: stdin.map(String::into_bytes),
            env: self.env.iter().map(|(name, value)| EnvVar { name: name.clone(), value: value.clone() }).collect(),
            timeout_ms,
            output_limit_bytes: DEFAULT_OUTPUT_LIMIT_BYTES,
            read_only,
            background,
        }
    }
}

/// Map a provider reply into the public shell envelope. Shared by direct
/// foreground, direct background, and approved remote runs.
pub(crate) fn reply_to_envelope(
    reply: Result<RunKaishReply, RunError>,
) -> kaijutsu_types::shell_envelope::ShellEnvelope {
    use kaijutsu_types::shell_envelope::{ShellEnvelope, ShellStatus};
    match reply {
        Err(RunError::Unavailable(msg)) => {
            let mut e = ShellEnvelope::new(ShellStatus::Rejected);
            e.error = Some(msg);
            e
        }
        Err(RunError::StreamClosed(msg)) => {
            let mut e = ShellEnvelope::new(ShellStatus::StreamClosed);
            e.error = Some(msg);
            e
        }
        Ok(RunKaishReply::Rejected(rej)) => {
            let mut e = ShellEnvelope::new(ShellStatus::Rejected);
            e.error = Some(rej.message);
            e
        }
        Ok(RunKaishReply::Completed(outcome)) => {
            let status = match outcome.termination {
                Termination::Normal => ShellEnvelope::status_for_exit(outcome.exit_code as i64),
                Termination::TimedOut => ShellStatus::Timeout,
                Termination::Canceled => ShellStatus::Error,
            };
            let mut e = ShellEnvelope::new(status);
            e.exit_code = Some(outcome.exit_code as i64);
            e.stdout = String::from_utf8_lossy(&outcome.stdout).into_owned();
            e.stderr = String::from_utf8_lossy(&outcome.stderr).into_owned();
            e.data = outcome.data_json.as_deref().and_then(|s| serde_json::from_str(s).ok());
            e.content_type = outcome.content_type;
            e.did_spill = Some(outcome.truncated);
            e.elapsed_ms = Some(outcome.duration_us / 1000);
            e
        }
    }
}

/// Persist a remote foreground `cd` only when the context's execution binding
/// and relative cwd are still what the request started from.
pub(crate) fn update_cwd_if_current(
    db: &KernelDb,
    context: ContextId,
    pinned: &RemoteSubmission,
    workspace_root: &str,
    new_rel_cwd: &str,
) -> Option<String> {
    if new_rel_cwd == pinned.rel_cwd {
        return None;
    }
    let current_binding = db.execution_binding(context).ok().flatten();
    let current_rel_cwd = db.execution_rel_cwd(context).ok().flatten().unwrap_or_default();
    if current_binding.as_ref() != Some(&pinned.binding) || current_rel_cwd != pinned.rel_cwd {
        return None;
    }
    if db.set_execution_rel_cwd(context, new_rel_cwd).is_err() {
        return None;
    }
    Some(if new_rel_cwd.is_empty() {
        workspace_root.to_string()
    } else {
        format!("{}/{}", workspace_root.trim_end_matches('/'), new_rel_cwd)
    })
}

/// Run an approved program on its provider and settle `receipt` with what it
/// did. Nothing runs on the kernel's host.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_approved(
    kernel: &Arc<crate::Kernel>,
    receipt: &crate::shell_operations::ShellOperationReceipt,
    submission: &RemoteSubmission,
    program: &str,
    stdin: Option<String>,
    read_only: bool,
    mode: RemoteRequestMode,
    cancel: CancellationToken,
    actor: PrincipalId,
    ready: Option<tokio::sync::oneshot::Sender<()>>,
) -> Result<CommandOutcome, String> {
    let started = std::time::Instant::now();
    let (execution, remote_envelope, cwd) = match kernel.execution().info_for_binding(&submission.binding) {
        None => (
            CommandExecution::Rejected(
                "the execution provider is offline, so nothing ran. Send the command again when it is back.".into(),
            ),
            None,
            None,
        ),
        Some(info) => {
            let effective_read_only = read_only || info.profile == Profile::ReadOnly;
            let op_id = receipt.operation_id.clone();
            let request = submission.request(
                op_id.clone(),
                program.to_string(),
                stdin,
                effective_read_only,
                mode,
            );
            let guarded = mode.review().is_some();
            let cancel_trigger = cancel.clone();
            let exec_for_cancel = kernel.execution_arc();
            let binding_for_cancel = submission.binding.clone();
            let op_id_for_cancel = op_id.clone();
            kernel.shell_operations().attach_remote_cancel(
                &op_id,
                Box::new(move || {
                    cancel_trigger.cancel();
                    if !guarded {
                        tokio::spawn(async move {
                            let _ = exec_for_cancel
                                .cancel(&binding_for_cancel, &op_id_for_cancel)
                                .await;
                        });
                    }
                }),
            );
            let kernel_deadline = match mode {
                RemoteRequestMode::Background {} => Duration::from_secs(1800 + 60),
                RemoteRequestMode::Foreground { timeout_ms } | RemoteRequestMode::GuardedCommit { timeout_ms, .. } => {
                    Duration::from_millis(timeout_ms.get()).saturating_add(Duration::from_secs(60))
                }
            };
            let reply = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    // The dropped guarded dispatch cancels on the reviewed boot.
                    if !guarded {
                        let _ = kernel.execution().cancel(&submission.binding, &op_id).await;
                    }
                    Err(RunError::StreamClosed("canceled by caller".into()))
                }
                timed = tokio::time::timeout(
                    kernel_deadline,
                    async {
                        let ask = receipt.ask_id.as_deref();
                        if mode.review().is_some() && ask.is_none() {
                            return Err(RunError::Unavailable("no original commit approval was recorded; nothing ran".into()));
                        }
                        submission.dispatch(kernel, receipt.context_id, actor, read_only, request, mode, ask, ready).await
                    },
                ) => match timed {
                    Ok(reply) => reply,
                    Err(_) => {
                        if !guarded {
                            let _ = kernel.execution().cancel(&submission.binding, &op_id).await;
                        }
                        Err(RunError::StreamClosed("timed out waiting for execution provider reply".into()))
                    }
                },
            };
            kernel.shell_operations().detach_remote_cancel(&op_id);
            let new_cwd = match &reply {
                Ok(RunKaishReply::Completed(ran)) => Some(ran.cwd.clone()),
                _ => None,
            };
            let execution = match &reply {
                Err(RunError::Unavailable(why)) => CommandExecution::Rejected(why.clone()),
                Err(RunError::StreamClosed(why)) => CommandExecution::Fault(why.clone()),
                Ok(RunKaishReply::Rejected(rejected)) => CommandExecution::Rejected(rejected.message.clone()),
                Ok(RunKaishReply::Completed(ran)) => {
                    let mut exec = kaish_kernel::interpreter::ExecResult::from_output(
                        ran.exit_code as i64,
                        String::from_utf8_lossy(&ran.stdout).into_owned(),
                        String::from_utf8_lossy(&ran.stderr).into_owned(),
                    );
                    exec.data = ran
                        .data_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                        .map(kaish_kernel::ast::Value::Json);
                    exec.content_type = ran.content_type.clone();
                    exec.did_spill = ran.truncated;
                    CommandExecution::Completed(exec)
                }
            };
            let mut env = reply_to_envelope(reply);
            let cwd = if mode.persists_cwd(read_only) && let Some(new_cwd) = new_cwd.as_deref() {
                update_cwd_if_current(
                    &kernel.kernel_db().lock(),
                    receipt.context_id,
                    submission,
                    &info.workspace_root,
                    new_cwd,
                )
            } else {
                None
            };
            env.cwd = cwd.clone();
            (execution, Some(env), cwd)
        }
    };
    let elapsed_ms = remote_envelope
        .as_ref()
        .and_then(|e| e.elapsed_ms)
        .unwrap_or_else(|| started.elapsed().as_millis() as u64);
    let mut outcome = CommandOutcome::new(execution, elapsed_ms);
    outcome.cwd = cwd;
    outcome.remote_envelope = remote_envelope;
    super::command::settle_operation(kernel, receipt, &outcome, None)?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel_db::ContextRow;
    use kaijutsu_types::{ContextState, PrincipalId};

    #[test]
    fn capture_filters_reserved_shell_vars() {
        let db = KernelDb::temporary().unwrap();
        let ws = db.get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let ctx = ContextId::new();
        db.insert_document(&crate::kernel_db::DocumentRow {
            document_id: ctx,
            workspace_id: ws,
            doc_kind: kaijutsu_types::DocKind::Conversation,
            language: None,
            path: None,
            created_at: 0,
            created_by: PrincipalId::system(),
        })
        .unwrap();
        db.insert_context(&ContextRow {
            context_id: ctx,
            label: Some("remote-env".into()),
            system_prompt: None,
            context_state: ContextState::Live,
            created_at: 0,
            created_by: PrincipalId::system(),
            forked_from: None,
            fork_kind: None,
            archived_at: None,
            workspace_id: Some(ws),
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
        })
        .unwrap();
        db.insert_execution_binding(
            ctx,
            &Binding {
                provider: "SHA256:p".into(),
                workspace: "repo".into(),
                generation: "g1".into(),
                fingerprint: "SHA256:p".into(),
            },
        )
        .unwrap();
        db.set_context_env(ctx, "USER_VAR", "keep").unwrap();
        // Simulate legacy stored reserved kernel vars that set_context_env rejects.
        for key in ["KJ_TURN", "KJ_RC_DEPTH"] {
            db.conn_for_ledger()
                .execute(
                    "INSERT INTO context_env (context_id, key, value) VALUES (?1, ?2, 'spoofed')",
                    rusqlite::params![ctx.as_bytes().as_slice(), key],
                )
                .unwrap();
        }

        let captured = RemoteSubmission::capture(&db, ctx).unwrap().unwrap();
        assert_eq!(captured.env.get("USER_VAR").map(String::as_str), Some("keep"));
        assert!(!captured.env.contains_key("KJ_TURN"));
        assert!(!captured.env.contains_key("KJ_RC_DEPTH"));
    }

    fn sample_submission() -> RemoteSubmission {
        RemoteSubmission {
            project: None,
            binding: Binding {
                provider: "SHA256:p".into(),
                workspace: "repo".into(),
                generation: "g1".into(),
                fingerprint: "SHA256:p".into(),
            },
            rel_cwd: "sub".into(),
            env: BTreeMap::from([
                ("PATH".into(), "/usr/bin".into()),
                ("TARGET".into(), "release".into()),
                ("UNRELATED".into(), "one".into()),
            ]),
        }
    }

    #[test]
    fn matches_for_ignores_unrelated_exports() {
        let planned = kaish_kernel::plan_program("echo $TARGET").unwrap();
        let baseline = sample_submission();

        let mut added = baseline.clone();
        added.env.insert("EXTRA".into(), "two".into());
        assert!(baseline.matches_for(&added, &planned));

        let mut changed = baseline.clone();
        changed.env.insert("UNRELATED".into(), "two".into());
        assert!(baseline.matches_for(&changed, &planned));

        let mut removed = baseline.clone();
        removed.env.remove("UNRELATED");
        assert!(baseline.matches_for(&removed, &planned));
    }

    #[test]
    fn matches_for_rejects_changed_named_variable_including_set_vs_unset() {
        let planned = kaish_kernel::plan_program("echo $TARGET").unwrap();
        let baseline = sample_submission();

        let mut changed = baseline.clone();
        changed.env.insert("TARGET".into(), "debug".into());
        assert!(!baseline.matches_for(&changed, &planned));

        let mut unset = baseline.clone();
        unset.env.remove("TARGET");
        assert!(!baseline.matches_for(&unset, &planned));
        assert!(!unset.matches_for(&baseline, &planned));

        let mut changed_path = baseline.clone();
        changed_path.env.insert("PATH".into(), "/bin".into());
        assert!(!baseline.matches_for(&changed_path, &planned));
    }

    #[test]
    fn matches_for_rejects_changed_rel_cwd_or_binding() {
        let planned = kaish_kernel::plan_program("echo $TARGET").unwrap();
        let baseline = sample_submission();

        let mut moved = baseline.clone();
        moved.rel_cwd = "other".into();
        assert!(!baseline.matches_for(&moved, &planned));

        let mut rebound = baseline.clone();
        rebound.binding.generation = "g2".into();
        assert!(!baseline.matches_for(&rebound, &planned));
    }
}
