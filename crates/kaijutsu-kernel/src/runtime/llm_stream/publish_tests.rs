//! End-to-end tests of `process_llm_stream` terminal `TurnFlow` publication.
use super::*;
use crate::block_store::{BlockStore, DocumentKind};
use crate::flows::{FlowBus, SharedBlockFlowBus};
use crate::kernel_db::KernelDb;
use crate::llm::{MockClient, Provider};


/// Build the args and run one `process_llm_stream` against a Mock provider.
/// Returns the documents store and the principal so the caller can inspect
/// the inserted blocks.
async fn drive_one_turn(
    origin: TurnOrigin,
    kernel: Arc<Kernel>,
) -> (SharedBlockStore, ContextId, PrincipalId) {
    drive_turn_with(
        origin,
        kernel,
        Provider::Mock(MockClient::new("X:1\nK:C\nCDEF|\n")),
        |_| {},
    )
    .await
}

/// Upper bound on the `process_llm_stream` future, checked on every driven
/// turn. The measured size is about 3 KB with `run_llm_stream` boxed and
/// 21 KB without.
const TURN_FUTURE_MAX_BYTES: usize = 8 * 1024;

/// The general form: pick the provider, and get a chance to arm the
/// interrupt state *before* the stream starts (how the cancel paths are
/// driven — a cancel already pending when the loop first looks is the
/// deterministic stand-in for one that lands mid-turn).
async fn drive_turn_with(
    origin: TurnOrigin,
    kernel: Arc<Kernel>,
    provider: Provider,
    arm_interrupt: impl FnOnce(&Arc<ContextInterruptState>),
) -> (SharedBlockStore, ContextId, PrincipalId) {
    drive_turn_with_write_fault(origin, kernel, provider, arm_interrupt, 0).await
}

async fn drive_turn_with_write_fault(
    origin: TurnOrigin,
    kernel: Arc<Kernel>,
    provider: Provider,
    arm_interrupt: impl FnOnce(&Arc<ContextInterruptState>),
    rejected_write: usize,
) -> (SharedBlockStore, ContextId, PrincipalId) {
    drive_turn_offering(origin, kernel, provider, arm_interrupt, rejected_write, vec![], vec![]).await
}

/// The `done` tool as a roster offers it.
fn done_tool() -> ToolDefinition {
    ToolDefinition { name: "done".into(), description: "end the task".into(), input_schema: serde_json::json!({"type": "object"}) }
}

async fn drive_turn_offering(
    origin: TurnOrigin,
    kernel: Arc<Kernel>,
    provider: Provider,
    arm_interrupt: impl FnOnce(&Arc<ContextInterruptState>),
    rejected_write: usize,
    tools: Vec<ToolDefinition>,
    mut bind: Vec<crate::mcp::InstanceId>,
) -> (SharedBlockStore, ContextId, PrincipalId) {
    let documents = kernel.blocks().clone();
    let ctx = ContextId::new();
    let player = PrincipalId::new();
    documents
        .create_document(ctx, DocumentKind::Conversation, None)
        .unwrap();
    {
        let db = kernel.kernel_db().lock();
        if db.get_context(ctx).unwrap().is_none() {
            db.insert_context(&crate::ContextRow {
                context_id: ctx, label: None, system_prompt: None,
                context_state: kaijutsu_types::ContextState::Live,
                created_at: 0, created_by: player,
                forked_from: None, fork_kind: None, archived_at: None, workspace_id: None,
                preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None, pinned_slot: None,
                demoted_at: None, paused_at: None, origin_host: None,
                performer: None, supervisor_ctx: None, persona: None, board_id: None,
            }).unwrap();
        }
    }
    if tools.iter().any(|tool| tool.name == DONE_TOOL) {
        // Registered as server boot registers it, and granted as a
        // coder's rc grants it: `*` does not cover `builtin.turn`.
        kernel.broker().register(Arc::new(crate::mcp::servers::BuiltinTurnServer::new()),
            crate::mcp::InstancePolicy::for_kernel(&kernel)).await.unwrap();
        bind.push(crate::mcp::InstanceId::new(crate::mcp::servers::BuiltinTurnServer::INSTANCE));
    }
    let _dispatcher = if !bind.is_empty() && kernel.broker().kj_dispatcher().await.is_none() {
        let config_backend = crate::vfs::backends::MemoryBackend::new();
        kernel.mount(kaijutsu_types::paths::CONFIG_ROOT, config_backend).await;
        crate::vfs::VfsOps::write_all(
            kernel.vfs().as_ref(),
            std::path::Path::new("/config/kernel/gate.toml"),
            b"[global]\nuncovered = \"allow\"\n",
        )
        .await
        .expect("write isolated test gate");
        let dispatcher = Arc::new(crate::kj::KjDispatcher::new(
            kernel.drift().clone(),
            kernel.blocks().clone(),
            kernel.kernel_db().clone(),
            kernel.clone(),
        ));
        dispatcher.set_self_arc();
        kernel.broker().set_kj_dispatcher(&dispatcher).await;
        Some(dispatcher)
    } else {
        None
    };
    if !bind.is_empty() {
        kernel.broker().set_binding(ctx, crate::mcp::ContextToolBinding::with_instances(bind)).await.unwrap();
        // The turn's roster resolves visible names, as a real turn's does.
        let visible = kernel.broker().list_visible_tools(ctx, &crate::mcp::CallContext::test()).await.unwrap();
        for tool in &tools {
            assert!(visible.iter().any(|(name, _)| name == &tool.name), "{} is visible", tool.name);
        }
    }

    // The user/seed block the turn anchors after.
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
    // A turn glosses a short prompt that has no summary, and that write
    // would take the first armed refusal. Gloss it here so the countdown
    // counts the model's own writes.
    documents.set_summary(ctx, &after, "write a phrase".to_string()).unwrap();

    documents.arm_accept_fault(rejected_write);

    let mut params = TurnParams::for_test(&kernel, provider, ctx, after, player);
    params.tools = tools;
    params.origin = origin;
    arm_interrupt(&params.interrupt);
    let turn = params.run();
    let size = std::mem::size_of_val(&turn);
    assert!(
        size <= TURN_FUTURE_MAX_BYTES,
        "a_turn_future_stays_small: the process_llm_stream future is {size} bytes, over {TURN_FUTURE_MAX_BYTES}. \
         A 2 MB thread overflows when the turn path's frames grow; Box::pin the new large future where it is awaited."
    );
    turn
    .await;

    (documents, ctx, player)
}

#[tokio::test]
async fn provider_framing_rejects_missing_or_mismatched_content_boundaries() {
    let done = || StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None };
    let tool = || StreamEvent::ToolUse { id: "unrun".into(), name: "missing_tool".into(), input: serde_json::json!({}), signature: None };
    let cases = vec![
        ("text delta without start", vec![StreamEvent::TextDelta("unframed bytes".into()), done()]),
        ("thinking delta without start", vec![StreamEvent::ThinkingDelta("unframed bytes".into()), done()]),
        ("text end without start", vec![StreamEvent::TextEnd, done()]),
        ("thinking end without start", vec![StreamEvent::ThinkingEnd { signature: Some("orphan signature".into()) }, done()]),
        ("text in thinking", vec![StreamEvent::ThinkingStart, StreamEvent::TextDelta("wrong-kind bytes".into()), StreamEvent::ThinkingEnd { signature: None }, done()]),
        ("thinking in text", vec![StreamEvent::TextStart, StreamEvent::ThinkingDelta("wrong-kind bytes".into()), StreamEvent::TextEnd, done()]),
        ("text end during thinking", vec![StreamEvent::ThinkingStart, StreamEvent::TextEnd, done()]),
        ("thinking end during text", vec![StreamEvent::TextStart, StreamEvent::ThinkingEnd { signature: Some("wrong signature".into()) }, done()]),
        ("nested start", vec![StreamEvent::TextStart, StreamEvent::ThinkingStart, StreamEvent::ThinkingEnd { signature: None }, done()]),
        ("tool inside text", vec![StreamEvent::TextStart, tool(), StreamEvent::TextEnd, done()]),
        ("provider result", vec![StreamEvent::ToolResult { tool_use_id: "invented".into(), content: "invented result".into(), is_error: false }, done()]),
        ("done inside text", vec![StreamEvent::TextStart, StreamEvent::TextDelta("partial".into()), done()]),
        ("empty EOF", vec![]),
        ("closed content EOF", vec![StreamEvent::TextStart, StreamEvent::TextDelta("retained".into()), StreamEvent::TextEnd]),
        ("pending tool EOF", vec![tool()]),
    ];
    let local = tokio::task::LocalSet::new();
    local.run_until(async {
        for (case, events) in cases {
            let kernel = Arc::new(Kernel::new_ephemeral("provider-framing").await);
            let mut terminal = kernel.turn_flows().subscribe("turn.*");
            let provider = Provider::Mock(MockClient::new("").with_scripted_stream(vec![events]));
            let (documents, ctx, _) = drive_turn_with(TurnOrigin::Interactive, kernel, provider, |_| {}).await;
            let event = terminal.try_recv().expect("one terminal event").payload;
            let TurnFlow::Failed { error, .. } = event else { panic!("{case}: {event:?}") };
            assert!(error.starts_with("Invalid provider stream:"), "{case}: {error}");
            assert!(terminal.try_recv().is_none());
            let blocks = documents.block_snapshots(ctx).unwrap();
            assert!(!blocks.iter().any(|b| b.status == Status::Running));
            assert!(!blocks.iter().any(|b| b.content.contains("wrong-kind bytes") || b.content.contains("unframed bytes")));
            assert!(!blocks.iter().any(|b| b.kind == BlockKind::ToolResult), "{case}: malformed stream must not dispatch tools");
            assert!(!blocks.iter().any(|b| b.kind == BlockKind::Text && b.signature.is_some()));
        }
    }).await;
}

#[tokio::test(start_paused = true)]
async fn provider_framing_done_ends_the_stream_without_waiting_for_eof() {
    let local = tokio::task::LocalSet::new();
    local.run_until(async {
        for trailing in [false, true] {
            let kernel = Arc::new(Kernel::new_ephemeral("terminal-framing").await);
            let mut terminal = kernel.turn_flows().subscribe("turn.*");
            let mut events = vec![StreamEvent::TextStart, StreamEvent::TextDelta("accepted output".into()), StreamEvent::TextEnd,
                StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None }];
            if trailing { events.extend([StreamEvent::TextStart, StreamEvent::TextDelta("after terminal".into()), StreamEvent::TextEnd]); }
            let provider = Provider::Mock(MockClient::new("").with_scripted_stream(vec![events]).hangs_when_exhausted());
            let (documents, ctx, _) = tokio::time::timeout(std::time::Duration::from_secs(1),
                drive_turn_with(TurnOrigin::Interactive, kernel, provider, |_| {})).await.expect("Done is terminal; no EOF wait");
            let event = terminal.try_recv().unwrap().payload;
            let TurnFlow::Completed { output_block_id: Some(output), .. } = event else { panic!("{event:?}") };
            assert_eq!(documents.get_block_snapshot(ctx, &output).unwrap().unwrap().content, "accepted output");
            assert!(!documents.block_snapshots(ctx).unwrap().iter().any(|b| b.content == "after terminal"));
            assert!(terminal.try_recv().is_none());
        }
    }).await;
}

#[tokio::test(start_paused = true)]
async fn provider_framing_cancel_drain_has_one_deadline_and_preserves_accepted_prefix() {
    use std::time::Duration;
    let local = tokio::task::LocalSet::new();
    local.run_until(async {
        let kernel = Arc::new(Kernel::new_ephemeral("cancel-framing").await.with_timeouts(kaijutsu_types::TimeoutPolicy {
            llm_idle_timeout: Duration::from_millis(40), ..Default::default()
        }));
        let mut terminal = kernel.turn_flows().subscribe("turn.*");
        let mut events = vec![StreamEvent::TextStart, StreamEvent::TextDelta("accepted prefix".into())];
        events.extend((0..100).map(|_| StreamEvent::TextDelta("after cancel".into())));
        let provider = Provider::Mock(MockClient::new("").with_scripted_stream(vec![events])
            .with_event_delay(Duration::from_millis(10)).hangs_when_exhausted());
        let (documents, ctx, _) = tokio::time::timeout(Duration::from_millis(100),
            drive_turn_with(TurnOrigin::Interactive, kernel, provider, |interrupt| {
                let interrupt = interrupt.clone();
                tokio::task::spawn_local(async move {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    interrupt.hard();
                });
            })).await.expect("trickling events must not extend cancellation");
        let event = terminal.try_recv().unwrap().payload;
        assert!(matches!(event, TurnFlow::Completed { reason: TurnStopReason::Cancelled { immediate: true }, .. }));
        let blocks = documents.block_snapshots(ctx).unwrap();
        let partial = blocks.iter().find(|block| block.role == Role::Model && block.kind == BlockKind::Text).unwrap();
        assert_eq!(partial.content, "accepted prefix");
        assert_eq!(partial.status, Status::Error);
        assert!(terminal.try_recv().is_none());
    }).await;
}

#[tokio::test(start_paused = true)]
async fn provider_framing_requested_cancel_wins_over_a_ready_terminal() {
    use std::time::Duration;
    let local = tokio::task::LocalSet::new();
    local.run_until(async {
        for ending in ["error", "eof", "done"] {
            for _ in 0..16 {
                let kernel = Arc::new(Kernel::new_ephemeral("cancel-terminal-race").await.with_timeouts(kaijutsu_types::TimeoutPolicy {
                    llm_idle_timeout: Duration::from_millis(40), ..Default::default()
                }));
                let mut terminal = kernel.turn_flows().subscribe("turn.*");
                let mut events = vec![StreamEvent::TextStart, StreamEvent::TextDelta("accepted prefix".into())];
                match ending {
                    "error" => events.push(StreamEvent::Error(crate::llm::StreamError::new(crate::llm::StreamErrorKind::Protocol, "transport stopped"))),
                    "done" => events.push(StreamEvent::Done { stop_reason: None, input_tokens: None, output_tokens: None, extra: None }),
                    _ => {},
                }
                let provider = Provider::Mock(MockClient::new("").with_scripted_stream(vec![events]).with_event_delay(Duration::from_millis(10)));
                let interrupt = Arc::new(parking_lot::Mutex::new(None));
                let armed = interrupt.clone();
                let mut turn = Box::pin(drive_turn_with(TurnOrigin::Interactive, kernel, provider,
                    move |state| *armed.lock() = Some(state.clone())));
                // Poll through the accepted prefix, then make the provider's
                // terminal and cancellation ready before polling either.
                for _ in 0..3 {
                    assert!(futures::poll!(turn.as_mut()).is_pending());
                    tokio::time::advance(Duration::from_millis(10)).await;
                }
                interrupt.lock().as_ref().unwrap().hard();
                let (documents, ctx, _) = turn.await;
                let event = terminal.try_recv().unwrap().payload;
                assert!(matches!(event, TurnFlow::Completed { reason: TurnStopReason::Cancelled { immediate: true }, .. }), "{ending}: {event:?}");
                let blocks = documents.block_snapshots(ctx).unwrap();
                let partial = blocks.iter().find(|block| block.role == Role::Model && block.kind == BlockKind::Text).unwrap();
                assert_eq!(partial.content, "accepted prefix");
                assert_eq!(partial.status, Status::Error);
                assert!(terminal.try_recv().is_none());
            }
        }
    }).await;
}

#[tokio::test]
async fn rejected_provider_content_writes_fail_the_turn() {
    let local = tokio::task::LocalSet::new();
    local.run_until(async {
        for thinking in [false, true] {
            // Insert, optional thinking signature/summary, final status
            // (streamed text deltas append in-memory via `append_stream_text_as`,
            // bypassing `BlockStore::accept`).
            for rejected_write in 1..=if thinking { 4 } else { 2 } {
                let kernel = Arc::new(Kernel::new_ephemeral("content-write-refusal").await);
                let mut terminal = kernel.turn_flows().subscribe("turn.*");
                let mut events = if thinking { vec![StreamEvent::ThinkingStart,
                    StreamEvent::ThinkingDelta("reasoning must survive hydration".into()),
                    StreamEvent::ThinkingEnd { signature: Some("signed-reasoning".into()) }] }
                else { vec![StreamEvent::TextStart, StreamEvent::TextDelta("required output".into()), StreamEvent::TextEnd] };
                events.push(StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None });
                let provider = Provider::Mock(MockClient::new("").with_scripted_stream(vec![events]));
                let (documents, ctx, _) = drive_turn_with_write_fault(
                    TurnOrigin::Interactive, kernel, provider, |_| {}, rejected_write,
                ).await;
                let event = terminal.try_recv().expect("one terminal event").payload;
                if thinking && rejected_write == 3 {
                    assert!(matches!(event, TurnFlow::Completed { .. }), "display summary is optional: {event:?}");
                } else {
                    let TurnFlow::Failed { error, .. } = event else {
                        panic!("thinking={thinking} write={rejected_write}: {event:?}");
                    };
                    assert!(error.contains("Could not persist model output: ") && error.contains("injected acceptance refusal"), "{error}");
                }
                assert!(terminal.try_recv().is_none());
                let blocks = documents.block_snapshots(ctx).unwrap();
                assert!(!blocks.iter().any(|block| block.status == Status::Running));
                let output = blocks.iter().find(|block| block.role == Role::Model
                    && block.kind == if thinking { BlockKind::Thinking } else { BlockKind::Text });
                if rejected_write == 1 {
                    assert!(output.is_none(), "refused insert must not appear");
                } else {
                    let output = output.expect("accepted partial output must remain");
                    let expected = if thinking { "reasoning must survive hydration" } else { "required output" };
                    assert_eq!(output.content, expected);
                    assert_eq!(output.status, if thinking && rejected_write == 3 { Status::Done } else { Status::Error });
                    if thinking {
                        assert_eq!(output.signature.as_deref(), if rejected_write == 2 { None } else { Some("signed-reasoning") });
                        assert_eq!(output.summary.is_some(), rejected_write == 4);
                    }
                }
            }
        }
    }).await;
}

