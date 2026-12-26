use std::time::Duration;

use kaijutsu_types::{BlockKind, ContentType, ContextId, PrincipalId, Role, SessionId, Status};

use super::super::test_helpers::{caller_with_context, register_context, test_dispatcher};
use crate::flows::TurnFlow;
use crate::kernel_db::CharacterRow;
use crate::kj::KjCaller;

fn s(x: &str) -> String {
    x.to_string()
}

fn seed_with_block(d: &crate::kj::KjDispatcher, ctx: ContextId, author: PrincipalId) {
    if !d.block_store().contains(ctx) {
        d.block_store()
            .create_document(ctx, kaijutsu_types::DocKind::Conversation, None)
            .unwrap();
    }
    d.block_store()
        .insert_block_as(
            ctx,
            None,
            None,
            Role::User,
            BlockKind::Text,
            "seed".to_string(),
            Status::Done,
            ContentType::Plain,
            Some(author),
        )
        .unwrap();
}

fn caller_as(principal_id: PrincipalId, context_id: Option<ContextId>) -> KjCaller {
    KjCaller::new(crate::invocation::Invocation::new(principal_id, context_id, SessionId::new()))
}

fn insert_char(
    d: &crate::kj::KjDispatcher,
    principal_id: PrincipalId,
    name: &str,
    root: bool,
) {
    d.kernel_db()
        .lock()
        .insert_character(&CharacterRow {
            principal_id,
            name: name.into(),
            created_at: 1,
            retired_at: None,
            handoff_ctx: None,
            root_ctx: None,
            root,
            rc_dir: Some(if root { "person" } else { "coder" }.into()),
            console_ctx: None,
            mcp_hub_ctx: None,
        })
        .unwrap();
}

fn register_live_context(
    d: &crate::kj::KjDispatcher,
    label: &str,
    supervisor: Option<ContextId>,
    performer: PrincipalId,
) -> ContextId {
    let ctx = register_context(d, Some(label), supervisor, performer);
    d.kernel_db()
        .lock()
        .update_performer(ctx, Some(performer))
        .unwrap();
    seed_with_block(d, ctx, performer);
    ctx
}

#[tokio::test]
async fn worker_without_drive_can_ping_sibling_and_writes_trusted_notice() {
    let d = test_dispatcher().await;
    let banto_id = PrincipalId::new();
    let alice_id = PrincipalId::new();
    let bob_id = PrincipalId::new();
    insert_char(&d, banto_id, "ping-banto", false);
    insert_char(&d, alice_id, "ping-alice", false);
    insert_char(&d, bob_id, "ping-bob", false);

    let supervisor = register_live_context(&d, "banto-room", None, banto_id);
    let alice = register_live_context(&d, "alice-lane", Some(supervisor), alice_id);
    let bob = register_live_context(&d, "bob-lane", Some(supervisor), bob_id);

    // Narrow alice's loadout to worker-only (no drive, supervisor, operator, house).
    d.kernel_db()
        .lock()
        .upsert_context_binding(alice, &crate::mcp::ContextToolBinding::new())
        .unwrap();

    let mut sub = d.kernel().turn_flows().subscribe("turn.requested");
    let caller = caller_with_context(alice).with_actor(alice_id, Some(banto_id));

    let res = d.dispatch(&[s("ping"), s("bob-lane")], &caller).await;
    assert!(res.is_ok(), "ping failed: {}", res.message());
    assert_eq!(res.message(), "pinged 'bob-lane'");

    // Return data is opaque: carries only context_id, no busy/turn_id/accepted state.
    if let crate::kj::KjResult::Ok { data: Some(val), .. } = &res {
        assert_eq!(val["context_id"], bob.to_hex());
        assert!(val.get("busy").is_none());
        assert!(val.get("turn_id").is_none());
        assert!(val.get("accepted").is_none());
    } else {
        panic!("expected Ok with data");
    }

    // Target received a kernel-authored System/Notification block.
    let blocks = d.block_store().block_snapshots(bob).unwrap();
    let last = blocks.last().unwrap();
    assert_eq!(last.role, Role::System);
    assert_eq!(last.kind, BlockKind::Notification);
    assert_eq!(last.id.principal_id, PrincipalId::system());
    assert_eq!(last.content, "Ping from alice-lane (ping-alice, sibling).");

    // Target turn was requested.
    let ev = tokio::time::timeout(Duration::from_secs(2), sub.recv())
        .await
        .expect("timed out waiting for TurnFlow::Requested")
        .expect("turn flow channel closed");
    assert!(matches!(ev.payload, TurnFlow::Requested { context_id, .. } if context_id == bob));
}

