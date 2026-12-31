//! An archived context is not a wake token. Only a checkpoint made by
//! suspension can transfer an actor's address to a fresh context.

use super::*;

pub(crate) const SLEEP_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS actor_checkpoints (
    context_id BLOB NOT NULL PRIMARY KEY REFERENCES actor_memberships(context_id),
    instance_id BLOB NOT NULL CHECK(length(instance_id) = 16),
    label TEXT NOT NULL,
    supervisor BLOB NOT NULL REFERENCES contexts(context_id),
    supervisor_actor BLOB CHECK(length(supervisor_actor) = 16),
    handoff TEXT,
    state TEXT NOT NULL CHECK(state IN ('dormant', 'resumed', 'retired')),
    successor BLOB UNIQUE REFERENCES contexts(context_id),
    CHECK((state = 'resumed') = (successor IS NOT NULL))
);
CREATE UNIQUE INDEX IF NOT EXISTS actor_parked ON actor_checkpoints(instance_id) WHERE state != 'resumed';
CREATE TRIGGER IF NOT EXISTS actor_checkpoint_fences_history
BEFORE UPDATE OF archived_at ON contexts
WHEN OLD.archived_at IS NOT NULL AND NEW.archived_at IS NULL
 AND EXISTS (SELECT 1 FROM actor_checkpoints WHERE context_id = OLD.context_id)
BEGIN SELECT RAISE(ABORT, 'a suspended actor needs a fresh context; its history stays archived'); END;
";

fn invalid(reason: &str) -> KernelDbError { KernelDbError::Validation(reason.into()) }

pub(crate) struct ActorCheckpoint {
    pub previous: ContextId,
    pub label: String,
    pub handoff: Option<String>,
    pub performer: PrincipalId,
    supervisor: ContextId,
    supervisor_actor: Option<ActorInstanceId>,
    generation: i64,
}

impl KernelDb {
    pub(crate) fn actor_checkpoint(&self, id: ActorInstanceId) -> KernelDbResult<ActorCheckpoint> {
        self.conn.query_row(
            "SELECT c.context_id, c.label, c.handoff, m.performer, c.supervisor, c.supervisor_actor, m.generation
             FROM actor_checkpoints c JOIN actor_memberships m USING (context_id, instance_id)
             WHERE c.instance_id = ?1 AND c.state = 'dormant' AND m.current = 0",
            [blob_param(id.0.as_bytes())], |r| Ok(ActorCheckpoint {
                previous: read_context_id(r, 0)?, label: r.get(1)?, handoff: r.get(2)?, performer: read_principal_id(r, 3)?,
                supervisor: read_context_id(r, 4)?,
                supervisor_actor: r.get::<_, Option<[u8; 16]>>(5)?.map(|v| ActorInstanceId(uuid::Uuid::from_bytes(v))),
                generation: r.get(6)?,
            }),
        ).optional()?.ok_or_else(|| invalid("no dormant actor at this address"))
    }

    // Only this exact archived generation can stand for a dormant supervisor.
    // Ordinary archive and rotation retain their existing historical semantics.
    pub(crate) fn dormant_supervisor(&self, context: ContextId) -> KernelDbResult<Option<ActorInstanceId>> {
        let Some(id) = self.conn.query_row(
            "SELECT instance_id FROM actor_checkpoints WHERE context_id = ?1 AND state = 'dormant'",
            [blob_param(context.as_bytes())], |r| Ok(ActorInstanceId(uuid::Uuid::from_bytes(r.get(0)?))),
        ).optional()? else { return Ok(None) };
        let checkpoint = self.actor_checkpoint(id)?;
        if checkpoint.previous != context || self.get_context(context)?.is_none_or(|row| {
            !row.is_archived() || row.performer != Some(checkpoint.performer)
        }) || self.get_character(checkpoint.performer)?.is_none_or(|p| p.retired_at.is_some()) {
            return Err(invalid("the dormant supervisor or its character is no longer available"));
        }
        Ok(Some(id))
    }

    pub(crate) fn checkpoint_supervisor(&self, checkpoint: &ActorCheckpoint) -> KernelDbResult<ContextId> {
        if let Some(id) = checkpoint.supervisor_actor {
            if let Some(current) = self.actor_by_id(id)? { return Ok(current.current_context); }
            let previous = self.actor_checkpoint(id)?.previous;
            if self.dormant_supervisor(previous)? != Some(id) {
                return Err(invalid("the actor's supervisor has no current context or dormant checkpoint"));
            }
            return Ok(previous);
        }
        // A root console has no model actor address. Follow only that same
        // person's registered console; a label cannot replace it.
        let owner = self.context_holder(checkpoint.supervisor)?.ok_or_else(|| invalid("missing supervisor"))?;
        let console = self.get_character(owner)?.filter(|c| c.is_live_root()).and_then(|c| c.root_ctx)
            .ok_or_else(|| invalid("the supervisor's console is unavailable"))?;
        if !self.is_root_console(console)? || self.get_context(console)?.is_none_or(|row| row.is_archived()) {
            return Err(invalid("the supervisor's console is unavailable"));
        }
        Ok(console)
    }

