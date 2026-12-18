//! Console assist as a client sees it: the typed values of
//! `consoleAssistStatus|Submit|Decide|Stop` and the decoders for them.
//!
//! The kernel owns every decision here. The client reads state and sends the
//! person's intent; it never derives a proposal's effect or whether a
//! decision is allowed. A kernel that lacks the methods is
//! [`Unavailable::OldKernel`]; a result this client cannot decode (a newer
//! kernel's variant, a malformed value) is [`Unavailable::Unknown`]. Neither
//! is a reason to fall back to another path: the caller reports the assist
//! as unavailable.

use crate::kaijutsu_capnp as wire;
use crate::rpc::RpcError;

/// Why the assist cannot be used on this connection, from the client's side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    /// The kernel answered `Unimplemented`: it predates console assist.
    OldKernel,
    /// The kernel's answer did not decode.
    Unknown,
}

/// A failed assist call: the assist is unavailable, or the transport failed.
#[derive(Debug, thiserror::Error)]
pub enum AssistCallError {
    #[error("console assist is unavailable: {0:?}")]
    Unavailable(Unavailable),
    #[error(transparent)]
    Rpc(RpcError),
}

/// Why the kernel refused a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The connection's key does not have the `user` role.
    NotUserKey,
    NotOwner,
    NotConfigured,
    NoModel,
    /// A turn is running in the assist.
    Busy,
    /// The proposal belongs to an earlier epoch.
    Stale,
    Stopped,
    AlreadyDecided,
    NotAProposal,
    DigestMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposalOp {
    CreateCollaborator { label: String, template: String },
}