#[tokio::test]
async fn ping_attaches_recent_shared_board_pointers_without_post_body() {
    let d = test_dispatcher().await;
    let banto_id = PrincipalId::new();
    let alice_id = PrincipalId::new();
    let bob_id = PrincipalId::new();
    insert_char(&d, banto_id, "hint-banto", false);
    insert_char(&d, alice_id, "hint-alice", false);
    insert_char(&d, bob_id, "hint-bob", false);

    let supervisor = register_live_context(&d, "hint-banto-ctx", None, banto_id);
    let alice = register_live_context(&d, "hint-alice-ctx", Some(supervisor), alice_id);
    let bob = register_live_context(&d, "hint-bob-ctx", Some(supervisor), bob_id);

    // Alice posts a topic to `.supervisor` (the shared coordination board).
    let alice_caller = caller_with_context(alice).with_actor(alice_id, Some(banto_id));
    let post = d
        .dispatch(
            &[
                s("board"),
                s("post"),
                s(".supervisor"),
                s("--title"),
                s("CI Failures"),
                s("secret-body-text-must-not-appear-in-ping"),
            ],
            &alice_caller,
        )
        .await;
    assert!(post.is_ok(), "board post failed: {}", post.message());

    // Alice pings bob (sibling) and supervisor.
    let res_bob = d.dispatch(&[s("ping"), s("hint-bob-ctx")], &alice_caller).await;
    assert!(res_bob.is_ok(), "ping bob failed: {}", res_bob.message());
    let bob_notice = d.block_store().block_snapshots(bob).unwrap().pop().unwrap();
    assert!(
        bob_notice.content.contains("Recent board posts by hint-alice:\n- \"CI Failures\" #1 — `kj board read '"),
        "unexpected bob notice: {}",
        bob_notice.content
    );
    assert!(
        !bob_notice.content.contains(".supervisor") && !bob_notice.content.contains("./"),
        "ping notice must not use relative board paths: {}",
        bob_notice.content
    );
    assert!(
        !bob_notice.content.contains("secret-body-text"),
        "ping notice must never leak post bodies"
    );

    let res_supervisor = d.dispatch(&[s("ping"), s(".supervisor")], &alice_caller).await;
    assert!(res_supervisor.is_ok(), "ping senpai failed: {}", res_supervisor.message());
    let supervisor_notice = d.block_store().block_snapshots(supervisor).unwrap().pop().unwrap();
    assert!(
        supervisor_notice.content.contains("your actor"),
        "expected actor relation: {}",
        supervisor_notice.content
    );
    assert!(
        supervisor_notice.content.contains("- \"CI Failures\" #1 — `kj board read '"),
        "expected board read hint: {}",
        supervisor_notice.content
    );
}

#[tokio::test]
async fn ping_while_target_is_busy_offers_live_input_without_stacking_turns() {
    let d = test_dispatcher().await;
    let alice_id = PrincipalId::new();
    let bob_id = PrincipalId::new();
    insert_char(&d, alice_id, "busy-alice", false);
    insert_char(&d, bob_id, "busy-bob", false);

    let carol_id = PrincipalId::new();
    insert_char(&d, carol_id, "busy-carol", false);
    let alice = register_live_context(&d, "busy-alice-ctx", None, alice_id);
    let bob = register_live_context(&d, "busy-bob-ctx", None, bob_id);
    let carol = register_live_context(&d, "busy-carol-ctx", None, carol_id);

    // Simulate an active turn holding bob's ingress open.
    let lease = d.kernel().turns().begin(bob);
    d.kernel()
        .turns()
        .open_ingress(bob, lease.id(), lease.interrupt());

    let mut sub = d.kernel().turn_flows().subscribe("turn.requested");
    let caller = caller_with_context(alice).with_actor(alice_id, None);
    let res = d.dispatch(&[s("ping"), s("busy-bob-ctx")], &caller).await;
    assert!(res.is_ok(), "ping while busy failed: {}", res.message());

    assert_next_requested_is(&d, &mut sub, ("busy-carol-ctx", carol), &caller, "ping must not stack a concurrent turn on a busy context").await;

    // Closing ingress returns the undelivered Wake::Ping input.
    let undelivered = d.kernel().turns().close_ingress(bob, lease.id());
    assert_eq!(undelivered.len(), 1);
    assert!(matches!(
        undelivered[0].wake,
        crate::runtime::turn_state::Wake::Ping { principal } if principal == alice_id
    ));
    assert!(undelivered[0].wake.continues_turn());
    drop(lease);
}

