//! Interactive prompt admission, durable input and kernel-owned preparation.

use std::sync::Arc;
use kaijutsu_types::{BlockId, BlockKind, ContentType, ContextId, InputEdge, PrincipalId, Role, SessionId, Status};
use crate::{Kernel, KjCaller};
use super::admission::ContextAdmission;
use super::turn_request::{StartupRequest, TurnRequest, queue_startup, report_failure, watch_startup};

pub enum PromptSource {
    Text { content: String },
    TextWithSource { content: String, input_source: Option<String> },
    Draft { edge: Option<InputEdge> },
}

/// Why a submit did not commit. Either way nothing landed and a draft stays
/// as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitError {
    /// The context's performer and reviewer assignment allows no model
    /// turn here. A verdict about the caller's standing, carried as a
    /// result (`docs/shell-envelope.md`).
    Refused(kaijutsu_types::Refusal),
    /// Anything else: no runtime slot, an archived context, an empty
    /// draft, a storage error.
    Failed(String),
}

impl std::fmt::Display for SubmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SubmitError::Refused(refusal) => write!(f, "{refusal}"),
            SubmitError::Failed(message) => f.write_str(message),
        }
    }
}

impl From<String> for SubmitError {
    fn from(message: String) -> Self { SubmitError::Failed(message) }
}

impl From<super::turn_identity::IdentityError> for SubmitError {
    fn from(error: super::turn_identity::IdentityError) -> Self {
        match error {
            super::turn_identity::IdentityError::Refused(reason) => SubmitError::Refused(kaijutsu_types::Refusal {
                kind: kaijutsu_types::RefusalKind::Denied, reason,
                subject: String::new(), ask: None, remedy: None,
            }),
            super::turn_identity::IdentityError::Failed(message) => SubmitError::Failed(message),
        }
    }
}