#[tokio::test(start_paused = true)]
async fn invalid_live_tool_pairing_fails_once_without_retry() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("pairing-refusal").await);
            let mut failed = kernel.turn_flows().subscribe("turn.failed");
            let mut completed = kernel.turn_flows().subscribe("turn.completed");
            // A duplicate call id makes the live loop's appended history
            // ambiguous. The second completion must never reach the mock.
            let call = || StreamEvent::ToolUse {
                id: "duplicate_call".into(),
                name: "nonexistent_tool".into(),
                input: serde_json::json!({}),
                signature: None,
            };
            let provider = Provider::Mock(MockClient::new("").with_scripted_stream(vec![
                vec![call(), call(), StreamEvent::Done {
                    stop_reason: Some("tool_use".into()),
                    input_tokens: Some(10),
                    output_tokens: Some(5),
                    extra: None,
                }],
            ]));
            let (documents, ctx, _) = drive_turn_with(
                TurnOrigin::Interactive, kernel, provider, |_| {},
            ).await;

            match failed.try_recv().expect("invalid pairing must fail the turn").payload {
                TurnFlow::Failed { context_id, error, .. } => {
                    assert_eq!(context_id, ctx);
                    assert!(error.contains("duplicate_call"), "{error}");
                }
                other => panic!("expected Failed, got {other:?}"),
            }
            assert!(failed.try_recv().is_none(), "exactly one failure event");
            assert!(completed.try_recv().is_none(), "failed turn cannot complete");
            let blocks = documents.block_snapshots(ctx).unwrap();
            let errors: Vec<_> = blocks.iter().filter(|b| {
                b.kind == BlockKind::Error && b.content.contains("Conversation tool pairing is invalid")
            }).collect();
            assert_eq!(errors.len(), 1, "refusal must leave one visible error");
            assert!(errors[0].content.contains("Failed after 1 attempts"), "{}", errors[0].content);
            assert!(errors[0].content.contains("duplicate_call"), "{}", errors[0].content);
        })
        .await;
}

/// An announced turn publishes `Completed` only after the stream ends, and
/// the event carries the id of the model's text block (the one the OODA Act
/// will crystallize) — never the seed prompt, never published at spawn.
#[tokio::test]
async fn turn_completed_publishes_at_stream_end_with_output_block_id() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("publish-test").await);
            let mut sub = kernel.turn_flows().subscribe("turn.completed");

            // Nothing published before the turn runs.
            assert!(sub.try_recv().is_none(), "no Completed before the turn");

            let (documents, ctx, _player) =
                drive_one_turn(TurnOrigin::Autonomous, kernel.clone()).await;

            // The stream has fully ended; exactly one Completed is queued.
            let msg = sub
                .try_recv()
                .expect("an announced turn publishes Completed at stream end");
            let output_id = match msg.payload {
                TurnFlow::Completed {
                    context_id,
                    output_block_id,
                    reason,
                    origin,
                    ..
                } => {
                    assert_eq!(context_id, ctx);
                    assert_eq!(reason, TurnStopReason::EndTurn, "the mock ends its turn");
                    assert_eq!(origin, TurnOrigin::Autonomous);
                    output_block_id.expect("the mock turn produced text → Some(id)")
                }
                other => panic!("expected Completed, got {other:?}"),
            };

            // The carried id is the model's text block — not the user seed.
            let snap = documents
                .get_block_snapshot(ctx, &output_id)
                .unwrap()
                .expect("output block exists");
            assert_eq!(snap.role, Role::Model, "Completed points at the MODEL block");
            assert_eq!(snap.kind, BlockKind::Text);
            assert!(
                snap.content.contains("CDEF"),
                "the output block carries the model's ABC, not the seed prompt"
            );

            assert!(sub.try_recv().is_none(), "exactly one Completed per turn");
        })
        .await;
}

/// Interactive turns publish `Completed` with `origin: Interactive`.
#[tokio::test]
async fn interactive_turn_announces_with_interactive_origin() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("publish-test").await);
            let mut sub = kernel.turn_flows().subscribe("turn.completed");

            let (_documents, ctx, _player) =
                drive_one_turn(TurnOrigin::Interactive, kernel.clone()).await;

            let msg = sub
                .try_recv()
                .expect("an interactive turn publishes Completed like any other");
            match msg.payload {
                TurnFlow::Completed {
                    context_id,
                    origin,
                    reason,
                    output_block_id,
                    ..
                } => {
                    assert_eq!(context_id, ctx);
                    assert_eq!(
                        origin,
                        TurnOrigin::Interactive,
                        "the origin is what keeps this out of the OODA Act"
                    );
                    assert_eq!(reason, TurnStopReason::EndTurn);
                    assert!(
                        output_block_id.is_some(),
                        "the model wrote text, so the id is carried"
                    );
                }
                other => panic!("expected Completed, got {other:?}"),
            }
            assert!(sub.try_recv().is_none(), "exactly one Completed per turn");
        })
        .await;
}

/// Soft interrupts publish `Completed` with `Cancelled { immediate: false }`.
#[tokio::test]
async fn soft_interrupt_completes_as_a_soft_cancel() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("soft-cancel").await);
            let mut completed = kernel.turn_flows().subscribe("turn.completed");
            let mut failed = kernel.turn_flows().subscribe("turn.failed");

            // Arm the soft interrupt before the loop's first look at it:
            // deterministic, and semantically the same check the RPC trips.
            let (_documents, ctx, _player) = drive_turn_with(
                TurnOrigin::Autonomous,
                kernel.clone(),
                Provider::Mock(MockClient::new("X:1\nK:C\nCDEF|\n")),
                |interrupt| interrupt.soft(),
            )
            .await;

            let msg = completed
                .try_recv()
                .expect("a cancelled turn is a Completed, not a Failed");
            match msg.payload {
                TurnFlow::Completed {
                    context_id, reason, ..
                } => {
                    assert_eq!(context_id, ctx);
                    assert_eq!(
                        reason,
                        TurnStopReason::Cancelled { immediate: false },
                        "a soft interrupt reports itself as a soft cancel"
                    );
                    assert!(
                        reason.output_is_complete(),
                        "a soft cancel let the model finish its phrase"
                    );
                }
                other => panic!("expected Completed, got {other:?}"),
            }
            assert!(
                failed.try_recv().is_none(),
                "a cancel must never arrive as a bare-error Failed"
            );
        })
        .await;
}

/// Hard interrupts publish `Completed` with `Cancelled { immediate: true }`.
#[tokio::test]
async fn hard_interrupt_completes_as_an_immediate_cancel() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("hard-cancel").await);
            let mut completed = kernel.turn_flows().subscribe("turn.completed");
            let mut failed = kernel.turn_flows().subscribe("turn.failed");

            let mut events = vec![crate::llm::StreamEvent::TextStart];
            events.extend(
                (0..64).map(|_| crate::llm::StreamEvent::TextDelta("C".into())),
            );
            events.push(crate::llm::StreamEvent::TextEnd);
            events.push(crate::llm::StreamEvent::Done {
                stop_reason: Some("end_turn".into()),
                input_tokens: Some(0),
                output_tokens: Some(0),
                extra: None,
            });

            let (_documents, ctx, _player) = drive_turn_with(
                TurnOrigin::Autonomous,
                kernel.clone(),
                Provider::Mock(
                    MockClient::new("unused").with_scripted_stream(vec![events]),
                ),
                |interrupt| interrupt.hard(),
            )
            .await;

            let msg = completed
                .try_recv()
                .expect("a hard-cancelled turn publishes Completed with a cancel reason");
            match msg.payload {
                TurnFlow::Completed {
                    context_id, reason, ..
                } => {
                    assert_eq!(context_id, ctx);
                    assert_eq!(
                        reason,
                        TurnStopReason::Cancelled { immediate: true },
                        "a hard interrupt reports itself as an immediate cancel"
                    );
                    assert!(
                        !reason.output_is_complete(),
                        "the stream was severed mid-token — the output is a fragment, \
                         so the beat scheduler must not crystallize it"
                    );
                }
                other => panic!("expected Completed, got {other:?}"),
            }
            assert!(
                failed.try_recv().is_none(),
                "a cancel is not a failure"
            );
        })
        .await;
}

/// A hard cancel that races a hung provider idle timeout still publishes `Cancelled`.
#[tokio::test(start_paused = true)]
async fn post_cancel_idle_timeout_with_hung_provider_is_cancelled_not_failed() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("hard-cancel-hang").await);
            let mut completed = kernel.turn_flows().subscribe("turn.completed");
            let mut failed = kernel.turn_flows().subscribe("turn.failed");

            // No TextEnd/Done in the script — deliberately: the point is
            // that nothing more ever arrives after these deltas. Long
            // enough that `select!`'s random branch pick almost certainly
            // catches the already-armed hard cancel before the script
            // runs dry on its own (same reasoning as
            // `hard_interrupt_completes_as_an_immediate_cancel` above).
            let mut events = vec![crate::llm::StreamEvent::TextStart];
            events.extend(
                (0..64).map(|_| crate::llm::StreamEvent::TextDelta("C".into())),
            );

            let (_documents, ctx, _player) = drive_turn_with(
                TurnOrigin::Autonomous,
                kernel.clone(),
                Provider::Mock(
                    MockClient::new("unused")
                        .with_scripted_stream(vec![events])
                        .hangs_when_exhausted(),
                ),
                |interrupt| interrupt.hard(),
            )
            .await;

            let msg = completed.try_recv().expect(
                "a hard-cancelled turn with a hung post-cancel drain must still \
                 publish Completed, not silently hang or fail",
            );
            match msg.payload {
                TurnFlow::Completed {
                    context_id, reason, ..
                } => {
                    assert_eq!(context_id, ctx);
                    assert_eq!(
                        reason,
                        TurnStopReason::Cancelled { immediate: true },
                        "the hung post-cancel drain must not downgrade the outcome \
                         away from the cancel that was actually requested"
                    );
                }
                other => panic!("expected Completed, got {other:?}"),
            }
            assert!(
                failed.try_recv().is_none(),
                "a hung post-cancel drain must never publish Failed — the \
                 cancel-is-not-failure contract this file's other test pins for \
                 the clean-confirmation case applies just as much here"
            );
        })
        .await;
}

fn text_reply(text: &str) -> Vec<crate::llm::StreamEvent> {
    vec![
        crate::llm::StreamEvent::TextStart,
        crate::llm::StreamEvent::TextDelta(text.into()),
        crate::llm::StreamEvent::TextEnd,
        crate::llm::StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: Some(10), output_tokens: Some(5), extra: None },
    ]
}

/// The error a provider emits when it cuts a reply for lack of capacity.
fn cut() -> crate::llm::StreamEvent {
    stream_error(crate::llm::StreamErrorKind::CapacityCut)
}

fn stream_error(kind: crate::llm::StreamErrorKind) -> crate::llm::StreamEvent {
    crate::llm::StreamEvent::Error(crate::llm::StreamError::new(kind, "scripted failure"))
}

/// Drive an interactive turn over `script` and report how it ended, the
/// blocks it left, and the message list of each request the provider
/// received.
async fn midstream_turn(name: &str, script: Vec<Vec<crate::llm::StreamEvent>>)
    -> (bool, Vec<kaijutsu_types::BlockSnapshot>, Vec<serde_json::Value>)
{
    let kernel = Arc::new(Kernel::new_ephemeral(name).await);
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let (mock, sent) = MockClient::new("unused").with_scripted_stream(script).recording_sent_messages();
    let (documents, ctx, _player) = drive_turn_offering(TurnOrigin::Interactive, kernel.clone(),
        Provider::Mock(mock), |_| {}, 0, vec![], vec![]).await;
    let ok = completed.try_recv().is_some();
    let requests = sent.lock().iter().map(|m| serde_json::to_value(m).unwrap()).collect();
    (ok, documents.block_snapshots(ctx).unwrap(), requests)
}

/// A provider's policy refusal is logged once, clearly, with the request's
/// shape and none of its text, and it is not sent again.
#[tokio::test(start_paused = true)]
async fn a_policy_refusal_is_logged_with_the_request_shape_and_not_sent_again() {
    tokio::task::LocalSet::new().run_until(async {
        let (log, _guard) = crate::test_logs::capture_logs();
        let refusal = crate::llm::StreamEvent::Error(crate::llm::StreamError::new(
            crate::llm::StreamErrorKind::Unknown("cyber_policy".into()), "flagged for possible cybersecurity risk"));
        let (ok, _blocks, requests) = midstream_turn("policy-refusal", vec![vec![refusal], text_reply("again")]).await;
        assert!(!ok);
        assert_eq!(requests.len(), 1, "a refusal is not retried");
        let logged = log.text();
        for expected in ["the provider refused the request", "llm.refusal", "cyber_policy", "messages=", "tool_results="] {
            assert!(logged.contains(expected), "{expected} missing from: {logged}");
        }
    }).await;
}

/// A cut before any block was written leaves nothing to duplicate, so the
/// same request goes again.
#[tokio::test(start_paused = true)]
async fn a_transient_cut_before_any_block_is_sent_again() {
    tokio::task::LocalSet::new().run_until(async {
        let (ok, blocks, requests) = midstream_turn("cut-retry",
            vec![vec![cut()], text_reply("recovered")]).await;
        assert!(ok, "the second attempt completes the turn");
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0], requests[1], "the retry sends the first attempt's messages");
        assert_eq!(blocks.iter().filter(|b| b.content == "recovered").count(), 1, "{blocks:?}");
        assert!(!blocks.iter().any(|b| b.kind == BlockKind::Error), "a retried cut leaves no error block");
    }).await;
}

/// Two retries, as at startup; the third cut fails the turn.
#[tokio::test(start_paused = true)]
async fn a_transient_cut_that_keeps_happening_fails_after_the_retries() {
    tokio::task::LocalSet::new().run_until(async {
        let (ok, blocks, requests) = midstream_turn("cut-exhausted",
            vec![vec![cut()], vec![cut()], vec![cut()], text_reply("never")]).await;
        assert!(!ok);
        assert_eq!(requests.len(), 3);
        assert!(blocks.iter().any(|b| b.kind == BlockKind::Error), "{blocks:?}");
    }).await;
}

/// Text already written is durable; a second attempt would write it twice.
#[tokio::test(start_paused = true)]
async fn a_cut_after_a_block_was_written_is_not_sent_again() {
    tokio::task::LocalSet::new().run_until(async {
        let partial = vec![
            crate::llm::StreamEvent::TextStart,
            crate::llm::StreamEvent::TextDelta("half".into()),
            crate::llm::StreamEvent::TextEnd,
            cut(),
        ];
        let (ok, blocks, requests) = midstream_turn("cut-after-text", vec![partial, text_reply("again")]).await;
        assert!(!ok);
        assert_eq!(requests.len(), 1);
        assert!(!blocks.iter().any(|b| b.content == "again"), "{blocks:?}");
    }).await;
}

/// Reasoning already written is durable too; a second attempt would
/// write it twice.
#[tokio::test(start_paused = true)]
async fn a_cut_after_a_thinking_block_was_written_is_not_sent_again() {
    tokio::task::LocalSet::new().run_until(async {
        let partial = vec![
            crate::llm::StreamEvent::ThinkingStart,
            crate::llm::StreamEvent::ThinkingDelta("hmm".into()),
            crate::llm::StreamEvent::ThinkingEnd { signature: None },
            cut(),
        ];
        let (ok, blocks, requests) = midstream_turn("cut-after-thinking", vec![partial, text_reply("again")]).await;
        assert!(!ok);
        assert_eq!(requests.len(), 1);
        assert!(!blocks.iter().any(|b| b.content == "again"), "{blocks:?}");
        assert_eq!(blocks.iter().filter(|b| b.kind == BlockKind::Thinking).count(), 1, "{blocks:?}");
    }).await;
}

/// A retried cut is the same step on its next attempt; the next model
/// call is the next step, on its first.
#[tokio::test(start_paused = true)]
async fn a_retried_cut_keeps_its_step_and_raises_the_attempt() {
    tokio::task::LocalSet::new().run_until(async {
        let kernel = Arc::new(Kernel::new_ephemeral("cut-step").await);
        let tool_round = vec![
            crate::llm::StreamEvent::ToolUse { id: "call_1".into(), name: "nonexistent_tool".into(), input: serde_json::json!({}), signature: None },
            crate::llm::StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(1), output_tokens: Some(1), extra: None },
        ];
        let (mock, traces) = MockClient::new("unused")
            .with_scripted_stream(vec![vec![cut()], tool_round, text_reply("done")])
            .recording_traces();
        drive_turn_offering(TurnOrigin::Interactive, kernel, Provider::Mock(mock), |_| {}, 0, vec![], vec![]).await;
        assert_eq!(*traces.lock(), [(1, 1), (1, 2), (2, 1)]);
    }).await;
}

