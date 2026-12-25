//! Stage the new conversation before claiming the lease. A losing wake owns
//! only its unpublished document, never the other caller's context.

use super::*;
use crate::kernel_db::actor_instance::ActorLetter;
use crate::kj::{gate, gate_policy, shell_gate};
use crate::runtime::structured::kaish_quote;
use kaijutsu_types::{BlockKind, ContentType, Role, Status};

fn authorize_wake_letter(
    db: &KernelDb,
    config: &gate_policy::GateConfig,
    next: ContextId,
    letter: &ActorLetter,
    sender_ctx: ContextId,
) -> Result<(), KernelDbError> {
    let rule_caller = gate_policy::RuleCaller {
        context_id: Some(sender_ctx),
        actor_id: letter.performer,
        principal_id: letter.requester,
    };
    let performer = gate_policy::performer_of(db, Some(sender_ctx))
        .map_err(KernelDbError::Validation)?;
    let layers = gate_policy::Layers { config, performer: performer.as_ref() };
    let original = shell_gate::build_shell_gate_spec_with_stdin(&letter.statement, None)
        .map_err(|e| KernelDbError::Validation(e.to_string()))?;
    let mut push = format!("kj drift push '{}' ", next.to_hex());
    push.push_str(&kaish_quote(&letter.body));
    let addressed = shell_gate::build_shell_gate_spec_with_stdin(&push, None)
        .map_err(|e| KernelDbError::Validation(e.to_string()))?;
    for spec in [&original, &addressed] {
        if let Some(ask) = gate::ask_holding_rule_caller(db, spec, &rule_caller)? {
            return Err(KernelDbError::Validation(format!(
                "ask {ask} still holds queued assignment '{}'",
                letter.id.to_hex()
            )));
        }
        let verdict = gate_policy::evaluate_with_reply(db, spec, rule_caller, layers, None)
            .map_err(|e| KernelDbError::Validation(e.to_string()))?
            .verdict();
        if verdict != approval_ledger::types::AskVerdict::Allow {
            return Err(KernelDbError::Validation(format!(
                "current policy does not allow delivering queued assignment '{}' to {}",
                letter.id.to_hex(),
                next.to_hex()
            )));
        }
    }
    Ok(())
}

impl KjDispatcher {
    pub(super) async fn wake_actor(&self, id: ActorInstanceId, caller: &KjCaller) -> Result<KjResult, String> {
        let config = gate_policy::load_config(self.kernel().vfs(), self.kernel_db())
            .await
            .map_err(|e| format!("cannot check delivery policy: {e}"))?;
        let next = ContextId::new();
        let (old, label, actor, delivered_assignments) = match self.prepare_actor_wake(id, next, &config, caller) {
            Ok(claimed) => claimed,
            Err(e) => {
                let cleanup = self.discard_unowned_document(next);
                return Err(format!("{cleanup}{e}"));
            }
        };
        let address = id.to_hex();
        let live = next.to_hex();
        // Once the lease commits, report its ID even if a cache cannot be
        // refreshed. Retrying wake cannot repair an already active actor.
        let fault = |e: String| format!("actor '{address}' is awake in '{live}' but registration failed: {e}");
        self.drift_router().write().register(next, Some(&label), None, caller.inv.principal_id)
            .map_err(|e| fault(e.to_string()))?;
        self.kernel().broker().binding_checked(&next).await.map_err(|e| fault(e.to_string()))?;
        let mut message = format!("actor '{address}' is awake in '{live}'; no turn started");
        if !delivered_assignments.is_empty() {
            message.push_str(&format!(
                "; delivered {} queued assignment(s): {}",
                delivered_assignments.len(),
                delivered_assignments.join(", "),
            ));
        }
        Ok(KjResult::ok_with_data(
            message,
            serde_json::json!({
                "actor_id": address,
                "context_id": live,
                "previous": old.to_hex(),
                "generation": actor.generation,
                "delivered_assignments": delivered_assignments,
            }),
        ))
    }