/// An undecided proposal. `effect` is the kernel's description of what an
/// allow does, not model text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    pub ask_id: String,
    pub epoch: u64,
    pub op: ProposalOp,
    pub effect: String,
    pub undo_hint: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposalOutcome {
    Done,
    Failed,
    Unknown,
    Denied,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposalResult {
    pub ask_id: String,
    pub outcome: ProposalOutcome,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssistState {
    /// Not usable by this caller, or not set up; the reason says which.
    Unavailable(Refusal),
    Idle { model: String },
    Responding { model: String, epoch: u64 },
    AwaitingDecision(Proposal),
    Result(ProposalResult),
    Stopped { epoch: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submitted {
    pub assist_ctx: kaijutsu_types::ContextId,
    pub epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decided {
    pub ask_id: String,
    pub allowed: bool,
    pub outcome: ProposalOutcome,
    pub detail: String,
    /// The context an allowed collaborator proposal made.
    pub created_ctx: Option<kaijutsu_types::ContextId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stopped {
    pub epoch: u64,
    pub abandoned_ask_ids: Vec<String>,
    pub turn_cancelled: bool,
}

/// The kernel's answer to a submit, decide or stop: it did it, or refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer<T> {
    Done(T),
    Refused(Refusal),
}

/// Map a transport error from `send()`: `Unimplemented` is an old kernel.
pub(crate) fn send_error(error: capnp::Error) -> AssistCallError {
    if error.kind == capnp::ErrorKind::Unimplemented {
        AssistCallError::Unavailable(Unavailable::OldKernel)
    } else {
        AssistCallError::Rpc(error.into())
    }
}

/// Any failure to decode a result is an assist this client cannot trust.
pub(crate) fn decode_error(_error: RpcError) -> AssistCallError {
    AssistCallError::Unavailable(Unavailable::Unknown)
}

fn refusal(wire: wire::ConsoleAssistRefusal) -> Refusal {
    use wire::ConsoleAssistRefusal as W;
    match wire {
        W::NotUserKey => Refusal::NotUserKey,
        W::NotOwner => Refusal::NotOwner,
        W::NotConfigured => Refusal::NotConfigured,
        W::NoModel => Refusal::NoModel,
        W::Busy => Refusal::Busy,
        W::Stale => Refusal::Stale,
        W::Stopped => Refusal::Stopped,
        W::AlreadyDecided => Refusal::AlreadyDecided,
        W::NotAProposal => Refusal::NotAProposal,
        W::DigestMismatch => Refusal::DigestMismatch,
    }
}

fn outcome(wire: wire::ConsoleProposalOutcome) -> ProposalOutcome {
    use wire::ConsoleProposalOutcome as W;
    match wire {
        W::Done => ProposalOutcome::Done,
        W::Failed => ProposalOutcome::Failed,
        W::Unknown => ProposalOutcome::Unknown,
        W::Denied => ProposalOutcome::Denied,
    }
}

fn context_id(bytes: &[u8]) -> Result<kaijutsu_types::ContextId, RpcError> {
    kaijutsu_types::ContextId::try_from_slice(bytes)
        .ok_or_else(|| RpcError::Other("console assist: malformed context id".into()))
}

pub(crate) fn read_state(reader: wire::console_assist_state::Reader<'_>) -> Result<AssistState, RpcError> {
    use wire::console_assist_state::Which;
    Ok(match reader.which()? {
        Which::Unavailable(reason) => AssistState::Unavailable(refusal(reason?)),
        Which::Idle(model) => AssistState::Idle { model: model?.to_string()? },
        Which::Responding(responding) => {
            let responding = responding?;
            AssistState::Responding { model: responding.get_model()?.to_string()?, epoch: responding.get_epoch() }
        }
        Which::AwaitingDecision(proposal) => {
            let proposal = proposal?;
            if !proposal.has_create_collaborator() {
                return Err(RpcError::Other("console assist: a proposal with no operation this client knows".into()));
            }
            let op = proposal.get_create_collaborator()?;
            let op = ProposalOp::CreateCollaborator {
                label: op.get_label()?.to_string()?,
                template: op.get_template()?.to_string()?,
            };
            AssistState::AwaitingDecision(Proposal {
                ask_id: proposal.get_ask_id()?.to_string()?,
                epoch: proposal.get_epoch(),
                op,
                effect: proposal.get_effect()?.to_string()?,
                undo_hint: proposal.get_undo_hint()?.to_string()?,
            })
        }
        Which::Result(result) => {
            let result = result?;
            AssistState::Result(ProposalResult {
                ask_id: result.get_ask_id()?.to_string()?,
                outcome: outcome(result.get_outcome()?),
                detail: result.get_detail()?.to_string()?,
            })
        }
        Which::Stopped(epoch) => AssistState::Stopped { epoch },
    })
}

pub(crate) fn read_submit(reader: wire::console_assist_submit_result::Reader<'_>) -> Result<Answer<Submitted>, RpcError> {
    use wire::console_assist_submit_result::Which;
    Ok(match reader.which()? {
        Which::Ok(ok) => {
            let ok = ok?;
            Answer::Done(Submitted { assist_ctx: context_id(ok.get_assist_ctx()?)?, epoch: ok.get_epoch() })
        }
        Which::Refused(reason) => Answer::Refused(refusal(reason?)),
    })
}

pub(crate) fn read_decide(reader: wire::console_assist_decide_result::Reader<'_>) -> Result<Answer<Decided>, RpcError> {
    use wire::console_assist_decide_result::Which;
    Ok(match reader.which()? {
        Which::Ok(ok) => {
            let ok = ok?;
            let created = ok.get_created_ctx()?;
            Answer::Done(Decided {
                ask_id: ok.get_ask_id()?.to_string()?,
                allowed: ok.get_allowed(),
                outcome: outcome(ok.get_outcome()?),
                detail: ok.get_detail()?.to_string()?,
                created_ctx: if created.is_empty() { None } else { Some(context_id(created)?) },
            })
        }
        Which::Refused(reason) => Answer::Refused(refusal(reason?)),
    })
}

pub(crate) fn read_stop(reader: wire::console_assist_stop_result::Reader<'_>) -> Result<Answer<Stopped>, RpcError> {
    use wire::console_assist_stop_result::Which;
    Ok(match reader.which()? {
        Which::Ok(ok) => {
            let ok = ok?;
            let ids = ok.get_abandoned_ask_ids()?;
            let mut abandoned_ask_ids = Vec::with_capacity(ids.len() as usize);
            for id in ids.iter() {
                abandoned_ask_ids.push(id?.to_string()?);
            }
            Answer::Done(Stopped { epoch: ok.get_epoch(), abandoned_ask_ids, turn_cancelled: ok.get_turn_cancelled() })
        }
        Which::Refused(reason) => Answer::Refused(refusal(reason?)),
    })
}

/// Separate "the assist is unavailable" from a transport fault, so the actor
/// can keep the first as a typed value and classify only the second.
pub(crate) async fn split<T>(
    call: impl std::future::Future<Output = Result<T, AssistCallError>>,
) -> Result<Result<T, Unavailable>, RpcError> {
    match call.await {
        Ok(value) => Ok(Ok(value)),
        Err(AssistCallError::Unavailable(reason)) => Ok(Err(reason)),
        Err(AssistCallError::Rpc(error)) => Err(error),
    }
}