/// The total cap covers a step's first attempt and its retries together.
#[tokio::test(start_paused = true)]
async fn a_retried_cut_shares_the_steps_total_deadline() {
    use std::time::Duration;
    tokio::task::LocalSet::new().run_until(async {
        let kernel = Arc::new(Kernel::new_ephemeral("cut-deadline").await.with_timeouts(kaijutsu_types::TimeoutPolicy {
            llm_request_timeout: Duration::from_secs(10),
            llm_idle_timeout: Duration::from_secs(60),
            ..Default::default()
        }));
        let mock = MockClient::new("unused")
            .with_scripted_stream(vec![vec![cut()], vec![]])
            .hangs_when_exhausted();
        let started = tokio::time::Instant::now();
        drive_turn_offering(TurnOrigin::Interactive, kernel, Provider::Mock(mock), |_| {}, 0, vec![], vec![]).await;
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_secs(10), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(10_400),
            "the retry's own cap would end it after the backoff too: {elapsed:?}");
    }).await;
}

fn ablate_item() -> nagaya_api::control::Control {
    nagaya_api::control::Control {
        vector: nagaya_api::ContentId::parse(format!("blake3:{}", "a".repeat(64))).unwrap(),
        op: nagaya_api::control::ControlOp::Ablate,
        strength: 1.0,
        layers: Some([(12, 1.0)].into()),
    }
}

fn error_text(documents: &SharedBlockStore, ctx: ContextId) -> String {
    documents.block_snapshots(ctx).unwrap().iter()
        .filter(|b| b.kind == BlockKind::Error)
        .map(|b| b.content.clone())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A turn on a council backend sends the context's control list with the
/// generation, and completes.
///
/// Falsified by a turn that reads no list from the database, which sends
/// `control: []`.
#[tokio::test]
async fn a_turn_on_a_council_backend_sends_the_contexts_control_list() {
    use kaijutsu_council::test_server::{reply, serve, sse};
    tokio::task::LocalSet::new().run_until(async {
        let identity = serde_json::json!({
            "models": [{"model": "mock-model", "aliases": [], "status": "ready", "weight_hash": "w",
                "tokenizer_hash": "t", "template": "x", "engine": "e",
                "limits": {"context_tokens": 32768, "decision_context_tokens": 3072, "snapshot_bytes": 1,
                           "contexts_per_decision": 8, "default_timeout_ms": 2000},
                "capabilities": ["generate", "control_vectors"]}],
            "limits": {"case_bytes": 1000, "choice_options": 26}, "capabilities": []
        });
        let done = serde_json::json!({
            "model": "mock-model", "content": "ok", "reasoning": "", "tool_calls": [], "finish": "end_turn",
            "usage": {"prompt": 5, "kept": 0, "fed": 5, "completion": 1, "reasoning": 0}, "head": null, "seed": 1,
            "snapshots": []
        });
        let token = serde_json::json!({"id": 1, "piece": "ok", "phase": "content", "p": 0.9, "h": 0.1, "n": 1, "tps": 10.0});
        let generation = sse(format!("event: token\ndata: {token}\n\nevent: done\ndata: {done}\n\n"));
        let (base, seen) = serve(vec![reply(200, identity.to_string()), generation]).await;
        let kernel = Arc::new(Kernel::new_ephemeral("council-controls").await);
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let provider = Provider::Council(
            crate::llm::council::Client::new("nagaya", &base, std::time::Duration::from_secs(5)).unwrap(),
        );
        super::usage_tests::drive_turn_seeded(provider, 0, kernel, |db, ctx| {
            db.add_context_control(ctx, &ablate_item()).unwrap();
        }).await;
        assert!(completed.try_recv().is_some(), "the turn completes");
        let seen = seen.lock().unwrap();
        let generation = seen.iter().find(|c| c.path.starts_with("/v1/nagaya/generations")).expect("a generation was sent");
        let body: serde_json::Value = serde_json::from_str(&generation.body).unwrap();
        assert_eq!(body["context"]["control"], serde_json::json!([
            {"vector": format!("blake3:{}", "a".repeat(64)), "op": "ablate", "strength": 1.0, "layers": {"12": 1.0}}
        ]));
    }).await;
}

/// A control list on a context whose backend is not council fails the
/// turn after one request attempt, with the refusal in an error block.
///
/// Falsified by a provider that ignores the list and answers.
#[tokio::test]
async fn a_control_list_on_a_provider_that_cannot_apply_it_fails_the_turn() {
    tokio::task::LocalSet::new().run_until(async {
        let kernel = Arc::new(Kernel::new_ephemeral("controls-refused").await);
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let (mock, sent) = MockClient::new("unused")
            .with_scripted_stream(vec![text_reply("never")])
            .recording_sent_messages();
        let (documents, ctx, _, _) = super::usage_tests::drive_turn_seeded(Provider::Mock(mock), 0, kernel, |db, ctx| {
            db.add_context_control(ctx, &ablate_item()).unwrap();
        }).await;
        assert!(completed.try_recv().is_none(), "the turn fails");
        assert!(sent.lock().is_empty(), "nothing was sent");
        let text = error_text(&documents, ctx);
        assert!(text.contains("cannot apply control vectors") && text.contains("kj context control clear"), "{text}");
    }).await;
}

/// A control list that cannot be read fails the turn, naming the row. A
/// turn that went on without it would run the plain model.
///
/// Falsified by logging the read failure and sending the turn.
#[tokio::test]
async fn an_unreadable_control_list_fails_the_turn_and_sends_nothing() {
    tokio::task::LocalSet::new().run_until(async {
        let kernel = Arc::new(Kernel::new_ephemeral("controls-corrupt").await);
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let (mock, sent) = MockClient::new("unused")
            .with_scripted_stream(vec![text_reply("never")])
            .recording_sent_messages();
        let (documents, ctx, _, _) = super::usage_tests::drive_turn_seeded(Provider::Mock(mock), 0, kernel, |db, ctx| {
            db.add_context_control(ctx, &ablate_item()).unwrap();
            db.conn_for_test_mut()
                .execute("UPDATE context_controls SET op = 'erase'", [])
                .unwrap();
        }).await;
        assert!(completed.try_recv().is_none(), "the turn fails");
        assert!(sent.lock().is_empty(), "nothing was sent");
        let text = error_text(&documents, ctx);
        assert!(text.contains("control list") && text.contains("position 0"), "{text}");
    }).await;
}

/// A 402 is a permanent refusal: one request goes out, not the startup
/// retries.
#[tokio::test]
async fn an_insufficient_balance_answer_sends_one_request() {
    use kaijutsu_council::test_server::{reply, serve};
    tokio::task::LocalSet::new().run_until(async {
        let body = r#"{"error":{"message":"Insufficient Balance","type":"unknown_error"}}"#;
        let (base, captured) = serve(vec![reply(402, body), reply(402, body), reply(402, body)]).await;
        let kernel = Arc::new(Kernel::new_ephemeral("balance-402").await);
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let provider = Provider::OpenAi(crate::llm::openai::Client::new("local").with_base_url(base));
        let (documents, ctx, _player) = drive_turn_offering(TurnOrigin::Interactive, kernel.clone(),
            provider, |_| {}, 0, vec![], vec![]).await;
        assert!(completed.try_recv().is_none(), "the turn fails");
        assert_eq!(captured.lock().unwrap().len(), 1);
        let blocks = documents.block_snapshots(ctx).unwrap();
        assert!(blocks.iter().any(|b| b.content.contains("insufficient balance")), "{blocks:?}");
    }).await;
}

/// Each transient kind is sent again when the attempt wrote no block, and
/// each permanent kind fails the turn after one request.
#[tokio::test(start_paused = true)]
async fn the_error_kind_decides_whether_a_step_is_sent_again() {
    use crate::llm::StreamErrorKind::*;
    tokio::task::LocalSet::new().run_until(async {
        for kind in [Overloaded, RateLimited, ServerError, Timeout, CapacityCut, Transport] {
            let (ok, _blocks, requests) = midstream_turn("kind-transient",
                vec![vec![stream_error(kind.clone())], text_reply("recovered")]).await;
            assert!(ok, "{kind:?} is sent again and the second attempt completes");
            assert_eq!(requests.len(), 2, "{kind:?}");
        }
        for kind in [
            ContentFilter, Truncated("pause_turn".into()), Auth, InvalidRequest, Billing, Protocol,
            Unknown("x".into()),
        ] {
            let (ok, _blocks, requests) = midstream_turn("kind-permanent",
                vec![vec![stream_error(kind.clone())], text_reply("again")]).await;
            assert!(!ok, "{kind:?} fails the turn");
            assert_eq!(requests.len(), 1, "{kind:?} is not sent again");
        }
    }).await;
}

/// A transient kind after a block was written still fails: the block is
/// durable and a second attempt would write it twice.
#[tokio::test(start_paused = true)]
async fn a_transient_kind_after_a_block_was_written_is_not_sent_again() {
    tokio::task::LocalSet::new().run_until(async {
        let partial = vec![
            crate::llm::StreamEvent::TextStart,
            crate::llm::StreamEvent::TextDelta("half".into()),
            crate::llm::StreamEvent::TextEnd,
            stream_error(crate::llm::StreamErrorKind::Overloaded),
        ];
        let (ok, _blocks, requests) = midstream_turn("overloaded-after-text", vec![partial, text_reply("again")]).await;
        assert!(!ok);
        assert_eq!(requests.len(), 1);
    }).await;
}

/// The idle guard's own error is a timeout: a stream that opened and went
/// quiet is sent again.
#[tokio::test(start_paused = true)]
async fn an_idle_stream_is_sent_again() {
    use std::time::Duration;
    tokio::task::LocalSet::new().run_until(async {
        let kernel = Arc::new(Kernel::new_ephemeral("idle-retry").await.with_timeouts(kaijutsu_types::TimeoutPolicy {
            llm_request_timeout: Duration::from_secs(600),
            llm_idle_timeout: Duration::from_secs(5),
            ..Default::default()
        }));
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let (mock, sent) = MockClient::new("unused")
            .with_scripted_stream(vec![vec![], text_reply("recovered")])
            .hangs_when_exhausted()
            .recording_sent_messages();
        drive_turn_offering(TurnOrigin::Interactive, kernel, Provider::Mock(mock), |_| {}, 0, vec![], vec![]).await;
        assert!(completed.try_recv().is_some(), "the second attempt completes the turn");
        assert_eq!(sent.lock().len(), 2);
    }).await;
}

/// The step's total cap is spent when it fires, so a resend would hit it
/// at once: the turn fails after one request.
#[tokio::test(start_paused = true)]
async fn a_total_timeout_is_not_sent_again() {
    use std::time::Duration;
    tokio::task::LocalSet::new().run_until(async {
        let kernel = Arc::new(Kernel::new_ephemeral("total-timeout").await.with_timeouts(kaijutsu_types::TimeoutPolicy {
            llm_request_timeout: Duration::from_secs(10),
            llm_idle_timeout: Duration::from_secs(60),
            ..Default::default()
        }));
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let (mock, sent) = MockClient::new("unused")
            .with_scripted_stream(vec![vec![], text_reply("never")])
            .hangs_when_exhausted()
            .recording_sent_messages();
        let started = tokio::time::Instant::now();
        drive_turn_offering(TurnOrigin::Interactive, kernel, Provider::Mock(mock), |_| {}, 0, vec![], vec![]).await;
        assert!(completed.try_recv().is_none(), "the turn fails");
        assert_eq!(sent.lock().len(), 1);
        assert!(started.elapsed() < Duration::from_millis(10_400), "{:?}", started.elapsed());
    }).await;
}

/// Only the errors a provider marks transient are sent again.
#[tokio::test(start_paused = true)]
async fn an_unmarked_error_before_any_block_is_not_sent_again() {
    tokio::task::LocalSet::new().run_until(async {
        let (ok, _blocks, requests) = midstream_turn("unmarked-error",
            vec![vec![crate::llm::StreamEvent::Error(crate::llm::StreamError::new(crate::llm::StreamErrorKind::Protocol, "SSE decode: bad json"))], text_reply("again")]).await;
        assert!(!ok);
        assert_eq!(requests.len(), 1);
    }).await;
}

fn done_call(id: &str) -> Vec<crate::llm::StreamEvent> {
    vec![
        crate::llm::StreamEvent::ToolUse { id: id.into(), name: "done".into(),
            input: serde_json::json!({"status": "done", "feedback": "fixed the build"}), signature: None },
        crate::llm::StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(10), output_tokens: Some(5), extra: None },
    ]
}

#[path = "reply_wake_tests.rs"]
mod reply_wake_tests;

fn yield_shell_batch(commands: &[&str]) -> Vec<StreamEvent> {
    let mut events: Vec<_> = commands.iter().enumerate().map(|(index, command)| StreamEvent::ToolUse {
        id: format!("shell-{index}"), name: "shell".into(),
        input: serde_json::json!({"command": command}), signature: None,
    }).collect();
    events.push(StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: None, output_tokens: None, extra: None });
    events
}

