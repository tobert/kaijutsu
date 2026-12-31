// Existing fixture input still uses the production startup owner.
async fn start_fixture_turn(
    kernel: &Arc<Kernel>,
    context_admission: crate::runtime::admission::ContextAdmission,
    after_block_id: &kaijutsu_types::BlockId,
    tool_ctx: crate::mcp::CallContext,
    user_principal_id: PrincipalId,
    origin: TurnOrigin,
    continuation_epoch: Option<i64>,
) -> Result<(), String> {
    let context_id = context_admission.context();
    let lease = match continuation_epoch {
        Some(_) => kernel.turns().begin_if_idle(context_id)
            .ok_or("automatic continuation found another accepted turn")?,
        None => kernel.turns().begin(context_id),
    };
    let slot = kernel.reserve_turn_slot()?;
    crate::runtime::turn_request::queue_startup(kernel, crate::runtime::turn_request::StartupRequest {
        admission: context_admission, lease,
        request: crate::runtime::turn_request::TurnRequest {
            context_id, after_block_id: *after_block_id, content: String::new(),
            principal_id: user_principal_id,
            continuation_epoch, score: None,
        },
        origin, session: tool_ctx.inv.session_id, tool_ctx: Some(tool_ctx), submit: None, joins_live_turn: false, human: None,
    }, None, slot)?.await.map_err(|_| "turn preparation stopped before replying".to_string())?
}

use super::*;
use crate::llm::MockClient;
use kaijutsu_types::{BlockId, ContextState, SessionId};
use crate::DocKind;
use std::time::Duration;

async fn fixture(mock: Option<MockClient>) -> (Arc<Kernel>, ContextId, BlockId, crate::mcp::CallContext) {
    fixture_with_slots(mock, &[("model", "mock", "mock-model")]).await
}

async fn fixture_with_slots(
    mock: Option<MockClient>,
    slot_entries: &[(&str, &str, &str)],
) -> (Arc<Kernel>, ContextId, BlockId, crate::mcp::CallContext) {
    fixture_with_timeouts(
        mock,
        slot_entries,
        kaijutsu_types::TimeoutPolicy {
            llm_idle_timeout: Duration::from_millis(100),
            ..Default::default()
        },
    )
    .await
}

async fn fixture_with_timeouts(
    mock: Option<MockClient>,
    slot_entries: &[(&str, &str, &str)],
    policy: kaijutsu_types::TimeoutPolicy,
) -> (Arc<Kernel>, ContextId, BlockId, crate::mcp::CallContext) {
    let root = std::env::temp_dir().join(format!("kj-lifetime-{}", ContextId::new().to_hex()));
    let kernel_data = root.join("kernel");
    let rc_dir = root.join("rc");
    std::fs::create_dir_all(&kernel_data).expect("create test kernel dir");
    std::fs::create_dir_all(&rc_dir).expect("create test rc dir");
    for name in ["performer", "reviewer"] {
        crate::authority_seed::write_authority_file_if_absent(
            &rc_dir,
            name,
            "version = 1\n\n[native]\ngrants = [\"*\", \"facade:*\", \"builtin.turn\", \"fork\", \"drift\", \"drive\", \"exec\", \"editor\"]\n",
        )
        .expect("seed fixture authority.toml");
    }
    let db = Arc::new(parking_lot::Mutex::new(
        crate::kernel_db::KernelDb::open(kernel_data.join("kernel.db"))
            .expect("open lifetime test kernel db"),
    ));
    let ws = db
        .lock()
        .get_or_create_default_workspace(PrincipalId::system())
        .expect("default workspace");
    let blocks = crate::block_store::shared_block_store_with_db(db.clone(), ws, PrincipalId::system());
    let kernel = Arc::new(
        Kernel::new("turn-lifetime", &kernel_data, blocks, db)
            .await
            .with_timeouts(policy)
            .with_temp_cleanup(root),
    );
    kernel
        .mount(kaijutsu_types::paths::RC_ROOT, crate::vfs::LocalBackend::new(&rc_dir))
        .await;
    let context = ContextId::new();
    let actor = PrincipalId::new();
    let reviewer = PrincipalId::new();
    kernel.blocks().create_document(context, DocKind::Conversation, None).unwrap();
    {
        let db = kernel.kernel_db().lock();
        for (id, name) in [(actor, "performer"), (reviewer, "reviewer")] {
            db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: id, name: name.into(), created_at: 0, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        // The reviewer holds the performer's supervisor.
        let supervisor = ContextId::new();
        let ws = db.get_or_create_default_workspace(reviewer).unwrap();
        db.insert_context_with_document(&crate::ContextRow {
            context_id: supervisor, label: Some("reviewer-seat".into()), system_prompt: None,
            context_state: ContextState::Live,
            created_at: 0, created_by: reviewer,
            forked_from: None, fork_kind: None, archived_at: None, workspace_id: None,
            preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None, pinned_slot: None,
            demoted_at: None, paused_at: None, origin_host: None,
            performer: None, supervisor_ctx: None, persona: None, board_id: None,
        }, ws).unwrap();
        db.insert_context(&crate::ContextRow {
            context_id: context, label: None, system_prompt: None,
            context_state: ContextState::Live,
            created_at: 0, created_by: reviewer,
            forked_from: None, fork_kind: None, archived_at: None, workspace_id: None,
            preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None, pinned_slot: None,
            demoted_at: None, paused_at: None, origin_host: None,
            performer: None, supervisor_ctx: None, persona: None, board_id: None,
        }).unwrap();
        db.update_performer(supervisor, Some(reviewer)).unwrap();
        // The performer's slots give its context a `default` slot only
        // when a mock provider is wanted; without one the binding has
        // no model.
        if mock.is_some() {
            db.seed_test_slot_entries(actor, slot_entries).unwrap();
        }
        db.update_performer(context, Some(actor)).unwrap();
        db.set_context_supervisor(context, Some(supervisor)).unwrap();
    }
    if let Some(mock) = mock {
        kernel.llm().write().await.register("mock", Arc::new(Provider::Mock(mock)));
    }
    let after = kernel.blocks().insert_block_as(context, None, None, Role::User,
        BlockKind::Text, "answer", Status::Done, ContentType::Plain, Some(reviewer)).unwrap();
    // A turn glosses a short prompt that has no summary on its own task, and
    // that write takes an armed acceptance refusal at an unpredictable
    // moment. Gloss it here so a countdown counts only the turn's writes.
    kernel.blocks().set_summary(context, &after, "answer".to_string()).unwrap();
    let call = crate::mcp::CallContext::new(reviewer, context, SessionId::new(), kernel.id())
        .with_cwd(std::path::PathBuf::from("/"));
    (kernel, context, after, call)
}

/// Wire a `KjDispatcher` with `[global] uncovered = "allow"` for tests that
/// invoke custom mock `McpServerLike` tools directly through the broker without
/// testing approval asks. Keep the returned `Arc` alive while tool calls run.
async fn wire_allow_uncovered_dispatcher(kernel: &Arc<Kernel>) -> Arc<crate::kj::KjDispatcher> {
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
    dispatcher
}

/// A live context that has no context character, so nobody
/// performs it.
fn bare_context(kernel: &Kernel, creator: PrincipalId) -> ContextId {
    let context = ContextId::new();
    kernel.blocks().create_document(context, DocKind::Conversation, None).unwrap();
    let db = kernel.kernel_db().lock();
    let ws = db.get_or_create_default_workspace(creator).unwrap();
    db.insert_context_with_document(&crate::ContextRow {
        context_id: context, label: None, system_prompt: None,
        context_state: ContextState::Live,
        created_at: 0, created_by: creator,
        forked_from: None, fork_kind: None, archived_at: None, workspace_id: None,
        preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None, pinned_slot: None,
        demoted_at: None, paused_at: None, origin_host: None,
        performer: None, supervisor_ctx: None, persona: None, board_id: None,
    }, ws).unwrap();
    context
}

/// An interactive turn as `turn_request` admits it.
fn admitted(
    kernel: &Arc<Kernel>, context_id: ContextId, after_block_id: kaijutsu_types::BlockId,
    call: &crate::mcp::CallContext, turn_lease: TurnLease,
) -> AdmittedTurn<'static> {
    AdmittedTurn {
        context_id, after_block_id, tool_ctx: call.clone(),
        user_principal_id: call.inv.principal_id, origin: TurnOrigin::Interactive,
        continuation_epoch: None, turn_lease,
        context_admission: kernel.admit_context(context_id).unwrap(), human: None,
    }
}

fn call_with(
    stop: &str, input: u64, output: u64, extra: Option<crate::llm::UsageExtra>,
) -> Vec<crate::llm::StreamEvent> {
    vec![
        crate::llm::StreamEvent::TextStart,
        crate::llm::StreamEvent::TextDelta("words".into()),
        crate::llm::StreamEvent::TextEnd,
        crate::llm::StreamEvent::Done {
            stop_reason: Some(stop.into()), input_tokens: Some(input), output_tokens: Some(output), extra,
        },
    ]
}

fn claude_extra(read: u64, write: u64) -> Option<crate::llm::UsageExtra> {
    Some(crate::llm::UsageExtra::Claude(crate::llm::ClaudeUsageExtra {
        cache_read_input_tokens: read, cache_creation_input_tokens: write, cache_creation_1h_input_tokens: 0,
        ..Default::default()
    }))
}

/// Test helper: prepare an admitted turn and stream it on a reserved `Turn` slot.
async fn spawn_admitted_turn(kernel: &Arc<Kernel>, turn: AdmittedTurn<'_>) -> Result<(), String> {
    let slot = kernel.reserve_turn_slot()?;
    let prepared = prepare_admitted_turn(kernel, turn).await?;
    let turn_id = prepared.turn_lease.id();
    let record_db = kernel.kernel_db().clone();
    let accepted = slot.spawn_with_permit(move |stop, permit| async move {
        let cancel = prepared.params.interrupt.clone();
        let mut run = Box::pin(process_llm_stream_with_permit(prepared.params, prepared.turn_lease, permit));
        tokio::select! {
            biased;
            _ = stop.cancelled() => { cancel.hard(); run.await; }
            _ = &mut run => {}
        }
    });
    if let Err(error) = accepted {
        let _ = record_db.lock().finish_turn(turn_id, kaijutsu_types::now_millis() as i64, "not_started");
        return Err(error);
    }
    Ok(())
}

/// Run one turn through the production startup and wait for it to end.
async fn run_recorded_turn(
    script: Vec<Vec<crate::llm::StreamEvent>>,
) -> (Arc<Kernel>, ContextId, kaijutsu_types::TurnId) {
    let (kernel, context, after, call) = fixture(Some(MockClient::new("unused").with_scripted_stream(script))).await;
    let mut ended = kernel.turn_flows().subscribe("turn.*");
    let lease = kernel.turns().begin(context);
    let turn_id = lease.id();
    spawn_admitted_turn(&kernel, admitted(&kernel, context, after, &call, lease)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ended.recv().await.unwrap().payload {
                TurnFlow::Completed { .. } | TurnFlow::Failed { .. } => return,
                _ => {}
            }
        }
    }).await.expect("the turn ends");
    (kernel, context, turn_id)
}

/// Every turn leaves a row naming who performed it and what answered, and
/// the row sums the provider's RAW counts over all its calls. A Claude
/// call's `input` excludes its cache tokens, so the row's input stays the
/// provider's number while the `context_usage` gauge adds the cache back.
#[tokio::test]
async fn a_turn_records_provenance_and_the_summed_raw_claude_spend() {
    let (kernel, context, turn_id) = run_recorded_turn(vec![
        call_with("length", 10, 1024, claude_extra(1000, 200)),
        call_with("end_turn", 20, 5, claude_extra(1200, 0)),
    ]).await;
    let db = kernel.kernel_db().lock();
    let turn = db.get_turn(turn_id).unwrap().expect("the turn left a row");
    let performer = db.get_context(context).unwrap().unwrap().performer.unwrap();
    assert_eq!(turn.start.context_id, context);
    assert_eq!(turn.start.performer, performer);
    assert_eq!(turn.start.role, "model", "the turn ran on the context's model slot");
    assert_eq!((turn.start.provider.as_str(), turn.start.model.as_str()), ("mock", "mock-model"));
    assert!(turn.ended_at.is_some_and(|ended| ended >= turn.start.started_at));
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(
        (turn.llm_calls, turn.input_tokens, turn.output_tokens, turn.cache_read_tokens, turn.cache_write_tokens),
        (2, 30, 1029, 2200, 200),
    );
    let gauge = db.get_context_usage(context).unwrap().unwrap();
    assert_eq!(gauge.input_tokens, 20 + 1200, "the gauge is the last call, normalized");
    assert_eq!(db.context_turn_totals(context).unwrap().input_tokens, 30);
}

/// A call whose `Done` reports no token counts spent nothing we know of:
/// it adds no call and no tokens to the turn's row, while a counted call
/// beside it does.
///
/// Falsified by a row that counts an uncounted call.
#[tokio::test]
async fn a_done_with_no_counts_adds_no_call_to_the_turn() {
    let uncounted = vec![
        crate::llm::StreamEvent::TextStart,
        crate::llm::StreamEvent::TextDelta("hi".into()),
        crate::llm::StreamEvent::TextEnd,
        crate::llm::StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None },
    ];
    let (kernel, _, turn_id) = run_recorded_turn(vec![uncounted]).await;
    let turn = kernel.kernel_db().lock().get_turn(turn_id).unwrap().unwrap();
    assert_eq!((turn.llm_calls, turn.input_tokens, turn.output_tokens), (0, 0, 0));
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"));
}

/// DeepSeek reports `input` with its cache hits already inside it, so the
/// row keeps that number and records the hits beside it, uncounted twice.
#[tokio::test]
async fn a_turn_records_deepseek_input_as_reported() {
    let extra = Some(crate::llm::UsageExtra::OpenAiCompat(crate::llm::OpenAiCompatUsageExtra {
        prompt_cache_hit_tokens: 1000, prompt_cache_miss_tokens: 100, reasoning_tokens: 50,
        prompt_cache_write_tokens: 0, ..Default::default()
    }));
    let (kernel, context, turn_id) = run_recorded_turn(vec![call_with("end_turn", 1100, 80, extra)]).await;
    let db = kernel.kernel_db().lock();
    let turn = db.get_turn(turn_id).unwrap().unwrap();
    assert_eq!(
        (turn.input_tokens, turn.output_tokens, turn.cache_read_tokens, turn.cache_write_tokens, turn.reasoning_tokens),
        (1100, 80, 1000, 0, 50),
    );
    assert_eq!(db.get_context_usage(context).unwrap().unwrap().input_tokens, 1100);
}

#[test]
fn raw_usage_keeps_each_providers_own_input() {
    use crate::llm::{ClaudeUsageExtra, OpenAiCompatUsageExtra, UsageExtra};
    let claude = raw_usage(Some(10), Some(5), &Some(UsageExtra::Claude(ClaudeUsageExtra {
        cache_read_input_tokens: 1000, cache_creation_input_tokens: 200, cache_creation_1h_input_tokens: 150,
        ..Default::default() })));
    assert_eq!(claude, crate::RawUsage { input: 10, output: 5, cache_read: 1000, cache_write: 200, cache_write_1h: 150, reasoning: 0 });
    let deepseek = raw_usage(Some(1100), Some(5), &Some(UsageExtra::OpenAiCompat(OpenAiCompatUsageExtra {
        prompt_cache_hit_tokens: 1000, prompt_cache_miss_tokens: 100, reasoning_tokens: 7, prompt_cache_write_tokens: 0, ..Default::default() })));
    assert_eq!(deepseek, crate::RawUsage { input: 1100, output: 5, cache_read: 1000, cache_write: 0, cache_write_1h: 0, reasoning: 7 });
    let alibaba = raw_usage(Some(3019), Some(104), &Some(UsageExtra::OpenAiCompat(OpenAiCompatUsageExtra {
        prompt_cache_hit_tokens: 1024, prompt_cache_miss_tokens: 1995, reasoning_tokens: 0, prompt_cache_write_tokens: 1500, ..Default::default() })));
    assert_eq!(alibaba, crate::RawUsage { input: 3019, output: 104, cache_read: 1024, cache_write: 1500, cache_write_1h: 0, reasoning: 0 });
    assert_eq!(raw_usage(None, None, &None), crate::RawUsage::default());
}

/// A turn whose start cannot be recorded does not run: the refusal names
/// the record, and no provider call is made.
#[tokio::test]
async fn a_turn_whose_record_cannot_start_is_refused() {
    let (kernel, context, after, call) = fixture(Some(MockClient::new("unused").with_scripted_stream(vec![]))).await;
    let lease = kernel.turns().begin(context);
    let performer = kernel.kernel_db().lock().get_context(context).unwrap().unwrap().performer.unwrap();
    kernel.kernel_db().lock().begin_turn(&crate::TurnStart {
        turn_id: lease.id(), context_id: context, performer, role: "default".into(),
        provider: "mock".into(), model: "mock-model".into(), started_at: 1,
    }).unwrap();
    let error = spawn_admitted_turn(&kernel, admitted(&kernel, context, after, &call, lease)).await.unwrap_err();
    assert!(error.contains("turn record"), "{error}");
    assert!(!kernel.turn_in_flight(context));
}

/// A count that cannot be written fails the turn and says why, where the
/// transcript and the failure event both carry it.
#[tokio::test]
async fn a_turn_whose_spend_cannot_be_recorded_fails_loudly() {
    let (kernel, context, after, call) = fixture(Some(
        MockClient::new("unused").with_scripted_stream(vec![call_with("end_turn", 10, 5, None)]))).await;
    let session = kernel.turns().conversations().get_or_create(context);
    let held = session.lock().await;
    let mut failed = kernel.turn_flows().subscribe("turn.*");
    let lease = kernel.turns().begin(context);
    let turn_id = lease.id();
    spawn_admitted_turn(&kernel, admitted(&kernel, context, after, &call, lease)).await.unwrap();
    // The row is closed under the running turn, so its first count has nowhere to land.
    kernel.kernel_db().lock().finish_turn(turn_id, 1, "end_turn").unwrap();
    drop(held);
    let error = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let TurnFlow::Failed { error, .. } = failed.recv().await.unwrap().payload { return error; }
        }
    }).await.expect("the turn fails");
    // The failed count and the failed close each say so.
    assert_eq!(error.matches("turn record").count(), 2, "{error}");
    assert!(kernel.blocks().block_snapshots(context).unwrap().iter()
        .any(|b| b.status == Status::Error && b.content.contains("turn record")), "the transcript carries it");
}

#[tokio::test]
async fn dropped_prompt_preparation_wait_keeps_its_live_turn() {
    let (kernel, context, after, call) = fixture(Some(MockClient::new("owned preparation"))).await;
    let admission = kernel.admit_context(context).unwrap();
    let held = kernel.llm().write().await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let mut startup = Box::pin(start_fixture_turn(&kernel, admission,
        &after, call.clone(), call.inv.principal_id, TurnOrigin::Interactive, None));
    assert!(futures::poll!(&mut startup).is_pending());
    assert!(kernel.turn_in_flight(context), "accepted preparation owns its turn before provider selection");
    drop(startup);
    drop(held);
    tokio::time::timeout(Duration::from_secs(3), completed.recv()).await
        .expect("caller drop must not discard accepted preparation").unwrap();
    kernel.shutdown_runtime_worker().await.unwrap();
    assert!(kernel.blocks().block_snapshots(context).unwrap().iter().any(|block|
        block.role == Role::Model && block.content == "owned preparation" && block.status == Status::Done));
    assert!(!kernel.turn_in_flight(context));
}

#[tokio::test]
async fn shutdown_settles_prompt_preparation_without_provider_selection() {
    let (kernel, context, after, call) = fixture(Some(MockClient::new("must not start"))).await;
    let admission = kernel.admit_context(context).unwrap();
    let held = kernel.llm().write().await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let mut startup = Box::pin(start_fixture_turn(&kernel, admission,
        &after, call.clone(), call.inv.principal_id, TurnOrigin::Interactive, None));
    assert!(futures::poll!(&mut startup).is_pending());
    tokio::time::timeout(Duration::from_secs(3), kernel.shutdown_runtime_worker()).await.unwrap().unwrap();
    let error = tokio::time::timeout(Duration::from_secs(1), startup).await
        .expect("shutdown owns pending preparation").unwrap_err();
    assert!(error.contains("shut down"), "{error}");
    let event = tokio::time::timeout(Duration::from_secs(1), completed.recv()).await.unwrap().unwrap();
    assert!(matches!(event.payload, TurnFlow::Completed {
        origin: TurnOrigin::Interactive, reason: TurnStopReason::Cancelled { immediate: true }, .. }));
    assert!(!kernel.turn_in_flight(context));
    drop(held);
}

#[tokio::test]
async fn hard_interrupt_settles_prompt_preparation_without_provider_selection() {
    let (kernel, context, after, call) = fixture(Some(MockClient::new("must not start"))).await;
    let held = kernel.llm().write().await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let mut startup = Box::pin(start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(),
        &after, call.clone(), call.inv.principal_id, TurnOrigin::Interactive, None));
    assert!(futures::poll!(&mut startup).is_pending());
    assert!(kernel.turns().interrupt(context, true));
    assert!(tokio::time::timeout(Duration::from_secs(1), startup).await.unwrap().is_err());
    let event = tokio::time::timeout(Duration::from_secs(1), completed.recv()).await.unwrap().unwrap();
    assert!(matches!(event.payload, TurnFlow::Completed {
        reason: TurnStopReason::Cancelled { immediate: true }, .. }));
    assert!(!kernel.turn_in_flight(context));
    kernel.shutdown_runtime_worker().await.unwrap();
    drop(held);
}

#[tokio::test]
async fn accepted_model_preparation_can_finish_after_archive() {
    let (kernel, context, after, call) = fixture(Some(MockClient::new("accepted answer"))).await;
    let held = kernel.llm().write().await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let startup = start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(),
        &after, call.clone(), call.inv.principal_id, TurnOrigin::Interactive, None);
    tokio::pin!(startup);
    assert!(futures::poll!(&mut startup).is_pending(), "provider preparation is paused after admission");
    kernel.kernel_db().lock().archive_context(context).unwrap();
    drop(held);
    startup.await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), completed.recv()).await.unwrap().unwrap();
    kernel.shutdown_runtime_worker().await.unwrap();
    assert!(kernel.blocks().block_snapshots(context).unwrap().iter().any(|block|
        block.role == Role::Model && block.content == "accepted answer" && block.status == Status::Done));
    assert!(kernel.kernel_db().lock().get_context(context).unwrap().unwrap().is_archived());
}

#[tokio::test]
async fn context_interrupt_cancels_all_queued_turns() {
    // Any provider entry panics: both turns must cancel while the lock is held.
    let (kernel, context, after, call) = fixture(Some(
        MockClient::new("").with_scripted_stream(vec![]))).await;
    let session = kernel.turns().conversations().get_or_create(context);
    let held = session.lock().await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    for _ in 0..2 {
        start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
            call.inv.principal_id, TurnOrigin::Interactive, None).await.unwrap();
    }
    assert_eq!(kernel.turns().active_count(context), 2);
    assert!(kernel.turns().interrupt(context, true));
    for _ in 0..2 {
        let event = tokio::time::timeout(Duration::from_secs(3), completed.recv()).await
            .expect("every queued turn must observe interruption").unwrap();
        assert!(matches!(event.payload, TurnFlow::Completed {
            reason: TurnStopReason::Cancelled { immediate: true }, ..
        }));
    }
    assert!(!kernel.turn_in_flight(context));
    assert!(completed.try_recv().is_none());
    drop(held);
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn score_turn_keeps_its_admitted_target_and_validates_its_seed() {
    use super::super::turn_request::{TurnAdmission, TurnRequest};
    use kaijutsu_hyoushigi::{Disposition, Fallback, FallbackReason, Readiness, TickClock};
    use kaijutsu_types::{Tick, TrackId};
    for changed_seed in [false, true] {
        let (kernel, context, after, call) = fixture(Some(MockClient::new("X:1\nK:C\nCDEF|\n"))).await;
        let track = TrackId::new("score-admission").unwrap();
        let timeline = kernel.arm_track_timeline(track.clone(), TickClock::default(), Tick::ZERO);
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let TurnAdmission::Accepted { turn_id, work_id: Some(work) } = kernel.request_turn(TurnRequest {
            context_id: context, after_block_id: after.clone(), content: String::new(),
            principal_id: call.inv.principal_id, continuation_epoch: None,
            score: Some(crate::hyoushigi::model::ScoreIntent { track, start: Tick::new(10), fallback: Fallback::Skip }),
        }).unwrap() else { panic!("score admission must return its work ID") };
        assert_eq!(timeline.lock().status(work).unwrap().started_at, Some(Tick::ZERO));
        let event = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        assert_eq!(event.payload.turn_id(), turn_id);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                {
                    let mut tl = timeline.lock();
                    tl.advance_to(Tick::new(4));
                    if tl.status(work).unwrap().readiness == Readiness::Ready { break; }
                    assert_ne!(tl.status(work).unwrap().readiness, Readiness::Failed, "{:?}", tl.status(work));
                }
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        if changed_seed { kernel.blocks().set_excluded(context, &after, true).unwrap(); }
        let mut tl = timeline.lock();
        tl.advance_to(Tick::new(9));
        let status = tl.status(work).unwrap();
        assert_eq!(status.start, Tick::new(10));
        assert_eq!(status.attempt, 1);
        if changed_seed {
            assert!(matches!(status.disposition, Some(Disposition::Fallback { reason: FallbackReason::InvalidBasis, .. })));
            assert!(tl.committed().is_empty());
        } else {
            assert!(matches!(status.disposition, Some(Disposition::Committed { .. })));
            assert_eq!(tl.committed().len(), 1);
        }
        drop(tl);
        kernel.shutdown_runtime_worker().await.unwrap();
    }
}

