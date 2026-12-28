//! Pin both ends before the writable shell gate. The message ID names one
//! delivery, not a durable permission to send it.

use super::*;
use crate::kernel_db::{KernelDb, KernelDbError, KernelDbResult};
use crate::kernel_db::actor_instance::{ActorDelivery, ActorInstance, ActorInstanceId, ActorMessageId, ActorRequestId};
use crate::kj::{gate, gate_policy, shell_gate, yield_intent};
use crate::runtime::structured::kaish_quote;

impl DriftCommand {
    pub(super) fn addressed(&self) -> bool {
        match self {
            Self::Push { dst, assign, assignment, reply_to, retry_message, .. } => {
                *assign || dst == ".reply-to" || assignment.is_some() || reply_to.is_some() || retry_message.is_some()
            }
            _ => false,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Send {
    Assign { dst: String, goal: String },
    Reply { id: ActorRequestId, requested: Option<ActorRequestId>, result: String },
    Retry { dst: String, id: ActorMessageId },
}

#[derive(Debug, PartialEq, Eq)]
enum Target {
    Active(ActorInstance),
    Dormant { id: ActorInstanceId, previous: ContextId },
}

#[derive(Debug)]
pub(crate) struct ActorPlan {
    argv: Vec<String>,
    source: String,
    action: Send,
    sender: ActorInstance,
    target: Target,
    original: gate::GateSpec,
    addressed: gate::GateSpec,
}

fn gate_spec(source: &str) -> Result<gate::GateSpec, String> {
    shell_gate::build_shell_gate_spec_with_stdin(source, None).map_err(|e| e.to_string())
}

fn active(db: &KernelDb, context: ContextId) -> Result<ActorInstance, String> {
    db.actor_instance(context).map_err(|e| e.to_string())?.ok_or_else(|| "no current managed actor at that address".into())
}

impl ActorPlan {
    pub(crate) fn capture(db: &KernelDb, caller: &KjCaller, source: &str) -> Result<Option<Self>, String> {
        let Some(args) = yield_intent::standalone_kj(source) else { return Ok(None) };
        let Some((verb, argv)) = args.split_first() else { return Ok(None) };
        if verb != "drift" { return Ok(None); }
        let Ok(parsed) = crate::kj::try_parse_cached::<DriftArgs, _, _>(argv) else { return Ok(None) };
        if !parsed.command.addressed() { return Ok(None); }
        if argv.iter().any(|arg| matches!(arg.as_str(), "--json" | "--confirm" | "--")) {
            return Err("use one literal command with the delivery options before the message".into());
        }
        let sender = active(db, caller.inv.context_id.ok_or("no sending context")?)?;
        let (action, target, gate_context, push_target, body) = match parsed.command {
            DriftCommand::Push { dst, retry_message: Some(message), assign, assignment, reply_to, content, stage, summarize } => {
                if assign || assignment.is_some() || reply_to.is_some() || !content.is_empty() || stage || summarize || dst == ".reply-to" {
                    return Err("give the recipient and --retry-message alone".into());
                }
                let id = ActorMessageId::parse(&message)?;
                let delivery = db.pending_actor_delivery(&caller.inv, id).map_err(|e| e.to_string())?
                    .ok_or("already delivered; no retry needed")?;
                if refs::resolve_context_arg(Some(&dst), caller, db)? != delivery.target_context {
                    return Err("the destination does not match the original recipient".into());
                }
                let t = active(db, delivery.target_context)?;
                let ctx = t.current_context;
                (Send::Retry { dst, id }, Target::Active(t), ctx, ctx.to_hex(), delivery.content)
            }
            DriftCommand::Push { dst, assign, assignment, reply_to, content, stage, summarize, retry_message: None } => {
                if stage || summarize { return Err("an assignment or result cannot be staged or summarized".into()); }
                let body = content.join(" ");
                if body.trim().is_empty() { return Err("supply a nonblank message".into()); }
                if dst == ".reply-to" {
                    if assign || reply_to.is_some() { return Err("a result cannot change its reply address".into()); }
                    let requested = assignment.as_deref().map(ActorRequestId::parse).transpose()?;
                    let (id, recipient) = db.actor_reply_address(&caller.inv, requested).map_err(|e| e.to_string())?;
                    let t = active(db, recipient)?;
                    let ctx = t.current_context;
                    (Send::Reply { id, requested, result: body.clone() }, Target::Active(t), ctx, ctx.to_hex(), body)
                } else {
                    if !assign || assignment.is_some() || reply_to.as_deref().is_some_and(|s| s != ".") {
                        return Err("use `--assign --reply-to .` to request work or `.reply-to` to return a result".into());
                    }
                    // A full 32-hex actor ID resolves strictly as a typed actor
                    // address (active or dormant), never a label or archived context.
                    if let Some(id) = ActorInstanceId::parse_hex(&dst) {
                        if let Some(actor) = db.actor_by_id(id).map_err(|e| e.to_string())? {
                            let ctx = actor.current_context;
                            (Send::Assign { dst, goal: body.clone() }, Target::Active(actor), ctx, ctx.to_hex(), body)
                        } else {
                            let previous = db.dormant_mailbox(id).map_err(|e| e.to_string())?;
                            (
                                Send::Assign { dst, goal: body.clone() },
                                Target::Dormant { id, previous },
                                previous,
                                id.to_hex(),
                                body,
                            )
                        }
                    } else {
                        let recipient = refs::resolve_context_arg(Some(&dst), caller, db)?;
                        let t = active(db, recipient)?;
                        let ctx = t.current_context;
                        (Send::Assign { dst, goal: body.clone() }, Target::Active(t), ctx, ctx.to_hex(), body)
                    }
                }
            }
            _ => return Ok(None),
        };
        refs::gate_block_context(db, caller, gate_context)?;
        let mut push = format!("kj drift push '{push_target}' ");
        push.push_str(&kaish_quote(&body));
        let addressed = gate_spec(&push)?;
        Ok(Some(Self {
            argv: argv.to_vec(),
            source: source.to_string(),
            action,
            sender,
            target,
            original: gate_spec(source)?,
            addressed,
        }))
    }

    // A one-shot shell approval cannot replay a live model turn. Require a
    // standing allow before the ordinary gate and recheck both the submitted
    // command and the actual peer when the journal accepts the delivery.
    pub(crate) fn authorize(&self, db: &KernelDb, caller: &KjCaller, config: &gate_policy::GateConfig) -> Result<(), String> {
        if caller.privileged || caller.cancel.is_cancelled() || caller.inv.request_origin_tool_call().is_none() {
            return Err("this send needs its original foreground model call".into());
        }
        if Some(self.sender.current_context) != caller.inv.context_id || active(db, self.sender.current_context)? != self.sender {
            return Err("the sender changed while the command was being checked".into());
        }
        let (target_display, reply_ctx) = match &self.target {
            Target::Active(expected) => {
                let target = expected.current_context;
                if active(db, target)? != *expected {
                    return Err("the recipient changed while the command was being checked".into());
                }
                refs::gate_block_context(db, caller, target)?;
                if let Send::Assign { dst, .. } | Send::Retry { dst, .. } = &self.action {
                    let resolved = if let Some(id) = ActorInstanceId::parse_hex(dst) {
                        db.actor_by_id(id)
                            .map_err(|e| e.to_string())?
                            .ok_or("the actor is no longer active")?
                            .current_context
                    } else {
                        refs::resolve_context_arg(Some(dst), caller, db)?
                    };
                    if resolved != target {
                        return Err("the destination now names another context".into());
                    }
                }
                (target.to_hex(), matches!(self.action, Send::Reply { .. }).then_some(target))
            }
            Target::Dormant { id, previous } => {
                if db.dormant_mailbox(*id).map_err(|e| e.to_string())? != *previous {
                    return Err("the dormant recipient changed while the command was being checked".into());
                }
                refs::gate_block_context(db, caller, *previous)?;
                (id.to_hex(), None)
            }
        };
        let performer = gate_policy::performer_of(db, caller.inv.context_id)?;
        let layers = gate_policy::Layers { config, performer: performer.as_ref() };
        for spec in [&self.original, &self.addressed] {
            if let Some(ask) = gate::ask_holding_submission(db, spec, caller).map_err(|e| e.to_string())? {
                return Err(format!("ask {ask} still holds this delivery"));
            }
            let verdict = gate_policy::evaluate_with_reply(db, spec, gate_policy::RuleCaller::of(caller), layers, reply_ctx)
                .map_err(|e| e.to_string())?.verdict();
            if verdict != approval_ledger::types::AskVerdict::Allow {
                return Err(format!("current policy does not allow delivery to {target_display}"));
            }
        }
        Ok(())
    }

    fn reserve(&self, db: &KernelDb, caller: &KjCaller, target: ContextId) -> KernelDbResult<ActorDelivery> {
        let inv = &caller.inv;
        match &self.action {
            Send::Assign { goal, .. } => db.reserve_actor_assignment(inv, target, goal),
            Send::Reply { id, requested, result } => {
                if db.actor_reply_address(inv, *requested)? != (*id, target) {
                    return Err(KernelDbError::Validation("the selected assignment changed".into()));
                }
                db.reserve_actor_reply(inv, Some(*id), result)
            }
            Send::Retry { id, .. } => db.pending_actor_delivery(inv, *id)?.ok_or_else(|| KernelDbError::Validation("already delivered".into())),
        }
    }
}

impl KjDispatcher {
    pub(super) fn drift_assignments(&self, caller: &KjCaller) -> KjResult {
        let assignments = match self.kernel_db().lock().actor_assignments(&caller.inv) {
            Ok(rows) => rows,
            Err(e) => return KjResult::Err(format!("kj drift assignments: {e}")),
        };
        let mut lines = Vec::new();
        let mut data = Vec::new();
        for row in assignments {
            let id = row.id.to_hex();
            let sender = row.reply_to.to_hex();
            let worker = row.worker.to_hex();
            let goal = row.goal_id.to_hex();
            let result = row.result_id.map(|r| r.to_hex());
            let supervisor = row.supervisor.map(|id| id.to_hex());
            lines.push(format!("{id} {} worker={worker} reply-to={sender} goal={goal} result={} completion-supervisor={}",
                row.state, result.as_deref().unwrap_or("-"), supervisor.as_deref().unwrap_or("-")));
            data.push(serde_json::json!({"assignment": id, "state": row.state, "worker": worker, "reply_to": sender,
                "goal_message": goal, "result_message": result, "completion_supervisor_context": supervisor}));
        }
        if lines.is_empty() { lines.push("No assignments.".into()); }
        KjResult::ok_with_data(lines.join("\n"), serde_json::Value::Array(data))
    }

    pub(super) async fn actor_drift(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let Some(plan) = caller.inv.shell_origin.as_ref().and_then(|o| o.delivery.as_deref()).filter(|p| p.argv == argv) else {
            return KjResult::Err("kj drift: send one literal assignment or result in a foreground model shell; nothing was sent".into());
        };
        if let Err(e) = self.require_readable_context(caller) { return e; }
        let config = match gate_policy::load_config(self.kernel().vfs(), self.kernel_db()).await {
            Ok(config) => config,
            Err(e) => return KjResult::Err(format!("kj drift: cannot check delivery policy: {e}")),
        };
        let recipient = match plan.target {
            Target::Active(actor) => actor.current_context,
            Target::Dormant { previous, .. } => previous,
        };
        if let Some(why) = self.drift_isolated_refusal(plan.sender.current_context, recipient, caller) {
            return KjResult::Err(format!("kj drift: {why}; nothing was sent"));
        }
        if let Err(why) = self.check_context_input(recipient, caller.inv.actor_id, caller).await {
            return KjResult::Err(format!("kj drift: {why}; nothing was sent"));
        }
        let authorize = |db: &KernelDb| plan.authorize(db, caller, &config).map_err(KernelDbError::Validation);
        if let Target::Dormant { id, previous } = plan.target {
            let Send::Assign { goal, .. } = &plan.action else {
                return KjResult::Err("kj drift: only assignments can be queued for a dormant actor; nothing was sent".into());
            };
            let (assignment, message) = {
                let db = self.kernel_db().lock();
                match authorize(&db).and_then(|()| db.queue_actor_assignment(&caller.inv, id, previous, goal, &plan.source)) {
                    Ok(ids) => ids,
                    Err(e) => return KjResult::Err(format!("kj drift: {e}; nothing was sent")),
                }
            };
            let assignment = assignment.to_hex();
            let message = message.to_hex();
            let actor = id.to_hex();
            return KjResult::ok_with_data(
                format!("assignment {assignment} message {message} queued for dormant actor {actor}"),
                serde_json::json!({
                    "assignment": assignment, "message": message, "actor_id": actor, "state": "queued",
                }),
            );
        }
        let Target::Active(expected) = plan.target else { unreachable!("dormant handled above") };
        let target = expected.current_context;
        if let Some(why) = self.drift_target_refusal(target) { return KjResult::Err(format!("kj drift: {why}")); }
        let admission = match self.kernel().admit_context(target) {
            Ok(admission) => admission,
            Err(why) => return KjResult::Err(format!("kj drift: {why}")),
        };
        let delivery = {
            let db = self.kernel_db().lock();
            match authorize(&db).and_then(|()| plan.reserve(&db, caller, target)) {
                Ok(delivery) => delivery,
                Err(e) => return KjResult::Err(format!("kj drift: {e}; nothing was sent")),
            }
        };
        let message = delivery.id.to_hex();
        let assignment = delivery.assignment.to_hex();
        let summary = format!("assignment {assignment} message {message}");
        let model = self.bound_model_name(delivery.source_context);
        let reply = matches!(plan.action, Send::Reply { .. } | Send::Retry { .. });
        let settling = reply.then(|| self.kernel().turns().settling_reply(target));
        let block = match self.block_store().insert_authorized_actor_drift(&delivery, model.clone(), authorize) {
            Ok(Some(block)) => block,
            Ok(None) => return KjResult::ok(format!("{summary} already delivered")),
            Err(e) => return KjResult::Err(format!("kj drift: {summary} reserved, delivery not confirmed: {e}. Check `kj drift assignments` before `kj drift push '{}' --retry-message '{message}'`", target.to_hex())),
        };
        let drift = crate::rc::DriftInfo { kind: DriftKind::Push, source_ctx: delivery.source_context, target_ctx: target, source_model: model };
        let result = self.publish_drift(admission, drift, block, summary.clone(), None, caller).await;
        drop(settling);
        if reply {
            crate::runtime::selection_wake::reconsider(self.kernel(), target).await;
        }
        let receipt = format!("{summary} delivered to {}", target.to_hex());
        match result {
            Ok(DriftDeliveryOutcome::Complete(None)) => KjResult::ok_with_data(receipt, serde_json::json!({
                "assignment": assignment, "message": message, "delivered_block": block.to_key(), "target": target.to_hex(),
            })),
            Ok(DriftDeliveryOutcome::LifecycleCancelled(why) | DriftDeliveryOutcome::LifecycleFault(why)) | Err(why) => {
                KjResult::Err(format!("{receipt}; drift lifecycle did not settle: {why}"))
            }
            Ok(DriftDeliveryOutcome::Complete(Some(ask))) => KjResult::Err(format!("{summary} held by ask {ask}")),
        }
    }
}
