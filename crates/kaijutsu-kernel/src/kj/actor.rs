//! Managed actors use one current context or one dormant checkpoint. Waking
//! prepares a fresh context; driving a turn is a separate operation.

use clap::{Parser, Subcommand};
use super::effect::{Classify, Effect};
use super::{KjCaller, KjDispatcher, KjResult, clap_help_for};
use crate::kernel_db::{KernelDb, KernelDbError, actor_instance::{ActorInstance, ActorInstanceId, ActorRequestId, ActorSummary}};
use kaijutsu_types::ContextId;

mod wake;
#[cfg(test)]
mod tests;

fn db_error(e: KernelDbError) -> String { e.to_string() }

fn actor_id(s: &str) -> Result<ActorInstanceId, String> {
    ActorInstanceId::parse_hex(s).ok_or_else(|| "give the full 32-digit actor ID, not a context or label".into())
}

fn summary_json(s: &ActorSummary, detailed: bool) -> serde_json::Value {
    let ctx_hex = s.context_id.to_hex();
    let (current_context, previous_context) = if s.state == "live" {
        (Some(ctx_hex), None)
    } else {
        (None, Some(ctx_hex))
    };
    let open_assignments: Vec<String> = s.open_assignments.iter().map(|a| a.id.to_hex()).collect();
    let mut value = serde_json::json!({
        "actor_id": s.id.to_hex(),
        "state": s.state,
        "label": s.label,
        "current_context": current_context,
        "previous_context": previous_context,
        "generation": s.generation,
        "inbox": s.inbox_count,
        "open_assignments": open_assignments,
    });
    if detailed {
        let obj = value.as_object_mut().expect("summary json is an object");
        obj.insert("performer".into(), serde_json::json!(s.performer.to_hex()));
        obj.insert("handoff".into(), serde_json::json!(s.handoff));
        obj.insert("supervisor".into(), serde_json::json!(s.supervisor.map(|c| c.to_hex())));
        obj.insert("supervisor_actor".into(), serde_json::json!(s.supervisor_actor.map(|a| a.to_hex())));
        obj.insert(
            "assignments".into(),
            serde_json::json!(s.open_assignments.iter().map(|a| serde_json::json!({
                "assignment_id": a.id.to_hex(),
                "state": a.state,
            })).collect::<Vec<_>>()),
        );
    }
    value
}

fn format_summary_line(s: &ActorSummary) -> String {
    let label = s.label.as_deref().unwrap_or("-");
    let open = if s.open_assignments.is_empty() {
        "-".to_string()
    } else {
        s.open_assignments.iter().map(|a| a.id.to_hex()).collect::<Vec<_>>().join(",")
    };
    format!(
        "{}  {}  label={}  ctx={}  gen={}  inbox={}  open={}",
        s.id.to_hex(),
        s.state,
        label,
        s.context_id.to_hex(),
        s.generation,
        s.inbox_count,
        open,
    )
}

#[derive(Parser, Debug)]
#[command(name = "actor", about = "Inspect, suspend, wake, cancel assignments for, and retire managed workers", no_binary_name = true, disable_help_subcommand = true)]
pub(crate) struct ActorArgs {
    #[command(subcommand)]
    command: ActorCommand,
}

#[derive(Subcommand, Debug)]
enum ActorCommand {
    /// List managed actors visible to this caller.
    List,
    /// Show one managed actor's state, context, inbox count, and open assignments.
    Show {
        /// Full 32-digit actor ID.
        actor: String,
    },
    /// Archive an idle actor's context without creating a replacement.
    Suspend {
        /// Live worker context label or ID.
        context: String,
        /// Optional handoff, at most 4096 bytes. Put detailed findings on the actor board.
        #[arg(long)]
        handoff: Option<String>,
    },
    /// Prepare one fresh context. Does not run a model turn.
    Wake {
        /// Full 32-digit actor ID returned by suspend, not the archived context ID.
        actor: String,
    },
    /// Cancel a queued, open, or replying assignment so a blocked actor can wake or retire.
    Cancel {
        /// Full 32-digit assignment ID from `kj actor list`, `kj actor show`, or `kj drift assignments`.
        assignment: String,
    },
    /// Close a dormant address after its work and children are settled. Requires --confirm.
    Retire {
        /// Full 32-digit actor ID. History, boards and workspace files remain available.
        actor: String,
    },
}

