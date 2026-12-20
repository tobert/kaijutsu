//! Regression coverage for a reviewer wake whose admitted turn fails before
//! startup: the same pending ask must wake again without a second notice.

use std::sync::Arc;
use std::time::{Duration, Instant};

use approval_ledger::types::{NewAsk, Origin};
use kaijutsu_types::{BlockKind, BlockSnapshot, ContentType, ContextId, PrincipalId, Role, Status};

use super::reviewer_wake::{scan, Tracker};
use crate::flows::TurnFlow;
use crate::kernel_db::CharacterRow;
use crate::kj::KjDispatcher;
use crate::kj::test_helpers::{
    park_runtime_pool, register_context, register_root_context, test_dispatcher_persistent,
    test_reviewer_principal,
};
use crate::llm::{MockClient, Provider};

struct Rig {
    d: Arc<KjDispatcher>,
    reviewer: PrincipalId,
    reviewer_ctx: ContextId,
    lane: ContextId,
    actor: PrincipalId,
}

fn seed_conversation(d: &KjDispatcher, context: ContextId, principal: PrincipalId, text: &str) {
    d.block_store()
        .create_document(context, crate::DocumentKind::Conversation, None)
        .unwrap();
    d.block_store()
        .insert_block_as(
            context, None, None, Role::User, BlockKind::Text, text.to_string(),
            Status::Done, ContentType::Plain, Some(principal),
        )
        .unwrap();
}

async fn rig() -> Rig {
    rig_with_backend("mock").await
}

