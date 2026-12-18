//! Console assist on the wire: the gate every assist call passes and the
//! builders for its typed results.
//!
//! The gate is the only place a [`HumanOrigin`] is minted. It re-reads the
//! calling key's role from `auth.db` on every call and never caches it, so a
//! demotion or a rebind takes effect on a session that is already open. A
//! missing keyring, a connection with no key, a database error and a key
//! whose principal no longer matches the connection all refuse.

use kaijutsu_kernel::Kernel;
use kaijutsu_kernel::kernel_db::{ConsoleRefusal, ProposalRunState};
use kaijutsu_kernel::runtime::console_assist::{
    AssistState, DecideError, DecideReceipt, HumanOrigin, ProposalOp, ResultKind, StopReceipt,
};
use kaijutsu_types::{ContextId, PrincipalId};

use crate::auth_db::KeyRole;
use crate::kaijutsu_capnp::{
    ConsoleAssistRefusal as Refusal, ConsoleProposalOutcome, console_assist_decide_result, console_assist_state,
    console_assist_stop_result, console_assist_submit_result,
};
use crate::rpc::ConnectionState;

/// Why a call is refused before it reaches the kernel.
pub(crate) type Refused = Refusal;

/// The person behind this connection, if its key is a `user` key now.
fn verified_user(conn: &ConnectionState) -> Result<PrincipalId, Refused> {
    let (Some(fingerprint), Some(keyring)) = (conn.key_fingerprint.as_deref(), conn.keyring.as_ref()) else {
        return Err(Refusal::NotUserKey);
    };
    match keyring.lock().role_for(fingerprint) {
        Ok(Some((principal, KeyRole::User))) if principal == conn.principal => Ok(principal),
        Ok(_) => Err(Refusal::NotUserKey),
        Err(error) => {
            log::error!("console assist: could not read the key role, refusing: {error}");
            Err(Refusal::NotUserKey)
        }
    }
}

/// Gate a call about `console`: a `user` key whose principal owns it.
pub(crate) fn gate_console(
    conn: &ConnectionState, kernel: &Kernel, console: ContextId,
) -> Result<(PrincipalId, HumanOrigin), Refused> {
    let principal = verified_user(conn)?;
    match kernel.kernel_db().lock().root_console(principal) {
        Ok(Some(owned)) if owned == console => {}
        Ok(_) => return Err(Refusal::NotOwner),
        Err(error) => {
            log::error!("console assist: could not read the console owner, refusing: {error}");
            return Err(Refusal::NotOwner);
        }
    }
    Ok((principal, HumanOrigin::from_verified_user_key(principal)))
}

/// Gate a decision on `ask_id`: a `user` key whose principal owns the assist
/// the proposal belongs to. An id that names no proposal is `notAProposal`,
/// said only to a caller that passed the role check.
pub(crate) fn gate_proposal(
    conn: &ConnectionState, kernel: &Kernel, ask_id: &str,
) -> Result<HumanOrigin, Refused> {
    let principal = verified_user(conn)?;
    let db = kernel.kernel_db().lock();
    let proposal = db.console_proposal(ask_id).map_err(|error| {
        log::error!("console assist: could not read the proposal, refusing: {error}");
        Refusal::NotAProposal
    })?;
    let Some(proposal) = proposal else { return Err(Refusal::NotAProposal) };
    match db.console_assist_for_context(proposal.assist_ctx) {
        Ok(Some(row)) if row.owner == principal => Ok(HumanOrigin::from_verified_user_key(principal)),
        Ok(_) => Err(Refusal::NotOwner),
        Err(error) => {
            log::error!("console assist: could not read the assist, refusing: {error}");
            Err(Refusal::NotOwner)
        }
    }
}

pub(crate) fn refusal_of(refusal: &ConsoleRefusal) -> Refusal {
    match refusal {
        ConsoleRefusal::NotAProposal => Refusal::NotAProposal,
        ConsoleRefusal::NotOwner => Refusal::NotOwner,
        // A stop or a newer epoch settled these without the owner; the owner's
        // decision is late, not a repeat of one already made.
        ConsoleRefusal::AlreadyDecided(status) if matches!(status.as_str(), "abandoned" | "expired") => Refusal::Stale,
        ConsoleRefusal::AlreadyDecided(_) => Refusal::AlreadyDecided,
        ConsoleRefusal::Stopped => Refusal::Stopped,
        ConsoleRefusal::StaleEpoch { .. } => Refusal::Stale,
        ConsoleRefusal::DigestMismatch => Refusal::DigestMismatch,
    }
}