impl Classify for ActorArgs {
    fn effect(&self) -> Effect {
        match self.command {
            ActorCommand::List | ActorCommand::Show { .. } => Effect::Read,
            ActorCommand::Suspend { .. } | ActorCommand::Wake { .. } | ActorCommand::Cancel { .. } => Effect::Write,
            ActorCommand::Retire { .. } => Effect::Destroy,
        }
    }
}

impl KjDispatcher {
    pub(super) async fn dispatch_actor(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        if argv.is_empty() { return clap_help_for::<ActorArgs>(); }
        let parsed = match super::try_parse_cached::<ActorArgs, _, _>(argv) {
            Ok(parsed) => parsed,
            Err(e) if e.kind() == clap::error::ErrorKind::DisplayHelp => {
                return KjResult::ok_ephemeral(e.to_string(), kaijutsu_types::ContentType::Plain);
            }
            Err(e) => return KjResult::Err(format!("kj actor: {e}")),
        };
        self.actor_command(parsed.command, caller).await.unwrap_or_else(|e| KjResult::Err(format!("kj actor: {e}")))
    }

    /// What `kj actor retire` refuses before it asks to confirm.
    pub(super) fn actor_destroy_refusal(&self, argv: &[String], caller: &KjCaller) -> Option<KjResult> {
        let ActorCommand::Retire { actor } = super::try_parse_cached::<ActorArgs, _, _>(argv).ok()?.command else {
            return None;
        };
        let id = actor_id(&actor).ok()?;
        let db = self.kernel_db().lock();
        let refused = db.actor_checkpoint(id).map_err(db_error)
            .and_then(|checkpoint| self.actor_console(&db, caller, checkpoint.previous));
        refused.err().map(|e| KjResult::Err(format!("kj actor: {e}")))
    }

    // A model's turn, a shell joined to a worker and a lifecycle running on
    // behalf of a person cannot spend the console's authority.
    fn actor_console(&self, db: &KernelDb, caller: &KjCaller, target: ContextId) -> Result<(), String> {
        let inv = &caller.inv;
        let reason = "run this command directly from the owning root console with its user key";
        let here = inv.context_id.ok_or(reason)?;
        if caller.privileged || inv.principal_id != inv.actor_id || inv.turn.is_some() || inv.tool_call.is_some()
            || inv.rc_depth != 0 || inv.shell_origin.is_some() || inv.continuation.is_some()
            || !self.kernel().session_holds_user_key(inv.session_id)
            || db.get_character(inv.actor_id).map_err(db_error)?.is_none_or(|c| !c.is_live_root() || c.root_ctx != Some(here))
            || db.get_context(here).map_err(db_error)?.is_none_or(|r| r.is_archived() || r.performer != Some(inv.actor_id))
            || db.lineage_top(target).map_err(db_error)? != (here, Some(inv.actor_id))
        { return Err(reason.into()); }
        Ok(())
    }

    fn actor_visible(&self, db: &KernelDb, caller: &KjCaller, target: ContextId) -> Result<bool, String> {
        if caller.privileged {
            return Ok(true);
        }
        let Some(here) = caller.inv.context_id else {
            return Ok(true);
        };
        if db.get_character(caller.inv.actor_id).map_err(db_error)?.is_some_and(|c| c.is_live_root() && c.root_ctx == Some(here)) {
            return Ok(db.lineage_top(target).map_err(db_error)? == (here, Some(caller.inv.actor_id)));
        }
        if db.get_context_binding(here).map_err(db_error)?.is_some_and(|b| b.allows(&crate::mcp::Capability::House)) {
            return Ok(true);
        }
        Ok(db.lineage_top(target).map_err(db_error)? == db.lineage_top(here).map_err(db_error)?)
    }