async fn rig_with_backend(backend: &str) -> Rig {
    let d = Arc::new(test_dispatcher_persistent().await);
    d.set_self_arc();
    d.kernel().broker().set_kj_dispatcher(&d).await;
    d.kernel().broker().set_db(d.kernel_db().clone()).await;
    d.kernel().llm().write().await.register("mock", Arc::new(Provider::Mock(MockClient::new("ok"))));

    let root = register_root_context(&d);
    let reviewer = PrincipalId::new();
    let actor = PrincipalId::new();
    {
        let db = d.kernel_db().lock();
        for (principal_id, name, rc_dir) in [(reviewer, "reviewer", "senpai"), (actor, "worker", "kohai")] {
            db.insert_character(&CharacterRow {
                rc_dir: Some(rc_dir.into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id, name: name.into(), created_at: 0, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        db.seed_test_slot_entries(reviewer, &[("model", backend, "mock-model")]).unwrap();
    }
    let reviewer_ctx = register_context(&d, Some("reviewer"), Some(root), reviewer);
    d.kernel_db().lock().assign_stand_in_character(reviewer_ctx, reviewer).unwrap();
    seed_conversation(&d, reviewer_ctx, reviewer, "reviewer ready");
    let lane = register_context(&d, Some("lane"), Some(reviewer_ctx), actor);
    d.kernel_db().lock().assign_stand_in_character(lane, actor).unwrap();
    Rig { d, reviewer, reviewer_ctx, lane, actor }
}

fn add_ask(rig: &Rig, origin: Origin, description: &str) -> String {
    let db = rig.d.kernel_db().lock();
    db.create_approval_ask(&NewAsk {
        context_id: rig.lane.as_bytes().to_vec(),
        actor_id: rig.actor.as_bytes().to_vec(),
        reviewer_id: rig.reviewer.as_bytes().to_vec(),
        principal_id: rig.actor.as_bytes().to_vec(),
        origin, instance: Some("builtin.kj".into()), tool: Some("shell_write".into()), hook_id: None,
        description: description.into(), statements: vec![], authorized_label: None, rc_run_id: None,
        expires_at: None, options: vec![], signals: vec![], cwd: None, exec_source: None, exec_stdin: None,
        continuation_epoch: None, env: vec![],
    }, false).unwrap()
}

fn wake_notices(d: &KjDispatcher, context: ContextId) -> Vec<BlockSnapshot> {
    d.block_store().block_snapshots(context).unwrap_or_default().into_iter()
        .filter(|b| b.role == Role::System && b.kind == BlockKind::Notification
            && b.id.principal_id == PrincipalId::system()
            && b.content.contains("Pending approval asks"))
        .collect()
}

fn requested_for(events: &mut crate::flows::Subscription<TurnFlow>, context: ContextId) -> bool {
    let mut found = false;
    while let Some(event) = events.try_recv() {
        if matches!(event.payload, TurnFlow::Requested { context_id, .. } if context_id == context) {
            found = true;
        }
    }
    found
}

#[tokio::test]
async fn permanent_startup_failure_bounds_error_blocks_per_ask() {
    let h = rig_with_backend("unregistered").await;
    let kernel = h.d.kernel();
    let mut tracker = Tracker::default();
    let mut events = kernel.turn_flows().subscribe("turn.requested");
    add_ask(&h, Origin::ShellGate, "first");
    let mut failed = kernel.turn_flows().subscribe("turn.failed");
    let mut attempts = 0;
    for _ in 0..10 {
        scan(kernel, &mut tracker);
        if !requested_for(&mut events, h.reviewer_ctx) { continue; }
        attempts += 1;
        tokio::time::timeout(Duration::from_secs(5), async {
            while failed.try_recv().is_none() { tokio::task::yield_now().await; }
            while kernel.turn_in_flight(h.reviewer_ctx) { tokio::task::yield_now().await; }
        }).await.expect("failed startup records the error and releases its lease");
    }
    let errors = h.d.block_store().block_snapshots(h.reviewer_ctx).unwrap().into_iter()
        .filter(|b| b.status == Status::Error).count();
    assert_eq!(errors, 3, "persistent failure must stop after three errors");
    assert_eq!(attempts, 3);
    assert_eq!(wake_notices(&h.d, h.reviewer_ctx).len(), 1);
    add_ask(&h, Origin::ShellGate, "second");
    scan(kernel, &mut tracker);
    assert!(requested_for(&mut events, h.reviewer_ctx), "a new ask has its own budget");
    kernel.shutdown_runtime_worker().await.unwrap();
}

#[tokio::test]
async fn quiesce_startup_failure_retries_the_same_wake_and_notice() {
    let h = rig().await;
    let kernel = h.d.kernel();
    let mut events = kernel.turn_flows().subscribe("turn.requested");
    let mut failed = kernel.turn_flows().subscribe("turn.failed");
    let request_id = add_ask(&h, Origin::ShellGate, "SECRET-STARTUP-FAILURE-BODY");
    let mut tracker = Tracker::default();

    let releases = park_runtime_pool(kernel).await;
    scan(kernel, &mut tracker);
    assert!(requested_for(&mut events, h.reviewer_ctx), "admission queues the wake");
    assert_eq!(wake_notices(&h.d, h.reviewer_ctx).len(), 1, "one notice precedes startup");

    h.d.kernel_db().lock().set_quiesced(test_reviewer_principal(), Some("startup hold")).unwrap();
    drop(releases);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if failed.try_recv().is_some_and(|event| matches!(
            event.payload, TurnFlow::Failed { context_id, .. } if context_id == h.reviewer_ctx
        )) {
            break;
        }
        assert!(Instant::now() < deadline, "quiesced startup must publish TurnFlow::Failed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while kernel.turn_in_flight(h.reviewer_ctx) { tokio::task::yield_now().await; }
    }).await.expect("failed startup releases its turn lease");

    h.d.kernel_db().lock().clear_quiesced().unwrap();
    scan(kernel, &mut tracker);
    assert!(requested_for(&mut events, h.reviewer_ctx), "the failed ask must wake again");
    let notices = wake_notices(&h.d, h.reviewer_ctx);
    assert_eq!(notices.len(), 1, "retry reuses the existing notice: {notices:?}");
    assert!(notices[0].content.contains(&request_id));
    assert!(!notices[0].content.contains("SECRET-STARTUP-FAILURE-BODY"), "IDs only: {}", notices[0].content);

    scan(kernel, &mut tracker);
    assert!(!requested_for(&mut events, h.reviewer_ctx), "a queued retry is not requested twice");
    assert_eq!(wake_notices(&h.d, h.reviewer_ctx).len(), 1, "no duplicate notice on rescan");
    kernel.shutdown_runtime_worker().await.unwrap();
}
