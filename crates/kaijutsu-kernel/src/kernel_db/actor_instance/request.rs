//! In-memory previews only. Neither a request nor its current destinations
//! authorize delivery, start a turn, or record an assignment.

use super::*;
use crate::invocation::Invocation;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct ActorRequestId(pub(super) uuid::Uuid);

impl ActorRequestId {
    pub fn to_hex(self) -> String {
        self.0.simple().to_string()
    }
}

/// Immutable facts captured while the initiating model turn is running.
#[derive(Debug)]
pub struct ActorRequest {
    id: ActorRequestId,
    requester: PrincipalId,
    turn: TurnId,
    sender: ActorInstance,
    worker: ActorInstance,
}

/// A missing actor has no projected destination. The other route can still
/// resolve. The requester's principal is attribution, not a reply address.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ActorRequestRoutes {
    pub id: ActorRequestId,
    pub requester: PrincipalId,
    pub turn: TurnId,
    pub reply_to: Option<ActorInstance>,
    pub worker: Option<ActorInstance>,
    pub supervisor: Option<ActorInstance>,
}

impl KernelDb {
    /// Preview a request from the performing actor to an exact worker context.
    /// A joined shell cannot stand in for the model running there. Only live
    /// character requesters participate. This kernel read checks provenance,
    /// not the caller's right to inspect the target or send it anything.
    pub fn preview_actor_request(&self, inv: &Invocation, target: ContextId) -> KernelDbResult<Option<ActorRequest>> {
        if self.conn.is_autocommit() {
            return self.in_transaction(|db| db.preview_actor_request(inv, target));
        }
        let Some((sender, turn)) = self.actor_issuer(inv)? else { return Ok(None) };
        let Some(worker) = self.actor_instance(target)? else { return Ok(None) };
        Ok(Some(ActorRequest {
            id: ActorRequestId(uuid::Uuid::now_v7()), requester: inv.principal_id, turn, sender, worker,
        }))
    }

    pub(super) fn actor_issuer(&self, inv: &Invocation) -> KernelDbResult<Option<(ActorInstance, TurnId)>> {
        let Some((context, turn, epoch)) = inv.request_origin() else { return Ok(None) };
        let Some(sender) = self.actor_instance(context)? else { return Ok(None) };
        if sender.performer != inv.actor_id || inv.principal_id == PrincipalId::system()
            || self.get_character(inv.principal_id)?.is_none_or(|p| p.retired_at.is_some())
            || self.continuation_epoch(context)? != Some(epoch) || self.continuation_interrupt(context)?.is_some()
        {
            return Ok(None);
        }
        // A yielded turn and its automatic successor can share an epoch.
        // A copy of the earlier invocation must not start a new preview.
        let Some(record) = self.get_turn(turn)? else { return Ok(None) };
        if record.ended_at.is_some() || record.start.context_id != context
            || record.start.performer != sender.performer || record.start.role != crate::model_resolution::MODEL
        {
            return Ok(None);
        }
        Ok(Some((sender, turn)))
    }

    pub(crate) fn actor_by_id(&self, id: ActorInstanceId) -> KernelDbResult<Option<ActorInstance>> {
        let context = self.conn.query_row(
            "SELECT context_id FROM actor_memberships WHERE instance_id = ?1 AND current = 1",
            [blob_param(id.0.as_bytes())], |r| read_context_id(r, 0),
        ).optional()?;
        let Some(context) = context else { return Ok(None) };
        Ok(self.actor_instance(context)?.filter(|now| now.id == id))
    }

    fn current_actor(&self, original: ActorInstance) -> KernelDbResult<Option<ActorInstance>> {
        Ok(self.actor_by_id(original.id)?.filter(|now| {
            now.performer == original.performer && now.generation >= original.generation
        }))
    }

    /// Read both destinations in one snapshot. Supervision follows the
    /// worker's direct supervisor edge, not the walk to an eligible reviewer.
    /// A parent outside this projection has no actor address.
    pub fn actor_request_routes(&self, request: &ActorRequest) -> KernelDbResult<ActorRequestRoutes> {
        if self.conn.is_autocommit() {
            return self.in_transaction(|db| db.actor_request_routes(request));
        }
        let reply_to = self.current_actor(request.sender)?;
        let worker = self.current_actor(request.worker)?;
        let supervisor = if let Some(worker) = worker
            && let Some(parent) = self.supervisor_of(worker.current_context)?
        {
            self.actor_instance(parent)?
        } else { None };
        Ok(ActorRequestRoutes {
            id: request.id, requester: request.requester, turn: request.turn, reply_to, worker, supervisor,
        })
    }
}