/// Use the real shell gate, broker binding and done lifecycle. Only the provider
/// is scripted. The second reply detects both an unwanted goodbye inference
/// and a rejected call that accidentally ended the turn.
async fn yield_turn(
    origin: TurnOrigin, grant_done: bool, first: Vec<StreamEvent>, expected_requests: usize,
    expected_report: Option<&str>,
) -> Vec<kaijutsu_types::BlockSnapshot> {
    yield_turn_in_epoch(origin, grant_done, first, expected_requests, expected_report, false, YieldGate::Allow).await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum YieldGate {
    Allow,
    Ask,
    Hook,
    DenyControl,
    /// `[global]` asks about `kj yield` by name.
    AskYield,
    /// No key names `kj yield`, and every other command is uncovered and asks.
    NarrowAllow,
    /// The same policy, for a command that must still wait on an ask.
    NarrowAllowOrdinary,
    /// `[global]` denies `kj yield` by name and allows everything uncovered.
    DenyYield,
    AskDrive,
}

#[tokio::test]
async fn wake_yield_does_not_borrow_drive_authority_or_open_an_ask() {
    for (gate, reason) in [(YieldGate::Allow, "effective 'drive' capability"),
        (YieldGate::AskDrive, "without an ask")]
    {
        let (blocks, kernel, context) = yield_turn_with_evidence(TurnOrigin::Interactive, false,
            yield_shell_batch(&["kj yield --wake-on '@replies' --since 'snapshot-fixture' --expires 5m"]), 2,
            None, false, gate).await;
        let result = blocks.iter().find(|block| block.kind == BlockKind::ToolResult).unwrap();
        assert!(result.is_error && result.content.contains(reason), "{}", result.content);
        assert!(kernel.kernel_db().lock().list_unresolved_asks().unwrap().is_empty());
        assert!(!kernel.turn_in_flight(context));
    }
}

#[tokio::test]
async fn wake_yield_rejects_an_invalid_cursor_without_ending_the_model_turn() {
    let blocks = yield_turn_in_epoch(TurnOrigin::Interactive, false,
        yield_shell_batch(&["kj yield --wake-on '@replies' --since invalid --expires 5m"]), 2,
        None, false, YieldGate::Allow).await;
    let result = blocks.iter().find(|block| block.kind == BlockKind::ToolResult).unwrap();
    assert!(result.is_error && result.content.contains("--since cursor"), "{}", result.content);
}

async fn yield_turn_in_epoch(
    origin: TurnOrigin, grant_done: bool, first: Vec<StreamEvent>, expected_requests: usize,
    expected_report: Option<&str>, superseded: bool, gate: YieldGate,
) -> Vec<kaijutsu_types::BlockSnapshot> {
    yield_turn_with_evidence(origin, grant_done, first, expected_requests, expected_report, superseded, gate)
        .await.0
}

/// [`yield_turn_in_epoch`], also returning the kernel and context so a test
/// can assert what the turn wrote outside the block log (asks, approvals,
/// receipts, continuation state).
async fn yield_turn_with_evidence(
    origin: TurnOrigin, grant_done: bool, mut first: Vec<StreamEvent>, expected_requests: usize,
    expected_report: Option<&str>, superseded: bool, gate: YieldGate,
) -> (Vec<kaijutsu_types::BlockSnapshot>, Arc<Kernel>, ContextId) {
    use crate::kj::test_helpers::{install_rc_script_file, perform_with_rc_dir, register_rooted_context,
        test_dispatcher_persistent, test_reviewer_principal};
    use crate::mcp::{Capability, ContextToolBinding, InstanceId, InstancePolicy};
    use crate::mcp::servers::{BuiltinTurnServer, ShellServer};
    use crate::vfs::VfsOps;

    let dispatcher = Arc::new(test_dispatcher_persistent().await);
    dispatcher.set_self_arc();
    let kernel = dispatcher.kernel().clone();
    let broker = kernel.broker();
    broker.set_kj_dispatcher(&dispatcher).await;
    broker.register(Arc::new(ShellServer::new(Arc::downgrade(broker))), InstancePolicy::for_shell(&kernel)).await.unwrap();
    broker.register(Arc::new(BuiltinTurnServer::new()), InstancePolicy::for_kernel(&kernel)).await.unwrap();
    let policy = match gate {
        YieldGate::Allow => "[global]\nuncovered = \"allow\"\n",
        YieldGate::Ask | YieldGate::Hook | YieldGate::DenyControl =>
            "[global]\nuncovered = \"ask\"\ndeny = [\"echo\"]\n[rc.yield-test.guardian]\nenabled = false\n",
        YieldGate::NarrowAllow | YieldGate::NarrowAllowOrdinary =>
            "[global]\nuncovered = \"ask\"\n[rc.yield-test.guardian]\nenabled = false\n",
        YieldGate::AskYield =>
            "[global]\nuncovered = \"allow\"\nask = [\"kj yield\"]\n[rc.yield-test.guardian]\nenabled = false\n",
        YieldGate::DenyYield =>
            "[global]\nuncovered = \"allow\"\ndeny = [\"kj yield\"]\n[rc.yield-test.guardian]\nenabled = false\n",
        YieldGate::AskDrive =>
            "[global]\nuncovered = \"allow\"\nask = [\"kj drive\"]\n[rc.yield-test.guardian]\nenabled = false\n",
    };
    kernel.vfs().write_all(std::path::Path::new("/config/kernel/gate.toml"), policy.as_bytes()).await.unwrap();
    let player = PrincipalId::new();
    let ctx = register_rooted_context(&dispatcher, Some("yield-test"), player);
    perform_with_rc_dir(&dispatcher, ctx, "yield-test");
    for event in &mut first {
        let StreamEvent::ToolUse { input, .. } = event else { continue };
        let Some(command) = input["command"].as_str() else { continue };
        if !command.contains("--wake-on") { continue; }
        {
            let db = kernel.kernel_db().lock();
            if db.actor_instance(ctx).unwrap().is_none() { db.start_actor_instance(ctx).unwrap(); }
        }
        if command.contains("snapshot-fixture") {
            // The wake checks the durable binding, not the broker's test-only cache.
            broker.set_db(kernel.kernel_db().clone()).await;
            let caller = crate::KjCaller::new(crate::invocation::Invocation::new(player, Some(ctx), kaijutsu_types::SessionId::new()));
            let result = dispatcher.dispatch(&crate::kj::test_helpers::argv(&["wait", "--on", "@replies", "--timeout", "0"]), &caller).await;
            let crate::KjResult::Ok { data: Some(data), .. } = result else { panic!("reply snapshot failed: {result:?}") };
            input["command"] = command.replace("snapshot-fixture", data["cursor"].as_str().unwrap()).into();
        }
    }
    if gate == YieldGate::Hook {
        use crate::mcp::{AskSpec, GlobPattern, HookAction, HookEntry, HookId};
        broker.hooks().write().await.pre_call.entries.push(HookEntry {
            id: HookId("yield-review".into()), match_instance: Some(GlobPattern("builtin.shell".into())),
            match_tool: Some(GlobPattern("shell".into())), match_context: Some(ctx), match_principal: None,
            action: HookAction::Ask(AskSpec { description: Some("Review this shell call".into()) }),
            priority: 0, kaish_script_id: None,
        });
    }
    // A yield the policy decides is judged by what the shell call answers.
    if matches!(gate, YieldGate::Ask | YieldGate::Hook | YieldGate::DenyControl) {
        use crate::kj::gate_policy::{load_config, performer_of};
        let config = load_config(kernel.vfs(), kernel.kernel_db()).await.unwrap();
        let performer = performer_of(&kernel.kernel_db().lock(), Some(ctx)).unwrap().unwrap();
        assert!(!config.allows_uncovered(Some(&performer)));
        assert!(config.guardian_for(Some(&performer)).is_none());
    }
    install_rc_script_file(&dispatcher, "/config/rc/yield-test/done/00-record.kai",
        r#"kj block create --role system --kind text --content-type text/markdown --content "report:$KJ_DONE_STATUS:$KJ_DONE_FEEDBACK""#).await;
    let documents = kernel.blocks().clone();
    documents.create_document(ctx, DocumentKind::Conversation, None).unwrap();
    let mut binding = ContextToolBinding::new();
    binding.grant(Capability::Facade("shell".into()));
    if gate == YieldGate::AskDrive { binding.grant(Capability::Drive); }
    if grant_done {
        binding.grant(Capability::Tool { instance: InstanceId::new(BuiltinTurnServer::INSTANCE), tool: DONE_TOOL.into() });
    }
    broker.set_binding(ctx, binding).await.unwrap();
    let direct_done = matches!(first.first(), Some(StreamEvent::ToolUse { name, .. }) if name == DONE_TOOL);
    let tools: Vec<_> = kernel.list_tool_defs_via_broker(ctx, player).await.unwrap().into_iter()
        .filter(|(name, _, _)| name == if direct_done { DONE_TOOL } else { ShellServer::TOOL })
        .map(|(name, input_schema, description)| ToolDefinition { name, input_schema, description: description.unwrap_or_default() })
        .collect();
    assert_eq!(tools.len(), 1, "only the requested entry point is offered");
    let command = match first.first() {
        Some(StreamEvent::ToolUse { input, .. }) => input["command"].as_str().map(str::to_owned),
        _ => None,
    };
    let (mock, sent) = MockClient::new("unexpected extra inference")
        .with_scripted_stream(vec![first, text_reply("still usable")]).recording_sent_messages();
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let after = documents.insert_block_as(ctx, None, None, Role::User, BlockKind::Text,
        "review this", Status::Done, ContentType::Plain, Some(player)).unwrap();
    documents.set_summary(ctx, &after, "review this".into()).unwrap();
    let interrupt = ContextInterruptState::new();
    let lease = kernel.turns().begin_with_interrupt(ctx, interrupt.clone());
    let call = crate::mcp::CallContext::new(player, ctx, kaijutsu_types::SessionId::new(), kernel.id())
        .with_actor(player, Some(test_reviewer_principal()));
    let now = kaijutsu_types::now_millis() as i64;
    let epoch = kernel.kernel_db().lock().begin_continuation(ctx, now).unwrap().epoch;
    // A second explicit drive may open its epoch before this turn gets the mailbox.
    let newer = superseded.then(|| kernel.kernel_db().lock().begin_continuation(ctx, now).unwrap().epoch);
    let mut params = TurnParams::for_test(&kernel, Provider::Mock(mock), ctx, after, player);
    params.tools = tools;
    params.tool_ctx = call;
    params.interrupt = interrupt;
    params.origin = origin;
    params.continuation_epoch = Some(epoch);
    let turn = process_llm_stream(params, lease);
    if gate == YieldGate::NarrowAllowOrdinary {
        // The turn waits on its ask, so stop at the ask and drop the turn.
        let asks = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut turn = Box::pin(turn);
            loop {
                tokio::select! {
                    _ = &mut turn => {
                        let results: Vec<_> = documents.block_snapshots(ctx).unwrap().into_iter()
                            .filter(|b| b.kind == BlockKind::ToolResult).map(|b| b.content).collect();
                        panic!("{command:?} finished without an ask: {results:?}");
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(5)) => {
                        let asks = kernel.kernel_db().lock().list_unresolved_asks().unwrap();
                        if !asks.is_empty() { break asks; }
                    }
                }
            }
        }).await.expect("no ask for an uncovered command");
        assert_eq!(asks.len(), 1, "{asks:?}");
        assert!(command.is_some() && asks[0].exec_source == command, "{asks:?}");
        assert_eq!(sent.lock().len(), expected_requests, "wrong number of model requests");
        return (documents.block_snapshots(ctx).unwrap(), kernel, ctx);
    }
    let finished = tokio::time::timeout(std::time::Duration::from_secs(10), turn).await;
    if gate == YieldGate::NarrowAllow && expected_requests == 1 && finished.is_ok() {
        let blocks = documents.block_snapshots(ctx).unwrap();
        let result = blocks.iter().find(|b| b.kind == BlockKind::ToolResult).expect("yield result");
        assert!(!result.is_error, "the explicit allow did not cover {command:?}: {}", result.content);
    }
    if gate == YieldGate::DenyControl {
        assert!(finished.is_ok(), "ordinary denial parked the turn");
        let blocks = documents.block_snapshots(ctx).unwrap();
        let result = blocks.iter().find(|b| b.kind == BlockKind::ToolResult).expect("ordinary shell result");
        assert!(result.is_error && result.status != Status::Waiting
            && result.content.contains("denied by the gate policy")
            && result.content.contains("global config denies echo"), "{result:?}");
    }
    if gate != YieldGate::Allow {
        assert!(kernel.shell_operations().list_for_context(ctx).unwrap().is_empty(), "unexpected shell receipt");
        let db = kernel.kernel_db().lock();
        let unresolved = db.list_unresolved_asks().unwrap();
        assert!(unresolved.is_empty(), "turn parked on an ask: {unresolved:?}");
        let history = approval_ledger::ask::list_history(db.conn_for_ledger(), 10).unwrap();
        if gate == YieldGate::AskDrive {
            // Only the literal yield was gated. The separate drive check never opened an ask.
            assert!(history.iter().all(|row| row.status.is_allowed() && row.auto_reason.is_some()
                && row.exec_source.as_deref().is_some_and(|source| source.starts_with("kj yield --wake-on"))), "{history:?}");
            assert!(db.undelivered_answers().unwrap().is_empty());
        } else if matches!(gate, YieldGate::NarrowAllow | YieldGate::Hook) && expected_requests == 1 {
            // The gate may record its own allow; nobody was asked for it.
            assert!(history.iter().all(|row| row.status.is_allowed() && row.decided_by.is_none()), "{history:?}");
        } else if matches!(gate, YieldGate::DenyControl | YieldGate::DenyYield) {
            // Broker PreCall denies a configured key before the shell gate can create an ask.
            assert!(history.is_empty(), "PreCall denial reached the executable gate: {history:?}");
        } else {
            assert!(history.iter().all(|row| row.exec_source.is_none()), "yield became executable: {history:?}");
        }
    }
    finished.expect("yield turn stalled");
    assert_eq!(sent.lock().len(), expected_requests, "wrong number of model requests with {gate:?}: {:?}",
        documents.block_snapshots(ctx).unwrap().iter().filter(|b| b.kind == BlockKind::ToolResult)
            .map(|b| b.content.as_str()).collect::<Vec<_>>());
    assert_eq!(kernel.kernel_db().lock().continuation_epoch(ctx).unwrap(),
        newer.or_else(|| (expected_requests > 1).then_some(epoch)));
    assert!(matches!(completed.try_recv().unwrap().payload,
        TurnFlow::Completed { reason: TurnStopReason::EndTurn, .. }));
    assert!(completed.try_recv().is_none());

    let runs = || approval_ledger::rc_runs::list_runs(kernel.kernel_db().lock().conn_for_ledger()).unwrap()
        .into_iter().filter(|run| run.context_id == ctx.as_bytes() && run.verb == "done").collect::<Vec<_>>();
    if expected_report.is_some() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !runs().iter().any(|run| run.outcome.is_some()) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }).await.expect("done lifecycle did not settle");
    }
    // Join any queued lifecycle before asserting that none ran.
    kernel.shutdown_runtime_worker().await.unwrap();
    assert_eq!(runs().len(), usize::from(expected_report.is_some()));
    let blocks = documents.block_snapshots(ctx).unwrap();
    let reports: Vec<_> = blocks.iter().filter(|b| b.kind == BlockKind::Text && b.content.starts_with("report:"))
        .map(|b| b.content.as_str()).collect();
    assert_eq!(reports, expected_report.into_iter().collect::<Vec<_>>());
    assert_eq!(blocks.iter().any(|b| b.content == "still usable"), expected_requests == 2);
    (blocks, kernel, ctx)
}

async fn rejected_yield_under_ask(grant_done: bool, commands: &[&str], gate: YieldGate) {
    tokio::task::LocalSet::new().run_until(async {
        let blocks = yield_turn_in_epoch(TurnOrigin::Interactive, grant_done, yield_shell_batch(commands),
            2, None, false, gate).await;
        let results: Vec<_> = blocks.iter().filter(|b| b.kind == BlockKind::ToolResult).collect();
        assert_eq!(results.len(), commands.len(), "{results:?}");
        assert!(results.iter().all(|b| b.is_error && b.status != Status::Waiting), "{results:?}");
        if !grant_done {
            assert!(results[0].content.contains("builtin.turn:done"), "{results:?}");
        }
    }).await;
}

#[tokio::test]
async fn yield_without_done_authority_never_opens_an_executable_ask() {
    rejected_yield_under_ask(false, &["kj yield --blocked --feedback denied"], YieldGate::Ask).await;
}

#[tokio::test]
async fn invalid_yield_never_opens_an_executable_ask() {
    rejected_yield_under_ask(true, &["kj yield --inert --reason x --done --feedback invalid"], YieldGate::Ask).await;
}

#[tokio::test]
async fn mixed_batch_yield_never_opens_an_executable_ask() {
    rejected_yield_under_ask(true, &["kj yield --done --feedback mixed", "kj yield --inert --reason wait"],
        YieldGate::Ask).await;
}

#[tokio::test]
async fn an_ask_key_on_yield_refuses_it_and_opens_no_ask() {
    for command in ["kj yield --inert --reason wait", "kj yield --done --feedback reviewed"] {
        rejected_yield_under_ask(true, &[command], YieldGate::AskYield).await;
    }
}

#[tokio::test]
async fn a_hook_that_asks_about_the_shell_does_not_hold_a_yield() {
    tokio::task::LocalSet::new().run_until(async {
        yield_turn_in_epoch(TurnOrigin::Interactive, false, yield_shell_batch(&["kj yield --inert --reason wait"]), 1,
            None, false, YieldGate::Hook).await;
    }).await;
}

#[tokio::test]
async fn yield_gate_preserves_ordinary_shell_denial() {
    rejected_yield_under_ask(true, &["echo ordinary"], YieldGate::DenyControl).await;
}

/// Programs that contain `kj yield` but are not one standalone yield. The last
/// holds only allowed commands, so an ask for another command cannot stop it.
const COMPOSED_YIELDS: [&str; 3] = [
    "kj yield --inert --reason wait; echo ordinary",
    "echo ordinary; kj yield --inert --reason wait",
    "kj yield --inert --reason wait; kj yield --inert --reason wait",
];

async fn composed_yield_is_rejected(gate: YieldGate) {
    tokio::task::LocalSet::new().run_until(async {
        for command in COMPOSED_YIELDS {
            let blocks = yield_turn_in_epoch(TurnOrigin::Interactive, true, yield_shell_batch(&[command]),
                2, None, false, gate).await;
            let results: Vec<_> = blocks.iter().filter(|b| b.kind == BlockKind::ToolResult).collect();
            let [result] = results.as_slice() else { panic!("{command}: {results:?}") };
            // A policy file that does not load also refuses the call.
            assert!(!result.content.contains("is not a valid gate policy file"), "{command}: {}", result.content);
            assert!(result.is_error && result.status != Status::Waiting, "{command}: {result:?}");
            assert!(result.content.contains("kj yield"), "the refusal must name the command: {}", result.content);
        }
    }).await;
}

#[tokio::test]
async fn a_yield_with_no_key_ends_the_turn_in_one_inference() {
    tokio::task::LocalSet::new().run_until(async {
        for origin in [TurnOrigin::Autonomous, TurnOrigin::Interactive] {
            yield_turn_in_epoch(origin, false, yield_shell_batch(&["kj yield --inert --reason wait"]), 1,
                None, false, YieldGate::NarrowAllow).await;
        }
        yield_turn_in_epoch(TurnOrigin::Autonomous, true, yield_shell_batch(&["kj yield --done --feedback checked"]), 1,
            Some("report:done:checked"), false, YieldGate::NarrowAllow).await;
    }).await;
}

#[tokio::test]
async fn a_yield_with_no_key_leaves_other_commands_asking() {
    tokio::task::LocalSet::new().run_until(async {
        for command in ["echo ordinary", "kj fork --name other"] {
            yield_turn_in_epoch(TurnOrigin::Interactive, true, yield_shell_batch(&[command]), 1,
                None, false, YieldGate::NarrowAllowOrdinary).await;
        }
    }).await;
}

#[tokio::test]
async fn a_composed_program_with_a_yield_never_opens_an_executable_ask() {
    composed_yield_is_rejected(YieldGate::NarrowAllow).await;
}

#[tokio::test]
async fn explicit_yield_deny_wins_over_an_uncovered_allow() {
    tokio::task::LocalSet::new().run_until(async {
        // An autonomous turn that ends on text reports `ended`; a report from
        // the denied yield would read `done`.
        for (origin, command, report) in [
            (TurnOrigin::Interactive, "kj yield --inert --reason wait", None),
            (TurnOrigin::Autonomous, "kj yield --done --feedback denied", Some("report:ended:")),
        ] {
            let blocks = yield_turn_in_epoch(origin, true, yield_shell_batch(&[command]), 2, report, false,
                YieldGate::DenyYield).await;
            let result = blocks.iter().find(|b| b.kind == BlockKind::ToolResult).expect("denied yield result");
            assert!(result.is_error && result.status != Status::Waiting
                && result.content.contains("denied by the gate policy")
                && result.content.contains("global config denies kj yield"), "{command}: {result:?}");
        }
    }).await;
}

