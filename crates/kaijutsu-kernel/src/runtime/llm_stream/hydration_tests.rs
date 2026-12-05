use super::*;
use crate::{BlockStoreError, DocumentKind, shared_block_store};

/// When the block-log read fails during mailbox catch-up, the turn must
/// fail loudly: a `BlockKind::Error` block lands in the conversation and the
/// caller gets `Err(())` (so it returns early and never sends the LLM an
/// empty/partial session). Regression for the silent-fallback that pushed
/// `LlmMessage::user(content)` onto an empty mailbox snapshot.
#[test]
fn hydration_read_failure_surfaces_error_block_and_no_messages() {
    let documents = shared_block_store(PrincipalId::new());
    let context_id = ContextId::new();
    documents
        .create_document(context_id, DocumentKind::Conversation, None)
        .expect("create document");

    // Anchor block: the user's just-inserted prompt.
    let mut user_block_id = documents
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

    let mut mailbox = crate::ConversationMailbox::new();

    // Inject a failing read (the real failure mode: DocumentNotFound).
    let read = Err(BlockStoreError::DocumentNotFound(context_id));
    let result = handle_hydration_outcome(
        &documents,
        context_id,
        &mut user_block_id,
        read,
        &mut mailbox,
        None,
    );

    // (b) No messages produced — the caller returns early, so the LLM is
    // never called with an empty message list.
    assert!(
        result.is_err(),
        "hydration failure must fail the turn, not yield a (possibly empty) message list"
    );

    // (a) A visible Error block lands in the conversation.
    let blocks = documents
        .block_snapshots(context_id)
        .expect("read blocks after error insert");
    assert!(
        blocks.iter().any(|b| b.kind == BlockKind::Error),
        "expected a BlockKind::Error block to surface the hydration failure, got: {:?}",
        blocks.iter().map(|b| b.kind).collect::<Vec<_>>()
    );
    // And no model/assistant text block was fabricated.
    assert!(
        !blocks
            .iter()
            .any(|b| b.role == Role::Model && b.kind == BlockKind::Text),
        "no model turn should have been produced on a failed hydration"
    );
}

/// A successful read hydrates the mailbox and returns the wire snapshot —
/// the happy path still works after the refactor.
#[test]
fn hydration_read_success_returns_snapshot() {
    let documents = shared_block_store(PrincipalId::new());
    let context_id = ContextId::new();
    documents
        .create_document(context_id, DocumentKind::Conversation, None)
        .expect("create document");
    let mut user_block_id = documents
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

    let mut mailbox = crate::ConversationMailbox::new();
    let result =
        hydrate_messages(&documents, context_id, &mut user_block_id, &mut mailbox, None);
    let messages = result.expect("successful hydration");
    assert!(
        !messages.is_empty(),
        "a conversation with a user block must hydrate at least one message"
    );
}

/// With a hydration policy `Some((marker, window))`, the turn hydrates only
/// `[0, marker] ∪ last-window` — the archived middle never reaches the wire.
/// Pins the windowed branch of the hydrate path end to end (read → window →
/// snapshot), where a mis-wire (e.g. always passing None) would hide.
#[test]
fn windowed_policy_hydrates_prefix_and_tail_skips_middle() {
    let documents = shared_block_store(PrincipalId::new());
    let context_id = ContextId::new();
    documents
        .create_document(context_id, DocumentKind::Conversation, None)
        .expect("create document");
    let p = PrincipalId::new();
    let insert = |role, content: &str| {
        documents
            .insert_block_as(
                context_id,
                None,
                None,
                role,
                BlockKind::Text,
                content,
                Status::Done,
                ContentType::Plain,
                Some(p),
            )
            .expect("insert")
    };
    insert(Role::User, "q0");
    let marker = insert(Role::Model, "a0"); // prefix end = [q0, a0]
    insert(Role::User, "q1-ARCHIVED");
    insert(Role::Model, "a1-ARCHIVED");
    insert(Role::User, "q2");
    let mut last = insert(Role::Model, "a2"); // tail (window 2) = [q2, a2]

    let mut mailbox = crate::ConversationMailbox::new();
    let messages =
        hydrate_messages(&documents, context_id, &mut last, &mut mailbox, Some((marker, 2)))
            .expect("windowed hydration");
    let wire: String = messages
        .iter()
        .filter_map(|m| m.as_text().map(str::to_string))
        .collect::<Vec<_>>()
        .join("\n");
    for kept in ["q0", "a0", "q2", "a2"] {
        assert!(wire.contains(kept), "windowed wire must keep {kept}; got: {wire}");
    }
    assert!(
        !wire.contains("ARCHIVED"),
        "the archived middle must not reach the wire; got: {wire}"
    );
}

