//! Turn preparation ownership and headless admission on the kernel worker.
//! FlowBus reports accepted work; it never authorizes it.

use std::sync::Arc;
use futures::FutureExt;
use tracing::Instrument;
use kaijutsu_types::{BlockId, ContextId, PrincipalId, SessionId, TurnId};
use crate::Kernel;
use crate::mcp::CallContext;
use crate::flows::{TurnFlow, TurnOrigin};
use super::llm_stream::{AdmittedTurn, spawn_admitted_turn};
use super::shell_state::context_cwd;

#[derive(Clone)]
pub struct TurnRequest {
    pub context_id: ContextId,
    pub after_block_id: BlockId,
    pub content: String,
    pub principal_id: PrincipalId,
    pub continuation_epoch: Option<i64>,
    pub score: Option<crate::hyoushigi::model::ScoreIntent>,
}

impl TurnRequest {
    fn publish_start(&self, kernel: &Kernel, turn_id: TurnId) {
        kernel.turn_flows().publish(TurnFlow::Requested {
            turn_id, context_id: self.context_id, after_block_id: self.after_block_id,
            content: self.content.clone(), principal_id: self.principal_id,
            continuation_epoch: self.continuation_epoch,
        });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnAdmission {
    Accepted { turn_id: TurnId, work_id: Option<kaijutsu_hyoushigi::WorkId> },
    AlreadyActive,
}

impl Kernel {
    /// Admit headless work before publishing its Requested event. Subscriber
    /// presence never determines execution. The lease covers startup and queuing
    /// as well as inference, so an immediate `kj wait` sees accepted work.
    ///
    /// Reserves a worker-pool slot, then mints the `ContextAdmission`
    /// (`docs/resource-admission.md`, rule 1). A caller that writes something
    /// durable of its own first — `kj drive`'s seed block — reserves and
    /// admits before that write and calls [`Self::request_turn_admitted`].
    pub fn request_turn(self: &Arc<Self>, request: TurnRequest) -> Result<TurnAdmission, String> {
        let slot = self.reserve_runtime_slot()?;
        let admission = self.admit_context(request.context_id)?;
        self.request_turn_admitted(request, slot, admission)
    }

    /// [`Self::request_turn`] with the reservation and admission the caller
    /// already holds, both taken before the caller's own durable write, so
    /// archive cannot refuse the turn after that write lands.
    pub(crate) fn request_turn_admitted(
        self: &Arc<Self>, request: TurnRequest, slot: crate::runtime::RuntimeSlot,
        admission: super::admission::ContextAdmission,
    ) -> Result<TurnAdmission, String> {
        let idle_only = request.continuation_epoch.is_some();
        self.admit_turn(request, slot, admission, idle_only, None)
    }

    /// [`Self::request_turn`] for a wake: starts a turn only when the context
    /// has none running, returning [`TurnAdmission::AlreadyActive`] otherwise.
    pub(crate) fn request_turn_if_idle(self: &Arc<Self>, request: TurnRequest) -> Result<TurnAdmission, String> {
        let slot = self.reserve_runtime_slot()?;
        let admission = self.admit_context(request.context_id)?;
        self.request_turn_if_idle_admitted(request, slot, admission)
    }

    /// [`Self::request_turn_admitted`] for a wake: the turn starts only when
    /// the context has none running, and a busy context answers
    /// [`TurnAdmission::AlreadyActive`] with nothing queued.
    pub(crate) fn request_turn_if_idle_admitted(
        self: &Arc<Self>, request: TurnRequest, slot: crate::runtime::RuntimeSlot,
        admission: super::admission::ContextAdmission,
    ) -> Result<TurnAdmission, String> {
        self.admit_turn(request, slot, admission, true, None)
    }

    pub(super) fn request_selection_wake(self: &Arc<Self>, request: TurnRequest,
        matched: &super::selection_wake::Match,
    ) -> Result<TurnAdmission, String> {
        let slot = self.reserve_runtime_slot()?;
        let admission = self.admit_context(request.context_id)?;
        self.admit_turn(request, slot, admission, true, Some(matched))
    }

    /// `Err` when the provider declined the context's latest turn. A drive or
    /// wake would send the same request again and be declined again, so none
    /// runs until a person's prompt starts a newer turn. A failure to read
    /// the turn record also refuses: the hold is never skipped on a guess.
    pub(crate) fn refusal_hold(&self, context: ContextId) -> Result<(), String> {
        match self.kernel_db().lock().last_turn_was_refused(context) {
            Ok(false) => Ok(()),
            Ok(true) => Err("the provider declined this context's last request, and sending it again would likely be declined too; \
                             its reviewer can allow the refusal ask (`kj ledger list`), a person's prompt continues it, \
                             and `kj context rotate` starts fresh from a handoff".to_string()),
            Err(error) => Err(format!("could not read the context's last turn: {error}")),
        }
    }

    /// `Err` when an external client drives the context (its stored
    /// placement is `client`) and no sidecar driver is attached to it:
    /// the kernel runs no turns there, whoever asks. A failure to read the
    /// placement also refuses.
    pub(crate) fn client_placement_hold(&self, context: ContextId) -> Result<(), String> {
        let db = self.kernel_db().lock();
        match db.context_placement(context) {
            Ok(crate::kernel_db::ContextPlacement::Kernel) => Ok(()),
            Ok(crate::kernel_db::ContextPlacement::Client) if self.sidecars().is_attached(context) => Ok(()),
            Ok(crate::kernel_db::ContextPlacement::Client) => {
                let name = db.get_context(context).ok().flatten().and_then(|row| row.label).unwrap_or_else(|| context.short());
                Err(format!(
                    "context '{name}' is driven by an external client and runs no kernel turns; \
                     send content with `kj drift push '{name}' '<text>'`"
                ))
            }
            Err(error) => Err(format!("could not read the placement of context {}: {error}", context.short())),
        }
    }

    fn admit_turn(
        self: &Arc<Self>, request: TurnRequest, slot: crate::runtime::RuntimeSlot,
        admission: super::admission::ContextAdmission, idle_only: bool,
        matched: Option<&super::selection_wake::Match>,
    ) -> Result<TurnAdmission, String> {
        assert_eq!(admission.context(), request.context_id, "admission belongs to its request");
        self.client_placement_hold(request.context_id)?;
        // A request, a wake or a resume never starts a console assist turn;
        // the refusal comes before a lease or a startup exists to write an error.
        super::console_assist::assist_hold(self, request.context_id)?;
        self.refusal_hold(request.context_id)?;
        // The lease begins under the database guard, as the admission mint
        // does in `prompt::submit`, so both stay ordered against archive.
        let mut lease = {
            let db = self.kernel_db().lock();
            let lease = if idle_only {
                match self.turns().begin_if_idle(request.context_id) {
                    // Check after taking the idle slot: the predecessor may
                    // unregister between a prior check and begin_if_idle.
                    Some(_) if request.continuation_epoch.is_some() && self.turns().rotation_settling(request.context_id) =>
                        return Ok(TurnAdmission::AlreadyActive),
                    Some(lease) => lease,
                    None => return Ok(TurnAdmission::AlreadyActive),
                }
            } else {
                self.turns().begin(request.context_id)
            };
            if let Some(matched) = matched {
                if self.turns().reply_settling(request.context_id)
                    || !matched.claim(&db, lease.id()).map_err(|e| e.to_string())?
                {
                    return Ok(TurnAdmission::AlreadyActive);
                }
            }
            lease
        };
        let turn_id = lease.id();
        let score = request.score.as_ref().map(|intent|
            crate::hyoushigi::model::admit(self, &mut lease, request.after_block_id, intent)
        ).transpose()?;
        let work_id = score.as_ref().map(|(id, _)| *id);
        let accepted = request.clone();
        let (release, ready) = tokio::sync::oneshot::channel();
        let admitted = queue_startup(self, StartupRequest {
            admission, lease, request: accepted, origin: TurnOrigin::Autonomous,
            tool_ctx: None, session: SessionId::new(), submit: None, joins_live_turn: false,
            human: None,
        }, Some(ready), slot);
        if let Err(error) = admitted {
            if let Some((id, timeline)) = score { timeline.lock().cancel(id); }
            if matched.is_some() { stop_selection_startup(self, turn_id, &error); }
            return Err(error);
        }
        request.publish_start(self, turn_id);
        // The worker cannot publish a terminal event ahead of Requested.
        let _ = release.send(());
        Ok(TurnAdmission::Accepted { turn_id, work_id })
    }
}

fn stop_selection_startup(kernel: &Kernel, turn: TurnId, reason: &str) {
    if let Err(error) = super::selection_wake::startup_stopped(&kernel.kernel_db().lock(), turn, reason) {
        tracing::warn!(%turn, %error, "could not settle reply wake startup");
    }
}

/// Preparation and inference share one lease, even while a caller waits for
/// the startup result. Dropping that wait does not cancel accepted work.
pub(crate) struct StartupRequest {
    pub admission: super::admission::ContextAdmission,
    pub lease: super::turn_state::TurnLease,
    pub request: TurnRequest,
    pub origin: TurnOrigin,
    pub tool_ctx: Option<CallContext>,
    pub session: SessionId,
    pub submit: Option<(crate::rc::SubmitInfo, crate::KjCaller)>,
    /// Submitted input, which joins the context's running turn when that
    /// turn accepts it (`TurnState::offer_input`) instead of starting one.
    pub joins_live_turn: bool,
    /// The proof that a person deliberately asked for this turn in their own
    /// console assist context. Only `console_assist::submit` supplies one;
    /// every other start passes `None` and a console assist context refuses it
    /// (`turn_identity::resolve_for_context`).
    pub human: Option<super::console_assist::HumanAdmission>,
}

pub(crate) fn queue_startup(
    kernel: &Arc<Kernel>, accepted: StartupRequest,
    ready: Option<tokio::sync::oneshot::Receiver<()>>,
    slot: crate::runtime::RuntimeSlot,
) -> Result<tokio::sync::oneshot::Receiver<Result<(), String>>, String> {
    // Every turn start passes here, so no path runs a turn in a
    // client-driven context.
    kernel.client_placement_hold(accepted.request.context_id)?;
    // Recorded before the startup task runs, so the turn's origin is known
    // for as long as it is accepted.
    accepted.lease.set_origin(accepted.origin);
    let (reply, result) = tokio::sync::oneshot::channel();
    let host = kernel.clone();
    let span = tracing::Span::current();
    slot.spawn(move |stop| async move {
        let StartupRequest { admission, lease, request, origin, tool_ctx, session, submit, joins_live_turn, human } = accepted;
        let turn_id = lease.id();
        let interrupt = lease.interrupt();
        let cancel = interrupt.cancel.clone();
        if let Some(ready) = ready
            && ready.await.is_err()
        {
            drop(lease);
            let error = "turn admission ended before publication".to_string();
            report_failure(&host, turn_id, &request, origin, error.clone());
            let _ = reply.send(Err(error));
            return;
        }
        let outcome = {
            let startup = std::panic::AssertUnwindSafe(async {
                if let Some((info, caller)) = submit {
                    let dispatcher = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err("turn cancelled before submit lifecycle".to_string()),
                        dispatcher = host.broker().kj_dispatcher() => dispatcher
                            .ok_or("submit lifecycle requires a registered kj dispatcher")?,
                    };
                    crate::rc::run(&dispatcher, crate::rc::RcInvocation {
                        vars: info.vars(),
                        ..crate::rc::RcInvocation::new(crate::rc::VERB_SUBMIT, &admission, &cancel)
                    }, &caller).await.map_err(|error| format!("rc submit lifecycle: {error}"))?;
                }
                // Offered after the submit lifecycle, so the input's rc
                // output is already in the log when the running turn reads it.
                if joins_live_turn && host.turns().offer_input(request.context_id, super::turn_state::LiveInput {
                    block: request.after_block_id,
                    wake: super::turn_state::Wake::Submit { principal: request.principal_id, session },
                }) {
                    tracing::info!(context.id = %request.context_id, block.id = %request.after_block_id,
                        "Input joined the running turn");
                    return Ok(());
                }
                let is_client = host.kernel_db().lock().context_placement(request.context_id)
                    .map_err(|e| format!("could not read the placement of context {}: {e}", request.context_id.short()))?
                    == crate::kernel_db::ContextPlacement::Client;
                if is_client {
                    if request.continuation_epoch.is_some()
                        && super::selection_wake::is_selection_turn(&host.kernel_db().lock(), turn_id).map_err(|e| e.to_string())?
                    {
                        return Err("reply wakes require kernel placement".into());
                    }
                    host.sidecars().admit_turn(&host, lease, admission, request.clone(), origin)?;
                    // Autonomous turns already published Requested before releasing `ready`.
                    if origin == TurnOrigin::Interactive {
                        request.publish_start(&host, turn_id);
                    }
                    return Ok(());
                }
                // An interactive submit can join another turn without starting one.
                if origin == TurnOrigin::Interactive {
                    request.publish_start(&host, turn_id);
                }
                let tool_ctx = match tool_ctx {
                    Some(context) => context,
                    None => match context_cwd(&host, request.context_id)? {
                        Some(cwd) => crate::mcp::CallContext::new(request.principal_id, request.context_id, session, host.id()).with_cwd(cwd),
                        None => crate::mcp::CallContext::new(request.principal_id, request.context_id, session, host.id()),
                    },
                };
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err("turn cancelled before model startup".into()),
                    result = spawn_admitted_turn(&host, AdmittedTurn {
                        context_id: request.context_id, after_block_id: request.after_block_id, tool_ctx,
                        user_principal_id: request.principal_id, origin,
                        continuation_epoch: request.continuation_epoch, turn_lease: lease,
                        context_admission: admission, human: human.as_ref(),
                    }) => result,
                }
            }).catch_unwind();
            tokio::pin!(startup);
            tokio::select! {
                biased;
                _ = stop.cancelled() => { interrupt.hard(); startup.await },
                outcome = &mut startup => outcome,
            }
        };
        match outcome {
            Ok(result) => {
                if let Err(error) = &result {
                    if request.continuation_epoch.is_some() { stop_selection_startup(&host, turn_id, error); }
                    if cancel.is_cancelled() {
                        host.turn_flows().publish(TurnFlow::Completed {
                            turn_id, context_id: request.context_id, principal_id: request.principal_id,
                            output_block_id: None, origin,
                            reason: crate::flows::TurnStopReason::Cancelled { immediate: true },
                        });
                    } else {
                        report_failure(&host, turn_id, &request, origin, error.clone());
                    }
                }
                let result = if result.is_err() && stop.is_cancelled() {
                    Err("kernel runtime shut down before turn startup".to_string())
                } else { result };
                let _ = reply.send(result);
            }
            Err(panic) => {
                let error = "turn startup panicked".to_string();
                report_failure(&host, turn_id, &request, origin, error.clone());
                let _ = reply.send(Err(error));
                std::panic::resume_unwind(panic);
            }
        }
    }.instrument(span))?;
    Ok(result)
}