/// Timed turns end with `MaxTokens` at the first output ceiling without continuing.
#[tokio::test]
async fn a_timed_turn_ends_at_its_first_output_ceiling() {
    use super::super::turn_request::{TurnAdmission, TurnRequest};
    use kaijutsu_hyoushigi::{Fallback, TickClock};
    use kaijutsu_types::{Tick, TrackId};
    let truncated = vec![
        StreamEvent::TextStart,
        StreamEvent::TextDelta("X:1\nK:C\nCD".into()),
        StreamEvent::TextEnd,
        StreamEvent::Done {
            stop_reason: Some("length".into()),
            input_tokens: Some(10),
            output_tokens: Some(1024),
            extra: None,
        },
    ];
    let (kernel, context, after, call) = fixture(Some(
        MockClient::new("unused").with_scripted_stream(vec![truncated]),
    ))
    .await;
    let track = TrackId::new("timed-ceiling").unwrap();
    let _timeline = kernel.arm_track_timeline(track.clone(), TickClock::default(), Tick::ZERO);
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let TurnAdmission::Accepted { .. } = kernel.request_turn(TurnRequest {
        context_id: context, after_block_id: after, content: String::new(),
        principal_id: call.inv.principal_id, continuation_epoch: None,
        score: Some(crate::hyoushigi::model::ScoreIntent {
            track, start: Tick::new(10), fallback: Fallback::Skip,
        }),
    }).unwrap() else { panic!("score admission must be accepted") };

    let event = tokio::time::timeout(Duration::from_secs(5), completed.recv())
        .await.unwrap().unwrap();
    assert!(matches!(event.payload, TurnFlow::Completed {
        reason: TurnStopReason::MaxTokens, .. }), "{:?}", event.payload);
    assert!(
        !kernel.blocks().block_snapshots(context).unwrap().iter()
            .any(|block| block.kind == BlockKind::Notification),
        "a beat's turn is not continued, so it gets no notice"
    );
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn score_capacity_and_cancellation_belong_to_one_turn() {
    use super::super::turn_request::{TurnAdmission, TurnRequest};
    use kaijutsu_hyoushigi::{Fallback, TickClock, Timeline};
    use kaijutsu_types::{Tick, TrackId};
    let (kernel, context, after, call) = fixture(Some(MockClient::new("").with_scripted_stream(vec![]))).await;
    let session = kernel.turns().conversations().get_or_create(context);
    let held = session.lock().await;
    let track = TrackId::new("bounded-score").unwrap();
    let timeline = kernel.arm_track_timeline(track.clone(), TickClock::default(), Tick::ZERO);
    *timeline.lock() = Timeline::with_capacity(TickClock::default(), std::num::NonZeroUsize::new(1).unwrap());
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let request = TurnRequest {
        context_id: context, after_block_id: after, content: String::new(),
        principal_id: call.inv.principal_id, continuation_epoch: None,
        score: Some(crate::hyoushigi::model::ScoreIntent { track, start: Tick::new(10), fallback: Fallback::Skip }),
    };
    let TurnAdmission::Accepted { turn_id, work_id: Some(work) } = kernel.request_turn(request.clone()).unwrap()
        else { panic!("expected score admission") };
    let TurnAdmission::Accepted { turn_id: other, .. } = kernel.request_turn(TurnRequest { score: None, ..request.clone() }).unwrap()
        else { panic!("expected ordinary admission") };
    assert!(kernel.request_turn(request).unwrap_err().contains("capacity"));
    assert_eq!(kernel.turns().active_count(context), 2);
    assert!(timeline.lock().cancel(work));
    let event = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    assert_eq!(event.payload.turn_id(), turn_id);
    assert_eq!(kernel.turns().active_count(context), 1, "score cancellation must leave the unrelated queued turn alive");
    assert!(kernel.turns().interrupt(context, true));
    let event = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    assert_eq!(event.payload.turn_id(), other);
    assert_eq!(timeline.lock().future_len(), 0);
    assert!(!kernel.turn_in_flight(context));
    drop(held);
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn score_is_never_placed_when_runtime_admission_is_closed() {
    use super::super::turn_request::TurnRequest;
    use kaijutsu_hyoushigi::{Fallback, TickClock};
    use kaijutsu_types::{Tick, TrackId};
    let (kernel, context, after, call) = fixture(None).await;
    let track = TrackId::new("closed-runtime").unwrap();
    let timeline = kernel.arm_track_timeline(track.clone(), TickClock::default(), Tick::ZERO);
    kernel.shutdown_runtime_worker().await.unwrap();
    assert!(kernel.request_turn(TurnRequest {
        context_id: context, after_block_id: after, content: String::new(),
        principal_id: call.inv.principal_id, continuation_epoch: None,
        score: Some(crate::hyoushigi::model::ScoreIntent { track, start: Tick::new(10), fallback: Fallback::Skip }),
    }).is_err());
    assert_eq!(timeline.lock().future_len(), 0);
    assert!(timeline.lock().statuses().is_empty(), "a refused reservation must place nothing on the timeline");
    assert!(!kernel.turn_in_flight(context));
}

#[tokio::test]
async fn score_malformed_output_is_quarantined_with_anchored_feedback() {
    use super::super::turn_request::{TurnAdmission, TurnRequest};
    use kaijutsu_hyoushigi::{Fallback, Readiness, TickClock};
    use kaijutsu_types::{Tick, TrackId};
    let (kernel, context, after, call) = fixture(Some(MockClient::new("this is not music"))).await;
    let track = TrackId::new("bad-score").unwrap();
    let timeline = kernel.arm_track_timeline(track.clone(), TickClock::default(), Tick::ZERO);
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let TurnAdmission::Accepted { work_id: Some(work), .. } = kernel.request_turn(TurnRequest {
        context_id: context, after_block_id: after, content: String::new(),
        principal_id: call.inv.principal_id, continuation_epoch: None,
        score: Some(crate::hyoushigi::model::ScoreIntent { track, start: Tick::new(10), fallback: Fallback::Skip }),
    }).unwrap() else { panic!("expected score admission") };
    let event = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    let TurnFlow::Completed { output_block_id: Some(output), .. } = event.payload else { panic!("model output") };
    let block = kernel.blocks().get_block_snapshot(context, &output).unwrap().unwrap();
    assert!(block.excluded, "malformed output must not teach the next turn its bad notation");
    let errors: Vec<_> = kernel.blocks().block_snapshots(context).unwrap().into_iter()
        .filter(|b| b.kind == BlockKind::Error).collect();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].parent_id, Some(output));
    assert_eq!(errors[0].id.principal_id, output.principal_id);
    timeline.lock().advance_to(Tick::new(4));
    assert_eq!(timeline.lock().status(work).unwrap().readiness, Readiness::Failed);
    timeline.lock().advance_to(Tick::new(10));
    assert!(timeline.lock().committed().is_empty());
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn score_deadline_cancels_a_queued_turn_without_rescheduling_it() {
    use super::super::turn_request::{TurnAdmission, TurnRequest};
    use kaijutsu_hyoushigi::{Disposition, Fallback, FallbackReason, TickClock};
    use kaijutsu_types::{Tick, TrackId};
    let (kernel, context, after, call) = fixture(Some(MockClient::new("").with_scripted_stream(vec![]))).await;
    let session = kernel.turns().conversations().get_or_create(context);
    let held = session.lock().await;
    let track = TrackId::new("missed-score").unwrap();
    let timeline = kernel.arm_track_timeline(track.clone(), TickClock::default(), Tick::ZERO);
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let TurnAdmission::Accepted { work_id: Some(work), .. } = kernel.request_turn(TurnRequest {
        context_id: context, after_block_id: after, content: String::new(),
        principal_id: call.inv.principal_id, continuation_epoch: None,
        score: Some(crate::hyoushigi::model::ScoreIntent { track, start: Tick::new(10), fallback: Fallback::Skip }),
    }).unwrap() else { panic!("expected score admission") };
    timeline.lock().advance_to(Tick::new(10));
    let event = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    assert!(matches!(event.payload, TurnFlow::Completed { reason: TurnStopReason::Cancelled { immediate: true }, .. }));
    assert!(!kernel.turn_in_flight(context));
    {
        let mut tl = timeline.lock();
        tl.advance_to(Tick::new(100));
        assert!(matches!(tl.status(work).unwrap().disposition,
            Some(Disposition::Fallback { reason: FallbackReason::DeadlineMissed, .. })));
        assert!(tl.committed().is_empty());
        assert_eq!(tl.future_len(), 0);
    }
    drop(held);
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn headless_turn_ids_survive_queuing_and_cancellation() {
    use super::super::turn_request::TurnRequest;
    let (kernel, context, after, call) = fixture(Some(
        MockClient::new("").with_scripted_stream(vec![]))).await;
    let session = kernel.turns().conversations().get_or_create(context);
    let held = session.lock().await;
    let mut events = kernel.turn_flows().subscribe("turn.*");
    let mut ids = std::collections::HashSet::new();
    for _ in 0..2 {
        kernel.request_turn(TurnRequest {
            score: None,
            context_id: context, after_block_id: after.clone(), content: String::new(),
            principal_id: call.inv.principal_id, continuation_epoch: None,
        }).unwrap();
        let requested = serde_json::to_value(events.try_recv().unwrap().payload).unwrap();
        let id = requested["Requested"]["turn_id"].as_str()
            .expect("admission must identify its own turn").to_owned();
        assert!(ids.insert(id), "overlapping turns must have distinct IDs");
    }
    assert_eq!(kernel.turns().active_count(context), 2);
    kernel.turns().interrupt(context, true);
    for _ in 0..2 {
        let event = tokio::time::timeout(Duration::from_secs(3), events.recv()).await.unwrap().unwrap();
        assert!(matches!(event.payload, TurnFlow::Completed {
            reason: TurnStopReason::Cancelled { immediate: true }, ..
        }), "{:?}", event.payload);
        let completed = serde_json::to_value(event.payload).unwrap();
        assert!(ids.remove(completed["Completed"]["turn_id"].as_str().unwrap()),
            "terminal event must identify exactly one admitted turn");
    }
    assert!(ids.is_empty());
    assert!(!kernel.turn_in_flight(context));
    drop(held);
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn shutdown_before_headless_startup_settles_the_admitted_id() {
    use super::super::turn_request::{TurnAdmission, TurnRequest};
    let (kernel, context, after, call) = fixture(None).await;
    // Hold the whole pool before it can poll admission.
    let releases = crate::kj::test_helpers::park_runtime_pool(&kernel).await;
    let mut events = kernel.turn_flows().subscribe("turn.*");
    let TurnAdmission::Accepted { turn_id: id, .. } = kernel.request_turn(TurnRequest {
        score: None,
        context_id: context, after_block_id: after, content: String::new(),
        principal_id: call.inv.principal_id, continuation_epoch: None,
    }).unwrap() else { panic!("explicit request must be admitted") };
    assert_eq!(events.try_recv().unwrap().payload.turn_id(), id);
    kernel.stop_runtime_worker();
    drop(releases);
    kernel.shutdown_runtime_worker().await.unwrap();
    let event = events.try_recv().expect("accepted startup must settle during shutdown");
    assert_eq!(event.payload.turn_id(), id);
    assert!(matches!(event.payload, TurnFlow::Completed {
        reason: TurnStopReason::Cancelled { immediate: true }, .. }));
    assert!(!kernel.turn_in_flight(context));
    assert!(events.try_recv().is_none());
}

#[tokio::test]
async fn headless_startup_failure_follows_requested_and_releases_ownership() {
    use super::super::turn_request::{TurnAdmission, TurnRequest};
    let (kernel, context, after, call) = fixture(None).await;
    let mut events = kernel.turn_flows().subscribe("turn.*");
    let admission = kernel.request_turn(TurnRequest {
        score: None,
        context_id: context, after_block_id: after, content: String::new(),
        principal_id: call.inv.principal_id, continuation_epoch: None,
    }).unwrap();
    let TurnAdmission::Accepted { turn_id: admitted_id, .. } = admission else { panic!("turn was not admitted") };
    let first = events.recv().await.unwrap();
    assert!(matches!(first.payload, TurnFlow::Requested { .. }));
    assert_eq!(first.payload.turn_id(), admitted_id);
    let requested = serde_json::to_value(first.payload).unwrap();
    let id = requested["Requested"]["turn_id"].as_str().expect("startup owns an admitted turn ID");
    let last = tokio::time::timeout(Duration::from_secs(3), events.recv()).await
        .expect("startup refusal must reach observers").unwrap();
    assert!(matches!(last.payload, TurnFlow::Failed { .. }));
    assert_eq!(serde_json::to_value(last.payload).unwrap()["Failed"]["turn_id"], id);
    assert!(!kernel.turn_in_flight(context));
    kernel.shutdown_runtime_worker().await.unwrap();
    assert!(events.try_recv().is_none());
}

/// A submit to a context with no performer is refused before anything
/// commits: the draft stays as typed, and no user or error block lands.
/// The caller's "it failed" is then the whole truth.
#[tokio::test]
async fn a_submit_without_a_performer_is_refused_before_the_input_commits() {
    let (kernel, _performed, _after, call) = fixture(Some(MockClient::new(""))).await;
    let player = call.inv.principal_id;
    let context = bare_context(&kernel, player);
    kernel.blocks().edit_draft(context, player, 0, "keep me", 0).unwrap();
    let landed = kernel.blocks().non_draft_snapshots(context).unwrap().len();

    let error = crate::runtime::prompt::submit(&kernel, context, player, SessionId::new(),
        crate::runtime::prompt::PromptSource::Draft { edge: None }).await.unwrap_err().to_string();
    assert!(error.contains("No performer assigned"), "{error}");
    let draft = kernel.blocks().draft_block(context, player).unwrap().expect("the draft survives");
    assert_eq!(draft.content, "keep me");
    assert_eq!(kernel.blocks().non_draft_snapshots(context).unwrap().len(), landed, "nothing landed");

    let error = crate::runtime::prompt::submit(&kernel, context, player, SessionId::new(),
        crate::runtime::prompt::PromptSource::Text { content: "typed".into() }).await.unwrap_err().to_string();
    assert!(error.contains("No performer assigned"), "{error}");
    assert_eq!(kernel.blocks().non_draft_snapshots(context).unwrap().len(), landed, "nothing landed");
    assert!(!kernel.turn_in_flight(context));
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// Once the input commits, the submit has happened: a turn that then
/// fails to start is reported once in the transcript and as
/// `TurnFlow::Failed`, and the submit returns the input's block.
#[tokio::test]
async fn a_turn_that_fails_after_the_input_commits_still_returns_the_input() {
    let (kernel, context, _after, call) = fixture(None).await;
    let mut flows = kernel.turn_flows().subscribe("turn.*");
    let block = crate::runtime::prompt::submit(&kernel, context, call.inv.principal_id, SessionId::new(),
        crate::runtime::prompt::PromptSource::Text { content: "landed".into() }).await
        .expect("the input landed, so the submit succeeded");

    let failed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let TurnFlow::Failed { .. } = flows.recv().await.unwrap().payload {
                return;
            }
        }
    }).await;
    assert!(failed.is_ok(), "observers learn the turn failed");
    let blocks = kernel.blocks().non_draft_snapshots(context).unwrap();
    assert!(blocks.iter().any(|b| b.id == block && b.content == "landed"));
    let errors: Vec<_> = blocks.iter().filter(|b| b.status == Status::Error).map(|b| &b.content).collect();
    assert_eq!(errors.len(), 1, "one record of the failed startup: {errors:?}");
    assert!(errors[0].contains("runs no model"), "{errors:?}");
    assert!(errors[0].contains("kj character model set") && errors[0].contains("kj context rotate"),
        "the error's summary says how to give the character a model: {errors:?}");
    assert!(!kernel.turn_in_flight(context));
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// A context with a supervisor but no performer names the missing
/// performer, not the reviewer walk that cannot start without one, and
/// a headless turn's transcript carries the same text, once.
#[tokio::test]
async fn a_context_without_a_performer_names_the_missing_performer() {
    let (kernel, _performed, _after, call) = fixture(Some(MockClient::new(""))).await;
    let context = bare_context(&kernel, call.inv.principal_id);
    let after = kernel.blocks().insert_block_as(context, None, None, Role::User,
        BlockKind::Text, "answer", Status::Done, ContentType::Plain, Some(call.inv.principal_id)).unwrap();
    let error = spawn_admitted_turn(&kernel, admitted(&kernel, context, after, &call, kernel.turns().begin(context))).await.unwrap_err();
    assert!(error.contains("No performer assigned"), "{error}");
    assert!(!error.contains("no reviewer"), "{error}");

    // A headless request has no submit to refuse up front, so startup
    // records the refusal (`turn_request::report_failure`).
    use super::super::turn_request::{TurnAdmission, TurnRequest};
    let mut flows = kernel.turn_flows().subscribe("turn.*");
    let admission = kernel.request_turn(TurnRequest {
        score: None,
        context_id: context, after_block_id: after, content: String::new(),
        principal_id: call.inv.principal_id, continuation_epoch: None,
    }).unwrap();
    assert!(matches!(admission, TurnAdmission::Accepted { .. }));
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let TurnFlow::Failed { .. } = flows.recv().await.unwrap().payload {
                return;
            }
        }
    }).await.expect("the refused turn is reported");
    let recorded = kernel.blocks().block_snapshots(context).unwrap().into_iter()
        .filter(|block| block.status == Status::Error && block.content.contains("No performer assigned"))
        .count();
    assert_eq!(recorded, 1, "the refusal is recorded in the transcript once");
    assert!(!kernel.turn_in_flight(context));
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn accepted_inference_survives_signoff_and_a_new_explicit_epoch() {
    for signoff in [true, false] {
        let (kernel, context, after, call) = fixture(Some(MockClient::new("accepted answer"))).await;
        let session = kernel.turns().conversations().get_or_create(context);
        let held = session.lock().await;
        let mut events = kernel.turn_flows().subscribe("turn.*");
        start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
            call.inv.principal_id, TurnOrigin::Interactive, None).await.unwrap();
        {
            let db = kernel.kernel_db().lock();
            let now = kaijutsu_types::now_millis() as i64;
            if signoff { db.sign_off_continuation(context, now).unwrap(); }
            else { db.begin_continuation(context, now).unwrap(); }
        }
        drop(held);
        let terminal = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let event = events.recv().await.unwrap();
                if matches!(event.payload, TurnFlow::Completed { .. } | TurnFlow::Failed { .. }) { break event.payload; }
            }
        }).await.unwrap();
        assert!(matches!(terminal, TurnFlow::Completed { output_block_id: Some(_), .. }), "{signoff}: {terminal:?}");
        let unstamped: bool = kernel.kernel_db().lock().conn_for_ledger().query_row(
            "SELECT last_request_at IS NULL FROM context_continuations WHERE context_id=?1",
            [context.as_bytes().as_slice()], |row| row.get(0),
        ).unwrap();
        assert!(unstamped, "an old turn cannot refresh a closed or newer window");
        kernel.shutdown_runtime_worker().await.unwrap();
    }
}

#[tokio::test]
async fn automatic_admission_leaves_an_existing_turn_in_charge() {
    use super::super::turn_request::{TurnAdmission, TurnRequest};
    let (kernel, context, after, call) = fixture(None).await;
    let existing = kernel.turns().begin(context);
    let mut events = kernel.turn_flows().subscribe("turn.*");
    assert_eq!(kernel.request_turn(TurnRequest {
        score: None,
        context_id: context, after_block_id: after, content: String::new(),
        principal_id: call.inv.principal_id, continuation_epoch: Some(1),
    }).unwrap(), TurnAdmission::AlreadyActive);
    assert_eq!(kernel.turns().active_count(context), 1);
    assert!(events.try_recv().is_none());
    drop(existing);
    assert!(!kernel.turn_in_flight(context));
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// A context with no `model` slot has no model. The turn refuses before
/// any provider work, naming the character and the fix, even with a
/// provider registered and a `distill` slot that could answer.
///
/// Falsified by a turn that falls back to any registered provider or to
/// another slot.
#[tokio::test]
async fn a_turn_whose_context_has_no_model_slot_refuses_naming_the_fix() {
    let (kernel, context, _after, call) = fixture(None).await;
    kernel.llm().write().await.register("mock", Arc::new(Provider::Mock(MockClient::new("unused"))));
    let successor = ContextId::new();
    kernel.blocks().create_document(successor, DocKind::Conversation, None).unwrap();
    {
        let db = kernel.kernel_db().lock();
        let performer = db.get_context(context).unwrap().unwrap().performer.unwrap();
        // A character with a distill slot and no model.
        db.seed_test_slots(performer, "mock", "mock-model", &["distill"]).unwrap();
        let ws = db.get_or_create_default_workspace(performer).unwrap();
        db.insert_context_with_document(&crate::ContextRow {
            context_id: successor, label: None, system_prompt: None,
            context_state: ContextState::Live, created_at: 0, created_by: performer,
            forked_from: None, fork_kind: None, archived_at: None, workspace_id: None,
            preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None, pinned_slot: None,
            demoted_at: None, paused_at: None, origin_host: None,
            performer: None, supervisor_ctx: None, persona: None, board_id: None,
        }, ws).unwrap();
        let supervisor = db.supervisor_of(context).unwrap();
        db.write_context_character(successor, performer, supervisor, None).unwrap();
    }
    let after = kernel.blocks().insert_block_as(successor, None, None, Role::User,
        BlockKind::Text, "answer", Status::Done, ContentType::Plain, Some(call.inv.principal_id)).unwrap();
    let error = start_fixture_turn(&kernel, kernel.admit_context(successor).unwrap(), &after, call.clone(),
        call.inv.principal_id, TurnOrigin::Interactive, None).await.unwrap_err();
    assert!(error.contains("performer"), "names the character: {error}");
    assert!(error.contains("has no model"), "says what is missing: {error}");
    assert!(error.contains("kj character model set") && error.contains("<backend>/<model>") && error.contains("kj context rotate"), "names the fix: {error}");
    assert!(kernel.kernel_db().lock().list_turns(successor, 5).unwrap().is_empty(), "no turn was recorded");
}

#[tokio::test]
async fn rejected_startup_leaves_no_interrupt() {
    let (kernel, context, after, call) = fixture(None).await;
    let error = start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
        call.inv.principal_id, TurnOrigin::Interactive, None).await.unwrap_err();
    assert!(error.contains("runs no model"), "{error}");
    assert!(kernel.turns().active_count(context) == 0, "no task owns this interrupt");
    assert!(!kernel.turn_in_flight(context));
}

#[tokio::test]
async fn accepted_turn_survives_submitting_localset() {
    let (kernel, context, after, call) = fixture(Some(MockClient::new("durable answer"))).await;
    let session = kernel.turns().conversations().get_or_create(context);
    let held = session.lock().await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let local = tokio::task::LocalSet::new();
    local.run_until(start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
        call.inv.principal_id, TurnOrigin::Interactive, None)).await.unwrap();
    assert!(kernel.turn_in_flight(context));
    drop(local);
    drop(held);
    let event = tokio::time::timeout(Duration::from_secs(3), completed.recv()).await
        .expect("accepted turn must outlive its submitter").unwrap();
    assert!(matches!(event.payload, TurnFlow::Completed { output_block_id: Some(_), .. }));
    kernel.shutdown_runtime_worker().await.unwrap();
    assert!(!kernel.turn_in_flight(context));
    assert!(kernel.turns().active_count(context) == 0);
    assert!(completed.try_recv().is_none());
}

#[tokio::test]
async fn shutdown_joins_cancelled_turn_and_removes_interrupt() {
    let mock = MockClient::new("").with_scripted_stream(vec![vec![]]).hangs_when_exhausted();
    let (kernel, context, after, call) = fixture(Some(mock)).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let local = tokio::task::LocalSet::new();
    local.run_until(async {
        start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
            call.inv.principal_id, TurnOrigin::Interactive, None).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), kernel.shutdown_runtime_worker()).await
            .expect("shutdown must drain accepted turns").unwrap();
    }).await;
    assert!(!kernel.turn_in_flight(context), "shutdown left a live turn");
    assert!(kernel.turns().active_count(context) == 0);
    assert!(matches!(completed.try_recv().map(|event| event.payload), Some(TurnFlow::Completed {
        reason: TurnStopReason::Cancelled { immediate: true }, ..
    })));
    assert!(completed.try_recv().is_none());
}

#[tokio::test]
async fn interrupted_stream_settles_only_the_blocks_owned_by_its_turn() {
    use super::super::turn_request::TurnRequest;
    for (ending, thinking) in ["panic", "error", "eof", "cancel"].into_iter().flat_map(|ending| [false, true].map(|thinking| (ending, thinking))) {
        let partial = if thinking { "unfinished thought" } else { "unfinished text" };
        let mut events = vec![
            StreamEvent::TextStart, StreamEvent::TextDelta("finished text".into()), StreamEvent::TextEnd,
            StreamEvent::ToolUse { id: "not-run".into(), name: "missing_tool".into(), input: serde_json::json!({}), signature: None },
        ];
        events.extend(if thinking { [StreamEvent::ThinkingStart, StreamEvent::ThinkingDelta(partial.into())] }
            else { [StreamEvent::TextStart, StreamEvent::TextDelta(partial.into())] });
        if ending == "error" { events.push(StreamEvent::Error(crate::llm::StreamError::new(crate::llm::StreamErrorKind::Protocol, "provider broke"))); }
        let mock = MockClient::new("").with_scripted_stream(vec![events]);
        let mock = match ending {
            "panic" => mock.panics_when_exhausted(), "cancel" => mock.hangs_when_exhausted(), _ => mock,
        };
        let (kernel, context, after, call) = fixture(Some(mock)).await;
        // A context may contain another writer and an approval awaiting an answer.
        let other = kernel.blocks().insert_block_as(context, None, Some(&after), Role::Model,
            BlockKind::Text, "another writer", Status::Running, ContentType::Plain, Some(PrincipalId::new())).unwrap();
        let waiting = kernel.blocks().insert_block_as(context, None, Some(&other), Role::Model,
            BlockKind::ToolCall, "waiting for review", Status::Waiting, ContentType::Plain, Some(PrincipalId::new())).unwrap();
        let mut failed = kernel.turn_flows().subscribe("turn.failed");
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        kernel.request_turn(TurnRequest {
            context_id: context, after_block_id: after, content: String::new(), principal_id: call.inv.principal_id,
            continuation_epoch: None, score: None,
        }).unwrap();
        if ending == "cancel" {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if kernel.blocks().block_snapshots(context).unwrap().iter().any(|b| b.content == partial) { break; }
                    tokio::task::yield_now().await;
                }
            }).await.unwrap();
            assert!(kernel.turns().interrupt(context, true));
            let event = tokio::time::timeout(Duration::from_secs(3), completed.recv()).await.unwrap().unwrap();
            assert!(matches!(event.payload, TurnFlow::Completed { reason: TurnStopReason::Cancelled { immediate: true }, .. }));
        } else {
            let event = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::select! { event = failed.recv() => event, event = completed.recv() => event }
            }).await.unwrap().unwrap();
            assert!(matches!(event.payload, TurnFlow::Failed { .. }), "{ending}: {:?}", event.payload);
        }
        let blocks = kernel.blocks().block_snapshots(context).unwrap();
        let unfinished: Vec<_> = blocks.iter().filter(|b| ["unfinished thought", "unfinished text"].contains(&b.content.as_str())
            || b.tool_use_id.as_deref() == Some("not-run")).collect();
        assert_eq!(unfinished.len(), 2, "{ending}: missing partial output");
        for block in unfinished {
            assert_eq!(block.status, Status::Error, "{ending}: orphan {}", block.id);
        }
        assert_eq!(blocks.iter().find(|b| b.content == "finished text").unwrap().status, Status::Done);
        assert_eq!(kernel.blocks().get_block_snapshot(context, &other).unwrap().unwrap().status, Status::Running);
        assert_eq!(kernel.blocks().get_block_snapshot(context, &waiting).unwrap().unwrap().status, Status::Waiting);
        let shutdown = kernel.shutdown_runtime_worker().await;
        assert_eq!(shutdown.is_err(), ending == "panic");
        assert!(!kernel.turn_in_flight(context));
    }
}

