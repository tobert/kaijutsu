//! Assignment addresses are fixed at admission. Contexts are only snapshots
//! for attribution and delivery; the current supervisor comes from the worker.

use super::*;
use crate::invocation::Invocation;

pub(super) mod inbox;

pub(crate) const DELIVERY_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS actor_assignments (
    assignment_id BLOB PRIMARY KEY NOT NULL CHECK(length(assignment_id) = 16),
    requester BLOB NOT NULL REFERENCES characters(principal_id),
    reply_to BLOB NOT NULL CHECK(length(reply_to) = 16),
    worker BLOB NOT NULL CHECK(length(worker) = 16 AND worker != reply_to),
    created_at INTEGER NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('queued', 'open', 'replying', 'complete', 'cancelled')),
    completed_at INTEGER,
    supervisor_context BLOB REFERENCES contexts(context_id)
);
CREATE INDEX IF NOT EXISTS actor_worker_assignments ON actor_assignments(worker, state);
CREATE INDEX IF NOT EXISTS actor_sent_assignments ON actor_assignments(reply_to, state);
CREATE TABLE IF NOT EXISTS actor_messages (
    message_id BLOB NOT NULL PRIMARY KEY CHECK(length(message_id) = 16),
    assignment_id BLOB NOT NULL REFERENCES actor_assignments(assignment_id),
    kind TEXT NOT NULL CHECK(kind IN ('assignment', 'result')),
    source_context BLOB NOT NULL REFERENCES actor_memberships(context_id),
    performer BLOB NOT NULL REFERENCES characters(principal_id),
    requester BLOB NOT NULL REFERENCES characters(principal_id),
    source_turn BLOB NOT NULL REFERENCES turns(turn_id),
    source_call TEXT,
    body TEXT NOT NULL CHECK(length(body) > 0),
    created_at INTEGER NOT NULL,
    delivered_block TEXT UNIQUE,
    delivered_at INTEGER,
    CHECK((delivered_block IS NULL) = (delivered_at IS NULL)),
    UNIQUE(assignment_id, kind)
);
";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(crate) struct ActorMessageId(uuid::Uuid);

fn parse_id(s: &str) -> Result<uuid::Uuid, String> {
    if s.len() == 32 && let Ok(id) = uuid::Uuid::try_parse(s) { return Ok(id); }
    Err("use the full 32-digit hexadecimal ID from `kj drift assignments`".into())
}

impl ActorMessageId {
    pub(crate) fn to_hex(self) -> String { self.0.simple().to_string() }
    pub(crate) fn parse(s: &str) -> Result<Self, String> { parse_id(s).map(Self) }
}

impl ActorRequestId {
    pub(crate) fn parse(s: &str) -> Result<Self, String> { parse_id(s).map(Self) }
}

pub(crate) struct AssignmentSummary {
    pub id: ActorRequestId,
    pub state: String,
    pub worker: ActorInstanceId,
    pub reply_to: ActorInstanceId,
    pub goal_id: ActorMessageId,
    pub result_id: Option<ActorMessageId>,
    pub supervisor: Option<ContextId>,
}

pub(crate) struct DeliveredActorReply {
    pub assignment_id: String,
    pub message_id: String,
    pub source_context: ContextId,
    pub block_id: String,
    pub delivered_at: i64,
    pub position: i64,
}

#[derive(Debug, Clone)]
pub(crate) struct ActorDelivery {
    pub(crate) id: ActorMessageId,
    pub(crate) assignment: ActorRequestId,
    pub(crate) source_context: ContextId,
    pub(crate) target_context: ContextId,
    pub(crate) performer: PrincipalId,
    pub(crate) content: String,
    issuer: Invocation,
}

fn invalid(reason: &str) -> KernelDbError { KernelDbError::Validation(reason.into()) }

