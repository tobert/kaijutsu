//! Optional, read-only addressing for ordinary local workers. Only a new seat
//! or a committed rotation can establish membership. No lookup consults a
//! label, a character name, a fork edge, or the context's environment.

use super::*;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS actor_memberships (
    context_id BLOB NOT NULL PRIMARY KEY REFERENCES contexts(context_id),
    instance_id BLOB NOT NULL CHECK (length(instance_id) = 16),
    performer BLOB NOT NULL REFERENCES characters(principal_id),
    generation INTEGER NOT NULL CHECK (generation > 0),
    current INTEGER NOT NULL CHECK (current IN (0, 1)),
    UNIQUE (instance_id, generation)
);
CREATE UNIQUE INDEX IF NOT EXISTS actor_current
    ON actor_memberships(instance_id) WHERE current = 1;
";

/// An address, not a principal. In particular it never replaces `Invocation.actor_id`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct ActorInstanceId(uuid::Uuid);

impl ActorInstanceId {
    pub fn to_hex(self) -> String {
        self.0.simple().to_string()
    }

    pub(crate) fn parse_hex(s: &str) -> Option<Self> {
        if s.len() != 32 { return None; }
        uuid::Uuid::try_parse(s).ok().map(Self)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ActorAssignmentBrief {
    pub id: ActorRequestId,
    pub state: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ActorSummary {
    pub id: ActorInstanceId,
    pub state: &'static str,
    pub label: Option<String>,
    pub context_id: ContextId,
    pub performer: PrincipalId,
    pub generation: i64,
    pub handoff: Option<String>,
    pub supervisor: Option<ContextId>,
    pub supervisor_actor: Option<ActorInstanceId>,
    pub inbox_count: usize,
    pub open_assignments: Vec<ActorAssignmentBrief>,
}

/// One snapshot of an actor. Compare `id` across rotations: both the current
/// context and the generation change when a successor takes over.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ActorInstance {
    pub id: ActorInstanceId,
    pub current_context: ContextId,
    pub generation: i64,
    performer: PrincipalId,
}

// A local worker can acquire a track or lose its character after creation.
// Check both the context and the live sheet at lookup, not just at insertion.
// A staged fork reserves its own identity in the creation transaction, but
// only a live context can expose it. Committing a stage never backfills rows.
fn worker(conn: &Connection, context: ContextId, creating: bool) -> KernelDbResult<Option<PrincipalId>> {
    Ok(conn.query_row(
        "SELECT c.performer FROM contexts c JOIN characters p ON p.principal_id = c.performer
         WHERE c.context_id = ?1 AND c.placement IS NULL AND c.senpai_ctx IS NOT NULL
           AND c.archived_at IS NULL AND c.concluded_at IS NULL
           AND (c.context_state = 'live' OR (?2 AND c.context_state = 'staging'))
           AND p.root = 0 AND p.retired_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM internal_actors WHERE principal_id = c.performer)
           AND NOT EXISTS (SELECT 1 FROM context_execution WHERE context_id = c.context_id)
           AND NOT EXISTS (SELECT 1 FROM context_shadows WHERE context_id = c.context_id)
           AND NOT EXISTS (SELECT 1 FROM attachments WHERE context_id = c.context_id)",
        params![blob_param(context.as_bytes()), creating], |r| read_principal_id(r, 0),
    ).optional()?)
}

impl KernelDb {
    /// Called inside the transaction creating a new local seat, never on open.
    pub(crate) fn start_actor_instance(&self, context: ContextId) -> KernelDbResult<()> {
        Self::start_actor_on(&self.conn, context)
    }

    pub(super) fn start_actor_on(conn: &Connection, context: ContextId) -> KernelDbResult<()> {
        if let Some(performer) = worker(conn, context, true)? {
            let id = ActorInstanceId(uuid::Uuid::now_v7());
            conn.execute(
                "INSERT INTO actor_memberships (context_id, instance_id, performer, generation, current)
                 VALUES (?1, ?2, ?3, 1, 1)",
                params![blob_param(context.as_bytes()), blob_param(id.0.as_bytes()), blob_param(performer.as_bytes())],
            )?;
        }
        Ok(())
    }

    /// An old context is never an alias for its successor. A promoted
    /// predecessor stays historical, even if both are live again.
    pub(crate) fn actor_instance(&self, context: ContextId) -> KernelDbResult<Option<ActorInstance>> {
        let instance = self.conn.query_row(
            "SELECT instance_id, generation, performer FROM actor_memberships WHERE context_id = ?1 AND current = 1",
            [blob_param(context.as_bytes())],
            |r| Ok(ActorInstance {
                id: ActorInstanceId(uuid::Uuid::from_bytes(r.get(0)?)),
                current_context: context,
                generation: r.get(1)?,
                performer: read_principal_id(r, 2)?,
            }),
        ).optional()?;
        let Some(instance) = instance else { return Ok(None) };
        Ok((worker(&self.conn, context, false)? == Some(instance.performer)).then_some(instance))
    }

    pub(super) fn end_actor_membership(&self, context: ContextId) -> KernelDbResult<usize> {
        Ok(self.conn.execute(
            "UPDATE actor_memberships SET current = 0 WHERE context_id = ?1 AND current = 1",
            [blob_param(context.as_bytes())],
        )?)
    }

