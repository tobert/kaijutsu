//! How a turn ends: the turn record, refusal, end notice, and deferred rotation.

use std::sync::Arc;

use kaijutsu_types::{BlockKind, ContentType, ContextId, PrincipalId, Role, Status};
use crate::flows::{TurnFlow, TurnStopReason};
use crate::kernel_db::KernelDb;
use crate::{Kernel, SharedBlockStore};

/// Settle the rotation this turn deferred to its end: run the predecessor's
/// `archive` lifecycle, then commit — archive it and hand its label, ring
/// seat, and handoff pointer to the successor.
///
/// The turn's outcome is already published, so there is no caller left to
/// return to: the dispatcher writes the outcome as a kernel notice in the
/// predecessor's log (which archive keeps), and a failure leaves the
/// predecessor live with the successor unlabeled for inspection, as a
/// rotation that stops before its commit does. The turn still holds the
/// context's conversation lock, so no new turn starts on the predecessor
/// while this runs. It runs after `fire_done`, which admits the `done` verb
/// while the predecessor is still live.
pub(super) async fn settle_rotation(kernel: &Arc<Kernel>, rotation: crate::runtime::turn_state::PendingRotation) {
    let (predecessor, successor) = (rotation.predecessor, rotation.successor);
    let Some(dispatcher) = kernel.broker().kj_dispatcher().await else {
        tracing::error!(
            %predecessor, %successor,
            "no kj dispatcher is wired; the deferred rotation cannot settle, so the predecessor stays live and the successor is unlabeled"
        );
        return;
    };
    match dispatcher.settle_rotation(rotation).await {
        Ok(message) => tracing::info!(%predecessor, %successor, "the deferred rotation settled: {message}"),
        Err(error) => tracing::error!(
            %predecessor, %successor,
            "the deferred rotation did not settle: {error}"
        ),
    }
}

/// Close the turn's `turns` row with how `event` ended it. Returns the
/// message of a failed write, for the caller to turn into the turn's failure.
pub(super) fn finish_turn_record(kernel_db: &parking_lot::Mutex<KernelDb>, event: &TurnFlow, refused: bool) -> Option<String> {
    let (turn_id, stop_reason) = match event {
        TurnFlow::Completed { turn_id, reason, .. } => (*turn_id, reason.as_str()),
        TurnFlow::Failed { turn_id, .. } if refused => (*turn_id, "refused"),
        TurnFlow::Failed { turn_id, .. } => (*turn_id, "failed"),
        _ => unreachable!("only terminal events close a turn"),
    };
    kernel_db.lock()
        .finish_turn(turn_id, kaijutsu_types::now_millis() as i64, stop_reason)
        .err()
        .map(|error| format!("Could not write the turn record: {error}"))
}

/// A refusal repeats for the same request, so the turn that met one stops.
/// Its error block stays in the log for people and leaves the model's
/// history, and the context's continuation closes to automatic resume. A
/// drive or wake is held separately, by [`Kernel::refusal_hold`], which reads
/// the turn's `refused` stop reason until a person's prompt starts a newer
/// turn. A write fault is logged; the turn already ended.
pub(super) fn settle_refusal(
    documents: &SharedBlockStore,
    kernel_db: &parking_lot::Mutex<KernelDb>,
    context_id: ContextId,
    error_block: &kaijutsu_types::BlockId,
) {
    if let Err(error) = documents.set_ephemeral(context_id, error_block, true) {
        tracing::error!(%context_id, %error, "could not keep the refusal's error block out of the model's history");
    }
    if let Err(error) = kernel_db.lock().record_continuation_interrupt(
        context_id, PrincipalId::system(), kaijutsu_types::now_millis() as i64)
    {
        tracing::error!(%context_id, %error, "could not close the continuation after a refusal");
    }
}

/// The notice a turn that ended without a complete reply leaves for the
/// next one, or `None` for a turn that finished. It is short, says no reply
/// was given, and asks the model not to pick the turn up unprompted. After a
/// refusal ([`settle_refusal`]) it says only that the provider declined the
/// request and that the next message carries on from the last result.
pub(super) fn turn_end_notice(event: &TurnFlow, refused: bool) -> Option<String> {
    const TAIL: &str = "It gave no complete reply; do not resume it unless asked.";
    if refused && matches!(event, TurnFlow::Failed { .. }) {
        return Some("[The previous request got no reply because the provider declined it. Continue from the last result.]".into());
    }
    match event {
        TurnFlow::Completed { reason: TurnStopReason::Cancelled { .. }, .. } =>
            Some(format!("[The previous turn was interrupted before it finished. {TAIL}]")),
        TurnFlow::Failed { error, .. } => {
            let line = error.lines().next().unwrap_or_default().trim().trim_end_matches('.');
            let reason: String = line.chars().take(200).collect();
            let cut = if reason.len() < line.len() { "..." } else { "" };
            Some(format!("[The previous turn failed before it finished: {reason}{cut}. {TAIL}]"))
        }
        _ => None,
    }
}

/// Record, as a kernel instruction, that the turn ended without a complete
/// reply. It lands after the turn's own blocks and before the first user
/// block after `start` that the model never read, so the next turn reads the
/// prompt, any partial reply, this notice, then the new input. A write fault
/// is logged: the turn already ended, and its error block still says why.
pub(super) fn record_turn_end(
    documents: &SharedBlockStore,
    context_id: ContextId,
    start: &kaijutsu_types::BlockId,
    mailbox: &crate::llm::ConversationMailbox,
    event: &TurnFlow,
    refused: bool,
) {
    let Some(notice) = turn_end_notice(event, refused) else { return };
    let anchor = documents.block_snapshots(context_id).map(|blocks| {
        let from = blocks.iter().position(|b| b.id == *start).map_or(0, |i| i + 1);
        let cut = blocks[from..].iter().position(|b| b.role == Role::User && !mailbox.has_seen(&b.id))
            .map_or(blocks.len(), |i| from + i);
        blocks[..cut].last().map(|b| b.id)
    });
    let written = match anchor {
        Ok(after) => documents.insert_block_as(context_id, None, after.as_ref(), Role::System,
            BlockKind::Notification, &notice, Status::Done, ContentType::Plain, Some(PrincipalId::system())),
        Err(error) => Err(error),
    };
    if let Err(error) = written {
        tracing::error!(%context_id, %error, "could not record that the turn ended without a reply");
    }
}