    async fn actor_command(&self, command: ActorCommand, caller: &KjCaller) -> Result<KjResult, String> {
        match command {
            ActorCommand::List => {
                let db = self.kernel_db().lock();
                let mut rows = Vec::new();
                for summary in db.list_actor_instances().map_err(db_error)? {
                    if self.actor_visible(&db, caller, summary.context_id)? {
                        rows.push(summary);
                    }
                }
                let text = if rows.is_empty() {
                    "no managed actors".to_string()
                } else {
                    rows.iter().map(format_summary_line).collect::<Vec<_>>().join("\n")
                };
                let data = serde_json::Value::Array(rows.iter().map(|s| summary_json(s, false)).collect());
                Ok(KjResult::ok_with_data(text, data))
            }
            ActorCommand::Show { actor } => {
                let id = actor_id(&actor)?;
                let db = self.kernel_db().lock();
                let summary = db.actor_summary(id).map_err(db_error)?
                    .ok_or_else(|| format!("no actor '{}'", id.to_hex()))?;
                if !self.actor_visible(&db, caller, summary.context_id)? {
                    return Err(format!("no actor '{}'", id.to_hex()));
                }
                let mut lines = vec![
                    format!("actor_id:   {}", summary.id.to_hex()),
                    format!("state:      {}", summary.state),
                    format!("label:      {}", summary.label.as_deref().unwrap_or("-")),
                    format!(
                        "{}: {}",
                        if summary.state == "live" { "current_context" } else { "previous_context" },
                        summary.context_id.to_hex(),
                    ),
                    format!("generation: {}", summary.generation),
                    format!("inbox:      {}", summary.inbox_count),
                ];
                if let Some(sup) = summary.supervisor {
                    lines.push(format!("supervisor: {}", sup.to_hex()));
                }
                if let Some(sup_actor) = summary.supervisor_actor {
                    lines.push(format!("supervisor_actor: {}", sup_actor.to_hex()));
                }
                if let Some(handoff) = &summary.handoff {
                    lines.push(format!("handoff:    {handoff}"));
                }
                if !summary.open_assignments.is_empty() {
                    let list = summary.open_assignments.iter()
                        .map(|a| format!("{} ({})", a.id.to_hex(), a.state))
                        .collect::<Vec<_>>()
                        .join(", ");
                    lines.push(format!("open_assignments: {list}"));
                }
                Ok(KjResult::ok_with_data(lines.join("\n"), summary_json(&summary, true)))
            }
            ActorCommand::Suspend { context, handoff } => {
                let (target, _fence) = {
                    let db = self.kernel_db().lock();
                    let target = super::refs::resolve_context_arg(Some(&context), caller, &db)?;
                    self.actor_console(&db, caller, target)?;
                    (target, crate::runtime::admission::fence_actor(target)?)
                };
                let turns = self.kernel().turns();
                let _rotation = turns.try_reserve_rotation(target).ok_or("finish the rotation before suspension")?;
                if turns.active_count(target) != 0 { return Err("finish the active turn before suspension".into()); }
                let checks = {
                    let db = self.kernel_db().lock();
                    let actor = db.actor_instance(target).map_err(db_error)?.ok_or("no active actor at this address")?;
                    db.actor_check_index(actor.id).map_err(db_error)?
                };
                self.kernel().shell_operations().require_drained_jobs(target, &checks).await?;
                let address = {
                    let db = self.kernel_db().lock();
                    self.actor_console(&db, caller, target)?;
                    db.suspend_actor(target, handoff.as_deref()).map_err(db_error)?.to_hex()
                };
                self.archived_in_router([target]);
                Ok(KjResult::ok_with_data(
                    format!("actor '{address}' is dormant; wake with `kj actor wake '{address}'`"),
                    serde_json::json!({"actor_id":address, "archived_context":target.to_hex()}),
                ))
            }
            ActorCommand::Wake { actor } => self.wake_actor(actor_id(&actor)?, caller).await,
            ActorCommand::Cancel { assignment } => {
                let id = ActorRequestId::parse(&assignment)?;
                let db = self.kernel_db().lock();
                let target = db.actor_assignment_context(id).map_err(db_error)?;
                self.actor_console(&db, caller, target)?;
                let (worker, previous_state) = db.cancel_actor_assignment(id).map_err(db_error)?;
                let hex = id.to_hex();
                Ok(KjResult::ok_with_data(
                    format!("cancelled assignment '{hex}' (was {previous_state}) for actor '{}'", worker.to_hex()),
                    serde_json::json!({
                        "assignment_id": hex,
                        "actor_id": worker.to_hex(),
                        "previous_state": previous_state,
                        "state": "cancelled",
                    }),
                ))
            }
            ActorCommand::Retire { actor } => {
                let id = actor_id(&actor)?;
                let db = self.kernel_db().lock();
                let checkpoint = db.actor_checkpoint(id).map_err(db_error)?;
                self.actor_console(&db, caller, checkpoint.previous)?;
                if !caller.confirmed {
                    return Ok(KjResult::Latch { command: "actor retire".into(), target: actor,
                        message: "retirement permanently closes this actor's address; add --confirm to proceed".into() });
                }
                db.retire_actor(id).map_err(db_error)?;
                Ok(KjResult::ok_with_data(format!("retired actor '{}'", id.to_hex()),
                    serde_json::json!({"actor_id":id.to_hex(), "state":"retired"})))
            }
        }
    }
}
