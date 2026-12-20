//! Wake an idle model reviewer for answerable pending asks.
//!
//! `approval_resume` already subscribes to `ledger.changed` and scans the
//! ledger on a bounded interval. This module is the reviewer-side complement:
//! a pending ask that addresses a model reviewer must not sit unseen just
//! because the reviewer has no beat watch. The scan wakes only a live model
//! context performed by the ask's assigned reviewer, coalescing all waiting
//! ask ids for that context into one kernel-authored notice that names no ask
//! body or description.
//!
//! Dedupe here is local to this worker, keyed by `(reviewer, ask id)`.
//! There is no trusted structured delivery record shared with a review watch,
//! and text matching, history scans, or track-name heuristics would be false
//! evidence. A reviewer whose separate watch tick already woke it can
//! therefore still receive one kernel wake; a later shared structured
//! delivery record can replace the local tracking.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use kaijutsu_types::{BlockId, ContextId, PrincipalId};

use crate::Kernel;

/// What one delivery scan remembers between ledger events and periodic ticks.
#[derive(Default)]
pub(crate) struct Tracker {
    /// `(reviewer, ask id)` already accepted by a turn, even across rotation.
    notified: HashSet<(PrincipalId, String)>,
    /// Notices written to a context log but not yet accepted by a turn.
    pending: HashMap<(ContextId, PrincipalId), (Vec<String>, BlockId)>,
}

/// Never select a context by character alone. Multiple seats can share a
/// performer. Walk the asking context's current supervision chain, including
/// any rotation or escalation, to the nearest matching live model seat.
fn target(db: &crate::kernel_db::KernelDb, ask: &approval_ledger::types::ApprovalRow) -> Option<ContextId> {
    use approval_ledger::types::Origin;
    use kaijutsu_types::ContextState;
    if !matches!(ask.origin, Origin::ShellGate | Origin::Hook | Origin::KjVerb)
        || ask.expires_at.is_some_and(|end| end <= kaijutsu_types::now_millis() as i64)
    { return None; }
    let reviewer = PrincipalId::try_from_slice(ask.reviewer_id.as_deref()?)?;
    let actor = PrincipalId::try_from_slice(ask.actor_id.as_deref()?)?;
    if reviewer == actor || reviewer == PrincipalId::system() { return None; }
    let character = db.get_character(reviewer).ok()??;
    if character.root || character.retired_at.is_some() { return None; }
    let source = ContextId::try_from_slice(&ask.context_id)?;
    let mut row = db.get_context(source).ok()??;
    let mut seen = HashSet::new();
    if row.is_archived() || row.context_state != ContextState::Live || row.performer == Some(reviewer) { return None; }
    while seen.insert(row.context_id) {
        if row.performer == Some(reviewer) {
            if row.context_state != ContextState::Live || row.is_archived() || row.paused_at.is_some() { return None; }
            db.context_slot(row.context_id, "model").ok()??;
            return Some(row.context_id);
        }
        row = db.get_context(row.senpai_ctx?).ok()??;
    }
    None
}

