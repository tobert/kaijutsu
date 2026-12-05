use super::*;
use crate::{DocumentKind, shared_block_store};

/// When the estimated turn size is at/above `CONTEXT_WARNING_THRESHOLD`
/// of a *known* model window, a visible `BlockKind::Trace` block lands in
/// the conversation and the turn is never blocked — `warn_if_near_
/// context_window` returns `()` unconditionally and the already-hydrated
/// `messages` the caller holds are untouched, so the stream proceeds to
/// send them regardless of the warning.
#[test]
fn over_threshold_with_known_window_inserts_trace_and_does_not_block_turn() {
    let documents = shared_block_store(PrincipalId::new());
    let context_id = ContextId::new();
    documents
        .create_document(context_id, DocumentKind::Conversation, None)
        .expect("create document");
    let user_block_id = documents
        .insert_block_as(
            context_id,
            None,
            None,
            Role::User,
            BlockKind::Text,
            "hello",
            Status::Done,
            ContentType::Plain,
            Some(PrincipalId::new()),
        )
        .expect("insert user block");

    // ~400 bytes of content -> ~100 estimated tokens (400/4), comfortably
    // over 90% of a 100-token window.
    let messages = vec![LlmMessage::user("x".repeat(400))];
    let window = Some(100u64);

    // The turn's message list is what actually gets sent; prove the
    // warning path doesn't consume or replace it.
    let messages_len_before = messages.len();

    warn_if_near_context_window(
        &documents,
        context_id,
        &user_block_id,
        &messages,
        "anthropic",
        "claude-opus-4-8",
        window,
    );

    assert_eq!(
        messages.len(),
        messages_len_before,
        "the warning path must never mutate the outgoing message list"
    );

    let blocks = documents
        .block_snapshots(context_id)
        .expect("read blocks after warning check");
    let trace = blocks
        .iter()
        .find(|b| b.kind == BlockKind::Trace)
        .unwrap_or_else(|| {
            panic!(
                "expected a BlockKind::Trace warning block, got kinds: {:?}",
                blocks.iter().map(|b| b.kind).collect::<Vec<_>>()
            )
        });
    assert!(
        trace.content.contains("claude-opus-4-8"),
        "trace content should name the model: {}",
        trace.content
    );
    assert!(
        trace.content.contains("100-token"),
        "trace content should name the window size: {}",
        trace.content
    );
    assert!(
        trace.content.contains("sent anyway"),
        "trace content should say the turn was sent anyway: {}",
        trace.content
    );
}

/// Small conversation, well under the threshold of a known window: no
/// Trace block appears.
#[test]
fn under_threshold_with_known_window_inserts_no_trace() {
    let documents = shared_block_store(PrincipalId::new());
    let context_id = ContextId::new();
    documents
        .create_document(context_id, DocumentKind::Conversation, None)
        .expect("create document");
    let user_block_id = documents
        .insert_block_as(
            context_id,
            None,
            None,
            Role::User,
            BlockKind::Text,
            "hello",
            Status::Done,
            ContentType::Plain,
            Some(PrincipalId::new()),
        )
        .expect("insert user block");

    let messages = vec![LlmMessage::user("hello")];
    let window = Some(100_000u64);

    warn_if_near_context_window(
        &documents,
        context_id,
        &user_block_id,
        &messages,
        "anthropic",
        "claude-opus-4-8",
        window,
    );

    let blocks = documents
        .block_snapshots(context_id)
        .expect("read blocks after warning check");
    assert!(
        !blocks.iter().any(|b| b.kind == BlockKind::Trace),
        "no warning should fire under threshold; got kinds: {:?}",
        blocks.iter().map(|b| b.kind).collect::<Vec<_>>()
    );
}

/// An unknown/unconfigured window (`None`) must never be treated as a
/// fabricated denominator — no check runs at all, even for a huge
/// conversation that would clearly be "close to the edge" under any real
/// window.
#[test]
fn unknown_window_inserts_no_trace_even_for_huge_input() {
    let documents = shared_block_store(PrincipalId::new());
    let context_id = ContextId::new();
    documents
        .create_document(context_id, DocumentKind::Conversation, None)
        .expect("create document");
    let user_block_id = documents
        .insert_block_as(
            context_id,
            None,
            None,
            Role::User,
            BlockKind::Text,
            "hello",
            Status::Done,
            ContentType::Plain,
            Some(PrincipalId::new()),
        )
        .expect("insert user block");

    let messages = vec![LlmMessage::user("x".repeat(1_000_000))];

    warn_if_near_context_window(
        &documents,
        context_id,
        &user_block_id,
        &messages,
        "anthropic",
        "claude-opus-4-8",
        None,
    );

    let blocks = documents
        .block_snapshots(context_id)
        .expect("read blocks after warning check");
    assert!(
        !blocks.iter().any(|b| b.kind == BlockKind::Trace),
        "an unknown window must never fabricate a denominator; got kinds: {:?}",
        blocks.iter().map(|b| b.kind).collect::<Vec<_>>()
    );
}
