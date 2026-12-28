//! A program of a context bound to a remote workspace: what the kernel sends
//! to its provider, what an ask records of it, and running an approved one
//! there (`docs/approval-identity.md`, "A context bound to a remote
//! workspace").
//!
//! The kernel can hold what it sends: the provider binding, the directory
//! under the workspace root, and the variables. It cannot hold what is on the
//! provider's host, so no script there is pinned.

use std::collections::BTreeMap;
use std::sync::Arc;

use kaijutsu_types::ContextId;
use kaijutsu_types::kaishd::{
    DEFAULT_OUTPUT_LIMIT_BYTES, EnvVar, Profile, RunKaishReply, RunKaishRequest, Termination,
};
use kaish_kernel::PlannedStatement;
use tokio_util::sync::CancellationToken;

use super::command_outcome::{CommandExecution, CommandOutcome};
use crate::execution::{Binding, RunError};
use crate::kernel_db::KernelDb;
use crate::kj::env_snapshot::AskEnvEntry;

/// Names of the `approval_env` rows a bound context's ask records. None is a
/// shell variable name.
const BINDING_ROW: &str = "kj.remote:binding";
const CWD_ROW: &str = "kj.remote:cwd";
const ENV_ROW: &str = "kj.remote.env:";

/// What goes to the provider with a program, apart from its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemoteSubmission {
    pub(crate) binding: Binding,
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
        let Some(binding) = db.execution_binding(context).map_err(unread)? else { return Ok(None) };
        let rel_cwd = db.execution_rel_cwd(context).map_err(unread)?.unwrap_or_default();
        let env = db.get_context_exports(context).map_err(unread)?.into_iter().map(|row| (row.key, row.value)).collect();
        Ok(Some(Self { binding, rel_cwd, env }))
    }

    /// The rows an ask keeps: where it runs, and each variable `planned`
    /// names, unset ones included.
    pub(crate) fn rows(&self, planned: &[PlannedStatement]) -> Result<Vec<AskEnvEntry>, String> {
        let binding = serde_json::to_string(&self.binding).map_err(|e| e.to_string())?;
        let mut rows = vec![
            AskEnvEntry { name: BINDING_ROW.into(), value: Some(binding) },
            AskEnvEntry { name: CWD_ROW.into(), value: Some(self.rel_cwd.clone()) },
        ];
        for name in crate::council::evidence::named(planned) {
            rows.push(AskEnvEntry { name: format!("{ENV_ROW}{name}"), value: self.env.get(name).cloned() });
        }
        Ok(rows)
    }

    /// What the approved run sends: `now`, moved to the recorded directory,
    /// with the recorded variables. `None` when the ask recorded no remote
    /// run. An ask recorded against another binding is refused.
    pub(crate) fn approved(
        now: Option<Self>,
        rows: &[approval_ledger::types::AskEnvRow],
    ) -> Result<Option<Self>, String> {
        let Some(row) = rows.iter().find(|row| row.name == BINDING_ROW) else { return Ok(None) };
        let recorded: Binding = serde_json::from_str(row.value.as_deref().unwrap_or(""))
            .map_err(|e| format!("the recorded execution binding does not read, so nothing ran: {e}"))?;
        let mut now = now
            .filter(|now| now.binding == recorded)
            .ok_or("the context's execution provider changed since this was approved, so nothing ran. Send the command again.")?;
        for row in rows {
            if row.name == CWD_ROW {
                now.rel_cwd = row.value.clone().unwrap_or_default();
            } else if let Some(name) = row.name.strip_prefix(ENV_ROW) {
                match &row.value {
                    Some(value) => now.env.insert(name.to_string(), value.clone()),
                    None => now.env.remove(name),
                };
            }
        }
        Ok(Some(now))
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
        name == BINDING_ROW || name == CWD_ROW || name.starts_with(ENV_ROW)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request(
        &self,
        op_id: String,
        program: String,
        stdin: Option<String>,
        read_only: bool,
        timeout_ms: u64,
        background: bool,
    ) -> RunKaishRequest {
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

/// Run an approved program on its provider and settle `receipt` with what it
/// did. Nothing runs on the kernel's host.
pub(crate) async fn run_approved(
    kernel: &Arc<crate::Kernel>,
    receipt: &crate::shell_operations::ShellOperationReceipt,
    submission: &RemoteSubmission,
    program: &str,
    stdin: Option<String>,
    read_only: bool,
    cancel: CancellationToken,
) -> Result<CommandOutcome, String> {
    let started = std::time::Instant::now();
    let execution = match kernel.execution().info_for_binding(&submission.binding) {
        None => CommandExecution::Rejected(
            "the execution provider is offline, so nothing ran. Send the command again when it is back.".into(),
        ),
        Some(info) => {
            let request = submission.request(
                receipt.operation_id.clone(),
                program.to_string(),
                stdin,
                read_only || info.profile == Profile::ReadOnly,
                0,
                false,
            );
            let reply = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = kernel.execution().cancel(&submission.binding, &receipt.operation_id).await;
                    Err(RunError::StreamClosed("canceled by caller".into()))
                }
                reply = kernel.execution().run_kaish(&submission.binding, request) => reply,
            };
            match reply {
                Err(RunError::Unavailable(why)) => CommandExecution::Rejected(why),
                Err(RunError::StreamClosed(why)) => CommandExecution::Fault(why),
                Ok(RunKaishReply::Rejected(rejected)) => CommandExecution::Rejected(rejected.message),
                Ok(RunKaishReply::Completed(ran)) => {
                    let code = match ran.termination {
                        Termination::Normal => ran.exit_code as i64,
                        Termination::TimedOut => 124,
                        Termination::Canceled => 130,
                    };
                    CommandExecution::Completed(kaish_kernel::interpreter::ExecResult::from_output(
                        code,
                        String::from_utf8_lossy(&ran.stdout).into_owned(),
                        String::from_utf8_lossy(&ran.stderr).into_owned(),
                    ))
                }
            }
        }
    };
    let outcome = CommandOutcome::new(execution, started.elapsed().as_millis() as u64);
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
}
