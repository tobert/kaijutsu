use super::*;
use crate::{DocumentKind, shared_block_store};
use crate::llm::prefix::Divergence;

fn conversation() -> (SharedBlockStore, ContextId, kaijutsu_types::BlockId) {
    let documents = shared_block_store(PrincipalId::new());
    let context_id = ContextId::new();
    documents.create_document(context_id, DocumentKind::Conversation, None).expect("create document");
    let input = documents
        .insert_block_as(context_id, None, None, Role::User, BlockKind::Text, "hello", Status::Done,
            ContentType::Plain, Some(PrincipalId::new()))
        .expect("insert user block");
    (documents, context_id, input)
}

/// A request that does not extend the previous one leaves a Trace that
/// names where it differs, the tokens re-sent, and the thinking dropped.
#[test]
fn a_divergence_leaves_a_trace_with_its_cost() {
    let (documents, context_id, input) = conversation();
    let divergence = Divergence { at: Some(11), messages: 40, tokens_after: 8400, thinking_after: 3 };
    report_divergence(&documents, context_id, &input, &divergence, false);
    let blocks = documents.block_snapshots(context_id).unwrap();
    let trace = blocks.iter().find(|b| b.kind == BlockKind::Trace).expect("a Trace block");
    for part in ["message 12 of 40", "8400 tokens", "3 thinking block"] {
        assert!(trace.content.contains(part), "{part}: {}", trace.content);
    }

    let head = Divergence { at: None, messages: 40, tokens_after: 9000, thinking_after: 4 };
    report_divergence(&documents, context_id, &input, &head, false);
    let blocks = documents.block_snapshots(context_id).unwrap();
    assert!(blocks.iter().any(|b| b.kind == BlockKind::Trace && b.content.contains("system prompt or tools")));
}

/// A windowed context diverges every turn by design; its cost goes to
/// the log, not the conversation.
#[test]
fn a_windowed_divergence_writes_no_block() {
    let (documents, context_id, input) = conversation();
    let divergence = Divergence { at: Some(3), messages: 20, tokens_after: 900, thinking_after: 0 };
    report_divergence(&documents, context_id, &input, &divergence, true);
    let blocks = documents.block_snapshots(context_id).unwrap();
    assert!(!blocks.iter().any(|b| b.kind == BlockKind::Trace));
}
