//! Token-usage gauge coverage (`ContextUsageRow`).
use super::*;
use crate::block_store::DocumentKind;
use crate::kernel_db::KernelDb;
use crate::llm::{
    ClaudeUsageExtra, MockClient, OpenAiCompatUsageExtra, Provider, UsageExtra,
};
use kaijutsu_types::SessionId;

use crate::runtime::interrupt::ContextInterruptState;
use crate::runtime::turn_state::ConversationCache;

/// Build-and-drive helper: like `publish_tests::drive_one_turn` but takes
/// an explicit `Provider` (so a test can script `StreamEvent`s via
/// `MockClient::with_scripted_stream`) and hands back the `kernel_db`
/// handle so a test can inspect the persisted `ContextUsageRow`.
/// `pre_seed_blocks` inserts that many extra text blocks before the
/// turn's own seed block — used by the large-history regression test.
async fn drive_turn_with(
    provider: Provider,
    pre_seed_blocks: usize,
    kernel: Arc<Kernel>,
) -> (
    SharedBlockStore,
    ContextId,
    PrincipalId,
    Arc<parking_lot::Mutex<KernelDb>>,
) {
    drive_turn_with_breakpoints(provider, pre_seed_blocks, kernel, &[]).await
}

/// Like `drive_turn_with`, but seeds `breakpoints` as this context's
/// `cache_breakpoints` before driving the turn — the TTL-selection tests
/// need a real breakpoint row for `process_llm_stream` to read via
/// `list_cache_breakpoints`, same as the rc-populated production path.
async fn drive_turn_with_breakpoints(
    provider: Provider,
    pre_seed_blocks: usize,
    kernel: Arc<Kernel>,
    breakpoints: &[CacheTarget],
) -> (
    SharedBlockStore,
    ContextId,
    PrincipalId,
    Arc<parking_lot::Mutex<KernelDb>>,
) {
    drive_turn_seeded(provider, pre_seed_blocks, kernel, |db, ctx| {
        for bp in breakpoints {
            db.add_cache_breakpoint(ctx, bp).unwrap();
        }
    })
    .await
}

/// Like `drive_turn_with`, but runs `seed` on the kernel database after the
/// context row exists and before the turn starts.
pub(super) async fn drive_turn_seeded(
    provider: Provider,
    pre_seed_blocks: usize,
    kernel: Arc<Kernel>,
    seed: impl FnOnce(&mut KernelDb, ContextId),
) -> (
    SharedBlockStore,
    ContextId,
    PrincipalId,
    Arc<parking_lot::Mutex<KernelDb>>,
) {
    let documents = kernel.blocks().clone();
    let ctx = ContextId::new();
    documents
        .create_document(ctx, DocumentKind::Conversation, None)
        .unwrap();

    let player = PrincipalId::new();
    let actor = PrincipalId::new();
    let reviewer = PrincipalId::new();

    let mut last: Option<kaijutsu_types::BlockId> = None;
    for i in 0..pre_seed_blocks {
        let id = documents
            .insert_block_as(
                ctx,
                None,
                last.as_ref(),
                Role::User,
                BlockKind::Text,
                format!("history block {i}"),
                Status::Done,
                ContentType::Plain,
                Some(player),
            )
            .unwrap();
        last = Some(id);
    }

    // The user/seed block the turn anchors after.
    let after = documents
        .insert_block_as(
            ctx,
            None,
            last.as_ref(),
            Role::User,
            BlockKind::Text,
            "write a phrase",
            Status::Done,
            ContentType::Plain,
            Some(player),
        )
        .unwrap();

    let provider = Arc::new(provider);
    let kernel_db = kernel.kernel_db().clone();
    // The journal created the document; usage also needs its context row.
    {
        let mut db = kernel_db.lock();
        db.insert_context(&crate::ContextRow {
            context_id: ctx,
            label: None,
            system_prompt: None,
            context_state: kaijutsu_types::ContextState::Live,
            created_at: kaijutsu_types::now_millis() as i64,
            created_by: player,
            forked_from: None,
            fork_kind: None,
            archived_at: None,
            workspace_id: None,
            preset_id: None,
            concluded_at: None,
            last_activity_at: None,
            promoted_at: None,
            pinned_slot: None,
            demoted_at: None,
            paused_at: None,
            origin_host: None,
            performer: None, supervisor_ctx: None, persona: None, board_id: None,
        })
        .unwrap();
        seed(&mut db, ctx);
    }
    let conversation_cache = Arc::new(ConversationCache::new(8));
    let interrupt = ContextInterruptState::new();
    let tool_ctx = crate::mcp::CallContext::new(
        player,
        ctx,
        SessionId::new(),
        kernel.id(),
    )
    .with_cwd(std::path::PathBuf::from("/"))
    .with_actor(actor, Some(reviewer));

    let turn_lease = kernel.clone().turns().begin_with_interrupt(ctx, interrupt.clone());
    // `Some` provenance means a started turn has a row to add counts to.
    kernel_db.lock().begin_turn(&crate::TurnStart {
        turn_id: turn_lease.id(), context_id: ctx, performer: actor,
        role: "default".into(), provider: "mock".into(), model: "mock-model".into(),
        started_at: kaijutsu_types::now_millis() as i64,
    }).unwrap();
    process_llm_stream(
        provider,
        documents.clone(),
        ctx,
        "mock-model".to_string(),
        kernel.clone(),
        kernel_db.clone(),
        vec![],
        after,
        "system".to_string(),
        Some(1024),
        None,
        StreamTimeouts::from_policy(kernel.timeouts()),
        SlotTunables::default(),
        conversation_cache,
        player,
        Some(TurnProvenance {
            performer: crate::CharacterIdentity {
                principal_id: actor,
                name: "Coder".to_string(),
            },
            reviewer: crate::CharacterIdentity {
                principal_id: reviewer,
                name: "Lead".to_string(),
            },
            review_source: crate::approval_identity::ReviewSource::Supervisor,
        }),
        tool_ctx,
        interrupt,
        turn_lease,
        TurnOrigin::Autonomous,
        None,
        false,
    )
    .await;

    (documents, ctx, player, kernel_db)
}