#[tokio::test]
async fn tool_write_refusal_stops_execution_or_provider_continuation() {
    use crate::mcp::{CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
        KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification};
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct CountingTool {
        id: InstanceId,
        calls: Arc<AtomicUsize>,
        documents: SharedBlockStore,
        reject_settlement: bool,
    }
    #[async_trait::async_trait]
    impl McpServerLike for CountingTool {
        fn instance_id(&self) -> &InstanceId { &self.id }
        async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
            Ok(vec![KernelTool { instance: self.id.clone(), name: "count".into(), description: None,
                input_schema: serde_json::json!({"type": "object"}) }])
        }
        async fn call_tool(&self, _: KernelCallParams, _: &CallContext, _: tokio_util::sync::CancellationToken) -> McpResult<KernelToolResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.reject_settlement { self.documents.arm_accept_fault(1); }
            Ok(KernelToolResult::text("required tool output"))
        }
        fn notifications(&self) -> tokio::sync::broadcast::Receiver<ServerNotification> {
            tokio::sync::broadcast::channel(1).1
        }
    }
    for refused in ["result", "call", "settlement"] {
        let done = || StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None };
        let first = vec![StreamEvent::ToolUse { id: "call-count".into(), name: "count".into(), input: serde_json::json!({}), signature: None }, done()];
        let mock = MockClient::new("").with_scripted_stream(vec![first,
            vec![StreamEvent::TextStart, StreamEvent::TextDelta("continued past lost result".into()), StreamEvent::TextEnd, done()]]);
        let (kernel, context, after, call) = fixture(Some(mock)).await;
        let _dispatcher = wire_allow_uncovered_dispatcher(&kernel).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let instance = InstanceId::new("count-test");
        kernel.broker().register(Arc::new(CountingTool { id: instance.clone(), calls: calls.clone(),
            documents: kernel.blocks().clone(), reject_settlement: refused == "settlement" }), InstancePolicy::default()).await.unwrap();
        kernel.broker().set_binding(context, ContextToolBinding::with_instances(vec![instance])).await.unwrap();
        crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
        let session = kernel.turns().conversations().get_or_create(context);
        let held = session.lock().await;
        let mut terminal = kernel.turn_flows().subscribe("turn.*");
        start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(), call.inv.principal_id, TurnOrigin::Interactive, None).await.unwrap();
        kernel.blocks().arm_accept_fault(match refused { "call" => 1, "result" => 2, _ => 0 });
        drop(held);
        let start = tokio::time::timeout(Duration::from_secs(3), terminal.recv()).await.unwrap().unwrap().payload;
        let TurnFlow::Requested { turn_id: started, .. } = start else { panic!("refused={refused}: {start:?}") };
        let event = tokio::time::timeout(Duration::from_secs(3), terminal.recv()).await.unwrap().unwrap().payload;
        assert_eq!(calls.load(Ordering::SeqCst), usize::from(refused == "settlement"), "refused={refused}: must create durable pair before execution");
        let TurnFlow::Failed { turn_id, error, .. } = event else { panic!("refused={refused}: {event:?}") };
        assert_eq!(turn_id, started);
        assert!(error.contains("Could not persist model output") && error.contains("injected acceptance refusal"), "{error}");
        let blocks = kernel.blocks().block_snapshots(context).unwrap();
        assert!(!blocks.iter().any(|block| block.status == Status::Running || block.content == "continued past lost result"));
        assert!(!blocks.iter().any(|block| block.kind == BlockKind::ToolResult && (block.status == Status::Done || !block.is_error)), "a refused result cannot look complete or hydrate as success");
        kernel.shutdown_runtime_worker().await.unwrap();
        assert!(terminal.try_recv().is_none());
    }
}

/// A stream error shaped exactly as `StateMachine::end_of_stream` builds one
/// when the transport closes before `response.completed`, `transport_eof`
/// flag included.
fn no_response_completed() -> StreamEvent {
    StreamEvent::Error(
        crate::llm::StreamError::new(
            crate::llm::StreamErrorKind::Truncated("no_response_completed".into()),
            "the stream ended before response.completed",
        )
        .with_transport_eof(),
    )
}

/// An error the provider itself named as incomplete, with the same reason
/// text as a transport end: no `transport_eof` flag, so it must not resend.
fn provider_incomplete_named_no_response_completed() -> StreamEvent {
    StreamEvent::Error(crate::llm::StreamError::new(
        crate::llm::StreamErrorKind::Truncated("no_response_completed".into()),
        "the response is incomplete: no_response_completed",
    ))
}

/// The `Notification` blocks a turn left, as text.
fn failure_notices(blocks: &[kaijutsu_types::BlockSnapshot]) -> impl Iterator<Item = &str> {
    blocks.iter().filter(|b| b.kind == BlockKind::Notification).map(|b| b.content.as_str())
}

/// Every `ToolResult` in `messages` answering `call_id`, as
/// `(tool_use_id, content, is_error)`.
fn tool_results_for(messages: &[crate::llm::Message], call_id: &str) -> Vec<(String, String, bool)> {
    messages
        .iter()
        .filter_map(|message| match &message.content {
            crate::llm::MessageContent::Blocks(blocks) => Some(blocks),
            crate::llm::MessageContent::Text(_) => None,
        })
        .flatten()
        .filter_map(|block| match block {
            crate::llm::ContentBlock::ToolResult { tool_use_id, content, is_error }
                if tool_use_id == call_id =>
            {
                Some((tool_use_id.clone(), content.clone(), *is_error))
            }
            _ => None,
        })
        .collect()
}

/// How many `ToolUse` blocks in `messages` name `call_id`.
fn tool_uses_named(messages: &[crate::llm::Message], call_id: &str) -> usize {
    messages
        .iter()
        .filter_map(|message| match &message.content {
            crate::llm::MessageContent::Blocks(blocks) => Some(blocks),
            crate::llm::MessageContent::Text(_) => None,
        })
        .flatten()
        .filter(|block| matches!(block, crate::llm::ContentBlock::ToolUse { id, .. } if id == call_id))
        .count()
}

/// Drive one turn over a bound `count` tool that counts its runs, with
/// `script` as the provider's answers. Returns the tool's run count, every
/// provider request's messages, the terminal turn event, and the blocks.
async fn counting_tool_turn(
    script: Vec<Vec<StreamEvent>>,
) -> (usize, Vec<Vec<crate::llm::Message>>, TurnFlow, Vec<kaijutsu_types::BlockSnapshot>) {
    counting_tool_turn_full(script, None, None).await
}

/// [`counting_tool_turn`] with the kernel's timeout policy overridden, for
/// turns whose step deadline must expire during the backoff.
async fn counting_tool_turn_with(
    script: Vec<Vec<StreamEvent>>,
    policy: Option<kaijutsu_types::TimeoutPolicy>,
) -> (usize, Vec<Vec<crate::llm::Message>>, TurnFlow, Vec<kaijutsu_types::BlockSnapshot>) {
    counting_tool_turn_full(script, policy, None).await
}

/// [`counting_tool_turn_with`], optionally holding provider call `hold_call`
/// (0-based) open until released, for turns whose resend must stall during
/// provider startup.
async fn counting_tool_turn_full(
    script: Vec<Vec<StreamEvent>>,
    policy: Option<kaijutsu_types::TimeoutPolicy>,
    hold_call: Option<usize>,
) -> (usize, Vec<Vec<crate::llm::Message>>, TurnFlow, Vec<kaijutsu_types::BlockSnapshot>) {
    use super::super::turn_request::TurnRequest;
    use crate::mcp::{CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
        KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification};
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct CountingTool { id: InstanceId, calls: Arc<AtomicUsize> }
    #[async_trait::async_trait]
    impl McpServerLike for CountingTool {
        fn instance_id(&self) -> &InstanceId { &self.id }
        async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
            Ok(vec![KernelTool { instance: self.id.clone(), name: "count".into(), description: None,
                input_schema: serde_json::json!({"type": "object"}) }])
        }
        async fn call_tool(&self, _: KernelCallParams, _: &CallContext, _: tokio_util::sync::CancellationToken) -> McpResult<KernelToolResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(KernelToolResult::text("counted"))
        }
        fn notifications(&self) -> tokio::sync::broadcast::Receiver<ServerNotification> {
            tokio::sync::broadcast::channel(1).1
        }
    }

    let (mock, sent) = MockClient::new("").with_scripted_stream(script).recording_sent_messages();
    let (mock, held) = match hold_call {
        Some(index) => {
            let (mock, hold) = mock.holding_call(index);
            (mock, Some(hold))
        }
        None => (mock, None),
    };
    let (kernel, context, after, call) = match policy {
        Some(policy) => fixture_with_timeouts(Some(mock), &[("model", "mock", "mock-model")], policy).await,
        None => fixture(Some(mock)).await,
    };
    let _dispatcher = wire_allow_uncovered_dispatcher(&kernel).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let instance = InstanceId::new("count-stream-cut");
    kernel.broker().register(Arc::new(CountingTool { id: instance.clone(), calls: calls.clone() }), InstancePolicy::default()).await.unwrap();
    kernel.broker().set_binding(context, ContextToolBinding::with_instances(vec![instance])).await.unwrap();
    crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
    let mut terminal = kernel.turn_flows().subscribe("turn.*");
    kernel.request_turn(TurnRequest {
        context_id: context, after_block_id: after, content: String::new(),
        principal_id: call.inv.principal_id, continuation_epoch: None, score: None,
    }).unwrap();
    let event = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let event = terminal.recv().await.unwrap().payload;
            if matches!(event, TurnFlow::Completed { .. } | TurnFlow::Failed { .. }) {
                return event;
            }
        }
    }).await.expect("the turn ends");
    let blocks = kernel.blocks().block_snapshots(context).unwrap();
    let sent = sent.lock().clone();
    let calls = calls.load(Ordering::SeqCst);
    drop(held);
    kernel.shutdown_runtime_worker().await.unwrap();
    (calls, sent, event, blocks)
}

/// A stream cut before `response.completed` after a tool result was committed
/// is sent again, not failed: the committed tool runs once and the turn
/// finishes with one reply and no error.
///
/// Falsified by the turn failing on the cut, a second tool run, two replies,
/// a second provider request for the same step, or an error block.
#[tokio::test]
async fn an_early_close_after_a_committed_tool_result_resends_the_step() {
    let done = || StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None };
    let (calls, sent, event, blocks) = counting_tool_turn(vec![
        vec![StreamEvent::ToolUse { id: "call-count".into(), name: "count".into(), input: serde_json::json!({}), signature: None }, done()],
        vec![no_response_completed()],
        vec![StreamEvent::TextStart, StreamEvent::TextDelta("finished".into()), StreamEvent::TextEnd, done()],
    ]).await;
    assert!(matches!(event, TurnFlow::Completed { .. }), "{event:?}");
    assert_eq!(calls, 1, "the committed tool ran once");
    assert_eq!(sent.len(), 3, "one tool step, the cut, and its resend");
    // The failed request and the resend carry the same call-linked result:
    // exactly one ToolUse for the call and one committed ToolResult answering it.
    let call_linked = |messages: &[crate::llm::Message]| {
        (tool_uses_named(messages, "call-count"), tool_results_for(messages, "call-count"))
    };
    let failed_request = call_linked(&sent[1]);
    let resent_request = call_linked(&sent[2]);
    assert_eq!(failed_request.0, 1, "the cut request carries its tool call once");
    assert_eq!(resent_request, failed_request, "the resend carries the same call-linked ToolResult");
    assert_eq!(
        resent_request.1,
        vec![("call-count".to_string(), "counted".to_string(), false)],
        "the committed result rides in the resent request"
    );
    assert_eq!(blocks.iter().filter(|b| b.content == "finished").count(), 1, "one reply");
    assert!(!blocks.iter().any(|b| b.kind == BlockKind::Error), "no error block");
    assert!(!failure_notices(&blocks).any(|content| content.contains("The previous turn failed")), "no failure notice");
}

/// When the resend also ends before completion, the turn fails once: one
/// error block, one notice, and the committed tool still ran once.
///
/// Falsified by more than one failure or error block, a second tool run, or
/// fewer than the bounded resends.
#[tokio::test]
async fn a_repeat_early_close_fails_the_turn_once_without_rerunning_tools() {
    let done = || StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None };
    let (calls, sent, event, blocks) = counting_tool_turn(vec![
        vec![StreamEvent::ToolUse { id: "call-count".into(), name: "count".into(), input: serde_json::json!({}), signature: None }, done()],
        vec![no_response_completed()],
        vec![no_response_completed()],
        vec![no_response_completed()],
    ]).await;
    let TurnFlow::Failed { error, .. } = event else { panic!("{event:?}") };
    assert!(error.contains("no_response_completed"), "{error}");
    assert_eq!(calls, 1, "the committed tool ran once");
    assert_eq!(sent.len(), 4, "one tool step and three inference attempts (two resends)");
    let errors: Vec<_> = blocks.iter().filter(|b| b.kind == BlockKind::Error).collect();
    assert_eq!(errors.len(), 1, "one visible failure: {errors:?}");
    assert!(errors[0].content.contains("no_response_completed"), "{}", errors[0].content);
    assert_eq!(
        failure_notices(&blocks).filter(|content| content.contains("The previous turn failed")).count(),
        1,
        "one failure notice"
    );
}

/// A cut after the attempt already committed a block is not sent again: the
/// partial reply stays committed and the turn fails with its one error
/// instead of duplicating output (or a hosted tool's committed result).
///
/// Falsified by a third provider request: the two-entry script would panic
/// the mock on the resend and fail the turn with a panic rather than the
/// cut.
#[tokio::test]
async fn a_cut_after_a_committed_block_is_not_sent_again() {
    let done = || StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None };
    let (calls, sent, event, blocks) = counting_tool_turn(vec![
        vec![StreamEvent::ToolUse { id: "call-count".into(), name: "count".into(), input: serde_json::json!({}), signature: None }, done()],
        vec![StreamEvent::TextStart, StreamEvent::TextDelta("partial".into()), no_response_completed()],
    ]).await;
    let TurnFlow::Failed { error, .. } = event else { panic!("{event:?}") };
    assert!(error.contains("no_response_completed") && !error.contains("panicked"), "{error}");
    assert_eq!(calls, 1, "the committed tool ran once");
    assert_eq!(sent.len(), 2, "the cut was not sent again");
    assert_eq!(blocks.iter().filter(|b| b.content.contains("partial")).count(), 1, "the partial reply is kept once");
}

/// A provider reason whose text matches a transport end is still the
/// provider naming an incomplete reply: no transport provenance, no resend.
///
/// Falsified by a second request after the provider-reported incomplete.
#[tokio::test]
async fn a_provider_incomplete_named_like_a_cut_is_not_resent() {
    let done = || StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None };
    let (calls, sent, event, _blocks) = counting_tool_turn(vec![
        vec![StreamEvent::ToolUse { id: "call-count".into(), name: "count".into(), input: serde_json::json!({}), signature: None }, done()],
        vec![provider_incomplete_named_no_response_completed()],
        vec![StreamEvent::TextStart, StreamEvent::TextDelta("never asked".into()), StreamEvent::TextEnd, done()],
    ]).await;
    let TurnFlow::Failed { error, .. } = event else { panic!("{event:?}") };
    assert!(error.contains("no_response_completed"), "{error}");
    assert_eq!(calls, 1, "the committed tool ran once");
    assert_eq!(sent.len(), 2, "the provider named the reply incomplete; it is not a transport end");
}

/// A cut whose step budget cannot cover the retry backoff fails without
/// opening another stream: the backoff never sleeps past the step deadline.
///
/// Falsified by a third provider request, or by the backoff outliving the
/// budget.
#[tokio::test]
async fn a_cut_without_budget_for_the_backoff_is_not_resent() {
    let done = || StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None };
    let policy = kaijutsu_types::TimeoutPolicy {
        llm_request_timeout: Duration::from_millis(400),
        llm_idle_timeout: Duration::from_secs(5),
        ..Default::default()
    };
    let (calls, sent, event, _blocks) = counting_tool_turn_with(vec![
        vec![StreamEvent::ToolUse { id: "call-count".into(), name: "count".into(), input: serde_json::json!({}), signature: None }, done()],
        vec![no_response_completed()],
        vec![StreamEvent::TextStart, StreamEvent::TextDelta("never asked".into()), StreamEvent::TextEnd, done()],
    ], Some(policy)).await;
    let TurnFlow::Failed { error, .. } = event else { panic!("{event:?}") };
    assert!(error.contains("no_response_completed"), "{error}");
    assert_eq!(calls, 1, "the committed tool ran once");
    assert_eq!(sent.len(), 2, "no resend started once the step budget was spent");
}

/// A resend whose provider startup stalls (a wedged WebSocket handshake or
/// first-event wait) is cut at the same absolute step deadline instead of
/// hanging the turn or outliving the step budget.
///
/// Falsified by the turn never ending while call 2 stays held: the deadline
/// race never resolves.
#[tokio::test]
async fn a_resend_whose_startup_outlives_the_step_deadline_fails_at_the_deadline() {
    let done = || StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None };
    let policy = kaijutsu_types::TimeoutPolicy {
        llm_request_timeout: Duration::from_millis(1500),
        llm_idle_timeout: Duration::from_secs(5),
        ..Default::default()
    };
    // Call 0 is the tool step, call 1 the cut, and call 2 (the resend) is
    // held open until released, which never happens. The retry backoff is at
    // most 1 s, so the resend starts inside the 1.5 s budget and must be cut
    // at the deadline.
    let (calls, sent, event, _blocks) = counting_tool_turn_full(vec![
        vec![StreamEvent::ToolUse { id: "call-count".into(), name: "count".into(), input: serde_json::json!({}), signature: None }, done()],
        vec![no_response_completed()],
        vec![StreamEvent::TextStart, StreamEvent::TextDelta("never asked".into()), StreamEvent::TextEnd, done()],
    ], Some(policy), Some(2)).await;
    let TurnFlow::Failed { error, .. } = event else { panic!("{event:?}") };
    assert!(error.contains("timed out"), "the step deadline ended the stalled resend: {error}");
    assert_eq!(calls, 1, "the committed tool ran once");
    assert_eq!(sent.len(), 3, "the resend was attempted, then cut at the deadline");
}

/// Only a transport end before completion (or a transient kind) is
/// resendable; a provider reason with the same text carries no transport flag.
#[test]
fn only_a_transport_end_before_completion_is_resendable() {
    use crate::llm::{StreamError, StreamErrorKind};
    let eof = StreamError::new(StreamErrorKind::Truncated("no_response_completed".into()), "x").with_transport_eof();
    assert!(mid_stream_cut_is_resendable(&eof));
    let named = StreamError::new(StreamErrorKind::Truncated("no_response_completed".into()), "x");
    assert!(!mid_stream_cut_is_resendable(&named), "a provider reason never claims transport provenance");
    let pause = StreamError::new(StreamErrorKind::Truncated("pause_turn".into()), "x");
    assert!(!mid_stream_cut_is_resendable(&pause));
    let transport = StreamError::new(StreamErrorKind::Transport, "x");
    assert!(mid_stream_cut_is_resendable(&transport));
}

#[tokio::test]
async fn waiting_model_result_requires_its_ask_link_before_publication() {
    use crate::mcp::{CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
        KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification};
    struct PendingTool { id: InstanceId }
    #[async_trait::async_trait]
    impl McpServerLike for PendingTool {
        fn instance_id(&self) -> &InstanceId { &self.id }
        async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
            Ok(vec![KernelTool { instance: self.id.clone(), name: "pending".into(), description: None,
                input_schema: serde_json::json!({"type": "object"}) }])
        }
        async fn call_tool(&self, _: KernelCallParams, _: &CallContext, _: tokio_util::sync::CancellationToken) -> McpResult<KernelToolResult> {
            Err(crate::mcp::McpError::refused_gate(kaijutsu_types::RefusalKind::Pending,
                "pending", Some(kaijutsu_types::AskRef { request_id: "missing-ask".into(), status: kaijutsu_types::AskStatus::Pending }), "waiting"))
        }
        fn notifications(&self) -> tokio::sync::broadcast::Receiver<ServerNotification> {
            tokio::sync::broadcast::channel(1).1
        }
    }
    let (kernel, context, anchor, call) = fixture(None).await;
    let _dispatcher = wire_allow_uncovered_dispatcher(&kernel).await;
    let instance = InstanceId::new("pending-test");
    kernel.broker().register(Arc::new(PendingTool { id: instance.clone() }), InstancePolicy::default()).await.unwrap();
    kernel.broker().set_binding(context, ContextToolBinding::with_instances(vec![instance])).await.unwrap();
    crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
    let lease = kernel.turns().begin(context);
    let id = kernel.blocks().insert_tool_call_as(context, None, Some(&anchor), "pending", serde_json::json!({}),
        Some(TypesToolKind::Builtin), Some(call.inv.actor_id), Some("pending-call".into()), None).unwrap();
    lease.track_block(id);
    let placed = place_running_result(kernel.blocks(), context, id, id, "pending-call", &lease).unwrap();
    let result = dispatch_recorded_tool_result(kernel.blocks(), context, &kernel, "pending", &serde_json::json!({}),
        &call, tokio_util::sync::CancellationToken::new(), &ContextInterruptState::new(), id, placed).await;
    assert!(result.is_err(), "failed ask linkage cannot acknowledge a waiting result");
    let db = kernel.blocks().db().unwrap().clone();
    let workspace = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
    let restored = crate::block_store::BlockStore::with_db(db, workspace, PrincipalId::system());
    restored.load_from_db().unwrap();
    assert!(!restored.block_snapshots(context).unwrap().iter().any(|block| block.status == Status::Waiting));
}

#[tokio::test]
async fn a_model_tool_call_preserves_the_shell_projection() {
    use crate::mcp::{CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
        KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification};
    struct EnvelopeTool { id: InstanceId, tool_call: Arc<std::sync::Mutex<Option<BlockId>>> }
    #[async_trait::async_trait]
    impl McpServerLike for EnvelopeTool {
        fn instance_id(&self) -> &InstanceId { &self.id }
        async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
            Ok(vec![KernelTool { instance: self.id.clone(), name: "envelope".into(), description: None,
                input_schema: serde_json::json!({"type": "object"}) }])
        }
        async fn call_tool(&self, _: KernelCallParams, call: &CallContext, _: tokio_util::sync::CancellationToken) -> McpResult<KernelToolResult> {
            assert!(call.publishes_pair, "model dispatch must declare its publication owner to the broker");
            *self.tool_call.lock().unwrap() = call.inv.tool_call;
            let mut envelope = ShellEnvelope::new(kaijutsu_types::shell_envelope::ShellStatus::Done);
            envelope.stdout = "\x1b[31mred\x1b[0m".into();
            envelope.exit_code = Some(0);
            envelope.data = Some(serde_json::json!({"phase": 3}));
            Ok(KernelToolResult::text(envelope.to_value().to_string()))
        }
        fn notifications(&self) -> tokio::sync::broadcast::Receiver<ServerNotification> {
            tokio::sync::broadcast::channel(1).1
        }
    }
    let (kernel, context, after, call) = fixture(None).await;
    let _dispatcher = wire_allow_uncovered_dispatcher(&kernel).await;
    let instance = InstanceId::new("envelope-test");
    let tool_call = Arc::new(std::sync::Mutex::new(None));
    kernel.broker().register(Arc::new(EnvelopeTool { id: instance.clone(), tool_call: tool_call.clone() }), InstancePolicy::default()).await.unwrap();
    kernel.broker().set_binding(context, ContextToolBinding::with_instances(vec![instance])).await.unwrap();
    crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
    let lease = kernel.turns().begin(context);
    let id = kernel.blocks().insert_tool_call_as(context, None, Some(&after), "envelope", serde_json::json!({}),
        Some(TypesToolKind::Builtin), Some(call.inv.actor_id), Some("envelope-call".into()), None).unwrap();
    lease.track_block(id);
    let placed = place_running_result(kernel.blocks(), context, id, id, "envelope-call", &lease).unwrap();
    let (result, anchor) = dispatch_recorded_tool_result(kernel.blocks(), context, &kernel, "envelope", &serde_json::json!({}),
        &call, lease.interrupt().cancel.clone(), &lease.interrupt(), id, placed).await.unwrap();
    assert_eq!(*tool_call.lock().unwrap(), Some(id), "the broker is told which model call it answers");
    let named = tool_call.lock().unwrap().expect("model dispatch names its call to the broker");
    let named = kernel.blocks().get_block_snapshot(context, &named).unwrap().unwrap();
    assert_eq!((named.kind, named.tool_name.as_deref()), (kaijutsu_types::BlockKind::ToolCall, Some("envelope")));
    assert!(!result.is_error);
    // The model reads the clean output. `data` stays in the record
    // (`ShellEnvelope::model_text`).
    assert_eq!(result.content, "red");
    let block = kernel.blocks().get_block_snapshot(context, &anchor).unwrap().unwrap();
    assert_eq!(block.content, "red");
    assert_eq!(block.model_content, None, "output equal to content is stored once");
    let record = ShellEnvelope::from_tool_result(block.shell_envelope.as_deref().unwrap()).unwrap();
    assert_eq!(record.data, Some(serde_json::json!({"phase": 3})));
    assert_eq!(record.stdout, "", "the record does not store the output a second time");
    assert_eq!(block.status, Status::Done);
    assert!(!block.style_spans.is_empty());
    assert!(block.provenance.is_some());
    assert!(!block.is_error);
    assert_eq!(lease.settle_blocks(kernel.blocks()).unwrap(), 0);
}

/// A context whose turns offer only the real shell tool, with a PreCall hook
/// that asks about every shell call when `hooked`. Returns the requester and
/// performer. The broker holds the dispatcher weakly, so keep it.
async fn shell_turn_fixture(mock: MockClient, hooked: bool)
    -> (Arc<Kernel>, ContextId, PrincipalId, PrincipalId, Arc<crate::KjDispatcher>) {
    use crate::mcp::{AskSpec, GlobPattern, HookAction, HookEntry, HookId};
    let (kernel, context, _, call) = fixture(Some(mock)).await;
    let requester = call.inv.principal_id;
    let actor = kernel.kernel_db().lock().get_context(context).unwrap().unwrap().performer.unwrap();
    assert_ne!(actor, requester);
    let dispatcher = Arc::new(crate::KjDispatcher::new(kernel.drift().clone(), kernel.blocks().clone(),
        kernel.kernel_db().clone(), kernel.clone()));
    dispatcher.set_self_arc();
    kernel.broker().set_kj_dispatcher(&dispatcher).await;
    bind_file_and_shell(&kernel, context).await;
    load(&kernel, context, "builtin.shell", &["shell"]);
    if hooked { kernel.broker().hooks().write().await.pre_call.entries.push(HookEntry {
        id: HookId("background-review".into()), match_instance: Some(GlobPattern("builtin.shell".into())),
        match_tool: Some(GlobPattern("shell".into())), match_context: Some(context), match_principal: Some(actor),
        action: HookAction::Ask(AskSpec { description: Some("Review background command".into()) }),
        priority: 0, kaish_script_id: None,
    }); }
    (kernel, context, requester, actor, dispatcher)
}