#[tokio::test]
async fn yield_from_a_superseded_epoch_cannot_commit_a_report_or_go_inert() {
    tokio::task::LocalSet::new().run_until(async {
        for command in ["kj yield --done --feedback stale", "kj yield --inert --reason stale"] {
            yield_turn_in_epoch(TurnOrigin::Autonomous, true, yield_shell_batch(&[command]), 2,
                Some("report:ended:"), true, YieldGate::Allow).await;
        }
    }).await;
}

#[tokio::test]
async fn yield_inert_ends_once_without_an_autonomous_ended_report() {
    tokio::task::LocalSet::new().run_until(async {
        // The same shell-only roster normally reports `ended` on a text reply.
        yield_turn(TurnOrigin::Autonomous, false, yield_shell_batch(&["echo ordinary"]), 2, Some("report:ended:")).await;
        for origin in [TurnOrigin::Autonomous, TurnOrigin::Interactive] {
            let blocks = yield_turn(origin, false, yield_shell_batch(&["kj yield --inert --reason 'need input'"]), 1, None).await;
            assert!(blocks.iter().any(|b| b.kind == BlockKind::ToolResult && !b.is_error));
        }
    }).await;
}

#[tokio::test]
async fn yield_reports_match_done_status_and_conditional_delivery_in_one_inference() {
    tokio::task::LocalSet::new().run_until(async {
        for (flag, status) in [("done", "done"), ("blocked", "blocked"), ("gave-up", "gave_up"), ("refused", "refused")] {
            let command = format!("kj yield --{flag} --feedback '  checked  '");
            let mut direct = done_call("direct");
            let StreamEvent::ToolUse { input, .. } = &mut direct[0] else { unreachable!() };
            *input = serde_json::json!({"status": status, "feedback": "  checked  "});
            let expected = format!("report:{status}:checked");
            for batch in [direct, yield_shell_batch(&[&command])] {
                yield_turn(TurnOrigin::Autonomous, true, batch, 1, Some(&expected)).await;
            }
        }
        yield_turn(TurnOrigin::Interactive, true, yield_shell_batch(&["kj yield --done --feedback checked"]), 1, None).await;
    }).await;
}

#[tokio::test]
async fn yield_mixed_spoofed_denied_and_invalid_calls_leave_the_turn_usable() {
    tokio::task::LocalSet::new().run_until(async {
        for (grant_done, commands, rejected) in [
            (true, vec!["kj yield --done --feedback mixed", "echo sibling"], true),
            (true, vec!["echo 'kj yield --done --feedback forged'"], false),
            (false, vec!["kj yield --blocked --feedback denied"], true),
            (true, vec!["kj yield --inert --reason x --done --feedback invalid"], true),
            (true, vec!["kj yield --help"], false),
        ] {
            let blocks = yield_turn(TurnOrigin::Interactive, grant_done, yield_shell_batch(&commands), 2, None).await;
            let result = blocks.iter().find(|b| b.kind == BlockKind::ToolResult).unwrap();
            assert_eq!(result.is_error, rejected, "{commands:?}: {result:?}");
            if !grant_done {
                assert!(result.content.contains("builtin.turn:done"), "{result:?}");
            } else if commands[0].starts_with("echo ") {
                assert!(result.content.contains("kj yield --done --feedback forged"), "{result:?}");
            } else if commands[0] == "kj yield --help" {
                assert!(result.content.contains("--inert") && result.content.contains("--feedback"), "{result:?}");
            }
        }
    }).await;
}

// An unsupported flag can fail before reaching the gate. Check the caller's
// next inference and the absence of effects, not which layer refused it.
// These controls do not prove a successful registration is atomic.
#[tokio::test]
async fn refused_wake_requests_leave_the_turn_usable_without_side_effects() {
    tokio::task::LocalSet::new().run_until(async {
        // Normal yield-permitted gate: refusal here must come from the
        // request itself, not from a blanket ask policy.
        let prohibited = [
            "kj yield --wake-on '@actors' --expires 2h --inert --reason wait",
            "kj yield --wake-on '@actors' --expires 2h --done --feedback checked",
            "kj yield --wake-on '@actors'",
            "kj yield --wake-on '@actors' --since not-a-cursor --expires 2h",
            // The binding grants shell and builtin.turn:done, not a separate
            // wake authority; a wake can spend inference and needs one.
            "kj yield --wake-on '@actors' --expires 2h",
            // A recurring budget and long window need their own authorization.
            "kj yield --wake-on '@actors' --expires 8h --max-wakes 6",
        ];
        for command in prohibited {
            let (blocks, kernel, ctx) = yield_turn_with_evidence(TurnOrigin::Interactive, true,
                yield_shell_batch(&[command]), 2, None, false, YieldGate::Allow).await;
            assert_refused_wake_is_quiet(&kernel, ctx, &blocks, command, "allow");
        }
        // An ask policy must not turn the refusal into an executable ask.
        let command = "kj yield --wake-on '@actors' --expires 2h";
        let (blocks, kernel, ctx) = yield_turn_with_evidence(TurnOrigin::Interactive, true,
            yield_shell_batch(&[command]), 2, None, false, YieldGate::AskYield).await;
        assert_refused_wake_is_quiet(&kernel, ctx, &blocks, command, "ask");
    }).await;
}

fn assert_refused_wake_is_quiet(
    kernel: &Kernel, ctx: ContextId, blocks: &[kaijutsu_types::BlockSnapshot],
    command: &str, gate: &str,
) {
    let results: Vec<_> = blocks.iter().filter(|b| b.kind == BlockKind::ToolResult).collect();
    let [result] = results.as_slice() else { panic!("{command} under {gate}: {results:?}") };
    assert!(result.is_error && result.status != Status::Waiting,
        "{command} under {gate}: a refused wake must not wait or succeed: {result:?}");
    assert!(result.content.contains("kj yield"),
        "{command} under {gate}: the refusal must name the command: {}", result.content);
    assert!(blocks.iter().any(|b| b.content == "still usable"),
        "{command} under {gate}: the later sentinel was not delivered");
    assert!(!blocks.iter().any(|b| b.kind == BlockKind::Text && b.content.starts_with("report:")),
        "{command} under {gate}: the wake request staged a report: {blocks:?}");
    let user_prompts: Vec<_> = blocks.iter()
        .filter(|b| b.kind == BlockKind::Text && b.role == Role::User)
        .map(|b| b.content.as_str()).collect();
    assert_eq!(user_prompts, ["review this"],
        "{command} under {gate}: the wake request wrote a prompt: {blocks:?}");
    assert!(!blocks.iter().any(|b| b.kind == BlockKind::Notification),
        "{command} under {gate}: the wake request wrote a notice: {blocks:?}");
    let (unresolved, history, epoch) = {
        let db = kernel.kernel_db().lock();
        (db.list_unresolved_asks().unwrap(),
         approval_ledger::ask::list_history(db.conn_for_ledger(), 10).unwrap(),
         db.continuation_epoch(ctx).unwrap())
    };
    assert!(unresolved.is_empty(), "{command} under {gate}: opened an ask: {unresolved:?}");
    assert!(history.is_empty(), "{command} under {gate}: recorded an approval: {history:?}");
    assert!(kernel.shell_operations().list_for_context(ctx).unwrap().is_empty(),
        "{command} under {gate}: recorded a shell receipt");
    assert!(epoch.is_some(), "{command} under {gate}: closed the continuation chain");
}

/// An autonomous turn in a context offered `done`, as `kj drive` starts one.
async fn turn_offering_done(name: &str, script: Vec<Vec<crate::llm::StreamEvent>>)
    -> (TurnStopReason, Vec<kaijutsu_types::BlockSnapshot>)
{
    turn_offering_done_from(TurnOrigin::Autonomous, name, script).await
}

async fn turn_offering_done_from(origin: TurnOrigin, name: &str, script: Vec<Vec<crate::llm::StreamEvent>>)
    -> (TurnStopReason, Vec<kaijutsu_types::BlockSnapshot>)
{
    turn_offering_done_in(crate::KernelMode::Interactive, origin, name, script).await
}

async fn turn_offering_done_in(mode: crate::KernelMode, origin: TurnOrigin, name: &str,
    script: Vec<Vec<crate::llm::StreamEvent>>) -> (TurnStopReason, Vec<kaijutsu_types::BlockSnapshot>)
{
    let kernel = Arc::new(Kernel::new_ephemeral(name).await.with_mode(mode));
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let (documents, ctx, _player) = drive_turn_offering(origin, kernel.clone(),
        Provider::Mock(MockClient::new("unused").with_scripted_stream(script)), |_| {}, 0, vec![done_tool()], vec![]).await;
    let reason = match completed.try_recv().expect("the turn completes once").payload {
        TurnFlow::Completed { reason, .. } => reason,
        other => panic!("expected Completed, got {other:?}"),
    };
    (reason, documents.block_snapshots(ctx).unwrap())
}

fn nudges(blocks: &[kaijutsu_types::BlockSnapshot]) -> usize {
    blocks.iter().filter(|b| b.kind == BlockKind::Notification && b.content.contains("call `done`")).count()
}

/// A context offered `done` ends its turn by calling it: the call's batch
/// settles and no further inference runs.
#[tokio::test]
async fn done_ends_the_turn_after_its_batch() {
    tokio::task::LocalSet::new().run_until(async {
        let (reason, blocks) = turn_offering_done("done-ends",
            vec![done_call("call_done"), text_reply("SHOULD NOT RUN")]).await;
        assert_eq!(reason, TurnStopReason::EndTurn);
        let result = blocks.iter().find(|b| b.kind == BlockKind::ToolResult).expect("done has a result");
        assert!(!result.is_error, "done succeeded: {}", result.content);
        assert!(!blocks.iter().any(|b| b.content.contains("SHOULD NOT RUN")), "no inference after done");
        assert_eq!(nudges(&blocks), 0);
    }).await;
}

/// Text with no tool call does not end an autonomous turn that was
/// offered `done`. The kernel asks for a tool call or `done`, and a model that
/// then calls it ends there.
#[tokio::test]
async fn text_without_done_is_nudged_and_done_then_ends_the_turn() {
    tokio::task::LocalSet::new().run_until(async {
        let (reason, blocks) = turn_offering_done("done-nudge",
            vec![text_reply("Next I'll run the tests."), done_call("call_done"), text_reply("SHOULD NOT RUN")]).await;
        assert_eq!(reason, TurnStopReason::EndTurn);
        assert_eq!(nudges(&blocks), 1, "one text-only reply, one nudge");
        let nudge = blocks.iter().find(|b| b.kind == BlockKind::Notification).unwrap();
        assert_eq!(nudge.role, Role::System, "a kernel fact, not model text");
        assert!(!blocks.iter().any(|b| b.content.contains("SHOULD NOT RUN")));
    }).await;
}

/// In the `SystemMessagesTool` form the nudge is a `get_system_messages`
/// call joined to the text-only reply and a result holding the notice, as
/// the request sends it and as the next turn rehydrates it. The log keeps
/// the notice as a kernel instruction; only the rendering is a call.
#[tokio::test]
async fn the_nudge_in_the_tool_form_is_a_get_system_messages_call() {
    tokio::task::LocalSet::new().run_until(async {
        let kernel = Arc::new(Kernel::new_ephemeral("nudge-tool-form").await);
        let system_messages = ToolDefinition { name: SYSTEM_MESSAGES_TOOL.into(),
            description: "runtime messages".into(), input_schema: serde_json::json!({"type": "object", "properties": {}}) };
        let (mock, sent) = MockClient::new("unused")
            .with_scripted_stream(vec![text_reply("Next I'll run the tests."), done_call("call_done")])
            .recording_sent_messages();
        let (documents, ctx, _player) = drive_turn_offering(TurnOrigin::Autonomous, kernel.clone(),
            Provider::Mock(mock), |_| {}, 0, vec![done_tool(), system_messages], vec![]).await;
        let sent = sent.lock();
        assert_eq!(sent.len(), 2, "the nudge continued the turn once");
        let request = serde_json::to_value(&sent[1]).unwrap();
        let n = sent[1].len();
        let LlmMessage { role: crate::LlmRole::Assistant, content: crate::llm::MessageContent::Blocks(reply), .. } = &sent[1][n - 2] else {
            panic!("the call joins the reply: {request}");
        };
        assert!(matches!(&reply[..], [crate::llm::ContentBlock::Text { text }, crate::llm::ContentBlock::ToolUse { name, input, .. }]
            if text == "Next I'll run the tests." && name == SYSTEM_MESSAGES_TOOL && *input == serde_json::json!({})), "{request}");
        let LlmMessage { role: crate::LlmRole::User, content: crate::llm::MessageContent::Blocks(result), .. } = &sent[1][n - 1] else {
            panic!("a result answers the call: {request}");
        };
        let [crate::llm::ContentBlock::ToolResult { content, is_error: false, .. }] = &result[..] else { panic!("{request}") };
        let body: serde_json::Value = serde_json::from_str(content).unwrap();
        assert_eq!(body["messages"][0]["from"], "kaijutsu", "{content}");
        assert!(body["messages"][0]["text"].as_str().unwrap().starts_with("You replied without a tool call"), "{content}");
        assert!(!content.contains(": "), "compact JSON: {content}");

        let blocks = documents.block_snapshots(ctx).unwrap();
        assert!(blocks.iter().any(crate::llm::hydrate::is_kernel_instruction), "the notice is a kernel instruction");
        assert!(!blocks.iter().any(|b| b.tool_name.as_deref() == Some(SYSTEM_MESSAGES_TOOL)), "no call in the log");
        let rehydrated = crate::llm::hydrate_in_form(&blocks, InstructionForm::SystemMessagesTool);
        assert_eq!(serde_json::to_value(&rehydrated[..n]).unwrap(), request, "live and rehydrated differ");
    }).await;
}

/// A turn a person prompted ends on a text-only reply even when `done` is
/// offered: the person reads the reply and answers it. `done` still ends
/// such a turn when the model calls it.
#[tokio::test]
async fn an_interactive_turn_ends_on_text_without_a_nudge() {
    tokio::task::LocalSet::new().run_until(async {
        let (reason, blocks) = turn_offering_done_from(TurnOrigin::Interactive, "done-interactive",
            vec![text_reply("Which branch should I use?"), text_reply("SHOULD NOT RUN")]).await;
        assert_eq!(reason, TurnStopReason::EndTurn);
        assert_eq!(nudges(&blocks), 0, "no nudge on a prompted turn");
        assert!(!blocks.iter().any(|b| b.content.contains("SHOULD NOT RUN")), "the text reply ended the turn");

        let (reason, blocks) = turn_offering_done_from(TurnOrigin::Interactive, "done-interactive-call",
            vec![done_call("call_done"), text_reply("SHOULD NOT RUN")]).await;
        assert_eq!(reason, TurnStopReason::EndTurn);
        assert!(!blocks.iter().any(|b| b.content.contains("SHOULD NOT RUN")), "done ended the turn");
    }).await;
}

/// A headless kernel asks for `done` in a prompted turn too: nobody
/// answers a text-only reply, so it is narration, not an ending.
#[tokio::test]
async fn a_headless_kernel_nudges_a_prompted_turn() {
    tokio::task::LocalSet::new().run_until(async {
        let (reason, blocks) = turn_offering_done_in(crate::KernelMode::Headless, TurnOrigin::Interactive,
            "done-headless", vec![text_reply("Next I'll run the tests."), done_call("call_done"),
                text_reply("SHOULD NOT RUN")]).await;
        assert_eq!(reason, TurnStopReason::EndTurn);
        assert_eq!(nudges(&blocks), 1, "one text-only reply, one nudge");
        assert!(!blocks.iter().any(|b| b.content.contains("SHOULD NOT RUN")), "done ended the turn");
    }).await;
}

/// A `done` in a batch where another call failed does not end the turn:
/// the model reads the failure before it can finish.
#[tokio::test]
async fn done_beside_a_failed_call_does_not_end_the_turn() {
    tokio::task::LocalSet::new().run_until(async {
        let batch = vec![
            crate::llm::StreamEvent::ToolUse { id: "c1".into(), name: "missing_tool".into(), input: serde_json::json!({}), signature: None },
            crate::llm::StreamEvent::ToolUse { id: "c2".into(), name: "done".into(),
                input: serde_json::json!({"status": "done", "feedback": "all good"}), signature: None },
            crate::llm::StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(1), output_tokens: Some(1), extra: None },
        ];
        let (reason, blocks) = turn_offering_done("done-beside-failure",
            vec![batch, text_reply("the other call failed; looking"), done_call("c3")]).await;
        assert_eq!(reason, TurnStopReason::EndTurn);
        assert!(blocks.iter().any(|b| b.content.contains("the other call failed; looking")),
            "the turn continued past the batch with a failed call");
        assert_eq!(nudges(&blocks), 1, "the text-only reply after it was nudged, then done ended the turn");
    }).await;
}

