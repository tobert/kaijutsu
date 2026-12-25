//! Only mail explicitly accepted for a dormant address is eligible for
//! automatic delivery on wake. An interrupted live send needs a sender retry.

use super::*;

pub(crate) const INBOX_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS actor_inbox (
    message_id BLOB NOT NULL PRIMARY KEY REFERENCES actor_messages(message_id),
    statement TEXT NOT NULL
);
";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActorLetter {
    pub id: ActorMessageId,
    pub assignment: ActorRequestId,
    pub source: ContextId,
    pub performer: PrincipalId,
    pub requester: PrincipalId,
    pub content: String,
    pub statement: String,
    pub body: String,
    sender: ActorInstanceId,
}

impl KernelDb {
    pub(crate) fn dormant_mailbox(&self, id: ActorInstanceId) -> KernelDbResult<ContextId> {
        let previous = self.actor_checkpoint(id)?.previous;
        if self.dormant_supervisor(previous)? != Some(id) {
            return Err(invalid("the actor is not dormant"));
        }
        self.require_mailbox(previous)?;
        Ok(previous)
    }

    pub(crate) fn queue_actor_assignment(
        &self,
        inv: &Invocation,
        id: ActorInstanceId,
        previous: ContextId,
        goal: &str,
        statement: &str,
    ) -> KernelDbResult<(ActorRequestId, ActorMessageId)> {
        self.settle_authority(inv.actor_id)?;
        self.in_transaction(|db| {
            let (sender, turn) = db.delivery_actor(inv)?;
            if db.dormant_mailbox(id)? != previous {
                return Err(invalid("the dormant address changed"));
            }
            let assignment = db.new_assignment(inv, sender.id, id)?;
            let message = db.insert_message(inv, turn, assignment, "assignment", goal)?;
            db.conn.execute(
                "INSERT INTO actor_inbox(message_id, statement) VALUES (?1, ?2)",
                params![blob_param(message.0.as_bytes()), statement],
            )?;
            Ok((assignment, message))
        })
    }

    pub(crate) fn actor_inbox(&self, id: ActorInstanceId) -> KernelDbResult<Vec<ActorLetter>> {
        let mut stmt = self.conn.prepare(
            "SELECT i.message_id, m.requester, i.statement
             FROM actor_inbox i
             JOIN actor_messages m USING(message_id)
             JOIN actor_assignments a USING(assignment_id)
             WHERE a.worker = ?1 AND a.state = 'queued' AND m.kind = 'assignment' AND m.delivered_block IS NULL
             ORDER BY m.created_at, i.message_id",
        )?;
        let keys = stmt.query_map([blob_param(id.0.as_bytes())], |r| {
            Ok((
                ActorMessageId(uuid::Uuid::from_bytes(r.get(0)?)),
                read_principal_id(r, 1)?,
                r.get(2)?,
            ))
        })?;
        keys.map(|key| {
            let (message, requester, statement) = key?;
            let m = self.actor_message(message)?;
            Ok(ActorLetter {
                id: message,
                assignment: m.assignment,
                source: m.source_context,
                performer: m.performer,
                requester,
                content: m.content(),
                body: m.body,
                statement,
                sender: m.sender,
            })
        })
        .collect()
    }

    pub(crate) fn check_letter_sender(&self, letter: &ActorLetter) -> KernelDbResult<ContextId> {
        let sender = self
            .actor_by_id(letter.sender)?
            .ok_or_else(|| invalid("the sender has no current actor address"))?;
        self.require_mailbox(sender.current_context)?;
        if sender.performer != letter.performer
            || self.get_character(letter.requester)?.is_none_or(|c| c.retired_at.is_some())
            || !self
                .get_context_binding(sender.current_context)?
                .is_some_and(|b| b.allows(&crate::mcp::Capability::Drift))
        {
            return Err(invalid("the original sender no longer has drift authority"));
        }
        Ok(sender.current_context)
    }

    pub(crate) fn accept_actor_inbox(
        &self,
        id: ActorInstanceId,
        next: ContextId,
        letters: &[ActorLetter],
        receipts: &[(BlockId, u64)],
        authorize: impl Fn(&ActorLetter, ContextId) -> KernelDbResult<()>,
    ) -> KernelDbResult<()> {
        if self.conn.is_autocommit()
            || self.actor_instance(next)?.is_none_or(|a| a.id != id)
            || letters.len() != receipts.len()
            || self.actor_inbox(id)? != letters
        {
            return Err(invalid("mail changed during wake; check this actor and retry"));
        }
        self.require_mailbox(next)?;
        for (letter, &(block, seq)) in letters.iter().zip(receipts) {
            if block.context_id != next || block.principal_id != letter.performer {
                return Err(invalid("wrong mailbox receipt"));
            }
            authorize(letter, self.check_letter_sender(letter)?)?;
            self.finish_actor_delivery(self.actor_message(letter.id)?, block, None)?;
            self.record_drift_delivery(block, seq)?;
        }
        Ok(())
    }
}