#[tokio::test]
async fn single_call_usage_lands_on_context_with_claude_cache_normalized() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("usage-single").await);
            let provider = Provider::Mock(MockClient::new("unused").with_scripted_stream(
                vec![vec![
                    StreamEvent::TextStart,
                    StreamEvent::TextDelta("ok".into()),
                    StreamEvent::TextEnd,
                    StreamEvent::Done {
                        stop_reason: Some("end_turn".into()),
                        input_tokens: Some(42),
                        output_tokens: Some(7),
                        extra: Some(UsageExtra::Claude(ClaudeUsageExtra {
                            cache_read_input_tokens: 10,
                            cache_creation_input_tokens: 5, cache_creation_1h_input_tokens: 0,
                            ..Default::default()
                        })),
                    },
                ]],
            ));

            let (_documents, ctx, _player, kernel_db) =
                drive_turn_with(provider, 0, kernel.clone()).await;

            let usage = kernel_db
                .lock()
                .get_context_usage(ctx)
                .unwrap()
                .expect("a completed call must record usage");
            assert_eq!(
                usage.input_tokens, 57,
                "Claude's input_tokens excludes cache tokens — total prompt size is \
                 42 + cache_read(10) + cache_creation(5) = 57"
            );
            assert_eq!(usage.output_tokens, 7);
            assert_eq!(usage.cache_read_tokens, 10);
            assert_eq!(usage.cache_write_tokens, 5);
            assert_eq!(usage.provider, "mock");
            assert_eq!(usage.model, "mock-model");
            assert_eq!(
                usage.cache_ttl_secs, 0,
                "no cache breakpoints configured for this context — 0, not a guess"
            );
        })
        .await;
}

/// A call that failed after the provider reported its counts still spent
/// them: the turn's row sums them and the gauge keeps them.
#[tokio::test]
async fn a_failed_call_that_reported_usage_is_recorded() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("usage-failed-call").await);
            let error = crate::llm::StreamError::new(
                crate::llm::StreamErrorKind::Truncated("pause_turn".into()),
                "the reply paused",
            )
            .with_usage(crate::llm::SpentUsage {
                input_tokens: Some(42),
                output_tokens: Some(7),
                extra: Some(UsageExtra::Claude(ClaudeUsageExtra {
                    cache_read_input_tokens: 10,
                    cache_creation_input_tokens: 5, cache_creation_1h_input_tokens: 0,
                    ..Default::default()
                })),
            });
            let provider = Provider::Mock(
                MockClient::new("unused").with_scripted_stream(vec![vec![StreamEvent::Error(error)]]),
            );

            let (_documents, ctx, _player, kernel_db) =
                drive_turn_with(provider, 0, kernel.clone()).await;

            let db = kernel_db.lock();
            let usage = db.get_context_usage(ctx).unwrap().expect("a failed call's spend is recorded");
            assert_eq!((usage.input_tokens, usage.output_tokens), (57, 7));
            let totals = db.context_turn_totals(ctx).unwrap();
            assert_eq!(
                (totals.llm_calls, totals.input_tokens, totals.output_tokens, totals.cache_read_tokens, totals.cache_write_tokens),
                (1, 42, 7, 10, 5)
            );
        })
        .await;
}

