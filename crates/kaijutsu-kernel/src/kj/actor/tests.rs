use super::*;
use crate::invocation::Invocation;
use crate::kj::test_helpers::{register_context, test_dispatcher_persistent};
use kaijutsu_types::{PrincipalId, SessionId, TurnId};
use std::sync::Arc;

#[tokio::test]
async fn actor_control_requires_the_current_console_and_its_user_key() {
    let d = test_dispatcher_persistent().await;
    let (root, console) = d.kernel_db().lock().seed_test_root_console().unwrap();
    let worker = register_context(&d, Some("candidate"), None, root);
    d.kernel_db().lock().note_supervisor_intent(worker, Some(console)).unwrap();
    d.kernel_db().lock().assign_stand_in_character(worker, PrincipalId::new()).unwrap();
    let owner = KjCaller::new(Invocation::new(root, Some(console), SessionId::new()));
    let check = |c: &KjCaller| d.actor_console(&d.kernel_db().lock(), c, worker).is_ok();
    assert!(!check(&owner), "the principal alone does not prove a user session");
    d.kernel().register_session_user_key(owner.inv.session_id, Arc::new(|| true));
    assert!(check(&owner));
    for mutator in [
        (|c: &mut KjCaller| c.inv.actor_id = PrincipalId::new()) as fn(&mut KjCaller),
        |c| c.inv.principal_id = PrincipalId::new(),
        |c| c.inv.context_id = None,
        |c| c.inv.rc_depth = 1,
        |c| c.privileged = true,
        |c| c.inv.turn = Some(TurnId::new()),
    ] {
        let mut invalid = owner.clone();
        mutator(&mut invalid);
        assert!(!check(&invalid), "{invalid:?}");
    }
    let mut joined = owner.clone();
    joined.inv.context_id = Some(worker);
    assert!(!check(&joined));
    d.kernel().forget_session_user_key(owner.inv.session_id);
    assert!(!check(&owner));
}

