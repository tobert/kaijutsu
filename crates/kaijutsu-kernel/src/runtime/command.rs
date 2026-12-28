//! Execute contextual commands and settle their results through shared hooks.
//!
//! Callers retain an admitted receipt or choose no transcript output. A
//! transport may supply a context-switch callback and review notices.

use std::sync::Arc;
use futures::FutureExt;

use crate::Kernel;
use crate::runtime::embedded_kaish::EmbeddedKaish;
use kaijutsu_types::{BlockId, BlockKind, ContentType, ContextId, PrincipalId, Role, Status};

use super::command_result::exec_result_to_hook_tool_result;
use super::command_outcome::{CommandExecution, CommandOutcome};
use super::shell_state::{persist_shell_state, snapshot_shell_state};
use super::workbench::WriteRecorder;

/// The adapter acknowledges a switch after updating its connection binding.
/// Dropping the acknowledgement means the connection has departed.
pub struct ContextSwitch {
    pub context: ContextId,
    pub applied: tokio::sync::oneshot::Sender<()>,
}

pub(crate) async fn send_context_switch(
    context: ContextId, switches: &tokio::sync::mpsc::UnboundedSender<ContextSwitch>,
    stop: &tokio_util::sync::CancellationToken,
) {
    let (applied, received) = tokio::sync::oneshot::channel();
    if switches.send(ContextSwitch { context, applied }).is_ok() {
        tokio::select! {
            _ = received => {},
            _ = stop.cancelled() => {},
        }
    }
}

/// Where an in-shell context switch is recorded.
///
/// `None` means nothing is listening: the switch still stops the durable
/// cwd/env write-back and still publishes `ContextSwitched`, it has no
/// session map to update.
pub type ContextSwitchSink<'a> = Option<&'a dyn Fn(ContextId) -> futures::future::LocalBoxFuture<'a, ()>>;

/// A structured command stays addressed to its context; interactive commands
/// publish an in-shell switch and may update a connection's session map.
pub enum CommandContextSwitch<'a> {
    Publish(ContextSwitchSink<'a>),
    Pinned,
}

/// Tool commands retain their original invocation and broker policy. Direct
/// interactive commands use the normalized shell_write invocation instead.
pub struct CommandHooks<'a> {
    pub tracked_check: bool,
    pub broker: &'a crate::mcp::Broker,
    pub params: &'a crate::mcp::KernelCallParams,
    pub max_result_bytes: usize,
}

#[derive(Clone, Copy)]
pub enum ShellStateWriteBack { Persist, Discard }

/// Live job streams are raw execution observations. Final job results and
/// receipts carry the hook-processed outcome instead.
#[derive(Clone, Copy)]
pub enum CommandJobOutput { Settled, LiveExecution }

pub struct CommandRunOptions<'a> {
    pub stdin: Option<String>,
    pub hooks: Option<CommandHooks<'a>>,
    pub state_writeback: ShellStateWriteBack,
    pub job_output: CommandJobOutput,
    pub cancel: Option<tokio_util::sync::CancellationToken>,
    pub job_ready: Option<tokio::sync::oneshot::Sender<()>>,
    pub context_switch: CommandContextSwitch<'a>,
    pub review_notices: Option<tokio::sync::mpsc::UnboundedSender<kaijutsu_types::Refusal>>,
    /// What the gate's allow holds this run to.
    pub check: crate::council::programs::RunCheck,
}

impl Default for CommandRunOptions<'_> {
    fn default() -> Self {
        Self { stdin: None, hooks: None, state_writeback: ShellStateWriteBack::Persist, job_output: CommandJobOutput::Settled, cancel: None, job_ready: None, context_switch: CommandContextSwitch::Publish(None), review_notices: None, check: Default::default() }
    }
}

/// Discover an existing pair's receipt for recovery and settle its outcome.
/// Active invocations keep their admission receipt and use `settle_operation`.
/// Retention precedes the atomic block projection and receipt update.
/// A pre-call ask supplies its pair owner so linkage joins that acceptance;
/// result-review asks already have an owner. Failed projections retain their
/// recovery marker; startup finishes them without execution.
pub(crate) fn settle_outcome(
    kernel: &Kernel,
    context_id: ContextId,
    command_block_id: &BlockId,
    output_block_id: &BlockId,
    outcome: &CommandOutcome,
    ask_owner: Option<crate::PairOwner>,
) -> Result<(), String> {
    let operation = kernel.shell_operations().get_by_output(output_block_id, context_id)?;
    settle_known_outcome(kernel, context_id, command_block_id, output_block_id, outcome, ask_owner, operation.as_ref().map(|state| &state.receipt), None)
}

/// Settle a command using the receipt retained from admission, without a lookup.
pub(crate) fn settle_operation(
    kernel: &Kernel, receipt: &crate::shell_operations::ShellOperationReceipt,
    outcome: &CommandOutcome, ask_owner: Option<crate::PairOwner>,
) -> Result<(), String> {
    settle_known_outcome(kernel, receipt.context_id, &receipt.command_block_id, &receipt.output_block_id,
        outcome, ask_owner, Some(receipt), None)
}

/// [`settle_operation`] that also spends the answer to ask `redeem` in the
/// same acceptance as the projection, so no reader sees the pair settled
/// while its answer is still undelivered. A failed redemption rolls the
/// projection back, and the retry settles again.
pub(crate) fn settle_operation_redeeming(
    kernel: &Kernel, receipt: &crate::shell_operations::ShellOperationReceipt,
    outcome: &CommandOutcome, redeem: &str,
) -> Result<(), String> {
    settle_known_outcome(kernel, receipt.context_id, &receipt.command_block_id, &receipt.output_block_id,
        outcome, None, Some(receipt), Some(redeem))
}

#[allow(clippy::too_many_arguments)]
fn settle_known_outcome(
    kernel: &Kernel, context_id: ContextId, command_block_id: &BlockId, output_block_id: &BlockId,
    outcome: &CommandOutcome, ask_owner: Option<crate::PairOwner>, operation: Option<&crate::shell_operations::ShellOperationReceipt>,
    redeem: Option<&str>,
) -> Result<(), String> {
    if operation.is_some_and(|operation| operation.command_block_id != *command_block_id) {
        return Err("shell operation command block does not match its receipt".into());
    }
    let status = outcome.block_status();
    let envelope = outcome.envelope();
    if status == Status::Waiting && envelope.ask_id.is_none() {
        return Err("waiting command outcome has no ask".into());
    }
    if ask_owner.is_some() && envelope.ask_id.is_some() && operation.is_none() {
        return Err("shell approval settlement requires an execution receipt".into());
    }
    if let Some(operation) = &operation
        && status != Status::Waiting
        && kernel.shell_operations().prepare_settlement(&operation.operation_id, outcome)?
    {
        crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());
    }
    let documents = kernel.blocks();
    let raw = match (&outcome.hook, &outcome.execution) {
        (None, CommandExecution::Completed(result)) => crate::ansi_ingest::raw_stdout(result),
        _ => std::borrow::Cow::Borrowed(envelope.stdout.as_bytes()),
    };
    let projection = crate::ansi_ingest::project(&raw);
    let text = projection.as_ref().map_or(envelope.stdout.as_str(), |p| p.text.as_str());
    let ansi = projection.as_ref().map(|p| (p.spans.clone(), raw.as_ref()));
    let mut stderr = envelope.stderr.clone();
    if let Some(error) = &envelope.error {
        if !stderr.is_empty() && !stderr.ends_with('\n') { stderr.push('\n'); }
        stderr.push_str(error);
    }
    let fields = crate::block_store::ShellResultFields {
        stderr: if stderr.is_empty() { None } else { Some(stderr.clone()) },
        output: outcome.output_data(),
        content_type: envelope.content_type.as_deref().map_or(ContentType::Plain, ContentType::from_mime),
        exit_code: envelope.exit_code.map(|code| code.clamp(i32::MIN as i64, i32::MAX as i64) as i32),
        ephemeral: Some(envelope.ephemeral.unwrap_or(false)),
    };
    // A result a model receives as its `tool_result` (a provider tool call,
    // named by `tool_use_id`) records what the model reads, the same
    // projection a turn records for a result it settles itself. A turn
    // holding on its ask reads this block, and hydration replays it.
    let (model_content, record) = if status != Status::Waiting {
        // The readable output a turn builds from an envelope: stdout, then
        // stderr and the refusal reason under a `[stderr]` line.
        let readable = kaijutsu_types::shell_envelope::join_streams(text, &stderr);
        let sent = envelope.model_text(&readable);
        ((sent != text).then_some(sent), Some(envelope.clone().with_clean_output("").to_value().to_string()))
    } else { (None, None) };
    documents.settle_tool_result_recorded(context_id, command_block_id, output_block_id,
        crate::block_store::ToolResultUpdate { content: Some(text),
            model: crate::block_store::ModelRecord { model_content: model_content.as_deref(), envelope: record.as_deref(),
                only_for_model_call: true },
            status, is_error: status == Status::Error,
            author: PrincipalId::system(), ansi, shell: Some(fields) }, |db| {
            if let (Some(owner), Some(ask)) = (ask_owner, envelope.ask_id.as_deref()) {
                db.link_ask_blocks(ask, command_block_id, output_block_id, owner)?;
            }
            if let Some(operation) = &operation {
                let id = &operation.operation_id;
                let result = if status == Status::Waiting {
                    crate::shell_operations::ShellOperationRegistry::mark_waiting_in(db, id, envelope.ask_id.as_deref().expect("validated waiting ask"))
                } else {
                    crate::shell_operations::ShellOperationRegistry::complete_outcome_in(db, id, output_block_id, outcome).map(|_| ())
                };
                result.map_err(crate::kernel_db::KernelDbError::Validation)?;
            }
            if let Some(ask) = redeem {
                db.redeem_ask(ask)?;
            }
            if status == Status::Waiting { db.release_approval_pair(envelope.ask_id.as_deref().expect("validated waiting ask"))?; }
            else if let Some(ask) = envelope.ask_id.as_deref() {
                db.abandon_approval_pair(ask, Some((command_block_id, output_block_id)), "Caller stopped before publishing its Waiting result. Source did not run.")?;
            }
            Ok(())
        }).map_err(|e| e.to_string())?;
    if let Some(operation) = &operation
        && status != Status::Waiting
    {
        kernel.shell_operations().finish_projection(&operation.operation_id)?;
    }
    if ask_owner.is_some() && envelope.ask_id.is_some() {
        crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());
    }
    Ok(())
}

/// Retry captured results on the existing worker; source and hooks never run.
pub(crate) fn retry_retained_outcomes(kernel: &Kernel, limit: usize) -> Result<(), String> {
    use crate::shell_operations::RetentionKey;
    let registry = kernel.shell_operations();
    for (key, outcome) in registry.pending_retention(limit)? {
        let result = match &key {
            RetentionKey::Operation(id) => registry.operation_for_retention(id).and_then(|operation| {
                let receipt = operation.receipt;
                settle_operation(kernel, &receipt, &outcome, None)
            }),
            RetentionKey::Review(id) => registry.finish_result_review(id, &outcome).map(|changed| {
                if changed { crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows()); }
            }),
        };
        if let Err(error) = result { tracing::error!(?key, %error, "captured result retry failed"); }
    }
    Ok(())
}

/// Finish retained projections at startup without invoking kaish or hooks.
/// A committed receipt plus terminal output proves that output was projected;
/// preserve any subsequent user edits.
pub(crate) fn recover_settlements(kernel: &Kernel) -> Result<usize, String> {
    let pending = kernel.shell_operations().pending_projections()?;
    for operation in &pending {
        let receipt = &operation.receipt;
        let context = receipt.context_id;
        let outcome = kernel.shell_operations().outcome(&receipt.operation_id, context)?
            .ok_or_else(|| format!("shell operation {} lost its pending outcome", receipt.operation_id))?;
        let blocks = kernel.blocks();
        if !blocks.contains(context) { blocks.load_one_from_db(context).map_err(|e| e.to_string())?; }
        let output = blocks.get_block_snapshot(context, &receipt.output_block_id).map_err(|e| e.to_string())?
            .ok_or_else(|| format!("shell operation {} lost its output block", receipt.operation_id))?;
        if operation.completed_at.is_some() && matches!(output.status, Status::Done | Status::Error) {
            kernel.shell_operations().complete_outcome(&receipt.operation_id, &receipt.output_block_id, &outcome)?;
            let command = blocks.get_block_snapshot(context, &receipt.command_block_id).map_err(|e| e.to_string())?
                .ok_or_else(|| format!("shell operation {} lost its command block", receipt.operation_id))?;
            if !matches!(command.status, Status::Done | Status::Error) {
                blocks.set_status(context, &receipt.command_block_id, outcome.block_status()).map_err(|e| e.to_string())?;
            }
            kernel.shell_operations().finish_projection(&receipt.operation_id)?;
        } else {
            settle_operation(kernel, receipt, &outcome, None)?;
        }
    }
    Ok(pending.len())
}