/// The TTL-selection path: a Claude-shaped `Done` with cache breakpoints
/// of MIXED ttls configured on the context must record the LONGEST one,
/// not the first, the last, or a sum.
#[tokio::test]
async fn claude_call_with_mixed_ttl_breakpoints_records_the_longest() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("usage-ttl-mixed").await);
            let provider = Provider::Mock(MockClient::new("unused").with_scripted_stream(
                vec![vec![
                    StreamEvent::TextStart,
                    StreamEvent::TextDelta("ok".into()),
                    StreamEvent::TextEnd,
                    StreamEvent::Done {
                        stop_reason: Some("end_turn".into()),
                        input_tokens: Some(42),
                        output_tokens: Some(7),
                        extra: Some(UsageExtra::Claude(ClaudeUsageExtra {
                            cache_read_input_tokens: 10,
                            cache_creation_input_tokens: 5, cache_creation_1h_input_tokens: 0,
                            ..Default::default()
                        })),
                    },
                ]],
            ));

            let (_documents, ctx, _player, kernel_db) = drive_turn_with_breakpoints(
                provider,
                0,
                kernel.clone(),
                &[
                    CacheTarget::Tools(crate::llm::CacheTtl::Ephemeral),
                    CacheTarget::System(crate::llm::CacheTtl::Extended),
                ],
            )
            .await;

            let usage = kernel_db.lock().get_context_usage(ctx).unwrap().unwrap();
            assert_eq!(
                usage.cache_ttl_secs, 3600,
                "Extended (3600s) must win over Ephemeral (300s) when mixed"
            );
        })
        .await;
}

/// A provider path that never builds breakpoints (anything but Claude's
/// `build()`) must record 0 even when the context has breakpoints
/// configured — a breakpoint sitting unused in storage is not a TTL the
/// request actually applied.
#[tokio::test]
async fn non_claude_call_with_breakpoints_configured_records_zero_ttl() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("usage-ttl-non-claude").await);
            let provider = Provider::Mock(MockClient::new("unused").with_scripted_stream(
                vec![vec![
                    StreamEvent::TextStart,
                    StreamEvent::TextDelta("ok".into()),
                    StreamEvent::TextEnd,
                    StreamEvent::Done {
                        stop_reason: Some("end_turn".into()),
                        input_tokens: Some(100),
                        output_tokens: Some(20),
                        extra: Some(UsageExtra::OpenAiCompat(OpenAiCompatUsageExtra {
                            prompt_cache_hit_tokens: 80,
                            prompt_cache_miss_tokens: 20,
                            reasoning_tokens: 0,
                            prompt_cache_write_tokens: 0, ..Default::default()
                        })),
                    },
                ]],
            ));

            let (_documents, ctx, _player, kernel_db) = drive_turn_with_breakpoints(
                provider,
                0,
                kernel.clone(),
                &[CacheTarget::Tools(crate::llm::CacheTtl::Extended)],
            )
            .await;

            let usage = kernel_db.lock().get_context_usage(ctx).unwrap().unwrap();
            assert_eq!(
                usage.cache_ttl_secs, 0,
                "DeepSeek/OpenAI-compat build() ignores cache_breakpoints — a \
                 configured breakpoint here is dead storage, not an applied TTL"
            );
        })
        .await;
}

#[tokio::test]
async fn openai_compat_prompt_tokens_already_include_cache_split() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("usage-openai").await);
            let provider = Provider::Mock(MockClient::new("unused").with_scripted_stream(
                vec![vec![
                    StreamEvent::TextStart,
                    StreamEvent::TextDelta("ok".into()),
                    StreamEvent::TextEnd,
                    StreamEvent::Done {
                        stop_reason: Some("end_turn".into()),
                        input_tokens: Some(100),
                        output_tokens: Some(20),
                        extra: Some(UsageExtra::OpenAiCompat(OpenAiCompatUsageExtra {
                            prompt_cache_hit_tokens: 80,
                            prompt_cache_miss_tokens: 20,
                            reasoning_tokens: 3,
                            prompt_cache_write_tokens: 0, ..Default::default()
                        })),
                    },
                ]],
            ));

            let (_documents, ctx, _player, kernel_db) =
                drive_turn_with(provider, 0, kernel.clone()).await;

            let usage = kernel_db.lock().get_context_usage(ctx).unwrap().unwrap();
            assert_eq!(
                usage.input_tokens, 100,
                "prompt_tokens (100) already includes the hit(80)+miss(20) split — \
                 adding cache_read again would double-count to 180"
            );
            assert_eq!(usage.output_tokens, 20);
            assert_eq!(usage.cache_read_tokens, 80);
            assert_eq!(usage.reasoning_tokens, 3);
        })
        .await;
}