/// Ping `barrier`, an idle context, and wait for the turn it requests. Bus
/// delivery is in order, so a turn requested by anything dispatched earlier
/// arrives first and fails the assertion.
async fn assert_next_requested_is(
    d: &crate::kj::KjDispatcher,
    sub: &mut crate::flows::Subscription<TurnFlow>,
    barrier: (&str, ContextId),
    caller: &KjCaller,
    why: &str,
) {
    let res = d.dispatch(&[s("ping"), s(barrier.0)], caller).await;
    assert!(res.is_ok(), "barrier ping failed: {}", res.message());
    let ev = tokio::time::timeout(Duration::from_secs(2), sub.recv())
        .await
        .expect("timed out waiting for the barrier's TurnFlow::Requested")
        .expect("turn flow channel closed");
    assert!(
        matches!(ev.payload, TurnFlow::Requested { context_id, .. } if context_id == barrier.1),
        "{why}: {:?}",
        ev.payload
    );
}

/// A ping to a turn that is stopping cannot join it, and the running turn
/// keeps a new one from starting. The notice is in the target's log, and the
/// ack says the wake waits for the target's next turn.
#[tokio::test]
async fn ping_to_a_stopping_turn_says_the_wake_waits() {
    let d = test_dispatcher().await;
    let alice_id = PrincipalId::new();
    let bob_id = PrincipalId::new();
    let carol_id = PrincipalId::new();
    insert_char(&d, alice_id, "stop-alice", false);
    insert_char(&d, bob_id, "stop-bob", false);
    insert_char(&d, carol_id, "stop-carol", false);

    let alice = register_live_context(&d, "stop-alice-ctx", None, alice_id);
    let bob = register_live_context(&d, "stop-bob-ctx", None, bob_id);
    let carol = register_live_context(&d, "stop-carol-ctx", None, carol_id);

    let lease = d.kernel().turns().begin(bob);
    d.kernel().turns().open_ingress(bob, lease.id(), lease.interrupt());
    assert!(d.kernel().turns().interrupt(bob, false), "precondition: bob's turn is running");

    let mut sub = d.kernel().turn_flows().subscribe("turn.requested");
    let caller = caller_with_context(alice).with_actor(alice_id, None);
    let res = d.dispatch(&[s("ping"), s("stop-bob-ctx")], &caller).await;
    assert!(res.is_ok(), "{}", res.message());
    assert!(
        res.message().starts_with("pinged 'stop-bob-ctx'") && res.message().contains("waits in its log"),
        "the ack says the wake is delayed: {}",
        res.message()
    );
    let last = d.block_store().block_snapshots(bob).unwrap().pop().unwrap();
    assert_eq!(last.content, "Ping from stop-alice-ctx (stop-alice).");

    assert_next_requested_is(&d, &mut sub, ("stop-carol-ctx", carol), &caller, "no turn starts on bob").await;
    assert!(d.kernel().turns().close_ingress(bob, lease.id()).is_empty(), "the stopping turn took no input");
    drop(lease);
}