/// Settle interrupted operations at startup, before any writer can resume.
/// Without a captured outcome, preserve observations and report uncertainty;
/// neither kaish nor hooks run, and no exit code is inferred.
/// A missing pair or failed acceptance aborts startup; an incomplete recovery
/// must not admit writers against inconsistent blocks and receipts.
pub(crate) fn recover_unfinished(kernel: &Kernel) -> Result<usize, String> {
    let unfinished = kernel.shell_operations().unfinished_without_outcome()?;
    for operation in &unfinished {
        let receipt = &operation.receipt;
        let context = receipt.context_id;
        let blocks = kernel.blocks();
        if !blocks.contains(context) { blocks.load_one_from_db(context).map_err(|e| e.to_string())?; }
        let output = blocks.get_block_snapshot(context, &receipt.output_block_id).map_err(|e| e.to_string())?
            .ok_or_else(|| format!("shell operation {} lost its output block", receipt.operation_id))?;
        let reason = "The kernel restarted before the command outcome was recorded. Execution may have begun; source was not run again.";
        let mut envelope = kaijutsu_types::shell_envelope::ShellEnvelope::new(kaijutsu_types::shell_envelope::ShellStatus::Error);
        envelope.stdout = output.content.clone();
        envelope.stderr = output.stderr.clone().unwrap_or_default();
        envelope.data = output.output.as_ref().map(|data| data.to_json());
        envelope.block_id = Some(receipt.output_block_id.to_key());
        envelope.ask_id = receipt.ask_id.clone();
        envelope.content_type = Some(output.content_type.as_mime().into());
        envelope.ephemeral = Some(output.ephemeral);
        envelope.error = Some(reason.into());
        let mut stderr = envelope.stderr.clone();
        if !stderr.is_empty() && !stderr.ends_with('\n') { stderr.push('\n'); }
        stderr.push_str(reason);
        let fields = crate::block_store::ShellResultFields {
            stderr: Some(stderr), output: output.output, content_type: output.content_type,
            exit_code: None, ephemeral: None,
        };
        blocks.settle_tool_result_recorded(context, &receipt.command_block_id, &receipt.output_block_id,
            crate::block_store::ToolResultUpdate { content: None, model: Default::default(), status: Status::Error, is_error: true,
                author: PrincipalId::system(), ansi: None, shell: Some(fields) }, |db| {
                crate::shell_operations::ShellOperationRegistry::complete_record_in(db, &receipt.operation_id, envelope, None)
                    .map(|_| ()).map_err(crate::kernel_db::KernelDbError::Validation)
            }).map_err(|e| e.to_string())?;
    }
    Ok(unfinished.len())
}

/// Detect an in-shell context switch, tell the sink about it, and report the
/// new context id. The transport owns its connection-local map.
async fn context_switched(
    kaish: &EmbeddedKaish,
    started_at: ContextId,
    sink: ContextSwitchSink<'_>,
) -> Option<ContextId> {
    match kaish.context_id() {
        Some(new_id) if new_id != started_at => {
            match sink {
                Some(record) => record(new_id).await,
                None => tracing::info!(
                    "shell run: the command switched to context {new_id} and there is no \
                     session map to move with it; the run stays reported against {started_at}"
                ),
            }
            Some(new_id)
        }
        _ => None,
    }
}

/// Run `code` in `kaish` and fill the admitted receipt's authored pair.
///
/// Keep the receipt from admission through settlement without reloading it.
/// Hooks and durable shell state settle before projections publish completion.
/// A persistence failure is returned explicitly.
pub async fn run_into_blocks(
    kaish: &EmbeddedKaish,
    code: &str,
    receipt: &crate::shell_operations::ShellOperationReceipt,
    kernel: &Arc<Kernel>,
    call_ctx: &crate::mcp::CallContext,
    mut run: CommandRunOptions<'_>,
) -> Result<CommandOutcome, String> {
    // Let other accepted work make progress before entering the interpreter.
    tokio::task::yield_now().await;
    let context = receipt.context_id;
    let manager = kernel.context_job_manager(context);
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let job = manager.register(code.to_owned(), receiver).await;
    let cancel = run.cancel.clone().unwrap_or_default();
    manager.set_cancel_token(job, cancel.clone()).await;
    let mut options = kaish_kernel::ExecuteOptions::new()
        .with_cancel_token(cancel)
        .with_vars(call_ctx.inv.shell_vars());
    if let Some(stdin) = run.stdin.take() { options = options.with_stdin(stdin); }
    let prepared = async {
        kernel.shell_operations().attach_job(&receipt.operation_id, job, manager.clone())?;
        if call_ctx.require_context().map_err(|e| e.to_string())? != context {
            return Err("command invocation context does not match its admission receipt".to_string());
        }
        if matches!(run.job_output, CommandJobOutput::LiveExecution) {
            Ok(Some(manager.streams(job).await.ok_or("tracked command lost its output streams")?))
        } else { Ok(None) }
    }.await;
    let streams = match prepared {
        Ok(streams) => streams,
        Err(error) => {
            let mut outcome = CommandOutcome::new(CommandExecution::NotRun, 0);
            outcome.settlement_error = Some(error);
            let failure = outcome.exec_result();
            let settled = settle_operation(kernel, receipt, &outcome, None);
            manager.finalize_streams(job, &failure).await;
            let _ = sender.send(failure);
            return settled.map(|()| outcome);
        }
    };
    if let Some(ready) = run.job_ready.take() { let _ = ready.send(()); }
    let job_output = run.job_output;
    let attempt = capture_and_review(kaish, code, kernel, context, call_ctx,
        Some(receipt.clone()), options, run, streams).await;
    let outcome = &attempt.outcome;
    let settled = attempt.review.settle(outcome);
    let result = outcome.exec_result();
    let streams_result = match job_output {
        CommandJobOutput::LiveExecution => CommandOutcome::new(outcome.execution.clone(), outcome.elapsed_ms).exec_result(),
        CommandJobOutput::Settled => result.clone(),
    };
    // `JobManager::finalize_streams` only closes the streams; live
    // publication belongs to `Kernel::execute_background_with_options`, which
    // this settled path does not call. A stream that was not written live is
    // written here from the settled result before closing, stdout and stderr
    // alike.
    if let Some(streams) = manager.streams(job).await {
        if streams.stdout.stats().await.total_written == 0 {
            match streams_result.out_bytes() {
                Some(bytes) => streams.stdout.write(bytes).await,
                None => streams.stdout.write(streams_result.text_out().as_bytes()).await,
            }
        }
        if streams.stderr.stats().await.total_written == 0 {
            streams.stderr.write(streams_result.err.as_bytes()).await;
        }
    }
    manager.finalize_streams(job, &streams_result).await;
    let _ = sender.send(result);
    attempt.finish(settled)
}

/// Execute without admitting a new transcript pair. A recorded model call
/// links workspace diffs to its existing call block. A result review retains
/// an audit record only when it opens an ask.
pub async fn run_without_blocks(
    kaish: &EmbeddedKaish,
    code: &str,
    kernel: &Arc<Kernel>,
    call_ctx: &crate::mcp::CallContext,
    mut run: CommandRunOptions<'_>,
) -> Result<CommandOutcome, String> {
    let mut options = kaish_kernel::ExecuteOptions::default().with_vars(call_ctx.inv.shell_vars());
    if let Some(stdin) = run.stdin.take() { options = options.with_stdin(stdin); }
    if let Some(cancel) = run.cancel.clone() { options.cancel_token = Some(cancel); }
    let context = call_ctx.require_context().map_err(|e| e.to_string())?;
    let attempt = capture_and_review(kaish, code, kernel, context, call_ctx,
        None, options, run, None).await;
    let settled = attempt.review.settle(&attempt.outcome);
    attempt.finish(settled)
}

struct CommandAttempt {
    outcome: CommandOutcome,
    review: super::result_review::CommandResultReview,
    panic: Option<Box<dyn std::any::Any + Send>>,
}

impl CommandAttempt {
    fn finish(self, settled: Result<(), String>) -> Result<CommandOutcome, String> {
        if let Some(panic) = self.panic {
            if let Err(error) = settled { tracing::error!("could not settle panicked command: {error}"); }
            std::panic::resume_unwind(panic);
        }
        settled.map(|()| self.outcome)
    }
}

/// Catch unwinding only to finish the command's durable record and projections.
/// The caller resumes the original panic after settlement; no hooks run after
/// an execution panic, and source is never retried.
#[allow(clippy::too_many_arguments)]
async fn capture_and_review(
    kaish: &EmbeddedKaish, code: &str, kernel: &Arc<Kernel>, context: ContextId,
    call: &crate::mcp::CallContext,
    receipt: Option<crate::shell_operations::ShellOperationReceipt>,
    options: kaish_kernel::ExecuteOptions, run: CommandRunOptions<'_>,
    streams: Option<kaish_kernel::scheduler::JobStreams>,
) -> CommandAttempt {
    let started = std::time::Instant::now();
    let cancel = options.cancel_token.clone().unwrap_or_default();
    let write_recorder = receipt.as_ref().map(|receipt| receipt.command_block_id)
        .or(call.inv.tool_call)
        .map(|command| {
            let spill_root = kernel.cas().config().base_path.with_file_name("workbench-spill");
            (command, WriteRecorder::start_in(kernel.blocks().clone(), command, spill_root))
        });
    let mut captured_outcome = None;
    let captured = std::panic::AssertUnwindSafe(Box::pin(capture_command(kaish, code, options,
        kernel, context, run.context_switch, run.state_writeback, streams, &run.check,
        write_recorder.as_ref().map(|(_, recorder)| recorder),
        &mut captured_outcome))).catch_unwind().await;
    if let Some((command, recorder)) = write_recorder
        && let Err(error) = recorder.finish().await
    {
        tracing::error!(%command, %error, "could not finish publishing workspace diffs");
        let notice = "Could not finish publishing workspace diffs for this command. Its successful file writes are on disk.";
        if let Err(error) = kernel.blocks().insert_block_as(command.context_id, Some(&command), Some(&command),
            Role::System, BlockKind::Notification, notice, Status::Done, ContentType::Plain,
            Some(PrincipalId::system()))
        {
            tracing::error!(%command, %error, "could not publish the workspace diff failure notice");
        }
    }
    let (mut outcome, mut panic) = match captured {
        Ok(()) => (captured_outcome.expect("completed capture supplies its outcome"), None),
        Err(panic) => {
            let outcome = match captured_outcome {
                Some(mut outcome) => {
                    outcome.settlement_error = Some("Command state publication panicked; captured execution was not repeated.".into());
                    outcome
                }
                None => CommandOutcome::new(CommandExecution::Fault(
                    "Command execution panicked before a result was captured; side effects may have occurred. Source was not repeated.".into()),
                    started.elapsed().as_millis() as u64),
            };
            (outcome, Some(panic))
        }
    };
    let review = super::result_review::CommandResultReview::new(kernel.clone(), call.clone(),
        receipt, outcome.clone(), cancel, run.review_notices);
    if panic.is_none() {
        match std::panic::AssertUnwindSafe(Box::pin(finish_result_hooks(&mut outcome, code, kernel, call, run.hooks, &review)))
            .catch_unwind().await {
            Ok(true) => outcome.elapsed_ms = started.elapsed().as_millis() as u64,
            Ok(false) => {}
            Err(payload) => {
                outcome = review.interrupted_outcome("Result processing panicked; captured execution was not repeated.");
                panic = Some(payload);
            }
        }
    }
    CommandAttempt { outcome, review, panic }
}

#[allow(clippy::too_many_arguments)]
async fn capture_command(
    kaish: &EmbeddedKaish,
    code: &str,
    options: kaish_kernel::ExecuteOptions,
    kernel: &Arc<Kernel>,
    context_id: ContextId,
    context_switch: CommandContextSwitch<'_>,
    state_writeback: ShellStateWriteBack,
    streams: Option<kaish_kernel::scheduler::JobStreams>,
    check: &crate::council::programs::RunCheck,
    recorder: Option<&WriteRecorder>,
    captured: &mut Option<CommandOutcome>,
) {
    if options.cancel_token.as_ref().is_some_and(|cancel| cancel.is_cancelled()) {
        let mut outcome = CommandOutcome::new(CommandExecution::NotRun, 0);
        outcome.settlement_error = Some("Command was cancelled before execution.".into());
        *captured = Some(outcome);
        return;
    }
    let held = match crate::council::programs::verify_judged(kernel.vfs().as_ref(), &check.files).await {
        Ok(()) => check.still_holds(kernel, context_id).await,
        Err(_) if check.approved => Err(check.changed("a script this command runs")),
        changed => changed,
    };
    kaish.hold_scripts(check.scripts.clone());
    if let Err(changed) = held {
        *captured = Some(CommandOutcome::new(CommandExecution::Rejected(changed), 0));
        return;
    }
    // A person approved the values the ask showed, so the run gets those.
    // Before the snapshot below, so they are not saved as the context's own.
    if check.approved
        && let Err(error) = kaish.apply_ask_env(&check.values).await
    {
        let why = format!("the values this approval recorded could not be restored, so nothing ran: {error:#}");
        *captured = Some(CommandOutcome::new(CommandExecution::Rejected(why), 0));
        return;
    }
    // Persist only this invocation's cwd/export changes to the context.
    let state_before = snapshot_shell_state(kaish).await;

    let started = std::time::Instant::now();
    let result = match (streams, recorder) {
        (Some(streams), _) => Box::pin(execute_with_job_output(kaish, code, options, streams, recorder)).await,
        (None, Some(recorder)) => kaish.execute_with_options_captured(code, options, recorder).await,
        (None, None) => kaish.execute_with_options(code, options).await,
    };
    *captured = Some(CommandOutcome::from_execution(result, started.elapsed().as_millis() as u64));
    let outcome = captured.as_mut().expect("execution supplied its outcome");

    // A context switch saves the outgoing state itself. Its snapshots span
    // two contexts, so only runs that stayed put write back this diff.
    match if let CommandContextSwitch::Publish(sink) = context_switch {
        context_switched(kaish, context_id, sink).await
    } else { kaish.context_id().filter(|id| *id != context_id) } {
        Some(new_context_id) => {
            tracing::info!(
                "shell_execute: context switched {} → {}",
                context_id,
                new_context_id
            );
            if matches!(context_switch, CommandContextSwitch::Publish(_)) {
                kernel.block_flows().publish(crate::flows::BlockFlow::ContextSwitched { context_id: new_context_id });
            }
        }
        None if matches!(state_writeback, ShellStateWriteBack::Persist) => {
            let state_after = snapshot_shell_state(kaish).await;
            match persist_shell_state(kernel.kernel_db(), context_id, &state_before, &state_after) {
                Ok(()) => {
                    outcome.cwd = state_after.changed_cwd(&state_before);
                    outcome.warning = kaijutsu_types::shell_envelope::root_cwd_warning(state_after.cwd());
                }
                Err(error) => {
                    tracing::error!("shell state write failed: {error}");
                    outcome.settlement_error = Some(error);
                }
            }
        }
        // The shell's state is discarded, so its next call starts where this
        // one did.
        None => outcome.warning = kaijutsu_types::shell_envelope::root_cwd_warning(state_before.cwd()),
    }
}

