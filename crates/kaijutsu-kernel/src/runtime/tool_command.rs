//! Retained shell-tool execution. The broker admits a call; this owner applies
//! result hooks when execution finishes and settles its optional receipt.

use std::sync::Arc;
use kaijutsu_types::Role;
use kaijutsu_types::shell_envelope::{ShellEnvelope, ShellStatus};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use crate::mcp::{Broker, CallContext, KernelCallParams, KernelToolResult, McpError, McpResult};
use crate::shell_operations::ShellOperationReceipt;
use super::command::{self, CommandContextSwitch, CommandHooks, CommandJobOutput, CommandRunOptions, ShellStateWriteBack};
use super::command_outcome::{CommandExecution, CommandOutcome};
use super::command_result::shell_envelope_to_tool_result;
use super::embedded_kaish::EmbeddedKaish;
use super::completion_notice::{wake_on_completion_from_arguments, WakeOnCompletion};

mod actor_check;

#[cfg(test)]
pub(crate) fn create_operation(
    kernel: &crate::Kernel, call: &CallContext, source: &str, ask: Option<&str>,
) -> Result<ShellOperationReceipt, String> {
    register_operation(kernel, call, source, ask, WakeOnCompletion::Omitted)
}

pub(crate) fn create_operation_with_wake(
    kernel: &crate::Kernel, call: &CallContext, source: &str, ask: Option<&str>, wake_on_completion: WakeOnCompletion,
) -> Result<ShellOperationReceipt, String> {
    register_operation(kernel, call, source, ask, wake_on_completion)
}

#[cfg(test)]
pub(crate) fn create_background_operation(
    kernel: &crate::Kernel, call: &CallContext, source: &str, wake_on_completion: bool,
) -> Result<ShellOperationReceipt, String> {
    let wake = if wake_on_completion { WakeOnCompletion::True } else { WakeOnCompletion::False };
    create_background_operation_with(kernel, call, source, wake)
}

pub(crate) fn create_background_operation_with(
    kernel: &crate::Kernel, call: &CallContext, source: &str, wake_on_completion: WakeOnCompletion,
) -> Result<ShellOperationReceipt, String> {
    register_operation(kernel, call, source, None, wake_on_completion)
}

// Both the shell and a PreCall ask can be first to publish the receipt.
// Retain the wake choice without copying stdin or other call arguments.
pub(super) fn operation_input(source: &str, wake: WakeOnCompletion) -> serde_json::Value {
    let mut input = serde_json::json!({"command": source});
    match wake {
        WakeOnCompletion::Omitted => {}
        WakeOnCompletion::False => input["wake_on_completion"] = false.into(),
        WakeOnCompletion::True => input["wake_on_completion"] = true.into(),
    }
    input
}

fn register_operation(
    kernel: &crate::Kernel, call: &CallContext, source: &str, ask: Option<&str>, wake_on_completion: WakeOnCompletion,
) -> Result<ShellOperationReceipt, String> {
    let input = operation_input(source, wake_on_completion);
    let notify = ask.is_none() && wake_on_completion != WakeOnCompletion::False;
    let receipt = kernel.blocks().start_shell_operation(crate::shell_operations::ShellOperationStart {
        notify, issuing_epoch: call.inv.issuing_epoch(),
        context: call.require_context().map_err(|e| e.to_string())?, principal: call.inv.principal_id, actor: call.inv.actor_id,
        source, tool: "shell", input,
        kind: kaijutsu_types::ToolKind::Shell, role: Role::Tool, excluded: true,
        status: if ask.is_some() { kaijutsu_types::Status::Waiting } else { kaijutsu_types::Status::Running },
        ask: ask.map(|ask| (ask, crate::PairOwner::Turn)),
    }).map_err(|error| error.to_string())?;
    if ask.is_some() { crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows()); }
    Ok(receipt)
}