/// A turn with no open ingress is not ending; it simply did not take the
/// notice. The ack says what was observed.
#[tokio::test]
async fn ping_to_a_turn_with_no_ingress_says_it_did_not_take_the_notice() {
    let d = test_dispatcher().await;
    let alice_id = PrincipalId::new();
    let bob_id = PrincipalId::new();
    insert_char(&d, alice_id, "noin-alice", false);
    insert_char(&d, bob_id, "noin-bob", false);
    let alice = register_live_context(&d, "noin-alice-ctx", None, alice_id);
    let bob = register_live_context(&d, "noin-bob-ctx", None, bob_id);

    let lease = d.kernel().turns().begin(bob);
    let caller = caller_with_context(alice).with_actor(alice_id, None);
    let res = d.dispatch(&[s("ping"), s("noin-bob-ctx")], &caller).await;
    assert!(res.is_ok(), "{}", res.message());
    assert!(
        res.message().contains("did not take the notice") && res.message().contains("waits in its log until its next turn"),
        "{}",
        res.message()
    );
    assert!(!res.message().contains("is ending"), "the ack claims no more than was observed: {}", res.message());
    drop(lease);
}

/// A ping to a busy context writes its notice before it asks for a turn. When
/// the turn is refused, the error says the notice is in the log.
#[tokio::test]
async fn ping_that_cannot_admit_a_turn_says_the_notice_was_written() {
    let d = test_dispatcher().await;
    let alice_id = PrincipalId::new();
    let bob_id = PrincipalId::new();
    insert_char(&d, alice_id, "full-alice", false);
    insert_char(&d, bob_id, "full-bob", false);
    let alice = register_live_context(&d, "full-alice-ctx", None, alice_id);
    let bob = register_live_context(&d, "full-bob-ctx", None, bob_id);

    let lease = d.kernel().turns().begin(bob);
    d.kernel().turns().open_ingress(bob, lease.id(), lease.interrupt());
    assert!(d.kernel().turns().interrupt(bob, false), "precondition: bob's turn is stopping");
    let _held = d.kernel().fill_runtime_pool_for_test().await;

    let caller = caller_with_context(alice).with_actor(alice_id, None);
    let res = d.dispatch(&[s("ping"), s("full-bob-ctx")], &caller).await;
    assert!(!res.is_ok(), "the pool is full: {}", res.message());
    assert!(res.message().contains("notice was written") && res.message().contains("no turn was admitted"), "{}", res.message());
    let last = d.block_store().block_snapshots(bob).unwrap().pop().unwrap();
    assert_eq!(last.content, "Ping from full-alice-ctx (full-alice).", "the notice is durable");
    d.kernel().turns().close_ingress(bob, lease.id());
    drop(lease);
}

#[tokio::test]
async fn ping_refuses_console_and_self_and_respects_character_no_pings() {
    let d = test_dispatcher().await;
    let amy_id = PrincipalId::new();
    let alice_id = PrincipalId::new();
    let bob_id = PrincipalId::new();
    insert_char(&d, amy_id, "ref-amy", true);
    insert_char(&d, alice_id, "ref-alice", false);
    insert_char(&d, bob_id, "ref-bob", false);

    let alice = register_live_context(&d, "ref-alice-ctx", None, alice_id);
    let console = register_live_context(&d, "amy-console", None, bob_id);
    let bob = register_live_context(&d, "ref-bob-ctx", None, bob_id);
    d.kernel_db()
        .lock()
        .set_character_console_ctx(amy_id, Some(console))
        .unwrap();

    let caller = caller_with_context(alice).with_actor(alice_id, None);

    // Self-ping is refused.
    let self_err = d.dispatch(&[s("ping"), s(".")], &caller).await;
    assert!(!self_err.is_ok());
    assert!(self_err.message().contains("own context"), "{}", self_err.message());

    // Console target is refused.
    let console_err = d.dispatch(&[s("ping"), s("amy-console")], &caller).await;
    assert!(!console_err.is_ok());
    assert!(console_err.message().contains("console"), "{}", console_err.message());

    // Character opt-out via `kj character set ref-bob --no-pings`.
    let mut root_caller = caller_as(amy_id, None);
    root_caller.privileged = true;
    let disable = d
        .dispatch(&[s("character"), s("set"), s("ref-bob"), s("--no-pings")], &root_caller)
        .await;
    assert!(disable.is_ok(), "character set --no-pings failed: {}", disable.message());
    let show = d
        .dispatch(&[s("character"), s("show"), s("ref-bob")], &root_caller)
        .await;
    assert!(show.is_ok());
    assert!(show.message().contains("Pings:           no"), "{}", show.message());

    let opt_out_err = d.dispatch(&[s("ping"), s("ref-bob-ctx")], &caller).await;
    assert!(!opt_out_err.is_ok());
    assert!(
        opt_out_err.message().contains("does not accept pings"),
        "{}",
        opt_out_err.message()
    );

    // Re-enabling via `--pings` lets pings through again.
    let enable = d
        .dispatch(&[s("character"), s("set"), s("ref-bob"), s("--pings")], &root_caller)
        .await;
    assert!(enable.is_ok(), "character set --pings failed: {}", enable.message());
    let ok = d.dispatch(&[s("ping"), s("ref-bob-ctx")], &caller).await;
    assert!(ok.is_ok(), "ping after --pings failed: {}", ok.message());
    assert!(d.block_store().block_snapshots(bob).unwrap().len() >= 2);
}