/// The critical accumulation-model test: a tool-call round-trip means TWO
/// LLM calls inside one user turn. The persisted usage must reflect only
/// the LAST call (150 in + 30 out), never the sum across iterations
/// (250 + 50) — each call resends the whole growing conversation, so
/// summing would multiply-count it.
#[tokio::test]
async fn multi_iteration_turn_keeps_only_final_call_usage() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("usage-multi").await);
            let provider = Provider::Mock(MockClient::new("unused").with_scripted_stream(
                vec![
                    // Iteration 1: a tool call, forcing a second round-trip.
                    // The tool doesn't need to exist — dispatch against an
                    // unbound test context gracefully errors (ToolNotFound),
                    // which still produces a ToolResult and continues the
                    // loop, exactly like a real failed tool call would.
                    vec![
                        StreamEvent::ToolUse {
                            id: "call_1".into(),
                            name: "nonexistent_tool".into(),
                            input: serde_json::json!({}),
                            signature: None,
                        },
                        StreamEvent::Done {
                            stop_reason: Some("tool_use".into()),
                            input_tokens: Some(100),
                            output_tokens: Some(20),
                            extra: None,
                        },
                    ],
                    // Iteration 2: final text, no more tool calls — the loop
                    // stops here.
                    vec![
                        StreamEvent::TextStart,
                        StreamEvent::TextDelta("done".into()),
                        StreamEvent::TextEnd,
                        StreamEvent::Done {
                            stop_reason: Some("end_turn".into()),
                            input_tokens: Some(150),
                            output_tokens: Some(30),
                            extra: None,
                        },
                    ],
                ],
            ));

            let (_documents, ctx, _player, kernel_db) =
                drive_turn_with(provider, 0, kernel.clone()).await;

            let usage = kernel_db.lock().get_context_usage(ctx).unwrap().unwrap();
            assert_eq!(
                (usage.input_tokens, usage.output_tokens),
                (150, 30),
                "must equal the LAST iteration's usage only — summing (100+150, 20+30) \
                 would multiply-count the resent history"
            );
        })
        .await;
}

/// A `Done` carrying NO token counts must NOT overwrite the context's
/// good snapshot with zeros.
///
/// "The provider never told us" and "the provider said zero" are
/// different facts, and the persist is an unconditional upsert over the
/// context's single row — so conflating them DESTROYS real data. The
/// OpenAI-compatible path only learns usage from a final chunk that never
/// arrives when a stream is cancelled first (`llm/openai/stream.rs` yields
/// `None` for both counts), so before the guard a hard interrupt would
/// silently reset the dock gauge from a true "234k/1M" to "0" and leave
/// it lying until the next completed call.
///
/// Scripts exactly that: a good first round-trip, then a second whose
/// `Done` reports nothing.
#[tokio::test(flavor = "current_thread")]
async fn done_without_token_counts_does_not_clobber_a_good_snapshot() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("usage-nocounts").await);
            let provider = Provider::Mock(MockClient::new("unused").with_scripted_stream(
                vec![
                    // Round-trip 1: a real, complete measurement.
                    vec![
                        StreamEvent::ToolUse {
                            id: "call_1".into(),
                            name: "nonexistent_tool".into(),
                            input: serde_json::json!({}),
                            signature: None,
                        },
                        StreamEvent::Done {
                            stop_reason: Some("tool_use".into()),
                            input_tokens: Some(234_000),
                            output_tokens: Some(1_200),
                            extra: None,
                        },
                    ],
                    // Round-trip 2: ends with no usage reported at all —
                    // the cancelled-OpenAI-stream shape.
                    vec![
                        StreamEvent::TextStart,
                        StreamEvent::TextDelta("interrupted".into()),
                        StreamEvent::TextEnd,
                        StreamEvent::Done {
                            stop_reason: None,
                            input_tokens: None,
                            output_tokens: None,
                            extra: None,
                        },
                    ],
                ],
            ));

            let (_documents, ctx, _player, kernel_db) =
                drive_turn_with(provider, 0, kernel.clone()).await;

            let usage = kernel_db.lock().get_context_usage(ctx).unwrap().unwrap();
            assert_eq!(
                (usage.input_tokens, usage.output_tokens),
                (234_000, 1_200),
                "a usage-less Done must leave the previous snapshot intact — writing \
                 unwrap_or(0) here makes the gauge read 0 after any interrupted turn"
            );
        })
        .await;
}

