//! Context execution admission, ordered against archive by the kernel database.
//!
//! Admission accepts one request. Queueing and asynchronous preparation may still
//! fail; archive cannot revoke an accepted request or its settlement destination.
//! This proof does not replace command capabilities, hooks, or approval policy.

use kaijutsu_types::ContextId;
use crate::{Kernel, kernel_db::{ContextRow, KernelDb}};

/// In-memory admission and fence state for one context. Admissions do not
/// survive restart, so one kernel sequencer owns this order; `ContextId` is
/// globally unique, keeping independent kernels and tests disjoint.
#[derive(Default)]
struct ContextGate {
    admissions: usize,
    fenced: bool,
}

fn gates() -> &'static parking_lot::Mutex<std::collections::HashMap<ContextId, ContextGate>> {
    static GATES: std::sync::OnceLock<
        parking_lot::Mutex<std::collections::HashMap<ContextId, ContextGate>>,
    > = std::sync::OnceLock::new();
    GATES.get_or_init(|| parking_lot::Mutex::new(std::collections::HashMap::new()))
}

fn enroll_admission(context: ContextId) -> Result<(), String> {
    let mut gates = gates().lock();
    if gates.get(&context).is_some_and(|gate| gate.fenced) {
        return Err(format!("context {context} is fenced for actor suspension; no new work was admitted"));
    }
    gates.entry(context).or_default().admissions += 1;
    Ok(())
}

fn release_admission(context: ContextId) {
    let mut gates = gates().lock();
    let Some(gate) = gates.get_mut(&context) else { return; };
    debug_assert!(gate.admissions > 0, "admission released more times than enrolled");
    gate.admissions = gate.admissions.saturating_sub(1);
    if gate.admissions == 0 && !gate.fenced {
        gates.remove(&context);
    }
}

fn release_fence(context: ContextId) {
    let mut gates = gates().lock();
    let Some(gate) = gates.get_mut(&context) else { return; };
    debug_assert!(gate.fenced, "actor fence released without an active fence");
    gate.fenced = false;
    if gate.admissions == 0 {
        gates.remove(&context);
    }
}

/// Held actor-suspension fence for one context. Dropping it releases the fence;
/// the caller keeps it while checking jobs and turns outside the database lock.
struct ActorFence(ContextId);

impl Drop for ActorFence {
    fn drop(&mut self) { release_fence(self.0); }
}

/// Fence `context` against new admissions and report refusal when an accepted
/// admission is still in flight. Callers hold the database guard while taking
/// the fence so acquisition and admission enrollment cannot interleave.
pub(crate) fn fence_actor(context: ContextId) -> Result<impl Drop, String> {
    let mut gates = gates().lock();
    let gate = gates.entry(context).or_default();
    if gate.fenced { return Err(format!("context {context} is already suspending")); }
    if gate.admissions != 0 {
        return Err(format!("context {context} still has work in flight; finish it before suspension"));
    }
    gate.fenced = true;
    Ok(ActorFence(context))
}

/// One accepted request in a context. Keep this proof through preparation instead
/// of checking archive again after the request has already been accepted.
#[derive(Debug)]
pub struct ContextAdmission {
    context: ContextId,
}

impl ContextAdmission {
    pub fn context(&self) -> ContextId { self.context }

    /// Mint an independent admission proof for the same context while `self` is
    /// still held (used by the RC trampoline so a child `Burst` task owns its
    /// own proof through cleanup/settlement even if the parent waiter drops).
    pub(crate) fn share(&self) -> Self {
        enroll_admission(self.context)
            .expect("cannot fence a context that already holds an active admission");
        Self { context: self.context }
    }

    /// Mint admission for a row that was successfully inserted while the caller
    /// retains the database guard. The known row avoids a second fallible read;
    /// retaining the guard keeps archive ordered after this acceptance point.
    pub(crate) fn for_inserted(row: &ContextRow) -> Self {
        assert!(!row.is_archived(), "an inserted archived context cannot admit work");
        enroll_admission(row.context_id).expect("a newly inserted context cannot be fenced before admission");
        Self { context: row.context_id }
    }

    pub(crate) fn acquire(db: &KernelDb, context: ContextId) -> Result<Self, String> {
        let row = db.get_context(context).map_err(|error| format!("could not admit execution in context {context}: {error}"))?
            .ok_or_else(|| format!("context {context} not found; no execution was admitted"))?;
        if row.is_archived() {
            return Err(format!("context {context} is archived; restore it with `kj context promote '{context}'` before starting new work"));
        }
        db.require_project_ready(context).map_err(|e| e.to_string())?;
        enroll_admission(context)?;
        Ok(Self { context })
    }
}