async fn execute_with_job_output(
    kaish: &EmbeddedKaish, code: &str, options: kaish_kernel::ExecuteOptions,
    streams: kaish_kernel::scheduler::JobStreams,
    recorder: Option<&WriteRecorder>,
) -> Result<kaish_kernel::interpreter::ExecResult, kaish_kernel::KernelError> {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<kaish_kernel::interpreter::ExecResult>();
    let mut on_output = move |result: &kaish_kernel::interpreter::ExecResult| {
        sender.send(result.clone()).expect("command output receiver lives through execution");
    };
    let execute = async {
        let result = std::panic::AssertUnwindSafe(async {
            match recorder {
                Some(recorder) => kaish.execute_with_options_streaming_captured(code, options, &mut on_output, recorder).await,
                None => kaish.execute_with_options_streaming(code, options, &mut on_output).await,
            }
        }).catch_unwind().await;
        drop(on_output);
        result
    };
    let write = async {
        while let Some(result) = receiver.recv().await {
            match result.out_bytes() {
                Some(bytes) => streams.stdout.write(bytes).await,
                None => streams.stdout.write(result.text_out().as_bytes()).await,
            }
            streams.stderr.write(result.err.as_bytes()).await;
        }
    };
    let (result, ()) = tokio::join!(execute, write);
    let result = match result { Ok(result) => result, Err(panic) => std::panic::resume_unwind(panic) };
    if let Ok(result) = &result {
        match result.code {
            124 => streams.stderr.write(b"background job timed out\n").await,
            130 => streams.stderr.write(b"background job cancelled\n").await,
            _ => {}
        }
    }
    result
}

async fn finish_result_hooks(
    outcome: &mut CommandOutcome, code: &str, kernel: &Kernel,
    call: &crate::mcp::CallContext, invocation: Option<CommandHooks<'_>>,
    review: &super::result_review::CommandResultReview,
) -> bool {
    if review.cancel.is_cancelled() && match &outcome.execution {
        CommandExecution::NotRun => true,
        CommandExecution::Completed(result) => result.original_code.unwrap_or(result.code) == 130,
        _ => false,
    } {
        // Cancellation already settled execution. Do not invent a hook refusal
        // or start result hooks after their owner has stopped.
        return true;
    }
    if let Some(hook) = &invocation && hook.tracked_check {
        // This check was admitted with no result hooks. Never start a newly
        // installed hook on a possibly archived lease or expose unchecked
        // output. Take the settlement decision under the table read lock.
        let hooks = hook.broker.hooks().read().await;
        if !hooks.post_call.entries.is_empty() || !hooks.on_error.entries.is_empty() {
            *outcome = CommandOutcome::new(CommandExecution::Fault(
                "Check output withheld: result policy changed during execution. The check was not repeated.".into(),
            ), outcome.elapsed_ms);
        }
        return true;
    }
    // Active hook execution owns cleanup. Signal it through the shared token
    // and await its return before retaining the terminal command outcome.
    Box::pin(apply_result_hooks(outcome, code, kernel, call, invocation, review)).await;
    let completed = !review.cancel.is_cancelled();
    if !completed { *outcome = review.interrupted_outcome("Result processing was cancelled; captured execution was not repeated."); }
    completed
}

async fn apply_result_hooks(
    outcome: &mut CommandOutcome,
    code: &str,
    kernel: &Kernel,
    call_ctx: &crate::mcp::CallContext,
    invocation: Option<CommandHooks<'_>>,
    review: &super::result_review::CommandResultReview,
) {
    let direct = crate::mcp::Broker::shell_hook_params(code);
    let (broker, params) = invocation.as_ref().map_or((kernel.broker().as_ref(), &direct), |hook| (hook.broker, hook.params));
    let verdict = match &outcome.execution {
        CommandExecution::Completed(result) => {
            let result = if let Some(hook) = &invocation {
                let mut result = super::command_result::shell_envelope_to_tool_result(outcome.envelope());
                if crate::mcp::broker::estimate_result_size(&result) > hook.max_result_bytes {
                    crate::mcp::broker::truncate_result_to_budget(&mut result, hook.max_result_bytes);
                }
                result
            } else { exec_result_to_hook_tool_result(result) };
            broker.result_post_call_hooks(params, call_ctx, &result, Some(review), &review.cancel).await
        }
        CommandExecution::Rejected(error) | CommandExecution::Fault(error) => broker.result_error_hooks(
            params, call_ctx, &crate::mcp::McpError::Protocol(error.clone()), Some(review), &review.cancel).await,
        CommandExecution::NotRun => unreachable!("a completed invocation has an execution outcome"),
    };
    outcome.apply_hook(verdict);
}

#[cfg(test)]
mod fill_tests {
    use super::*;
    use crate::Kernel;
    use crate::block_store::DocumentKind;

    #[tokio::test]
    async fn a_foreground_model_shell_write_finishes_its_diff_without_an_operation_receipt() {
        let kernel = Arc::new(Kernel::new_ephemeral("model-write-diff").await);
        let context = ContextId::new();
        let documents = kernel.blocks();
        documents.create_document(context, DocumentKind::Conversation, None).unwrap();
        let command = documents.insert_tool_call(context, None, None, "shell_write",
            serde_json::json!({}), None).unwrap();
        let output = documents.insert_tool_result_as(context, &command, Some(&command), "",
            Status::Running, None, None, None, None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        assert!(kernel.mount("/workbench-test", crate::vfs::LocalBackend::new(dir.path()).workspace()).await);
        let kaish = EmbeddedKaish::build(
            crate::runtime::embedded_kaish::ShellSpec::new("model-write-diff", documents.clone(), kernel.clone(), crate::runtime::context_shell::ShellIdentity {
                requester: PrincipalId::system(), performer: PrincipalId::system(), reviewer: None,
                context, session: kaijutsu_types::SessionId::new(),
            }),
            |_, _, _| {},
        ).unwrap();
        let mut call = crate::mcp::CallContext::new(PrincipalId::system(), context, kaijutsu_types::SessionId::new(), kernel.id());
        call.publishes_pair = true;
        call.inv.tool_call = Some(command);

        let outcome = run_without_blocks(&kaish, "echo model-edit | tee /workbench-test/example.txt; exit 7",
            &kernel, &call, CommandRunOptions::default()).await.unwrap();
        assert_eq!(outcome.exec_result().code, 7);
        assert_eq!(std::fs::read(dir.path().join("example.txt")).unwrap(), b"model-edit\n");
        assert!(kernel.shell_operations().list_for_context(context).unwrap().is_empty());
        assert_eq!(documents.get_block_snapshot(context, &output).unwrap().unwrap().status, Status::Running);
        assert!(documents.block_snapshots(context).unwrap().iter().any(|block|
            block.parent_id == Some(command) && block.content_type == ContentType::Diff
                && block.content.lines().any(|line| line == "+model-edit")));
    }

    struct PanicBuiltin;

    #[async_trait::async_trait]
    impl kaish_kernel::Tool for PanicBuiltin {
        fn name(&self) -> &str { "panic-test" }
        fn schema(&self) -> kaish_kernel::tools::ToolSchema {
            kaish_kernel::tools::ToolSchema::new("panic-test", "Panic during command execution")
        }
        async fn execute(&self, _: kaish_kernel::tools::ToolArgs, _: &mut dyn kaish_kernel::tools::ToolCtx) -> kaish_kernel::interpreter::ExecResult {
            panic!("execution panic sentinel");
        }
    }

    struct PanicHook;

    #[async_trait::async_trait]
    impl crate::mcp::Hook for PanicHook {
        async fn invoke(&self, _: &crate::mcp::KernelCallParams, _: &crate::mcp::CallContext, _cancel: &tokio_util::sync::CancellationToken) -> crate::mcp::McpResult<()> {
            panic!("hook panic sentinel");
        }
    }

    #[tokio::test]
    async fn panics_settle_the_captured_outcome_and_job_before_unwinding() {
        use futures::FutureExt;
        use crate::mcp::{HookAction, HookBody, HookEntry, HookId};
        for during_hook in [false, true] {
            let kernel = Arc::new(Kernel::new_ephemeral("panic-settlement").await);
            let ctx = ContextId::new();
            let documents = kernel.blocks();
            documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
            let command = documents.insert_tool_call(ctx, None, None, "shell_write", serde_json::json!({}), None).unwrap();
            let output = documents.insert_tool_result(ctx, &command, Some(&command), "", false, None, None).unwrap();
            let code = if during_hook { "echo captured" } else { "echo observed; panic-test" };
            let receipt = kernel.shell_operations().register(ctx, PrincipalId::system(), PrincipalId::system(), command, output, code, None).unwrap();
            let kaish = EmbeddedKaish::build(
                crate::runtime::embedded_kaish::ShellSpec::new("panic-settlement", documents.clone(), kernel.clone(), crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(), reviewer: None, context: ctx, session: kaijutsu_types::SessionId::new() }),
                |_, _, tools| { tools.register(PanicBuiltin); },
            ).unwrap();
            if during_hook {
                kernel.broker().hooks().write().await.post_call.entries.push(HookEntry {
                    id: HookId("panic-test".into()), match_instance: None, match_tool: None,
                    match_context: Some(ctx), match_principal: None, priority: 0, kaish_script_id: None,
                    action: HookAction::Invoke(HookBody::Builtin { name: "panic-test".into(), hook: Arc::new(PanicHook) }),
                });
            }
            let call = crate::mcp::CallContext::new(PrincipalId::system(), ctx, kaijutsu_types::SessionId::new(), kernel.id());
            let panic = std::panic::AssertUnwindSafe(run_into_blocks(&kaish, code, &receipt,
                &kernel, &call, CommandRunOptions { job_output: CommandJobOutput::LiveExecution, ..Default::default() }))
                .catch_unwind().await.expect_err("settlement must not swallow the panic");
            assert_eq!(panic.downcast_ref::<&str>().copied(), Some(if during_hook { "hook panic sentinel" } else { "execution panic sentinel" }));
            let state = kernel.shell_operations().get(&receipt.operation_id, ctx).unwrap().unwrap();
            assert!(state.completed_at.is_some(), "panic must not strand a Running receipt");
            let outcome = kernel.shell_operations().outcome(&receipt.operation_id, ctx).unwrap().unwrap();
            assert!(outcome.envelope().is_error());
            assert_eq!(outcome.envelope().exit_code, None);
            match &outcome.execution {
                CommandExecution::Completed(raw) if during_hook => assert_eq!(raw.text_out(), "captured\n"),
                CommandExecution::Fault(reason) if !during_hook => assert!(reason.contains("panicked")),
                other => panic!("incorrect panic capture: {other:?}"),
            }
            for block in [&command, &output] { assert_eq!(documents.get_block_snapshot(ctx, block).unwrap().unwrap().status, Status::Error); }
            let jobs = kernel.context_job_manager(ctx);
            let job = jobs.list().await.into_iter().find(|job| Some(job.id.to_string()) == state.receipt.job_id).unwrap();
            assert_eq!(jobs.wait(job.id).await.unwrap(), outcome.exec_result());
            let streams = jobs.streams(job.id).await.unwrap();
            assert!(streams.stdout.is_closed().await && streams.stderr.is_closed().await);
            assert_eq!(streams.stdout.read().await, if during_hook { b"captured\n" } else { b"observed\n" });
        }
    }