/// Regression: large histories are not auto-compacted or summarized into Drift blocks.
#[tokio::test]
async fn large_history_is_never_auto_compacted() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("usage-no-compact").await);
            let provider = Provider::Mock(MockClient::new("X:1\nK:C\nCDEF|\n"));

            let (documents, ctx, _player, _kernel_db) =
                drive_turn_with(provider, 250, kernel.clone()).await;

            let blocks = documents.block_snapshots(ctx).unwrap();
            assert!(
                !blocks.iter().any(|b| b.kind == BlockKind::Drift),
                "no Drift summary should appear — nothing collapses old history anymore"
            );
            // 250 history blocks + 1 turn seed + 1 model reply.
            assert_eq!(blocks.len(), 252);
        })
        .await;
}

/// `llm.turn` records usage once at turn exit using the final call's snapshot.
/// Uses a process-wide default subscriber so cached callsite `Interest` sees it.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn turn_span_records_usage_once_with_the_final_call() {
    use std::sync::Mutex as StdMutex;
    use std::thread::ThreadId;
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
    use tracing_subscriber::registry::LookupSpan;

    #[derive(Default)]
    struct Seen {
        count: usize,
        last: Option<u64>,
        text: Option<String>,
    }
    #[derive(Default)]
    struct SpanSeen {
        name: &'static str,
        thread: Option<ThreadId>,
        fields: HashMap<String, Seen>,
    }
    #[derive(Clone, Default)]
    struct RecordCounter(Arc<StdMutex<HashMap<u64, SpanSeen>>>);
    struct Count<'a>(&'a mut HashMap<String, Seen>);
    impl Visit for Count<'_> {
        fn record_u64(&mut self, field: &Field, value: u64) {
            let seen = self.0.entry(field.name().to_string()).or_default();
            seen.count += 1;
            seen.last = Some(value);
        }
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            let seen = self.0.entry(field.name().to_string()).or_default();
            seen.count += 1;
            seen.text = Some(format!("{value:?}"));
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            let seen = self.0.entry(field.name().to_string()).or_default();
            seen.count += 1;
            seen.text = Some(value.to_string());
        }
    }
    impl<S: tracing::Subscriber + for<'a> LookupSpan<'a>> Layer<S> for RecordCounter {
        fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, _ctx: Context<'_, S>) {
            let name = attrs.metadata().name();
            if name != "llm.turn" && name != "llm.call" {
                return;
            }
            let mut spans = self.0.lock().unwrap();
            let seen = spans.entry(id.into_u64()).or_default();
            seen.name = name;
            seen.thread = Some(std::thread::current().id());
            attrs.record(&mut Count(&mut seen.fields));
        }
        fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
            let span = ctx.span(id).expect("a recorded span exists");
            if span.name() != "llm.turn" && span.name() != "llm.call" {
                return;
            }
            let mut spans = self.0.lock().unwrap();
            values.record(&mut Count(&mut spans.entry(id.into_u64()).or_default().fields));
        }
    }

    let counter = RecordCounter::default();
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry().with(counter.clone()),
    )
    .expect("this is the only global subscriber the kernel test binary installs");
    let here = std::thread::current().id();

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let kernel = Arc::new(Kernel::new_ephemeral("usage-span-once").await);
            // A callsite whose registration straddled the install above
            // may still hold the interest it computed against no
            // subscriber; recompute now that they have all landed.
            tracing::callsite::rebuild_interest_cache();
            let provider = Provider::Mock(MockClient::new("unused").with_scripted_stream(
                vec![
                    // A cut reports no usage; the span counts it apart.
                    vec![StreamEvent::Error(crate::llm::StreamError::new(crate::llm::StreamErrorKind::CapacityCut, "cut"))],
                    vec![
                        StreamEvent::ToolUse {
                            id: "call_1".into(),
                            name: "nonexistent_tool".into(),
                            input: serde_json::json!({}),
                            signature: None,
                        },
                        StreamEvent::Done {
                            stop_reason: Some("tool_use".into()),
                            input_tokens: Some(100),
                            output_tokens: Some(20),
                            extra: None,
                        },
                    ],
                    vec![
                        StreamEvent::TextStart,
                        StreamEvent::TextDelta("done".into()),
                        StreamEvent::TextEnd,
                        StreamEvent::Done {
                            stop_reason: Some("end_turn".into()),
                            input_tokens: Some(150),
                            output_tokens: Some(30),
                            extra: None,
                        },
                    ],
                ],
            ));
            drive_turn_with(provider, 0, kernel.clone()).await;
        })
        .await;

    let spans = counter.0.lock().unwrap();
    let mine: Vec<&SpanSeen> = spans
        .values()
        .filter(|s| s.thread == Some(here) && s.name == "llm.turn")
        .collect();
    assert_eq!(
        mine.len(),
        1,
        "this thread drove one turn, so one llm.turn span was created here"
    );
    let seen = &mine[0].fields;
    for field in ["context.id", "principal.id", "actor.id", "reviewer.id", "review.source"] {
        assert!(
            seen.get(field).and_then(|value| value.text.as_ref()).is_some(),
            "{field} was not recorded on llm.turn",
        );
    }
    assert_ne!(seen["principal.id"].text, seen["actor.id"].text);
    assert_ne!(seen["actor.id"].text, seen["reviewer.id"].text);
    assert_eq!(seen["actor.name"].text.as_deref(), Some("Coder"));
    assert_eq!(seen["reviewer.name"].text.as_deref(), Some("Lead"));
    assert_eq!(seen["review.source"].text.as_deref(), Some("supervisor"));
    for field in [
        "llm.usage.input_tokens",
        "llm.usage.output_tokens",
        "llm.usage.cache_read_tokens",
        "llm.usage.cache_write_tokens",
        "llm.usage.reasoning_tokens",
        "llm.response.stop_reason",
    ] {
        let s = seen
            .get(field)
            .unwrap_or_else(|| panic!("{field} was never recorded on llm.turn"));
        assert_eq!(
            s.count, 1,
            "{field} recorded {} times on one llm.turn span — the fmt layer appends \
             every record, so a per-call record grows every log line",
            s.count
        );
    }
    assert_eq!(
        seen["llm.usage.input_tokens"].last,
        Some(150),
        "the span carries the final call's usage, not the first's"
    );
    assert_eq!(seen["llm.usage.output_tokens"].last, Some(30));
    assert_eq!(seen["llm.stream_cuts"].count, 1, "one cut, recorded once at turn exit");
    assert_eq!(seen["llm.stream_cuts"].last, Some(1));

    // Per-step `llm.call` child spans record each finished call's own usage
    // without losing intermediate tool-loop steps when the turn ends.
    let mut call_inputs: Vec<u64> = spans
        .values()
        .filter(|s| s.thread == Some(here) && s.name == "llm.call")
        .filter_map(|s| s.fields.get("llm.usage.input_tokens").and_then(|f| f.last))
        .collect();
    call_inputs.sort_unstable();
    assert_eq!(call_inputs, vec![100, 150], "both completed calls recorded individually");
}