    fn prepare_actor_wake(
        &self,
        id: ActorInstanceId,
        next: ContextId,
        config: &gate_policy::GateConfig,
        caller: &KjCaller,
    ) -> Result<(ContextId, String, ActorInstance, Vec<String>), String> {
        let (checkpoint, binding, index, checks, letters) = {
            let db = self.kernel_db().lock();
            let checkpoint = db.actor_checkpoint(id).map_err(db_error)?;
            self.actor_console(&db, caller, checkpoint.previous)?;
            db.settle_authority(checkpoint.performer).map_err(db_error)?;
            let binding = db.get_context_binding(checkpoint.previous).map_err(db_error)?.unwrap_or_default();
            let mut index = Vec::new();
            for (_, slug, board) in db.actor_boards(Some(id)).map_err(db_error)?.into_iter()
                .filter(|(_, _, b)| b.archived_at.is_none()).take(8)
            {
                let handle = format!("@actor/{}/{slug}", id.to_hex());
                let topics = db.list_topics(board.board_id, None, None, Some(4)).map_err(db_error)?;
                index.push(serde_json::json!({"board":handle,
                    "topics":topics.into_iter().map(|t| t.document_id.to_hex()).collect::<Vec<_>>() }));
            }
            let checks = db.actor_check_index(id).map_err(db_error)?;
            let letters = db.actor_inbox(id).map_err(db_error)?;
            (checkpoint, binding, index, checks, letters)
        };
        let old = checkpoint.previous;
        let store = self.block_store();
        let (version, blocks) = {
            let entry = store.get(old).ok_or("the archived document is unavailable")?;
            (entry.doc.version(), entry.doc.blocks_ordered())
        };
        let filter = crate::blocks::ForkBlockFilter {
            exclude_block_ids: blocks.iter().filter(|b| !crate::llm::is_system_prompt_section(b))
                .map(|b| b.id.to_key()).collect(),
            ..Default::default()
        };
        store.fork_document_filtered_checked(old, next, kaijutsu_types::now_millis(), &filter, Some(version))
            .map_err(|e| e.to_string())?;
        let mut loads = super::super::tool::carried_loads(&blocks, &[], |b| b.ephemeral);
        for (instance, tools) in &mut loads {
            tools.retain(|tool| binding.allows_tool(instance, tool));
        }
        loads.retain(|(_, tools)| !tools.is_empty());
        self.write_loads(next, &loads, caller.inv.actor_id)?;
        // Handoffs and board handles are user data, not a new system prompt.
        let note = serde_json::json!({
            "actor":id.to_hex(), "archived_context":old.to_hex(), "boards":index, "handoff":checkpoint.handoff,
            "check_receipts":checks,
        });
        store.insert_block_as(next, None, store.last_block_id(next).as_ref(), Role::User, BlockKind::Notification,
            format!("Actor recovery record (reference only): {note}"), Status::Done, ContentType::Plain,
            Some(caller.inv.actor_id)).map_err(|e| e.to_string())?;

        let letter_entries: Vec<(ActorLetter, Option<String>)> = letters
            .iter()
            .map(|letter| (letter.clone(), self.bound_model_name(letter.source)))
            .collect();
        let actor = store
            .commit_actor_wake(
                next,
                &letter_entries,
                |db, write_inbox_ops| {
                    self.actor_console(db, caller, old)
                        .map_err(KernelDbError::Validation)?;
                    db.resume_actor_into(id, old, next, |tx| {
                        let current = tx.get_context_binding(next)?.unwrap_or_default();
                        if loads.iter().any(|(instance, tools)| {
                            tools.iter().any(|tool| !current.allows_tool(instance, tool))
                        }) {
                            return Err(KernelDbError::Validation(
                                "the loadout narrowed while preparing the new context; reconcile it before waking".into(),
                            ));
                        }
                        write_inbox_ops(tx)
                    })
                },
                |tx, receipts| {
                    if letters.is_empty() {
                        return Ok(());
                    }
                    tx.accept_actor_inbox(id, next, &letters, receipts, |letter, sender_ctx| {
                        authorize_wake_letter(tx, config, next, letter, sender_ctx)
                    })
                },
            )
            .map_err(|e| e.to_string())?;
        let delivered_assignments = letters.iter().map(|letter| letter.assignment.to_hex()).collect();
        Ok((old, checkpoint.label, actor, delivered_assignments))
    }
}