    pub(crate) fn suspend_actor(&self, context: ContextId, handoff: Option<&str>) -> KernelDbResult<ActorInstanceId> {
        if handoff.is_some_and(|text| text.len() > 4096) { return Err(invalid("keep the handoff within 4096 bytes")); }
        self.in_transaction(|db| {
            let actor = db.actor_instance(context)?.ok_or_else(|| invalid("suspend a live local actor without track attachments"))?;
            let facts = db.context_facts(context)?;
            if facts.is_console || facts.is_root_console || facts.is_mcp_session {
                return Err(invalid("a console or client session cannot suspend as an actor"));
            }
            let row = db.get_context(context)?.ok_or_else(|| invalid("no such context"))?;
            let label = row.label.ok_or_else(|| invalid("name the actor before suspension"))?;
            let parent = row.supervisor_ctx.ok_or_else(|| invalid("missing supervisor"))?;
            let supervisor = match db.actor_instance(parent)? {
                Some(actor) => Some(actor.id),
                None => db.dormant_supervisor(parent)?,
            };
            if supervisor.is_none() && !db.is_root_console(parent)? {
                return Err(invalid("the supervisor must be an active or dormant actor or a root console"));
            }
            let busy: bool = db.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM turns WHERE context_id = ?1 AND ended_at IS NULL)
                 OR EXISTS(SELECT 1 FROM context_rotations WHERE predecessor_id = ?1 OR successor_id = ?1)",
                [blob_param(context.as_bytes())], |r| r.get(0),
            )?;
            if busy { return Err(invalid("finish the active turn or rotation before suspension")); }
            if let Some(ask) = db.list_unresolved_asks()?.iter().find(|a| a.context_id == context.as_bytes().as_slice()) {
                return Err(KernelDbError::Validation(format!("resolve ask '{}' before suspension", ask.request_id)));
            }
            if let Some(answer) = db.undelivered_answers()?.iter().find(|a| a.context_id == context.as_bytes().as_slice()) {
                return Err(KernelDbError::Validation(format!("collect the answer to ask '{}' before suspension", answer.request_id)));
            }
            db.require_tracked_checks(context)?;
            db.conn.execute(
                "INSERT INTO actor_checkpoints(context_id, instance_id, label, supervisor, supervisor_actor, handoff, state)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'dormant')",
                params![blob_param(context.as_bytes()), blob_param(actor.id.0.as_bytes()), label, blob_param(parent.as_bytes()),
                    supervisor.map(|id| id.0.into_bytes()), handoff],
            )?;
            let archived = db.archive_context_writes(context, None)?;
            if !archived.context || archived.swept_asks != 0 || !archived.shadows.is_empty() {
                return Err(invalid("the actor or its dependents still have work to reconcile"));
            }
            db.sign_off_continuation(context, now_millis())?;
            Ok(actor.id)
        })
    }

    #[cfg(test)]
    pub(crate) fn resume_actor(&self, id: ActorInstanceId) -> KernelDbResult<ActorInstance> {
        self.resume_actor_into(id, self.actor_checkpoint(id)?.previous, ContextId::new(), |_| Ok(()))
    }

    /// The dispatcher stages only prompt sections and loaded-tool references.
    /// No invocation, turn, continuation, pending ask or watch changes owners.
    pub(crate) fn resume_actor_into(&self, id: ActorInstanceId, previous: ContextId, next: ContextId,
        reconcile: impl FnOnce(&Self) -> KernelDbResult<()>,
    ) -> KernelDbResult<ActorInstance> {
        use crate::kj::context::{CharacterPlacement, insert_new_context_rows};
        self.settle_authority(self.actor_checkpoint(id)?.performer)?;
        self.in_transaction(|db| {
            let checkpoint = db.actor_checkpoint(id)?;
            if checkpoint.previous != previous || db.actor_by_id(id)?.is_some() {
                return Err(invalid("this execution lease is no longer dormant"));
            }
            let parent = db.checkpoint_supervisor(&checkpoint)?;
            if db.find_context_by_label(&checkpoint.label)?.is_some() {
                return Err(invalid("another context holds the actor's label; reconcile it before waking"));
            }
            let old = db.get_context(previous)?.filter(|c| c.is_archived() && c.performer == Some(checkpoint.performer))
                .ok_or_else(|| invalid("the checkpoint no longer matches the archived context"))?;
            let row = ContextRow {
                context_id: next, label: Some(checkpoint.label), context_state: kaijutsu_types::ContextState::Live,
                created_at: now_millis(), archived_at: None, concluded_at: None, last_activity_at: None,
                promoted_at: None, pinned_slot: None, demoted_at: None, paused_at: None, forked_from: None, fork_kind: None,
                performer: None, supervisor_ctx: None, persona: None, board_id: None, ..old
            };
            // Start selects today's approved character slots and verifies the
            // reviewer. Do not mint a new actor, rerun create or restore grants
            // added to the character while the worker was asleep.
            let mut binding = db.get_context_binding(previous)?.unwrap_or_default();
            insert_new_context_rows(db, &row, CharacterPlacement::Start { performer: checkpoint.performer, supervisor: Some(parent) })?;
            db.restore_sleep_project(previous, next)?;
            db.copy_binding_revocations(previous, next)?;
            db.copy_binding_activations(previous, next)?;
            if let Some(table) = db.placement_authority_for(checkpoint.performer, ContextPlacement::Kernel)? {
                let ceiling = db.context_ceiling(next, &table)?;
                for cap in binding.capabilities() {
                    if !binding.allows(&cap) || !ceiling.ceiling_permits(&cap) { binding.revoke_cap(&cap); }
                }
            }
            let mut binding = db.grants_minus_revocations(next, binding)?;
            let allowed = binding.clone();
            binding.name_map.retain(|_, (instance, tool)| allowed.allows_tool(instance, tool));
            db.write_initial_binding(next, &binding)?;
            db.copy_context_controls(previous, next)?;
            db.copy_context_egress(previous, next)?;
            db.copy_context_env(previous, next)?;
            for key in ["ROTATED_FROM", "ROTATED_HANDOFF", "ROTATED_MIGRATED"] {
                db.delete_context_env(next, key)?;
            }
            db.set_context_guardian(next, db.get_context_guardian(previous)?)?;
            db.copy_context_shell(previous, next)?;
            let generation = checkpoint.generation.checked_add(1).ok_or_else(|| invalid("actor generation exhausted"))?;
            db.conn.execute(
                "INSERT INTO actor_memberships(context_id, instance_id, performer, generation, current) VALUES (?1, ?2, ?3, ?4, 1)",
                params![blob_param(next.as_bytes()), blob_param(id.0.as_bytes()), blob_param(checkpoint.performer.as_bytes()), generation],
            )?;
            if db.conn.execute(
                "UPDATE actor_checkpoints SET state = 'resumed', successor = ?2 WHERE context_id = ?1 AND state = 'dormant'",
                params![blob_param(previous.as_bytes()), blob_param(next.as_bytes())],
            )? != 1 { return Err(invalid("another wake claimed this checkpoint")); }
            db.conn.execute(
                "UPDATE contexts SET senpai_ctx = ?2 WHERE senpai_ctx = ?1 AND archived_at IS NULL AND context_id != ?2",
                params![blob_param(previous.as_bytes()), blob_param(next.as_bytes())],
            )?;
            reconcile(db)?;
            db.actor_instance(next)?.ok_or_else(|| invalid("the successor cannot hold this actor"))
        })
    }

    pub(crate) fn retire_actor(&self, id: ActorInstanceId) -> KernelDbResult<()> {
        self.in_transaction(|db| {
            let checkpoint = db.actor_checkpoint(id)?;
            let busy: bool = db.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM contexts WHERE senpai_ctx = ?2 AND archived_at IS NULL)
                 OR EXISTS(SELECT 1 FROM actor_checkpoints WHERE supervisor_actor = ?1 AND state = 'dormant')
                 OR EXISTS(SELECT 1 FROM actor_assignments WHERE (worker = ?1 OR reply_to = ?1) AND state NOT IN ('complete','cancelled'))",
                params![blob_param(id.0.as_bytes()), blob_param(checkpoint.previous.as_bytes())], |r| r.get(0),
            )?;
            if busy { return Err(invalid("resolve or transfer outstanding assignments and children before retirement")); }
            if Self::has_table(&db.conn, "shell_operations")? && db.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM shell_operations o JOIN actor_memberships m USING (context_id)
                 WHERE m.instance_id = ?1 AND o.completed_at IS NULL)",
                [blob_param(id.0.as_bytes())], |r| r.get::<_, bool>(0),
            )? { return Err(invalid("reconcile pending shell receipts before retirement")); }
            if db.conn.execute(
                "UPDATE actor_checkpoints SET state = 'retired' WHERE context_id = ?1 AND state = 'dormant'",
                [blob_param(checkpoint.previous.as_bytes())],
            )? != 1 { return Err(invalid("the checkpoint is no longer dormant")); }
            Ok(())
        })
    }
}