/// A refusal of a decision: `Ok` to refuse it on the wire, `Err` for a fault.
pub(crate) fn decide_refusal(error: DecideError) -> Result<Refusal, String> {
    match error {
        DecideError::Refused(refusal) => Ok(refusal_of(&refusal)),
        DecideError::TurnRunning => Ok(Refusal::Busy),
        DecideError::Fault(message) => Err(message),
    }
}

fn outcome_of(kind: ResultKind) -> ConsoleProposalOutcome {
    match kind {
        ResultKind::Done => ConsoleProposalOutcome::Done,
        ResultKind::Failed => ConsoleProposalOutcome::Failed,
        ResultKind::Unknown => ConsoleProposalOutcome::Unknown,
        ResultKind::Denied => ConsoleProposalOutcome::Denied,
    }
}

/// Epochs start at 1 and only grow, so a negative one is not a state.
fn epoch(epoch: i64) -> u64 {
    u64::try_from(epoch).unwrap_or(0)
}

pub(crate) fn set_state(mut out: console_assist_state::Builder<'_>, state: &AssistState) {
    match state {
        AssistState::NotConfigured => out.set_unavailable(Refusal::NotConfigured),
        AssistState::NoModel => out.set_unavailable(Refusal::NoModel),
        AssistState::Idle { model } => out.set_idle(model),
        AssistState::Responding { model, epoch: e } => {
            let mut responding = out.init_responding();
            responding.set_model(model);
            responding.set_epoch(epoch(*e));
        }
        AssistState::AwaitingDecision(view) => {
            let mut proposal = out.init_awaiting_decision();
            proposal.set_ask_id(&view.request_id);
            proposal.set_epoch(epoch(view.epoch));
            proposal.set_effect(&view.effect);
            proposal.set_undo_hint(&view.undo_hint);
            match &view.op {
                ProposalOp::CreateCollaborator { label, template } => {
                    let mut op = proposal.init_create_collaborator();
                    op.set_label(label);
                    op.set_template(template);
                }
            }
        }
        AssistState::Result { request_id, outcome, detail } => {
            let mut result = out.init_result();
            result.set_ask_id(request_id);
            result.set_outcome(outcome_of(*outcome));
            result.set_detail(detail);
        }
        AssistState::Stopped { epoch: e } => out.set_stopped(epoch(*e)),
    }
}

/// A status refusal is the `unavailable` variant of the state.
pub(crate) fn set_state_refused(mut out: console_assist_state::Builder<'_>, refusal: Refusal) {
    out.set_unavailable(refusal);
}

pub(crate) fn set_submitted(mut out: console_assist_submit_result::Builder<'_>, assist_ctx: ContextId, e: i64) {
    let mut ok = out.reborrow().init_ok();
    ok.set_assist_ctx(assist_ctx.as_bytes());
    ok.set_epoch(epoch(e));
}

pub(crate) fn set_submit_refused(mut out: console_assist_submit_result::Builder<'_>, refusal: Refusal) {
    out.set_refused(refusal);
}

pub(crate) fn set_decided(mut out: console_assist_decide_result::Builder<'_>, receipt: &DecideReceipt) {
    let mut ok = out.reborrow().init_ok();
    ok.set_ask_id(&receipt.request_id);
    ok.set_allowed(receipt.allowed);
    ok.set_outcome(match (receipt.allowed, receipt.run_state) {
        (false, _) => ConsoleProposalOutcome::Denied,
        (true, ProposalRunState::Done) => ConsoleProposalOutcome::Done,
        (true, ProposalRunState::Failed) => ConsoleProposalOutcome::Failed,
        (true, _) => ConsoleProposalOutcome::Unknown,
    });
    ok.set_detail(&receipt.message);
    if let Some(created) = receipt.created {
        ok.set_created_ctx(created.as_bytes());
    }
}