/// Persist input before preparation. Accepted work owns its turn before the
/// first await and survives caller disconnect. An error means the input did
/// not commit: a context whose assignment allows no model turn is refused
/// first, with [`SubmitError::Refused`].
/// Once the input commits the reply is its block, sent without waiting for
/// turn startup or the submit lifecycle; a turn that then fails to start is
/// reported in the transcript and on `TurnFlow::Failed`.
///
/// Reserves a worker-pool slot before minting the `ContextAdmission`, before
/// the user block is inserted, and before a draft is consumed
/// (`docs/time.md`, rule 1) — a refused prompt or draft
/// submission leaves no block and no consumed draft.
pub async fn submit(
    kernel: &Arc<Kernel>, context: ContextId, principal: PrincipalId,
    session: SessionId, source: PromptSource,
) -> Result<BlockId, SubmitError> {
    let slot = kernel.reserve_runtime_slot()?;
    let (admission, lease, turn_live) = {
        let db = kernel.kernel_db().lock();
        let admission = ContextAdmission::acquire(&db, context)?;
        let turn_live = kernel.turn_in_flight(context);
        (admission, kernel.turns().begin(context), turn_live)
    };
    // A turn with no performer or reviewer cannot start, nor one in a
    // client-driven context, so the input is refused before it commits.
    // Startup checks again for the race.
    kernel.client_placement_hold(context)?;
    super::turn_identity::resolve_for_context(kernel, context, None).await?;
    let documents = kernel.blocks();
    let (after_block_id, tool_ctx, submit) = match source {
        PromptSource::Text { content } => {
            let tool_ctx = match super::shell_state::context_cwd(kernel, context)? {
                Some(cwd) => crate::mcp::CallContext::new(principal, context, session, kernel.id()).with_cwd(cwd),
                None => crate::mcp::CallContext::new(principal, context, session, kernel.id()),
            };
            if !documents.ensure_loaded(context).unwrap_or(false) {
                return Err(format!("context {context} not found — call join_context first").into());
            }
            deliver_watches(kernel, context)?;
            let block = documents.insert_block_as(context, None, documents.last_block_id(context).as_ref(),
                Role::User, BlockKind::Text, &content, Status::Done, ContentType::Plain, Some(principal))
                .map_err(|error| format!("failed to insert user block: {error}"))?;
            (block, Some(tool_ctx), None)
        }
        PromptSource::TextWithSource { content, input_source } => {
            let tool_ctx = match super::shell_state::context_cwd(kernel, context)? {
                Some(cwd) => crate::mcp::CallContext::new(principal, context, session, kernel.id()).with_cwd(cwd),
                None => crate::mcp::CallContext::new(principal, context, session, kernel.id()),
            };
            if !documents.ensure_loaded(context).unwrap_or(false) {
                return Err(format!("context {context} not found — call join_context first").into());
            }
            deliver_watches(kernel, context)?;
            let mark = input_source
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| crate::blocks::InsertMark { input_source: Some(s.to_string()), ..Default::default() });
            let block = documents
                .insert_block_marked(
                    context,
                    None,
                    documents.last_block_id(context).as_ref(),
                    Role::User,
                    BlockKind::Text,
                    &content,
                    Status::Done,
                    ContentType::Plain,
                    Some(principal),
                    mark,
                )
                .map_err(|error| format!("failed to insert user block: {error}"))?;
            (block, Some(tool_ctx), None)
        }
        PromptSource::Draft { edge } => {
            // A refused edge leaves no watch notice behind.
            crate::block_store::BlockStore::check_input_edge(edge).map_err(|error| format!("submit: {error}"))?;
            // The draft moves after blocks inserted while it was typed, so the
            // notice lands before it.
            deliver_watches(kernel, context)?;
            let (block, _) = documents.submit_draft(context, principal, edge)
                .map_err(|error| format!("submit: {error}"))?;
            let info = crate::rc::SubmitInfo {
                input_block: block, edge_block: edge.map(|edge| edge.block),
                edge_shown: edge.and_then(|edge| edge.shown),
                log_tail: documents.log_tail(context, &block), turn_live,
            };
            let caller = KjCaller {
                cancel: lease.interrupt().cancel.child_token(),
                ..KjCaller::new(crate::invocation::Invocation::new(principal, Some(context), session))
            };
            (block, None, Some((info, caller)))
        }
    };
    // The input has committed, so the submit has happened and the reply is
    // its block. Startup runs on without the reply: a turn that fails to
    // start says so in the transcript and on `TurnFlow::Failed`.
    let turn_id = lease.id();
    let origin = crate::flows::TurnOrigin::Interactive;
    let request = TurnRequest {
        context_id: context, after_block_id, content: String::new(),
        principal_id: principal, continuation_epoch: None, score: None,
    };
    match queue_startup(kernel, StartupRequest {
        admission, lease, request: request.clone(), origin, tool_ctx, session, submit,
        joins_live_turn: true, human: None,
    }, None, slot) {
        Ok(startup) => watch_startup(kernel, turn_id, request, origin, startup),
        Err(error) => {
            tracing::error!(context.id = %context, block.id = %after_block_id, %error,
                "input committed; its turn could not be queued");
            report_failure(kernel, turn_id, &request, origin, error);
        }
    }
    Ok(after_block_id)
}

/// Put the context's waiting watch changes in one notice at the end of the
/// log, so the prompt that follows carries them (`crates/kaijutsu-kernel/src/path_watch.rs`).
pub(crate) fn deliver_watches(kernel: &Kernel, context: ContextId) -> Result<Option<BlockId>, String> {
    let documents = kernel.blocks();
    documents.insert_watch_notice(context, documents.last_block_id(context).as_ref())
        .map_err(|error| format!("failed to deliver watch changes: {error}"))
}

/// Start the turn for a submit a running turn accepted but never delivered.
/// The input and its submit lifecycle are already durable.
pub(crate) fn follow_up(
    kernel: &Arc<Kernel>, context: ContextId, block: BlockId, principal: PrincipalId, session: SessionId,
) -> Result<(), String> {
    let slot = kernel.reserve_runtime_slot()?;
    let (admission, lease) = {
        let db = kernel.kernel_db().lock();
        (ContextAdmission::acquire(&db, context)?, kernel.turns().begin(context))
    };
    let turn_id = lease.id();
    let origin = crate::flows::TurnOrigin::Interactive;
    let request = TurnRequest {
        context_id: context, after_block_id: block, content: String::new(),
        principal_id: principal, continuation_epoch: None, score: None,
    };
    let startup = queue_startup(kernel, StartupRequest {
        admission, lease, request: request.clone(), origin, tool_ctx: None, session,
        submit: None, joins_live_turn: false, human: None,
    }, None, slot)?;
    watch_startup(kernel, turn_id, request, origin, startup);
    Ok(())
}