struct Message {
    id: ActorMessageId,
    assignment: ActorRequestId,
    result: bool,
    sender: ActorInstanceId,
    recipient: ActorInstanceId,
    source_context: ContextId,
    performer: PrincipalId,
    body: String,
    delivered: Option<BlockId>,
    state: String,
}

impl Message {
    fn content(&self) -> String {
        let kind = if self.result { "result" } else { "assignment" };
        format!("[{kind} {} message {}]\n{}", self.assignment.to_hex(), self.id.to_hex(), self.body)
    }

    fn pending_state(&self) -> &'static str { if self.result { "replying" } else { "queued" } }
}

impl KernelDb {
    fn delivery_actor(&self, inv: &Invocation) -> KernelDbResult<(ActorInstance, TurnId)> {
        let (actor, turn) = self.actor_issuer(inv)?.ok_or_else(|| invalid("send from a current model turn of this actor"))?;
        self.require_mailbox(actor.current_context)?;
        if !self.get_context_binding(actor.current_context)?.is_some_and(|b| b.allows(&crate::mcp::Capability::Drift)) {
            return Err(invalid("this actor lacks drift authority"));
        }
        Ok((actor, turn))
    }

    fn require_mailbox(&self, context: ContextId) -> KernelDbResult<()> {
        let facts = self.context_facts(context)?;
        if facts.is_root_console || facts.is_console || facts.is_mcp_session {
            return Err(invalid("only managed workers accept assignments; use ordinary drift for a console"));
        }
        Ok(())
    }

    fn new_assignment(&self, inv: &Invocation, sender: ActorInstanceId, worker: ActorInstanceId) -> KernelDbResult<ActorRequestId> {
        if sender == worker {
            return Err(invalid("choose a different actor to do the work"));
        }
        let id = ActorRequestId(uuid::Uuid::now_v7());
        self.conn.execute(
            "INSERT INTO actor_assignments (assignment_id, requester, reply_to, worker, created_at, state)
             VALUES (?1, ?2, ?3, ?4, ?5, 'queued')",
            params![blob_param(id.0.as_bytes()), blob_param(inv.principal_id.as_bytes()),
                blob_param(sender.0.as_bytes()), blob_param(worker.0.as_bytes()), now_millis()],
        )?;
        Ok(id)
    }

    pub(crate) fn reserve_actor_assignment(&self, inv: &Invocation, target: ContextId, goal: &str) -> KernelDbResult<ActorDelivery> {
        self.settle_authority(inv.actor_id)?;
        self.in_transaction(|db| {
            let (sender, turn) = db.delivery_actor(inv)?;
            let worker = db.actor_instance(target)?.ok_or_else(|| invalid("the worker has no current actor address"))?;
            db.require_mailbox(target)?;
            let id = db.new_assignment(inv, sender.id, worker.id)?;
            db.reserve_message(inv, turn, id, "assignment", goal)
        })
    }

    fn select_open_assignment(&self, worker: ActorInstanceId, id: Option<ActorRequestId>) -> KernelDbResult<ActorRequestId> {
        let mut stmt = self.conn.prepare(
            "SELECT assignment_id FROM actor_assignments WHERE worker = ?1 AND state = 'open'
             AND (?2 IS NULL OR assignment_id = ?2) LIMIT 2",
        )?;
        let mut rows = stmt.query(params![blob_param(worker.0.as_bytes()), id.map(|id| id.0.into_bytes())])?;
        let row = rows.next()?.ok_or_else(|| invalid("no matching open assignment for this actor"))?;
        let found = ActorRequestId(uuid::Uuid::from_bytes(row.get(0)?));
        if rows.next()?.is_some() {
            return Err(invalid("more than one open assignment; choose one with `--assignment '<id>'`"));
        }
        Ok(found)
    }

    pub(crate) fn actor_reply_address(&self, inv: &Invocation, requested: Option<ActorRequestId>) -> KernelDbResult<(ActorRequestId, ContextId)> {
        let (worker, _) = self.delivery_actor(inv)?;
        self.open_actor_reply_route(worker.current_context, requested)
    }