/// RC scripts append `BlockKind::Trace` blocks at the tail of the document.
/// Hydration must advance `after_block_id` past those trace blocks so the
/// model's streamed reply lands below them rather than pinning RC messages
/// at the bottom of the transcript, while still stopping before an unsent
/// `Status::Draft`.
#[test]
fn hydration_advances_after_block_id_past_rc_trace_blocks_but_not_drafts() {
    let documents = shared_block_store(PrincipalId::new());
    let context_id = ContextId::new();
    documents
        .create_document(context_id, DocumentKind::Conversation, None)
        .expect("create document");
    let p = PrincipalId::new();
    let user_block = documents
        .insert_block_as(
            context_id,
            None,
            None,
            Role::User,
            BlockKind::Text,
            "hello",
            Status::Done,
            ContentType::Plain,
            Some(p),
        )
        .expect("insert user block");
    let rc_trace = documents
        .insert_block_as(
            context_id,
            None,
            Some(&user_block),
            Role::System,
            BlockKind::Trace,
            " * S10 coder/prompt/S10-env.kai  [ ok ]",
            Status::Done,
            ContentType::Plain,
            Some(PrincipalId::system()),
        )
        .expect("insert rc trace block");
    let _draft = documents
        .insert_block_as(
            context_id,
            None,
            Some(&rc_trace),
            Role::User,
            BlockKind::Text,
            "typing next...",
            Status::Draft,
            ContentType::Plain,
            Some(p),
        )
        .expect("insert draft block");

    let mut anchor = user_block;
    let mut mailbox = crate::ConversationMailbox::new();
    let _ = hydrate_messages(&documents, context_id, &mut anchor, &mut mailbox, None)
        .expect("hydration succeeds");
    assert_eq!(
        anchor, rc_trace,
        "write anchor must advance past RC Trace blocks and stop before Status::Draft"
    );
}

/// `[after, Draft, Trace]`: the write point stays before the draft, so a
/// reply lands before it and the sent draft is delivered by `live_tail`.
#[test]
fn hydration_keeps_write_point_before_a_draft_followed_by_a_trace() {
    let documents = shared_block_store(PrincipalId::new());
    let context_id = ContextId::new();
    documents
        .create_document(context_id, DocumentKind::Conversation, None)
        .expect("create document");
    let p = PrincipalId::new();
    let user_block = documents
        .insert_block_as(
            context_id, None, None, Role::User, BlockKind::Text, "hello",
            Status::Done, ContentType::Plain, Some(p),
        )
        .expect("insert user block");
    let draft = documents
        .insert_block_as(
            context_id, None, Some(&user_block), Role::User, BlockKind::Text, "typing",
            Status::Draft, ContentType::Plain, Some(p),
        )
        .expect("insert draft");
    let _trace = documents
        .insert_block_as(
            context_id, None, Some(&draft), Role::System, BlockKind::Trace, " * S10 [ ok ]",
            Status::Done, ContentType::Plain, Some(PrincipalId::system()),
        )
        .expect("insert trace");

    let mut anchor = user_block;
    let mut mailbox = crate::ConversationMailbox::new();
    let _ = hydrate_messages(&documents, context_id, &mut anchor, &mut mailbox, None)
        .expect("hydration succeeds");
    assert_eq!(anchor, user_block, "a trace after an unsent draft must not move the write point past it");

    // The draft is sent in place; the live tail now delivers it.
    documents
        .set_status(context_id, &draft, Status::Done)
        .expect("send draft");
    let blocks = documents.block_snapshots(context_id).expect("snapshots");
    let tail = mailbox.live_tail(&blocks, &anchor).expect("live tail");
    assert!(
        tail.delivered.contains(&draft),
        "sent draft must reach live_tail; delivered: {:?}",
        tail.delivered
    );
}
