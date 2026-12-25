//! Managed actors use one current context or one dormant checkpoint. Waking
//! prepares a fresh context; driving a turn is a separate operation.

use clap::{Parser, Subcommand};
use super::effect::{Classify, Effect};
use super::{KjCaller, KjDispatcher, KjResult, clap_help_for};
use crate::kernel_db::{KernelDb, KernelDbError, actor_instance::{ActorInstance, ActorInstanceId}};
use kaijutsu_types::ContextId;

mod wake;
#[cfg(test)]
mod tests;

fn db_error(e: KernelDbError) -> String { e.to_string() }

fn actor_id(s: &str) -> Result<ActorInstanceId, String> {
    ActorInstanceId::parse_hex(s).ok_or_else(|| "give the full 32-digit actor ID, not a context or label".into())
}

#[derive(Parser, Debug)]
#[command(name = "actor", about = "Suspend, wake, and retire managed workers", no_binary_name = true, disable_help_subcommand = true)]
pub(crate) struct ActorArgs {
    #[command(subcommand)]
    command: ActorCommand,
}

#[derive(Subcommand, Debug)]
enum ActorCommand {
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
    /// Close a dormant address after its work and children are settled. Requires --confirm.
    Retire {
        /// Full 32-digit actor ID. History, boards and workspace files remain available.
        actor: String,
    },
}

impl Classify for ActorArgs {
    fn effect(&self) -> Effect {
        match self.command {
            ActorCommand::Suspend { .. } | ActorCommand::Wake { .. } => Effect::Write,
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

    async fn actor_command(&self, command: ActorCommand, caller: &KjCaller) -> Result<KjResult, String> {
        match command {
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