#[tokio::test]
async fn ping_refuses_the_human_console_and_acknowledges_archives_without_a_wake() {
    let d = test_dispatcher().await;
    let amy_id = PrincipalId::new();
    let alice_id = PrincipalId::new();
    let bob_id = PrincipalId::new();
    insert_char(&d, amy_id, "noop-amy", true);
    insert_char(&d, alice_id, "noop-alice", false);
    insert_char(&d, bob_id, "noop-bob", false);

    let alice = register_live_context(&d, "noop-alice-ctx", None, alice_id);
    let person_ctx = register_live_context(&d, "amy-shell", None, amy_id);
    let archived_ctx = register_live_context(&d, "old-lane", None, bob_id);
    d.kernel_db().lock().archive_context(archived_ctx).unwrap();
    let carol_id = PrincipalId::new();
    insert_char(&d, carol_id, "noop-carol", false);
    let carol = register_live_context(&d, "noop-carol-ctx", None, carol_id);

    let caller = caller_with_context(alice).with_actor(alice_id, None);
    let mut sub = d.kernel().turn_flows().subscribe("turn.requested");

    let before = d.block_store().block_snapshots(person_ctx).unwrap().len();
    let res = d.dispatch(&[s("ping"), s("amy-shell")], &caller).await;
    assert!(!res.is_ok() && res.message().contains("console"), "{}", res.message());
    assert_eq!(d.block_store().block_snapshots(person_ctx).unwrap().len(), before);

    let before = d.block_store().block_snapshots(archived_ctx).unwrap().len();
    let res = d.dispatch(&[s("ping"), s(&archived_ctx.to_hex())], &caller).await;
    assert!(res.is_ok(), "{}", res.message());
    assert_eq!(res.message(), "pinged 'old-lane'");
    assert_eq!(d.block_store().block_snapshots(archived_ctx).unwrap().len(), before);

    assert_next_requested_is(&d, &mut sub, ("noop-carol-ctx", carol), &caller, "no turn should be requested for non-turn contexts").await;
}

#[tokio::test]
async fn ping_enforces_per_sender_target_rate_limit() {
    let d = test_dispatcher().await;
    d.ping_rate_limiter().configure(2, 60_000);

    let alice_id = PrincipalId::new();
    let bob_id = PrincipalId::new();
    insert_char(&d, alice_id, "rl-alice", false);
    insert_char(&d, bob_id, "rl-bob", false);

    let alice = register_live_context(&d, "rl-alice-ctx", None, alice_id);
    let _bob = register_live_context(&d, "rl-bob-ctx", None, bob_id);
    let caller = caller_with_context(alice).with_actor(alice_id, None);

    assert!(d.dispatch(&[s("ping"), s("rl-bob-ctx")], &caller).await.is_ok());
    assert!(d.dispatch(&[s("ping"), s("rl-bob-ctx")], &caller).await.is_ok());
    let third = d.dispatch(&[s("ping"), s("rl-bob-ctx")], &caller).await;
    assert!(!third.is_ok());
    assert!(
        third.message().contains("rate limit exceeded"),
        "{}",
        third.message()
    );
}