    // Resolution for the shell gate. The command still has to prove that the
    // worker owns the issuing turn and may spend its current loadout.
    pub(crate) fn open_actor_reply_route(&self, here: ContextId, requested: Option<ActorRequestId>) -> KernelDbResult<(ActorRequestId, ContextId)> {
        let worker = self.actor_instance(here)?.ok_or_else(|| invalid("the worker has no current actor address"))?;
        let id = self.select_open_assignment(worker.id, requested)?;
        let reply = self.conn.query_row(
            "SELECT reply_to FROM actor_assignments WHERE assignment_id = ?1", [blob_param(id.0.as_bytes())],
            |r| Ok(ActorInstanceId(uuid::Uuid::from_bytes(r.get(0)?))),
        )?;
        let target = self.actor_by_id(reply)?.ok_or_else(|| invalid("the reply address is unavailable"))?;
        self.require_mailbox(target.current_context)?;
        Ok((id, target.current_context))
    }

    pub(crate) fn actor_assignments(&self, inv: &Invocation) -> KernelDbResult<Vec<AssignmentSummary>> {
        let (actor, _) = self.actor_issuer(inv)?.ok_or_else(|| invalid("read from a current model turn of this actor"))?;
        let mut stmt = self.conn.prepare(
            "SELECT a.assignment_id, a.state, a.worker, a.reply_to, goal.message_id, result.message_id, a.supervisor_context
             FROM actor_assignments a JOIN actor_messages goal ON goal.assignment_id = a.assignment_id AND goal.kind = 'assignment'
             LEFT JOIN actor_messages result ON result.assignment_id = a.assignment_id AND result.kind = 'result'
             LEFT JOIN actor_memberships parent ON parent.context_id = a.supervisor_context
             WHERE a.reply_to = ?1 OR (a.worker = ?1 AND goal.delivered_block IS NOT NULL) OR parent.instance_id = ?1
             ORDER BY a.created_at DESC, a.assignment_id DESC",
        )?;
        Ok(stmt.query_map([blob_param(actor.id.0.as_bytes())], |r| Ok(AssignmentSummary {
            id: ActorRequestId(uuid::Uuid::from_bytes(r.get(0)?)), state: r.get(1)?,
            worker: ActorInstanceId(uuid::Uuid::from_bytes(r.get(2)?)),
            reply_to: ActorInstanceId(uuid::Uuid::from_bytes(r.get(3)?)),
            goal_id: ActorMessageId(uuid::Uuid::from_bytes(r.get(4)?)),
            result_id: r.get::<_, Option<[u8; 16]>>(5)?.map(|id| ActorMessageId(uuid::Uuid::from_bytes(id))),
            supervisor: read_opt_context_id(r, 6)?,
        }))?.collect::<SqliteResult<_>>()?)
    }

    pub(crate) fn reserve_actor_reply(&self, inv: &Invocation, id: Option<ActorRequestId>, result: &str) -> KernelDbResult<ActorDelivery> {
        self.settle_authority(inv.actor_id)?;
        self.in_transaction(|db| {
            let (sender, turn) = db.delivery_actor(inv)?;
            let id = db.select_open_assignment(sender.id, id)?;
            if db.conn.execute(
                "UPDATE actor_assignments SET state = 'replying' WHERE assignment_id = ?1 AND state = 'open' AND worker = ?2",
                params![blob_param(id.0.as_bytes()), blob_param(sender.id.0.as_bytes())],
            )? != 1 {
                return Err(invalid("this assignment is no longer open"));
            }
            db.reserve_message(inv, turn, id, "result", result)
        })
    }