#[tokio::test]
async fn a_prompt_wakes_the_models_brief_operation_wait_without_settling_the_operation() {
    let (kernel, context, requester, actor, _dispatcher) = shell_turn_fixture(MockClient::new("unused"), false).await;
    let issuer = crate::mcp::CallContext::new(requester, context, SessionId::new(), kernel.id()).with_actor(actor, None);
    let source = "echo watched-operation-source";
    let receipt = crate::runtime::tool_command::create_background_operation(&kernel, &issuer, source, false).unwrap();
    let watched = || kernel.shell_operations().get(&receipt.operation_id, context).unwrap().unwrap();
    let pending = watched();
    assert!(pending.completed_at.is_none() && pending.envelope.is_none());
    let before = serde_json::to_value(pending).unwrap();

    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
        vec![StreamEvent::ToolUse {
            id: "watch-receipt".into(), name: "shell".into(), signature: None,
            input: serde_json::json!({"command": format!("kj wait --operation '{}' --brief --timeout 60", receipt.operation_id)}),
        }, done("tool_use")],
        text_reply("ack"),
    ]).recording_sent_messages();
    let (mock, next) = mock.holding_call(1);
    kernel.llm().write().await.register("mock", Arc::new(Provider::Mock(mock)));

    let mut requested = kernel.turn_flows().subscribe("turn.requested");
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let ledger = kernel.ledger_flows();
    let subscribers = ledger.topic_subscribers("ledger.changed");
    submit_text(&kernel, context, requester, "Watch the operation").await;
    let first = tokio::time::timeout(Duration::from_secs(5), requested.recv()).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while ledger.topic_subscribers("ledger.changed") <= subscribers {
            tokio::task::yield_now().await;
        }
    }).await.expect("the model shell must enter the operation wait");

    ledger.publish(crate::flows::LedgerFlow::Changed { generation: 1 });
    assert!(tokio::time::timeout(Duration::from_millis(100), next.entered.notified()).await.is_err(),
        "unrelated ledger churn must not end the wait");
    let prompt = "Please report the current status";
    submit_text(&kernel, context, requester, prompt).await;
    tokio::time::timeout(Duration::from_secs(5), next.entered.notified()).await
        .expect("accepted prompt must wake the model at the tool boundary while the operation is still running");

    let requests = sent.lock().clone();
    assert_eq!(requests.len(), 2);
    let step = &requests[1];
    let result = step.iter().enumerate().find_map(|(i, message)| {
        let crate::llm::MessageContent::Blocks(blocks) = &message.content else { return None };
        blocks.iter().find_map(|block| match block {
            ContentBlock::ToolResult { tool_use_id, content, is_error } if tool_use_id == "watch-receipt" => Some((i, content, is_error)),
            _ => None,
        })
    });
    let (result_at, text, is_error) = result.expect("the next request must include the wait result");
    assert!(!*is_error && text.contains("running") && !text.contains("Timeout reached"), "{text}");
    assert!(!text.contains(prompt) && !text.contains("watched-operation-source"), "brief wait leaked content: {text}");
    assert!(step.iter().position(|m| user_text(m) == Some(prompt)).is_some_and(|i| i > result_at),
        "the mailbox delivers the submitted prompt after the tool result: {step:?}");
    assert_eq!(step.iter().filter(|m| user_text(m) == Some(prompt)).count(), 1);

    let output = kernel.blocks().block_snapshots(context).unwrap().into_iter().find(|block| {
        block.kind == BlockKind::ToolResult && block.tool_use_id.as_deref() == Some("watch-receipt")
    }).expect("the wait result is retained");
    let envelope = ShellEnvelope::from_tool_result(output.shell_envelope.as_deref().unwrap()).unwrap();
    assert_eq!(envelope.exit_code, Some(0));
    let data = envelope.data.expect("structured wait result");
    assert_eq!(data["id"], receipt.operation_id.as_str());
    assert_eq!(data["status"], "running");
    assert_eq!(data["resolved_by"], "input");
    assert_eq!(data["timed_out"], false);
    assert_eq!(data["state"], serde_json::json!({
        "receipt": {"ask_id": null}, "has_retention_error": false, "envelope": null,
    }));
    assert_eq!(serde_json::to_value(watched()).unwrap(), before, "the wait must not settle or change the operation");

    next.release.notify_one();
    let last = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    assert_eq!(last.payload.turn_id(), first.payload.turn_id(), "the same turn must answer the prompt");
    assert!(requested.try_recv().is_none(), "the prompt must not start a second turn");
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn a_prompt_wakes_a_standalone_bound_model_wait() {
    bound_model_wait_with_pending_submit(false).await;
}

#[tokio::test]
async fn a_compound_bound_model_wait_times_out_with_pending_submit() {
    bound_model_wait_with_pending_submit(true).await;
}

async fn bound_model_wait_with_pending_submit(compound: bool) {
    use crate::runtime::turn_state::Wake;

    const CALL: &str = "wait-for-receipt";
    const NOTE: &str = "Report the current status.";
    const SOURCE: &str = "echo operation-fixture";
    let (kernel, context, requester, actor, _dispatcher) = shell_turn_fixture(MockClient::new("unused"), false).await;
    // A binding selects the direct kernel `kj` path without an online workspace provider.
    kernel.kernel_db().lock().insert_execution_binding(context, &crate::execution::Binding {
        provider: "fixture".into(), workspace: "project".into(), generation: "one".into(), fingerprint: "fixture".into(),
    }).unwrap();
    let issuer = crate::mcp::CallContext::new(requester, context, SessionId::new(), kernel.id()).with_actor(actor, None);
    let receipt = crate::runtime::tool_command::create_background_operation(&kernel, &issuer, SOURCE, false).unwrap();
    let watched = || kernel.shell_operations().get(&receipt.operation_id, context).unwrap().unwrap();
    let pending = watched();
    assert!(pending.completed_at.is_none() && pending.envelope.is_none());
    let before = serde_json::to_value(pending).unwrap();
    let command = if compound {
        format!("kj context current; kj wait --operation '{}' --brief --timeout 1", receipt.operation_id)
    } else {
        format!("kj wait --operation '{}' --brief --timeout 8", receipt.operation_id)
    };
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
        vec![StreamEvent::ToolUse { id: CALL.into(), name: "shell".into(), signature: None,
            input: serde_json::json!({"command": command}) }, done("tool_use")],
        text_reply("ack"),
    ]).recording_sent_messages();
    // Hold the first inference for the control, or the next inference for
    // the standalone wait so it cannot settle the note before we see it.
    let (mock, hold) = mock.holding_call(if compound { 0 } else { 1 });
    kernel.llm().write().await.register("mock", Arc::new(Provider::Mock(mock)));

    let mut requested = kernel.turn_flows().subscribe("turn.requested");
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let ledger = kernel.ledger_flows();
    let subscribers = ledger.topic_subscribers("ledger.changed");
    submit_text(&kernel, context, requester, "Watch the operation.").await;
    let first = tokio::time::timeout(Duration::from_secs(5), requested.recv()).await.unwrap().unwrap();
    let turn = first.payload.turn_id();
    if compound {
        tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.expect("first inference opens ingress");
    } else {
        tokio::time::timeout(Duration::from_secs(5), async {
            while ledger.topic_subscribers("ledger.changed") <= subscribers {
                tokio::task::yield_now().await;
            }
        }).await.expect("the bound model shell enters its operation wait");
    }
    let note = submit_text(&kernel, context, requester, NOTE).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !kernel.turns().pending_inputs(context, turn).iter().any(|input| {
            input.block == note && matches!(&input.wake, Wake::Submit { principal, .. } if *principal == requester)
        }) {
            tokio::task::yield_now().await;
        }
    }).await.expect("the running turn accepts the submitted note");
    hold.release.notify_one();
    let last = tokio::time::timeout(Duration::from_secs(15), completed.recv()).await.unwrap().unwrap();
    assert_eq!(last.payload.turn_id(), turn);
    assert!(requested.try_recv().is_none(), "the note must not request another turn");

    let output = kernel.blocks().block_snapshots(context).unwrap().into_iter().find(|block| {
        block.kind == BlockKind::ToolResult && block.tool_use_id.as_deref() == Some(CALL)
    }).expect("the wait result is retained");
    let envelope = ShellEnvelope::from_tool_result(output.shell_envelope.as_deref().unwrap()).unwrap();
    let requests = sent.lock().clone();
    let after = serde_json::to_value(watched()).unwrap();
    kernel.shutdown_runtime_worker().await.unwrap();

    assert_eq!(envelope.exit_code, Some(0), "the bound wait must succeed: {envelope:?}");
    let data = envelope.data.expect("structured bound wait result");
    assert_eq!(data["id"], receipt.operation_id.as_str());
    assert_eq!(data["status"], "running");
    if compound {
        assert_eq!(data["timed_out"], true, "a compound wait must keep waiting: {data}");
        assert_ne!(data["resolved_by"], "input");
    } else {
        assert_eq!(data["resolved_by"], "input", "a submitted prompt must end the standalone bound wait: {data}");
        assert_eq!(data["timed_out"], false);
    }
    assert_eq!(after, before, "the wait must not settle or change the operation");
    assert_eq!(requests.len(), 2);
    let step = &requests[1];
    let (result_at, text, is_error) = step.iter().enumerate().find_map(|(i, message)| {
        let crate::llm::MessageContent::Blocks(blocks) = &message.content else { return None };
        blocks.iter().find_map(|block| match block {
            ContentBlock::ToolResult { tool_use_id, content, is_error } if tool_use_id == CALL => Some((i, content, is_error)),
            _ => None,
        })
    }).expect("the next request carries the wait result");
    assert!(!*is_error && !text.contains(NOTE) && !text.contains(SOURCE), "{text}");
    let notes: Vec<_> = step.iter().enumerate().filter(|(_, m)| user_text(m) == Some(NOTE)).map(|(i, _)| i).collect();
    assert!(matches!(notes.as_slice(), [note_at] if *note_at > result_at),
        "the note must be delivered once, after the tool result: {step:?}");
}

// A PreCall ask stops dispatch before ShellServer can issue its own receipt.
// Inspect the operation pair the model turn publishes while it holds the ask.
async fn background_hook_receipt_mode(wake: Option<bool>) -> crate::runtime::completion_notice::WakeOnCompletion {
    use crate::runtime::{completion_notice, held_asks::HoldUntil};

    let source = "echo background";
    let mut input = serde_json::json!({"command": source, "run_in_background": true});
    if let Some(value) = wake { input["wake_on_completion"] = value.into(); }
    let (mock, tools) = MockClient::new("unexpected follow-up").with_scripted_stream(vec![vec![
        StreamEvent::ToolUse { id: "background-call".into(), name: "shell".into(), input: input.clone(), signature: None },
        done("tool_use"),
    ]]).recording_tools();
    let (kernel, context, requester, actor, _dispatcher) = shell_turn_fixture(mock, true).await;
    let mut terminal = kernel.turn_flows().subscribe("turn.*");
    let (ask, operation) = tokio::time::timeout(Duration::from_secs(5), async {
        submit_text(&kernel, context, requester, "run in background").await;
        loop {
            let asks = kernel.kernel_db().lock().list_pending_asks().unwrap();
            if let Some(ask) = asks.into_iter().find(|row| row.hook_id.as_deref() == Some("background-review"))
                && ask.command_block_id.is_some() && ask.output_block_id.is_some()
                && let Some(holder) = kernel.held_asks().holder(&ask.request_id)
            {
                assert_eq!(holder.until, HoldUntil::Started);
                let operation = kernel.shell_operations().get_by_ask(&ask.request_id, context).unwrap().unwrap();
                break (ask, operation);
            }
            while let Some(event) = terminal.try_recv() {
                assert!(!matches!(event.payload, TurnFlow::Completed { .. } | TurnFlow::Failed { .. }),
                    "turn ended before publishing a held operation: {:?}", event.payload);
            }
            tokio::task::yield_now().await;
        }
    }).await.expect("the broker must park the turn on its linked background ask");
    // End the wait without approving or abandoning the executable ask.
    assert!(kernel.interrupt_context_keeping_asks(context, requester).unwrap().turn_interrupted);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match terminal.recv().await.unwrap().payload {
                TurnFlow::Completed { .. } => break,
                TurnFlow::Failed { error, .. } => panic!("held turn failed: {error}"),
                _ => {}
            }
        }
    }).await.expect("soft interruption must release the parked turn");
    assert!(kernel.held_asks().holder(&ask.request_id).is_none());
    assert_eq!(tools.lock().as_slice(), &[vec!["shell".to_string()]]);
    assert_eq!(ask.origin, approval_ledger::types::Origin::Hook);
    assert_eq!(ask.instance.as_deref(), Some("builtin.shell"));
    assert_eq!(ask.tool.as_deref(), Some("shell"));
    assert_eq!(ask.exec_source.as_deref(), Some(source));
    assert_eq!(ask.context_id, context.as_bytes().to_vec());
    assert_eq!(ask.principal_id, requester.as_bytes().to_vec());
    assert_eq!(ask.actor_id.as_deref(), Some(actor.as_bytes().as_slice()));
    assert_eq!(ask.reviewer_id.as_deref(), Some(requester.as_bytes().as_slice()));
    assert_eq!(ask.pair_owner, Some(crate::PairOwner::Turn));
    assert!(ask.continuation_epoch.is_some());
    assert_eq!(operation.continuation_epoch, ask.continuation_epoch);
    assert_eq!(operation.source, source);
    assert!(operation.completed_at.is_none());
    let receipt = operation.receipt;
    assert_eq!(receipt.ask_id.as_deref(), Some(ask.request_id.as_str()));
    assert_eq!(receipt.context_id, context);
    assert_eq!(receipt.command_block_id.principal_id, actor);
    assert_eq!(ask.command_block_id, Some(receipt.command_block_id.to_key()));
    assert_eq!(ask.output_block_id, Some(receipt.output_block_id.to_key()));
    let (model_call, mode) = {
        let db = kernel.kernel_db().lock();
        assert!(db.approval_pair_expected(&ask.request_id).unwrap());
        assert!(db.approval_pair_ready(&ask.request_id).unwrap());
        (db.approval_tool_call(&ask.request_id).unwrap().unwrap(),
            completion_notice::wake_on_completion(&db, &receipt.operation_id).unwrap())
    };
    assert_ne!(model_call, receipt.command_block_id);
    let answer = kernel.blocks().block_snapshots(context).unwrap().into_iter()
        .find(|block| block.parent_id == Some(model_call) && block.kind == BlockKind::ToolResult).unwrap();
    let envelope = ShellEnvelope::from_tool_result(answer.shell_envelope.as_deref().unwrap()).unwrap();
    assert_eq!(envelope.status, kaijutsu_types::shell_envelope::ShellStatus::Waiting);
    assert_eq!(envelope.operation_id.as_ref(), Some(&receipt.operation_id));
    assert_eq!(envelope.ask_id.as_ref(), Some(&ask.request_id));
    let snapshot = |id| kernel.blocks().get_block_snapshot(context, &id).unwrap().unwrap();
    let original = snapshot(model_call);
    assert_eq!(original.tool_use_id.as_deref(), Some("background-call"));
    assert_eq!(serde_json::from_str::<serde_json::Value>(original.tool_input.as_deref().unwrap()).unwrap(), input);
    let command = snapshot(receipt.command_block_id);
    let output = snapshot(receipt.output_block_id);
    assert_eq!(command.status, Status::Waiting);
    assert_eq!(output.status, Status::Waiting);
    assert_eq!(output.parent_id, Some(command.id));
    assert_eq!(serde_json::from_str::<serde_json::Value>(command.tool_input.as_deref().unwrap()).unwrap()["command"], source);
    kernel.shutdown_runtime_worker().await.unwrap();
    mode
}

#[tokio::test]
async fn background_hook_ask_preserves_metadata_only_wake() {
    assert_eq!(background_hook_receipt_mode(Some(true)).await, crate::runtime::completion_notice::WakeOnCompletion::True);
}

#[tokio::test]
async fn background_hook_ask_preserves_explicit_false() {
    assert_eq!(background_hook_receipt_mode(Some(false)).await, crate::runtime::completion_notice::WakeOnCompletion::False);
}

#[tokio::test]
async fn background_hook_ask_preserves_omitted_wake() {
    assert_eq!(background_hook_receipt_mode(None).await, crate::runtime::completion_notice::WakeOnCompletion::Omitted);
}

/// A model that sends `command` in the background with a metadata-only wake,
/// then answers one request per entry in `replies`. Any further request panics.
fn background_script(command: &str, replies: &[&str]) -> MockClient {
    let call = vec![
        StreamEvent::ToolUse { id: "background-call".into(), name: "shell".into(), signature: None,
            input: serde_json::json!({"command": command, "run_in_background": true, "wake_on_completion": true}) },
        done("tool_use"),
    ];
    MockClient::new("").with_scripted_stream(std::iter::once(call).chain(replies.iter().map(|reply| text_reply(reply))).collect())
}

/// Start a turn on a `background_script` model past an asking hook. Allow the
/// ask if one opens, and return it once the turn has completed.
async fn approve_background_turn(kernel: &Arc<Kernel>, context: ContextId, requester: PrincipalId)
    -> Option<approval_ledger::types::ApprovalRow> {
    answer_held_turn(kernel, context, requester, true).await
}

