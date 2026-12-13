use super::*;
use kaijutsu_types::{BlockKind, ContentType, PrincipalId, Role};
use crate::{DocumentKind, shared_block_store};

/// Traces and other non-history blocks after the anchor are all skipped,
/// up to the first history-eligible block.
#[test]
fn advance_past_non_history_blocks_advances_over_trace_run() {
    let documents = shared_block_store(PrincipalId::new());
    let context_id = ContextId::new();
    documents
        .create_document(context_id, DocumentKind::Conversation, None)
        .expect("create document");
    let p = PrincipalId::new();
    let model_block = documents
        .insert_block_as(context_id, None, None, Role::Model, BlockKind::Text, "hi",
            Status::Done, ContentType::Plain, Some(p))
        .expect("model block");
    let t1 = documents
        .insert_block_as(context_id, None, Some(&model_block), Role::System, BlockKind::Trace, "t1",
            Status::Done, ContentType::Plain, Some(PrincipalId::system()))
        .expect("t1");
    let t2 = documents
        .insert_block_as(context_id, None, Some(&t1), Role::System, BlockKind::Trace, "t2",
            Status::Done, ContentType::Plain, Some(PrincipalId::system()))
        .expect("t2");
    documents
        .insert_block_as(context_id, None, Some(&t2), Role::User, BlockKind::Text, "live",
            Status::Done, ContentType::Plain, Some(p))
        .expect("live input");
    let mut anchor = model_block;
    advance_past_non_history_blocks(&documents, context_id, &mut anchor);
    assert_eq!(anchor, t2);
}

/// Mid-turn RC `Trace` blocks that append after the turn's current block
/// must be skipped past before inserting the next streamed block, without
/// skipping past unseen live user input or anchoring onto an unsent draft.
#[test]
fn advance_past_non_history_blocks_skips_mid_turn_traces_without_skipping_live_input() {
    let documents = shared_block_store(PrincipalId::new());
    let context_id = ContextId::new();
    documents
        .create_document(context_id, DocumentKind::Conversation, None)
        .expect("create document");
    let p = PrincipalId::new();
    let model_block = documents
        .insert_block_as(
            context_id, None, None, Role::Model, BlockKind::Thinking, "hmm",
            Status::Done, ContentType::Plain, Some(p),
        )
        .expect("insert model block");
    let draft = documents
        .insert_block_as(
            context_id, None, Some(&model_block), Role::User, BlockKind::Text, "wip",
            Status::Draft, ContentType::Plain, Some(p),
        )
        .expect("insert draft");

    // Only a draft after anchor -> anchor stays on model_block.
    let mut anchor = model_block;
    advance_past_non_history_blocks(&documents, context_id, &mut anchor);
    assert_eq!(anchor, model_block, "never anchor onto an unsent draft");

    // RC trace appends after the draft, followed by live user input -> the
    // anchor stays before the draft, so the draft is delivered once sent.
    let rc_trace = documents
        .insert_block_as(
            context_id, None, Some(&draft), Role::System, BlockKind::Trace, " * S10 [ ok ]",
            Status::Done, ContentType::Plain, Some(PrincipalId::system()),
        )
        .expect("insert rc trace");
    let _live_input = documents
        .insert_block_as(
            context_id, None, Some(&rc_trace), Role::User, BlockKind::Text, "wait",
            Status::Done, ContentType::Plain, Some(p),
        )
        .expect("insert live input");

    advance_past_non_history_blocks(&documents, context_id, &mut anchor);
    assert_eq!(
        anchor, model_block,
        "a trace after an unsent draft must not carry the anchor past the draft"
    );

    // Without the draft in the way, traces advance and live input stops.
    let mut anchor = rc_trace;
    advance_past_non_history_blocks(&documents, context_id, &mut anchor);
    assert_eq!(anchor, rc_trace, "stop before live user input");
}