/// The nudge is bounded: after `MAX_DONE_NUDGES` the next text-only reply
/// ends the turn, so a model that never calls `done` cannot spin.
#[tokio::test]
async fn done_nudges_are_bounded() {
    tokio::task::LocalSet::new().run_until(async {
        let script = (0..=MAX_DONE_NUDGES + 1).map(|n| text_reply(&format!("reply {n}"))).collect();
        let (reason, blocks) = turn_offering_done("done-bounded", script).await;
        assert_eq!(reason, TurnStopReason::EndTurn);
        assert_eq!(nudges(&blocks), MAX_DONE_NUDGES as usize);
        assert!(blocks.iter().any(|b| b.content.contains(&format!("reply {MAX_DONE_NUDGES}"))), "the final reply ran");
        assert!(!blocks.iter().any(|b| b.content.contains(&format!("reply {}", MAX_DONE_NUDGES + 1))),
            "the turn ended at the reply after the last nudge");
    }).await;
}

/// A relative path and its absolute spelling name one file; only the file
/// tools' writes are keyed.
#[test]
fn written_file_keys_file_tool_writes_by_absolute_path() {
    let cwd = std::path::Path::new("/app");
    let rel = serde_json::json!({"path": "x.c"});
    let abs = serde_json::json!({"path": "/app/x.c"});
    assert_eq!(written_file("edit", &rel, Some(cwd)), written_file("write", &abs, Some(cwd)));
    assert_eq!(written_file("read", &abs, Some(cwd)), None);
    assert_eq!(written_file("edit", &serde_json::json!({}), Some(cwd)), None);
}

/// `./x.c` and `x.c` name the same file, so a `.` segment must not make
/// two writes to one path run side by side.
#[test]
fn written_file_keys_a_dot_segment_with_its_plain_spelling() {
    let cwd = std::path::Path::new("/app");
    let plain = serde_json::json!({"path": "sub/x.c"});
    let dotted = serde_json::json!({"path": "./sub/x.c"});
    let abs_dotted = serde_json::json!({"path": "/app/./sub/x.c"});
    assert_eq!(written_file("edit", &dotted, Some(cwd)), written_file("edit", &plain, Some(cwd)));
    assert_eq!(written_file("edit", &abs_dotted, Some(cwd)), written_file("edit", &plain, Some(cwd)));
}

/// An `edit` tool that records when each call starts and ends.
struct RecordingFileServer {
    id: crate::mcp::InstanceId,
    log: Arc<parking_lot::Mutex<Vec<String>>>,
    notif_tx: tokio::sync::broadcast::Sender<crate::mcp::server_like::ServerNotification>,
}

#[async_trait::async_trait]
impl crate::mcp::server_like::McpServerLike for RecordingFileServer {
    fn instance_id(&self) -> &crate::mcp::InstanceId { &self.id }
    async fn list_tools(&self, _ctx: &crate::mcp::CallContext) -> crate::mcp::McpResult<Vec<crate::mcp::KernelTool>> {
        Ok(vec![crate::mcp::KernelTool { instance: self.id.clone(), name: "edit".into(), description: None,
            input_schema: serde_json::json!({"type": "object"}) }])
    }
    async fn call_tool(&self, params: crate::mcp::KernelCallParams, _ctx: &crate::mcp::CallContext,
        _cancel: tokio_util::sync::CancellationToken) -> crate::mcp::McpResult<crate::mcp::KernelToolResult>
    {
        let tag = params.arguments["tag"].as_str().unwrap().to_string();
        self.log.lock().push(format!("start {tag}"));
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        self.log.lock().push(format!("end {tag}"));
        Ok(crate::mcp::KernelToolResult::text("edited"))
    }
    fn notifications(&self) -> tokio::sync::broadcast::Receiver<crate::mcp::server_like::ServerNotification> {
        self.notif_tx.subscribe()
    }
}

/// Calls in one batch that write the same file run in call order: run
/// together, the second edit read a file the first was still changing.
/// Calls on other files still run alongside them.
#[tokio::test]
async fn same_file_edits_in_one_batch_run_in_call_order() {
    tokio::task::LocalSet::new().run_until(async {
        let kernel = Arc::new(Kernel::new_ephemeral("same-file-edits").await);
        let log = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let (notif_tx, _) = tokio::sync::broadcast::channel(1);
        let id = crate::mcp::InstanceId::new("rec.file");
        kernel.broker().register(Arc::new(RecordingFileServer { id: id.clone(), log: log.clone(), notif_tx }),
            crate::mcp::InstancePolicy::for_kernel(&kernel)).await.unwrap();
        let edit = |call: &str, path: &str, tag: &str| crate::llm::StreamEvent::ToolUse { id: call.into(), name: "edit".into(),
            input: serde_json::json!({"path": path, "tag": tag}), signature: None };
        let batch = vec![
            edit("c1", "/app/x.c", "x1"), edit("c2", "/app/x.c", "x2"), edit("c3", "/app/y.c", "y1"),
            crate::llm::StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(1), output_tokens: Some(1), extra: None },
        ];
        let tools = vec![ToolDefinition { name: "edit".into(), description: String::new(), input_schema: serde_json::json!({"type": "object"}) }];
        drive_turn_offering(TurnOrigin::Interactive, kernel, Provider::Mock(MockClient::new("unused")
            .with_scripted_stream(vec![batch, text_reply("edited both")])), |_| {}, 0, tools, vec![id]).await;
        let log = log.lock().clone();
        let at = |event: &str| log.iter().position(|e| e == event).unwrap_or_else(|| panic!("{event} missing: {log:?}"));
        assert!(at("end x1") < at("start x2"), "the second edit on x.c waits for the first: {log:?}");
        assert!(at("start y1") < at("end x1"), "an edit on another file runs alongside: {log:?}");
    }).await;
}

/// A second file backend also exposing `edit` qualifies the visible name
/// to `instance__edit`. The same-file ordering still applies: the binding
/// resolves the qualified name back to the real `edit` tool, so two writes
/// to one file on one backend serialize even though the model called them
/// by their qualified names.
#[tokio::test]
async fn same_file_edits_run_in_call_order_under_a_qualified_name() {
    tokio::task::LocalSet::new().run_until(async {
        let kernel = Arc::new(Kernel::new_ephemeral("qualified-edits").await);
        let log = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let mk = |name: &str| {
            let (notif_tx, _) = tokio::sync::broadcast::channel(1);
            let id = crate::mcp::InstanceId::new(name);
            let server = Arc::new(RecordingFileServer { id: id.clone(), log: log.clone(), notif_tx });
            (id, server)
        };
        let (id_a, a) = mk("rec.a");
        let (id_b, b) = mk("rec.b");
        kernel.broker().register(a, crate::mcp::InstancePolicy::for_kernel(&kernel)).await.unwrap();
        kernel.broker().register(b, crate::mcp::InstancePolicy::for_kernel(&kernel)).await.unwrap();
        // Both expose `edit`, so the roster qualifies each by instance.
        let edit = |call: &str, backend: &str, path: &str, tag: &str| crate::llm::StreamEvent::ToolUse {
            id: call.into(), name: format!("{backend}__edit"), input: serde_json::json!({"path": path, "tag": tag}), signature: None };
        let batch = vec![
            edit("c1", "rec_a", "/app/x.c", "x1"), edit("c2", "rec_a", "/app/x.c", "x2"),
            crate::llm::StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(1), output_tokens: Some(1), extra: None },
        ];
        drive_turn_offering(TurnOrigin::Interactive, kernel, Provider::Mock(MockClient::new("unused")
            .with_scripted_stream(vec![batch, text_reply("edited both")])), |_| {}, 0, vec![], vec![id_a.clone(), id_b.clone()]).await;
        let log = log.lock().clone();
        let at = |event: &str| log.iter().position(|e| e == event).unwrap_or_else(|| panic!("{event} missing: {log:?}"));
        assert!(at("end x1") < at("start x2"), "the qualified second edit on x.c waits for the first: {log:?}");
    }).await;
}

/// The turn future is bounded by `TURN_FUTURE_MAX_BYTES`, which
/// `drive_turn_offering` asserts on every turn it drives. One turn here
/// reports the measured size, so a failure names the bound to revisit.
#[tokio::test]
async fn a_turn_future_stays_small() {
    tokio::task::LocalSet::new().run_until(async {
        let kernel = Arc::new(Kernel::new_ephemeral("turn-size").await);
        drive_one_turn(TurnOrigin::Interactive, kernel).await;
    }).await;
}

/// A context not offered `done` keeps the ordinary ending: its first
/// text-only reply ends the turn with no nudge.
#[tokio::test]
async fn a_context_without_done_ends_on_text() {
    tokio::task::LocalSet::new().run_until(async {
        let kernel = Arc::new(Kernel::new_ephemeral("no-done").await);
        let (documents, ctx, _) = drive_turn_with(TurnOrigin::Interactive, kernel,
            Provider::Mock(MockClient::new("unused").with_scripted_stream(vec![text_reply("all set"), text_reply("SHOULD NOT RUN")])),
            |_| {}).await;
        let blocks = documents.block_snapshots(ctx).unwrap();
        assert_eq!(nudges(&blocks), 0);
        assert!(!blocks.iter().any(|b| b.content.contains("SHOULD NOT RUN")));
    }).await;
}

/// One truncated inference in the middle of a turn, exactly as the
/// benchmark recorded it: reasoning spent the whole output ceiling, the
/// provider stopped with `length`, and nothing had run yet. The turn must
/// carry on — a driven worker has nobody to say "continue" — and the model
/// must be told why its own output stops mid-thought.
#[tokio::test]
async fn output_ceiling_continues_the_turn_with_a_notice() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("ceiling-continue").await);
            let mut completed = kernel.turn_flows().subscribe("turn.completed");

            let truncated = vec![
                crate::llm::StreamEvent::TextStart,
                crate::llm::StreamEvent::TextDelta("X:1\nK:C\nCD".into()),
                crate::llm::StreamEvent::TextEnd,
                crate::llm::StreamEvent::Done {
                    stop_reason: Some("length".into()),
                    input_tokens: Some(10),
                    output_tokens: Some(1024),
                    extra: None,
                },
            ];
            let tool = vec![
                crate::llm::StreamEvent::ToolUse {
                    id: "call_after_notice".into(),
                    name: "nonexistent_tool".into(),
                    input: serde_json::json!({}),
                    signature: None,
                },
                crate::llm::StreamEvent::Done {
                    stop_reason: Some("tool_use".into()),
                    input_tokens: Some(20),
                    output_tokens: Some(5),
                    extra: None,
                },
            ];
            let finish = vec![
                crate::llm::StreamEvent::TextStart,
                crate::llm::StreamEvent::TextDelta("EFGA|".into()),
                crate::llm::StreamEvent::TextEnd,
                crate::llm::StreamEvent::Done {
                    stop_reason: Some("end_turn".into()),
                    input_tokens: Some(30),
                    output_tokens: Some(5),
                    extra: None,
                },
            ];

            let (documents, ctx, _player) = drive_turn_with(
                TurnOrigin::Interactive,
                kernel.clone(),
                Provider::Mock(
                    MockClient::new("unused")
                        .with_scripted_stream(vec![truncated, tool, finish]),
                ),
                |_| {},
            )
            .await;

            let msg = completed.try_recv().expect("the turn completes once");
            match msg.payload {
                TurnFlow::Completed {
                    context_id, reason, ..
                } => {
                    assert_eq!(context_id, ctx);
                    assert_eq!(
                        reason,
                        TurnStopReason::EndTurn,
                        "the turn ended where the model ended it, not at the ceiling"
                    );
                }
                other => panic!("expected Completed, got {other:?}"),
            }

            let blocks = documents.block_snapshots(ctx).unwrap();
            let notices: Vec<_> = blocks
                .iter()
                .filter(|b| b.kind == BlockKind::Notification)
                .collect();
            assert_eq!(notices.len(), 1, "one ceiling stop, one notice");
            assert_eq!(notices[0].role, Role::System, "a kernel fact, not model text");
            assert!(
                notices[0]
                    .content
                    .contains("stopped at the output limit of 1024 tokens"),
                "{}",
                notices[0].content
            );
            assert!(
                notices[0].content.contains("Continue from where you stopped"),
                "{}",
                notices[0].content
            );
            assert!(notices[0].content.contains("Use a tool only if"), "{}", notices[0].content);
            assert!(
                blocks.iter().any(|b| b.content.contains("EFGA|")),
                "the continuation's output is in the context"
            );
        })
        .await;
}

/// The continuation budget is bounded. A model that spends every ceiling on
/// reasoning would otherwise burn `max_tokens` per inference until the
/// iteration cap, so the turn gives up after
/// `MAX_OUTPUT_CEILING_CONTINUATIONS` notices and reports the provider's own
/// reason — a turn cut off at the output ceiling must not read as one the
/// model chose to end.
#[tokio::test]
async fn repeated_output_ceilings_end_the_turn_with_max_tokens() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("max-tokens").await);
            let mut completed = kernel.turn_flows().subscribe("turn.completed");

            let truncated = || {
                vec![
                    crate::llm::StreamEvent::TextStart,
                    crate::llm::StreamEvent::TextDelta("X:1\nK:C\nCD".into()),
                    crate::llm::StreamEvent::TextEnd,
                    crate::llm::StreamEvent::Done {
                        stop_reason: Some("max_tokens".into()),
                        input_tokens: Some(10),
                        output_tokens: Some(1024),
                        extra: None,
                    },
                ]
            };
            let script: Vec<_> = (0..MAX_OUTPUT_CEILING_CONTINUATIONS + 1)
                .map(|_| truncated())
                .collect();

            let (documents, ctx, _player) = drive_turn_with(
                TurnOrigin::Interactive,
                kernel.clone(),
                Provider::Mock(MockClient::new("unused").with_scripted_stream(script)),
                |_| {},
            )
            .await;

            let msg = completed.try_recv().expect("a truncated turn still completes");
            match msg.payload {
                TurnFlow::Completed {
                    context_id, reason, ..
                } => {
                    assert_eq!(context_id, ctx);
                    assert_eq!(reason, TurnStopReason::MaxTokens);
                }
                other => panic!("expected Completed, got {other:?}"),
            }

            let notices = documents
                .block_snapshots(ctx)
                .unwrap()
                .iter()
                .filter(|b| b.kind == BlockKind::Notification)
                .count();
            assert_eq!(
                notices, 3,
                "three notices, then the fourth ceiling stop ends the turn"
            );
        })
        .await;
}

/// A pending soft interrupt ends the turn at a ceiling stop, and leaves no
/// notice behind: a durable "continue from where you stopped" for an
/// inference that never ran would instruct the *next* turn instead. The
/// script holds one inference, so a continuation would also panic the mock.
#[tokio::test(start_paused = true)]
async fn an_interrupt_at_a_ceiling_stop_leaves_no_notice() {
    use std::time::Duration;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("ceiling-interrupt").await);
            let mut completed = kernel.turn_flows().subscribe("turn.completed");
            let events = vec![
                crate::llm::StreamEvent::TextStart,
                crate::llm::StreamEvent::TextDelta("half a plan".into()),
                crate::llm::StreamEvent::TextEnd,
                crate::llm::StreamEvent::Done {
                    stop_reason: Some("length".into()),
                    input_tokens: Some(10),
                    output_tokens: Some(1024),
                    extra: None,
                },
            ];
            let provider = Provider::Mock(
                MockClient::new("unused")
                    .with_scripted_stream(vec![events])
                    .with_event_delay(Duration::from_millis(10)),
            );
            let (documents, ctx, _player) = drive_turn_with(
                TurnOrigin::Interactive,
                kernel.clone(),
                provider,
                |interrupt| {
                    // Land the request while the first inference streams,
                    // after the loop's own soft-interrupt check has passed.
                    let interrupt = interrupt.clone();
                    tokio::task::spawn_local(async move {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        interrupt.soft();
                    });
                },
            )
            .await;

            match completed.try_recv().expect("the turn completes").payload {
                TurnFlow::Completed { reason, .. } => assert_eq!(
                    reason,
                    TurnStopReason::Cancelled { immediate: false },
                    "the interrupt names the ending it caused"
                ),
                other => panic!("expected Completed, got {other:?}"),
            }
            assert!(
                !documents
                    .block_snapshots(ctx)
                    .unwrap()
                    .iter()
                    .any(|b| b.kind == BlockKind::Notification && b.content.contains("output limit")),
                "no notice for an inference that never ran"
            );
        })
        .await;
}