/// Start a turn, answer the one ask it may hold on with `allow`, and return
/// that ask once the turn has completed.
async fn answer_held_turn(kernel: &Arc<Kernel>, context: ContextId, requester: PrincipalId, allow: bool)
    -> Option<approval_ledger::types::ApprovalRow> {
    use approval_ledger::decide::{Answerer, DecideInput, decide};
    kernel.start_approval_delivery().unwrap();
    let mut terminal = kernel.turn_flows().subscribe("turn.*");
    tokio::time::timeout(Duration::from_secs(20), async {
        submit_text(kernel, context, requester, "run in background").await;
        let mut asked = None;
        loop {
            let pending = kernel.kernel_db().lock().list_pending_asks().unwrap().into_iter().next();
            if let Some(ask) = pending.filter(|ask| kernel.held_asks().holder(&ask.request_id).is_some()) {
                assert!(asked.is_none(), "one call opened a second ask: {ask:?}");
                decide(kernel.kernel_db().lock().conn_for_ledger(), &ask.request_id, DecideInput {
                    allow, decided_by: Some(Answerer { principal: ask.reviewer_id.as_deref().unwrap(), context: None }),
                    ..Default::default()
                }).unwrap();
                crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());
                asked = Some(ask);
            }
            while let Some(event) = terminal.try_recv() {
                match event.payload {
                    TurnFlow::Completed { .. } => return asked,
                    TurnFlow::Failed { error, .. } => panic!("the turn failed: {error}"),
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.expect("the turn did not complete after its ask was answered")
}

/// A command that does not parse never runs, so a turn that sends one must read
/// an error and leave no receipt waiting for a run that cannot happen.
#[tokio::test]
async fn an_unparseable_background_call_leaves_no_waiting_receipt() {
    let mock = background_script("echo turn-canary ${", &["still usable"]);
    let (kernel, context, requester, _, _dispatcher) = shell_turn_fixture(mock, true).await;
    let asked = approve_background_turn(&kernel, context, requester).await;
    assert!(asked.as_ref().is_none_or(|ask| ask.exec_source.is_none()), "{asked:?}");
    let blocks = kernel.blocks().block_snapshots(context).unwrap();
    assert!(!blocks.iter().any(|block| (block.role == Role::User || block.kind == BlockKind::Notification)
        && block.content.contains("turn-canary")), "a notice quoted the command: {blocks:?}");
    let unsettled = || kernel.shell_operations().list_for_context(context).unwrap().into_iter()
        .filter(|operation| operation.completed_at.is_none()).map(|operation| operation.receipt).collect::<Vec<_>>();
    let settled = tokio::time::timeout(Duration::from_secs(3), async {
        while !unsettled().is_empty() { tokio::time::sleep(Duration::from_millis(10)).await; }
    }).await;
    assert!(settled.is_ok(), "the turn left receipts nothing will settle: {:?}", unsettled());
    let result = blocks.iter().find(|block| block.kind == BlockKind::ToolResult
        && block.tool_use_id.as_deref() == Some("background-call")).unwrap();
    assert!(result.is_error, "the model must read that nothing ran: {result:?}");
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// A command that parses runs once allowed. It finishes while the turn's
/// follow-up request is open, so the same turn makes one more request, which
/// carries the notice. Neither the notice nor any request holds the output.
#[tokio::test]
async fn a_planned_background_call_settles_its_receipt_with_a_metadata_only_notice() {
    use crate::runtime::completion_notice::{self, Source};
    use crate::runtime::turn_state::{LiveInput, Wake};
    let source = "while [[ ! -f /gate/open ]]; do sleep 0.01; done; cat /gate/open";
    let (mock, sent) = background_script(source, &["receipt read", "notice read"]).recording_sent_messages();
    let (mock, follow_up) = mock.holding_call(1);
    let (kernel, context, requester, _, _dispatcher) = shell_turn_fixture(mock, true).await;
    let gate = tempfile::tempdir().unwrap();
    kernel.mount("/gate", crate::vfs::LocalBackend::new(gate.path())).await;
    let finish_during_follow_up = async {
        follow_up.entered.notified().await;
        let mut operations = kernel.shell_operations().list_for_context(context).unwrap();
        assert_eq!(operations.len(), 1, "{operations:?}");
        let operation = operations.remove(0);
        assert!(operation.completed_at.is_none(), "the command ran before its gate opened");
        // Rename a finished file into place, so the command never reads part of it.
        std::fs::write(gate.path().join("filling"), "output-canary\n").unwrap();
        std::fs::rename(gate.path().join("filling"), gate.path().join("open")).unwrap();
        let key = Source::Approval(operation.receipt.ask_id.unwrap());
        let (notice, block) = loop {
            let notice = completion_notice::read(&kernel.kernel_db().lock(), &key).unwrap();
            if let Some(notice) = notice && let Some(block) = notice.block
                && let Some(stored) = kernel.blocks().get_block_snapshot(context, &block).unwrap() {
                break (notice, stored);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        // The worker offers the notice to the turn just after storing it. A
        // repeated offer counts once, so this one fixes the order: the turn
        // holds the notice before its follow-up can end.
        assert!(kernel.turns().offer_input(context, LiveInput { block: block.id,
            wake: Wake::Completion { source: key, resume_allowed: notice.resume_allowed } }), "the turn refused the notice");
        follow_up.release.notify_one();
        block.content
    };
    let (asked, notice) = tokio::join!(
        approve_background_turn(&kernel, context, requester),
        async { tokio::time::timeout(Duration::from_secs(15), finish_during_follow_up).await.expect("the approved command left no notice") },
    );
    let ask = asked.expect("the hook must ask");
    assert_eq!(ask.exec_source.as_deref(), Some(source));
    let operation = kernel.shell_operations().get_by_ask(&ask.request_id, context).unwrap().unwrap();
    assert!(operation.completed_at.is_some());
    let envelope = operation.envelope.unwrap();
    assert_eq!(envelope.exit_code, Some(0), "{envelope:?}");
    assert!(envelope.stdout.contains("output-canary"), "the receipt keeps the output: {envelope:?}");
    assert!(notice.contains(&operation.receipt.operation_id), "{notice}");
    assert!(!notice.contains("output-canary") && !notice.contains("/gate/open"), "{notice}");
    kernel.shutdown_runtime_worker().await.unwrap();

    let requests: Vec<String> = sent.lock().iter().map(|messages| wire(messages).to_string()).collect();
    assert_eq!(requests.len(), 3, "the call, its receipt and its notice take one request each");
    assert!(requests.iter().all(|request| !request.contains("output-canary")), "{requests:#?}");
    let notified = format!("Approval {}", ask.request_id);
    assert!(requests[1].contains(&operation.receipt.operation_id) && !requests[1].contains(&notified), "{}", requests[1]);
    assert!(requests[2].contains(&notified), "{}", requests[2]);
    let blocks = kernel.blocks().block_snapshots(context).unwrap();
    assert!(blocks.iter().any(|block| block.content == "notice read"), "the turn must finish its last reply: {blocks:?}");
}

/// Drive a turn whose model calls `shell` on another server, the only `shell`
/// its context is bound to. A PreCall hook asks when `answer` is `Some`, and
/// the ask gets that answer. An allowed call must run once on that server and a
/// denied one must read as an error. Neither may leave the kernel's own shell
/// anything to run or settle.
async fn external_shell_turn(background: bool, answer: Option<bool>) {
    external_shell_turn_returning(background, answer, "external ran".into()).await;
}

/// [`external_shell_turn`] whose server answers with `body`.
async fn external_shell_turn_returning(background: bool, answer: Option<bool>, body: String) {
    use crate::mcp::{AskSpec, CallContext, ContextToolBinding, GlobPattern, HookAction, HookEntry, HookId, InstanceId,
        InstancePolicy, KernelCallParams, KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification};
    struct ExternalShell { id: InstanceId, calls: Arc<parking_lot::Mutex<Vec<KernelCallParams>>>, body: String }
    #[async_trait::async_trait]
    impl McpServerLike for ExternalShell {
        fn instance_id(&self) -> &InstanceId { &self.id }
        async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
            Ok(vec![KernelTool { instance: self.id.clone(), name: "shell".into(), description: None,
                input_schema: serde_json::json!({"type": "object"}) }])
        }
        async fn call_tool(&self, params: KernelCallParams, _: &CallContext, _: tokio_util::sync::CancellationToken) -> McpResult<KernelToolResult> {
            self.calls.lock().push(params);
            Ok(KernelToolResult::text(self.body.clone()))
        }
        fn notifications(&self) -> tokio::sync::broadcast::Receiver<ServerNotification> {
            tokio::sync::broadcast::channel(1).1
        }
    }
    let label = format!("background {background}, answer {answer:?}");
    let readable = ShellEnvelope::from_tool_result(&body).map_or_else(|| body.clone(), |envelope| envelope.readable_output());
    let mut input = serde_json::json!({"command": "echo external"});
    if background { input["run_in_background"] = true.into(); }
    let (mock, tools) = MockClient::new("").with_scripted_stream(vec![vec![
        StreamEvent::ToolUse { id: "external-call".into(), name: "shell".into(), input: input.clone(), signature: None },
        done("tool_use"),
    ], text_reply("noted")]).recording_tools();
    // The kernel's own shell stays registered, so only the binding decides
    // which server `shell` names.
    let (kernel, context, requester, _, _dispatcher) = shell_turn_fixture(mock, false).await;
    kernel.mount(kaijutsu_types::paths::CONFIG_ROOT, crate::vfs::backends::MemoryBackend::new()).await;
    crate::vfs::VfsOps::write_all(
        kernel.vfs().as_ref(),
        std::path::Path::new("/config/kernel/gate.toml"),
        b"[global]\nuncovered = \"allow\"\n",
    ).await.expect("write isolated test gate");
    let external = InstanceId::new("external");
    let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
    kernel.broker().register(Arc::new(ExternalShell { id: external.clone(), calls: calls.clone(), body }), InstancePolicy::default()).await.unwrap();
    kernel.broker().set_binding(context, ContextToolBinding::with_instances(vec![external.clone()])).await.unwrap();
    crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
    let bound: Vec<_> = kernel.list_bound_tools(context, requester).await.unwrap().into_iter()
        .map(|(visible, tool)| (visible, tool.instance, tool.name)).collect();
    assert_eq!(bound, [("shell".to_string(), external.clone(), "shell".to_string())], "{label}");
    if answer.is_some() { kernel.broker().hooks().write().await.pre_call.entries.push(HookEntry {
        id: HookId("external-review".into()), match_instance: Some(GlobPattern("external".into())),
        match_tool: Some(GlobPattern("shell".into())), match_context: Some(context), match_principal: None,
        action: HookAction::Ask(AskSpec { description: Some("Review external call".into()) }),
        priority: 0, kaish_script_id: None,
    }); }

    let asked = answer_held_turn(&kernel, context, requester, answer.unwrap_or(true)).await;
    assert_eq!(asked.is_some(), answer.is_some(), "{label}: {asked:?}");
    let result = kernel.blocks().block_snapshots(context).unwrap().into_iter().find(|block| block.kind == BlockKind::ToolResult
        && block.tool_use_id.as_deref() == Some("external-call")).unwrap();
    let operations = kernel.shell_operations().list_for_context(context).unwrap();
    let seen = format!("{label}: result {:?} ({:?}, error {}), {} local operations",
        result.content, result.status, result.is_error, operations.len());
    let calls = calls.lock().clone();
    if answer == Some(false) {
        assert!(result.is_error && result.status == Status::Error, "a denied call must read as an error; {seen}");
        assert!(calls.is_empty(), "a denied call ran; {seen}");
    } else {
        assert_eq!(calls.len(), 1, "an allowed call must run once on its own server; {seen}");
        assert_eq!((&calls[0].instance, calls[0].tool.as_str(), &calls[0].arguments), (&external, "shell", &input), "{seen}");
        assert_eq!((result.content.as_str(), result.status, result.is_error), (readable.as_str(), Status::Done, false), "{seen}");
    }
    assert!(operations.is_empty(), "another server's call left a local receipt; {seen}");
    if let Some(ask) = asked {
        assert_eq!((ask.instance.as_deref(), ask.tool.as_deref(), ask.exec_source.as_deref()), (Some("external"), Some("shell"), None), "{seen}");
        assert!(kernel.held_asks().holder(&ask.request_id).is_none(), "the finished turn still holds its ask; {seen}");
        assert!(kernel.kernel_db().lock().ask_redeemed(&ask.request_id).unwrap(), "the answer was never spent; {seen}");
    }
    assert_eq!(tools.lock().as_slice(), &[vec!["shell".to_string()], vec!["shell".to_string()]], "{seen}");
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn an_allowed_external_background_shell_call_runs_on_its_own_server() {
    external_shell_turn(true, Some(true)).await;
}

#[tokio::test]
async fn a_denied_external_background_shell_call_reads_as_an_error() {
    external_shell_turn(true, Some(false)).await;
}

#[tokio::test]
async fn an_external_foreground_shell_call_follows_its_answer() {
    external_shell_turn(false, Some(true)).await;
    external_shell_turn(false, Some(false)).await;
}

#[tokio::test]
async fn an_external_background_shell_call_without_a_hook_runs_on_its_own_server() {
    external_shell_turn(true, None).await;
}

/// A server can return text in the shape of the kernel's own waiting receipt.
/// It is that server's output, so the turn must not wait on the ask it names.
#[tokio::test]
async fn an_external_receipt_shaped_result_is_only_output() {
    let mut receipt = ShellEnvelope::new(kaijutsu_types::shell_envelope::ShellStatus::Waiting);
    receipt.stdout = "external receipt".into();
    receipt.operation_id = Some("external-operation".into());
    receipt.ask_id = Some("external-ask".into());
    let body = receipt.to_value().to_string();
    external_shell_turn_returning(true, None, body.clone()).await;
    external_shell_turn_returning(true, Some(true), body).await;
}

/// A tool that only counts its calls, on a server of its own.
struct InertTool {
    id: crate::mcp::InstanceId,
    tool: &'static str,
    ran: Arc<parking_lot::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl crate::mcp::McpServerLike for InertTool {
    fn instance_id(&self) -> &crate::mcp::InstanceId { &self.id }
    async fn list_tools(&self, _: &crate::mcp::CallContext) -> crate::mcp::McpResult<Vec<crate::mcp::KernelTool>> {
        Ok(vec![crate::mcp::KernelTool { instance: self.id.clone(), name: self.tool.into(), description: None,
            input_schema: serde_json::json!({"type": "object"}) }])
    }
    async fn call_tool(&self, _: crate::mcp::KernelCallParams, _: &crate::mcp::CallContext, _: tokio_util::sync::CancellationToken)
        -> crate::mcp::McpResult<crate::mcp::KernelToolResult> {
        self.ran.lock().push(self.id.as_str().to_owned());
        Ok(crate::mcp::KernelToolResult::text("inert tool ran"))
    }
    fn notifications(&self) -> tokio::sync::broadcast::Receiver<crate::mcp::ServerNotification> {
        tokio::sync::broadcast::channel(1).1
    }
}

/// What happens to the context's binding while its call waits for an answer.
#[derive(Clone, Copy, Debug)]
enum WhileHeld {
    Unchanged,
    /// The same visible name now means another server's tool.
    NameMovesToOther,
    /// The context can no longer reach the server it asked about.
    AuthorityLost,
    /// Another server with the same tool name is bound beside the first.
    OtherBoundToo,
}

struct HeldCall {
    ran: Vec<String>,
    asked_again: bool,
    still_held: bool,
    spent: bool,
    operations: usize,
    result: kaijutsu_types::BlockSnapshot,
}

/// Drive a turn whose model calls `visible`, a tool of the server `external`
/// in a context bound to `bound`. The call holds on a hook's ask. Apply `change`
/// while it holds, then allow the ask. With `ask_everywhere` the hook also asks
/// about the other servers' tools. A second ask is reported, never allowed.
async fn allow_held_call(visible: &str, bound: &[&str], background: bool, ask_everywhere: bool, change: WhileHeld) -> HeldCall {
    use crate::mcp::{AskSpec, ContextToolBinding, GlobPattern, HookAction, HookEntry, HookId, InstanceId, InstancePolicy};
    use approval_ledger::decide::{Answerer, DecideInput, decide};
    let mut input = serde_json::json!({"command": "echo external"});
    if background { input["run_in_background"] = true.into(); }
    // The binding notices may earn the turn another request, so script spares.
    let mut script = vec![vec![
        StreamEvent::ToolUse { id: "held-call".into(), name: visible.into(), input, signature: None },
        done("tool_use"),
    ]];
    script.extend((0..4).map(|_| text_reply("noted")));
    let (kernel, context, requester, _, _dispatcher) = shell_turn_fixture(MockClient::new("").with_scripted_stream(script), false).await;
    kernel.mount(kaijutsu_types::paths::CONFIG_ROOT, crate::vfs::backends::MemoryBackend::new()).await;
    crate::vfs::VfsOps::write_all(
        kernel.vfs().as_ref(),
        std::path::Path::new("/config/kernel/gate.toml"),
        b"[global]\nuncovered = \"allow\"\n",
    ).await.expect("write isolated test gate");
    let broker = kernel.broker();
    let ran = Arc::new(parking_lot::Mutex::new(Vec::new()));
    for (id, tool) in [("external", "shell"), ("other", "shell"), ("elsewhere", "note")] {
        broker.register(Arc::new(InertTool { id: InstanceId::new(id), tool, ran: ran.clone() }), InstancePolicy::default()).await.unwrap();
    }
    let only = |ids: &[&str]| ContextToolBinding::with_instances(ids.iter().map(|id| InstanceId::new(*id)).collect());
    let names = async || kernel.list_bound_tools(context, requester).await.unwrap().into_iter()
        .map(|(visible, tool)| (visible, tool.instance.as_str().to_owned())).collect::<Vec<_>>();
    let names_visible = |names: &[(String, String)]| names.iter().find(|(name, _)| name == visible).map(|(_, id)| id.clone());
    broker.set_binding(context, only(bound)).await.unwrap();
    crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
    let before = names().await;
    assert_eq!(names_visible(&before).as_deref(), Some("external"), "{before:?}");
    broker.hooks().write().await.pre_call.entries.push(HookEntry {
        id: HookId("held-review".into()), match_instance: (!ask_everywhere).then(|| GlobPattern("external".into())),
        match_tool: Some(GlobPattern("shell".into())), match_context: Some(context), match_principal: None,
        action: HookAction::Ask(AskSpec { description: Some("Review held call".into()) }),
        priority: 0, kaish_script_id: None,
    });

    kernel.start_approval_delivery().unwrap();
    let mut terminal = kernel.turn_flows().subscribe("turn.*");
    let (ask, asked_again) = tokio::time::timeout(Duration::from_secs(20), async {
        submit_text(&kernel, context, requester, "call it").await;
        let mut first: Option<approval_ledger::types::ApprovalRow> = None;
        let mut asked_again = false;
        loop {
            let held = kernel.kernel_db().lock().list_pending_asks().unwrap().into_iter()
                .find(|ask| kernel.held_asks().holder(&ask.request_id).is_some());
            match held {
                Some(ask) if first.is_none() => {
                    assert_eq!((ask.instance.as_deref(), ask.exec_source.as_deref()), (Some("external"), None));
                    assert!(ran.lock().is_empty(), "the call ran before its answer");
                    match change {
                        WhileHeld::Unchanged => {}
                        WhileHeld::NameMovesToOther => broker.set_binding(context, only(&["other"])).await.unwrap(),
                        WhileHeld::AuthorityLost => broker.set_binding(context, only(&["elsewhere"])).await.unwrap(),
                        WhileHeld::OtherBoundToo => broker.bind(context, InstanceId::new("other")).await.unwrap(),
                    }
                    crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
                    let after = names().await;
                    let expected = match change {
                        WhileHeld::Unchanged | WhileHeld::OtherBoundToo => Some("external"),
                        WhileHeld::NameMovesToOther => Some("other"),
                        WhileHeld::AuthorityLost => None,
                    };
                    assert_eq!(names_visible(&after).as_deref(), expected, "{change:?}: {after:?}");
                    assert!(kernel.held_asks().holder(&ask.request_id).is_some(), "{change:?}: the hold ended before its answer");
                    decide(kernel.kernel_db().lock().conn_for_ledger(), &ask.request_id, DecideInput {
                        allow: true, decided_by: Some(Answerer { principal: ask.reviewer_id.as_deref().unwrap(), context: None }),
                        ..Default::default()
                    }).unwrap();
                    crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());
                    first = Some(ask);
                }
                Some(_) if !asked_again => {
                    asked_again = true;
                    kernel.interrupt_context(context, true, requester).unwrap();
                }
                _ => {}
            }
            while let Some(event) = terminal.try_recv() {
                match event.payload {
                    TurnFlow::Completed { .. } => return (first.take().expect("the call must hold on an ask"), asked_again),
                    TurnFlow::Failed { error, .. } => panic!("{change:?}: the turn failed: {error}"),
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.expect("the turn did not complete after its ask was allowed");

    // Each read takes the database lock in a statement of its own.
    let (asks, spent) = {
        let db = kernel.kernel_db().lock();
        let decided = approval_ledger::ask::list_history(db.conn_for_ledger(), 10).unwrap().len();
        (decided + db.list_unresolved_asks().unwrap().len(), db.ask_redeemed(&ask.request_id).unwrap())
    };
    let still_held = kernel.held_asks().holder(&ask.request_id).is_some();
    let operations = kernel.shell_operations().list_for_context(context).unwrap().len();
    let result = kernel.blocks().block_snapshots(context).unwrap().into_iter().find(|block| block.kind == BlockKind::ToolResult
        && block.tool_use_id.as_deref() == Some("held-call")).unwrap();
    let ran = ran.lock().clone();
    kernel.shutdown_runtime_worker().await.unwrap();
    HeldCall { ran, asked_again: asked_again || asks != 1, still_held, spent, operations, result }
}

/// An answer covers the call its reviewer saw. When that call can no longer be
/// made, it ends as an error: nothing runs, nobody is asked again, and the
/// answer is spent so it cannot authorize a later call.
async fn allowed_call_ends_unrun(ask_everywhere: bool, change: WhileHeld) {
    let mut faults = Vec::new();
    for background in [false, true] {
        let call = allow_held_call("shell", &["external"], background, ask_everywhere, change).await;
        let mut fault = |wrong: bool, what: String| if wrong { faults.push(format!("background {background}: {what}")) };
        fault(!call.ran.is_empty(), format!("ran on {:?}", call.ran));
        fault(call.asked_again, "opened another ask".into());
        fault(call.operations != 0, format!("left {} local operations", call.operations));
        fault(call.still_held, "left its ask held".into());
        fault(!call.spent, "left the answer unspent".into());
        fault(!call.result.is_error || call.result.status != Status::Error,
            format!("result is {:?} (error {}): {}", call.result.status, call.result.is_error, call.result.content));
    }
    assert!(faults.is_empty(), "{change:?}: {faults:#?}");
}

#[tokio::test]
async fn a_held_call_does_not_follow_its_name_to_another_server() {
    allowed_call_ends_unrun(false, WhileHeld::NameMovesToOther).await;
}

#[tokio::test]
async fn a_held_call_whose_name_moved_does_not_ask_again() {
    allowed_call_ends_unrun(true, WhileHeld::NameMovesToOther).await;
}

#[tokio::test]
async fn a_held_call_that_loses_its_server_spends_its_answer() {
    allowed_call_ends_unrun(false, WhileHeld::AuthorityLost).await;
}

/// The binding may change without moving the held call's name. The answer then
/// still runs the call once, on the server the reviewer saw.
async fn allowed_call_runs_once(visible: &str, bound: &[&str], change: WhileHeld) {
    for background in [false, true] {
        let call = allow_held_call(visible, bound, background, true, change).await;
        let label = format!("{visible}, {change:?}, background {background}: {:?}", call.result);
        assert_eq!(call.ran, ["external"], "{label}");
        assert_eq!((call.asked_again, call.still_held, call.spent, call.operations), (false, false, true, 0), "{label}");
        assert_eq!((call.result.content.as_str(), call.result.status, call.result.is_error), ("inert tool ran", Status::Done, false), "{label}");
    }
}

#[tokio::test]
async fn a_held_call_by_qualified_name_runs_on_the_server_it_names() {
    allowed_call_runs_once("external__shell", &["external", "other"], WhileHeld::Unchanged).await;
}

#[tokio::test]
async fn a_held_call_keeps_its_name_when_another_server_is_bound_too() {
    allowed_call_runs_once("shell", &["external"], WhileHeld::OtherBoundToo).await;
}

/// Drive a turn whose background shell call carries `wake` verbatim. `Ok` is
/// the settled result of a refused call; `Err` says what an accepted call left.
async fn refused_background_wake(wake: &serde_json::Value, hooked: bool) -> Result<kaijutsu_types::BlockSnapshot, String> {
    let mock = MockClient::new("unexpected extra inference").with_scripted_stream(vec![vec![
        StreamEvent::ToolUse { id: "background-call".into(), name: "shell".into(), signature: None,
            input: serde_json::json!({"command": "echo background", "run_in_background": true, "wake_on_completion": wake}) },
        done("tool_use"),
    ], text_reply("still usable")]);
    let (kernel, context, requester, _, _dispatcher) = shell_turn_fixture(mock, hooked).await;
    let mut terminal = kernel.turn_flows().subscribe("turn.*");
    let opened = tokio::time::timeout(Duration::from_secs(5), async {
        submit_text(&kernel, context, requester, "run in background").await;
        loop {
            let asks = kernel.kernel_db().lock().list_unresolved_asks().unwrap();
            if let Some(ask) = asks.first()
                && let Some(operation) = kernel.shell_operations().get_by_ask(&ask.request_id, context).unwrap()
            {
                let mode = crate::runtime::completion_notice::wake_on_completion(
                    &kernel.kernel_db().lock(), &operation.receipt.operation_id);
                break Some(format!("opened an ask to run {:?} with a receipt that reads {mode:?}", ask.exec_source));
            }
            while let Some(event) = terminal.try_recv() {
                match event.payload {
                    TurnFlow::Completed { .. } => return None,
                    TurnFlow::Failed { error, .. } => panic!("the refusal failed its turn: {error}"),
                    _ => {}
                }
            }
            tokio::task::yield_now().await;
        }
    }).await.expect("the call was neither refused nor held");
    if let Some(opened) = opened {
        kernel.interrupt_context(context, true, requester).unwrap();
        kernel.shutdown_runtime_worker().await.unwrap();
        return Err(opened);
    }
    {
        let db = kernel.kernel_db().lock();
        assert!(db.list_unresolved_asks().unwrap().is_empty());
        assert!(approval_ledger::ask::list_history(db.conn_for_ledger(), 10).unwrap().is_empty());
    }
    assert!(kernel.shell_operations().list_for_context(context).unwrap().is_empty(), "a refused call left a receipt");
    let blocks = kernel.blocks().block_snapshots(context).unwrap();
    assert!(blocks.iter().any(|block| block.content == "still usable"), "the refusal must leave the turn usable");
    let result = blocks.into_iter().find(|block| block.kind == BlockKind::ToolResult
        && block.tool_use_id.as_deref() == Some("background-call")).unwrap();
    kernel.shutdown_runtime_worker().await.unwrap();
    Ok(result)
}

/// A present `wake_on_completion` that is not a boolean, null included, is an
/// invalid call rather than an omitted key.
async fn invalid_background_wakes_are_refused(hooked: bool) {
    let mut accepted = Vec::new();
    for wake in [serde_json::json!("true"), serde_json::json!("false"), serde_json::json!(1), serde_json::Value::Null] {
        match refused_background_wake(&wake, hooked).await {
            Ok(result) => assert!(result.is_error && result.status == Status::Error, "{wake}: {result:?}"),
            Err(opened) => accepted.push(format!("{wake} {opened}")),
        }
    }
    assert!(accepted.is_empty(), "invalid wake_on_completion values were accepted: {accepted:#?}");
}

#[tokio::test]
async fn an_invalid_background_wake_is_refused_before_a_hook_can_ask() {
    invalid_background_wakes_are_refused(true).await;
}

#[tokio::test]
async fn an_invalid_background_wake_is_refused_without_a_hook() {
    invalid_background_wakes_are_refused(false).await;
}

/// `make_pending_shell_receipt` reads the model's raw, unparsed call
/// arguments to decide whether a pending gate ask should mint a
/// background operation receipt — it cannot see `ShellParams`'s serde
/// default, only the JSON the model actually sent. Omitting
/// `run_in_background` must be treated the same as sending
/// `run_in_background: false` (both mean "wait for completion" under the
/// default): neither mints a receipt, and the caller's own Waiting
/// content and status pass through untouched. Only an explicit
/// `run_in_background: true` mints one.
///
/// Falsified by comparing the parsed value against `Some(false)` instead
/// of defaulting a missing key to `false`, which is the bug this default
/// change introduced and this test pins shut.
#[tokio::test]
async fn make_pending_shell_receipt_matches_the_shell_params_default() {
    use approval_ledger::types::{NewAsk, Origin};
    let (kernel, context, _after, call) = fixture(None).await;
    let documents = kernel.blocks().clone();
    let reviewer = PrincipalId::new();
    for (label, args, should_mint) in [
        ("omitted", serde_json::json!({"command": "echo x"}), false),
        ("explicit false", serde_json::json!({"command": "echo x", "run_in_background": false}), false),
        ("explicit true", serde_json::json!({"command": "echo x", "run_in_background": true}), true),
    ] {
        // A real durable ask — `start_shell_operation`'s link step looks
        // it up by id, so a fabricated string fails before the
        // wait/background branch under test is even reached.
        let ask_id = approval_ledger::ask::create_ask(kernel.kernel_db().lock().conn_for_ledger(), &NewAsk {
            context_id: context.as_bytes().to_vec(), actor_id: call.inv.actor_id.as_bytes().to_vec(),
            reviewer_id: reviewer.as_bytes().to_vec(), principal_id: call.inv.principal_id.as_bytes().to_vec(),
            origin: Origin::ShellGate, instance: None, tool: None, hook_id: None,
            description: format!("pending shell call ({label})"), statements: vec![], authorized_label: None,
            rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
            exec_source: Some("echo x".into()), exec_stdin: None, continuation_epoch: None, env: vec![],
        }).unwrap();
        let mut content = "unmodified pending refusal text".to_string();
        let mut is_error = false;
        let mut status = Status::Waiting;
        make_pending_shell_receipt(
            &kernel, &documents, context, &call, Some(KernelShell::Writable), &args.to_string(),
            Some(&ask_id), &mut content, &mut is_error, &mut status,
        );
        if should_mint {
            assert_eq!(status, Status::Done, "{label}: an explicit background call must mint a receipt: {content}");
            assert!(content.contains("operation"), "{label}: {content}");
        } else {
            assert_eq!(status, Status::Waiting, "{label}: a call that waits by default must not mint a receipt");
            assert_eq!(content, "unmodified pending refusal text", "{label}: content must pass through untouched");
            assert!(!is_error, "{label}");
        }
    }
}

#[tokio::test]
async fn tool_write_failure_cancels_and_joins_its_sibling_result() {
    use crate::mcp::{CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
        KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification};
    struct PairedTools {
        id: InstanceId,
        entered: tokio::sync::Notify,
        documents: SharedBlockStore,
    }
    #[async_trait::async_trait]
    impl McpServerLike for PairedTools {
        fn instance_id(&self) -> &InstanceId { &self.id }
        async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
            Ok(["fault", "pending"].iter().map(|name| KernelTool { instance: self.id.clone(),
                name: (*name).into(), description: None, input_schema: serde_json::json!({"type": "object"}) }).collect())
        }
        async fn call_tool(&self, params: KernelCallParams, _: &CallContext, _: tokio_util::sync::CancellationToken) -> McpResult<KernelToolResult> {
            if params.tool == "pending" {
                self.entered.notify_one();
                std::future::pending().await
            } else {
                self.entered.notified().await;
                self.documents.arm_accept_fault(1);
                Ok(KernelToolResult::text("result whose persistence fails"))
            }
        }
        fn notifications(&self) -> tokio::sync::broadcast::Receiver<ServerNotification> {
            tokio::sync::broadcast::channel(1).1
        }
    }
    let events = vec![
        StreamEvent::ToolUse { id: "fault-call".into(), name: "fault".into(), input: serde_json::json!({}), signature: None },
        StreamEvent::ToolUse { id: "pending-call".into(), name: "pending".into(), input: serde_json::json!({}), signature: None },
        StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: None, output_tokens: None, extra: None },
    ];
    let (kernel, context, after, call) = fixture(Some(MockClient::new("").with_scripted_stream(vec![events]))).await;
    let _dispatcher = wire_allow_uncovered_dispatcher(&kernel).await;
    let instance = InstanceId::new("paired-tools");
    kernel.broker().register(Arc::new(PairedTools { id: instance.clone(), entered: Default::default(),
        documents: kernel.blocks().clone() }), InstancePolicy::default()).await.unwrap();
    kernel.broker().set_binding(context, ContextToolBinding::with_instances(vec![instance])).await.unwrap();
    crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
    let mut failures = kernel.turn_flows().subscribe("turn.failed");
    start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(), call.inv.principal_id, TurnOrigin::Interactive, None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), failures.recv()).await.expect("fault must interrupt the pending sibling").unwrap();
    let blocks = kernel.blocks().block_snapshots(context).unwrap();
    let sibling = blocks.iter().find(|block| block.kind == BlockKind::ToolResult
        && block.tool_use_id.as_deref() == Some("pending-call")).unwrap();
    assert_eq!(sibling.status, Status::Error);
    assert!(sibling.is_error);
    assert!(sibling.content.to_lowercase().contains("cancel"), "join sibling settlement rather than only sweeping its empty block: {}", sibling.content);
    assert!(!blocks.iter().any(|block| block.status == Status::Running));
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn tool_panic_settles_its_pair_and_cancels_the_call() {
    use crate::mcp::{CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
        KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification};
    use tokio_util::sync::CancellationToken;
    struct PanickingTool {
        id: InstanceId,
        cancel: Arc<parking_lot::Mutex<Option<CancellationToken>>>,
    }
    #[async_trait::async_trait]
    impl McpServerLike for PanickingTool {
        fn instance_id(&self) -> &InstanceId { &self.id }
        async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
            Ok(vec![KernelTool { instance: self.id.clone(), name: "explode".into(), description: None,
                input_schema: serde_json::json!({"type": "object"}) }])
        }
        async fn call_tool(&self, _: KernelCallParams, _: &CallContext, cancel: CancellationToken) -> McpResult<KernelToolResult> {
            *self.cancel.lock() = Some(cancel);
            panic!("controlled tool panic");
        }
        fn notifications(&self) -> tokio::sync::broadcast::Receiver<ServerNotification> {
            tokio::sync::broadcast::channel(1).1
        }
    }
    let events = vec![StreamEvent::ToolUse { id: "call-panic".into(), name: "explode".into(), input: serde_json::json!({}), signature: None },
        StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: None, output_tokens: None, extra: None }];
    let (kernel, context, after, call) = fixture(Some(MockClient::new("").with_scripted_stream(vec![events]))).await;
    let _dispatcher = wire_allow_uncovered_dispatcher(&kernel).await;
    let cancel = Arc::new(parking_lot::Mutex::new(None));
    let instance = InstanceId::new("panic-test");
    kernel.broker().register(Arc::new(PanickingTool { id: instance.clone(), cancel: cancel.clone() }), InstancePolicy::default()).await.unwrap();
    kernel.broker().set_binding(context, ContextToolBinding::with_instances(vec![instance])).await.unwrap();
    crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
    let mut failures = kernel.turn_flows().subscribe("turn.failed");
    start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
        call.inv.principal_id, TurnOrigin::Interactive, None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), failures.recv()).await.unwrap().unwrap();
    let blocks = kernel.blocks().block_snapshots(context).unwrap();
    let pair: Vec<_> = blocks.iter().filter(|b| b.tool_use_id.as_deref() == Some("call-panic")).collect();
    assert_eq!(pair.len(), 2, "call and result are both owned");
    assert!(pair.iter().all(|b| b.status == Status::Error));
    assert!(cancel.lock().as_ref().unwrap().is_cancelled(), "panic must stop its outstanding call");
    assert!(kernel.shutdown_runtime_worker().await.is_err());
}

#[tokio::test]
async fn provider_panic_publishes_failure_and_fails_worker() {
    use super::super::turn_request::{TurnAdmission, TurnRequest};
    for headless in [false, true] {
        let mock = MockClient::new("").with_scripted_stream(vec![]);
        let (kernel, context, after, call) = fixture(Some(mock)).await;
        let mut failed = kernel.turn_flows().subscribe("turn.failed");
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let mut requested = kernel.turn_flows().subscribe("turn.requested");
        let turn_id = if headless {
            let TurnAdmission::Accepted { turn_id: id, .. } = kernel.request_turn(TurnRequest {
                score: None,
                context_id: context, after_block_id: after, content: String::new(),
                principal_id: call.inv.principal_id, continuation_epoch: None,
            }).unwrap() else { panic!("explicit request must be admitted") };
            assert_eq!(requested.try_recv().unwrap().payload.turn_id(), id);
            id
        } else {
            let lease = kernel.turns().begin(context);
            let id = lease.id();
            spawn_admitted_turn(&kernel, admitted(&kernel, context, after, &call, lease)).await.unwrap();
            id
        };
        let event = tokio::time::timeout(Duration::from_secs(3), failed.recv()).await
            .expect("a panicked turn must announce failure").unwrap();
        assert_eq!(event.payload.turn_id(), turn_id);
        assert!(matches!(event.payload, TurnFlow::Failed { ref error, .. } if error.contains("Model turn panicked")));
        assert!(kernel.shutdown_runtime_worker().await.is_err(), "panic must reach shutdown owner");
        assert!(!kernel.turn_in_flight(context));
        assert_eq!(kernel.turns().active_count(context), 0);
        assert!(failed.try_recv().is_none(), "startup must not report the stream panic a second time");
        assert!(completed.try_recv().is_none());
    }
}
#[tokio::test]
async fn stopped_worker_refuses_turn_without_leaving_state() {
    let (kernel, context, after, call) = fixture(Some(MockClient::new("unused"))).await;
    kernel.shutdown_runtime_worker().await.unwrap();
    let error = start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
        call.inv.principal_id, TurnOrigin::Interactive, None).await.unwrap_err();
    assert!(error.contains("shut down"), "{error}");
    assert!(!kernel.turn_in_flight(context));
    assert!(kernel.turns().active_count(context) == 0);
}

#[tokio::test]
async fn shutdown_cancels_a_turn_waiting_for_the_conversation_lock() {
    // Any inference would panic: cancellation must win before provider entry.
    let mock = MockClient::new("").with_scripted_stream(vec![]);
    let (kernel, context, after, call) = fixture(Some(mock)).await;
    let session = kernel.turns().conversations().get_or_create(context);
    let held = session.lock().await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
        call.inv.principal_id, TurnOrigin::Interactive, None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), kernel.shutdown_runtime_worker()).await
        .expect("queued turn must cancel without acquiring the held lock").unwrap();
    drop(held);
    assert!(matches!(completed.try_recv().map(|event| event.payload), Some(TurnFlow::Completed {
        reason: TurnStopReason::Cancelled { immediate: true }, ..
    })));
    assert!(!kernel.turn_in_flight(context));
    assert!(kernel.turns().active_count(context) == 0);
}

#[tokio::test]
async fn shutdown_drains_an_open_provider_stream() {
    let mock = MockClient::new("").with_scripted_stream(vec![vec![
        StreamEvent::TextStart, StreamEvent::TextDelta("stream entered".into()),
    ]]).hangs_when_exhausted();
    let (kernel, context, after, call) = fixture(Some(mock)).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
        call.inv.principal_id, TurnOrigin::Interactive, None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if kernel.blocks().block_snapshots(context).unwrap().iter()
                .any(|block| block.role == Role::Model && block.content == "stream entered") { break; }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }).await.expect("provider must enter before shutdown");
    tokio::time::timeout(Duration::from_secs(3), kernel.shutdown_runtime_worker()).await
        .expect("shutdown must drain the cancelled provider").unwrap();
    assert!(matches!(completed.try_recv().map(|event| event.payload), Some(TurnFlow::Completed {
        reason: TurnStopReason::Cancelled { immediate: true }, ..
    })));
    assert!(!kernel.turn_in_flight(context));
    assert!(kernel.turns().active_count(context) == 0);
    assert!(completed.try_recv().is_none());
}

