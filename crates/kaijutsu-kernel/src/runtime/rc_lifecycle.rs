//! Runtime ownership for lifecycle triggers emitted by the beat scheduler
//! and for trampolining nested RC lifecycles off the parent `LocalSet` stack.

use std::collections::HashMap;
use std::sync::Arc;
use kaijutsu_types::{ContextId, ForkKind, PrincipalId, SessionId};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use crate::{KjCaller, KjDispatcher};
use super::admission::ContextAdmission;

/// Owned payload for a nested RC lifecycle hop queued onto the `Burst` class.
pub(crate) struct OwnedRcInvocation {
    pub verb: String,
    pub admission: ContextAdmission,
    pub parent: Option<ContextId>,
    pub fork_kind: Option<ForkKind>,
    pub drift: Option<crate::rc::DriftInfo>,
    pub vars: HashMap<String, String>,
    pub expect: Option<crate::rc::ExpectedCreate>,
    pub cancel: CancellationToken,
}

/// Cancels the child `Burst` RC task if the parent waiter future is dropped
/// before receiving the settlement receipt, so no orphan script keeps running.
struct CancelOnDrop {
    token: CancellationToken,
    completed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if !self.completed {
            self.token.cancel();
        }
    }
}

/// Enqueue a nested RC lifecycle (`rc_depth >= 1`) as a top-level `Burst` task
/// and await its settlement receipt over a `oneshot`, keeping the `LocalSet`
/// call stack and future size flat across recursion hops.
///
/// Preserves the invoking `KjCaller` verbatim (principal, actor, reviewer,
/// context, session, `privileged`, `confirmed`, `rc_depth`, `trace`,
/// `tool_call`, `turn`, `continuation`, `shell_origin`, `shell_deadline`).
/// Cancellation derives from `caller.cancel.child_token()` and also propagates
/// `owned.cancel` and pool shutdown; dropping this waiter cancels the child
/// immediately so it cleans up and settles `rc_runs` with no orphan execution.
pub(crate) async fn run_trampolined(
    dispatcher: Arc<KjDispatcher>,
    owned: OwnedRcInvocation,
    caller: KjCaller,
) -> Result<(), String> {
    let slot = dispatcher.kernel().reserve_burst_slot()?;
    let verb_for_err = owned.verb.clone();
    let parent_inv_cancel = owned.cancel.clone();
    let child_cancel = caller.cancel.child_token();
    if parent_inv_cancel.is_cancelled() {
        child_cancel.cancel();
    }

    let mut child_caller = caller;
    child_caller.cancel = child_cancel.clone();
    let mut child_inv = owned;
    child_inv.cancel = child_cancel.clone();

    let span = tracing::Span::current();
    let hook_depth = crate::mcp::broker::current_hook_depth();
    let (tx, mut rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
    let task_cancel = child_cancel.clone();
    let task_parent_inv_cancel = parent_inv_cancel.clone();
    slot.spawn(move |stop| {
        crate::mcp::broker::inherit_hook_depth(
            hook_depth,
            async move {
                // Synchronously propagate pool shutdown or parent invocation
                // cancellation before entering script discovery, so a drained
                // trampoline never starts work after cancellation.
                if stop.is_cancelled() || task_parent_inv_cancel.is_cancelled() {
                    task_cancel.cancel();
                }
                // Forward pool shutdown into the child run without selecting against
                // kaish cleanup itself (`rc/mod.rs` waits for TERM/grace/KILL).
                let done = CancellationToken::new();
                let stop_forward = task_cancel.clone();
                let done_watch = done.clone();
                let watcher = tokio::task::spawn_local(async move {
                    tokio::select! {
                        _ = stop.cancelled() => stop_forward.cancel(),
                        _ = done_watch.cancelled() => {}
                    }
                });
                let inv = crate::rc::RcInvocation {
                    verb: &child_inv.verb,
                    admission: &child_inv.admission,
                    parent: child_inv.parent,
                    fork_kind: child_inv.fork_kind,
                    drift: child_inv.drift,
                    vars: child_inv.vars,
                    cancel: child_inv.cancel,
                };
                let result = crate::rc::run_expecting_local(
                    &dispatcher,
                    inv,
                    &child_caller,
                    child_inv.expect.as_ref(),
                )
                .await;
                done.cancel();
                let _ = watcher.await;
                let _ = tx.send(result);
            }
            .instrument(span),
        )
    })?;

    let mut drop_guard = CancelOnDrop {
        token: child_cancel.clone(),
        completed: false,
    };
    let result = tokio::select! {
        biased;
        res = &mut rx => res,
        _ = parent_inv_cancel.cancelled(), if !child_cancel.is_cancelled() => {
            // Wait for the child to finish kaish cleanup and rc_runs settlement
            // before returning to the parent.
            child_cancel.cancel();
            rx.await
        }
    };
    drop_guard.completed = true;
    match result {
        Ok(outcome) => outcome,
        Err(_) => Err(format!(
            "rc lifecycle {verb_for_err}: nested trampoline task stopped before sending settlement receipt"
        )),
    }
}

/// Queue an already accepted lifecycle with its captured transport variables.
/// Archive cannot revoke its admission. The runtime signals cancellation and
/// joins rc cleanup on shutdown; the clock thread never waits for execution.
///
/// `slot` is reserved by the caller before `admit_context` — the beat
/// scheduler's `fire_lifecycle` — so admission for a clock-thread lifecycle
/// trigger is ordered ahead of its `ContextAdmission` mint like every other
/// caller's (`docs/time.md`, rule 1). The reservation was
/// already taken and never waits, so `submit` itself still returns
/// immediately for the clock thread (rule 2/6).
pub fn submit(
    dispatcher: Arc<KjDispatcher>,
    admission: ContextAdmission,
    slot: crate::runtime::RuntimeSlot,
    verb: &'static str,
    vars: HashMap<String, String>,
) -> Result<(), String> {
    slot.spawn(move |stop| async move {
        let context = admission.context();
        // The clock invokes lifecycle policy as the system performer; it does
        // not impersonate the character assigned to the target context.
        let caller = KjCaller {
            cancel: stop.child_token(),
            ..KjCaller::new(crate::invocation::Invocation::new(PrincipalId::system(), Some(context), SessionId::new()))
        };
        let invocation = crate::rc::RcInvocation {
            vars,
            ..crate::rc::RcInvocation::new(verb, &admission, &caller.cancel)
        };
        if let Err(error) = crate::rc::run(&dispatcher, invocation, &caller).await {
            tracing::warn!(context = %context, verb, "scheduled rc lifecycle: {error}");
        }
        // The scheduler detached the context at its rotate horizon; one that
        // is still live afterward goes back on its tracks.
        if verb == crate::rc::VERB_ROTATE {
            dispatcher.attach_after_rotate_verb(context);
        }
    })
}

/// Queue the `done` verb for a context whose autonomous turn just ended.
/// The turn is already over, so nothing here may fail it: a context that
/// cannot run the verb (no dispatcher, a full worker pool, archived) is
/// logged and skipped.
pub(crate) async fn fire_done(kernel: &Arc<crate::Kernel>, context: kaijutsu_types::ContextId, input: kaijutsu_types::BlockId, ending: crate::rc::DoneInfo) {
    let Some(dispatcher) = kernel.broker().kj_dispatcher().await else {
        tracing::debug!(%context, "no kj dispatcher is wired; the done verb is skipped");
        return;
    };
    let slot = match kernel.reserve_burst_admitted_slot() {
        Ok(slot) => slot,
        Err(error) => {
            tracing::warn!(%context, "the done verb was not admitted: {error}");
            return;
        }
    };
    let admission = match kernel.admit_context(context) {
        Ok(admission) => admission,
        Err(error) => {
            tracing::debug!(%context, "the done verb was not admitted: {error}");
            return;
        }
    };
    let mut vars = ending.vars();
    vars.insert("KJ_INPUT_BLOCK".into(), input.to_key());
    if let Err(error) = submit(dispatcher, admission, slot, crate::rc::VERB_DONE, vars) {
        tracing::warn!(%context, "the done verb could not start: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kj::test_helpers::{install_rc_script_file, register_context, test_dispatcher_persistent};

    #[tokio::test]
    async fn queued_lifecycle_keeps_admission_and_transport_snapshot_after_archive() {
        let dispatcher = Arc::new(test_dispatcher_persistent().await);
        dispatcher.set_self_arc();
        let context = register_context(&dispatcher, Some("queued-tick"), None, PrincipalId::new());
        crate::kj::test_helpers::perform_with_rc_dir(&dispatcher, context, "coder");
        install_rc_script_file(&dispatcher, "/config/rc/coder/tick/S00-snapshot.kai",
            "kj block create --role system --kind text --content $KJ_TICK").await;
        let kernel = dispatcher.kernel();
        let (entered, ready) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        kernel.spawn_runtime_task(move |_| async move {
            entered.send(()).unwrap();
            held.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        }).unwrap();
        ready.await.unwrap();
        let admission = kernel.admit_context(context).unwrap();
        let slot = kernel.reserve_burst_slot().unwrap();
        submit(dispatcher.clone(), admission, slot, "tick", HashMap::from([("KJ_TICK".into(), "42".into())])).unwrap();
        kernel.kernel_db().lock().archive_context(context).unwrap();
        release.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let done = {
                    let db = kernel.kernel_db().lock();
                    approval_ledger::rc_runs::list_runs(db.conn_for_ledger()).unwrap().iter().any(|run|
                        run.context_id == context.as_bytes() && run.verb == "tick"
                            && run.outcome == Some(approval_ledger::types::RcOutcome::Ok))
                };
                if done { break; }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }).await.expect("queued admission must remain valid after archive");
        assert!(kernel.blocks().block_snapshots(context).unwrap().iter().any(|block| block.content == "42"));
        kernel.shutdown_runtime_worker().await.unwrap();
    }
}