/// What the provider is handed on the continuation, for each shape a
/// truncated response can take. A lone Reasoning block is not an assistant
/// turn and neither is an empty one; the hydrator drops both
/// (`llm/hydrate.rs`, `flush_assistant`), so sending either live would put
/// a message on the wire that no later hydration could reproduce — and
/// reasoning-only is the shape the benchmark actually produced.
#[tokio::test]
async fn the_continuation_request_carries_no_reasoning_only_or_empty_assistant() {
    use crate::llm::{MessageContent, Role as LlmRole};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let thinking = || {
                vec![
                    crate::llm::StreamEvent::ThinkingStart,
                    crate::llm::StreamEvent::ThinkingDelta("long reasoning".into()),
                    crate::llm::StreamEvent::ThinkingEnd {
                        signature: Some("signed".into()),
                    },
                ]
            };
            let text = || {
                vec![
                    crate::llm::StreamEvent::TextStart,
                    crate::llm::StreamEvent::TextDelta("half a plan".into()),
                    crate::llm::StreamEvent::TextEnd,
                ]
            };
            let cases: Vec<(&str, Vec<crate::llm::StreamEvent>, bool)> = vec![
                ("text only", text(), true),
                ("text and signed reasoning", [thinking(), text()].concat(), true),
                ("signed reasoning only", thinking(), false),
                ("nothing at all", Vec::new(), false),
            ];

            for (shape, prefix, expect_assistant) in cases {
                let kernel = Arc::new(Kernel::new_ephemeral("continuation-shape").await);
                let mut truncated = prefix;
                truncated.push(crate::llm::StreamEvent::Done {
                    stop_reason: Some("length".into()),
                    input_tokens: Some(10),
                    output_tokens: Some(1024),
                    extra: None,
                });
                let finish = vec![
                    crate::llm::StreamEvent::TextStart,
                    crate::llm::StreamEvent::TextDelta("finished".into()),
                    crate::llm::StreamEvent::TextEnd,
                    crate::llm::StreamEvent::Done {
                        stop_reason: Some("end_turn".into()),
                        input_tokens: Some(20),
                        output_tokens: Some(5),
                        extra: None,
                    },
                ];
                let (mock, sent) = MockClient::new("unused")
                    .with_scripted_stream(vec![truncated, finish])
                    .recording_sent_messages();
                let (documents, ctx, _player) = drive_turn_with(
                    TurnOrigin::Interactive,
                    kernel.clone(),
                    Provider::Mock(mock),
                    |_| {},
                )
                .await;

                let sent = sent.lock();
                assert_eq!(sent.len(), 2, "{shape}: the turn continued once");
                let request = &sent[1];
                for (index, message) in request.iter().enumerate() {
                    if message.role != LlmRole::Assistant {
                        continue;
                    }
                    match &message.content {
                        MessageContent::Text(text) => {
                            assert!(!text.trim().is_empty(), "{shape}: empty assistant text")
                        }
                        MessageContent::Blocks(blocks) => {
                            assert!(
                                !blocks.is_empty(),
                                "{shape}: assistant message {index} has no content"
                            );
                            assert!(
                                blocks.iter().any(|block| !matches!(
                                    block,
                                    crate::llm::ContentBlock::Reasoning { .. }
                                )),
                                "{shape}: assistant message {index} is reasoning only"
                            );
                            assert!(
                                !blocks.iter().any(|block| matches!(
                                    block,
                                    crate::llm::ContentBlock::Text { text } if text.trim().is_empty()
                                )),
                                "{shape}: assistant message {index} carries empty text"
                            );
                        }
                    }
                }
                assert_eq!(
                    request.iter().any(|m| m.role == LlmRole::Assistant),
                    expect_assistant,
                    "{shape}: assistant replay"
                );
                let last = request.last().expect("the notice is the last message");
                assert_eq!(last.role, LlmRole::System, "a kernel instruction, not a user message");
                assert!(
                    last.as_text()
                        .unwrap_or_default()
                        .contains("stopped at the output limit"),
                    "{shape}: {last:?}"
                );

                // Live and rehydrated must serialize the same way: the
                // next turn rebuilds this conversation from the block log.
                let blocks = documents.block_snapshots(ctx).unwrap();
                let rehydrated = crate::llm::hydrate_from_blocks(&blocks);
                let live = serde_json::to_value(request).unwrap();
                let replayed =
                    serde_json::to_value(&rehydrated[..request.len()]).unwrap();
                assert_eq!(live, replayed, "{shape}: live and rehydrated differ");
            }
        })
        .await;
}

/// The raw arguments the benchmark recorded: a `write` call whose JSON was
/// cut off mid-string. The turn must not fail — the model only learns its
/// call was cut off if it gets a tool result saying so.
const TRUNCATED_ARGUMENTS: &str = "{\"path\": \"/app/solve.py\", \"content\": \"import re";

fn truncated_write_call() -> crate::llm::StreamEvent {
    crate::llm::StreamEvent::ToolUseInvalid {
        id: "call_truncated".into(),
        name: "write".into(),
        arguments: TRUNCATED_ARGUMENTS.into(),
        error: "EOF while parsing a string at line 1 column 7174".into(),
    }
}

#[tokio::test]
async fn truncated_tool_arguments_answer_the_model_and_keep_the_turn() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("truncated-arguments").await);
            let mut completed = kernel.turn_flows().subscribe("turn.completed");
            let mut failed = kernel.turn_flows().subscribe("turn.failed");

            let cut_off = vec![
                truncated_write_call(),
                crate::llm::StreamEvent::Done {
                    stop_reason: Some("tool_use".into()),
                    input_tokens: Some(10),
                    output_tokens: Some(1024),
                    extra: None,
                },
            ];
            let retry = vec![
                crate::llm::StreamEvent::TextStart,
                crate::llm::StreamEvent::TextDelta("writing it in pieces".into()),
                crate::llm::StreamEvent::TextEnd,
                crate::llm::StreamEvent::Done {
                    stop_reason: Some("end_turn".into()),
                    input_tokens: Some(20),
                    output_tokens: Some(5),
                    extra: None,
                },
            ];

            let (documents, ctx, _player) = drive_turn_with(
                TurnOrigin::Interactive,
                kernel.clone(),
                Provider::Mock(
                    MockClient::new("unused").with_scripted_stream(vec![cut_off, retry]),
                ),
                |_| {},
            )
            .await;

            assert!(failed.try_recv().is_none(), "a cut-off call is not a failed turn");
            match completed.try_recv().expect("the turn completes").payload {
                TurnFlow::Completed { reason, .. } => {
                    assert_eq!(reason, TurnStopReason::EndTurn)
                }
                other => panic!("expected Completed, got {other:?}"),
            }

            let blocks = documents.block_snapshots(ctx).unwrap();
            let call = blocks
                .iter()
                .find(|b| b.kind == BlockKind::ToolCall)
                .expect("the call the model made is recorded");
            assert_eq!(call.tool_name.as_deref(), Some("write"));
            assert_eq!(
                call.status,
                Status::Error,
                "the call block settles like any other answered call"
            );
            assert!(
                call.tool_input.as_deref().unwrap_or_default().contains("import re"),
                "the raw arguments are preserved: {:?}",
                call.tool_input
            );
            let result = blocks
                .iter()
                .find(|b| b.kind == BlockKind::ToolResult)
                .expect("the call is answered");
            assert!(result.is_error, "the model must see this as an error");
            assert!(
                result.content.contains("did not parse")
                    && result.content.contains("47 bytes")
                    && result.content.contains("line 1 column 7174"),
                "{}",
                result.content
            );
            assert!(
                result.content.contains("smaller pieces"),
                "the result says what to do next: {}",
                result.content
            );
            assert!(
                blocks.iter().any(|b| b.content.contains("writing it in pieces")),
                "the loop went on to another inference"
            );
        })
        .await;
}

/// A cut-off call and a `length` stop are one event, not two. The tool
/// result already says the output limit ended the call, so the ceiling
/// notice must not repeat it.
#[tokio::test]
async fn a_cut_off_call_with_a_length_stop_sends_one_message() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("one-message").await);
            let mut completed = kernel.turn_flows().subscribe("turn.completed");

            let cut_off = vec![
                truncated_write_call(),
                crate::llm::StreamEvent::Done {
                    stop_reason: Some("length".into()),
                    input_tokens: Some(10),
                    output_tokens: Some(1024),
                    extra: None,
                },
            ];
            let retry = vec![
                crate::llm::StreamEvent::TextStart,
                crate::llm::StreamEvent::TextDelta("writing it in pieces".into()),
                crate::llm::StreamEvent::TextEnd,
                crate::llm::StreamEvent::Done {
                    stop_reason: Some("end_turn".into()),
                    input_tokens: Some(20),
                    output_tokens: Some(5),
                    extra: None,
                },
            ];

            let (documents, ctx, _player) = drive_turn_with(
                TurnOrigin::Interactive,
                kernel.clone(),
                Provider::Mock(
                    MockClient::new("unused").with_scripted_stream(vec![cut_off, retry]),
                ),
                |_| {},
            )
            .await;

            match completed.try_recv().expect("the turn completes").payload {
                TurnFlow::Completed { reason, .. } => {
                    assert_eq!(reason, TurnStopReason::EndTurn)
                }
                other => panic!("expected Completed, got {other:?}"),
            }

            let blocks = documents.block_snapshots(ctx).unwrap();
            assert!(
                !blocks.iter().any(|b| b.kind == BlockKind::Notification),
                "the tool result is the one message about the cut-off"
            );
            assert_eq!(
                blocks.iter().filter(|b| b.kind == BlockKind::ToolResult).count(),
                1,
                "one call, one answer"
            );
        })
        .await;
}

/// A cut-off call alone and beside a call that parsed, in either stream
/// order, and two calls that parsed. The request after them carries the
/// calls and their answers in the order the provider sent the calls, and
/// hydration from the block log rebuilds exactly that request, so the
/// prompt cache holds across turns.
#[tokio::test]
async fn a_cut_off_call_keeps_its_stream_order_live_and_hydrated() {
    use crate::llm::{ContentBlock, MessageContent};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let parsed = || crate::llm::StreamEvent::ToolUse {
                id: "call_parsed".into(),
                name: "missing_tool".into(),
                input: serde_json::json!({}),
                signature: None,
            };
            let cases: Vec<(&str, Vec<crate::llm::StreamEvent>, Vec<&str>)> = vec![
                ("cut off alone", vec![truncated_write_call()], vec!["call_truncated"]),
                ("cut off first", vec![truncated_write_call(), parsed()],
                    vec!["call_truncated", "call_parsed"]),
                ("cut off last", vec![parsed(), truncated_write_call()],
                    vec!["call_parsed", "call_truncated"]),
                ("two parsed", vec![parsed(), crate::llm::StreamEvent::ToolUse {
                    id: "call_second".into(),
                    name: "missing_tool".into(),
                    input: serde_json::json!({}),
                    signature: None,
                }], vec!["call_parsed", "call_second"]),
            ];
            for (shape, mut calls, order) in cases {
                let kernel = Arc::new(Kernel::new_ephemeral("cut-off-order").await);
                let mut completed = kernel.turn_flows().subscribe("turn.completed");
                calls.push(crate::llm::StreamEvent::Done {
                    stop_reason: Some("length".into()),
                    input_tokens: Some(10),
                    output_tokens: Some(1024),
                    extra: None,
                });
                let finish = vec![
                    crate::llm::StreamEvent::TextStart,
                    crate::llm::StreamEvent::TextDelta("retrying".into()),
                    crate::llm::StreamEvent::TextEnd,
                    crate::llm::StreamEvent::Done {
                        stop_reason: Some("end_turn".into()),
                        input_tokens: Some(20),
                        output_tokens: Some(5),
                        extra: None,
                    },
                ];
                let (mock, sent) = MockClient::new("unused")
                    .with_scripted_stream(vec![calls, finish])
                    .recording_sent_messages();
                let (documents, ctx, _player) = drive_turn_with(
                    TurnOrigin::Interactive,
                    kernel.clone(),
                    Provider::Mock(mock),
                    |_| {},
                )
                .await;
                match completed.try_recv().expect("the turn completes").payload {
                    TurnFlow::Completed { reason, .. } => {
                        assert_eq!(reason, TurnStopReason::EndTurn, "{shape}")
                    }
                    other => panic!("{shape}: expected Completed, got {other:?}"),
                }

                let ids = |messages: &[crate::llm::Message], results: bool| -> Vec<String> {
                    messages
                        .iter()
                        .filter_map(|m| match &m.content {
                            MessageContent::Blocks(blocks) => Some(blocks),
                            MessageContent::Text(_) => None,
                        })
                        .flatten()
                        .filter_map(|b| match b {
                            ContentBlock::ToolUse { id, .. } if !results => Some(id.clone()),
                            ContentBlock::ToolResult { tool_use_id, .. } if results => {
                                Some(tool_use_id.clone())
                            }
                            _ => None,
                        })
                        .collect()
                };
                let sent = sent.lock();
                assert_eq!(sent.len(), 2, "{shape}: one inference after the calls");
                let request = &sent[1];
                assert_eq!(ids(request, false), order, "{shape}: calls in stream order");
                assert_eq!(ids(request, true), order, "{shape}: answers in stream order");

                let blocks = documents.block_snapshots(ctx).unwrap();
                let rehydrated = crate::llm::hydrate_from_blocks(&blocks);
                assert_eq!(ids(&rehydrated, false), order, "{shape}: hydrated call order");
                assert_eq!(ids(&rehydrated, true), order, "{shape}: hydrated answer order");
                let live = serde_json::to_value(request).unwrap();
                let replayed = serde_json::to_value(&rehydrated[..request.len()]).unwrap();
                assert_eq!(live, replayed, "{shape}: live and rehydrated differ");
            }
        })
        .await;
}

/// A reply that interleaves thinking and text before a tool call goes
/// back as the provider sent it: each block in stream order, each text
/// block on its own. The live request after the call and hydration from
/// the block log carry the same assistant message.
///
/// Falsified by reasoning hoisted ahead of the text, two text blocks
/// joined into one, or a live request that differs from the rehydrated one.
#[tokio::test]
async fn an_interleaved_reply_keeps_its_order_live_and_hydrated() {
    use crate::llm::{ContentBlock, MessageContent, Role as LlmRole, StreamEvent as E};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("interleaved-order").await);
            let thought = |text: &str, sig: &str| [
                E::ThinkingStart,
                E::ThinkingDelta(text.into()),
                E::ThinkingEnd { signature: Some(sig.into()) },
            ];
            let said = |text: &str| [E::TextStart, E::TextDelta(text.into()), E::TextEnd];
            let mut reply: Vec<E> = Vec::new();
            reply.extend(thought("first thought", "sig-1"));
            reply.extend(said("first words"));
            reply.extend(thought("second thought", "sig-2"));
            reply.extend(said("second words"));
            reply.push(E::ToolUse { id: "call_1".into(), name: "missing_tool".into(), input: serde_json::json!({}), signature: None });
            reply.push(E::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(10), output_tokens: Some(5), extra: None });
            let mut finish: Vec<E> = said("finished").into();
            finish.push(E::Done { stop_reason: Some("end_turn".into()), input_tokens: Some(20), output_tokens: Some(5), extra: None });
            let (mock, sent) = MockClient::new("unused")
                .with_scripted_stream(vec![reply, finish])
                .recording_sent_messages();
            let (documents, ctx, _player) =
                drive_turn_with(TurnOrigin::Interactive, kernel.clone(), Provider::Mock(mock), |_| {}).await;

            let sent = sent.lock();
            assert_eq!(sent.len(), 2, "one inference after the call");
            let request = &sent[1];
            let assistant = request.iter().find(|m| m.role == LlmRole::Assistant).expect("the reply is replayed");
            let MessageContent::Blocks(blocks) = &assistant.content else { panic!("{assistant:?}") };
            let shape: Vec<String> = blocks.iter().map(|b| match b {
                ContentBlock::Reasoning { text, .. } => format!("reasoning:{text}"),
                ContentBlock::Text { text } => format!("text:{text}"),
                ContentBlock::ToolUse { id, .. } => format!("call:{id}"),
                other => format!("{other:?}"),
            }).collect();
            assert_eq!(shape, [
                "reasoning:first thought", "text:first words",
                "reasoning:second thought", "text:second words", "call:call_1",
            ]);

            let rehydrated = crate::llm::hydrate_from_blocks(&documents.block_snapshots(ctx).unwrap());
            let live = serde_json::to_value(request).unwrap();
            let replayed = serde_json::to_value(&rehydrated[..request.len()]).unwrap();
            assert_eq!(live, replayed, "live and rehydrated differ");
        })
        .await;
}