impl Drop for ContextAdmission {
    fn drop(&mut self) {
        release_admission(self.context);
    }
}

impl Kernel {
    /// Accept one request before its first mutation or asynchronous preparation.
    /// The database guard orders this decision against context archive. The
    /// accepted request may finish even if its context is archived afterward.
    pub fn admit_context(&self, context: ContextId) -> Result<ContextAdmission, String> {
        ContextAdmission::acquire(&self.kernel_db().lock(), context)
    }

    /// Accept and queue one context request on the existing runtime worker.
    /// The task carries admission through preparation; shutdown owns cancellation.
    ///
    /// Reserves a worker-pool slot before minting the `ContextAdmission`
    /// (`docs/time.md`, rule 1: a reservation precedes even the
    /// admission mint, not only a block write) — shell and structured `kj`
    /// submission both route through here, so fixing the order once covers
    /// both.
    pub(crate) fn spawn_context_task<F, W>(&self, context: ContextId, work: W) -> Result<(), String>
    where F: std::future::Future<Output = ()> + 'static,
        W: FnOnce(ContextAdmission, tokio_util::sync::CancellationToken) -> F + Send + 'static,
    {
        let slot = self.reserve_runtime_slot()?;
        let admission = {
            let db = self.kernel_db().lock();
            ContextAdmission::acquire(&db, context)?
        };
        slot.spawn(move |stop| work(admission, stop))
    }

    /// Queue work using an already-reserved runtime slot, acquiring
    /// `ContextAdmission` off the caller's thread so latency-critical callers
    /// (such as `beat-scheduler`) never block on `KernelDb`.
    pub fn spawn_reserved_with_deferred_admission<F, W>(
        self: &std::sync::Arc<Self>,
        slot: crate::runtime::RuntimeSlot,
        context: ContextId,
        work: W,
    ) -> Result<(), String>
    where
        F: std::future::Future<Output = ()> + 'static,
        W: FnOnce(ContextAdmission, tokio_util::sync::CancellationToken) -> F + Send + 'static,
    {
        self.spawn_reserved_with_deferred_admission_or(slot, context, work, |_| {})
    }

    /// Like [`Self::spawn_reserved_with_deferred_admission`], invoking
    /// `on_refused` on the runtime worker if deferred admission fails so
    /// callers can run recovery without blocking the submitter.
    pub fn spawn_reserved_with_deferred_admission_or<F, W, R>(
        self: &std::sync::Arc<Self>,
        slot: crate::runtime::RuntimeSlot,
        context: ContextId,
        work: W,
        on_refused: R,
    ) -> Result<(), String>
    where
        F: std::future::Future<Output = ()> + 'static,
        W: FnOnce(ContextAdmission, tokio_util::sync::CancellationToken) -> F + Send + 'static,
        R: FnOnce(&str) + Send + 'static,
    {
        let kernel = self.clone();
        slot.spawn(move |stop| async move {
            let admission = match kernel.admit_context(context) {
                Ok(admission) => admission,
                Err(error) => {
                    tracing::warn!(context = %context, "off-clock admission refused: {error}");
                    on_refused(&error);
                    return;
                }
            };
            work(admission, stop).await;
        })
    }