/// Watch a startup nobody waits on. Startup reports its own failures; a
/// startup the runtime dropped before it answered is reported here, in the
/// transcript and on `TurnFlow::Failed`, the way startup reports one.
pub(crate) fn watch_startup(
    kernel: &Arc<Kernel>, turn_id: TurnId, request: TurnRequest, origin: TurnOrigin,
    startup: tokio::sync::oneshot::Receiver<Result<(), String>>,
) {
    let kernel = kernel.clone();
    tokio::spawn(async move {
        match startup.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(context.id = %request.context_id,
                block.id = %request.after_block_id, %error, "input committed; its turn did not start"),
            Err(_) => {
                let error = "turn preparation stopped before replying".to_string();
                tracing::error!(context.id = %request.context_id, block.id = %request.after_block_id,
                    "input committed; {error}");
                report_failure(&kernel, turn_id, &request, origin, error);
            }
        }
    });
}

pub(crate) fn report_failure(kernel: &Arc<Kernel>, turn_id: TurnId, request: &TurnRequest, origin: TurnOrigin, error: String) {
    let payload = kaijutsu_types::ErrorPayload {
        category: kaijutsu_types::ErrorCategory::Stream,
        severity: kaijutsu_types::ErrorSeverity::Error,
        code: None,
        detail: Some(format!("turn failed to run for this context: {error}")),
        span: None, source_kind: None,
    };
    if let Err(insert_error) = kernel.blocks().insert_error_block_as(
        request.context_id, &request.after_block_id, &payload, payload.summary_line(),
        Some(request.principal_id),
    ) {
        tracing::error!("failed to record rejected turn: {insert_error}");
    }
    let failed = TurnFlow::Failed {
        turn_id,
        context_id: request.context_id, principal_id: request.principal_id,
        error, origin,
    };
    // A turn that never started still ends the way a running one does, so the
    // `done` verb hears of it.
    let ending = crate::rc::DoneInfo::from_ending(&failed, origin, None, false);
    kernel.turn_flows().publish(failed);
    if let Some(ending) = ending {
        let (kernel, context) = (kernel.clone(), request.context_id);
        let input = request.after_block_id;
        tokio::spawn(async move { super::rc_lifecycle::fire_done(&kernel, context, input, ending).await });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kj::test_helpers::{register_context, test_dispatcher};

    #[tokio::test]
    async fn archived_context_refuses_headless_admission_without_publishing_work() {
        let dispatcher = test_dispatcher().await;
        let principal = PrincipalId::new();
        let context = register_context(&dispatcher, Some("archived-turn"), None, principal);
        let blocks = dispatcher.block_store();
        blocks.create_document(context, crate::DocumentKind::Conversation, None).unwrap();
        let anchor = blocks.insert_block_as(context, None, None, kaijutsu_types::Role::User,
            kaijutsu_types::BlockKind::Text, "seed", kaijutsu_types::Status::Done,
            kaijutsu_types::ContentType::Plain, Some(principal)).unwrap();
        dispatcher.kernel_db().lock().archive_context(context).unwrap();
        let mut requested = dispatcher.kernel().turn_flows().subscribe("turn.requested");
        let result = dispatcher.kernel().request_turn(TurnRequest {
            score: None, context_id: context, after_block_id: anchor,
            content: String::new(), principal_id: principal, continuation_epoch: None,
        });
        dispatcher.kernel().shutdown_runtime_worker().await.unwrap();
        let error = result.expect_err("archived context must not admit a headless turn");
        assert!(error.contains("archived"), "{error}");
        assert!(!dispatcher.kernel().turn_in_flight(context));
        assert!(tokio::time::timeout(std::time::Duration::from_millis(20), requested.recv()).await.is_err());
        assert_eq!(blocks.block_snapshots(context).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn unreadable_cwd_fails_before_headless_model_startup() {
        let dispatcher = test_dispatcher().await;
        let principal = PrincipalId::new();
        let context = register_context(&dispatcher, Some("bad-cwd"), None, principal);
        let blocks = dispatcher.block_store();
        blocks.create_document(context, crate::DocumentKind::Conversation, None).unwrap();
        let anchor = blocks.insert_block_as(context, None, None, kaijutsu_types::Role::User,
            kaijutsu_types::BlockKind::Text, "seed", kaijutsu_types::Status::Done,
            kaijutsu_types::ContentType::Plain, Some(principal)).unwrap();
        dispatcher.kernel_db().lock().conn_for_ledger().execute_batch(
            "ALTER TABLE context_shell RENAME TO unavailable_context_shell"
        ).unwrap();
        let mut failures = dispatcher.kernel().turn_flows().subscribe("turn.failed");
        dispatcher.kernel().request_turn(TurnRequest {
            score: None,
            context_id: context, after_block_id: anchor, content: String::new(),
            principal_id: principal, continuation_epoch: None,
        }).unwrap();
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), failures.recv())
            .await.unwrap().unwrap();
        match event.payload {
            TurnFlow::Failed { error, .. } => assert!(error.contains("context_shell"), "{error}"),
            other => panic!("expected failed startup, got {other:?}"),
        }
        assert!(!dispatcher.kernel().turn_in_flight(context));
        dispatcher.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// A startup dropped before it answered still reports the failure once,
    /// in the transcript and on `TurnFlow::Failed`, though nobody waits on it.
    #[tokio::test]
    async fn a_startup_dropped_before_it_answered_reports_the_failure() {
        let dispatcher = test_dispatcher().await;
        let principal = PrincipalId::new();
        let context = register_context(&dispatcher, Some("dropped-startup"), None, principal);
        let blocks = dispatcher.block_store();
        blocks.create_document(context, crate::DocumentKind::Conversation, None).unwrap();
        let input = blocks.insert_block_as(context, None, None, kaijutsu_types::Role::User,
            kaijutsu_types::BlockKind::Text, "submitted", kaijutsu_types::Status::Done,
            kaijutsu_types::ContentType::Plain, Some(principal)).unwrap();
        let mut failures = dispatcher.kernel().turn_flows().subscribe("turn.failed");
        let (reply, startup) = tokio::sync::oneshot::channel();
        drop(reply);
        watch_startup(dispatcher.kernel(), TurnId::new(), TurnRequest {
            score: None, context_id: context, after_block_id: input, content: String::new(),
            principal_id: principal, continuation_epoch: None,
        }, TurnOrigin::Interactive, startup);
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), failures.recv())
            .await.unwrap().unwrap();
        match event.payload {
            TurnFlow::Failed { error, origin, .. } => {
                assert!(error.contains("stopped before replying"), "{error}");
                assert_eq!(origin, TurnOrigin::Interactive);
            }
            other => panic!("expected failed startup, got {other:?}"),
        }
        let errors: Vec<_> = blocks.block_snapshots(context).unwrap().into_iter()
            .filter(|block| block.status == kaijutsu_types::Status::Error).collect();
        assert_eq!(errors.len(), 1, "one record of the dropped startup: {errors:?}");
    }

    #[tokio::test]
    async fn submit_rc_admission_fault_prevents_provider_startup() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::Arc;

        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        dispatcher.kernel().broker().set_kj_dispatcher(&dispatcher).await;
        let kernel = dispatcher.kernel().clone();
        let principal = PrincipalId::new();
        let context = register_context(&dispatcher, Some("submit-rc-fault"), None, principal);
        let blocks = dispatcher.block_store();
        blocks.create_document(context, crate::DocumentKind::Conversation, None).unwrap();
        let input = blocks.insert_block_as(context, None, None, kaijutsu_types::Role::User,
            kaijutsu_types::BlockKind::Text, "submitted", kaijutsu_types::Status::Done,
            kaijutsu_types::ContentType::Plain, Some(principal)).unwrap();
        let admission = {
            let db = kernel.kernel_db().lock();
            crate::runtime::admission::ContextAdmission::acquire(&db, context).unwrap()
        };
        let lease = kernel.turns().begin(context);
        let caller = crate::kj::KjCaller {
            cancel: lease.interrupt().cancel.child_token(),
            ..crate::kj::KjCaller::new(crate::invocation::Invocation::new(principal, Some(context), SessionId::new()))
        };
        kernel.kernel_db().lock().conn_for_test_mut().authorizer(Some(|auth: AuthContext<'_>| match auth.action {
            AuthAction::Insert { table_name: "rc_runs" } => Authorization::Deny,
            _ => Authorization::Allow,
        })).unwrap();
        let slot = kernel.reserve_runtime_slot().unwrap();
        let result = queue_startup(&kernel, StartupRequest {
            admission, lease,
            request: TurnRequest { context_id: context, after_block_id: input, content: String::new(),
                principal_id: principal, continuation_epoch: None, score: None },
            origin: TurnOrigin::Interactive, tool_ctx: None, session: caller.inv.session_id,
            submit: Some((crate::rc::SubmitInfo { input_block: input, edge_block: None,
                edge_shown: None, log_tail: None, turn_live: false }, caller)),
            joins_live_turn: false, human: None,
        }, None, slot).unwrap().await.unwrap();
        kernel.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();

        let error = result.expect_err("submit rc admission fault must stop startup");
        assert!(error.contains("rc submit lifecycle"), "{error}");
        assert!(!kernel.turn_in_flight(context), "failed submit lifecycle must release its turn lease");
        kernel.shutdown_runtime_worker().await.unwrap();
    }
}