pub(crate) struct ToolCommand {
    /// Reserved by the caller before `admission` was minted and before any
    /// gate ask (`docs/resource-admission.md`, rule 1).
    pub slot: crate::runtime::RuntimeSlot,
    pub admission: super::admission::ContextAdmission,
    pub kernel: Arc<crate::Kernel>,
    pub broker: Arc<Broker>,
    pub kaish: EmbeddedKaish,
    pub params: KernelCallParams,
    pub call: CallContext,
    pub code: String,
    pub stdin: Option<String>,
    pub background: bool,
    pub read_only: bool,
    /// How long a waiting command may run before it is killed. A background
    /// command is not bound by it.
    pub timeout: std::time::Duration,
    /// Filled once at execution start with the same absolute deadline the
    /// timeout watchdog sleeps until, so `kj wait` clamps against that exact
    /// anchor. Background calls leave it empty.
    pub shell_deadline: Option<crate::invocation::ShellDeadlineCell>,
    /// Program files the council judged; see `CommandRunOptions::judged`.
    pub judged: Vec<crate::council::programs::JudgedFile>,
}

impl ToolCommand {
    pub(crate) async fn execute(self, cancel: CancellationToken) -> McpResult<KernelToolResult> {
        let context = self.call.require_context()?;
        debug_assert_eq!(self.admission.context(), context);
        let policy = self.broker.policy_of(&self.params.instance).await.unwrap_or_default();
        let wake = if self.background {
            wake_on_completion_from_arguments(&self.params.arguments)
        } else {
            WakeOnCompletion::Omitted
        };
        let deliver_notice = !self.background || wake != WakeOnCompletion::False;
        let receipt = if self.background {
            Some(create_background_operation_with(&self.kernel, &self.call, &self.code, wake).map_err(McpError::Protocol)?)
        } else { None };
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (reply, completed) = tokio::sync::oneshot::channel();
        let (notices, mut reviews) = tokio::sync::mpsc::unbounded_channel();
        let completion_receipt = receipt.clone();
        let failure_kernel = self.kernel.clone();
        let background = self.background;
        let tracked = match &receipt {
            Some(receipt) if wake == WakeOnCompletion::False => self.track_check(receipt).await,
            _ => false,
        };
        // A detached check settles its own receipt, never the successor's
        // shell state. Until the job attaches, the durable row blocks sleep.
        let admission = (!tracked).then_some(self.admission);
        let read_only = self.read_only || tracked;
        let task_cancel = if background { CancellationToken::new() } else { cancel.child_token() };
        let cancel_guard = task_cancel.clone().drop_guard();
        // A waiting command is killed at its limit, and the model reads what
        // it printed until then with a line saying so. The deadline is anchored
        // here, when execution starts, and shared with `kj wait` so both the
        // watchdog and the wait measure the same budget.
        let timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let limit = self.timeout;
        let max_limit = self.kernel.timeouts().shell_command_max;
        let execution_deadline = (!background).then(|| tokio::time::Instant::now() + limit);
        if let (Some(deadline), Some(cell)) = (execution_deadline, &self.shell_deadline) {
            let _ = cell.set(deadline);
        }
        let timer = execution_deadline.map(|deadline| {
            let (timed_out, stop) = (timed_out.clone(), task_cancel.clone());
            tokio::spawn(async move {
                tokio::time::sleep_until(deadline).await;
                timed_out.store(true, std::sync::atomic::Ordering::SeqCst);
                stop.cancel();
            })
        });
        let span = tracing::Span::current();
        let hook_depth = crate::mcp::broker::current_hook_depth();
        let slot = self.slot;
        let started = slot.spawn(move |shutdown| crate::mcp::broker::inherit_hook_depth(hook_depth, async move {
                let _admission = admission;
                let stop_command = task_cancel.clone();
                let run = CommandRunOptions { stdin: self.stdin,
                    context_switch: CommandContextSwitch::Pinned,
                    hooks: Some(CommandHooks {
                        tracked_check: tracked,
                        broker: &self.broker, params: &self.params, max_result_bytes: policy.max_result_bytes,
                    }),
                    state_writeback: if read_only { ShellStateWriteBack::Discard } else { ShellStateWriteBack::Persist },
                    job_output: if background && !tracked { CommandJobOutput::LiveExecution } else { CommandJobOutput::Settled },
                    cancel: Some(task_cancel), job_ready: Some(ready_tx), review_notices: Some(notices),
                    judged: self.judged,
                };
                let execute = async { match &completion_receipt {
                    Some(receipt) => command::run_into_blocks(&self.kaish, &self.code, receipt, &self.kernel, &self.call, run).await,
                    None => command::run_without_blocks(&self.kaish, &self.code, &self.kernel, &self.call, run).await,
                } };
                tokio::pin!(execute);
                let outcome = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => {
                        stop_command.cancel();
                        execute.await
                    }
                    outcome = &mut execute => outcome,
                };
                if let Some(receipt) = &completion_receipt {
                    match &outcome {
                        Ok(_) if deliver_notice => if let Err(error) = super::completion_notice::deliver(&self.kernel,
                            &super::completion_notice::Source::Shell(receipt.operation_id.clone()), &shutdown).await {
                            tracing::error!("shell completion notification failed: {error}");
                        },
                        Ok(_) => {}
                        Err(error) => tracing::error!("shell operation {} settlement failed: {error}", receipt.operation_id),
                    }
                }
                let _ = reply.send(outcome);
            }.instrument(span)));
        if let Err(error) = started {
            if let Some(receipt) = &receipt {
                let mut outcome = CommandOutcome::new(CommandExecution::NotRun, 0);
                outcome.settlement_error = Some(format!("runtime worker could not start: {error}"));
                command::settle_operation(&failure_kernel, receipt, &outcome, None)
                    .map_err(McpError::Protocol)?;
            }
            return Err(McpError::Protocol(format!("runtime worker could not start: {error}")));
        }
        if let Some(receipt) = receipt {
            if ready_rx.await.is_err() {
                let outcome = completed.await.map_err(|_| McpError::Protocol("runtime worker stopped before admission".into()))?
                    .map_err(McpError::Protocol)?;
                let mut envelope = outcome.envelope();
                envelope.operation_id = Some(receipt.operation_id);
                envelope.block_id = Some(receipt.output_block_id.to_key());
                return Ok(shell_envelope_to_tool_result(envelope));
            }
            cancel_guard.disarm();
            let mut envelope = ShellEnvelope::new(ShellStatus::Running);
            envelope.operation_id = Some(receipt.operation_id);
            envelope.block_id = Some(receipt.output_block_id.to_key());
            return Ok(shell_envelope_to_tool_result(envelope));
        }
        tokio::select! {
            Some(refusal) = reviews.recv() => {
                cancel_guard.disarm();
                Err(McpError::Refused(refusal))
            }
            result = completed => {
                if let Some(timer) = timer { timer.abort(); }
                let outcome = result.map_err(|_| McpError::Protocol("runtime worker stopped before completion".into()))?
                    .map_err(McpError::Protocol)?;
                if let Some(refusal) = outcome.refusal() { return Err(McpError::Refused(refusal.clone())); }
                let mut envelope = outcome.envelope();
                if timed_out.load(std::sync::atomic::Ordering::SeqCst) {
                    name_the_timeout(&mut envelope, limit, max_limit);
                }
                if read_only { name_the_write_path(&mut envelope); }
                Ok(shell_envelope_to_tool_result(envelope))
            }
        }
    }
}