#[tokio::test]
async fn actor_list_show_and_cancel_cover_live_dormant_and_retired_states() {
    let d = test_dispatcher_persistent().await;
    let (root, console) = d.kernel_db().lock().seed_test_root_console().unwrap();
    let (other_root, other_console) = {
        let db = d.kernel_db().lock();
        let other = PrincipalId::new();
        let other_ctx = ContextId::new();
        let ws = db.get_or_create_default_workspace(other).unwrap();
        db.insert_character(&crate::kernel_db::CharacterRow {
            principal_id: other,
            name: "other-root".into(),
            root: true,
            rc_dir: Some("person".into()),
            console_ctx: None,
            root_ctx: None,
            handoff_ctx: None,
            retired_at: None,
            created_at: kaijutsu_types::now_millis() as i64,
            mcp_hub_ctx: None,
        }).unwrap();
        db.insert_context_with_document(&crate::kernel_db::ContextRow {
            context_id: other_ctx,
            label: Some("other-console".into()),
            system_prompt: None,
            context_state: kaijutsu_types::ContextState::Live,
            created_at: kaijutsu_types::now_millis() as i64,
            created_by: other,
            forked_from: None,
            fork_kind: None,
            archived_at: None,
            concluded_at: None,
            last_activity_at: None,
            promoted_at: None,
            pinned_slot: None,
            demoted_at: None,
            paused_at: None,
            workspace_id: None,
            preset_id: None,
            origin_host: None,
            performer: Some(other),
            supervisor_ctx: None,
            persona: None,
            board_id: None,
        }, ws).unwrap();
        db.set_character_root_ctx(other, Some(other_ctx)).unwrap();
        (other, other_ctx)
    };

    let make_worker = |label: &str| {
        let ctx = register_context(&d, Some(label), None, root);
        let db = d.kernel_db().lock();
        db.note_supervisor_intent(ctx, Some(console)).unwrap();
        db.assign_stand_in_character(ctx, PrincipalId::new()).unwrap();
        db.in_transaction(|tx| tx.start_actor_instance(ctx)).unwrap();
        let actor = db.actor_instance(ctx).unwrap().unwrap();
        (ctx, actor.id)
    };
    let (live_ctx, live_id) = make_worker("live-w");
    let (dormant_ctx, dormant_id) = make_worker("dormant-w");
    let (retired_ctx, retired_id) = make_worker("retired-w");

    // Give live-w drift authority and queue an assignment onto dormant-w after suspending it.
    let (assignment_id, _) = {
        let mut db = d.kernel_db().lock();
        let mut drift = crate::mcp::ContextToolBinding::new();
        drift.grant(crate::mcp::Capability::Drift);
        db.upsert_context_binding(live_ctx, &drift).unwrap();
        db.suspend_actor(dormant_ctx, Some("paused work")).unwrap();
        db.suspend_actor(retired_ctx, None).unwrap();
        db.retire_actor(retired_id).unwrap();

        let performer = db.context_holder(live_ctx).unwrap().unwrap();
        let epoch = db.begin_continuation(live_ctx, 1).unwrap().epoch;
        let turn_id = TurnId::new();
        db.begin_turn(&crate::kernel_db::TurnStart {
            turn_id,
            context_id: live_ctx,
            started_at: kaijutsu_types::now_millis() as i64,
            performer,
            role: crate::model_resolution::MODEL.into(),
            provider: "mock".into(),
            model: "mock".into(),
        }).unwrap();
        let mut inv = Invocation::new(root, Some(live_ctx), SessionId::new()).with_actor(performer, None);
        inv.bind_turn(turn_id, Some(epoch));
        let stmt = format!("kj drift push '{}' --assign --reply-to . 'stuck'", dormant_id.to_hex());
        db.queue_actor_assignment(&inv, dormant_id, dormant_ctx, "stuck", &stmt).unwrap()
    };

    let owner = KjCaller::new(Invocation::new(root, Some(console), SessionId::new()));
    d.kernel().register_session_user_key(owner.inv.session_id, Arc::new(|| true));
    let other_owner = KjCaller::new(Invocation::new(other_root, Some(other_console), SessionId::new()));
    d.kernel().register_session_user_key(other_owner.inv.session_id, Arc::new(|| true));

    // Read classification.
    assert_eq!(crate::kj::effect::classify(&["actor".into(), "list".into()]).unwrap(), Effect::Read);
    assert_eq!(crate::kj::effect::classify(&["actor".into(), "show".into(), live_id.to_hex()]).unwrap(), Effect::Read);
    assert_eq!(crate::kj::effect::classify(&["actor".into(), "cancel".into(), assignment_id.to_hex()]).unwrap(), Effect::Write);

    // `kj actor list` returns all three actors for the owning console.
    let list_res = d.dispatch_actor(&["list".into()], &owner).await;
    let KjResult::Ok { data: Some(serde_json::Value::Array(items)), .. } = &list_res else {
        panic!("expected array data: {list_res:?}");
    };
    assert_eq!(items.len(), 3, "{}", list_res.message());
    let find = |id: ActorInstanceId| {
        items.iter().find(|v| v["actor_id"] == id.to_hex()).expect("actor in list")
    };
    assert_eq!(find(live_id)["state"], "live");
    assert_eq!(find(live_id)["current_context"], live_ctx.to_hex());
    assert_eq!(find(live_id)["inbox"], 0);
    assert_eq!(find(dormant_id)["state"], "dormant");
    assert_eq!(find(dormant_id)["previous_context"], dormant_ctx.to_hex());
    assert_eq!(find(dormant_id)["inbox"], 1);
    assert_eq!(find(dormant_id)["open_assignments"], serde_json::json!([assignment_id.to_hex()]));
    assert_eq!(find(retired_id)["state"], "retired");
    assert_eq!(find(retired_id)["previous_context"], retired_ctx.to_hex());

    // A separate root console cannot see or show the first console's actors.
    let other_list = d.dispatch_actor(&["list".into()], &other_owner).await;
    let KjResult::Ok { data: Some(serde_json::Value::Array(other_items)), .. } = &other_list else {
        panic!("expected array data: {other_list:?}");
    };
    assert!(other_items.is_empty(), "other root must not see actors outside its lineage");
    assert!(!d.dispatch_actor(&["show".into(), dormant_id.to_hex()], &other_owner).await.is_ok());

    // `kj actor show` exposes detailed fields including open assignment IDs and handoff.
    let show_res = d.dispatch_actor(&["show".into(), dormant_id.to_hex()], &owner).await;
    let KjResult::Ok { data: Some(show_json), .. } = &show_res else {
        panic!("expected object data: {show_res:?}");
    };
    assert_eq!(show_json["state"], "dormant");
    assert_eq!(show_json["handoff"], "paused work");
    assert_eq!(show_json["inbox"], 1);
    assert_eq!(show_json["open_assignments"], serde_json::json!([assignment_id.to_hex()]));
    assert_eq!(show_json["assignments"][0]["state"], "queued");

    // `kj actor cancel` refuses non-console callers and succeeds for the owning console.
    assert!(!d.dispatch_actor(&["cancel".into(), assignment_id.to_hex()], &other_owner).await.is_ok());
    let cancel_res = d.dispatch_actor(&["cancel".into(), assignment_id.to_hex()], &owner).await;
    assert!(cancel_res.is_ok(), "{}", cancel_res.message());
    let KjResult::Ok { data: Some(cancel_json), .. } = &cancel_res else {
        panic!("expected object data: {cancel_res:?}");
    };
    assert_eq!(cancel_json["state"], "cancelled");
    assert_eq!(cancel_json["previous_state"], "queued");
    assert_eq!(cancel_json["actor_id"], dormant_id.to_hex());

    // Repeat cancel on terminal assignment refuses cleanly.
    let repeat_cancel = d.dispatch_actor(&["cancel".into(), assignment_id.to_hex()], &owner).await;
    assert!(!repeat_cancel.is_ok(), "repeat cancel must fail");
    assert!(repeat_cancel.message().contains("cancelled"), "{}", repeat_cancel.message());

    // With the stale letter cancelled, `show` reports inbox=0 and `retire --confirm` succeeds.
    let show_after = d.dispatch_actor(&["show".into(), dormant_id.to_hex()], &owner).await;
    let KjResult::Ok { data: Some(show_after_json), .. } = &show_after else {
        panic!("expected object data: {show_after:?}");
    };
    assert_eq!(show_after_json["inbox"], 0);
    assert_eq!(show_after_json["open_assignments"], serde_json::json!([]));

    let mut confirm = owner.clone();
    confirm.confirmed = true;
    let retire_res = d.dispatch_actor(&["retire".into(), dormant_id.to_hex()], &confirm).await;
    assert!(retire_res.is_ok(), "{}", retire_res.message());
}

