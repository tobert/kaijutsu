//! Verifies document ordering when a failed tool call inserts an error child block.
use super::*;
use crate::block_store::DocumentKind;
use crate::llm::{MockClient, Provider};
use kaijutsu_types::SessionId;

use crate::runtime::interrupt::ContextInterruptState;
use crate::runtime::turn_state::ConversationCache;

/// Drive one `process_llm_stream` turn against a scripted Mock provider,
/// same shape as `publish_tests::drive_turn_with` and
/// `usage_tests::drive_turn_with`.
async fn drive_turn_with(provider: Provider, kernel: Arc<Kernel>) -> (SharedBlockStore, ContextId) {
    let documents = kernel.blocks().clone();
    let ctx = ContextId::new();
    documents
        .create_document(ctx, DocumentKind::Conversation, None)
        .unwrap();

    let player = PrincipalId::new();
    let after = documents
        .insert_block_as(
            ctx,
            None,
            None,
            Role::User,
            BlockKind::Text,
            "run the tool",
            Status::Done,
            ContentType::Plain,
            Some(player),
        )
        .unwrap();

    let provider = Arc::new(provider);
    let kernel_db = kernel.kernel_db().clone();
    let conversation_cache = Arc::new(ConversationCache::new(8));
    let interrupt = ContextInterruptState::new();
    let tool_ctx = crate::mcp::CallContext::new(
        player,
        ctx,
        SessionId::new(),
        kernel.id(),
    )
    .with_cwd(std::path::PathBuf::from("/"));

    let turn_lease = kernel.clone().turns().begin_with_interrupt(ctx, interrupt.clone());
    process_llm_stream(
        provider,
        documents.clone(),
        ctx,
        "mock-model".to_string(),
        kernel.clone(),
        kernel_db,
        vec![],
        after,
        "system".to_string(),
        Some(1024),
        None,
        StreamTimeouts::from_policy(kernel.timeouts()),
        SlotTunables::default(),
        conversation_cache,
        player,
        None,
        tool_ctx,
        interrupt,
        turn_lease,
        TurnOrigin::Autonomous,
        None,
        false,
    )
    .await;

    (documents, ctx)
}

/// A failed tool call (`nonexistent_tool` against an unbound context,
/// same fixture `usage_tests::multi_iteration_turn_keeps_only_final_call_usage`
/// uses) authors an Error child off its `ToolResult`. The second
/// iteration's own text block must land AFTER that child, in document
/// order: call, result, error child, text.
///
/// Falsified by anchoring Step 6b's return at the result block instead
/// of the error child it inserts.
#[tokio::test]
async fn a_failed_tool_calls_error_child_precedes_the_next_iterations_text() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("error-child-anchor").await);
            let provider = Provider::Mock(MockClient::new("unused").with_scripted_stream(vec![
                // Iteration 1: a tool call that fails (unknown tool name),
                // forcing a second round-trip.
                vec![
                    StreamEvent::ToolUse {
                        id: "call_1".into(),
                        name: "nonexistent_tool".into(),
                        input: serde_json::json!({}),
                        signature: None,
                    },
                    StreamEvent::Done {
                        stop_reason: Some("tool_use".into()),
                        input_tokens: Some(10),
                        output_tokens: Some(5),
                        extra: None,
                    },
                ],
                // Iteration 2: final text, no more tool calls.
                vec![
                    StreamEvent::TextStart,
                    StreamEvent::TextDelta("done".into()),
                    StreamEvent::TextEnd,
                    StreamEvent::Done {
                        stop_reason: Some("end_turn".into()),
                        input_tokens: Some(20),
                        output_tokens: Some(3),
                        extra: None,
                    },
                ],
            ]));

            let (documents, ctx) = drive_turn_with(provider, kernel.clone()).await;

            let blocks = documents.block_snapshots(ctx).expect("read blocks");
            let call = blocks
                .iter()
                .find(|b| b.kind == BlockKind::ToolCall)
                .expect("tool call block must exist")
                .id;
            let result = blocks
                .iter()
                .find(|b| b.kind == BlockKind::ToolResult)
                .expect("tool result block must exist")
                .id;
            let error_child = blocks
                .iter()
                .find(|b| b.kind == BlockKind::Error)
                .expect("the failed call must author an error child")
                .id;
            let next_text = blocks
                .iter()
                .find(|b| b.kind == BlockKind::Text && b.content == "done")
                .expect("iteration 2's text block must exist")
                .id;

            let ordered: Vec<_> = blocks.iter().map(|b| b.id).collect();
            let pos = |id: &kaijutsu_types::BlockId| ordered.iter().position(|x| x == id).unwrap();
            assert!(
                pos(&call) < pos(&result)
                    && pos(&result) < pos(&error_child)
                    && pos(&error_child) < pos(&next_text),
                "expected document order call, result, error child, text; \
                 got positions {:?}",
                [pos(&call), pos(&result), pos(&error_child), pos(&next_text)]
            );
        })
        .await;
}