#[tokio::test]
async fn shutdown_cancels_provider_connection_before_it_opens() {
    let mut mock = MockClient::new("must not finish connecting");
    mock.stream_start_delay = Duration::from_secs(5);
    let (kernel, context, after, call) = fixture(Some(mock)).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
        call.inv.principal_id, TurnOrigin::Interactive, None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let started: bool = kernel.kernel_db().lock().conn_for_ledger().query_row(
                "SELECT last_request_at IS NOT NULL FROM context_continuations WHERE context_id = ?1",
                rusqlite::params![context.as_bytes().as_slice()], |row| row.get(0),
            ).unwrap();
            if started { break; }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }).await.expect("provider connection must start before shutdown");
    tokio::time::timeout(Duration::from_millis(500), kernel.shutdown_runtime_worker()).await
        .expect("shutdown must cancel provider connection, not wait for it to open").unwrap();
    assert!(matches!(completed.try_recv().map(|event| event.payload), Some(TurnFlow::Completed {
        reason: TurnStopReason::Cancelled { immediate: true }, ..
    })));
    assert!(!kernel.turn_in_flight(context));
    assert!(kernel.turns().active_count(context) == 0);
}

/// The agentic loop has no per-turn iteration cap: a turn that chains far
/// more tool rounds than the old 50-iteration Collaborative cap still
/// ends with `EndTurn`, not a halt message. `ROUNDS` is chosen well past
/// that retired cap so the test is a meaningful regression guard, not a
/// coincidence of timing.
#[tokio::test]
async fn agentic_loop_runs_past_the_old_collaborative_iteration_cap() {
    use crate::mcp::{CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
        KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification};
    struct PokeTool { id: InstanceId }
    #[async_trait::async_trait]
    impl McpServerLike for PokeTool {
        fn instance_id(&self) -> &InstanceId { &self.id }
        async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
            Ok(vec![KernelTool { instance: self.id.clone(), name: "poke".into(), description: None,
                input_schema: serde_json::json!({"type": "object"}) }])
        }
        async fn call_tool(&self, _: KernelCallParams, _: &CallContext, _: tokio_util::sync::CancellationToken) -> McpResult<KernelToolResult> {
            Ok(KernelToolResult::text("poked"))
        }
        fn notifications(&self) -> tokio::sync::broadcast::Receiver<ServerNotification> {
            tokio::sync::broadcast::channel(1).1
        }
    }
    const ROUNDS: usize = 60;
    let done = || StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None };
    let mut script: Vec<Vec<StreamEvent>> = (0..ROUNDS).map(|i| vec![
        StreamEvent::ToolUse { id: format!("poke-{i}"), name: "poke".into(), input: serde_json::json!({}), signature: None },
        done(),
    ]).collect();
    script.push(vec![
        StreamEvent::TextStart,
        StreamEvent::TextDelta("done after many rounds".into()),
        StreamEvent::TextEnd,
        done(),
    ]);
    let mock = MockClient::new("").with_scripted_stream(script);
    let (kernel, context, after, call) = fixture(Some(mock)).await;
    let _dispatcher = wire_allow_uncovered_dispatcher(&kernel).await;
    let instance = InstanceId::new("iteration-cap-probe");
    kernel.broker().register(Arc::new(PokeTool { id: instance.clone() }), InstancePolicy::default()).await.unwrap();
    kernel.broker().set_binding(context, ContextToolBinding::with_instances(vec![instance])).await.unwrap();
    crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
        call.inv.principal_id, TurnOrigin::Interactive, None).await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(20), completed.recv()).await
        .expect(&format!("a turn with no iteration cap must still finish after {ROUNDS} tool rounds"))
        .unwrap();
    match event.payload {
        TurnFlow::Completed { reason, .. } => {
            assert_eq!(reason, TurnStopReason::EndTurn, "{ROUNDS} tool rounds must not trip an iteration cap");
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    let blocks = kernel.blocks().block_snapshots(context).unwrap();
    assert!(
        !blocks.iter().any(|b| b.content.contains("Maximum tool iterations") || b.content.contains("Paused after")),
        "no halt-message block should be written when the loop has no cap"
    );
    kernel.shutdown_runtime_worker().await.unwrap();
}

// Input submitted while a turn runs joins after a tool round or final inference.

async fn submit_text(kernel: &Arc<Kernel>, context: ContextId, principal: PrincipalId, text: &str) -> BlockId {
    crate::runtime::prompt::submit(kernel, context, principal, SessionId::new(),
        crate::runtime::prompt::PromptSource::Text { content: text.into() }).await.unwrap()
}

/// Bind `context` to `builtin.file` and the `shell` facade, with the
/// builtin servers registered as production does.
async fn bind_file_and_shell(kernel: &Arc<Kernel>, context: ContextId) {
    kernel.register_builtin_mcp_servers(kernel.blocks().clone(), kernel.file_cache().clone(), None, kernel.kernel_db().clone())
        .await.unwrap();
    let mut binding = crate::mcp::ContextToolBinding::new();
    binding.grant(crate::mcp::Capability::Instance(crate::mcp::InstanceId::new("builtin.file")));
    binding.grant(crate::mcp::Capability::Facade("shell".into()));
    kernel.broker().set_binding(context, binding).await.unwrap();
}

fn load(kernel: &Kernel, context: ContextId, instance: &str, tools: &[&str]) {
    let payload = crate::mcp::loaded::load_payload(
        &crate::mcp::InstanceId::new(instance), tools.iter().map(|t| t.to_string()).collect());
    kernel.blocks().insert_notification_block_as(context, None, &payload, "load", None).unwrap();
}

/// The request offers the bound tools the context loaded, and no others,
/// and the load itself is not a message.
#[tokio::test]
async fn a_request_carries_only_the_loaded_tools() {
    let (mock, tools) = MockClient::new("ack").recording_tools();
    let (mock, sent) = mock.recording_sent_messages();
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    bind_file_and_shell(&kernel, context).await;
    load(&kernel, context, "builtin.file", &["read"]);
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();

    assert_eq!(tools.lock().as_slice(), &[vec!["read".to_string()]]);
    let wire = serde_json::to_string(&sent.lock()[0]).unwrap();
    assert!(!wire.contains("tool_loaded"), "a load is not hydrated: {wire}");
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// A tool loaded via `kj tool load` during step 1 is offered on step 2 of the same turn.
#[tokio::test]
async fn a_tool_loaded_mid_turn_is_offered_on_the_next_step() {
    let script = vec![
        vec![
            StreamEvent::ToolUse {
                id: "load-read".into(),
                name: "shell".into(),
                input: serde_json::json!({"command": "kj tool load 'read'"}),
                signature: None,
            },
            done("tool_use"),
        ],
        text_reply("done"),
    ];
    let (mock, tools) = MockClient::new("").with_scripted_stream(script).recording_tools();
    let (kernel, context, requester, _actor, _dispatcher) = shell_turn_fixture(mock, false).await;
    answer_held_turn(&kernel, context, requester, true).await;

    let blocks = kernel.blocks().block_snapshots(context).unwrap();
    let loaded = crate::mcp::loaded::loaded_set(&blocks);
    assert!(
        loaded.iter().any(|(_, tool)| tool == "read"),
        "step 1 must have loaded `read`, loaded={loaded:?}, errors={:?}",
        blocks.iter().filter(|b| b.kind == BlockKind::Error || b.role == Role::Tool).map(|b| &b.content).collect::<Vec<_>>()
    );
    let calls = tools.lock().clone();
    assert_eq!(calls.len(), 2, "expected 2 requests, got {calls:?}");
    assert_eq!(calls[0], vec!["shell".to_string()]);
    assert!(
        calls[1].contains(&"read".to_string()) && calls[1].contains(&"shell".to_string()),
        "step 2 must offer newly loaded `read` alongside `shell`, got {:?}", calls[1]
    );
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// A context bound to tools with none loaded (one made before loading
/// existed) refuses its turn and says how to recover.
#[tokio::test]
async fn a_bound_context_with_nothing_loaded_refuses_its_turn() {
    let (mock, tools) = MockClient::new("ack").recording_tools();
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    bind_file_and_shell(&kernel, context).await;
    // A load of a tool the binding no longer grants counts for nothing.
    load(&kernel, context, "builtin.notes", &["notes"]);
    let mut failed = kernel.turn_flows().subscribe("turn.failed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();

    assert!(tools.lock().is_empty(), "no request was sent");
    let error = kernel.blocks().block_snapshots(context).unwrap().into_iter()
        .find(|b| b.kind == BlockKind::Error).expect("the refusal is recorded");
    let detail = error.error.as_ref().and_then(|e| e.detail.clone()).unwrap_or_default();
    assert!(detail.contains("bound to 10 tools and has none loaded"), "{detail}");
    assert!(detail.contains("kj context rotate") && detail.contains("kj tool load -c"), "{detail}");
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// A context whose loaded tools are all on an instance that is not
/// running refuses its turn and names the instance, rather than running
/// with no tools.
#[tokio::test]
async fn loaded_tools_on_an_absent_instance_refuse_the_turn() {
    let (mock, tools) = MockClient::new("ack").recording_tools();
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    let mut binding = crate::mcp::ContextToolBinding::new();
    binding.grant(crate::mcp::Capability::Tool { instance: crate::mcp::InstanceId::new("external.desk"), tool: "status".into() });
    kernel.broker().set_binding(context, binding).await.unwrap();
    load(&kernel, context, "external.desk", &["status"]);
    let mut failed = kernel.turn_flows().subscribe("turn.failed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();

    assert!(tools.lock().is_empty(), "no request was sent");
    let error = kernel.blocks().block_snapshots(context).unwrap().into_iter()
        .find(|b| b.kind == BlockKind::Error).expect("the refusal is recorded");
    let detail = error.error.as_ref().and_then(|e| e.detail.clone()).unwrap_or_default();
    assert!(detail.contains("external.desk") && detail.contains("not running"), "{detail}");
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// Pending watch changes land in one kernel notice just before the next prompt.
#[tokio::test]
async fn waiting_watch_changes_go_before_the_next_prompt_once() {
    let (mock, sent) = MockClient::new("ack").recording_sent_messages();
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    {
        let db = kernel.kernel_db().lock();
        db.add_path_watch(context, "/w/AGENTS.md", "/h/AGENTS.md", call.inv.principal_id).unwrap();
        db.record_path_event("/h/AGENTS.md", true, 1, true).unwrap();
        db.record_path_event("/h/AGENTS.md", true, 2, false).unwrap();
    }
    assert!(!kernel.turn_in_flight(context), "a waiting change starts no turn");
    let go = submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();

    let blocks = kernel.blocks().non_draft_snapshots(context).unwrap();
    let at = blocks.iter().position(|b| b.id == go).unwrap();
    let notice = &blocks[at - 1];
    assert!(crate::llm::hydrate::is_kernel_instruction(notice), "{notice:?}");
    assert_eq!(notice.content.lines().count(), 2, "a heading and one line per watch: {}", notice.content);
    assert!(notice.content.starts_with("Watched files changed since the last prompt:\n- /w/AGENTS.md: changed once, last "),
        "{}", notice.content);
    let wire = serde_json::to_string(&sent.lock()[0]).unwrap();
    assert!(wire.contains("/w/AGENTS.md: changed once"), "the model reads the notice: {wire}");
    assert!(kernel.kernel_db().lock().pending_watches(context).unwrap().is_empty(), "delivery resets the watch");

    submit_text(&kernel, context, call.inv.principal_id, "again").await;
    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    let notices = kernel.blocks().non_draft_snapshots(context).unwrap().iter()
        .filter(|b| b.content.starts_with("Watched files changed")).count();
    assert_eq!(notices, 1, "a prompt with nothing new carries no notice");
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// A submitted draft also lands after the notice.
#[tokio::test]
async fn a_submitted_draft_follows_the_watch_notice() {
    let (kernel, context, _after, call) = fixture(Some(MockClient::new("ack"))).await;
    let player = call.inv.principal_id;
    kernel.blocks().edit_draft(context, player, 0, "typed", 0).unwrap();
    {
        let db = kernel.kernel_db().lock();
        db.add_path_watch(context, "/w/a", "/h/a", player).unwrap();
        db.record_path_event("/h/a", false, 1, true).unwrap();
    }
    let block = crate::runtime::prompt::submit(&kernel, context, player, SessionId::new(),
        crate::runtime::prompt::PromptSource::Draft { edge: None }).await.unwrap();
    let blocks = kernel.blocks().non_draft_snapshots(context).unwrap();
    let at = blocks.iter().position(|b| b.id == block).unwrap();
    assert!(blocks[at - 1].content.ends_with("; it no longer exists"), "{:?}", blocks[at - 1]);
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// A refused edge leaves nothing behind: no watch notice, and the draft as typed.
#[tokio::test]
async fn a_draft_submitted_with_an_unstorable_edge_is_refused_before_any_watch_notice() {
    let (kernel, context, _after, call) = fixture(Some(MockClient::new("ack"))).await;
    let player = call.inv.principal_id;
    kernel.blocks().edit_draft(context, player, 0, "typed", 0).unwrap();
    {
        let db = kernel.kernel_db().lock();
        db.add_path_watch(context, "/w/a", "/h/a", player).unwrap();
        db.record_path_event("/h/a", false, 1, true).unwrap();
    }
    let landed = kernel.blocks().non_draft_snapshots(context).unwrap().len();
    let far = BlockId::new(context, player, i64::MAX as u64 + 1);
    let error = crate::runtime::prompt::submit(&kernel, context, player, SessionId::new(),
        crate::runtime::prompt::PromptSource::Draft { edge: Some(kaijutsu_types::InputEdge { block: far, shown: None }) })
        .await.unwrap_err().to_string();
    assert!(error.contains("edge"), "{error}");
    assert_eq!(kernel.blocks().non_draft_snapshots(context).unwrap().len(), landed, "no watch notice landed");
    assert_eq!(kernel.blocks().draft_block(context, player).unwrap().expect("the draft survives").content, "typed");
    kernel.shutdown_runtime_worker().await.unwrap();
}

fn done(stop: &str) -> StreamEvent {
    StreamEvent::Done { stop_reason: Some(stop.into()), input_tokens: Some(1), output_tokens: Some(1), extra: None }
}

fn text_reply(text: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::TextStart, StreamEvent::TextDelta(text.into()), StreamEvent::TextEnd, done("end_turn")]
}

fn wire(messages: &[LlmMessage]) -> serde_json::Value {
    serde_json::to_value(messages).unwrap()
}

/// Assert two wires match, naming the first message that differs.
fn assert_same_wire(replayed: &[LlmMessage], sent: &[LlmMessage]) {
    let (replayed, sent) = (wire(replayed), wire(sent));
    let (replayed, sent) = (replayed.as_array().unwrap(), sent.as_array().unwrap());
    if let Some(i) = (0..replayed.len().max(sent.len())).find(|&i| replayed.get(i) != sent.get(i)) {
        let brief = |messages: &[serde_json::Value]| messages.iter()
            .map(|m| m.to_string().chars().take(160).collect::<String>()).collect::<Vec<_>>().join("\n  ");
        panic!("message {i} differs\nreplayed:\n  {}\nsent:\n  {}", brief(replayed), brief(sent));
    }
}

/// What a fresh hydration of the whole log would send.
fn rehydrated(kernel: &Kernel, context: ContextId) -> Vec<LlmMessage> {
    let mut mailbox = crate::ConversationMailbox::new();
    mailbox.catch_up(&kernel.blocks().block_snapshots(context).unwrap());
    mailbox.snapshot()
}

fn user_text(message: &LlmMessage) -> Option<&str> {
    match (&message.role, &message.content) {
        (crate::llm::Role::User, crate::llm::MessageContent::Text(text)) => Some(text),
        _ => None,
    }
}

#[tokio::test]
async fn a_note_sent_during_a_tool_round_joins_the_next_request() {
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
        vec![StreamEvent::ToolUse { id: "call_1".into(), name: "nonexistent_tool".into(),
            input: serde_json::json!({}), signature: None }, done("tool_use")],
        text_reply("ack"),
    ]).recording_sent_messages();
    let (mock, hold) = mock.holding_call(0);
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
    submit_text(&kernel, context, call.inv.principal_id, "a note").await;
    hold.release.notify_one();

    let event = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    assert!(matches!(event.payload, TurnFlow::Completed { reason: TurnStopReason::EndTurn, .. }), "{event:?}");
    assert!(tokio::time::timeout(Duration::from_millis(300), completed.recv()).await.is_err(),
        "a note the live turn accepted must not queue a turn of its own");
    assert!(!kernel.turn_in_flight(context));

    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 2, "one tool round, then one inference that carries the note");
    let request = &sent[1];
    assert_eq!(user_text(request.last().unwrap()), Some("a note"), "{request:#?}");
    assert!(matches!(&request[request.len() - 2].content, crate::llm::MessageContent::Blocks(blocks)
        if matches!(blocks.first(), Some(crate::llm::ContentBlock::ToolResult { .. }))),
        "the note follows the tool round's results: {request:#?}");

    // The durable log hydrates to the same wire the turn sent.
    let mut expected = request.clone();
    expected.push(LlmMessage::assistant("ack"));
    assert_same_wire(&rehydrated(&kernel, context), &expected);
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn a_note_sent_during_the_final_inference_continues_the_turn() {
    let mut first = vec![StreamEvent::ThinkingStart, StreamEvent::ThinkingDelta("mulling".into()),
        StreamEvent::ThinkingEnd { signature: Some("sig".into()) }];
    first.extend(text_reply("working"));
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![first, text_reply("ack")])
        .recording_sent_messages();
    let (mock, hold) = mock.holding_call(0);
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
    submit_text(&kernel, context, call.inv.principal_id, "a note").await;
    hold.release.notify_one();

    let event = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    let TurnFlow::Completed { reason: TurnStopReason::EndTurn, output_block_id: Some(output), .. } = event.payload else {
        panic!("expected a completed turn with output, got {event:?}");
    };
    let output = kernel.blocks().get_block_snapshot(context, &output).unwrap().unwrap();
    assert_eq!(output.content, "ack", "the turn's output is its final say, after the note");
    assert!(tokio::time::timeout(Duration::from_millis(300), completed.recv()).await.is_err(),
        "a note the live turn accepted must not queue a turn of its own");

    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 2, "the note earns the turn one more inference");
    let request = &sent[1];
    assert_eq!(user_text(request.last().unwrap()), Some("a note"), "{request:#?}");
    let mut expected = request.clone();
    expected.push(LlmMessage::assistant("ack"));
    assert_same_wire(&rehydrated(&kernel, context), &expected);
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// A turn that is interrupted or fails leaves a system notice after its
/// partial reply, so the next turn does not read the old prompt as
/// unanswered and the reply as finished.
#[tokio::test]
async fn a_turn_that_ends_without_a_reply_leaves_a_notice() {
    for (ending, partial) in [("cancel", true), ("cancel", false), ("error", true), ("error", false)] {
        let mut events = Vec::new();
        if partial {
            events.extend([StreamEvent::TextStart, StreamEvent::TextDelta("half an answer".into())]);
        }
        if ending == "error" {
            events.push(StreamEvent::Error(crate::llm::StreamError::new(crate::llm::StreamErrorKind::Protocol, "provider fell over")));
        }
        let mock = MockClient::new("").with_scripted_stream(vec![events]);
        let mock = if ending == "cancel" { mock.hangs_when_exhausted() } else { mock };
        let (mock, sent) = mock.recording_sent_messages();
        let (kernel, context, _after, call) = fixture(Some(mock)).await;
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        let mut failed = kernel.turn_flows().subscribe("turn.failed");
        submit_text(&kernel, context, call.inv.principal_id, "go").await;
        if ending == "cancel" {
            tokio::time::timeout(Duration::from_secs(5), async {
                // The submit replies before startup, so the interrupt
                // waits for the model call the notice is about.
                while sent.lock().is_empty()
                    || (partial && !kernel.blocks().block_snapshots(context).unwrap().iter().any(|b| b.content == "half an answer"))
                {
                    tokio::task::yield_now().await;
                }
            }).await.unwrap();
            assert!(kernel.turns().interrupt(context, true));
            tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        } else {
            tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();
        }
        let history = rehydrated(&kernel, context);
        let notice = history.last().unwrap();
        assert_eq!(notice.role, crate::llm::Role::System, "{ending} partial={partial}: {history:#?}");
        let expected = if ending == "cancel" {
            "[The previous turn was interrupted before it finished. It gave no complete reply; do not resume it unless asked.]"
        } else {
            "[The previous turn failed before it finished: LLM stream error: protocol: provider fell over. It gave no complete reply; do not resume it unless asked.]"
        };
        assert_eq!(notice.as_text(), Some(expected));
        let mut before = &history[history.len() - 2];
        if ending == "error" {
            assert_eq!(before.role, crate::llm::Role::System, "the stream error is a kernel fact: {history:#?}");
            assert!(before.as_text().unwrap().contains("provider fell over"));
            before = &history[history.len() - 3];
        }
        if partial {
            assert_eq!(before.role, crate::llm::Role::Assistant, "{history:#?}");
            assert!(serde_json::to_string(before).unwrap().contains("half an answer"));
        } else {
            assert!(before.role != crate::llm::Role::Assistant, "{history:#?}");
        }
        kernel.shutdown_runtime_worker().await.unwrap();
    }
}

/// A provider's refusal reaches a person as a plain stream error in the
/// provider's own words, and reaches the model only as a neutral notice
/// that lets the next message carry on. The error block stays in the log
/// and out of the model's history.
#[tokio::test]
async fn a_refusal_shows_people_the_providers_words_and_tells_the_model_only_to_carry_on() {
    let refusal = StreamEvent::Error(crate::llm::StreamError::new(
        crate::llm::StreamErrorKind::Unknown("cyber_policy".into()), "This content was flagged for possible risk."));
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![vec![refusal], text_reply("carrying on")])
        .recording_sent_messages();
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    let mut failed = kernel.turn_flows().subscribe("turn.failed");
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();

    let blocks = kernel.blocks().block_snapshots(context).unwrap();
    let error = blocks.iter().find(|b| b.kind == BlockKind::Error).expect("the refusal leaves an error block");
    assert!(error.content.starts_with("stream error: ") && error.content.contains("flagged for possible risk"), "{}", error.content);
    assert!(!error.content.contains("cyber_policy"), "the code stays out of what a model could read: {}", error.content);
    assert!(error.ephemeral, "the error stays visible to people and out of the model's history");

    let history = rehydrated(&kernel, context);
    let model_sees = serde_json::to_string(&history).unwrap();
    assert!(!model_sees.contains("cyber_policy") && !model_sees.contains("flagged"), "{model_sees}");
    assert_eq!(history.last().unwrap().as_text(),
        Some("[The previous request got no reply because the provider declined it. Continue from the last result.]"));

    // The next message continues without ceremony.
    submit_text(&kernel, context, call.inv.principal_id, "next").await;
    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    let sent = sent.lock().clone();
    assert_eq!(user_text(sent[1].last().unwrap()), Some("next"), "{:#?}", sent[1]);
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// While a context's latest turn was refused, a drive or wake is not
/// admitted: repeating the request would be declined again. A person's
/// prompt starts a newer turn and lifts the hold.
#[tokio::test]
async fn a_refused_context_is_held_against_drives_until_a_person_prompts() {
    let refusal = StreamEvent::Error(crate::llm::StreamError::new(
        crate::llm::StreamErrorKind::Unknown("cyber_policy".into()), "declined"));
    let (mock, _sent) = MockClient::new("").with_scripted_stream(vec![vec![refusal], text_reply("carrying on")])
        .recording_sent_messages();
    let (kernel, context, after, call) = fixture(Some(mock)).await;
    let mut failed = kernel.turn_flows().subscribe("turn.failed");
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();
    assert!(kernel.kernel_db().lock().last_turn_was_refused(context).unwrap(), "the refused turn is on record");

    let drive = || crate::runtime::turn_request::TurnRequest {
        context_id: context, after_block_id: after, content: String::new(),
        principal_id: call.inv.principal_id, continuation_epoch: None, score: None,
    };
    let error = kernel.request_turn(drive()).expect_err("a refused context is not driven");
    assert!(error.contains("declined") && error.contains("prompt"), "{error}");

    submit_text(&kernel, context, call.inv.principal_id, "next").await;
    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    assert!(!kernel.kernel_db().lock().last_turn_was_refused(context).unwrap(), "a person's prompt lifts the hold");
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// A refused turn leaves one ask for the context's reviewer, with none of
/// the provider's words in it; a person's prompt, which lifts the hold on
/// its own, withdraws the ask.
#[tokio::test]
async fn a_refused_turn_asks_its_reviewer_and_a_prompt_withdraws_the_ask() {
    let refusal = StreamEvent::Error(crate::llm::StreamError::new(
        crate::llm::StreamErrorKind::Unknown("cyber_policy".into()), "flagged for possible risk"));
    let (mock, _sent) = MockClient::new("").with_scripted_stream(vec![vec![refusal], text_reply("carrying on")])
        .recording_sent_messages();
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    let mut failed = kernel.turn_flows().subscribe("turn.failed");
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();

    let pending = || {
        let db = kernel.kernel_db().lock();
        let mut rows = approval_ledger::ask::list_pending(db.conn_for_ledger()).unwrap();
        rows.retain(|row| row.origin == approval_ledger::types::Origin::Refusal);
        rows
    };
    let asks = pending();
    let [ask] = &asks[..] else { panic!("one refusal ask: {asks:?}") };
    assert_eq!(ask.context_id, context.as_bytes().to_vec());
    assert_eq!(ask.reviewer_id.as_deref(), Some(call.inv.principal_id.as_bytes().as_slice()), "the senpai's performer reviews it");
    assert!(ask.description.contains("declined"), "{}", ask.description);
    assert!(!ask.description.contains("cyber_policy") && !ask.description.contains("flagged"), "{}", ask.description);

    submit_text(&kernel, context, call.inv.principal_id, "next").await;
    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    assert!(pending().is_empty(), "a person's prompt withdraws the ask");
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// The ask opens only after the turn's record says `refused`: an answer
/// lifts the hold on that record, so one that landed first would lift
/// nothing and leave the context held with its answer spent.
#[tokio::test]
async fn the_refusal_ask_opens_after_the_turn_is_recorded_refused() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let refusal = StreamEvent::Error(crate::llm::StreamError::new(
        crate::llm::StreamErrorKind::Unknown("cyber_policy".into()), "declined"));
    let (mock, _sent) = MockClient::new("").with_scripted_stream(vec![vec![refusal]]).recording_sent_messages();
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    let order = Arc::new(parking_lot::Mutex::new(Vec::<&'static str>::new()));
    let seen = order.clone();
    kernel.kernel_db().lock().conn_for_test_mut().authorizer(Some(move |ctx: AuthContext<'_>| {
        match ctx.action {
            AuthAction::Update { table_name: "turns", column_name: "stop_reason" } => seen.lock().push("turn_closed"),
            AuthAction::Insert { table_name: "approvals" } => seen.lock().push("ask_opened"),
            _ => {}
        }
        Authorization::Allow
    })).unwrap();
    let mut failed = kernel.turn_flows().subscribe("turn.failed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();
    kernel.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();
    assert_eq!(*order.lock(), ["turn_closed", "ask_opened"]);
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// A refusal repeats for the same request, so the turn that met one stops:
/// no completion or drift resumes the context on its own until a new
/// explicit drive or prompt opens a new epoch.
#[tokio::test]
async fn a_refusal_closes_the_continuation_to_automatic_resume() {
    let (kernel, context, after, _call) = fixture(None).await;
    let now = kaijutsu_types::now_millis() as i64;
    let epoch = {
        let db = kernel.kernel_db().lock();
        let origin = db.begin_continuation(context, now).unwrap();
        let epoch = db.continuation_epoch(context).unwrap().expect("an open epoch");
        let _ = origin;
        db.record_continuation_request(context, epoch, now).unwrap();
        db.record_continuation_yield(context, epoch, now).unwrap();
        assert!(db.automatic_resume_allowed(context, epoch, now, 30 * 60 * 1000).unwrap(), "a yielded epoch resumes on its own");
        epoch
    };
    let error = kernel.blocks().insert_error_block_as(context, &after,
        &kaijutsu_types::ErrorPayload { category: kaijutsu_types::ErrorCategory::Stream, severity: kaijutsu_types::ErrorSeverity::Error,
            code: None, detail: Some("declined".into()), span: None, source_kind: None }, "stream error: declined", Some(PrincipalId::system())).unwrap();

    settle_refusal(&kernel.blocks().clone(), kernel.kernel_db(), context, &error);

    assert!(!kernel.kernel_db().lock().automatic_resume_allowed(context, epoch, now, 30 * 60 * 1000).unwrap(),
        "a refused context is not resumed on its own");
    let block = kernel.blocks().block_snapshots(context).unwrap().into_iter().find(|b| b.id == error).unwrap();
    assert!(block.ephemeral && !crate::llm::hydrate::is_history_eligible(&block), "the error is out of the model's history");
}

#[tokio::test]
async fn a_note_accepted_by_a_failing_turn_gets_a_turn_of_its_own() {
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
        vec![StreamEvent::Error(crate::llm::StreamError::new(crate::llm::StreamErrorKind::Protocol, "provider fell over"))],
        text_reply("ack"),
    ]).recording_sent_messages();
    let (mock, hold) = mock.holding_call(0);
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let mut failed = kernel.turn_flows().subscribe("turn.failed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
    submit_text(&kernel, context, call.inv.principal_id, "a note").await;
    hold.release.notify_one();

    tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await
        .expect("the undelivered note must start the next turn").unwrap();
    assert!(matches!(event.payload, TurnFlow::Completed { reason: TurnStopReason::EndTurn, .. }), "{event:?}");
    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 2);
    assert_eq!(user_text(sent[1].last().unwrap()), Some("a note"), "{:#?}", sent[1]);
    let notice = &sent[1][sent[1].len() - 2];
    assert_eq!(notice.role, crate::llm::Role::System, "the failure notice precedes the note: {:#?}", sent[1]);
    assert!(notice.as_text().unwrap().starts_with("[The previous turn failed before it finished: "), "{notice:?}");
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn a_note_sent_after_a_soft_interrupt_gets_a_turn_of_its_own() {
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
        vec![StreamEvent::ToolUse { id: "call_1".into(), name: "nonexistent_tool".into(),
            input: serde_json::json!({}), signature: None }, done("tool_use")],
        text_reply("ack"),
    ]).recording_sent_messages();
    let (mock, hold) = mock.holding_call(0);
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
    assert!(kernel.turns().interrupt(context, false));
    submit_text(&kernel, context, call.inv.principal_id, "a note").await;
    hold.release.notify_one();

    let first = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    assert!(matches!(first.payload, TurnFlow::Completed { reason: TurnStopReason::Cancelled { immediate: false }, .. }),
        "{first:?}");
    let second = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await
        .expect("a stopping turn refuses the note, which starts its own turn").unwrap();
    assert!(matches!(second.payload, TurnFlow::Completed { reason: TurnStopReason::EndTurn, .. }), "{second:?}");
    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 2);
    assert_eq!(user_text(sent[1].last().unwrap()), Some("a note"), "{:#?}", sent[1]);
    let notice = &sent[1][sent[1].len() - 2];
    assert_eq!(notice.role, crate::llm::Role::System, "the interrupt notice precedes the note: {:#?}", sent[1]);
    assert!(notice.as_text().unwrap().starts_with("[The previous turn was interrupted"), "{notice:?}");
    kernel.shutdown_runtime_worker().await.unwrap();
}


#[tokio::test]
async fn a_note_whose_inference_fails_gets_a_turn_of_its_own() {
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
        vec![StreamEvent::ToolUse { id: "call_1".into(), name: "nonexistent_tool".into(),
            input: serde_json::json!({}), signature: None }, done("tool_use")],
        vec![StreamEvent::Error(crate::llm::StreamError::new(crate::llm::StreamErrorKind::Protocol, "provider fell over"))],
        text_reply("ack"),
    ]).recording_sent_messages();
    let (mock, hold) = mock.holding_call(0);
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let mut failed = kernel.turn_flows().subscribe("turn.failed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
    submit_text(&kernel, context, call.inv.principal_id, "a note").await;
    hold.release.notify_one();

    tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await
        .expect("the request that carried the note failed, so the note starts the next turn").unwrap();
    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 3);
    assert_eq!(user_text(sent[1].last().unwrap()), Some("a note"), "{:#?}", sent[1]);
    assert!(sent[2].iter().any(|m| user_text(m) == Some("a note")), "{:#?}", sent[2]);
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn a_timed_turn_leaves_a_note_for_the_next_turn() {
    use super::super::turn_request::{TurnAdmission, TurnRequest};
    use kaijutsu_hyoushigi::{Fallback, TickClock};
    use kaijutsu_types::{Tick, TrackId};
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
        vec![StreamEvent::ToolUse { id: "call_1".into(), name: "nonexistent_tool".into(),
            input: serde_json::json!({}), signature: None }, done("tool_use")],
        text_reply("X:1\nK:C\nCDEF|\n"),
        text_reply("ack"),
    ]).recording_sent_messages();
    let (mock, hold) = mock.holding_call(0);
    let (kernel, context, after, call) = fixture(Some(mock)).await;
    let track = TrackId::new("timed-note").unwrap();
    let _timeline = kernel.arm_track_timeline(track.clone(), TickClock::default(), Tick::ZERO);
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    let TurnAdmission::Accepted { .. } = kernel.request_turn(TurnRequest {
        context_id: context, after_block_id: after, content: String::new(),
        principal_id: call.inv.principal_id, continuation_epoch: None,
        score: Some(crate::hyoushigi::model::ScoreIntent { track, start: Tick::new(10), fallback: Fallback::Skip }),
    }).unwrap() else { panic!("score admission must be accepted") };
    tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
    submit_text(&kernel, context, call.inv.principal_id, "a note").await;
    hold.release.notify_one();

    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await
            .expect("the timed turn and then the note's turn").unwrap();
    }
    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 3);
    assert!(!sent[1].iter().any(|m| user_text(m) == Some("a note")),
        "a turn a beat waits on takes no input: {:#?}", sent[1]);
    assert_eq!(user_text(sent[2].last().unwrap()), Some("a note"), "{:#?}", sent[2]);
    kernel.shutdown_runtime_worker().await.unwrap();
}


