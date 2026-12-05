//! Kernel instructions a turn records and delivers mid-stream.

use std::sync::Arc;

use kaijutsu_types::{BlockKind, ContentType, ContextId, PrincipalId, Role, Status};
use crate::kernel_db::KernelDb;
use crate::{Kernel, LlmMessage, SharedBlockStore};
use super::{Delivery, StreamFailure, deliver_live_input};

/// Record a kernel instruction and deliver it with any input pending after
/// the turn's write point. The block follows that input in the log, so
/// hydration renders them together, in the context's form, as this turn
/// sends them.
#[allow(clippy::too_many_arguments)]
pub(super) async fn instruct(
    kernel: &Kernel,
    documents: &SharedBlockStore,
    kernel_db: &Arc<parking_lot::Mutex<KernelDb>>,
    media_slots: &crate::model_resolution::TurnMediaSlots,
    context_id: ContextId,
    turn_id: kaijutsu_types::TurnId,
    mailbox: &crate::ConversationMailbox,
    media_cache: &crate::llm::media_cache::MediaBase64Cache,
    messages: &mut Vec<LlmMessage>,
    write_point: &mut kaijutsu_types::BlockId,
    carried: &mut Vec<kaijutsu_types::BlockId>,
    text: &str,
) -> Result<(), StreamFailure> {
    let blocks = documents.block_snapshots(context_id)
        .map_err(|error| StreamFailure::LiveInput(error.to_string()))?;
    let pending = mailbox.live_tail(&blocks, write_point).map_err(StreamFailure::LiveInput)?;
    let after = pending.delivered.last().copied().unwrap_or(*write_point);
    documents.insert_block_as(context_id, None, Some(&after), Role::System, BlockKind::Notification, text,
        Status::Done, ContentType::Plain, Some(PrincipalId::system()))?;
    deliver_live_input(kernel, documents, kernel_db, media_slots, context_id, turn_id, mailbox, media_cache, messages, write_point,
        carried, Delivery::Instruction).await?;
    Ok(())
}

/// What the rotation signoff call tells the model: this turn's last inference,
/// and what it may do in it.
pub(super) fn rotation_signoff_notice(successor: Option<ContextId>, offers_done: bool) -> String {
    let successor = successor
        .map(|successor| format!("`{}`", successor.to_hex()))
        .unwrap_or_else(|| "its successor".to_string());
    let offer = if offers_done {
        "The only tool is `done`: call it with your signoff, or reply in words."
    } else {
        "No tool is offered: reply in words."
    };
    format!(
        "`kj context rotate` is under way here: {successor} takes over when this turn ends, and this \
         context is then archived with its archive lifecycle. This is your last call. {offer} The \
         turn ends after it either way."
    )
}