    /// Queue a beat-scheduler RC lifecycle using an already-reserved runtime
    /// slot, deferring `ContextAdmission::acquire` (and its `KernelDb` lock)
    /// off the `"beat-scheduler"` clock thread.
    pub fn submit_reserved_rc_lifecycle(
        self: &std::sync::Arc<Self>,
        dispatcher: std::sync::Arc<crate::KjDispatcher>,
        slot: crate::runtime::RuntimeSlot,
        context: ContextId,
        verb: &'static str,
        vars: std::collections::HashMap<String, String>,
    ) -> Result<(), String> {
        let on_refused_dispatcher = dispatcher.clone();
        self.spawn_reserved_with_deferred_admission_or(
            slot,
            context,
            move |admission, stop| async move {
                let context = admission.context();
                let caller = crate::KjCaller {
                    cancel: stop.child_token(),
                    ..crate::KjCaller::new(crate::invocation::Invocation::new(
                        kaijutsu_types::PrincipalId::system(),
                        Some(context),
                        kaijutsu_types::SessionId::new(),
                    ))
                };
                let invocation = crate::rc::RcInvocation {
                    vars,
                    ..crate::rc::RcInvocation::new(verb, &admission, &caller.cancel)
                };
                if let Err(error) = crate::rc::run(&dispatcher, invocation, &caller).await {
                    tracing::warn!(context = %context, verb, "scheduled rc lifecycle: {error}");
                }
                if verb == crate::rc::VERB_ROTATE {
                    dispatcher.attach_after_rotate_verb(context);
                }
            },
            move |_error| {
                if verb == crate::rc::VERB_ROTATE {
                    on_refused_dispatcher.attach_after_rotate_verb(context);
                }
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use kaijutsu_types::{PrincipalId, SessionId};
    use crate::kj::test_helpers::{register_context, test_dispatcher_persistent};
    use crate::runtime::context_shell::ShellIdentity;

    #[tokio::test]
    async fn accepted_shell_preparation_survives_archive_before_worker_entry() {
        for path in ["interactive", "structured", "quiet"] {
            let dispatcher = Arc::new(test_dispatcher_persistent().await);
            dispatcher.set_self_arc();
            let kernel = dispatcher.kernel();
            kernel.broker().set_kj_dispatcher(&dispatcher).await;
            // A root character, so every path runs the uncovered `echo`.
            let principal = crate::kj::test_helpers::root_character(&dispatcher);
            let context = register_context(&dispatcher, Some("admitted-before-archive"), None, principal);
            kernel.blocks().create_document(context, crate::DocKind::Conversation, None).unwrap();
            let identity = ShellIdentity { requester: principal, performer: principal, reviewer: None,
                context, session: SessionId::new() };
            let releases = crate::kj::test_helpers::park_runtime_pool(kernel).await;
            let request = async {
                match path {
                    "interactive" => {
                        let (submission, _) = crate::runtime::interactive::submit(kernel, identity,
                            crate::runtime::context_shell::ShellPolicy::Agent,
                            crate::runtime::interactive::ShellSource::Code("echo admitted-before-archive".into()), true).await.unwrap();
                        tokio::time::timeout(std::time::Duration::from_secs(5), async {
                            loop {
                                let state = kernel.shell_operations().get(&submission.operation_id, context).unwrap().unwrap();
                                if let Some(envelope) = state.envelope { break envelope.stdout; }
                                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                            }
                        }).await.unwrap()
                    }
                    "structured" | "quiet" => crate::runtime::structured::execute_kj(kernel, identity,
                        &["context".into(), "current".into()], path == "quiet").await.unwrap().unwrap().stdout,
                    _ => unreachable!(),
                }
            };
            tokio::pin!(request);
            assert!(futures::poll!(&mut request).is_pending(), "admitted preparation waits for the worker");
            assert!(kernel.shell_operations().list_for_context(context).unwrap().is_empty(), "no receipt exists before preparation");
            {
                let fenced = {
                    let _db = kernel.kernel_db().lock();
                    super::fence_actor(context)
                };
                assert!(fenced.is_err(), "{path}: an accepted queued preparation must block the actor fence");
                drop(fenced);
            }
            kernel.kernel_db().lock().archive_context(context).unwrap();
            drop(releases);
            let output = request.await;
            assert!(output.contains("admitted-before-archive"), "{path}: {output}");
            kernel.shutdown_runtime_worker().await.unwrap();
        }
    }

    /// A fence rejects new admissions until it drops; an in-flight admission
    /// blocks a fence until it drops, and a refused fence leaves none behind.
    #[tokio::test]
    async fn actor_fence_orders_admission_drop_and_new_admission() {
        let dispatcher = test_dispatcher_persistent().await;
        let kernel = dispatcher.kernel();
        let context = register_context(&dispatcher, Some("fenced-lifecycle"), None, PrincipalId::new());
        let admission = kernel.admit_context(context).unwrap();
        let refused = {
            let _db = kernel.kernel_db().lock();
            super::fence_actor(context)
        };
        assert!(refused.is_err(), "an in-flight admission blocks the fence");
        drop(admission);
        let fenced = {
            let _db = kernel.kernel_db().lock();
            super::fence_actor(context)
        }.expect("no admission remains, so the fence is taken");
        let next = {
            let db = kernel.kernel_db().lock();
            super::ContextAdmission::acquire(&db, context)
        };
        assert!(next.is_err(), "a fenced context admits no new work");
        drop(fenced);
        let reopened = kernel.admit_context(context).expect("dropping the fence admits work again");
        drop(reopened);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn unreadable_context_cannot_queue_a_factory() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let dispatcher = test_dispatcher_persistent().await;
        let kernel = dispatcher.kernel();
        let context = register_context(&dispatcher, Some("unreadable-admission"), None, PrincipalId::new());
        kernel.kernel_db().lock().conn_for_test_mut().authorizer(Some(|auth: AuthContext<'_>| match auth.action {
            AuthAction::Read { table_name: "contexts", .. } => Authorization::Deny,
            _ => Authorization::Allow,
        })).unwrap();
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = ran.clone();
        let error = kernel.spawn_context_task(context, move |_, _| async move {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }).unwrap_err();
        kernel.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();
        kernel.shutdown_runtime_worker().await.unwrap();
        assert!(error.contains("could not admit"), "{error}");
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
        assert!(kernel.shell_operations().list_for_context(context).unwrap().is_empty());
    }

    #[tokio::test]
    async fn deferred_admission_does_not_block_caller_when_kernel_db_is_locked() {
        let dispatcher = test_dispatcher_persistent().await;
        let kernel = dispatcher.kernel().clone();
        let context = register_context(&dispatcher, Some("deferred-admission"), None, PrincipalId::new());
        let slot = kernel.reserve_runtime_slot().unwrap();
        let db = kernel.kernel_db().clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = db.lock();
            locked_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(std::time::Duration::from_secs(2));
        });
        locked_rx.recv_timeout(std::time::Duration::from_secs(1)).unwrap();

        let (ran_tx, ran_rx) = tokio::sync::oneshot::channel();
        let started = std::time::Instant::now();
        kernel
            .spawn_reserved_with_deferred_admission(slot, context, move |admission, _| async move {
                assert_eq!(admission.context(), context);
                let _ = ran_tx.send(());
            })
            .unwrap();
        let submit_elapsed = started.elapsed();
        assert!(
            submit_elapsed < std::time::Duration::from_millis(50),
            "submitting with deferred admission blocked for {submit_elapsed:?}"
        );

        let _ = release_tx.send(());
        holder.join().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), ran_rx)
            .await
            .expect("deferred admission task runs after db unlocks")
            .unwrap();
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn rotate_recovery_reattaches_live_context_when_deferred_admission_refused() {
        let dispatcher = Arc::new(test_dispatcher_persistent().await);
        dispatcher.set_self_arc();
        let kernel = dispatcher.kernel().clone();
        let context = register_context(&dispatcher, Some("fenced-rotate"), None, PrincipalId::new());
        {
            let db = kernel.kernel_db().lock();
            db.upsert_track(&crate::kernel_db::PersistedTrack {
                track_id: "solo".into(),
                period_ms: 500,
                beats_per_phrase: 32,
                playhead_tick: Some(0),
                playing: false,
                score_context_id: None,
                clock_kind: "system".into(),
            })
            .unwrap();
            db.upsert_attachment(&crate::kernel_db::PersistedAttachment {
                track_id: "solo".into(),
                context_id: context,
                wakeup_every: 32,
                rotate_every_phrases: Some(1),
                ooda_armed: true,
            })
            .unwrap();
        }
        let (tx, mut rx) = crate::hyoushigi::BeatIngress::with_capacity(8);
        assert!(kernel.set_beat_ingress(tx));

        // Fence the context so deferred `admit_context` refuses, while the context
        // remains live (unarchived) in `kernel.db`.
        let _fence = {
            let _db = kernel.kernel_db().lock();
            super::fence_actor(context).unwrap()
        };
        let slot = kernel.reserve_runtime_slot().unwrap();
        kernel
            .submit_reserved_rc_lifecycle(
                dispatcher.clone(),
                slot,
                context,
                crate::rc::VERB_ROTATE,
                std::collections::HashMap::new(),
            )
            .unwrap();

        let req = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("rotate refusal must still invoke attach_after_rotate_verb")
            .expect("ingress stays open");
        assert!(
            matches!(
                req,
                crate::hyoushigi::BeatRequest::Command {
                    command: crate::hyoushigi::BeatCommand::Attach { context_id, .. },
                    ..
                } if context_id == context
            ),
            "expected re-attach BeatCommand after refused rotate admission, got {req:?}"
        );
        kernel.shutdown_runtime_worker().await.unwrap();
    }
}