/// The refusals a read-only shell gives for a host program (kaish) and for
/// a git write or a verb it does not offer (kaish-tools-git 0.9.0, `spelling.rs`
/// and `error.rs`). Each states only its condition, since the remedy depends on
/// the embedder's tools.
const READ_ONLY_REFUSALS: [&str; 3] = [
    "external commands are disabled on this shell",
    "git: a verb is required",
    "this git is read-only",
];

/// Append the remedy to a read-only refusal: the write path is `shell`.
fn name_the_write_path(envelope: &mut ShellEnvelope) {
    if !envelope.is_error() || !READ_ONLY_REFUSALS.iter().any(|refusal| envelope.stderr.contains(refusal)) { return; }
    if !envelope.stderr.is_empty() && !envelope.stderr.ends_with('\n') { envelope.stderr.push('\n'); }
    envelope.stderr.push_str(
        "This is `shell_readonly`: it runs kaish builtins, read-only `git`, and read-only `kj`. \
         Run host programs and git writes (commit, add, push) with `shell`, which asks for approval.\n");
}

#[cfg(test)]
mod setup_tests {
    use super::*;
    use kaijutsu_types::{ContextId, PrincipalId, Status};

    async fn fixture() -> (tempfile::TempDir, crate::Kernel, ContextId) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(parking_lot::Mutex::new(crate::KernelDb::open(dir.path().join("kernel.db")).unwrap()));
        let workspace = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let flows = Arc::new(crate::flows::FlowBus::new(64));
        let blocks = Arc::new(crate::block_store::BlockStore::with_db_and_flows(db.clone(), workspace, PrincipalId::system(), flows.clone()));
        let kernel = crate::Kernel::with_flows(kaijutsu_types::KernelId::new(), "operation-setup", flows, dir.path(), blocks, db).await;
        let context = ContextId::new();
        kernel.blocks().create_document(context, crate::DocumentKind::Conversation, None).unwrap();
        (dir, kernel, context)
    }

    #[tokio::test]
    async fn operation_registration_failure_publishes_no_partial_pair() {
        for table in ["shell_operations", "execution_notifications"] { failed_operation_registration(table).await; }
    }

    async fn failed_operation_registration(table: &str) {
        let (_dir, kernel, context) = fixture().await;
        let mut events = kernel.block_flows().subscribe("block.*");
        kernel.kernel_db().lock().conn_for_ledger().execute_batch(&format!(
            "CREATE TRIGGER reject_operation BEFORE INSERT ON {table}
             BEGIN SELECT RAISE(FAIL, 'injected operation registration fault'); END;"
        )).unwrap();
        let call = CallContext::new(PrincipalId::new(), context, kaijutsu_types::SessionId::new(), kernel.id());
        let error = create_operation(&kernel, &call, "echo never-run", None).unwrap_err();
        assert!(error.contains("injected operation registration fault"), "{error}");
        assert!(events.try_recv().is_none(), "registration failure must not publish a partial pair");
        assert!(kernel.shell_operations().list_for_context(context).unwrap().is_empty());
        let db = kernel.blocks().db().unwrap().clone();
        let workspace = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let restored = crate::block_store::BlockStore::with_db(db, workspace, PrincipalId::system());
        restored.load_from_db().unwrap();
        assert!(restored.block_snapshots(context).unwrap().is_empty(), "failed setup must not survive replay");
    }

    #[tokio::test]
    async fn waiting_model_pair_retains_its_execution_owner_in_the_same_acceptance() {
        use approval_ledger::types::{NewAsk, Origin};
        for fault in [None, Some("receipt"), Some("link"), Some("context"), Some("actor"), Some("plain")] {
            let (_dir, kernel, context) = fixture().await;
            let requester = PrincipalId::new();
            let actor = PrincipalId::new();
            let reviewer = PrincipalId::new();
            let ask = kernel.kernel_db().lock().create_approval_ask(&NewAsk {
                context_id: if fault == Some("context") { ContextId::new() } else { context }.as_bytes().to_vec(),
                actor_id: if fault == Some("actor") { PrincipalId::new() } else { actor }.as_bytes().to_vec(),
                reviewer_id: reviewer.as_bytes().to_vec(), principal_id: requester.as_bytes().to_vec(),
                origin: Origin::ShellGate, instance: None, tool: None, hook_id: None,
                description: "captured model command".into(), statements: vec![], authorized_label: None,
                rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
                exec_source: (fault != Some("plain")).then(|| "echo captured".into()), exec_stdin: None,
                continuation_epoch: Some(17), env: vec![],
            }, true).unwrap();
            let command = kernel.blocks().insert_tool_call_as(context, None, None, "shell",
                serde_json::json!({"command": "echo captured", "run_in_background": false}), None,
                Some(actor), Some("model-call-1".into()), None).unwrap();
            let output = kernel.blocks().insert_tool_result_as(context, &command, Some(&command), "",
                Status::Running, None, None, Some(PrincipalId::system()), Some("model-call-1".into())).unwrap();
            if let Some(fault @ ("receipt" | "link")) = fault {
                kernel.kernel_db().lock().conn_for_ledger().execute_batch(match fault {
                    "receipt" => "CREATE TRIGGER reject_receipt BEFORE INSERT ON shell_operations BEGIN SELECT RAISE(FAIL, 'injected receipt fault'); END;",
                    _ => "CREATE TRIGGER reject_link BEFORE UPDATE OF command_block_id ON approvals BEGIN SELECT RAISE(FAIL, 'injected link fault'); END;",
                }).unwrap();
            }
            let mut events = kernel.block_flows().subscribe("block.*");
            let accepted = kernel.blocks().settle_tool_result_as(context, &command, &output, "waiting for approval", Default::default(),
                Status::Waiting, false, PrincipalId::system(), None, Some(&ask));
            let db = kernel.kernel_db().clone();
            let workspace = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
            let restored = crate::block_store::BlockStore::with_db(db, workspace, PrincipalId::system());
            restored.load_from_db().unwrap();
            let row = kernel.kernel_db().lock().get_approval(&ask).unwrap().unwrap();
            if fault == Some("plain") {
                accepted.unwrap();
                assert!(kernel.shell_operations().get_by_ask(&ask, context).unwrap().is_none(), "a caller-retry ask owns no executable source");
                assert_eq!(row.command_block_id, Some(command.to_key()));
                assert_eq!(row.output_block_id, Some(output.to_key()));
                assert_eq!(restored.get_block_snapshot(context, &output).unwrap().unwrap().status, Status::Waiting);
                continue;
            }
            if let Some(fault) = fault {
                let error = accepted.unwrap_err().to_string();
                let expected = if matches!(fault, "context" | "actor") { "context and performer".into() }
                    else { format!("injected {fault} fault") };
                assert!(error.contains(&expected), "{fault}: {error}");
                assert!(events.try_recv().is_none(), "failed ownership transfer must not publish Waiting");
                assert!(kernel.shell_operations().get_by_ask(&ask, context).unwrap().is_none());
                assert!(row.command_block_id.is_none() && row.output_block_id.is_none());
                let result = restored.get_block_snapshot(context, &output).unwrap().unwrap();
                assert_eq!(result.status, Status::Running);
                assert_eq!(result.content, "");
            } else {
                accepted.unwrap();
                let operation = kernel.shell_operations().get_by_ask(&ask, context).unwrap()
                    .expect("Waiting must publish with a durable execution owner");
                assert_eq!(operation.receipt.command_block_id, command);
                assert_eq!(operation.receipt.output_block_id, output);
                assert_eq!(operation.source, "echo captured");
                assert_eq!(operation.continuation_epoch, Some(17), "adopted pair retains the ask's epoch");
                assert_eq!(restored.block_snapshots(context).unwrap().len(), 2, "adoption must reuse the model pair");
                let result = restored.get_block_snapshot(context, &output).unwrap().unwrap();
                assert_eq!(result.status, Status::Waiting);
                assert_eq!(result.tool_use_id.as_deref(), Some("model-call-1"));
                let db = kernel.kernel_db().lock();
                assert!(db.approval_pair_expected(&ask).unwrap());
                assert!(db.approval_pair_ready(&ask).unwrap());
                db.link_ask_blocks(&ask, &command, &output, crate::PairOwner::Turn).unwrap();
                assert!(db.link_ask_blocks(&ask, &command, &output, crate::PairOwner::Session).is_err(), "the waiting owner cannot be replaced");
                let other = kaijutsu_types::BlockId::new(context, actor, command.seq + 100);
                assert!(db.link_ask_blocks(&ask, &other, &output, crate::PairOwner::Turn).is_err(), "the waiting command cannot be replaced");
                let identities: (Vec<u8>, Vec<u8>) = db.conn_for_ledger().query_row(
                    "SELECT principal_id,actor_id FROM shell_operations WHERE operation_id=?1",
                    [&operation.receipt.operation_id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
                assert_eq!(identities, (requester.as_bytes().to_vec(), actor.as_bytes().to_vec()));
                drop(db);
                assert_eq!(kernel.shell_operations().list_for_context(context).unwrap().len(), 1);
            }
        }
    }
    #[tokio::test]
    async fn operation_pair_receipt_and_ask_link_commit_together() {
        use approval_ledger::ask::create_ask;
        use approval_ledger::types::{NewAsk, Origin};
        for fault in [None, Some("link"), Some("journal")] {
            let (_dir, kernel, context) = fixture().await;
            let requester = PrincipalId::new();
            let actor = PrincipalId::new();
            let reviewer = PrincipalId::new();
            let call = CallContext::new(requester, context, kaijutsu_types::SessionId::new(), kernel.id())
                .with_actor(actor, Some(reviewer));
            let ask = create_ask(kernel.kernel_db().lock().conn_for_ledger(), &NewAsk {
                context_id: context.as_bytes().to_vec(), actor_id: actor.as_bytes().to_vec(),
                reviewer_id: reviewer.as_bytes().to_vec(), principal_id: requester.as_bytes().to_vec(),
                origin: Origin::ShellGate, instance: None, tool: None, hook_id: None,
                description: "captured command".into(), statements: vec![], authorized_label: None,
                rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
                exec_source: Some("echo captured".into()), exec_stdin: None, continuation_epoch: None, env: vec![],
            }).unwrap();
            if let Some(fault) = fault {
                let sql = match fault {
                    "link" => "CREATE TRIGGER reject_link BEFORE UPDATE OF command_block_id ON approvals BEGIN SELECT RAISE(FAIL, 'injected link fault'); END;",
                    _ => "CREATE TRIGGER reject_journal BEFORE INSERT ON oplog BEGIN SELECT RAISE(FAIL, 'injected journal fault'); END;",
                };
                kernel.kernel_db().lock().conn_for_ledger().execute_batch(sql).unwrap();
            }
            let mut events = kernel.block_flows().subscribe("block.*");
            let result = create_operation(&kernel, &call, "echo captured", Some(&ask));
            let db = kernel.blocks().db().unwrap().clone();
            let workspace = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
            let restored = crate::block_store::BlockStore::with_db(db, workspace, PrincipalId::system());
            restored.load_from_db().unwrap();
            let blocks = restored.block_snapshots(context).unwrap();
            let linked: (Option<String>, Option<String>, Option<String>) = kernel.kernel_db().lock().conn_for_ledger()
                .query_row("SELECT command_block_id,output_block_id,pair_owner FROM approvals WHERE request_id=?1",
                    [&ask], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
            if let Some(fault) = fault {
                assert!(result.unwrap_err().contains(&format!("injected {fault} fault")));
                assert!(events.try_recv().is_none());
                assert!(blocks.is_empty());
                assert!(kernel.shell_operations().list_for_context(context).unwrap().is_empty());
                assert_eq!(linked, (None, None, None));
            } else {
                let receipt = result.unwrap();
                assert_eq!(linked, (Some(receipt.command_block_id.to_key()), Some(receipt.output_block_id.to_key()), Some("turn".into())));
                assert_eq!(blocks.len(), 2);
                assert!(blocks.iter().all(|block| block.status == Status::Waiting && block.excluded));
                let command = blocks.iter().find(|block| block.id == receipt.command_block_id).unwrap();
                let output = blocks.iter().find(|block| block.id == receipt.output_block_id).unwrap();
                assert_eq!(command.id.principal_id, actor);
                assert_eq!(output.id.principal_id, PrincipalId::system());
                assert_eq!(output.tool_call_id, Some(command.id));
                let saved = kernel.shell_operations().get_by_ask(&ask, context).unwrap().unwrap();
                assert_eq!(saved.receipt.operation_id, receipt.operation_id);
                assert_eq!(saved.source, "echo captured");
                let crate::flows::BlockFlow::Inserted { version: first, block, .. } = events.try_recv().unwrap().payload else { panic!("command insert") };
                assert_eq!(block.status, Status::Waiting);
                let crate::flows::BlockFlow::Inserted { version: second, block, .. } = events.try_recv().unwrap().payload else { panic!("result insert") };
                assert_eq!(block.status, Status::Waiting);
                assert_eq!(first, second);
                assert!(events.try_recv().is_none(), "pair is published once with its final setup metadata");
                let repeated = create_operation(&kernel, &call, "echo captured", Some(&ask)).unwrap();
                assert_eq!(repeated.operation_id, receipt.operation_id, "retry must retain its original owner");
                assert!(events.try_recv().is_none());
                assert!(create_operation(&kernel, &call, "echo changed", Some(&ask)).is_err());
                assert_eq!(kernel.blocks().block_snapshots(context).unwrap().len(), 2,
                    "conflicting setup must reject before mutating or poisoning the document");
            }
        }
    }

}

/// Mark a command killed at its limit: an error, with a last stderr line
/// naming the limit and the ways to get more time.
fn name_the_timeout(envelope: &mut ShellEnvelope, limit: std::time::Duration, max: std::time::Duration) {
    envelope.status = ShellStatus::Error;
    if !envelope.stderr.is_empty() && !envelope.stderr.ends_with('\n') { envelope.stderr.push('\n'); }
    envelope.stderr.push_str(&format!(
        "killed after timeout_ms {}: pass a larger timeout_ms (at most {}) or run_in_background: true",
        limit.as_millis(), max.as_millis()
    ));
}
