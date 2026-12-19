//! Verifies provider-output vs kernel-output block authorship.
use super::*;
use crate::block_store::DocumentKind;
use crate::llm::{MockClient, Provider};
use kaijutsu_types::SessionId;

use crate::runtime::interrupt::ContextInterruptState;
use crate::runtime::turn_state::ConversationCache;

/// Drive one turn against a scripted Mock provider that emits a Thinking
/// block, a Text block, and a tool call against a tool that doesn't
/// exist — the dispatch failure still produces a durable ToolResult plus
/// a structured Error child, the same shape `usage_tests` relies on —
/// then a second iteration's final text closes the turn. Returns the
/// documents store so the caller can inspect every block's author.
async fn drive_turn_with_tool_call(kernel: Arc<Kernel>) -> (SharedBlockStore, ContextId, PrincipalId, PrincipalId) {
    let documents = kernel.blocks().clone();
    let ctx = ContextId::new();
    documents
        .create_document(ctx, DocumentKind::Conversation, None)
        .unwrap();

    let player = PrincipalId::new();
    let actor = PrincipalId::new();
    let after = documents
        .insert_block_as(
            ctx,
            None,
            None,
            Role::User,
            BlockKind::Text,
            "write a phrase",
            Status::Done,
            ContentType::Plain,
            Some(player),
        )
        .unwrap();

    let provider = Arc::new(Provider::Mock(MockClient::new("unused").with_scripted_stream(
        vec![
            vec![
                StreamEvent::ThinkingStart,
                StreamEvent::ThinkingDelta("reasoning about it".into()),
                StreamEvent::ThinkingEnd { signature: None },
                StreamEvent::TextStart,
                StreamEvent::TextDelta("checking a tool".into()),
                StreamEvent::TextEnd,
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
            vec![
                StreamEvent::TextStart,
                StreamEvent::TextDelta("done".into()),
                StreamEvent::TextEnd,
                StreamEvent::Done {
                    stop_reason: Some("end_turn".into()),
                    input_tokens: Some(20),
                    output_tokens: Some(8),
                    extra: None,
                },
            ],
        ],
    )));

    let kernel_db = kernel.kernel_db().clone();
    let conversation_cache = Arc::new(ConversationCache::new(8));
    let interrupt = ContextInterruptState::new();
    let tool_ctx = crate::mcp::CallContext::new(
        player,
        ctx,
        SessionId::new(),
        kernel.id(),
    )
    .with_cwd(std::path::PathBuf::from("/"))
    .with_actor(actor, Some(player));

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

    (documents, ctx, actor, player)
}

/// Provider output belongs to the performer; the prompt belongs to its requester.
#[tokio::test]
async fn provider_output_blocks_carry_the_performer_and_prompt_keeps_requester() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("authorship-provider").await);
            let (documents, ctx, actor, player) = drive_turn_with_tool_call(kernel).await;
            let blocks = documents.block_snapshots(ctx).unwrap();

            let thinking = blocks
                .iter()
                .find(|b| b.kind == BlockKind::Thinking)
                .expect("thinking block inserted");
            assert_eq!(thinking.id.principal_id, actor);

            let text_blocks: Vec<_> = blocks
                .iter()
                .filter(|b| b.kind == BlockKind::Text && b.role == Role::Model)
                .collect();
            assert!(!text_blocks.is_empty(), "at least one model text block");
            for t in &text_blocks {
                assert_eq!(t.id.principal_id, actor);
            }

            let tool_call = blocks
                .iter()
                .find(|b| b.kind == BlockKind::ToolCall)
                .expect("tool call block inserted");
            assert_eq!(tool_call.id.principal_id, actor);
            let prompt = blocks.iter().find(|b| b.role == Role::User).unwrap();
            assert_eq!(prompt.id.principal_id, player);
            assert_ne!(actor, player);
        })
        .await;
}

/// KERNEL-OUTPUT blocks (ToolResult, the structured tool Error) carry the
/// system principal too — stamped directly at each site, never through
/// `actor_principal`.
#[tokio::test]
async fn kernel_output_blocks_carry_the_system_principal() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("authorship-kernel").await);
            let (documents, ctx, _actor, _player) = drive_turn_with_tool_call(kernel).await;
            let blocks = documents.block_snapshots(ctx).unwrap();

            let tool_result = blocks
                .iter()
                .find(|b| b.kind == BlockKind::ToolResult)
                .expect("tool result block inserted");
            assert_eq!(tool_result.id.principal_id, PrincipalId::system());

            let error_block = blocks
                .iter()
                .find(|b| b.kind == BlockKind::Error)
                .expect("the nonexistent-tool dispatch produces a structured error block");
            assert_eq!(error_block.id.principal_id, PrincipalId::system());
        })
        .await;
}