    fn insert_message(&self, inv: &Invocation, turn: TurnId, assignment: ActorRequestId, kind: &str, body: &str) -> KernelDbResult<ActorMessageId> {
        if body.trim().is_empty() { return Err(invalid("supply a nonempty message")); }
        let source = inv.context_id.ok_or_else(|| invalid("no sending context"))?;
        let id = ActorMessageId(uuid::Uuid::now_v7());
        self.conn.execute(
            "INSERT INTO actor_messages (message_id, assignment_id, kind, source_context, performer, requester,
                source_turn, source_call, body, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![blob_param(id.0.as_bytes()), blob_param(assignment.0.as_bytes()), kind, blob_param(source.as_bytes()),
                blob_param(inv.actor_id.as_bytes()), blob_param(inv.principal_id.as_bytes()), blob_param(turn.as_bytes()),
                inv.request_origin_tool_call().map(|b| b.to_key()), body, now_millis()],
        )?;
        Ok(id)
    }

    fn reserve_message(&self, inv: &Invocation, turn: TurnId, assignment: ActorRequestId, kind: &str, body: &str) -> KernelDbResult<ActorDelivery> {
        let id = self.insert_message(inv, turn, assignment, kind, body)?;
        self.pending_actor_delivery(inv, id)?.ok_or_else(|| invalid("the new message already has a receipt"))
    }

    fn actor_message(&self, id: ActorMessageId) -> KernelDbResult<Message> {
        let (mut message, receipt) = self.conn.query_row(
            "SELECT m.assignment_id, m.kind = 'result', a.reply_to, a.worker, m.source_context, m.performer,
                    m.body, a.state, m.delivered_block
             FROM actor_messages m JOIN actor_assignments a USING (assignment_id) WHERE m.message_id = ?1",
            [blob_param(id.0.as_bytes())], |r| {
                let result: bool = r.get(1)?;
                let reply = ActorInstanceId(uuid::Uuid::from_bytes(r.get(2)?));
                let worker = ActorInstanceId(uuid::Uuid::from_bytes(r.get(3)?));
                Ok((Message {
                    id, assignment: ActorRequestId(uuid::Uuid::from_bytes(r.get(0)?)), result,
                    sender: if result { worker } else { reply }, recipient: if result { reply } else { worker },
                    source_context: read_context_id(r, 4)?, performer: read_principal_id(r, 5)?, body: r.get(6)?,
                    delivered: None, state: r.get(7)?,
                }, r.get::<_, Option<String>>(8)?))
            },
        ).optional()?.ok_or_else(|| invalid("no such actor message"))?;
        if let Some(key) = receipt {
            message.delivered = Some(BlockId::from_key(&key).ok_or_else(|| KernelDbError::Corrupt("invalid actor message receipt".into()))?);
        }
        Ok(message)
    }

    fn delivery_target(&self, inv: &Invocation, message: &Message) -> KernelDbResult<ContextId> {
        let (sender, _) = self.delivery_actor(inv)?;
        if sender.id != message.sender || sender.performer != message.performer {
            return Err(invalid("this message belongs to another actor"));
        }
        if message.state != message.pending_state() { return Err(invalid("this message is no longer pending")); }
        let target = self.actor_by_id(message.recipient)?.ok_or_else(|| invalid("the recipient has no current delivery address"))?;
        self.require_mailbox(target.current_context)?;
        Ok(target.current_context)
    }

    /// Retry only under a fresh invocation of the original actor. Attribute
    /// the block to the context that sent the message, even across rotation.
    pub(crate) fn pending_actor_delivery(&self, inv: &Invocation, id: ActorMessageId) -> KernelDbResult<Option<ActorDelivery>> {
        if self.conn.is_autocommit() {
            self.settle_authority(inv.actor_id)?;
            return self.in_transaction(|db| db.pending_actor_delivery(inv, id));
        }
        let message = self.actor_message(id)?;
        if message.delivered.is_some() {
            if self.delivery_actor(inv)?.0.id != message.sender { return Err(invalid("this message belongs to another actor")); }
            return Ok(None);
        }
        let target_context = self.delivery_target(inv, &message)?;
        Ok(Some(ActorDelivery {
            id, assignment: message.assignment, source_context: message.source_context, target_context,
            performer: message.performer, content: message.content(), issuer: inv.clone(),
        }))
    }