/// A reply with a hosted web search goes back as the provider sent it:
/// text, the provider's call and result, cited text, then the client
/// call, in order, live and from the block log. The log records the
/// hosted call and result as hosted tool blocks carrying the provider's
/// own JSON, and the kernel runs neither.
///
/// Falsified by a hosted block missing or moved in either request, a
/// live request that differs from the rehydrated one, citations lost on
/// the way through the log, or a hosted call dispatched as a tool.
#[tokio::test]
async fn a_hosted_search_reply_keeps_its_order_live_and_hydrated() {
    use crate::llm::{ANTHROPIC_DIALECT, ContentBlock, MessageContent, ProviderRaw, Role as LlmRole, StreamEvent as E};
    let raw = |block: serde_json::Value| ProviderRaw { dialect: ANTHROPIC_DIALECT.into(), block };
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("hosted-order").await);
            let citations = raw(serde_json::json!([{ "type": "web_search_result_location", "url": "https://rust-lang.org" }]));
            let reply = vec![
                E::TextStart, E::TextDelta("Searching.".into()), E::TextEnd,
                E::HostedCall {
                    id: "srvtoolu_1".into(),
                    name: "web_search".into(),
                    input: serde_json::json!({ "query": "rust" }),
                    raw: raw(serde_json::json!({ "type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": { "query": "rust" } })),
                },
                E::HostedResult {
                    call_id: "srvtoolu_1".into(),
                    name: "web_search".into(),
                    content: "Rust <https://rust-lang.org>".into(),
                    is_error: false,
                    raw: raw(serde_json::json!({ "type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": [] })),
                },
                E::TextStart, E::TextDelta("Rust is a language.".into()), E::TextCitations(citations.clone()), E::TextEnd,
                E::ToolUse { id: "call_1".into(), name: "missing_tool".into(), input: serde_json::json!({}), signature: None },
                E::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(10), output_tokens: Some(5), extra: None },
            ];
            let finish = vec![
                E::TextStart, E::TextDelta("finished".into()), E::TextEnd,
                E::Done { stop_reason: Some("end_turn".into()), input_tokens: Some(20), output_tokens: Some(5), extra: None },
            ];
            let (mock, sent) = MockClient::new("unused")
                .with_scripted_stream(vec![reply, finish])
                .recording_sent_messages();
            let (documents, ctx, _player) =
                drive_turn_with(TurnOrigin::Interactive, kernel.clone(), Provider::Mock(mock), |_| {}).await;

            let sent = sent.lock();
            assert_eq!(sent.len(), 2, "one inference after the client call");
            let request = &sent[1];
            let assistant = request.iter().find(|m| m.role == LlmRole::Assistant).expect("the reply is replayed");
            let MessageContent::Blocks(blocks) = &assistant.content else { panic!("{assistant:?}") };
            let shape: Vec<String> = blocks.iter().map(|b| match b {
                ContentBlock::Text { text } => format!("text:{text}"),
                ContentBlock::HostedCall { id, .. } => format!("hosted_call:{id}"),
                ContentBlock::HostedResult { call_id, content, .. } => format!("hosted_result:{call_id}:{content}"),
                ContentBlock::CitedText { text, citations: c } => format!("cited:{text}:{}", *c == citations),
                ContentBlock::ToolUse { id, .. } => format!("call:{id}"),
                other => format!("{other:?}"),
            }).collect();
            assert_eq!(shape, [
                "text:Searching.",
                "hosted_call:srvtoolu_1",
                "hosted_result:srvtoolu_1:Rust <https://rust-lang.org>",
                "cited:Rust is a language.:true",
                "call:call_1",
            ]);

            let log = documents.block_snapshots(ctx).unwrap();
            let hosted: Vec<_> = log.iter().filter(|b| b.tool_kind == Some(TypesToolKind::Hosted)).collect();
            assert_eq!(hosted.iter().map(|b| b.kind).collect::<Vec<_>>(), [BlockKind::ToolCall, BlockKind::ToolResult]);
            assert!(hosted.iter().all(|b| b.provider_payload.is_some()), "{hosted:?}");
            assert_eq!(hosted[1].status, Status::Done);

            let rehydrated = crate::llm::hydrate_from_blocks(&log);
            let live = serde_json::to_value(request).unwrap();
            let replayed = serde_json::to_value(&rehydrated[..request.len()]).unwrap();
            assert_eq!(live, replayed, "live and rehydrated differ");
        })
        .await;
}

/// A reply the provider paused inside its own tool loop continues: the
/// next request ends with the paused reply and adds no message after
/// it, and the result that arrives in the next reply joins the call
/// the paused one made.
///
/// Falsified by a turn that ends at the pause, a message after the
/// paused reply, or a result refused for a call an earlier reply made.
#[tokio::test]
async fn a_paused_reply_continues_without_a_new_message() {
    use crate::llm::{ANTHROPIC_DIALECT, ContentBlock, MessageContent, ProviderRaw, Role as LlmRole, StreamEvent as E};
    let raw = |block: serde_json::Value| ProviderRaw { dialect: ANTHROPIC_DIALECT.into(), block };
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("paused-reply").await);
            let mut completed = kernel.turn_flows().subscribe("turn.completed");
            let paused = vec![
                E::HostedCall {
                    id: "srvtoolu_1".into(),
                    name: "web_search".into(),
                    input: serde_json::json!({ "query": "rust" }),
                    raw: raw(serde_json::json!({ "type": "server_tool_use", "id": "srvtoolu_1" })),
                },
                E::Done { stop_reason: Some("pause_turn".into()), input_tokens: Some(10), output_tokens: Some(5), extra: None },
            ];
            let resumed = vec![
                E::HostedResult {
                    call_id: "srvtoolu_1".into(),
                    name: "web_search".into(),
                    content: "Rust <https://rust-lang.org>".into(),
                    is_error: false,
                    raw: raw(serde_json::json!({ "type": "web_search_tool_result", "tool_use_id": "srvtoolu_1" })),
                },
                E::TextStart, E::TextDelta("Found it.".into()), E::TextEnd,
                E::Done { stop_reason: Some("end_turn".into()), input_tokens: Some(20), output_tokens: Some(5), extra: None },
            ];
            let (mock, sent) = MockClient::new("unused")
                .with_scripted_stream(vec![paused, resumed])
                .recording_sent_messages();
            let (documents, ctx, _player) =
                drive_turn_with(TurnOrigin::Interactive, kernel.clone(), Provider::Mock(mock), |_| {}).await;
            match completed.try_recv().expect("the turn completes").payload {
                TurnFlow::Completed { reason, .. } => assert_eq!(reason, TurnStopReason::EndTurn),
                other => panic!("expected Completed, got {other:?}"),
            }

            let sent = sent.lock();
            assert_eq!(sent.len(), 2, "the paused reply continues once");
            let last = sent[1].last().expect("a request");
            assert_eq!(last.role, LlmRole::Assistant, "the paused reply ends the request");
            assert!(matches!(&last.content, MessageContent::Blocks(b) if matches!(&b[..], [ContentBlock::HostedCall { .. }])), "{last:?}");

            let log = documents.block_snapshots(ctx).unwrap();
            let result = log.iter().find(|b| b.kind == BlockKind::ToolResult && b.tool_kind == Some(TypesToolKind::Hosted))
                .expect("the result is recorded");
            let call = log.iter().find(|b| b.kind == BlockKind::ToolCall && b.tool_kind == Some(TypesToolKind::Hosted))
                .expect("the call is recorded");
            assert_eq!(result.tool_call_id, Some(call.id), "the result joins the paused call");
        })
        .await;
}

/// A turn that ends while the provider keeps pausing leaves each open
/// hosted call `Done`: the provider ran it, and only its result never
/// arrived. Settling the turn's running blocks must not call it an error.
///
/// Falsified by a hosted call left `Running` or marked `Error` after the
/// resume limit ends the turn.
#[tokio::test]
async fn a_turn_that_ends_paused_leaves_its_hosted_calls_done() {
    use crate::llm::{ANTHROPIC_DIALECT, ProviderRaw, StreamEvent as E};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("ends-paused").await);
            // The resume limit is 5, so the sixth pause ends the turn.
            let pauses: Vec<Vec<E>> = (0..6)
                .map(|n| {
                    let id = format!("srvtoolu_{n}");
                    vec![
                        E::HostedCall { id: id.clone(), name: "web_search".into(), input: serde_json::json!({ "query": "rust" }),
                            raw: ProviderRaw { dialect: ANTHROPIC_DIALECT.into(), block: serde_json::json!({ "type": "server_tool_use", "id": id }) } },
                        E::Done { stop_reason: Some("pause_turn".into()), input_tokens: Some(10), output_tokens: Some(5), extra: None },
                    ]
                })
                .collect();
            let mock = MockClient::new("unused").with_scripted_stream(pauses);
            let (documents, ctx, _player) =
                drive_turn_with(TurnOrigin::Interactive, kernel.clone(), Provider::Mock(mock), |_| {}).await;
            let log = documents.block_snapshots(ctx).unwrap();
            let calls: Vec<_> = log.iter().filter(|b| b.kind == BlockKind::ToolCall && b.tool_kind == Some(TypesToolKind::Hosted)).collect();
            assert_eq!(calls.len(), 6, "{calls:?}");
            assert!(calls.iter().all(|b| b.status == Status::Done), "{:?}", calls.iter().map(|b| b.status).collect::<Vec<_>>());
        })
        .await;
}

/// Text that keeps streaming after its citations arrived (a provider
/// that grounds mid-block) joins the cited text, in the block log and in
/// the reply the next request carries.
///
/// Falsified by a panic, a lost delta, or the citations dropped.
#[tokio::test]
async fn text_after_its_citations_joins_the_cited_text() {
    use crate::llm::{ContentBlock, GEMINI_DIALECT, MessageContent, ProviderRaw, Role as LlmRole, StreamEvent as E};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("late-text").await);
            let citations = ProviderRaw { dialect: GEMINI_DIALECT.into(), block: serde_json::json!({ "webSearchQueries": ["q"] }) };
            let reply = vec![
                E::TextStart, E::TextDelta("Rust ".into()), E::TextCitations(citations.clone()), E::TextDelta("1.100.".into()), E::TextEnd,
                E::ToolUse { id: "call_1".into(), name: "missing_tool".into(), input: serde_json::json!({}), signature: None },
                E::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(10), output_tokens: Some(5), extra: None },
            ];
            let answer = vec![
                E::TextStart, E::TextDelta("Done.".into()), E::TextEnd,
                E::Done { stop_reason: Some("end_turn".into()), input_tokens: Some(20), output_tokens: Some(5), extra: None },
            ];
            let (mock, sent) = MockClient::new("unused").with_scripted_stream(vec![reply, answer]).recording_sent_messages();
            let (documents, ctx, _player) =
                drive_turn_with(TurnOrigin::Interactive, kernel.clone(), Provider::Mock(mock), |_| {}).await;
            let sent = sent.lock();
            let reply = sent[1].iter().find(|m| m.role == LlmRole::Assistant).expect("the reply");
            let MessageContent::Blocks(blocks) = &reply.content else { panic!("{reply:?}") };
            assert!(matches!(&blocks[0], ContentBlock::CitedText { text, citations: c } if text == "Rust 1.100." && *c == citations), "{blocks:?}");
            let log = documents.block_snapshots(ctx).unwrap();
            assert!(log.iter().any(|b| b.content == "Rust 1.100." && b.provider_payload.is_some()), "{log:?}");
        })
        .await;
}

/// A resumed reply is the paused one continued: when the continuation
/// calls a client tool, the next request carries one reply holding the
/// call, the result, and the tool use, exactly as hydration reads the
/// log, and the prefix check sees an extension.
///
/// Falsified by the paused reply and its continuation sent as two
/// messages, or by live and rehydrated messages differing.
#[tokio::test]
async fn a_resumed_reply_is_one_message_live_and_hydrated() {
    use crate::llm::{ANTHROPIC_DIALECT, ProviderRaw, Role as LlmRole, StreamEvent as E};
    let raw = |block: serde_json::Value| ProviderRaw { dialect: ANTHROPIC_DIALECT.into(), block };
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("resumed-reply").await);
            let paused = vec![
                E::HostedCall { id: "srvtoolu_1".into(), name: "web_search".into(), input: serde_json::json!({ "query": "rust" }),
                    raw: raw(serde_json::json!({ "type": "server_tool_use", "id": "srvtoolu_1" })) },
                E::Done { stop_reason: Some("pause_turn".into()), input_tokens: Some(10), output_tokens: Some(5), extra: None },
            ];
            let resumed = vec![
                E::HostedResult { call_id: "srvtoolu_1".into(), name: "web_search".into(), content: "Rust <https://rust-lang.org>".into(),
                    is_error: false, raw: raw(serde_json::json!({ "type": "web_search_tool_result", "tool_use_id": "srvtoolu_1" })) },
                E::ToolUse { id: "call_1".into(), name: "missing_tool".into(), input: serde_json::json!({}), signature: None },
                E::Done { stop_reason: Some("tool_use".into()), input_tokens: Some(20), output_tokens: Some(5), extra: None },
            ];
            let answer = vec![
                E::TextStart, E::TextDelta("Done.".into()), E::TextEnd,
                E::Done { stop_reason: Some("end_turn".into()), input_tokens: Some(30), output_tokens: Some(5), extra: None },
            ];
            let (mock, sent) = MockClient::new("unused")
                .with_scripted_stream(vec![paused, resumed, answer])
                .recording_sent_messages();
            let (documents, ctx, _player) =
                drive_turn_with(TurnOrigin::Interactive, kernel.clone(), Provider::Mock(mock), |_| {}).await;

            let sent = sent.lock();
            assert_eq!(sent.len(), 3, "{sent:#?}");
            let request = &sent[2];
            let replies: Vec<_> = request.iter().filter(|m| m.role == LlmRole::Assistant).collect();
            assert_eq!(replies.len(), 1, "one reply: {request:#?}");

            let log = documents.block_snapshots(ctx).unwrap();
            let rehydrated = crate::llm::hydrate_from_blocks(&log);
            let live = serde_json::to_value(request).unwrap();
            let replayed = serde_json::to_value(&rehydrated[..request.len()]).unwrap();
            assert_eq!(live, replayed, "live and rehydrated differ");

            let first = crate::llm::prefix::SentPrefix::of(None, &[], &sent[1]);
            let next = crate::llm::prefix::SentPrefix::of(None, &[], request);
            assert_eq!(first.divergence(&next, request), None, "a resumed reply extends the paused request");
        })
        .await;
}

/// A hydration failure on an ANNOUNCED turn must still publish exactly one
/// terminal event (`Failed`). The early `return` on `Err(())` otherwise leaves
/// the OODA Act handoff with NO signal — silently dropping the turn off the
/// design's "exactly one terminal event per announced turn" contract (§7),
/// while the two stream-error paths and the clean tail all announce. An
/// un-announced (interactive) turn stays silent even when hydration fails.
async fn drive_failed_hydration(origin: TurnOrigin, kernel: Arc<Kernel>) -> ContextId {
    let bus: SharedBlockFlowBus = Arc::new(FlowBus::new(256));
    let documents: SharedBlockStore =
        Arc::new(BlockStore::with_flows(PrincipalId::new(), bus));
    // NO create_document for `ctx` → `block_snapshots` errors DocumentNotFound →
    // hydration fails before the stream begins. The anchor is fabricated; the
    // missing document is what we are exercising.
    let ctx = ContextId::new();
    let player = PrincipalId::new();
    let after = kaijutsu_types::BlockId::new(ctx, player, 0);

    let provider = Provider::Mock(MockClient::new("X:1\nK:C\nCDEF|\n"));
    let mut turn = TurnParams::for_test(&kernel, provider, ctx, after, player);
    turn.documents = documents;
    turn.kernel_db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
    turn.origin = origin;
    turn.run().await;
    ctx
}

#[tokio::test]
async fn failed_hydration_publishes_failed_when_announced() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("hydrate-fail").await);
            let mut failed = kernel.turn_flows().subscribe("turn.failed");
            let mut completed = kernel.turn_flows().subscribe("turn.completed");

            let ctx = drive_failed_hydration(TurnOrigin::Autonomous, kernel.clone()).await;

            let msg = failed
                .try_recv()
                .expect("an announced turn whose hydration fails must publish Failed");
            match msg.payload {
                TurnFlow::Failed { context_id, .. } => assert_eq!(context_id, ctx),
                other => panic!("expected Failed, got {other:?}"),
            }
            assert!(failed.try_recv().is_none(), "exactly one terminal event");
            assert!(
                completed.try_recv().is_none(),
                "a failed turn never publishes Completed"
            );
        })
        .await;
}

/// Failed hydration on an interactive turn still publishes `Failed`.
#[tokio::test]
async fn failed_hydration_announces_when_interactive() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("hydrate-fail").await);
            let mut failed = kernel.turn_flows().subscribe("turn.failed");

            let ctx = drive_failed_hydration(TurnOrigin::Interactive, kernel.clone()).await;

            let msg = failed
                .try_recv()
                .expect("a broken interactive turn must tell its client");
            match msg.payload {
                TurnFlow::Failed {
                    context_id, origin, ..
                } => {
                    assert_eq!(context_id, ctx);
                    assert_eq!(origin, TurnOrigin::Interactive);
                }
                other => panic!("expected Failed, got {other:?}"),
            }
            assert!(failed.try_recv().is_none(), "exactly one terminal event");
        })
        .await;
}

/// A turn's error block is how the conversation says what happened. When the
/// write is refused, the log says so.
///
/// Falsified by a refused write that leaves no line, for a stream that fails
/// mid-way and for one that never starts.
#[tokio::test]
async fn a_refused_error_block_is_logged() {
    use kaijutsu_council::test_server::{reply, serve};
    crate::test_logs::pin_interest();
    let local = tokio::task::LocalSet::new();
    local.run_until(async {
        let (base, _) = serve(vec![reply(401, "no")]).await;
        let unstarted = Provider::Claude(crate::llm::claude::Client::new("k").unwrap().with_base_url(&base));
        let broken = Provider::Mock(MockClient::new("").with_scripted_stream(vec![vec![StreamEvent::Error(
            StreamError::new(StreamErrorKind::InvalidRequest, "boom"),
        )]]));
        for (case, provider) in [("mid-stream", broken), ("startup", unstarted)] {
            let (logs, guard) = crate::test_logs::capture_logs();
            let kernel = Arc::new(Kernel::new_ephemeral("refused-error-block").await);
            let (documents, ctx, _) = drive_turn_with_write_fault(TurnOrigin::Interactive, kernel, provider, |_| {}, 1).await;
            drop(guard);
            let blocks = documents.block_snapshots(ctx).unwrap();
            assert!(!blocks.iter().any(|b| b.kind == BlockKind::Error), "{case}: the write was refused: {blocks:?}");
            assert!(logs.text().contains("the turn's error block was not written"), "{case}: {}", logs.text());
        }
    }).await;
}