    #[tokio::test]
    async fn a_state_publication_panic_preserves_captured_execution() {
        use futures::FutureExt;
        let kernel = Arc::new(Kernel::new_ephemeral("panic-after-capture").await);
        let ctx = ContextId::new();
        let documents = kernel.blocks();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let command = documents.insert_tool_call(ctx, None, None, "shell_write", serde_json::json!({}), None).unwrap();
        let output = documents.insert_tool_result(ctx, &command, Some(&command), "", false, None, None).unwrap();
        let receipt = kernel.shell_operations().register(ctx, PrincipalId::system(), PrincipalId::system(), command, output, "echo captured", None).unwrap();
        let kaish = EmbeddedKaish::new("panic-after-capture", documents.clone(), kernel.clone(), None).unwrap();
        kaish.set_context_id(ContextId::new());
        let call = crate::mcp::CallContext::new(PrincipalId::system(), ctx, kaijutsu_types::SessionId::new(), kernel.id());
        let publish = |_| -> futures::future::LocalBoxFuture<'_, ()> {
            Box::pin(async {
                tokio::task::yield_now().await;
                panic!("state publication panic sentinel");
            })
        };
        let result = std::panic::AssertUnwindSafe(run_into_blocks(&kaish, "echo captured", &receipt,
            &kernel, &call, CommandRunOptions { context_switch: CommandContextSwitch::Publish(Some(&publish)), ..Default::default() }))
            .catch_unwind().await;
        assert!(result.is_err());
        let outcome = kernel.shell_operations().outcome(&receipt.operation_id, ctx).unwrap().unwrap();
        assert!(outcome.envelope().is_error());
        let CommandExecution::Completed(raw) = outcome.execution else { panic!("panic after execution discarded its capture") };
        assert_eq!(raw.text_out(), "captured\n");
    }

    #[tokio::test]
    async fn a_cancelled_admission_does_not_enter_kaish() {
        let kernel = Arc::new(Kernel::new_ephemeral("cancelled-admission").await);
        let ctx = ContextId::new();
        let kaish = EmbeddedKaish::new("cancelled-admission", kernel.blocks().clone(), kernel.clone(), None).unwrap();
        kaish.set_context_id(ctx);
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let call = crate::mcp::CallContext::new(PrincipalId::system(), ctx, kaijutsu_types::SessionId::new(), kernel.id());
        let outcome = run_without_blocks(&kaish, "export SHOULD_NOT_RUN=yes", &kernel, &call,
            CommandRunOptions { cancel: Some(cancel), ..Default::default() })
            .await.unwrap();
        assert!(matches!(outcome.execution, CommandExecution::NotRun), "cancelled admission must not start execution");
        assert!(outcome.envelope().is_error());
        assert!(kaish.get_var("SHOULD_NOT_RUN").await.is_none());

        kernel.blocks().create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let command = kernel.blocks().insert_tool_call(ctx, None, None, "shell_write", serde_json::json!({}), None).unwrap();
        let output = kernel.blocks().insert_tool_result(ctx, &command, Some(&command), "", false, None, None).unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let receipt = kernel.shell_operations().register(ctx, PrincipalId::system(), PrincipalId::system(),
            command, output, "echo should-not-run", None).unwrap();
        let outcome = run_into_blocks(&kaish, "echo should-not-run", &receipt,
            &kernel, &call, CommandRunOptions { cancel: Some(cancel), ..Default::default() }).await.unwrap();
        assert!(matches!(outcome.execution, CommandExecution::NotRun), "an admitted command must still honor cancellation");
        assert_eq!(kernel.blocks().get_block_snapshot(ctx, &output).unwrap().unwrap().status, Status::Error);
    }

    #[tokio::test]
    async fn execution_setup_faults_settle_admission_and_job_without_running_source() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        for fault in ["context", "attachment"] {
            let kernel = Arc::new(Kernel::new_ephemeral("execution-setup-fault").await);
            let context = ContextId::new();
            let documents = kernel.blocks();
            documents.create_document(context, DocumentKind::Conversation, None).unwrap();
            let source = "export SHOULD_NOT_RUN=yes";
            let receipt = documents.start_shell_operation(crate::shell_operations::ShellOperationStart {
                notify: false, issuing_epoch: None, context, principal: PrincipalId::system(), actor: PrincipalId::system(), source,
                tool: "shell", input: serde_json::json!({"code": source}), kind: kaijutsu_types::ToolKind::Shell,
                role: kaijutsu_types::Role::User, excluded: false, status: Status::Running, ask: None,
            }).unwrap();
            let kaish = EmbeddedKaish::new("execution-setup-fault", documents.clone(), kernel.clone(), None).unwrap();
            kaish.set_context_id(context);
            let call = crate::mcp::CallContext::new(PrincipalId::system(),
                if fault == "context" { ContextId::new() } else { context }, kaijutsu_types::SessionId::new(), kernel.id());
            if fault == "attachment" {
                kernel.kernel_db().lock().conn_for_ledger().execute_batch(
                    "CREATE TRIGGER fail_job_attachment BEFORE UPDATE OF job_id ON shell_operations BEGIN SELECT RAISE(ABORT, 'injected job attachment fault'); END;"
                ).unwrap();
            }
            kernel.kernel_db().lock().conn_for_test_mut().authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                AuthAction::Read { table_name: "shell_operations", column_name: "source", .. } => Authorization::Deny,
                _ => Authorization::Allow,
            })).unwrap();
            let outcome = run_into_blocks(&kaish, source, &receipt, &kernel, &call, CommandRunOptions::default()).await.unwrap();
            assert!(matches!(outcome.execution, CommandExecution::NotRun));
            assert!(outcome.settlement_error.as_deref().unwrap().contains(
                if fault == "context" { "context does not match" } else { "injected job attachment fault" }));
            assert!(kaish.get_var("SHOULD_NOT_RUN").await.is_none());
            let jobs = kernel.context_job_manager(context);
            let job = jobs.list().await.into_iter().next().unwrap();
            assert_eq!(tokio::time::timeout(std::time::Duration::from_secs(1), jobs.wait(job.id)).await.unwrap().unwrap(), outcome.exec_result());
            let streams = jobs.streams(job.id).await.unwrap();
            assert!(streams.stdout.is_closed().await && streams.stderr.is_closed().await);
            kernel.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();
            assert!(kernel.shell_operations().get(&receipt.operation_id, context).unwrap().unwrap().completed_at.is_some());
            assert_eq!(documents.get_block_snapshot(context, &receipt.output_block_id).unwrap().unwrap().status, Status::Error);
        }
    }

    #[tokio::test]
    async fn a_request_timeout_settles_as_exit_124_with_the_job_stderr_note() {
        let policy = kaijutsu_types::TimeoutPolicy {
            kaish_request_timeout: std::time::Duration::from_millis(150),
            ..Default::default()
        };
        let kernel = Arc::new(Kernel::new_ephemeral("request-timeout").await.with_timeouts(policy));
        let ctx = ContextId::new();
        let documents = kernel.blocks();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let command = documents.insert_tool_call(ctx, None, None, "shell_write", serde_json::json!({}), None).unwrap();
        let output = documents.insert_tool_result(ctx, &command, Some(&command), "", false, None, None).unwrap();
        let receipt = kernel.shell_operations().register(ctx, PrincipalId::system(), PrincipalId::system(), command, output, "sleep 30", None).unwrap();
        let kaish = EmbeddedKaish::new("request-timeout", documents.clone(), kernel.clone(), None).unwrap();
        kaish.set_context_id(ctx);
        let call = crate::mcp::CallContext::new(PrincipalId::system(), ctx, kaijutsu_types::SessionId::new(), kernel.id());
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), run_into_blocks(&kaish, "sleep 30", &receipt,
            &kernel, &call, CommandRunOptions { job_output: CommandJobOutput::LiveExecution, ..Default::default() }))
            .await.expect("the request timeout must end a 30 second sleep").unwrap();
        assert_eq!(outcome.envelope().exit_code, Some(124));
        assert!(outcome.envelope().is_error());
        let state = kernel.shell_operations().get(&receipt.operation_id, ctx).unwrap().unwrap();
        assert!(state.completed_at.is_some());
        for block in [&command, &output] { assert_eq!(documents.get_block_snapshot(ctx, block).unwrap().unwrap().status, Status::Error); }
        let jobs = kernel.context_job_manager(ctx);
        let job = jobs.list().await.into_iter().find(|job| Some(job.id.to_string()) == state.receipt.job_id).unwrap();
        assert_eq!(jobs.wait(job.id).await.unwrap().code, 124);
        let streams = jobs.streams(job.id).await.unwrap();
        assert!(String::from_utf8(streams.stderr.read().await).unwrap().contains("background job timed out\n"));
    }

    #[tokio::test]
    async fn cancelling_a_running_command_settles_as_exit_130_in_every_record() {
        let kernel = Arc::new(Kernel::new_ephemeral("cancel-contract").await);
        let dir = tempfile::tempdir().unwrap();
        assert!(kernel.mount("/workbench-test", crate::vfs::LocalBackend::new(dir.path()).workspace()).await);
        let ctx = ContextId::new();
        let documents = kernel.blocks();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let command = documents.insert_tool_call(ctx, None, None, "shell_write", serde_json::json!({}), None).unwrap();
        let output = documents.insert_tool_result(ctx, &command, Some(&command), "", false, None, None).unwrap();
        let code = "echo saved > /workbench-test/example.txt; echo started; sleep 30; echo never";
        let receipt = kernel.shell_operations().register(ctx, PrincipalId::system(), PrincipalId::system(), command, output, code, None).unwrap();
        let kaish = EmbeddedKaish::new("cancel-contract", documents.clone(), kernel.clone(), None).unwrap();
        kaish.set_context_id(ctx);
        let call = crate::mcp::CallContext::new(PrincipalId::system(), ctx, kaijutsu_types::SessionId::new(), kernel.id());
        let cancel = tokio_util::sync::CancellationToken::new();
        let run = run_into_blocks(&kaish, code, &receipt, &kernel, &call,
            CommandRunOptions { cancel: Some(cancel.clone()), job_output: CommandJobOutput::LiveExecution, ..Default::default() });
        let interrupt = async {
            let jobs = kernel.context_job_manager(ctx);
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if let Some(job) = jobs.list().await.into_iter().next() {
                        if jobs.read_stdout(job.id).await.is_some_and(|out| !out.is_empty()) { break; }
                    }
                    tokio::task::yield_now().await;
                }
            }).await.expect("the command starts before it is cancelled");
            cancel.cancel();
        };
        let (outcome, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async { tokio::join!(run, interrupt) })
            .await.expect("cancellation must end a 30 second sleep");
        let outcome = outcome.unwrap();
        assert_eq!(outcome.envelope().exit_code, Some(130));
        assert!(outcome.envelope().is_error());
        assert!(!outcome.envelope().stdout.contains("never"));
        let state = kernel.shell_operations().get(&receipt.operation_id, ctx).unwrap().unwrap();
        assert!(state.completed_at.is_some());
        assert_eq!(state.envelope.as_ref().unwrap().exit_code, Some(130), "the durable receipt agrees with the live outcome");
        for block in [&command, &output] { assert_eq!(documents.get_block_snapshot(ctx, block).unwrap().unwrap().status, Status::Error); }
        assert_eq!(std::fs::read(dir.path().join("example.txt")).unwrap(), b"saved\n");
        assert!(documents.block_snapshots(ctx).unwrap().iter().any(|block|
            block.parent_id == Some(command) && block.content_type == ContentType::Diff
                && block.content.lines().any(|line| line == "+saved")));
        let jobs = kernel.context_job_manager(ctx);
        let job = jobs.list().await.into_iter().find(|job| Some(job.id.to_string()) == state.receipt.job_id).unwrap();
        assert_eq!(jobs.wait(job.id).await.unwrap().code, 130);
        let streams = jobs.streams(job.id).await.unwrap();
        assert!(String::from_utf8(streams.stderr.read().await).unwrap().contains("background job cancelled\n"));
    }

    struct PausedHook {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl crate::mcp::Hook for PausedHook {
        async fn invoke(&self, _: &crate::mcp::KernelCallParams,
            _: &crate::mcp::CallContext, cancel: &tokio_util::sync::CancellationToken) -> crate::mcp::McpResult<()> {
            self.entered.notify_one();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(crate::mcp::McpError::Cancelled),
                _ = self.release.notified() => {}
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_paused_post_call_hook_exposes_no_terminal_until_released() {
        use crate::flows::BlockFlow;
        use crate::mcp::{HookAction, HookBody, HookEntry, HookId};
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(parking_lot::Mutex::new(crate::KernelDb::open(dir.path().join("kernel.db")).unwrap()));
        let workspace = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let flows = Arc::new(crate::flows::FlowBus::new(64));
        let blocks = Arc::new(crate::block_store::BlockStore::with_db_and_flows(db.clone(), workspace, PrincipalId::system(), flows.clone()));
        let kernel = Arc::new(Kernel::with_flows(kaijutsu_types::KernelId::new(), "paused-terminal", flows, dir.path(), blocks, db).await);
        let documents = kernel.blocks().clone();
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let source = "echo captured";
        let receipt = documents.start_shell_operation(crate::shell_operations::ShellOperationStart {
            notify: true, issuing_epoch: None, context: ctx, principal: PrincipalId::system(), actor: PrincipalId::system(), source,
            tool: "shell", input: serde_json::json!({"code": source}), kind: kaijutsu_types::ToolKind::Shell,
            role: kaijutsu_types::Role::User, excluded: false, status: Status::Running, ask: None,
        }).unwrap();
        let pair = [receipt.command_block_id, receipt.output_block_id];
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        kernel.broker().hooks().write().await.post_call.entries.push(HookEntry {
            id: HookId("pause".into()), match_instance: None, match_tool: None, match_context: Some(ctx),
            match_principal: None, priority: 0, kaish_script_id: None,
            action: HookAction::Invoke(HookBody::Builtin { name: "pause".into(),
                hook: Arc::new(PausedHook { entered: entered.clone(), release: release.clone() }) }),
        });
        let kaish = EmbeddedKaish::new("paused-terminal", documents.clone(), kernel.clone(), None).unwrap();
        kaish.set_context_id(ctx);
        let call = crate::mcp::CallContext::new(PrincipalId::system(), ctx, kaijutsu_types::SessionId::new(), kernel.id());
        let mut events = kernel.block_flows().subscribe("block.*");
        let terminal_events = |events: &mut crate::flows::Subscription<BlockFlow>| {
            let mut count = 0;
            while let Some(message) = events.try_recv() {
                if let BlockFlow::StatusChanged { block_id, status, .. } = message.payload {
                    if pair.contains(&block_id) && matches!(status, Status::Done | Status::Error) { count += 1; }
                }
            }
            count
        };
        let notice = || crate::runtime::completion_notice::summary(&kernel.kernel_db().lock(),
            &crate::runtime::completion_notice::Source::Shell(receipt.operation_id.clone())).unwrap().unwrap();
        let run = run_into_blocks(&kaish, source, &receipt, &kernel, &call, CommandRunOptions::default());
        let observe = async {
            tokio::time::timeout(std::time::Duration::from_secs(3), entered.notified()).await.unwrap();
            let state = kernel.shell_operations().get(&receipt.operation_id, ctx).unwrap().unwrap();
            let jobs = kernel.context_job_manager(ctx);
            let job = jobs.list().await.into_iter().find(|job| Some(job.id.to_string()) == state.receipt.job_id).unwrap();
            assert!(state.completed_at.is_none(), "the receipt must not complete while PostCall is paused");
            assert!(kernel.shell_operations().outcome(&receipt.operation_id, ctx).unwrap().is_none(), "no final outcome is retained yet");
            assert!(tokio::time::timeout(std::time::Duration::from_millis(200), jobs.wait(job.id)).await.is_err(),
                "jobs.wait must not resolve before the final outcome");
            assert_eq!(notice()["status"], "pending", "no completion notice may be ready");
            assert_eq!(terminal_events(&mut events), 0, "no terminal block status may be published");
            for block in &pair {
                assert!(!documents.get_block_snapshot(ctx, block).unwrap().unwrap().status.is_terminal());
            }
            release.notify_one();
            job
        };
        let (settled, job) = tokio::join!(run, observe);
        settled.unwrap();
        let jobs = kernel.context_job_manager(ctx);
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), jobs.wait(job.id)).await
            .expect("jobs.wait resolves once the outcome is final").unwrap();
        assert_eq!(result.code, 0);
        assert!(kernel.shell_operations().get(&receipt.operation_id, ctx).unwrap().unwrap().completed_at.is_some());
        assert_eq!(terminal_events(&mut events), 2, "exactly one terminal event per block");
        assert_eq!(terminal_events(&mut events), 0);
        let notice = notice();
        assert_eq!(notice["status"], "ready", "the completion notice is ready exactly once: {notice}");
    }

    #[tokio::test]
    async fn terminal_blocks_wait_for_result_hooks() {
        use crate::mcp::{HookAction, HookBody, HookEntry, HookId, KernelToolResult};
        for code in ["echo real-output", "echo '"] {
            let kernel = Arc::new(Kernel::new_ephemeral("wait-for-result-hooks").await);
            let documents = kernel.blocks().clone();
            let ctx = ContextId::new();
            documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
            let command = documents.insert_tool_call(ctx, None, None, "shell_write", serde_json::json!({}), None).unwrap();
            let output = documents.insert_tool_result(ctx, &command, Some(&command), "waiting", false, None, None).unwrap();
            let receipt = kernel.shell_operations().register(ctx, PrincipalId::system(), PrincipalId::system(),
                command, output, code, None).unwrap();
            for block in [&command, &output] { documents.set_status(ctx, block, Status::Running).unwrap(); }
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let mut hooks = kernel.broker().hooks().write().await;
            let table = if code == "echo real-output" { &mut hooks.post_call } else { &mut hooks.on_error };
            for (name, action) in [
                ("pause", HookAction::Invoke(HookBody::Builtin { name: "pause".into(),
                    hook: Arc::new(PausedHook { entered: entered.clone(), release: release.clone() }) })),
                ("replace", HookAction::ShortCircuit(KernelToolResult::text("synthetic output"))),
            ] {
                table.entries.push(HookEntry { id: HookId(name.into()), match_instance: None,
                    match_tool: None, match_context: None, match_principal: None, action,
                    priority: 0, kaish_script_id: None });
            }
            drop(hooks);
            let kaish = EmbeddedKaish::new("result-hook", documents.clone(), kernel.clone(), None).unwrap();
            kaish.set_context_id(ctx);
            let call_ctx = crate::mcp::CallContext::new(
                PrincipalId::system(), ctx, kaijutsu_types::SessionId::new(), kernel.id());
            let run = run_into_blocks(&kaish, code, &receipt,
                &kernel, &call_ctx, CommandRunOptions::default());
            let observe = async {
                tokio::time::timeout(std::time::Duration::from_secs(3), entered.notified()).await.unwrap();
                let command_status = documents.get_block_snapshot(ctx, &command).unwrap().unwrap().status;
                let output_status = documents.get_block_snapshot(ctx, &output).unwrap().unwrap().status;
                release.notify_one();
                (command_status, output_status)
            };
            let (settled, statuses) = tokio::join!(run, observe);
            settled.unwrap();
            assert_eq!(statuses, (Status::Running, Status::Running), "{code}: hook result is not final yet");
            let final_output = documents.get_block_snapshot(ctx, &output).unwrap().unwrap();
            assert_eq!(final_output.status, Status::Done);
            assert_eq!(final_output.content, "synthetic output");
        }
    }

    struct CountedCapture(Arc<std::sync::atomic::AtomicUsize>);

    struct CleaningHook {
        entered: Arc<tokio::sync::Notify>,
        cleaned: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl crate::mcp::Hook for CleaningHook {
        async fn invoke(&self, _: &crate::mcp::KernelCallParams,
            _: &crate::mcp::CallContext, cancel: &tokio_util::sync::CancellationToken) -> crate::mcp::McpResult<()> {
            self.entered.notify_one();
            cancel.cancelled().await;
            tokio::task::yield_now().await;
            self.cleaned.store(true, std::sync::atomic::Ordering::SeqCst);
            Err(crate::mcp::McpError::Cancelled)
        }
    }

    #[tokio::test]
    async fn result_hook_cancellation_awaits_cleanup_before_terminal_settlement() {
        use crate::mcp::{HookAction, HookBody, HookEntry, HookId};
        let kernel = Arc::new(Kernel::new_ephemeral("result-cleanup").await);
        let context = ContextId::new();
        let blocks = kernel.blocks();
        blocks.create_document(context, DocumentKind::Conversation, None).unwrap();
        let command = blocks.insert_tool_call(context, None, None, "shell_write", serde_json::json!({}), None).unwrap();
        let output = blocks.insert_tool_result(context, &command, Some(&command), "", false, None, None).unwrap();
        let receipt = kernel.shell_operations().register(context, PrincipalId::system(), PrincipalId::system(),
            command, output, "counted-capture", None).unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = calls.clone();
        let kaish = EmbeddedKaish::build(
            crate::runtime::embedded_kaish::ShellSpec {
                mode: crate::runtime::embedded_kaish::ShellMode::writable(super::super::embedded_kaish::ExternalExec::Deny, super::super::embedded_kaish::OutputProfile::Internal),
                ..crate::runtime::embedded_kaish::ShellSpec::new("result-cleanup", blocks.clone(), kernel.clone(), crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(),
                reviewer: None, context, session: kaijutsu_types::SessionId::new() })
            },
            move |_, _, tools| { tools.register(CountedCapture(count)); },
        ).unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let entered = Arc::new(tokio::sync::Notify::new());
        let cleaned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        kernel.broker().hooks().write().await.post_call.entries.push(HookEntry {
            id: HookId("clean-before-finish".into()), match_instance: None, match_tool: None,
            match_context: Some(context), match_principal: None, priority: 0, kaish_script_id: None,
            action: HookAction::Invoke(HookBody::Builtin { name: "clean-before-finish".into(),
                hook: Arc::new(CleaningHook { entered: entered.clone(), cleaned: cleaned.clone() }) }),
        });
        let call = crate::mcp::CallContext::new(PrincipalId::system(), context, kaijutsu_types::SessionId::new(), kernel.id());
        let run = run_into_blocks(&kaish, "counted-capture", &receipt, &kernel, &call,
            CommandRunOptions { cancel: Some(cancel.clone()), ..Default::default() });
        let interrupt = async {
            entered.notified().await;
            cancel.cancel();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(run, interrupt)
        }).await.expect("hook cleanup must finish under its execution owner");
        result.unwrap();
        assert!(cleaned.load(std::sync::atomic::Ordering::SeqCst), "terminal settlement must await hook cleanup");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let saved = kernel.shell_operations().outcome(&receipt.operation_id, context).unwrap().unwrap();
        assert_eq!(saved.exec_result().code, 130, "an interrupted result hook reports the kernel's signal-style code, not a bare 1");
        let CommandExecution::Completed(raw) = saved.execution else { panic!("lost captured execution") };
        assert_eq!(raw.text_out(), "captured exactly once");
        let state = kernel.shell_operations().get(&receipt.operation_id, context).unwrap().unwrap();
        assert!(state.completed_at.is_some());
        assert_eq!(state.envelope.as_ref().unwrap().exit_code, None, "no physical exit is claimed for this synthetic result");
    }

    #[async_trait::async_trait]
    impl kaish_kernel::Tool for CountedCapture {
        fn name(&self) -> &str { "counted-capture" }
        fn schema(&self) -> kaish_kernel::tools::ToolSchema {
            kaish_kernel::tools::ToolSchema::new("counted-capture", "Capture once")
        }
        async fn execute(&self, _: kaish_kernel::tools::ToolArgs, _: &mut dyn kaish_kernel::tools::ToolCtx) -> kaish_kernel::interpreter::ExecResult {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            kaish_kernel::interpreter::ExecResult::success("captured exactly once")
        }
    }

    #[tokio::test]
    async fn shutdown_refuses_to_discard_a_non_durable_outcome() {
        let kernel = Arc::new(Kernel::new_ephemeral("retention-shutdown").await);
        let context = ContextId::new();
        kernel.blocks().create_document(context, DocumentKind::Conversation, None).unwrap();
        let command = kernel.blocks().insert_tool_call(context, None, None, "shell_write", serde_json::json!({}), None).unwrap();
        let output = kernel.blocks().insert_tool_result(context, &command, Some(&command), "", false, None, None).unwrap();
        let receipt = kernel.shell_operations().register(context, PrincipalId::system(), PrincipalId::system(), command, output,
            "never replay", None).unwrap();
        let outcome = CommandOutcome::new(CommandExecution::Completed(kaish_kernel::interpreter::ExecResult::success("retained")), 7);
        kernel.kernel_db().lock().conn_for_ledger().execute_batch(
            "CREATE TRIGGER fail_retention BEFORE INSERT ON shell_operation_outcomes BEGIN SELECT RAISE(ABORT, 'injected shutdown retention fault'); END;"
        ).unwrap();
        assert!(settle_outcome(&kernel, context, &command, &output, &outcome, None).is_err());
        assert!(kernel.shutdown_runtime_worker().await.unwrap_err().contains("injected shutdown retention fault"));
        kernel.kernel_db().lock().conn_for_ledger().execute_batch("DROP TRIGGER fail_retention").unwrap();
        kernel.shutdown_runtime_worker().await.unwrap();
        assert!(kernel.shell_operations().get(&receipt.operation_id, context).unwrap().unwrap().completed_at.is_some());
        assert_eq!(kernel.shell_operations().outcome(&receipt.operation_id, context).unwrap().unwrap().exec_result(), outcome.exec_result());
        assert!(kernel.shell_operations().retention_failures().is_empty());
    }

    #[tokio::test]
    async fn retention_retry_preserves_durable_recovery_when_the_document_is_poisoned() {
        let kernel = Arc::new(Kernel::new_ephemeral("retention-poison").await);
        let context = ContextId::new();
        kernel.blocks().create_document(context, DocumentKind::Conversation, None).unwrap();
        let command = kernel.blocks().insert_tool_call(context, None, None, "shell_write", serde_json::json!({}), None).unwrap();
        let output = kernel.blocks().insert_tool_result(context, &command, Some(&command), "", false, None, None).unwrap();
        let receipt = kernel.shell_operations().register(context, PrincipalId::system(), PrincipalId::system(), command, output,
            "never replay", None).unwrap();
        let outcome = CommandOutcome::new(CommandExecution::Completed(kaish_kernel::interpreter::ExecResult::success("retained")), 7);
        kernel.kernel_db().lock().conn_for_ledger().execute_batch(
            "CREATE TRIGGER fail_retention BEFORE INSERT ON shell_operation_outcomes BEGIN SELECT RAISE(ABORT, 'retention fault'); END;"
        ).unwrap();
        assert!(settle_outcome(&kernel, context, &command, &output, &outcome, None).is_err());
        kernel.kernel_db().lock().conn_for_ledger().execute_batch(
            "DROP TRIGGER fail_retention;
             CREATE TRIGGER fail_acceptance BEFORE UPDATE ON blocks BEGIN SELECT RAISE(ABORT, 'acceptance fault'); END;"
        ).unwrap();
        assert!(kernel.blocks().set_status(context, &output, Status::Error).is_err());
        kernel.kernel_db().lock().conn_for_ledger().execute_batch("DROP TRIGGER fail_acceptance").unwrap();
        retry_retained_outcomes(&kernel, 4).unwrap();
        assert!(kernel.shell_operations().retention_failures().is_empty(), "the result is now durable");
        assert!(kernel.shell_operations().get(&receipt.operation_id, context).unwrap().unwrap().completed_at.is_some(),
            "clean rollback allows retry_retained_outcomes to project immediately");
        assert!(kernel.shell_operations().pending_projections().unwrap().is_empty());
        assert_eq!(kernel.shell_operations().outcome(&receipt.operation_id, context).unwrap().unwrap().exec_result(), outcome.exec_result());
        let db = kernel.kernel_db().clone();
        let workspace = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let blocks = crate::block_store::shared_block_store_with_db(db.clone(), workspace, PrincipalId::system());
        let dir = tempfile::tempdir().unwrap();
        let recovered = Kernel::new("retention-recovered", dir.path(), blocks, db).await;
        assert_eq!(recovered.shell_operations().get(&receipt.operation_id, context).unwrap().unwrap().envelope.unwrap().stdout, "retained");
    }

    struct InterruptWithReadFault {
        kernel: std::sync::Weak<Kernel>,
        cancel: tokio_util::sync::CancellationToken,
        panic: bool,
    }

    #[async_trait::async_trait]
    impl crate::mcp::Hook for InterruptWithReadFault {
        async fn invoke(&self, _: &crate::mcp::KernelCallParams, _: &crate::mcp::CallContext, cancel: &tokio_util::sync::CancellationToken) -> crate::mcp::McpResult<()> {
            use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
            self.kernel.upgrade().unwrap().kernel_db().lock().conn_for_test_mut().authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
                AuthAction::Read { table_name: "shell_operations" | "shell_result_reviews", .. } => Authorization::Deny,
                _ => Authorization::Allow,
            })).unwrap();
            if self.panic { panic!("interrupted storage sentinel"); }
            self.cancel.cancel();
            cancel.cancelled().await;
            Err(crate::mcp::McpError::Cancelled)
        }
    }

    #[tokio::test]
    async fn interrupted_capture_reaches_retention_and_jobs_without_database_reads() {
        use crate::mcp::{HookAction, HookBody, HookEntry, HookId};
        use rusqlite::hooks::{AuthContext, Authorization};
        for panic in [false, true] {
            let kernel = Arc::new(Kernel::new_ephemeral("interrupted-storage").await);
            let context = ContextId::new();
            let documents = kernel.blocks();
            documents.create_document(context, DocumentKind::Conversation, None).unwrap();
            let command = documents.insert_tool_call(context, None, None, "shell_write", serde_json::json!({}), None).unwrap();
            let output = documents.insert_tool_result(context, &command, Some(&command), "", false, None, None).unwrap();
            let receipt = kernel.shell_operations().register(context, PrincipalId::system(), PrincipalId::system(), command, output,
                "counted-capture", None).unwrap();
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = calls.clone();
            let kaish = EmbeddedKaish::build(
                crate::runtime::embedded_kaish::ShellSpec {
                    mode: crate::runtime::embedded_kaish::ShellMode::writable(super::super::embedded_kaish::ExternalExec::Deny, super::super::embedded_kaish::OutputProfile::Internal),
                    ..crate::runtime::embedded_kaish::ShellSpec::new("interrupted-storage", documents.clone(), kernel.clone(), crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(),
                    reviewer: None, context, session: kaijutsu_types::SessionId::new() })
                },
                move |_, _, tools| { tools.register(CountedCapture(count)); },
            ).unwrap();
            let cancel = tokio_util::sync::CancellationToken::new();
            kernel.broker().hooks().write().await.post_call.entries.push(HookEntry {
                id: HookId("interrupt-storage".into()), match_instance: None, match_tool: None,
                match_context: Some(context), match_principal: None, priority: 0, kaish_script_id: None,
                action: HookAction::Invoke(HookBody::Builtin { name: "interrupt-storage".into(), hook: Arc::new(InterruptWithReadFault {
                    kernel: Arc::downgrade(&kernel), cancel: cancel.clone(), panic,
                }) }),
            });
            let call = crate::mcp::CallContext::new(PrincipalId::system(), context, kaijutsu_types::SessionId::new(), kernel.id());
            let result = std::panic::AssertUnwindSafe(run_into_blocks(&kaish, "counted-capture", &receipt, &kernel, &call,
                CommandRunOptions { cancel: Some(cancel), ..Default::default() })).catch_unwind().await;
            if panic { assert_eq!(result.unwrap_err().downcast_ref::<&str>().copied(), Some("interrupted storage sentinel")); }
            else { assert!(result.unwrap().is_err(), "settlement must report the injected storage fault"); }
            let pending = kernel.shell_operations().pending_retention(10).unwrap();
            assert_eq!(pending.len(), 1, "interruption must hand captured execution to retention before returning");
            let outcome = &pending[0].1;
            let CommandExecution::Completed(raw) = &outcome.execution else { panic!("lost interrupted capture") };
            assert_eq!(raw.text_out(), "captured exactly once");
            let jobs = kernel.context_job_manager(context);
            let job = jobs.list().await.into_iter().next().unwrap();
            assert_eq!(tokio::time::timeout(std::time::Duration::from_secs(1), jobs.wait(job.id)).await.unwrap().unwrap(), outcome.exec_result());
            kernel.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();
            retry_retained_outcomes(&kernel, 10).unwrap();
            assert_eq!(serde_json::to_value(kernel.shell_operations().outcome(&receipt.operation_id, context).unwrap().unwrap()).unwrap(),
                serde_json::to_value(outcome).unwrap());
            assert!(kernel.shell_operations().get(&receipt.operation_id, context).unwrap().unwrap().completed_at.is_some());
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            kernel.shutdown_runtime_worker().await.unwrap();
        }
    }

    #[tokio::test]
    async fn initial_retention_failure_retries_without_execution() {
        let kernel = Arc::new(Kernel::new_ephemeral("retention-retry").await);
        let context = ContextId::new();
        let documents = kernel.blocks();
        documents.create_document(context, DocumentKind::Conversation, None).unwrap();
        let command = documents.insert_tool_call(context, None, None, "shell_write", serde_json::json!({}), None).unwrap();
        let output = documents.insert_tool_result(context, &command, Some(&command), "", false, None, None).unwrap();
        let receipt = kernel.shell_operations().register(context, PrincipalId::system(), PrincipalId::system(), command, output,
            "counted-capture", None).unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = calls.clone();
        let kaish = EmbeddedKaish::build(
            crate::runtime::embedded_kaish::ShellSpec {
                mode: crate::runtime::embedded_kaish::ShellMode::writable(super::super::embedded_kaish::ExternalExec::Deny, super::super::embedded_kaish::OutputProfile::Internal),
                ..crate::runtime::embedded_kaish::ShellSpec::new("retention-retry", documents.clone(), kernel.clone(), crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(),
                reviewer: None, context, session: kaijutsu_types::SessionId::new() })
            },
            move |_, _, tools| { tools.register(CountedCapture(count)); },
        ).unwrap();
        kernel.kernel_db().lock().conn_for_ledger().execute_batch(
            "CREATE TRIGGER fail_retention BEFORE INSERT ON shell_operation_outcomes BEGIN SELECT RAISE(ABORT, 'injected retention fault'); END;"
        ).unwrap();
        let call = crate::mcp::CallContext::new(PrincipalId::system(), context, kaijutsu_types::SessionId::new(), kernel.id());
        assert!(run_into_blocks(&kaish, "counted-capture", &receipt, &kernel, &call,
            CommandRunOptions::default()).await.unwrap_err().contains("injected retention fault"));
        assert!(kernel.shell_operations().outcome(&receipt.operation_id, context).unwrap().is_none());
        kernel.kernel_db().lock().conn_for_ledger().execute_batch("DROP TRIGGER fail_retention").unwrap();
        kernel.start_approval_delivery().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if kernel.shell_operations().get(&receipt.operation_id, context).unwrap().unwrap().completed_at.is_some() { break; }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.expect("the live retention owner must persist and project without a new event");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(kernel.shell_operations().outcome(&receipt.operation_id, context).unwrap().unwrap().envelope().stdout, "captured exactly once");
        assert_eq!(documents.get_block_snapshot(context, &output).unwrap().unwrap().content, "captured exactly once");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn projection_failure_does_not_rewrite_the_job_outcome() {
        for fault in ["receipt"] {
            let kernel = Arc::new(Kernel::new_ephemeral("job-projection-fault").await);
            let documents = kernel.blocks().clone();
            let context = ContextId::new();
            documents.create_document(context, DocumentKind::Conversation, None).unwrap();
            let command = documents.insert_tool_call(context, None, None, "shell_write", serde_json::json!({}), None).unwrap();
            let output = documents.insert_tool_result(context, &command, Some(&command), "", false, None, None).unwrap();
            let captured = if fault == "compaction" { "x".repeat(1_048_576) } else { "observed".into() };
            let code = format!("echo '{captured}'; echo warning >&2");
            let receipt = kernel.shell_operations().register(context, PrincipalId::system(), PrincipalId::system(),
                command, output, &code, None).unwrap();
            kernel.kernel_db().lock().conn_for_ledger().execute_batch(match fault {
                "receipt" => "CREATE TRIGGER fail_projection BEFORE UPDATE OF completed_at ON shell_operations BEGIN SELECT RAISE(ABORT, 'injected projection failure'); END;",
                _ => "CREATE TRIGGER fail_projection BEFORE INSERT ON blocks BEGIN SELECT RAISE(ABORT, 'injected projection failure'); END;",
            }).unwrap();
            let kaish = EmbeddedKaish::build(
                crate::runtime::embedded_kaish::ShellSpec {
                    mode: crate::runtime::embedded_kaish::ShellMode::writable(super::super::embedded_kaish::ExternalExec::Deny, super::super::embedded_kaish::OutputProfile::Internal),
                    ..crate::runtime::embedded_kaish::ShellSpec::new("job-projection-fault", documents.clone(), kernel.clone(), crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(),
                    reviewer: None, context, session: kaijutsu_types::SessionId::new() })
                },
                |_, _, _| {},
            ).unwrap();
            let call = crate::mcp::CallContext::new(PrincipalId::system(), context, kaijutsu_types::SessionId::new(), kernel.id());
            let error = run_into_blocks(&kaish, &code, &receipt, &kernel, &call,
                CommandRunOptions::default()).await.unwrap_err();
            assert!(error.contains("injected projection failure"), "{error}");
            let outcome = kernel.shell_operations().outcome(&receipt.operation_id, context).unwrap().unwrap();
            let state = kernel.shell_operations().get(&receipt.operation_id, context).unwrap().unwrap();
            assert_eq!(state.completed_at.is_some(), fault == "compaction");
            let jobs = kernel.context_job_manager(context);
            let job = jobs.list().await.into_iter().find(|job| Some(job.id.to_string()) == state.receipt.job_id).unwrap();
            let observed = jobs.wait(job.id).await.unwrap();
            assert_eq!(observed, outcome.exec_result(), "{fault}: projection failure is not a different execution outcome");
            let streams = jobs.streams(job.id).await.unwrap();
            assert!(streams.stdout.is_closed().await && streams.stderr.is_closed().await);
            assert_eq!(streams.stdout.read().await, format!("{captured}\n").as_bytes());
            assert_eq!(streams.stderr.read().await, b"warning\n");
            let db = kernel.kernel_db().clone();
            db.lock().conn_for_ledger().execute_batch("DROP TRIGGER fail_projection").unwrap();
            let workspace = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
            let blocks = crate::block_store::shared_block_store_with_db(db.clone(), workspace, PrincipalId::system());
            let dir = tempfile::tempdir().unwrap();
            let recovered = Kernel::new("job-projection-recovered", dir.path(), blocks, db).await;
            let saved = recovered.shell_operations().get(&receipt.operation_id, context).unwrap().unwrap();
            assert_eq!(saved.envelope.unwrap().stdout, format!("{captured}\n"));
            assert_eq!(recovered.shell_operations().outcome(&receipt.operation_id, context).unwrap().unwrap().exec_result(), observed);
        }
    }

    #[tokio::test]
    async fn replacement_clears_command_metadata_in_every_projection() {
        use crate::mcp::{HookAction, HookEntry, HookId, KernelToolResult, ToolContent};
        let kernel = Arc::new(Kernel::new_ephemeral("replacement-projections").await);
        let documents = kernel.blocks().clone();
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let command = documents.insert_tool_call(ctx, None, None, "shell_write", serde_json::json!({}), None).unwrap();
        let output = documents.insert_tool_result(ctx, &command, Some(&command), "waiting", false, None, None).unwrap();
        let receipt = kernel.shell_operations().register(ctx, PrincipalId::system(), PrincipalId::system(),
            command, output, "echo warning >&2; false", None).unwrap();
        let payload = serde_json::json!({"replacement": true});
        kernel.broker().hooks().write().await.post_call.entries.push(HookEntry {
            id: HookId("replace".into()), match_instance: None, match_tool: None,
            match_context: None, match_principal: None, priority: 0, kaish_script_id: None,
            action: HookAction::ShortCircuit(KernelToolResult {
                is_error: false,
                content: vec![ToolContent::Text("replacement".into()), ToolContent::Json(payload.clone())],
                structured: Some(payload.clone()),
            }),
        });
        let kaish = EmbeddedKaish::new("replacement-projections", documents.clone(), kernel.clone(), None).unwrap();
        kaish.set_context_id(ctx);
        run_into_blocks(&kaish, "echo warning >&2; false", &receipt,
            &kernel,
            &crate::mcp::CallContext::new(PrincipalId::system(), ctx, kaijutsu_types::SessionId::new(), kernel.id()), CommandRunOptions::default()).await.unwrap();
        let block = documents.get_block_snapshot(ctx, &output).unwrap().unwrap();
        assert_eq!(block.status, Status::Done);
        assert_eq!(block.exit_code, None, "a replacement has no command exit code");
        assert!(block.stderr.is_none(), "the replaced command's diagnostic must not leak");
        assert_eq!(block.content, "replacement\n{\"replacement\":true}");
        assert_eq!(block.output.unwrap().rich_json, Some(payload.clone()));
        let state = kernel.shell_operations().get(&receipt.operation_id, ctx).unwrap().unwrap();
        let raw_outcome = kernel.shell_operations().outcome(&receipt.operation_id, ctx).unwrap().unwrap();
        let CommandExecution::Completed(raw) = &raw_outcome.execution else { panic!("missing raw command") };
        assert_eq!(raw.code, 1);
        assert_eq!(raw.err, "warning\n");
        let jobs = kernel.context_job_manager(ctx);
        let job = jobs.list().await.into_iter().find(|job| Some(job.id.to_string()) == state.receipt.job_id).unwrap();
        let job_result = jobs.wait(job.id).await.unwrap();
        assert_eq!(job_result.code, 0);
        assert_eq!(job_result.data, Some(kaish_kernel::ast::Value::Json(payload.clone())));
        assert!(job_result.err.is_empty());
        let envelope = state.envelope.unwrap();
        assert!(!envelope.is_error());
        assert_eq!(envelope.exit_code, None);
        assert_eq!(envelope.data, Some(payload));
        assert_eq!(envelope.stdout, block.content);
        assert!(envelope.stderr.is_empty());
    }

    #[tokio::test]
    async fn real_nonzero_exits_are_errors_in_blocks_and_receipts() {
        for exit in [2, 3] {
            let kernel = Arc::new(Kernel::new_ephemeral("real-exit").await);
            let documents = kernel.blocks().clone();
            let ctx = ContextId::new();
            documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
            let command = documents.insert_tool_call(ctx, None, None, "shell_write", serde_json::json!({}), None).unwrap();
            let output = documents.insert_tool_result(ctx, &command, Some(&command), "waiting", false, None, None).unwrap();
            let code = format!("exit {exit}");
            let receipt = kernel.shell_operations().register(ctx, PrincipalId::system(), PrincipalId::system(),
                command, output, &code, None).unwrap();
            let kaish = EmbeddedKaish::new("real-exit", documents.clone(), kernel.clone(), None).unwrap();
            kaish.set_context_id(ctx);
            run_into_blocks(&kaish, &code, &receipt,
                &kernel,
                &crate::mcp::CallContext::new(PrincipalId::system(), ctx, kaijutsu_types::SessionId::new(), kernel.id()), CommandRunOptions::default()).await.unwrap();
            let block = documents.get_block_snapshot(ctx, &output).unwrap().unwrap();
            assert_eq!(block.status, Status::Error, "exit {exit} is a command failure");
            assert!(block.is_error, "exit {exit} must also hydrate as a failed tool result");
            let envelope = kernel.shell_operations().get(&receipt.operation_id, ctx).unwrap().unwrap().envelope.unwrap();
            assert!(envelope.is_error());
            assert_eq!(envelope.exit_code, Some(exit));
        }
    }

    #[tokio::test]
    async fn failed_receipt_commit_keeps_blocks_running_until_settlement_retries() {
        let kernel = Arc::new(Kernel::new_ephemeral("receipt-commit-failure").await);
        let documents = kernel.blocks();
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let command = documents.insert_tool_call(ctx, None, None, "shell_write", serde_json::json!({}), None).unwrap();
        let output = documents.insert_tool_result(ctx, &command, Some(&command), "waiting", false, None, None).unwrap();
        for block in [&command, &output] { documents.set_status(ctx, block, Status::Running).unwrap(); }
        let receipt = kernel.shell_operations().register(ctx, PrincipalId::system(), PrincipalId::system(),
            command, output, "echo executed-once", None).unwrap();
        let outcome = CommandOutcome::new(CommandExecution::Completed(
            kaish_kernel::interpreter::ExecResult::success("executed-once")), 3);
        kernel.kernel_db().lock().conn_for_ledger().execute_batch(
            "CREATE TRIGGER fail_completion BEFORE UPDATE OF completed_at ON shell_operations BEGIN
             SELECT RAISE(ABORT, 'receipt write failed'); END;"
        ).unwrap();
        let error = settle_outcome(&kernel, ctx, &command, &output, &outcome, None).unwrap_err();
        assert!(error.contains("receipt write failed"));
        let db = kernel.kernel_db().clone();
        let workspace = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let restored = crate::block_store::shared_block_store_with_db(db.clone(), workspace, PrincipalId::system());
        restored.load_from_db().unwrap();
        for block in [&command, &output] {
            assert_eq!(restored.get_block_snapshot(ctx, block).unwrap().unwrap().status, Status::Running);
        }
        assert_eq!(restored.get_block_snapshot(ctx, &output).unwrap().unwrap().content, "waiting");
        assert!(kernel.shell_operations().get(&receipt.operation_id, ctx).unwrap().unwrap().completed_at.is_none());
        db.lock().conn_for_ledger().execute_batch("DROP TRIGGER fail_completion;").unwrap();
        let recovered_dir = tempfile::tempdir().unwrap();
        let recovered = Kernel::new("retry-completion", recovered_dir.path(), restored.clone(), db).await;
        settle_outcome(&recovered, ctx, &command, &output, &outcome, None).unwrap();
        assert_eq!(restored.get_block_snapshot(ctx, &output).unwrap().unwrap().status, Status::Done);
        assert_eq!(recovered.shell_operations().get(&receipt.operation_id, ctx).unwrap().unwrap().envelope.unwrap().stdout, "executed-once");
    }

    #[tokio::test]
    async fn failed_shell_projection_retains_the_whole_prior_result_and_original_bytes() {
        for fault in ["receipt", "journal", "provenance"] {
            let dir = tempfile::tempdir().unwrap();
            let db = Arc::new(parking_lot::Mutex::new(crate::KernelDb::open(dir.path().join("kernel.db")).unwrap()));
            let workspace = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
            let flows = Arc::new(crate::flows::FlowBus::new(64));
            let blocks = Arc::new(crate::block_store::BlockStore::with_db_and_flows(db.clone(), workspace, PrincipalId::system(), flows.clone()));
            let kernel = Kernel::with_flows(kaijutsu_types::KernelId::new(), "atomic-shell-projection", flows, dir.path(), blocks, db).await;
            let context = ContextId::new();
            let blocks = kernel.blocks();
            blocks.create_document(context, DocumentKind::Conversation, None).unwrap();
            let command = blocks.insert_tool_call(context, None, None, "shell", serde_json::json!({}), None).unwrap();
            let output = blocks.insert_tool_result(context, &command, Some(&command), "old", false, Some(17), None).unwrap();
            for id in [&command, &output] { blocks.set_status(context, id, Status::Running).unwrap(); }
            blocks.set_stderr(context, &output, Some("old stderr".into())).unwrap();
            let original = b"\x1b[32mold\x1b[0m";
            let projection = crate::ansi_ingest::project(original).unwrap();
            crate::ansi_ingest::record(blocks, context, &output, projection.spans, original);
            let before = blocks.get_block_snapshot(context, &output).unwrap().unwrap();
            let receipt = kernel.shell_operations().register(context, PrincipalId::system(), PrincipalId::system(),
                command, output, "never execute during recovery", None).unwrap();
            let mut result = kaish_kernel::interpreter::ExecResult::success("\x1b[31mnew\x1b[0m");
            result.code = 7;
            result.err = "new stderr".into();
            let outcome = CommandOutcome::new(CommandExecution::Completed(result), 4);
            kernel.kernel_db().lock().conn_for_ledger().execute_batch(match fault {
                "receipt" => "CREATE TRIGGER reject_projection BEFORE UPDATE OF completed_at ON shell_operations BEGIN SELECT RAISE(FAIL, 'injected receipt fault'); END;",
                "journal" => "CREATE TRIGGER reject_projection BEFORE UPDATE ON blocks BEGIN SELECT RAISE(FAIL, 'injected journal fault'); END;",
                _ => "CREATE TRIGGER reject_projection BEFORE INSERT ON block_provenance BEGIN SELECT RAISE(FAIL, 'injected provenance fault'); END;",
            }).unwrap();
            let mut events = kernel.block_flows().subscribe("block.*");
            let error = settle_outcome(&kernel, context, &command, &output, &outcome, None).unwrap_err();
            assert!(events.try_recv().is_none(), "failed projection must publish no partial result");
            assert!(error.contains(&format!("injected {fault} fault")), "{error}");
            let db = kernel.kernel_db().clone();
            let workspace = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
            let restored = crate::block_store::shared_block_store_with_db(db.clone(), workspace, PrincipalId::system());
            restored.load_from_db().unwrap();
            let after = restored.get_block_snapshot(context, &output).unwrap().unwrap();
            assert_eq!(after.content, before.content, "{fault}: a failed receipt cannot publish new stdout");
            assert_eq!(after.stderr, before.stderr);
            assert_eq!(after.exit_code, before.exit_code);
            assert_eq!(after.status, before.status);
            assert_eq!(after.style_spans, before.style_spans);
            assert_eq!(db.lock().get_block_provenance(&output, kaijutsu_ansi::TRANSFORM_NAME).unwrap().unwrap().1, original);
            assert!(kernel.shell_operations().get(&receipt.operation_id, context).unwrap().unwrap().completed_at.is_none());
            assert!(kernel.shell_operations().outcome(&receipt.operation_id, context).unwrap().is_some());
            db.lock().conn_for_ledger().execute_batch("DROP TRIGGER reject_projection").unwrap();
            let recovered_dir = tempfile::tempdir().unwrap();
            let recovered = Kernel::new("recovered-atomic-projection", recovered_dir.path(), restored, db).await;
            let after = recovered.blocks().get_block_snapshot(context, &output).unwrap().unwrap();
            assert_eq!(after.content, "new");
            assert_eq!(after.stderr.as_deref(), Some("new stderr"));
            assert_eq!(after.status, Status::Error);
            assert_eq!(after.exit_code, Some(7));
            assert!(after.is_error);
            assert_eq!(recovered.kernel_db().lock().get_block_provenance(&output, kaijutsu_ansi::TRANSFORM_NAME).unwrap().unwrap().1,
                b"\x1b[31mnew\x1b[0m");
            assert!(recovered.shell_operations().pending_projections().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn restart_settles_unfinished_pair_without_losing_output_or_inventing_exit() {
        for status in [Status::Running, Status::Waiting] {
            recover_interrupted_pair(status, None).await;
        }
    }

    #[tokio::test]
    async fn interrupted_recovery_rolls_back_pair_and_receipt_together() {
        for fault in ["receipt", "journal"] {
            recover_interrupted_pair(Status::Running, Some(fault)).await;
        }
    }

    async fn recover_interrupted_pair(status: Status, fault: Option<&str>) {
        let kernel = Kernel::new_ephemeral("unfinished-pair").await;
        let context = ContextId::new();
        let blocks = kernel.blocks();
        blocks.create_document(context, DocumentKind::Conversation, None).unwrap();
        let command = blocks.insert_tool_call(context, None, None, "shell", serde_json::json!({}), None).unwrap();
        let output = blocks.insert_tool_result(context, &command, Some(&command), "observed output", false, None, None).unwrap();
        for id in [&command, &output] { blocks.set_status(context, id, status).unwrap(); }
        blocks.set_ephemeral(context, &command, true).unwrap();
        blocks.set_stderr(context, &output, Some("observed stderr".into())).unwrap();
        blocks.set_output(context, &output, Some(&kaijutsu_types::OutputData::new().with_rich_json(serde_json::json!({"observed": 1})))).unwrap();
        let original = b"\x1b[32mobserved output\x1b[0m";
        let projection = crate::ansi_ingest::project(original).unwrap();
        crate::ansi_ingest::record(blocks, context, &output, projection.spans, original);
        let before = blocks.get_block_snapshot(context, &output).unwrap().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("must-not-run");
        let receipt = kernel.shell_operations().register(context, PrincipalId::system(), PrincipalId::system(),
            command, output, &format!("echo unexpected > '{}'", marker.display()), None).unwrap();
        let db = kernel.kernel_db().clone();
        let principal = blocks.principal_id();
        let workspace = db.lock().get_or_create_default_workspace(principal).unwrap();
        if let Some(fault) = fault {
            db.lock().conn_for_ledger().execute_batch(match fault {
                "receipt" => "CREATE TRIGGER reject_interruption BEFORE UPDATE OF completed_at ON shell_operations BEGIN SELECT RAISE(FAIL, 'injected receipt fault'); END;",
                _ => "CREATE TRIGGER reject_interruption BEFORE UPDATE ON blocks BEGIN SELECT RAISE(FAIL, 'injected journal fault'); END;",
            }).unwrap();
            let mut events = kernel.block_flows().subscribe("block.*");
            let error = recover_unfinished(&kernel).unwrap_err();
            assert!(error.contains(&format!("injected {fault} fault")), "{error}");
            assert!(events.try_recv().is_none(), "failed recovery publishes no partial result");
            let restored = crate::block_store::shared_block_store_with_db(db.clone(), workspace, principal);
            restored.load_one_from_db(context).unwrap();
            {
                let unchanged = restored.get_block_snapshot(context, &output).unwrap().unwrap();
                assert_eq!(unchanged.content, before.content);
                assert_eq!(unchanged.stderr, before.stderr);
                assert_eq!(unchanged.output, before.output);
                assert_eq!(unchanged.style_spans, before.style_spans);
                assert_eq!(unchanged.provenance, before.provenance);
                for id in [&command, &output] {
                    assert_eq!(restored.get_block_snapshot(context, id).unwrap().unwrap().status, status);
                }
            }
            assert!(kernel.shell_operations().get(&receipt.operation_id, context).unwrap().unwrap().completed_at.is_none());
            db.lock().conn_for_ledger().execute_batch("DROP TRIGGER reject_interruption").unwrap();
        }
        let restored = crate::block_store::shared_block_store_with_db(db.clone(), workspace, principal);
        let recovered = Kernel::new("recovered-unfinished", dir.path(), restored, db.clone()).await;
        recovered.blocks().load_one_from_db(context).unwrap();
        for id in [&command, &output] {
            assert_eq!(recovered.blocks().get_block_snapshot(context, id).unwrap().unwrap().status, Status::Error,
                "restart must settle the original pair, not only its receipt");
        }
        let after = recovered.blocks().get_block_snapshot(context, &output).unwrap().unwrap();
        assert_eq!(after.content, before.content);
        assert_eq!(after.output, before.output);
        assert_eq!(after.style_spans, before.style_spans);
        assert_eq!(after.provenance, before.provenance);
        assert_eq!(after.exit_code, None);
        assert_eq!(after.ephemeral, before.ephemeral);
        assert!(recovered.blocks().get_block_snapshot(context, &command).unwrap().unwrap().ephemeral);
        assert!(after.is_error);
        assert!(after.stderr.as_deref().unwrap().starts_with("observed stderr"));
        assert!(after.stderr.as_deref().unwrap().contains("restarted"));
        assert_eq!(db.lock().get_block_provenance(&output, kaijutsu_ansi::TRANSFORM_NAME).unwrap().unwrap().1, original);
        let state = recovered.shell_operations().get(&receipt.operation_id, context).unwrap().unwrap();
        assert!(state.completed_at.is_some());
        let envelope = state.envelope.unwrap();
        assert_eq!(envelope.stdout, before.content);
        assert_eq!(envelope.stderr, "observed stderr");
        assert_eq!(envelope.exit_code, None);
        assert_eq!(envelope.data, Some(serde_json::json!({"observed": 1})));
        assert!(envelope.error.as_deref().unwrap().contains("restarted"));
        assert!(recovered.shell_operations().outcome(&receipt.operation_id, context).unwrap().is_none());
        recovered.blocks().replace_text_as(context, &output, "later edit", Some(principal)).unwrap();
        let restored = crate::block_store::shared_block_store_with_db(db.clone(), workspace, principal);
        let again = Kernel::new("recovered-again", dir.path(), restored, db).await;
        again.blocks().load_one_from_db(context).unwrap();
        assert_eq!(again.blocks().get_block_snapshot(context, &output).unwrap().unwrap().content, "later edit");
        assert_eq!(again.shell_operations().get(&receipt.operation_id, context).unwrap().unwrap().envelope.unwrap().to_value(), envelope.to_value());
        assert_eq!(recover_unfinished(&again).unwrap(), 0);
        assert!(!marker.exists(), "recovery must never execute interrupted source");
    }

    async fn restart_after_settlement_failure(fault: &str) {
        let kernel = Arc::new(Kernel::new_ephemeral("settlement-recovery").await);
        let documents = kernel.blocks();
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let command = documents.insert_tool_call(ctx, None, None, "shell_write", serde_json::json!({}), None).unwrap();
        let output = documents.insert_tool_result(ctx, &command, Some(&command), "waiting", false, None, None).unwrap();
        for block in [&command, &output] { documents.set_status(ctx, block, Status::Running).unwrap(); }
        let receipt = kernel.shell_operations().register(ctx, PrincipalId::system(), PrincipalId::system(),
            command, output, "never-execute-this-source-on-recovery", None).unwrap();
        let captured = if fault == "compaction" { "x".repeat(1_048_576) } else { "captured before failure".into() };
        let outcome = CommandOutcome::new(CommandExecution::Completed(
            kaish_kernel::interpreter::ExecResult::success(&captured)), 13);
        let db = kernel.kernel_db().clone();
        db.lock().conn_for_ledger().execute_batch(match fault {
            "cleanup" => "CREATE TRIGGER fail_settlement BEFORE DELETE ON shell_operation_projections
             BEGIN SELECT RAISE(ABORT, 'projection marker cleanup failed'); END;",
            "compaction" => "CREATE TRIGGER fail_settlement BEFORE INSERT ON block_chunks
             BEGIN SELECT RAISE(ABORT, 'snapshot write failed'); END;",
            _ => "CREATE TRIGGER fail_settlement BEFORE UPDATE OF completed_at ON shell_operations
             BEGIN SELECT RAISE(ABORT, 'receipt write failed'); END;",
        }).unwrap();
        assert!(settle_outcome(&kernel, ctx, &command, &output, &outcome, None).is_err());
        assert_eq!(kernel.shell_operations().get(&receipt.operation_id, ctx).unwrap().unwrap().completed_at.is_some(), fault == "cleanup");
        assert!(kernel.shell_operations().outcome(&receipt.operation_id, ctx).unwrap().is_some(),
            "a failed receipt write must not discard the captured outcome");
        db.lock().conn_for_ledger().execute_batch("DROP TRIGGER fail_settlement;").unwrap();
        let principal = documents.principal_id();
        let workspace = db.lock().get_or_create_default_workspace(principal).unwrap();
        let reloaded = crate::block_store::shared_block_store_with_db(db.clone(), workspace, principal);
        let dir = tempfile::tempdir().unwrap();
        let recovered = Kernel::new("recovered-settlement", dir.path(), reloaded, db).await;
        recovered.blocks().load_one_from_db(ctx).unwrap();
        for block in [&command, &output] {
            assert_eq!(recovered.blocks().get_block_snapshot(ctx, block).unwrap().unwrap().status, Status::Done);
        }
        assert_eq!(recovered.blocks().get_block_snapshot(ctx, &output).unwrap().unwrap().content, captured);
        let saved = recovered.shell_operations().get(&receipt.operation_id, ctx).unwrap().unwrap();
        assert_eq!(saved.envelope.unwrap().stdout, captured);
        assert!(recovered.shell_operations().pending_projections().unwrap().is_empty());
    }

    #[tokio::test]
    async fn restart_retains_outcome_after_failed_receipt_commit() {
        restart_after_settlement_failure("receipt").await;
    }

    #[tokio::test]
    async fn restart_finishes_projection_after_receipt_and_blocks_committed() {
        restart_after_settlement_failure("cleanup").await;
    }

    #[tokio::test]
    async fn restart_finishes_projection_after_compaction_fails() {
        restart_after_settlement_failure("compaction").await;
    }

    #[tokio::test]
    async fn recovery_does_not_mistake_an_old_terminal_block_for_a_finished_projection() {
        let kernel = Arc::new(Kernel::new_ephemeral("unprojected-outcome").await);
        let documents = kernel.blocks();
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let command = documents.insert_tool_call(ctx, None, None, "shell_write", serde_json::json!({}), None).unwrap();
        let output = documents.insert_tool_result(ctx, &command, Some(&command), "old placeholder", false, None, None).unwrap();
        assert_eq!(documents.get_block_snapshot(ctx, &output).unwrap().unwrap().status, Status::Done);
        let receipt = kernel.shell_operations().register(ctx, PrincipalId::system(), PrincipalId::system(),
            command, output, "do-not-execute", None).unwrap();
        let outcome = CommandOutcome::new(CommandExecution::Completed(
            kaish_kernel::interpreter::ExecResult::success("retained result")), 1);
        kernel.shell_operations().prepare_settlement(&receipt.operation_id, &outcome).unwrap();
        assert_eq!(recover_settlements(&kernel).unwrap(), 1);
        assert_eq!(documents.get_block_snapshot(ctx, &output).unwrap().unwrap().content, "retained result");
        assert_eq!(recover_settlements(&kernel).unwrap(), 0);
    }

    #[tokio::test]
    async fn recovery_preserves_edits_after_terminal_publication() {
        let kernel = Arc::new(Kernel::new_ephemeral("edited-after-settlement").await);
        let documents = kernel.blocks();
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let command = documents.insert_tool_call(ctx, None, None, "shell_write", serde_json::json!({}), None).unwrap();
        let output = documents.insert_tool_result(ctx, &command, Some(&command), "waiting", false, None, None).unwrap();
        let receipt = kernel.shell_operations().register(ctx, PrincipalId::system(), PrincipalId::system(),
            command, output, "do-not-execute", None).unwrap();
        let outcome = CommandOutcome::new(CommandExecution::Completed(
            kaish_kernel::interpreter::ExecResult::success("captured result")), 1);
        kernel.kernel_db().lock().conn_for_ledger().execute_batch(
            "CREATE TRIGGER fail_projection_cleanup BEFORE DELETE ON shell_operation_projections
             BEGIN SELECT RAISE(ABORT, 'cleanup failed'); END;"
        ).unwrap();
        assert!(settle_outcome(&kernel, ctx, &command, &output, &outcome, None).is_err());
        assert_eq!(documents.get_block_snapshot(ctx, &output).unwrap().unwrap().status, Status::Done);
        documents.replace_text_as(ctx, &output, "later edit", Some(PrincipalId::system())).unwrap();
        kernel.kernel_db().lock().conn_for_ledger().execute_batch("DROP TRIGGER fail_projection_cleanup;").unwrap();
        assert_eq!(recover_settlements(&kernel).unwrap(), 1);
        assert_eq!(documents.get_block_snapshot(ctx, &output).unwrap().unwrap().content, "later edit");
        assert_eq!(kernel.shell_operations().get(&receipt.operation_id, ctx).unwrap().unwrap().envelope.unwrap().stdout, "captured result");
        assert_eq!(recover_settlements(&kernel).unwrap(), 0);
    }

    #[tokio::test]
    async fn rejected_program_clears_waiting_text_and_preserves_rejection() {
        let kernel = Arc::new(Kernel::new_ephemeral("rejected-command").await);
        let documents = kernel.blocks().clone();
        let ctx = ContextId::new();
        documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
        let command = documents.insert_tool_call(ctx, None, None, "shell_write", serde_json::json!({}), None).unwrap();
        let output = documents.insert_tool_result(ctx, &command, Some(&command), "waiting placeholder", false, None, None).unwrap();
        let receipt = kernel.shell_operations().register(ctx, PrincipalId::system(), PrincipalId::system(),
            command, output, "echo '", None).unwrap();
        let kaish = EmbeddedKaish::new("rejected-command", documents.clone(), kernel.clone(), None).unwrap();
        kaish.set_context_id(ctx);
        run_into_blocks(&kaish, "echo '", &receipt, &kernel,
            &crate::mcp::CallContext::new(PrincipalId::system(), ctx, kaijutsu_types::SessionId::new(), kernel.id()), CommandRunOptions::default()).await.unwrap();
        let block = documents.get_block_snapshot(ctx, &output).unwrap().unwrap();
        assert_eq!(block.status, Status::Error);
        assert!(block.content.is_empty());
        assert!(block.stderr.is_some());
        assert_eq!(block.exit_code, None);
        let envelope = kernel.shell_operations().get(&receipt.operation_id, ctx).unwrap().unwrap().envelope.unwrap();
        assert_eq!(envelope.status, kaijutsu_types::shell_envelope::ShellStatus::Rejected);
        assert_eq!(envelope.exit_code, None);
        assert!(matches!(kernel.shell_operations().outcome(&receipt.operation_id, ctx).unwrap().unwrap().execution,
            CommandExecution::Rejected(_)));
    }

    /// An approved ask fills the pair the gate left `Waiting`. That result
    /// block already carries the gate's placeholder text, and the output
    /// must replace it: a placeholder that survives beside the real output
    /// tells the next turn nothing ran.
    #[tokio::test]
    async fn a_waiting_result_is_replaced_by_the_output_not_prefixed_to_it() {
        let kernel = Arc::new(Kernel::new_ephemeral("fill-waiting").await);
        let documents = kernel.blocks().clone();
        let ctx = ContextId::new();
        documents
            .create_document(ctx, DocumentKind::Conversation, None)
            .unwrap();
        let call = documents
            .insert_tool_call(ctx, None, None, "shell_write", serde_json::json!({}), None)
            .unwrap();
        let placeholder = "gate for shell_write is waiting on a human: nothing was run.";
        let result = documents
            .insert_tool_result(ctx, &call, Some(&call), placeholder, true, None, None)
            .unwrap();
        documents.set_status(ctx, &result, Status::Waiting).unwrap();
        let receipt = kernel.shell_operations().register(ctx, PrincipalId::system(), PrincipalId::system(),
            call, result, "echo replaced", None).unwrap();

        let kaish = EmbeddedKaish::new("fill-waiting", documents.clone(), kernel.clone(), None)
            .expect("EmbeddedKaish::new failed");
        kaish.set_context_id(ctx);
        run_into_blocks(
            &kaish,
            "echo replaced",
            &receipt,
            &kernel,
            &crate::mcp::CallContext::new(
                PrincipalId::system(), ctx, kaijutsu_types::SessionId::new(), kernel.id(),
            ),
            CommandRunOptions::default(),
        )
        .await.unwrap();

        let filled = documents
            .get_block_snapshot(ctx, &result)
            .unwrap()
            .expect("the result block still exists");
        assert_eq!(
            filled.content.trim(),
            "replaced",
            "the output must replace the placeholder, not sit beside it"
        );
        assert_eq!(filled.status, Status::Done);
    }
}