    fn checked_message(&self, delivery: &ActorDelivery) -> KernelDbResult<Message> {
        let message = self.actor_message(delivery.id)?;
        if delivery.assignment != message.assignment || delivery.source_context != message.source_context
            || delivery.performer != message.performer || delivery.content != message.content()
        {
            return Err(invalid("the delivery differs from the recorded message"));
        }
        if let Some(block) = message.delivered {
            if block.context_id != delivery.target_context || block.principal_id != message.performer {
                return Err(invalid("the delivery differs from the recorded receipt"));
            }
        } else if self.delivery_target(&delivery.issuer, &message)? != delivery.target_context {
            return Err(invalid("the delivery address changed; retry by message ID"));
        }
        Ok(message)
    }

    pub(crate) fn check_actor_delivery(&self, delivery: &ActorDelivery) -> KernelDbResult<Option<BlockId>> {
        Ok(self.checked_message(delivery)?.delivered)
    }

    fn finish_actor_delivery(&self, message: Message, block: BlockId, worker: Option<ContextId>) -> KernelDbResult<()> {
        let now = now_millis();
        if message.delivered.is_some() || self.conn.execute(
            "UPDATE actor_messages SET delivered_block = ?2, delivered_at = ?3 WHERE message_id = ?1 AND delivered_block IS NULL",
            params![blob_param(message.id.0.as_bytes()), block.to_key(), now],
        )? != 1 {
            return Err(invalid("the message already has a receipt"));
        }
        // The completion row is the supervisor's lifecycle record. It never
        // carries the result text or creates a second copy of the drift.
        let supervisor = if message.result {
            let worker = worker.ok_or_else(|| invalid("missing worker context"))?;
            Some(self.supervisor_of(worker)?.ok_or_else(|| invalid("missing worker supervisor"))?)
        } else { None };
        if self.conn.execute(
            "UPDATE actor_assignments SET state = ?3, completed_at = ?4, supervisor_context = ?5
             WHERE assignment_id = ?1 AND state = ?2",
            params![blob_param(message.assignment.0.as_bytes()), message.pending_state(),
                if message.result { "complete" } else { "open" }, message.result.then_some(now),
                supervisor.map(|id| id.as_bytes().to_vec())],
        )? != 1 {
            return Err(invalid("the assignment changed during delivery"));
        }
        Ok(())
    }

    /// Called inside the block journal transaction, never after publication.
    pub(crate) fn record_actor_delivery(&self, delivery: &ActorDelivery, block: BlockId) -> KernelDbResult<()> {
        if self.conn.is_autocommit() || block.context_id != delivery.target_context || block.principal_id != delivery.performer {
            return Err(invalid("this receipt does not belong to the delivery transaction"));
        }
        let message = self.checked_message(delivery)?;
        self.finish_actor_delivery(message, block, delivery.issuer.context_id)
    }

    /// A fresh wait starts after the latest delivery in this recipient's context.
    pub(crate) fn tracked_reply_head(&self, context: ContextId) -> KernelDbResult<i64> {
        Ok(self.conn.query_row(
            "SELECT coalesce(max(delivery_seq), 0) FROM drift_deliveries WHERE context_id = ?1",
            [blob_param(context.as_bytes())], |r| r.get(0),
        )?)
    }