pub(crate) fn set_decide_refused(mut out: console_assist_decide_result::Builder<'_>, refusal: Refusal) {
    out.set_refused(refusal);
}

pub(crate) fn set_stopped(mut out: console_assist_stop_result::Builder<'_>, receipt: &StopReceipt) {
    let mut ok = out.reborrow().init_ok();
    ok.set_epoch(epoch(receipt.epoch));
    ok.set_turn_cancelled(receipt.turn_cancelled);
    let mut ids = ok.init_abandoned_ask_ids(receipt.abandoned_ask_ids.len() as u32);
    for (i, id) in receipt.abandoned_ask_ids.iter().enumerate() {
        ids.set(i as u32, id);
    }
}

pub(crate) fn set_stop_refused(mut out: console_assist_stop_result::Builder<'_>, refusal: Refusal) {
    out.set_refused(refusal);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth_db::AuthDb;
    use kaijutsu_kernel::runtime::context_engine::session_context_map;
    use russh::keys::ssh_key::HashAlg;
    use std::sync::Arc;

    /// A proposal a stop or a newer epoch settled is stale for the owner; one
    /// the owner decided is already decided.
    #[test]
    fn a_decision_on_a_proposal_settled_without_the_owner_is_stale() {
        for status in ["abandoned", "expired"] {
            assert_eq!(refusal_of(&ConsoleRefusal::AlreadyDecided(status.into())), Refusal::Stale, "{status}");
        }
        for status in ["allowed", "denied"] {
            assert_eq!(refusal_of(&ConsoleRefusal::AlreadyDecided(status.into())), Refusal::AlreadyDecided, "{status}");
        }
    }

    /// The connection a key's holder would have, with `keyring` attached.
    fn connection(
        principal: PrincipalId, fingerprint: Option<String>, keyring: Option<Arc<parking_lot::Mutex<AuthDb>>>,
    ) -> ConnectionState {
        let mut conn = ConnectionState::new(principal, fingerprint, session_context_map());
        conn.keyring = keyring;
        conn
    }

    fn bound(role: KeyRole) -> (PrincipalId, String, Arc<parking_lot::Mutex<AuthDb>>) {
        let db = AuthDb::temporary().unwrap();
        let key = russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519).unwrap();
        let principal = PrincipalId::new();
        let fingerprint = db.add_key(principal, key.public_key(), None).unwrap();
        assert_eq!(fingerprint, key.public_key().fingerprint(HashAlg::Sha256).to_string());
        db.set_key_role(&fingerprint, role).unwrap();
        (principal, fingerprint, Arc::new(parking_lot::Mutex::new(db)))
    }

    #[test]
    fn only_a_user_key_whose_principal_matches_the_connection_passes() {
        let (principal, fingerprint, keyring) = bound(KeyRole::User);
        let conn = connection(principal, Some(fingerprint.clone()), Some(keyring.clone()));
        assert_eq!(verified_user(&conn), Ok(principal));
        // The role is read each time: a demotion shows on the same connection.
        keyring.lock().set_key_role(&fingerprint, KeyRole::SpecializedMcp).unwrap();
        assert_eq!(verified_user(&conn), Err(Refusal::NotUserKey));
        keyring.lock().set_key_role(&fingerprint, KeyRole::User).unwrap();
        assert_eq!(verified_user(&conn), Ok(principal));
        // A connection whose principal is not the key's now (a rebind) fails closed.
        let other = connection(PrincipalId::new(), Some(fingerprint.clone()), Some(keyring.clone()));
        assert_eq!(verified_user(&other), Err(Refusal::NotUserKey));
        // A key the keyring has dropped is refused.
        keyring.lock().remove_key(&fingerprint).unwrap();
        assert_eq!(verified_user(&conn), Err(Refusal::NotUserKey));
    }

    #[test]
    fn no_key_or_no_keyring_fails_closed() {
        let (principal, fingerprint, keyring) = bound(KeyRole::User);
        assert_eq!(verified_user(&connection(principal, None, Some(keyring.clone()))), Err(Refusal::NotUserKey));
        assert_eq!(verified_user(&connection(principal, Some(fingerprint), None)), Err(Refusal::NotUserKey));
    }
}
