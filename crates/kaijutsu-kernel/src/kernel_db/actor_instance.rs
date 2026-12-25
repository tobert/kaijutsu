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
}

mod request;
pub use request::{ActorRequest, ActorRequestId, ActorRequestRoutes};

#[cfg(feature = "actor-delivery")]
mod notebook;
#[cfg(feature = "actor-delivery")]
pub(crate) use notebook::NOTEBOOK_SCHEMA;
#[cfg(feature = "actor-delivery")]
mod sleep;
#[cfg(feature = "actor-delivery")]
pub(super) use sleep::SLEEP_SCHEMA;
#[cfg(feature = "actor-delivery")]
mod receipts;
#[cfg(feature = "actor-delivery")]
pub(super) use receipts::CHECK_SCHEMA;
#[cfg(feature = "actor-delivery")]
mod reminders;
#[cfg(feature = "actor-delivery")]
pub(super) use reminders::REMINDER_SCHEMA;
#[cfg(feature = "actor-delivery")]
mod assignments;
#[cfg(feature = "actor-delivery")]
pub(crate) use assignments::{ActorDelivery, ActorMessageId, DELIVERY_SCHEMA};
#[cfg(feature = "actor-delivery")]
pub(crate) use assignments::inbox::{ActorLetter, INBOX_SCHEMA};

#[cfg(test)]
mod tests;