    /// Only durable deliveries of tracked results addressed to this actor, not
    /// assignments, completion reports or drifts that happen to contain a result header.
    pub(crate) fn delivered_actor_replies_after(
        &self, recipient: ActorInstance, after: i64,
    ) -> KernelDbResult<Vec<DeliveredActorReply>> {
        // The join uses BlockId::to_key's canonical spelling written by
        // finish_actor_delivery, and delivery_seq (not send or message-ID order).
        let mut stmt = self.conn.prepare_cached(
            "SELECT lower(hex(m.assignment_id)), lower(hex(m.message_id)), m.source_context,
                    m.delivered_block, m.delivered_at, d.delivery_seq
             FROM drift_deliveries d
             JOIN actor_messages m ON m.delivered_block = (?2 || '_' || lower(hex(d.sender)) || '_' || d.block_seq)
             JOIN actor_assignments a USING (assignment_id)
             WHERE d.context_id = ?1 AND d.delivery_seq > ?3 AND m.kind = 'result' AND a.reply_to = ?4
             ORDER BY d.delivery_seq LIMIT 64",
        )?;
        let context = recipient.current_context;
        let rows = stmt.query_map(params![blob_param(context.as_bytes()), context.to_hex(), after,
            blob_param(recipient.id.0.as_bytes())], |r| Ok(DeliveredActorReply {
            assignment_id: r.get(0)?, message_id: r.get(1)?, source_context: read_context_id(r, 2)?,
            block_id: r.get(3)?, delivered_at: r.get(4)?, position: r.get(5)?,
        }))?;
        Ok(rows.collect::<SqliteResult<_>>()?)
    }

    pub(crate) fn actor_assignment_context(&self, id: ActorRequestId) -> KernelDbResult<ContextId> {
        let worker: ActorInstanceId = self
            .conn
            .query_row(
                "SELECT worker FROM actor_assignments WHERE assignment_id = ?1",
                [blob_param(id.0.as_bytes())],
                |r| Ok(ActorInstanceId(uuid::Uuid::from_bytes(r.get(0)?))),
            )
            .optional()?
            .ok_or_else(|| invalid("no such actor assignment"))?;
        if let Some(live) = self.actor_by_id(worker)? {
            return Ok(live.current_context);
        }
        if let Ok(cp) = self.actor_checkpoint(worker) {
            return Ok(cp.previous);
        }
        self.conn
            .query_row(
                "SELECT context_id FROM actor_memberships WHERE instance_id = ?1 ORDER BY generation DESC LIMIT 1",
                [blob_param(worker.0.as_bytes())],
                |r| read_context_id(r, 0),
            )
            .optional()?
            .ok_or_else(|| invalid("the assignment's worker has no context"))
    }

    /// Transition a queued, open, or replying assignment to cancelled and drop
    /// any pending inbox row for it so dormant wake and retire can proceed.
    pub(crate) fn cancel_actor_assignment(&self, id: ActorRequestId) -> KernelDbResult<(ActorInstanceId, String)> {
        self.in_transaction(|db| {
            let (worker, state): (ActorInstanceId, String) = db
                .conn
                .query_row(
                    "SELECT worker, state FROM actor_assignments WHERE assignment_id = ?1",
                    [blob_param(id.0.as_bytes())],
                    |r| Ok((ActorInstanceId(uuid::Uuid::from_bytes(r.get(0)?)), r.get(1)?)),
                )
                .optional()?
                .ok_or_else(|| invalid("no such actor assignment"))?;
            if !matches!(state.as_str(), "queued" | "open" | "replying") {
                return Err(KernelDbError::Validation(format!("assignment '{}' is already {state}", id.to_hex())));
            }
            if db.conn.execute(
                "UPDATE actor_assignments SET state = 'cancelled', completed_at = ?2
                 WHERE assignment_id = ?1 AND state IN ('queued', 'open', 'replying')",
                params![blob_param(id.0.as_bytes()), now_millis()],
            )? != 1
            {
                return Err(invalid("the assignment changed during cancel"));
            }
            db.conn.execute(
                "DELETE FROM actor_inbox WHERE message_id IN (
                     SELECT message_id FROM actor_messages WHERE assignment_id = ?1
                 )",
                [blob_param(id.0.as_bytes())],
            )?;
            Ok((worker, state))
        })
    }
}