#[test]
fn total_prompt_tokens_normalizes_claude_cache_without_double_counting_others() {
    use crate::llm::{ClaudeUsageExtra, OpenAiCompatUsageExtra, UsageExtra};

    let claude_extra = Some(UsageExtra::Claude(ClaudeUsageExtra {
        cache_read_input_tokens: 900,
        cache_creation_input_tokens: 50,
        ..Default::default()
    }));
    let claude_raw = super::raw_usage(Some(50), Some(20), &claude_extra);
    assert_eq!(claude_raw.input, 50, "turns table keeps uncached input for pricing");
    assert_eq!(
        super::total_prompt_tokens(&claude_raw, &claude_extra),
        1_000,
        "telemetry normalizes Claude total prompt to miss + cache_read + cache_write"
    );

    let oai_extra = Some(UsageExtra::OpenAiCompat(OpenAiCompatUsageExtra {
        prompt_cache_hit_tokens: 900,
        prompt_cache_miss_tokens: 100,
        ..Default::default()
    }));
    let oai_raw = super::raw_usage(Some(1_000), Some(20), &oai_extra);
    assert_eq!(
        super::total_prompt_tokens(&oai_raw, &oai_extra),
        1_000,
        "OpenAI/DeepSeek input already includes cache hits"
    );
}
