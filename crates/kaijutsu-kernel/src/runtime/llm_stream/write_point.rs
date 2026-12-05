//! Where a turn's next block goes: the write point over the block log.

use kaijutsu_types::{ContextId, Status};
use crate::SharedBlockStore;

/// Advance `anchor` over the blocks that follow it, stopping before the first
/// block for which `stops` is true. A stopped-at block, and everything after
/// it, stays after the write point so `live_tail` still delivers it.
pub(super) fn advance_write_point(
    blocks: &[kaijutsu_types::BlockSnapshot],
    anchor: &mut kaijutsu_types::BlockId,
    stops: impl Fn(&kaijutsu_types::BlockSnapshot) -> bool,
) {
    let Some(pos) = blocks.iter().position(|b| b.id == *anchor) else {
        return;
    };
    if let Some(last) = blocks[pos + 1..].iter().take_while(|b| !stops(b)).last() {
        *anchor = last.id;
    }
}

/// Advance `anchor` past any non-history-eligible blocks (such as async RC
/// `Trace` blocks) that landed after it mid-turn, stopping before the first
/// unsent draft, held drift, or history-eligible block (like live user input)
/// so `live_tail` still delivers it.
pub(super) fn advance_past_non_history_blocks(
    documents: &SharedBlockStore,
    context_id: ContextId,
    anchor: &mut kaijutsu_types::BlockId,
) {
    let mut last = None;
    let _ = documents.with_blocks_after(context_id, anchor, |b| {
        if b.status == Status::Draft
            || b.is_held_drift()
            || crate::llm::hydrate::is_history_eligible(b)
        {
            return false;
        }
        last = Some(b.id);
        true
    });
    if let Some(id) = last {
        *anchor = id;
    }
}

#[cfg(test)]
mod tests;