#[tokio::test]
async fn ping_help_text_is_clean() {
    let d = test_dispatcher().await;
    let alice_id = PrincipalId::new();
    insert_char(&d, alice_id, "help-alice", false);
    let alice = register_live_context(&d, "help-alice-ctx", None, alice_id);
    let caller = caller_with_context(alice).with_actor(alice_id, None);

    let help = d.dispatch(&[s("ping"), s("--help")], &caller).await;
    assert!(help.is_ok());
    assert!(help.message().contains("Usage: ping <TARGET>"), "{}", help.message());
    assert!(help.message().contains(".supervisor"), "{}", help.message());
}

/// Both console kinds, each performed by a model, plus a sender context.
fn ping_consoles(d: &crate::kj::KjDispatcher) -> (ContextId, ContextId, ContextId, PrincipalId) {
    let amy = PrincipalId::new();
    let model = PrincipalId::new();
    let sender_id = PrincipalId::new();
    insert_char(d, amy, "ping-console-amy", true);
    insert_char(d, model, "ping-console-model", false);
    insert_char(d, sender_id, "ping-console-sender", false);
    let root_console = register_live_context(d, "ping-root-console", None, model);
    let legacy_console = register_live_context(d, "ping-legacy-console", Some(root_console), model);
    let sender = register_live_context(d, "ping-console-sender-ctx", Some(root_console), sender_id);
    {
        let db = d.kernel_db().lock();
        db.set_character_root_ctx(amy, Some(root_console)).unwrap();
        db.set_character_console_ctx(amy, Some(legacy_console)).unwrap();
    }
    (root_console, legacy_console, sender, sender_id)
}

/// A ping to either console kind is refused before writing a notice or
/// offering input to a running turn, so it never wakes the console.
#[tokio::test]
async fn ping_refuses_both_console_kinds_without_write_or_wake() {
    let d = test_dispatcher().await;
    let (root_console, legacy_console, sender, sender_id) = ping_consoles(&d);
    let caller = caller_with_context(sender).with_actor(sender_id, None);
    let mut requested = d.kernel().turn_flows().subscribe("turn.requested");
    for console in [root_console, legacy_console] {
        let lease = d.kernel().turns().begin(console);
        d.kernel().turns().open_ingress(console, lease.id(), lease.interrupt());
        let before = d.block_store().block_snapshots(console).unwrap().len();
        let res = d.dispatch(&[s("ping"), s(&console.to_hex())], &caller).await;
        assert!(!res.is_ok(), "console {console:?} must refuse ping: {}", res.message());
        assert!(res.message().contains("console"), "{}", res.message());
        assert_eq!(d.block_store().block_snapshots(console).unwrap().len(), before, "no notice written");
        assert!(d.kernel().turns().close_ingress(console, lease.id()).is_empty(), "no input offered");
        assert!(requested.try_recv().is_none(), "no turn requested");
        drop(lease);
    }
}

/// The client-driven ack stays a successful no-op before any wake or notice.
#[tokio::test]
async fn ping_to_a_client_context_preserves_the_client_driven_ack() {
    let d = test_dispatcher().await;
    let sender_id = PrincipalId::new();
    let performer = PrincipalId::new();
    insert_char(&d, sender_id, "ping-client-sender", false);
    insert_char(&d, performer, "ping-client-model", false);
    let sender = register_live_context(&d, "ping-client-sender-ctx", None, sender_id);
    let client = register_context(&d, Some("ping-client-ctx"), Some(sender), sender_id);
    d.kernel_db().lock().write_context_character_client(client, performer, Some(sender)).unwrap();
    seed_with_block(&d, client, performer);
    let before = d.block_store().block_snapshots(client).unwrap().len();
    let mut requested = d.kernel().turn_flows().subscribe("turn.requested");
    let caller = caller_with_context(sender).with_actor(sender_id, None);

    let res = d.dispatch(&[s("ping"), s("ping-client-ctx")], &caller).await;
    assert!(res.is_ok(), "{}", res.message());
    match &res {
        crate::kj::KjResult::Ok { data: Some(data), .. } => {
            assert_eq!(data["client_driven"], true, "{data}");
            assert_eq!(data["turn"], "none", "{data}");
        }
        other => panic!("expected client-driven ack data, got {other:?}"),
    }
    assert_eq!(d.block_store().block_snapshots(client).unwrap().len(), before, "no notice written");
    assert!(requested.try_recv().is_none(), "no turn requested");
}