/// Only a dormant actor retires, and only for its owning console; a caller
/// refused by either rule is not asked to confirm.
#[tokio::test]
async fn actor_retire_checks_its_rules_before_the_latch() {
    let d = test_dispatcher_persistent().await;
    let (root, console) = d.kernel_db().lock().seed_test_root_console().unwrap();
    let worker = register_context(&d, Some("worker"), None, root);
    let actor = {
        let db = d.kernel_db().lock();
        db.note_supervisor_intent(worker, Some(console)).unwrap();
        db.assign_stand_in_character(worker, PrincipalId::new()).unwrap();
        db.in_transaction(|tx| tx.start_actor_instance(worker)).unwrap();
        db.actor_instance(worker).unwrap().unwrap().id
    };
    // No user key on the session, so this is not the person at the console.
    let caller = KjCaller::new(Invocation::new(root, Some(console), SessionId::new()));
    let retire = ["actor".to_string(), "retire".to_string(), actor.to_hex()];
    for why in ["no dormant actor", "owning root console"] {
        let result = d.dispatch(&retire, &caller).await;
        assert!(!result.is_latch(), "asked to confirm: {result:?}");
        assert!(result.message().contains(why), "{result:?}");
        if why == "no dormant actor" {
            d.kernel_db().lock().suspend_actor(worker, None).unwrap();
        }
    }
}
