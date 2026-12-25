//! A check keeps its command, output, and original context. The actor can
//! follow the receipt across leases, but cannot start the command again.

use super::*;
use crate::invocation::Invocation;

pub(crate) const CHECK_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS actor_checks (
    operation_id TEXT PRIMARY KEY NOT NULL,
    context_id BLOB NOT NULL REFERENCES actor_memberships(context_id),
    source_turn BLOB NOT NULL REFERENCES turns(turn_id)
);
CREATE INDEX IF NOT EXISTS actor_context_checks ON actor_checks(context_id);
";

impl KernelDb {
    // Only the original model invocation, while still admitted, may pin a
    // passive check. Ordinary interactive jobs and approval replays stay local.
    pub(crate) fn track_actor_check(&self, inv: &Invocation, operation: &str) -> KernelDbResult<()> {
        self.in_transaction(|db| {
            let (owner, turn) = db.actor_issuer(inv)?.ok_or_else(|| KernelDbError::Validation("no issuing actor turn".into()))?;
            if db.conn.execute(
                "INSERT INTO actor_checks(operation_id, context_id, source_turn)
                 SELECT operation_id, context_id, ?3 FROM shell_operations
                 WHERE operation_id = ?1 AND context_id = ?2 AND principal_id = ?4 AND actor_id = ?5
                   AND continuation_epoch = ?6 AND ask_id IS NULL AND completed_at IS NULL",
                params![operation, blob_param(owner.current_context.as_bytes()), blob_param(turn.as_bytes()),
                    blob_param(inv.principal_id.as_bytes()), blob_param(owner.performer.as_bytes()), inv.issuing_epoch()],
            )? != 1 {
                return Err(KernelDbError::Validation("the operation does not belong to this actor turn".into()));
            }
            Ok(())
        })
    }

    pub(crate) fn actor_check_home(&self, inv: &Invocation, operation: &str) -> KernelDbResult<Option<ContextId>> {
        let owner = self.conn.query_row(
            "SELECT c.context_id, m.instance_id, m.performer FROM actor_checks c JOIN actor_memberships m USING(context_id)
             WHERE c.operation_id = ?1", [operation], |r| Ok((read_context_id(r, 0)?,
                ActorInstanceId(uuid::Uuid::from_bytes(r.get(1)?)), read_principal_id(r, 2)?)),
        ).optional()?;
        let Some((home, id, performer)) = owner else { return Ok(None) };
        if !self.actor_issuer(inv)?.is_some_and(|(actor, _)| actor.id == id && actor.performer == performer) {
            return Err(KernelDbError::Validation("read this receipt from the issuing actor's current turn".into()));
        }
        Ok(Some(home))
    }

    pub(crate) fn actor_check_index(&self, id: ActorInstanceId) -> KernelDbResult<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT c.operation_id FROM actor_checks c JOIN actor_memberships m USING(context_id)
             WHERE m.instance_id = ?1 ORDER BY c.operation_id",
        )?;
        Ok(stmt.query_map([blob_param(id.0.as_bytes())], |r| r.get(0))?.collect::<SqliteResult<_>>()?)
    }

    // A row without a job ID is still between admission and registration.
    // Do not lose it by treating an empty in-memory job list as settlement.
    pub(super) fn require_tracked_checks(&self, context: ContextId) -> KernelDbResult<()> {
        if !Self::has_table(&self.conn, "shell_operations")? { return Ok(()); }
        let local: Option<String> = self.conn.query_row(
            "SELECT o.operation_id FROM shell_operations o
             LEFT JOIN actor_checks c USING(operation_id, context_id)
             WHERE o.context_id = ?1 AND o.completed_at IS NULL
               AND (c.operation_id IS NULL OR o.job_id IS NULL OR o.ask_id IS NOT NULL) LIMIT 1",
            [blob_param(context.as_bytes())], |r| r.get(0),
        ).optional()?;
        if let Some(id) = local {
            return Err(KernelDbError::Validation(format!("reconcile operation '{id}' before suspension")));
        }
        Ok(())
    }
}