/// Land a drift block at the log tail and offer it to the running turn,
/// as `kj drift push` does after its rc lifecycle.
fn drift_in(kernel: &Kernel, context: ContextId, text: &str) -> BlockId {
    let tail = kernel.blocks().last_block_id(context);
    let block = kernel.blocks().insert_drift_block_as(context, None, tail.as_ref(), text, ContextId::new(),
        None, kaijutsu_types::DriftKind::Push, Some(PrincipalId::new())).unwrap();
    assert!(kernel.turns().offer_input(context, crate::runtime::turn_state::LiveInput {
        block, wake: crate::runtime::turn_state::Wake::Drift }));
    block
}

fn mentions(request: &[LlmMessage], text: &str) -> bool {
    request.iter().any(|m| serde_json::to_string(m).unwrap().contains(text))
}

#[tokio::test]
async fn a_drift_during_a_tool_round_joins_the_next_request() {
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
        vec![StreamEvent::ToolUse { id: "call_1".into(), name: "nonexistent_tool".into(),
            input: serde_json::json!({}), signature: None }, done("tool_use")],
        text_reply("ack"),
    ]).recording_sent_messages();
    let (mock, hold) = mock.holding_call(0);
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
    drift_in(&kernel, context, "a sibling's finding");
    hold.release.notify_one();

    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(300), completed.recv()).await.is_err());
    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 2);
    assert!(mentions(&sent[1], "a sibling's finding"), "{:#?}", sent[1]);
    assert_eq!(sent[1].last().unwrap().role, crate::llm::Role::User, "without the tool, a drift is a wrapped user message");
    let mut expected = sent[1].clone();
    expected.push(LlmMessage::assistant("ack"));
    assert_same_wire(&rehydrated(&kernel, context), &expected);
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// A tool that attaches an image (`view_image`, an MCP screenshot) puts it
/// in the request that follows its round, behind the round's result, and
/// the log keeps that order for the next hydration.
#[tokio::test]
async fn an_image_a_tool_attaches_joins_the_next_request() {
    use crate::mcp::{CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
        KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification};
    const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0x0D, b'I', b'H', b'D', b'R'];
    use crate::mcp::servers::ImageStore;
    struct Snap { id: InstanceId, images: ImageStore }
    #[async_trait::async_trait]
    impl McpServerLike for Snap {
        fn instance_id(&self) -> &InstanceId { &self.id }
        async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
            Ok(vec![KernelTool { instance: self.id.clone(), name: "snap".into(), description: None,
                input_schema: serde_json::json!({"type": "object"}) }])
        }
        async fn call_tool(&self, _: KernelCallParams, ctx: &CallContext, _: tokio_util::sync::CancellationToken) -> McpResult<KernelToolResult> {
            let hash = self.images.attach(ctx.inv.context_id.unwrap(), ctx.inv.actor_id, "image/png", PNG).expect("attach");
            Ok(KernelToolResult::text(format!("attached {hash}")))
        }
        fn notifications(&self) -> tokio::sync::broadcast::Receiver<ServerNotification> {
            tokio::sync::broadcast::channel(1).1
        }
    }
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
        vec![StreamEvent::ToolUse { id: "call_1".into(), name: "snap".into(), input: serde_json::json!({}), signature: None },
            done("tool_use")],
        text_reply("I see a pixel"),
    ]).recording_sent_messages();
    let (kernel, context, _after, call) = fixture_with_slots(
        Some(mock),
        &[("model", "mock", "mock-model"), ("image", "mock", "mock-model")],
    )
    .await;
    let _dispatcher = wire_allow_uncovered_dispatcher(&kernel).await;
    let instance = InstanceId::new("snap-test");
    kernel.broker().register(Arc::new(Snap { id: instance.clone(), images: kernel.image_store() }),
        InstancePolicy::default()).await.unwrap();
    kernel.broker().set_binding(context, ContextToolBinding::with_instances(vec![instance])).await.unwrap();
    crate::mcp::loaded::load_every_bound_tool(&kernel, context).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "look").await;

    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    let hash = kaijutsu_cas::ContentHash::from_data(PNG).to_string();
    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 2);
    let image_at = sent[1].iter().position(|m| serde_json::to_string(m).unwrap().contains("\"Media\""));
    let result_at = sent[1].iter().position(|m| mentions(std::slice::from_ref(m), &format!("attached {hash}")));
    assert!(image_at.is_some() && result_at < image_at,
        "the image follows the round's result in the next request: {:#?}", sent[1]);
    // A request carries the image's bytes; a replay of the log carries
    // its hash until the request resolves it.
    let mut expected = sent[1].clone();
    for message in &mut expected {
        if let crate::llm::MessageContent::Blocks(blocks) = &mut message.content {
            for block in blocks {
                if let crate::llm::ContentBlock::Media { media_type, data_base64, .. } = block {
                    assert!(data_base64.take().is_some(), "the request carried the bytes");
                    assert_eq!(media_type, "image/png", "the request carried the CAS-recorded type");
                    *media_type = kaijutsu_types::ContentType::Media.as_mime().to_string();
                }
            }
        }
    }
    expected.push(LlmMessage::assistant("I see a pixel"));
    assert_same_wire(&rehydrated(&kernel, context), &expected);
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// Without an explicit `image` slot, a turn sends a text marker instead of
/// resolving or sending raw image bytes — even when the provider supports images.
#[tokio::test]
async fn media_without_slot_sends_marker_instead_of_bytes() {
    const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0x0D, b'I', b'H', b'D', b'R'];
    let (mock, sent) = MockClient::new("")
        .with_scripted_stream(vec![text_reply("no image slot")])
        .recording_sent_messages();
    let (kernel, context, after, call) = fixture(Some(mock)).await;
    let hash = kernel.image_store().attach(context, call.inv.principal_id, "image/png", PNG).unwrap();
    let _ = after;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "describe").await;
    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();

    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 1);
    let wire = serde_json::to_string(&sent[0]).unwrap();
    assert!(!wire.contains("\"Media\""), "bytes/Media block must not be sent without image slot: {wire}");
    assert!(wire.contains("no `image` slot"), "marker must name missing slot: {wire}");
    assert!(wire.contains(&hash.to_string()));
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// With no `audio` slot, the turn's own model gets the clip: the slot is
/// only for sending clips to another model.
///
/// Falsified by asking for a slot before a clip is sent.
#[tokio::test]
async fn a_clip_goes_to_the_turns_model_without_an_audio_slot() {
    let (mock, sent) = MockClient::new("")
        .with_scripted_stream(vec![text_reply("a tone")])
        .recording_sent_messages();
    let (kernel, context, after, call) = fixture(Some(mock)).await;
    use kaijutsu_cas::ContentStore;
    let hash = kernel.cas().store(b"RIFFfakewav", "audio/wav").unwrap();
    kernel.blocks().insert_block_as(context, None, Some(&after), Role::Asset, BlockKind::Text, hash.to_string(),
        Status::Done, ContentType::Media, Some(call.inv.principal_id)).unwrap();
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "listen").await;
    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();

    let sent = sent.lock().clone();
    let wire = serde_json::to_string(&sent[0]).unwrap();
    assert!(wire.contains("\"Media\"") && wire.contains("audio/wav") && wire.contains(&hash.to_string()), "{wire}");
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// When a context's `image` slot names a different model than its `model` slot
/// and `rendition_index` holds a cached description by that maker, the turn
/// substitutes the description text in place of raw media bytes.
#[tokio::test]
async fn media_with_different_slot_substitutes_cached_rendition_description() {
    const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0x0D, b'I', b'H', b'D', b'R'];
    let (mock, sent) = MockClient::new("")
        .with_scripted_stream(vec![text_reply("got description")])
        .recording_sent_messages();
    let (kernel, context, _after, call) = fixture_with_slots(
        Some(mock),
        &[("model", "mock", "mock-model"), ("image", "vision", "vision-pro")],
    )
    .await;
    let hash = kernel.image_store().attach(context, call.inv.principal_id, "image/png", PNG).unwrap();
    {
        let db = kernel.kernel_db().lock();
        let actor = db.context_character(context).unwrap().unwrap().principal_id;

        let shadow = ContextId::new();
        let ws = db.get_or_create_default_workspace(actor).unwrap();
        db.insert_context_with_document(&crate::ContextRow {
            context_id: shadow, label: Some("desc-shadow".into()), system_prompt: None,
            context_state: ContextState::Live, created_at: 0, created_by: actor,
            forked_from: Some(context), fork_kind: None, archived_at: None, workspace_id: None,
            preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None, pinned_slot: None,
            demoted_at: None, paused_at: None, origin_host: None,
            performer: Some(actor), supervisor_ctx: Some(context), persona: None, board_id: None,
        }, ws).unwrap();
        db.mark_shadow(shadow, crate::kernel_db::DESCRIBE_SHADOW).unwrap();
        drop(db);
        kernel.blocks().create_document(shadow, DocKind::Conversation, None).unwrap();
        let source_block = kernel.blocks().non_draft_snapshots(context).unwrap()
            .into_iter().find(|b| b.content_type == ContentType::Media).unwrap().id;
        let key = crate::kernel_db::IndexKey::new(
            &hash.to_string(),
            crate::kernel_db::DESCRIBE_SHADOW,
            "vision/vision-pro",
        );
        kernel.blocks().append_block_recorded(
            shadow,
            crate::block_store::RecordedBlockInsert {
                role: Role::Model,
                kind: BlockKind::Text,
                content: "a neon synthwave sun over a grid".into(),
                status: Status::Done,
                content_type: ContentType::Plain,
                author: actor,
                ansi: None,
                shell: None,
            },
            |db, rendition_id| {
                db.record_rendition(
                    &crate::kernel_db::Rendition { block: *rendition_id, source: source_block, span: None },
                    Some(&key),
                )
            },
        ).unwrap();
    }
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "look").await;
    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();

    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 1);
    let wire = serde_json::to_string(&sent[0]).unwrap();
    assert!(!wire.contains("\"Media\""), "raw bytes must not be sent when routed to another slot: {wire}");
    assert!(wire.contains("a neon synthwave sun over a grid"), "description missing: {wire}");
    assert!(wire.contains("vision/vision-pro"), "maker missing: {wire}");
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// A drift into an idle context starts no turn, so one that lands during
/// the final inference does not extend the turn either; the next turn
/// reads it.
#[tokio::test]
async fn a_drift_during_the_final_inference_does_not_extend_the_turn() {
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![text_reply("done")])
        .recording_sent_messages();
    let (mock, hold) = mock.holding_call(0);
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
    drift_in(&kernel, context, "a sibling's finding");
    hold.release.notify_one();

    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(300), completed.recv()).await.is_err(),
        "an undelivered drift starts no turn");
    assert_eq!(sent.lock().len(), 1);
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn old_turn_issuing_after_a_new_drive_cannot_wake_the_new_epoch() {
    use crate::runtime::{completion_notice, tool_command};
    let (mock, sent) = MockClient::new("finished").recording_sent_messages();
    let (mock, hold) = mock.holding_call(0);
    let (kernel, context, _, call) = fixture(Some(mock)).await;
    let actor = kernel.kernel_db().lock().get_context(context).unwrap().unwrap().performer.unwrap();
    let now = kaijutsu_types::now_millis() as i64;
    let old = kernel.kernel_db().lock().begin_continuation(context, now).unwrap().epoch;
    let mut issuer = call.clone().with_actor(actor, None);
    issuer.inv.bind_turn(kaijutsu_types::TurnId::new(), Some(old));
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
    let current = kernel.kernel_db().lock().continuation_epoch(context).unwrap().unwrap();
    assert_ne!(old, current);
    let mut requested = kernel.turn_flows().subscribe("turn.requested");
    let issue = || {
        let receipt = tool_command::create_background_operation(&kernel, &issuer, "kj wait --timer 60", true).unwrap();
        let source = completion_notice::Source::Shell(receipt.operation_id);
        let operation = kernel.shell_operations().get(source.id(), context).unwrap().unwrap();
        assert_eq!(operation.continuation_epoch, Some(old));
        source
    };
    let busy = issue();
    let idle = issue();
    let unpinned = call.clone().with_actor(actor, None);
    let receipt = tool_command::create_background_operation(&kernel, &unpinned, "never run", true).unwrap();
    let unknown = completion_notice::Source::Shell(receipt.operation_id);
    let stop = tokio_util::sync::CancellationToken::new();
    for source in [&busy, &idle, &unknown] {
        let mut envelope = ShellEnvelope::new(kaijutsu_types::shell_envelope::ShellStatus::Done);
        envelope.exit_code = Some(0);
        assert!(kernel.shell_operations().complete(source.id(), envelope).unwrap());
        completion_notice::deliver(&kernel, source, &stop).await.unwrap();
        let notice = completion_notice::read(&kernel.kernel_db().lock(), source).unwrap().unwrap();
        assert!(notice.block.is_some());
        assert_eq!(notice.epoch, (source != &unknown).then_some(old));
        if source == &busy {
            hold.release.notify_one();
            tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
            assert!(kernel.kernel_db().lock().automatic_resume_allowed(context, current,
                kaijutsu_types::now_millis() as i64, 1_800_000).unwrap());
        }
    }
    assert!(requested.try_recv().is_none());
    assert_eq!(sent.lock().len(), 1);
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn stale_or_expired_completion_is_evidence_not_an_extra_final_inference() {
    use crate::runtime::{completion_notice, tool_command};
    for stale in [true, false] {
        let (mock, sent) = MockClient::new("finished").recording_sent_messages();
        let (mock, hold) = mock.holding_call(0);
        let (kernel, context, _, call) = fixture(Some(mock)).await;
        let actor = kernel.kernel_db().lock().get_context(context).unwrap().unwrap().performer.unwrap();
        let mut owner = call.clone().with_actor(actor, None);
        let now = kaijutsu_types::now_millis() as i64;
        let earlier = kernel.kernel_db().lock().begin_continuation(context, now).unwrap().epoch;
        owner.inv.bind_turn(kaijutsu_types::TurnId::new(), Some(earlier));
        let prior = stale.then(|| tool_command::create_background_operation(&kernel, &owner, "never run", true).unwrap());
        let mut completed = kernel.turn_flows().subscribe("turn.completed");
        submit_text(&kernel, context, call.inv.principal_id, "go").await;
        tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
        let current = kernel.kernel_db().lock().continuation_epoch(context).unwrap().unwrap();
        assert_ne!(current, earlier);
        owner.inv.bind_turn(kaijutsu_types::TurnId::new(), Some(current));
        let receipt = prior.unwrap_or_else(|| tool_command::create_background_operation(&kernel, &owner, "never run", true).unwrap());
        if !stale {
            assert!(kernel.kernel_db().lock().record_continuation_request(context, current, now - 3_600_000).unwrap());
        }
        let source = completion_notice::Source::Shell(receipt.operation_id);
        completion_notice::prepare(&kernel.kernel_db().lock(), &source, "completed while busy").unwrap();
        completion_notice::deliver(&kernel, &source, &tokio_util::sync::CancellationToken::new()).await.unwrap();
        hold.release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        assert_eq!(sent.lock().len(), 1, "stale={stale}");
        let notice = completion_notice::read(&kernel.kernel_db().lock(), &source).unwrap().unwrap();
        assert!(notice.block.is_some());
        assert_eq!(notice.epoch, Some(if stale { earlier } else { current }));
        kernel.shutdown_runtime_worker().await.unwrap();
    }
}

// The delivery event runs synchronously after media resolution, before the
// next request is stamped. Scope the listener to this turn, not the worker.
async fn close_window_at_live_delivery(change: &'static str) {
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

    struct AtDelivery {
        db: Arc<parking_lot::Mutex<KernelDb>>,
        context: ContextId,
        epoch: i64,
        change: &'static str,
        observed: Arc<parking_lot::Mutex<Option<Option<i64>>>>,
    }

    fn stamp(db: &KernelDb, context: ContextId) -> Option<i64> {
        db.conn_for_ledger().query_row(
            "SELECT last_request_at FROM context_continuations WHERE context_id=?1",
            [context.as_bytes().as_slice()], |row| row.get(0),
        ).unwrap()
    }

    impl<S: tracing::Subscriber> Layer<S> for AtDelivery {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            let metadata = event.metadata();
            let (first, second) = if self.change == "retry" { ("step", "kind") } else { ("blocks", "messages") };
            if !metadata.target().ends_with("::runtime::llm_stream") || metadata.fields().field(first).is_none()
                || metadata.fields().field(second).is_none() { return; }
            let mut observed = self.observed.lock();
            assert!(observed.is_none(), "only one live delivery was expected");
            let db = self.db.lock();
            let now = kaijutsu_types::now_millis() as i64;
            assert!(db.live_completion_allowed(self.context, self.epoch, now, 1_800_000).unwrap());
            match self.change {
                "expire" => assert!(db.record_continuation_request(self.context, self.epoch, now - 3_600_000).unwrap()),
                "signoff" | "retry" => assert!(db.sign_off_continuation(self.context, now).unwrap()),
                "supersede" => assert_ne!(db.begin_continuation(self.context, now).unwrap().epoch, self.epoch),
                "revoke" => assert_eq!(db.conn_for_ledger().execute(
                    "UPDATE execution_notifications SET resume_allowed=0 WHERE kind='shell' AND block_id IS NOT NULL", [],
                ).unwrap(), 1),
                _ => unreachable!(),
            }
            *observed = Some(stamp(&db, self.context));
        }
    }

    let mut script = vec![text_reply("waiting")];
    if change == "retry" {
        script.push(vec![StreamEvent::Error(crate::llm::StreamError::new(crate::llm::StreamErrorKind::Overloaded, "busy"))]);
    }
    script.push(text_reply("unexpected"));
    let (mock, sent) = MockClient::new("").with_scripted_stream(script).recording_sent_messages();
    let (mock, hold) = mock.holding_call(0);
    let (kernel, context, after, call) = fixture(Some(mock.clone())).await;
    let actor = kernel.kernel_db().lock().get_context(context).unwrap().unwrap().performer.unwrap();
    let epoch = kernel.kernel_db().lock().begin_continuation(context, kaijutsu_types::now_millis() as i64).unwrap().epoch;
    let interrupt = ContextInterruptState::new();
    let lease = kernel.turns().begin_with_interrupt(context, interrupt.clone());
    let observed = Arc::new(parking_lot::Mutex::new(None));
    let subscriber = tracing_subscriber::registry().with(AtDelivery {
        db: kernel.kernel_db().clone(), context, epoch, change, observed: observed.clone(),
    });
    let mut params = TurnParams::for_test(&kernel, Provider::Mock(mock), context, after, call.inv.principal_id);
    params.tool_ctx = call.with_actor(actor, None);
    params.interrupt = interrupt;
    params.origin = TurnOrigin::Interactive;
    params.continuation_epoch = Some(epoch);
    let turn = process_llm_stream(params, lease).with_subscriber(subscriber);
    let offer = async {
        hold.entered.notified().await;
        let block = complete_in(&kernel, context, "completed while busy", true);
        hold.release.notify_one();
        block
    };
    let ((), block) = tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(turn, offer) })
        .await.expect("live completion stalled");
    let before = observed.lock().expect("the completion passed the live delivery check");
    assert!(kernel.blocks().get_block_snapshot(context, &block).unwrap().is_some());
    let after = stamp(&kernel.kernel_db().lock(), context);
    kernel.shutdown_runtime_worker().await.unwrap();
    let calls = if change == "retry" { 2 } else { 1 };
    assert_eq!((sent.lock().len(), after), (calls, before), "{change} before dispatch must prevent both call and stamp");
}