    /// Inside `commit_rotation`, before the ordinary archive clears membership.
    /// The new context may have been visible for some time. Only the pending
    /// pair can inherit this address, and failure rolls back both changes.
    pub(super) fn rotate_actor_instance(&self, from: ContextId, to: ContextId) -> KernelDbResult<()> {
        let Some(old) = self.actor_instance(from)? else { return Ok(()) };
        if self.pending_rotation_successor(from)? != Some(to)
            || self.get_context(to)?.and_then(|row| row.performer) != Some(old.performer)
        {
            return Err(KernelDbError::Validation("actor rotation requires the pending successor with the same performer".into()));
        }
        // A track can attach while the handover is pending. If either side
        // has left the pilot, allow the normal rotation without an address.
        if worker(&self.conn, to, false)?.is_none() {
            return Ok(());
        }
        let generation = old.generation.checked_add(1)
            .ok_or_else(|| KernelDbError::Validation("actor generation exhausted".into()))?;
        if self.end_actor_membership(from)? != 1 {
            return Err(KernelDbError::Validation("the actor no longer holds the predecessor".into()));
        }
        self.conn.execute(
            "INSERT INTO actor_memberships (context_id, instance_id, performer, generation, current)
             VALUES (?1, ?2, ?3, ?4, 1)",
            params![blob_param(to.as_bytes()), blob_param(old.id.0.as_bytes()), blob_param(old.performer.as_bytes()), generation],
        )?;
        Ok(())
    }

    pub(crate) fn actor_summary(&self, id: ActorInstanceId) -> KernelDbResult<Option<ActorSummary>> {
        let latest: Option<(ContextId, PrincipalId, i64, bool)> = self
            .conn
            .query_row(
                "SELECT context_id, performer, generation, current
                 FROM actor_memberships
                 WHERE instance_id = ?1
                 ORDER BY generation DESC
                 LIMIT 1",
                [blob_param(id.0.as_bytes())],
                |r| Ok((read_context_id(r, 0)?, read_principal_id(r, 1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((latest_ctx, performer, generation, current)) = latest else {
            return Ok(None);
        };
        let parked: Option<(ContextId, String, Option<String>, ContextId, Option<ActorInstanceId>, String)> = self
            .conn
            .query_row(
                "SELECT context_id, label, handoff, supervisor, supervisor_actor, state
                 FROM actor_checkpoints
                 WHERE instance_id = ?1 AND state != 'resumed'
                 LIMIT 1",
                [blob_param(id.0.as_bytes())],
                |r| {
                    Ok((
                        read_context_id(r, 0)?,
                        r.get(1)?,
                        r.get(2)?,
                        read_context_id(r, 3)?,
                        r.get::<_, Option<[u8; 16]>>(4)?.map(|v| ActorInstanceId(uuid::Uuid::from_bytes(v))),
                        r.get(5)?,
                    ))
                },
            )
            .optional()?;
        let (state, context_id, label, handoff, supervisor, supervisor_actor) = match parked {
            Some((cp_ctx, label, handoff, sup, sup_actor, cp_state)) if cp_state == "dormant" => {
                ("dormant", cp_ctx, Some(label), handoff, Some(sup), sup_actor)
            }
            Some((cp_ctx, label, handoff, sup, sup_actor, cp_state)) if cp_state == "retired" => {
                ("retired", cp_ctx, Some(label), handoff, Some(sup), sup_actor)
            }
            _ => {
                let row = self.get_context(latest_ctx)?;
                let state = if current && self.actor_instance(latest_ctx)?.is_some() {
                    "live"
                } else {
                    "archived"
                };
                let label = row.as_ref().and_then(|r| r.label.clone());
                let sup = row.as_ref().and_then(|r| r.supervisor_ctx);
                let sup_actor = match sup {
                    Some(s) => self.actor_instance(s)?.map(|a| a.id),
                    None => None,
                };
                (state, latest_ctx, label, None, sup, sup_actor)
            }
        };
        let inbox_count = self.actor_inbox(id)?.len();
        let mut stmt = self.conn.prepare(
            "SELECT assignment_id, state
             FROM actor_assignments
             WHERE worker = ?1 AND state IN ('queued', 'open', 'replying')
             ORDER BY created_at DESC, assignment_id DESC",
        )?;
        let open_assignments = stmt
            .query_map([blob_param(id.0.as_bytes())], |r| {
                Ok(ActorAssignmentBrief {
                    id: ActorRequestId(uuid::Uuid::from_bytes(r.get(0)?)),
                    state: r.get(1)?,
                })
            })?
            .collect::<SqliteResult<Vec<_>>>()?;
        Ok(Some(ActorSummary {
            id,
            state,
            label,
            context_id,
            performer,
            generation,
            handoff,
            supervisor,
            supervisor_actor,
            inbox_count,
            open_assignments,
        }))
    }

    pub(crate) fn list_actor_instances(&self) -> KernelDbResult<Vec<ActorSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT instance_id FROM actor_memberships ORDER BY instance_id",
        )?;
        let ids = stmt
            .query_map([], |r| Ok(ActorInstanceId(uuid::Uuid::from_bytes(r.get(0)?))))?
            .collect::<SqliteResult<Vec<_>>>()?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(summary) = self.actor_summary(id)? {
                out.push(summary);
            }
        }
        Ok(out)
    }
}

mod request;
pub use request::{ActorRequest, ActorRequestId, ActorRequestRoutes};

mod notebook;
pub(crate) use notebook::NOTEBOOK_SCHEMA;
mod sleep;
pub(super) use sleep::SLEEP_SCHEMA;
mod receipts;
pub(super) use receipts::CHECK_SCHEMA;
mod reminders;
pub(super) use reminders::REMINDER_SCHEMA;
mod assignments;
pub(crate) use assignments::{ActorDelivery, ActorMessageId, DELIVERY_SCHEMA};
pub(crate) use assignments::inbox::{ActorLetter, INBOX_SCHEMA};

#[cfg(test)]
mod tests;