/// Use the approval worker's periodic tick as well as ledger events: becoming
/// idle or rotating need not change the ledger. Never decide or claim an ask.
pub(crate) fn scan(kernel: &Arc<Kernel>, tracker: &mut Tracker) {
    use super::turn_request::{TurnAdmission, TurnRequest};
    use kaijutsu_types::{BlockKind, ContentType, Role, Status};
    let mut groups = HashMap::<(ContextId, PrincipalId), Vec<String>>::new();
    let mut live = HashSet::new();
    let generation = {
        let db = kernel.kernel_db().lock();
        let Ok(None) = db.quiesce_state() else { return };
        let Ok(generation) = approval_ledger::generation::current(db.conn_for_ledger()) else { return };
        let Ok(asks) = db.list_pending_asks() else { return };
        for ask in asks {
            let Some(reviewer) = ask.reviewer_id.as_deref().and_then(PrincipalId::try_from_slice) else { continue };
            let key = (reviewer, ask.request_id.clone());
            if !tracker.notified.contains(&key) && let Some(ctx) = target(&db, &ask) {
                groups.entry((ctx, reviewer)).or_default().push(ask.request_id);
            }
            live.insert(key);
        }
        generation
    };
    tracker.notified.retain(|key| live.contains(key));
    tracker.pending.retain(|ctx, (ids, _)| groups.get(ctx) == Some(ids));
    for (seat @ (ctx, reviewer), ids) in groups {
        if kernel.turn_in_flight(ctx) || kernel.client_placement_hold(ctx).is_err()
            || super::console_assist::assist_hold(kernel, ctx).is_err() || kernel.refusal_hold(ctx).is_err()
        { continue; }
        let Ok(slot) = kernel.reserve_runtime_slot() else { break };
        let Ok(admission) = kernel.admit_context(ctx) else { continue };
        if !kernel.blocks().contains(ctx) && kernel.blocks().load_one_from_db(ctx).is_err() { continue; }
        let Some(tail) = kernel.blocks().last_block_id(ctx) else { continue };
        {
            let db = kernel.kernel_db().lock();
            if !matches!(db.quiesce_state(), Ok(None))
                || approval_ledger::generation::current(db.conn_for_ledger()).ok() != Some(generation)
            { break; }
        }
        let message = format!("Pending approval asks: {}. Inspect each with `kj ledger show <id>` before deciding.", ids.join(", "));
        let block = match tracker.pending.get(&seat) {
            Some((_, block)) => *block,
            None => {
                let Ok(block) = kernel.blocks().insert_block_as(ctx, None, Some(&tail), Role::System,
                    BlockKind::Notification, message.clone(), Status::Done, ContentType::Plain,
                    Some(PrincipalId::system())) else { continue };
                kernel.turns().conversations().evict(ctx);
                tracker.pending.insert(seat, (ids.clone(), block));
                block
            }
        };
        let request = TurnRequest { context_id: ctx, after_block_id: block, content: message,
            principal_id: PrincipalId::system(), continuation_epoch: None, score: None };
        if matches!(kernel.request_turn_if_idle_admitted(request, slot, admission), Ok(TurnAdmission::Accepted { .. })) {
            tracker.pending.remove(&seat);
            tracker.notified.extend(ids.into_iter().map(|id| (reviewer, id)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use kaijutsu_types::{BlockKind, BlockSnapshot, ContentType, ContextId, PrincipalId, Role, Status, TurnId};
    use approval_ledger::types::{NewAsk, Origin};

    use crate::flows::TurnFlow;
    use crate::kj::KjDispatcher;
    use crate::kernel_db::{CharacterRow, PersistedAttachment, PersistedTrack};
    use crate::kj::test_helpers::{
        register_context, register_root_context, test_dispatcher_persistent, test_reviewer_principal,
    };
    use crate::llm::{MockClient, Provider};

    struct Rig {
        d: Arc<KjDispatcher>,
        root: ContextId,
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
            db.seed_test_slot_entries(reviewer, &[("model", "mock", "mock-model")]).unwrap();
        }
        let reviewer_ctx = register_context(&d, Some("reviewer"), Some(root), reviewer);
        d.kernel_db().lock().assign_stand_in_character(reviewer_ctx, reviewer).unwrap();
        seed_conversation(&d, reviewer_ctx, reviewer, "reviewer ready");
        let lane = register_context(&d, Some("lane"), Some(reviewer_ctx), actor);
        d.kernel_db().lock().assign_stand_in_character(lane, actor).unwrap();
        Rig { d, root, reviewer, reviewer_ctx, lane, actor }
    }

    fn add_ask(rig: &Rig, reviewer: PrincipalId, origin: Origin, description: &str) -> String {
        add_ask_at(rig, rig.lane, rig.actor, reviewer, origin, description)
    }

    fn add_ask_at(
        rig: &Rig, context: ContextId, actor: PrincipalId, reviewer: PrincipalId,
        origin: Origin, description: &str,
    ) -> String {
        let db = rig.d.kernel_db().lock();
        db.create_approval_ask(&NewAsk {
            context_id: context.as_bytes().to_vec(),
            actor_id: actor.as_bytes().to_vec(),
            reviewer_id: reviewer.as_bytes().to_vec(),
            principal_id: actor.as_bytes().to_vec(),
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

    /// One pending ask wakes an idle reviewer with no watch once, carrying only
    /// its id and never its description's body.
    #[tokio::test]
    async fn pending_ask_wakes_idle_reviewer_with_ids_only_and_no_repeat() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        let request_id = add_ask(&h, h.reviewer, Origin::ShellGate, "SECRET-BODY-MUST-NOT-LEAK");
        let mut tracker = Tracker::default();

        scan(kernel, &mut tracker);
        assert!(requested_for(&mut events, h.reviewer_ctx), "idle reviewer must be woken");
        let notices = wake_notices(&h.d, h.reviewer_ctx);
        assert_eq!(notices.len(), 1, "one coalesced notice: {notices:?}");
        assert!(notices[0].content.contains(&request_id), "{}", notices[0].content);
        assert!(!notices[0].content.contains("SECRET-BODY-MUST-NOT-LEAK"), "IDs only: {}", notices[0].content);

        scan(kernel, &mut tracker);
        assert!(!requested_for(&mut events, h.reviewer_ctx), "a pending ask must not wake again");
        assert_eq!(wake_notices(&h.d, h.reviewer_ctx).len(), 1, "no duplicate notice");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// Pending shell_gate, hook, and kj_verb asks for one reviewer become one
    /// notice and one turn, with all their ids.
    #[tokio::test]
    async fn multiple_pending_asks_coalesce_into_one_wake() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        let first = add_ask(&h, h.reviewer, Origin::ShellGate, "first body");
        let second = add_ask(&h, h.reviewer, Origin::Hook, "second body");
        let third = add_ask(&h, h.reviewer, Origin::KjVerb, "third body");
        let mut tracker = Tracker::default();

        scan(kernel, &mut tracker);
        assert!(requested_for(&mut events, h.reviewer_ctx));
        let mut notices = wake_notices(&h.d, h.reviewer_ctx);
        assert_eq!(notices.len(), 1, "asks for one reviewer coalesce into one notice: {notices:?}");
        let content = notices.pop().unwrap().content;
        for id in [&first, &second, &third] {
            assert!(content.contains(id), "{content}");
        }
        assert!(!content.contains("first body") && !content.contains("second body") && !content.contains("third body"), "{content}");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// Only the ask's assigned reviewer is woken: unrelated reviewers,
    /// self-confirmations, and retired characters stay asleep.
    #[tokio::test]
    async fn only_the_assigned_reviewer_is_woken() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        let _ = add_ask(&h, h.reviewer, Origin::ShellGate, "assigned");
        let _self_confirm = add_ask(&h, h.actor, Origin::ShellGate, "own work");

        let mut other = Rig { d: h.d.clone(), root: h.root, reviewer: PrincipalId::new(),
            reviewer_ctx: ContextId::new(), lane: h.lane, actor: h.actor };
        h.d.kernel_db().lock().insert_character(&CharacterRow {
            rc_dir: Some("senpai".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: other.reviewer, name: "other-reviewer".into(), created_at: 0, retired_at: None,
            handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        h.d.kernel_db().lock().seed_test_slot_entries(other.reviewer, &[("model", "mock", "mock-model")]).unwrap();
        let other_ctx = register_context(&h.d, Some("other-reviewer"), Some(h.root), other.reviewer);
        h.d.kernel_db().lock().assign_stand_in_character(other_ctx, other.reviewer).unwrap();
        other.reviewer_ctx = other_ctx;
        seed_conversation(&h.d, other_ctx, other.reviewer, "other ready");
        let retired = PrincipalId::new();
        {
            let db = h.d.kernel_db().lock();
            db.insert_character(&CharacterRow {
                rc_dir: Some("senpai".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: retired, name: "retired-reviewer".into(), created_at: 0, retired_at: Some(1),
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        let _retired_ask = add_ask(&h, retired, Origin::ShellGate, "retired");

        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        assert!(requested_for(&mut events, h.reviewer_ctx), "the assigned reviewer wakes");
        assert!(!requested_for(&mut events, other_ctx), "an unrelated reviewer must not wake");
        assert!(!requested_for(&mut events, h.lane), "the asking context must not wake");
        assert!(wake_notices(&h.d, other_ctx).is_empty());
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A person (root reviewer), a client-driven context, ConsoleAssist, and
    /// out-of-scope origins are never driven or written to.
    #[tokio::test]
    async fn never_wakes_console_person_client_assist_or_out_of_scope_asks() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");

        // A person (root) reviewer reached through a real senpai edge.
        let human_lane = register_context(&h.d, Some("human-lane"), Some(h.root), h.actor);
        h.d.kernel_db().lock().assign_stand_in_character(human_lane, h.actor).unwrap();
        let _human_ask = add_ask_at(&h, human_lane, h.actor, test_reviewer_principal(), Origin::ShellGate, "SECRET-CONSOLE-BODY");
        // Out-of-scope origins addressed to an otherwise wakable model reviewer.
        for origin in [Origin::ConsoleAssist, Origin::Refusal, Origin::Board, Origin::HookResult, Origin::Drift] {
            let _ = add_ask(&h, h.reviewer, origin, "out of scope");
        }

        // A client-driven reviewer context.
        let client_reviewer = PrincipalId::new();
        {
            let db = h.d.kernel_db().lock();
            db.insert_character(&CharacterRow {
                rc_dir: Some("senpai".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: client_reviewer, name: "client-reviewer".into(), created_at: 0,
                retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
            db.seed_test_slot_entries(client_reviewer, &[("model", "mock", "mock-model")]).unwrap();
        }
        let client_ctx = register_context(&h.d, Some("client-reviewer"), Some(h.root), client_reviewer);
        h.d.kernel_db().lock().write_context_character_client(client_ctx, client_reviewer, Some(h.root)).unwrap();
        let _client_ask = add_ask(&h, client_reviewer, Origin::ShellGate, "client work");

        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        assert!(!requested_for(&mut events, h.reviewer_ctx), "out-of-scope origins alone must not wake");
        assert!(!requested_for(&mut events, client_ctx), "client-driven context must not wake");
        assert!(!requested_for(&mut events, h.root), "human console must not wake");
        assert!(wake_notices(&h.d, h.reviewer_ctx).is_empty());
        assert!(wake_notices(&h.d, client_ctx).is_empty());
        assert!(wake_notices(&h.d, h.root).is_empty(), "no notice in the human console");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A busy reviewer is left alone; the idle rescan wakes once with one notice.
    #[tokio::test]
    async fn busy_reviewer_is_woken_by_the_idle_rescan() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        let request_id = add_ask(&h, h.reviewer, Origin::ShellGate, "busy body");
        let lease = kernel.turns().begin(h.reviewer_ctx);
        kernel.turns().open_ingress(h.reviewer_ctx, lease.id(), lease.interrupt());

        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        assert!(!requested_for(&mut events, h.reviewer_ctx), "busy target takes no second turn");
        assert!(wake_notices(&h.d, h.reviewer_ctx).is_empty(), "busy target gets no notice yet");
        assert!(kernel.turns().pending_inputs(h.reviewer_ctx, lease.id()).is_empty());
        let _ = kernel.turns().close_ingress(h.reviewer_ctx, lease.id());
        drop(lease);

        scan(kernel, &mut tracker);
        assert!(requested_for(&mut events, h.reviewer_ctx), "the idle rescan wakes the reviewer");
        let notices = wake_notices(&h.d, h.reviewer_ctx);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].content.contains(&request_id));
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A resolved ask is pruned; a replacement ask wakes again.
    #[tokio::test]
    async fn resolved_ask_is_pruned_and_a_replacement_wakes() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        let first = add_ask(&h, h.reviewer, Origin::ShellGate, "old request");
        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        assert!(requested_for(&mut events, h.reviewer_ctx));
        approval_ledger::decide::cancel(
            h.d.kernel_db().lock().conn_for_ledger(), &first, h.actor.as_bytes(),
        ).unwrap();
        scan(kernel, &mut tracker);
        assert!(!requested_for(&mut events, h.reviewer_ctx));

        // Cancelling an ask does not end the mock reviewer's first turn.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while kernel.turn_in_flight(h.reviewer_ctx) { tokio::task::yield_now().await; }
        }).await.expect("first reviewer turn settles");
        let replacement = add_ask(&h, h.reviewer, Origin::ShellGate, "new request");
        scan(kernel, &mut tracker);
        assert!(requested_for(&mut events, h.reviewer_ctx), "a new ask wakes after the old one closes");
        let notices = wake_notices(&h.d, h.reviewer_ctx);
        assert_eq!(notices.len(), 2, "one notice per wake: {notices:?}");
        assert!(notices[1].content.contains(&replacement));
        assert!(!notices[1].content.contains(&first), "the closed ask is not repeated");
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// Rotation moves a pending ask to the live successor: the archived
    /// predecessor gets no wake, the successor gets one.
    #[tokio::test]
    async fn rotation_wakes_the_live_successor_not_the_archived_predecessor() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let request_id = add_ask(&h, h.reviewer, Origin::ShellGate, "rotated request");
        let successor = register_context(&h.d, None, Some(h.root), h.reviewer);
        h.d.kernel_db().lock().assign_stand_in_character(successor, h.reviewer).unwrap();
        seed_conversation(&h.d, successor, h.reviewer, "successor ready");

        kernel.kernel_db().lock().commit_rotation(h.reviewer_ctx, successor).unwrap();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        assert!(requested_for(&mut events, successor), "the rotated reviewer wakes on the live successor");
        assert!(!requested_for(&mut events, h.reviewer_ctx), "the archived predecessor stays silent");
        assert!(wake_notices(&h.d, h.reviewer_ctx).is_empty());
        assert_eq!(wake_notices(&h.d, successor).len(), 1);
        assert!(wake_notices(&h.d, successor)[0].content.contains(&request_id));
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn rotation_does_not_replay_a_wake_already_accepted_by_the_reviewer() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let id = add_ask(&h, h.reviewer, Origin::ShellGate, "already delivered");
        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        assert!(tracker.notified.contains(&(h.reviewer, id.clone())));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while kernel.turn_in_flight(h.reviewer_ctx) { tokio::task::yield_now().await; }
        }).await.expect("first reviewer turn settles");
        let successor = register_context(&h.d, None, Some(h.root), h.reviewer);
        kernel.kernel_db().lock().assign_stand_in_character(successor, h.reviewer).unwrap();
        seed_conversation(&h.d, successor, h.reviewer, "successor ready");
        kernel.kernel_db().lock().commit_rotation(h.reviewer_ctx, successor).unwrap();
        scan(kernel, &mut tracker);
        assert!(wake_notices(&h.d, successor).is_empty());
        assert!(kernel.kernel_db().lock().list_pending_asks().unwrap().iter().any(|a| a.request_id == id));
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// A playing track, even one named like a watch, is not trusted evidence
    /// that a review watcher delivered the ask: the kernel still wakes once.
    #[tokio::test]
    async fn a_playing_track_name_is_not_delivery_evidence() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        {
            let db = h.d.kernel_db().lock();
            db.upsert_track(&PersistedTrack {
                track_id: "astra-watch".into(), period_ms: 1_000, beats_per_phrase: 64,
                playhead_tick: None, playing: true, score_context_id: None, clock_kind: "system".into(),
            }).unwrap();
            db.upsert_attachment(&PersistedAttachment {
                track_id: "astra-watch".into(), context_id: h.reviewer_ctx,
                wakeup_every: 60, rotate_every_phrases: None, ooda_armed: false,
            }).unwrap();
        }
        let _ask = add_ask(&h, h.reviewer, Origin::ShellGate, "played request");
        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        assert!(requested_for(&mut events, h.reviewer_ctx), "a track name must not suppress the wake");
        assert_eq!(wake_notices(&h.d, h.reviewer_ctx).len(), 1);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// The kernel wake requests the turn as system, keeps the reviewer as
    /// the context's performer, and grants no binding or authority change.
    #[tokio::test]
    async fn wake_uses_system_requester_without_changing_reviewer_authority() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        let before = h.d.kernel_db().lock().binding_generation(h.reviewer_ctx);
        let _ask = add_ask(&h, h.reviewer, Origin::ShellGate, "attributed request");
        let mut tracker = Tracker::default();
        scan(kernel, &mut tracker);
        let event = events.try_recv().expect("the wake requests a turn");
        let principal = match &event.payload {
            TurnFlow::Requested { context_id, principal_id, .. } if *context_id == h.reviewer_ctx => *principal_id,
            other => panic!("unexpected turn event: {other:?}"),
        };
        assert_eq!(principal, PrincipalId::system(), "the kernel wake is attributed to system");
        let db = h.d.kernel_db().lock();
        assert_eq!(db.get_context(h.reviewer_ctx).unwrap().unwrap().performer, Some(h.reviewer),
            "the reviewer stays the performing actor");
        assert_eq!(db.route_review(crate::kernel_db::ReviewQuery::ask(h.lane, h.actor)).unwrap(),
            crate::kernel_db::EffectiveReviewer::Assigned(h.reviewer));
        assert_eq!(db.binding_generation(h.reviewer_ctx), before, "the wake changes no binding");
        drop(db);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// Quiesce and refusal holds suppress wakes without writing notices, and
    /// releasing either lets the pending ask wake.
    #[tokio::test]
    async fn holds_suppress_notices_and_release_resumes_wake() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let _ask = add_ask(&h, h.reviewer, Origin::ShellGate, "held request");
        let mut tracker = Tracker::default();

        h.d.kernel_db().lock().set_quiesced(test_reviewer_principal(), Some("hold")).unwrap();
        scan(kernel, &mut tracker);
        assert!(wake_notices(&h.d, h.reviewer_ctx).is_empty(), "quiesce writes no wake");
        h.d.kernel_db().lock().clear_quiesced().unwrap();

        let turn = TurnId::new();
        {
            let db = h.d.kernel_db().lock();
            db.begin_turn(&crate::TurnStart {
                turn_id: turn, context_id: h.reviewer_ctx, performer: h.reviewer,
                role: "model".into(), provider: "mock".into(), model: "mock-model".into(), started_at: 1_000,
            }).unwrap();
            db.finish_turn(turn, 2_000, "refused").unwrap();
        }
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        scan(kernel, &mut tracker);
        assert!(!requested_for(&mut events, h.reviewer_ctx), "refusal hold suppresses wake");
        assert!(wake_notices(&h.d, h.reviewer_ctx).is_empty(), "refusal hold writes no notice");
        h.d.kernel_db().lock().release_refusal_hold(h.reviewer_ctx, turn).unwrap();
        scan(kernel, &mut tracker);
        assert!(requested_for(&mut events, h.reviewer_ctx), "released hold lets the ask wake");
        assert_eq!(wake_notices(&h.d, h.reviewer_ctx).len(), 1);
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    /// The production approval-delivery worker invokes the reviewer wake on
    /// ledger changes, without a separate timer or watch.
    #[tokio::test]
    async fn approval_delivery_worker_wakes_on_a_new_ask() {
        let h = rig().await;
        let kernel = h.d.kernel();
        let mut events = kernel.turn_flows().subscribe("turn.requested");
        kernel.start_approval_delivery().unwrap();
        let request_id = add_ask(&h, h.reviewer, Origin::ShellGate, "worker body");
        crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            if requested_for(&mut events, h.reviewer_ctx) { break; }
            assert!(std::time::Instant::now() < deadline, "approval delivery did not wake the reviewer");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let notices = wake_notices(&h.d, h.reviewer_ctx);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].content.contains(&request_id));
        kernel.shutdown_runtime_worker().await.unwrap();
    }
}