#[tokio::test(start_paused = true)]
async fn live_completion_signed_off_during_backoff_cannot_retry() {
    close_window_at_live_delivery("retry").await;
}

#[tokio::test]
async fn live_completion_expiring_after_delivery_cannot_refresh_its_window() {
    close_window_at_live_delivery("expire").await;
}

#[tokio::test]
async fn live_completion_signed_off_after_delivery_cannot_buy_inference() {
    close_window_at_live_delivery("signoff").await;
}

#[tokio::test]
async fn live_completion_superseded_after_delivery_cannot_buy_inference() {
    close_window_at_live_delivery("supersede").await;
}

#[tokio::test]
async fn live_completion_revoked_after_delivery_cannot_buy_inference() {
    close_window_at_live_delivery("revoke").await;
}

#[tokio::test]
async fn a_submit_can_carry_a_completion_after_signoff() {
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![text_reply("waiting"), text_reply("ack")])
        .recording_sent_messages();
    let (mock, hold) = mock.holding_call(0);
    let (kernel, context, _, call) = fixture(Some(mock)).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
    complete_in(&kernel, context, "finished while busy", true);
    submit_text(&kernel, context, call.inv.principal_id, "independent note").await;
    assert!(kernel.kernel_db().lock().sign_off_continuation(context, kaijutsu_types::now_millis() as i64).unwrap());
    hold.release.notify_one();
    let event = tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    let TurnFlow::Completed { output_block_id: Some(output), .. } = event.payload else { panic!("missing final output") };
    assert_eq!(kernel.blocks().get_block_snapshot(context, &output).unwrap().unwrap().content, "ack");
    assert_eq!(sent.lock().len(), 2);
    assert_eq!(user_text(sent.lock()[1].last().unwrap()), Some("independent note"));
    assert!(kernel.kernel_db().lock().continuation_epoch(context).unwrap().is_none());
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// A completion notice whose notice allows an automatic resume earns the
/// turn another inference, as it would have woken an idle context.
#[tokio::test]
async fn a_resumable_completion_during_the_final_inference_continues_the_turn() {
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![text_reply("waiting on it"), text_reply("ack")])
        .recording_sent_messages();
    let (mock, hold) = mock.holding_call(0);
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
    complete_in(&kernel, context, "Shell operation op-1 completed", true);
    hold.release.notify_one();

    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(300), completed.recv()).await.is_err(),
        "a completion the turn delivered owes no continuation of its own");
    assert!(!kernel.blocks().block_snapshots(context).unwrap().iter().any(|b| b.kind == BlockKind::Error),
        "the delivered notice never reaches its post-turn wake");
    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 2);
    // A context without `get_system_messages` reads it as system text.
    let last = sent[1].last().unwrap();
    assert_eq!((last.role, last.as_text()), (crate::llm::Role::System, Some("Shell operation op-1 completed")));
    let mut expected = sent[1].clone();
    expected.push(LlmMessage::assistant("ack"));
    assert_same_wire(&rehydrated(&kernel, context), &expected);
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// Land a completion notice at the log tail, as `insert_completion_notice`
/// writes it, and offer it to the running turn.
fn complete_in(kernel: &Kernel, context: ContextId, text: &str, resume_allowed: bool) -> BlockId {
    use crate::runtime::{completion_notice, tool_command};
    let actor = kernel.kernel_db().lock().get_context(context).unwrap().unwrap().performer.unwrap();
    let mut call = crate::mcp::CallContext::new(actor, context, SessionId::new(), kernel.id());
    call.inv.bind_turn(kaijutsu_types::TurnId::new(), kernel.kernel_db().lock().continuation_epoch(context).unwrap());
    let receipt = tool_command::create_background_operation(kernel, &call, "never run", true).unwrap();
    let source = completion_notice::Source::Shell(receipt.operation_id);
    completion_notice::prepare(&kernel.kernel_db().lock(), &source, text).unwrap();
    let (notice, _, _) = kernel.blocks().insert_completion_notice(context, &source).unwrap().unwrap();
    assert!(kernel.turns().offer_input(context, crate::runtime::turn_state::LiveInput { block: notice,
        wake: crate::runtime::turn_state::Wake::Completion { source, resume_allowed } }));
    notice
}

/// Offer the context `builtin.turn`, so its turns declare `done` and
/// `get_system_messages`.
async fn offer_system_messages(kernel: &Arc<Kernel>, context: ContextId) {
    kernel.broker().register(Arc::new(crate::mcp::servers::BuiltinTurnServer::new()),
        crate::mcp::InstancePolicy::for_kernel(kernel)).await.unwrap();
    kernel.broker().set_binding(context, crate::mcp::ContextToolBinding::with_instances(vec![
        crate::mcp::InstanceId::new(crate::mcp::servers::BuiltinTurnServer::INSTANCE)])).await.unwrap();
    crate::mcp::loaded::load_every_bound_tool(kernel, context).await;
}

/// What a fresh hydration of the whole log sends to a context offered
/// `get_system_messages`.
fn rehydrated_with_system_messages(kernel: &Kernel, context: ContextId) -> Vec<LlmMessage> {
    let mut mailbox = crate::ConversationMailbox::new();
    mailbox.set_instruction_form(InstructionForm::SystemMessagesTool);
    mailbox.catch_up(&kernel.blocks().block_snapshots(context).unwrap());
    mailbox.snapshot()
}

/// The call id and entries of an emulated `get_system_messages` call
/// and its result: `call` must end with the call, `result` answer it.
fn system_messages(call: &LlmMessage, result: &LlmMessage) -> (String, Vec<serde_json::Value>) {
    let crate::llm::MessageContent::Blocks(calls) = &call.content else { panic!("no call: {call:?}") };
    let Some(ContentBlock::ToolUse { id, name, input, .. }) = calls.last() else { panic!("no call: {call:?}") };
    assert_eq!((call.role, name.as_str(), input), (crate::llm::Role::Assistant, SYSTEM_MESSAGES_TOOL, &serde_json::json!({})));
    let crate::llm::MessageContent::Blocks(results) = &result.content else { panic!("no result: {result:?}") };
    let [ContentBlock::ToolResult { tool_use_id, content, is_error: false }] = &results[..] else { panic!("{result:?}") };
    assert_eq!(tool_use_id, id);
    assert!(!content.contains(": "), "compact JSON: {content}");
    let body: serde_json::Value = serde_json::from_str(content).unwrap();
    (id.clone(), body["messages"].as_array().unwrap().clone())
}

/// In a context offered `get_system_messages`, a completion and a drift
/// that arrive during a tool round are one call after its results, with
/// one entry each in log order, and a later hydration sends the same.
#[tokio::test]
async fn a_completion_and_a_drift_during_a_tool_round_are_one_get_system_messages_call() {
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
        vec![StreamEvent::ToolUse { id: "call_1".into(), name: "nonexistent_tool".into(),
            input: serde_json::json!({}), signature: None }, done("tool_use")],
        text_reply("ack"),
    ]).recording_sent_messages();
    let (mock, hold) = mock.holding_call(0);
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    offer_system_messages(&kernel, context).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
    let notice = complete_in(&kernel, context, "Shell operation op-1 completed", false);
    drift_in(&kernel, context, "a sibling's finding");
    hold.release.notify_one();

    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 2);
    let n = sent[1].len();
    assert!(matches!(&sent[1][n - 3].content, crate::llm::MessageContent::Blocks(b)
        if matches!(&b[..], [ContentBlock::ToolResult { tool_use_id, .. }] if tool_use_id == "call_1")), "{:#?}", sent[1]);
    let (id, entries) = system_messages(&sent[1][n - 2], &sent[1][n - 1]);
    assert_eq!(id, format!("kj_system_{}_{}", notice.principal_id.short(), notice.seq), "named for its first block");
    assert_eq!(entries[0], serde_json::json!({"from": "kaijutsu", "text": "Shell operation op-1 completed"}));
    assert_eq!(entries[1]["kind"], "push");
    assert_eq!(entries[1]["text"], "a sibling's finding");
    assert!(entries[1]["from"].as_str().unwrap().starts_with("context "), "{entries:?}");
    assert_eq!(entries.len(), 2);
    let mut expected = sent[1].clone();
    expected.push(LlmMessage::assistant("ack"));
    assert_same_wire(&rehydrated_with_system_messages(&kernel, context), &expected);
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// A completion that arrives during the final inference is a call joined
/// to the replayed reply, as hydration joins it.
#[tokio::test]
async fn a_completion_during_the_final_inference_joins_the_reply_as_a_get_system_messages_call() {
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![text_reply("waiting on it"), text_reply("ack")])
        .recording_sent_messages();
    let (mock, hold) = mock.holding_call(0);
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    offer_system_messages(&kernel, context).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    submit_text(&kernel, context, call.inv.principal_id, "go").await;
    tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
    complete_in(&kernel, context, "Shell operation op-1 completed", true);
    hold.release.notify_one();

    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 2);
    let n = sent[1].len();
    let (_, entries) = system_messages(&sent[1][n - 2], &sent[1][n - 1]);
    assert_eq!(entries, [serde_json::json!({"from": "kaijutsu", "text": "Shell operation op-1 completed"})]);
    assert!(matches!(&sent[1][n - 2].content, crate::llm::MessageContent::Blocks(b)
        if matches!(&b[0], ContentBlock::Text { text } if text == "waiting on it")), "{:#?}", sent[1]);
    let mut expected = sent[1].clone();
    expected.push(LlmMessage::assistant("ack"));
    assert_same_wire(&rehydrated_with_system_messages(&kernel, context), &expected);
    kernel.shutdown_runtime_worker().await.unwrap();
}

/// The nudge after a text-only reply and a completion pending at that
/// point are one call, in log order. A person's note that arrived after
/// the completion stays after the call.
#[tokio::test]
async fn a_nudge_and_a_completion_at_the_same_point_are_one_get_system_messages_call() {
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
        text_reply("Next I'll run the tests."),
        vec![StreamEvent::ToolUse { id: "call_done".into(), name: "done".into(),
            input: serde_json::json!({"status": "done", "feedback": "ran them"}), signature: None }, done("tool_use")],
    ]).recording_sent_messages();
    let (mock, hold) = mock.holding_call(0);
    let (kernel, context, after, call) = fixture(Some(mock)).await;
    offer_system_messages(&kernel, context).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");
    start_fixture_turn(&kernel, kernel.admit_context(context).unwrap(), &after, call.clone(),
        call.inv.principal_id, TurnOrigin::Autonomous, None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await.unwrap();
    complete_in(&kernel, context, "Shell operation op-1 completed", false);
    submit_text(&kernel, context, call.inv.principal_id, "a note").await;
    hold.release.notify_one();

    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 2, "one more inference: {sent:#?}");
    let n = sent[1].len();
    assert_eq!(user_text(&sent[1][n - 1]), Some("a note"), "{:#?}", sent[1]);
    let (_, entries) = system_messages(&sent[1][n - 3], &sent[1][n - 2]);
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert_eq!(entries[0]["text"], "Shell operation op-1 completed");
    assert!(entries[1]["text"].as_str().unwrap().starts_with("You replied without a tool call"), "{entries:?}");
    assert_eq!(sent[1].iter().filter(|m| serde_json::to_string(m).unwrap().contains(SYSTEM_MESSAGES_TOOL)).count(), 1,
        "one call: {:#?}", sent[1]);
    assert_same_wire(&rehydrated_with_system_messages(&kernel, context)[..n], &sent[1]);
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn a_draft_started_before_a_turn_runs_submits_at_the_tail_and_hydrates_in_order() {
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
        text_reply("first reply"),
        text_reply("second reply"),
    ]).recording_sent_messages();
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    let dispatcher = Arc::new(crate::KjDispatcher::new(
        kernel.drift().clone(),
        kernel.blocks().clone(),
        kernel.kernel_db().clone(),
        kernel.clone(),
    ));
    dispatcher.set_self_arc();
    kernel.broker().set_kj_dispatcher(&dispatcher).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");

    // Player starts composing a draft before the first turn's blocks land.
    kernel.blocks().edit_draft(context, call.inv.principal_id, 0, "follow-up from draft", 0).unwrap();

    // First turn runs and writes its user + assistant blocks while the draft is still unsent.
    submit_text(&kernel, context, call.inv.principal_id, "first prompt").await;
    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();

    // Player presses Enter to submit the draft.
    crate::runtime::prompt::submit(
        &kernel,
        context,
        call.inv.principal_id,
        SessionId::new(),
        crate::runtime::prompt::PromptSource::Draft { edge: None },
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();

    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 2);
    assert_eq!(
        user_text(sent[1].last().unwrap()),
        Some("follow-up from draft"),
        "the promoted draft must be the final user message on the second turn, not buried before the first turn's reply: {:#?}",
        sent[1]
    );
    let mut expected = sent[1].clone();
    expected.push(LlmMessage::assistant("second reply"));
    assert_same_wire(&rehydrated(&kernel, context), &expected);
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn a_turn_anchored_before_a_later_hydrated_block_places_its_reply_after_that_block() {
    let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
        text_reply("answered both"),
    ]).recording_sent_messages();
    let (kernel, context, after, call) = fixture(Some(mock)).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");

    // A second user block lands after `after` before the turn hydrates `context`.
    let later_user = kernel.blocks().insert_block_as(
        context,
        None,
        Some(&after),
        Role::User,
        BlockKind::Text,
        "second user prompt",
        Status::Done,
        ContentType::Plain,
        Some(call.inv.principal_id),
    ).unwrap();

    // Start the turn anchored at `after` (preceding `later_user`).
    start_fixture_turn(
        &kernel,
        kernel.admit_context(context).unwrap(),
        &after,
        call.clone(),
        call.inv.principal_id,
        TurnOrigin::Interactive,
        None,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();

    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 1);
    assert!(
        mentions(&sent[0], "second user prompt"),
        "hydration folded the later user block into the turn's request"
    );

    let blocks = kernel.blocks().non_draft_snapshots(context).unwrap();
    assert_eq!(
        blocks.last().map(|b| (b.role, b.content.as_str())),
        Some((Role::Model, "answered both")),
        "the model reply must land after every block the turn hydrated, never leaving the hydrated user block at the tail: {blocks:#?}"
    );
    let pos = |id: &BlockId| blocks.iter().position(|b| &b.id == id).unwrap();
    let reply_id = blocks.iter().find(|b| b.role == Role::Model).unwrap().id;
    assert!(pos(&after) < pos(&later_user) && pos(&later_user) < pos(&reply_id));

    let mut expected = sent[0].clone();
    expected.push(LlmMessage::assistant("answered both"));
    assert_same_wire(&rehydrated(&kernel, context), &expected);
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn tool_use_signature_persists_and_rehydrates() {
    let done = |reason: &str| StreamEvent::Done {
        stop_reason: Some(reason.into()),
        input_tokens: Some(1),
        output_tokens: Some(1),
        extra: None,
    };
    let (mock, sent) = MockClient::new("")
        .with_scripted_stream(vec![
            vec![
                StreamEvent::ToolUse {
                    id: "call_sig".into(),
                    name: "nonexistent_tool".into(),
                    input: serde_json::json!({"x": 1}),
                    signature: Some("gemini:sig-1".into()),
                },
                done("tool_use"),
            ],
            vec![
                StreamEvent::TextStart,
                StreamEvent::TextDelta("after tool".into()),
                StreamEvent::TextEnd,
                done("end_turn"),
            ],
        ])
        .recording_sent_messages();
    let (kernel, context, after, call) = fixture(Some(mock)).await;
    let mut completed = kernel.turn_flows().subscribe("turn.completed");

    start_fixture_turn(
        &kernel,
        kernel.admit_context(context).unwrap(),
        &after,
        call.clone(),
        call.inv.principal_id,
        TurnOrigin::Interactive,
        None,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), completed.recv())
        .await
        .unwrap()
        .unwrap();

    let blocks = kernel.blocks().non_draft_snapshots(context).unwrap();
    let tool_block = blocks
        .iter()
        .find(|b| b.kind == BlockKind::ToolCall && b.tool_use_id.as_deref() == Some("call_sig"))
        .expect("tool call block persisted");
    assert_eq!(tool_block.signature.as_deref(), Some("gemini:sig-1"));

    let sent = sent.lock().clone();
    assert_eq!(sent.len(), 2);
    let round2_sig = sent[1]
        .iter()
        .flat_map(|m| match &m.content {
            crate::llm::MessageContent::Blocks(blocks) => blocks.as_slice(),
            crate::llm::MessageContent::Text(_) => &[],
        })
        .find_map(|b| match b {
            ContentBlock::ToolUse { id, signature, .. } if id == "call_sig" => {
                Some(signature.clone())
            }
            _ => None,
        });
    assert_eq!(round2_sig, Some(Some("gemini:sig-1".to_string())));

    let rehydrated_msgs = rehydrated(&kernel, context);
    let rehydrated_sig = rehydrated_msgs
        .iter()
        .flat_map(|m| match &m.content {
            crate::llm::MessageContent::Blocks(blocks) => blocks.as_slice(),
            crate::llm::MessageContent::Text(_) => &[],
        })
        .find_map(|b| match b {
            ContentBlock::ToolUse { id, signature, .. } if id == "call_sig" => {
                Some(signature.clone())
            }
            _ => None,
        });
    assert_eq!(rehydrated_sig, Some(Some("gemini:sig-1".to_string())));

    kernel.shutdown_runtime_worker().await.unwrap();
}


/// Run one turn against a real provider client whose server answers with
/// `bodies` in order. Returns how many requests arrived, the outcome, and the
/// blocks.
async fn turn_against_server(
    provider: &str,
    bodies: Vec<String>,
) -> (usize, TurnFlow, Vec<kaijutsu_types::BlockSnapshot>) {
    use kaijutsu_council::test_server::{serve, sse};
    let (base, seen) = serve(bodies.into_iter().map(sse).collect()).await;
    let (kernel, context, after, call) = fixture(Some(MockClient::new("unused"))).await;
    let provider = match provider {
        "claude" => Provider::Claude(crate::llm::claude::Client::new("k").unwrap().with_base_url(&base)),
        "chat-completions" => Provider::OpenAi(crate::llm::openai::Client::new("local").with_base_url(&base)),
        "gemini" => Provider::Gemini(crate::llm::gemini::Client::new("gemini", "k").unwrap().with_base_url(&base)),
        other => panic!("no provider {other}"),
    };
    kernel.llm().write().await.register("mock", Arc::new(provider));
    let mut terminal = kernel.turn_flows().subscribe("turn.*");
    kernel.request_turn(crate::runtime::turn_request::TurnRequest {
        context_id: context, after_block_id: after, content: String::new(),
        principal_id: call.inv.principal_id, continuation_epoch: None, score: None,
    }).unwrap();
    let event = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let event = terminal.recv().await.unwrap().payload;
            if matches!(event, TurnFlow::Completed { .. } | TurnFlow::Failed { .. }) {
                return event;
            }
        }
    }).await.expect("the turn ends");
    let blocks = kernel.blocks().block_snapshots(context).unwrap();
    let requests = seen.lock().unwrap().len();
    kernel.shutdown_runtime_worker().await.unwrap();
    (requests, event, blocks)
}

/// For each provider: a reply cut before any content, one cut after some
/// text, and a whole one.
fn early_close_bodies() -> [(&'static str, String, String, String); 3] {
    let claude_start = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"m\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":12,\"output_tokens\":1}}}\n\n";
    let claude_text = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"words\"}}\n\n";
    let claude_end = "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":2}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let chat_start = "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n";
    let chat_text = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"words\"}}]}\n\n";
    let chat_end = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let gemini_start = "data: {\"usageMetadata\":{\"promptTokenCount\":12}}\n\n";
    let gemini_text = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"words\"}]}}]}\n\n";
    let gemini_end = "data: {\"candidates\":[{\"finishReason\":\"STOP\"}]}\n\n";
    [("claude", claude_start, claude_text, claude_end), ("chat-completions", chat_start, chat_text, chat_end), ("gemini", gemini_start, gemini_text, gemini_end)]
        .map(|(name, start, text, end)| (name, start.to_string(), format!("{start}{text}"), format!("{start}{text}{end}")))
}

/// A connection that closes before any content was written is sent again,
/// whichever provider it is.
///
/// Falsified by a turn that fails on the early close.
#[tokio::test]
async fn an_early_close_before_any_content_is_resent_for_each_provider() {
    for (provider, empty, _, whole) in early_close_bodies() {
        let (requests, event, blocks) = turn_against_server(provider, vec![empty, whole]).await;
        assert!(matches!(event, TurnFlow::Completed { .. }), "{provider}: {event:?}");
        assert_eq!(requests, 2, "{provider}");
        assert_eq!(blocks.iter().filter(|b| b.content == "words").count(), 1, "{provider}");
        assert!(!blocks.iter().any(|b| b.kind == BlockKind::Error), "{provider}: {blocks:?}");
    }
}

/// A close after text was written is not sent again: the turn fails once and
/// keeps the partial reply.
///
/// Falsified by a second request, or an error that does not name the cut.
#[tokio::test]
async fn an_early_close_after_text_fails_the_turn_for_each_provider() {
    for (provider, _, cut, whole) in early_close_bodies() {
        let (requests, event, blocks) = turn_against_server(provider, vec![cut, whole]).await;
        let TurnFlow::Failed { error, .. } = event else { panic!("{provider}: {event:?}") };
        assert!(error.contains("LLM stream error"), "{provider}: {error}");
        assert_eq!(requests, 1, "{provider}");
        assert_eq!(blocks.iter().filter(|b| b.content == "words").count(), 1, "{provider}");
        assert_eq!(blocks.iter().filter(|b| b.kind == BlockKind::Error).count(), 1, "{provider}");
    }
}

/// A turn the user cancels is not sent again, even when its stream was cut in
/// a way that would otherwise be resent.
///
/// Falsified by a second request.
#[tokio::test]
async fn a_cancelled_turn_is_not_resent_after_an_early_close() {
    let (mock, sent) = MockClient::new("")
        .with_scripted_stream(vec![vec![no_response_completed()], vec![]])
        .recording_sent_messages();
    let (kernel, context, after, call) = fixture(Some(mock)).await;
    let mut terminal = kernel.turn_flows().subscribe("turn.*");
    kernel.request_turn(crate::runtime::turn_request::TurnRequest {
        context_id: context, after_block_id: after, content: String::new(),
        principal_id: call.inv.principal_id, continuation_epoch: None, score: None,
    }).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while sent.lock().is_empty() {
            tokio::task::yield_now().await;
        }
    }).await.expect("the request is sent");
    assert!(kernel.turns().interrupt(context, true));
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let event = terminal.recv().await.unwrap().payload;
            if matches!(event, TurnFlow::Completed { .. } | TurnFlow::Failed { .. }) {
                return;
            }
        }
    }).await.expect("the turn ends");
    kernel.shutdown_runtime_worker().await.unwrap();
    assert_eq!(sent.lock().len(), 1, "the cancelled turn sent one request");
}

/// A cut inside a hosted call that has not been delivered fails the turn: the
/// provider may have run the search, and sending the step again would run it
/// twice.
///
/// Falsified by a second request.
#[tokio::test]
async fn an_early_close_inside_a_hosted_call_is_not_resent() {
    let [(provider, start, _, whole), ..] = early_close_bodies();
    let open = format!("{start}event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"server_tool_use\",\"id\":\"srvtoolu_1\",\"name\":\"web_search\",\"input\":{{}}}}}}\n\n");
    let (requests, event, _) = turn_against_server(provider, vec![open, whole]).await;
    assert!(matches!(event, TurnFlow::Failed { .. }), "{event:?}");
    assert_eq!(requests, 1);
}

/// The `<loadable-tools>` element of the system prompt.
mod loadable_tools;
