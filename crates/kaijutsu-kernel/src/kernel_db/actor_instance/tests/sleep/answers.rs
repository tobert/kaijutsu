use super::*;
use approval_ledger::decide::{DecideInput, decide};
use approval_ledger::types::{NewAsk, Origin};

#[test]
fn the_supervisor_can_sleep_without_becoming_the_approval_destination() {
    let mut db = KernelDb::temporary().unwrap();
    let f = fixture(&mut db);
    let performer = db.context_holder(f.worker).unwrap().unwrap();
    let child = db.suspend_actor(f.worker, None).unwrap();
    let lead = db.suspend_actor(f.lead, None).unwrap();
    let awake = db.resume_actor(child).unwrap();
    assert_eq!(db.supervisor_of(awake.current_context).unwrap(), Some(f.lead));
    assert!(db.actor_by_id(lead).unwrap().is_none());
    let review = db.route_review(ReviewQuery::ask(awake.current_context, performer)).unwrap();
    assert_eq!(review.reviewer(), f.console.performer.unwrap());
    let supervisor = db.resume_actor(lead).unwrap();
    assert_eq!(db.supervisor_of(awake.current_context).unwrap(), Some(supervisor.current_context));
    let review = db.route_review(ReviewQuery::ask(awake.current_context, performer)).unwrap();
    assert_eq!(review.reviewer(), db.context_holder(supervisor.current_context).unwrap().unwrap());
}

#[test]
fn dormant_review_skips_only_checked_generations_and_tracks_the_live_chain() {
    let mut db = KernelDb::temporary().unwrap();
    let f = fixture(&mut db);
    let performer = db.context_holder(f.worker).unwrap().unwrap();
    let lead = db.context_holder(f.lead).unwrap().unwrap();
    db.set_context_supervisor(f.lead, Some(f.sender)).unwrap();
    let sleeping = db.suspend_actor(f.lead, None).unwrap();
    let next = rotated(&db, f.ws, f.sender, "sender-next");
    // Only the new sender's chain leads to this reviewer.
    let other = started(&db, f.ws, &f.console, f.requester, "above");
    db.set_context_supervisor(next, Some(other)).unwrap();
    let query = ReviewQuery::ask(f.worker, performer);
    let sender = db.context_holder(next).unwrap().unwrap();
    assert_eq!(db.route_review(query.above(lead)).unwrap().reviewer(), sender);
    assert_eq!(db.route_review(query.above(sender)).unwrap().reviewer(), f.requester);
    assert!(db.route_review(query.above(PrincipalId::new())).is_err());
    let child = db.suspend_actor(f.worker, None).unwrap();
    assert!(db.retire_actor(sleeping).is_err(), "dormant children still count");
    assert!(db.retire_character(lead, now_millis()).unwrap());
    assert!(db.resume_actor(child).is_err(), "never route around a retired principal");
    assert!(db.route_review(query).is_err());
}

#[test]
fn a_dormant_edge_follows_lineage_changes_but_never_rewrites_history() {
    let mut db = KernelDb::temporary().unwrap();
    let f = fixture(&mut db);
    db.set_context_supervisor(f.lead, Some(f.sender)).unwrap();
    let lead = db.suspend_actor(f.lead, None).unwrap();
    let next = rotated(&db, f.ws, f.sender, "sender-next");
    db.update_character_root(f.requester, true).unwrap();
    let new_root = supervisor_ctx_row(&db, f.ws, "other-console", None, Some(f.requester));
    db.set_context_supervisor(next, Some(new_root.context_id)).unwrap();
    assert_eq!(db.supervisor_of(f.lead).unwrap(), Some(f.sender));
    assert_eq!(db.lineage_top(f.lead).unwrap(), (new_root.context_id, Some(f.requester)));
    assert_eq!(db.live_lineage_root(f.worker).unwrap(), Some(f.requester));
    let resumed = db.resume_actor(lead).unwrap();
    assert_eq!(db.supervisor_of(resumed.current_context).unwrap(), Some(next));
    assert_eq!(db.live_lineage_root(f.worker).unwrap(), Some(f.requester));
    assert_eq!(db.lineage_top(f.lead).unwrap().0, f.console.context_id);
}

#[test]
fn cold_wake_keeps_the_context_guardian_and_drops_rotation_markers() {
    let mut db = KernelDb::temporary().unwrap();
    let f = fixture(&mut db);
    db.set_context_guardian(f.worker, Some(f.requester)).unwrap();
    db.set_context_env(f.worker, "ROTATED_FROM", &f.sender.to_hex()).unwrap();
    db.set_context_env(f.worker, "ROTATED_HANDOFF", "1").unwrap();
    db.set_context_env(f.worker, "FIXTURE_KIND", "worker").unwrap();
    db.conn_for_test_mut()
        .execute(
            "INSERT INTO context_env (context_id, key, value) VALUES (?1, 'KJ_TURN', 'stale-turn')",
            rusqlite::params![f.worker.as_bytes().as_slice()],
        )
        .unwrap();
    let id = db.suspend_actor(f.worker, None).unwrap();
    let next = db.resume_actor(id).unwrap().current_context;
    assert_eq!(db.get_context_guardian(next).unwrap(), Some(f.requester));
    let env = db.get_context_env(next).unwrap();
    assert!(env.iter().any(|v| v.key == "FIXTURE_KIND" && v.value == "worker"));
    assert!(!env.iter().any(|v| v.key.starts_with("ROTATED_")));
    assert!(!env.iter().any(|v| v.key == "KJ_TURN"), "legacy KJ_TURN must not copy on wake: {env:?}");
    assert!(
        db.get_context_env(f.worker).unwrap().iter().any(|v| v.key == "KJ_TURN" && v.value == "stale-turn"),
        "legacy KJ_TURN stays stored on the dormant source"
    );
}

fn admit_sleep_project(db: &mut KernelDb, f: &Fixture) {
    let root = f.console.performer.unwrap();
    let worker = db.context_holder(f.worker).unwrap().unwrap();
    let lead = db.context_holder(f.lead).unwrap().unwrap();
    assert_eq!(db.lineage_root(f.worker).unwrap(), root);
    let project = db.get_or_create_builtin_workspace("project-wake", "Wake project", root).unwrap();
    let grant = uuid::Uuid::new_v4();
    let sql = db.conn_for_test_mut();
    sql.execute("INSERT INTO workspace_projects (workspace_id, revision) VALUES (?1, 1)",
        [project.as_bytes().as_slice()]).unwrap();
    sql.execute("INSERT INTO workspace_project_use (workspace_id, lineage_root, performer, operations, grant_id)
        VALUES (?1, ?2, ?3, 0, ?4)", rusqlite::params![project.as_bytes().as_slice(), root.as_bytes().as_slice(),
        worker.as_bytes().as_slice(), grant.as_bytes().as_slice()]).unwrap();
    sql.execute("INSERT INTO context_project
        (context_id, workspace_id, admitted_revision, admitted_grant_id, admitted_lineage_root, admitted_by, defaults_json)
        VALUES (?1, ?2, 1, ?3, ?4, ?5, '{\"MODE\":\"original\"}')", rusqlite::params![f.worker.as_bytes().as_slice(),
        project.as_bytes().as_slice(), grant.as_bytes().as_slice(), root.as_bytes().as_slice(), lead.as_bytes().as_slice()]).unwrap();
    let access = db.project_access(f.worker).unwrap().expect("fixture admission must resolve");
    assert_eq!((access.workspace_id, access.grant_id, access.operations), (project, grant, 0));
    assert!(access.pinned_export.is_none());
}

#[test]
fn cold_wake_inherits_the_project_admission_from_the_archived_source() {
    let mut db = KernelDb::temporary().unwrap();
    let f = fixture(&mut db);
    admit_sleep_project(&mut db, &f);
    let before = db.project_access(f.worker).unwrap().unwrap();
    let actor = db.suspend_actor(f.worker, None).unwrap();
    assert!(db.get_context(f.worker).unwrap().unwrap().is_archived());
    assert!(db.project_access(f.worker).is_err(), "the archived source is not itself authorized to use the project");

    let awake = db.resume_actor(actor).unwrap();
    let next = awake.current_context;
    assert_ne!(next, f.worker);
    assert_eq!(db.project_access(next).unwrap(), Some(before), "the new context must have a live project admission");
    assert!(db.execution_binding(next).unwrap().is_none());
    assert!(db.execution_rel_cwd(next).unwrap().is_none());
    assert!(db.require_local_execution(next).is_err(), "board membership must not become a shell grant");
    assert_eq!(db.project_defaults(next).unwrap().get("MODE").map(String::as_str), Some("original"));
    assert!(db.get_context(f.worker).unwrap().unwrap().is_archived());
}

#[test]
fn cold_wake_after_project_revocation_leaves_the_checkpoint_dormant() {
    let mut db = KernelDb::temporary().unwrap();
    let f = fixture(&mut db);
    admit_sleep_project(&mut db, &f);
    let worker = db.context_holder(f.worker).unwrap().unwrap();
    let actor = db.suspend_actor(f.worker, None).unwrap();
    assert_eq!(db.conn_for_test_mut().execute("DELETE FROM workspace_project_use WHERE performer = ?1",
        [worker.as_bytes().as_slice()]).unwrap(), 1);

    let next = ContextId::new();
    let result = db.resume_actor_into(actor, f.worker, next, |_| Ok(()));
    assert!(result.is_err(), "revoked membership must refuse wake, not create a local context");
    assert!(db.actor_by_id(actor).unwrap().is_none());
    assert_eq!(db.actor_checkpoint(actor).unwrap().previous, f.worker);
    assert!(db.get_context(f.worker).unwrap().unwrap().is_archived());
    assert!(db.get_context(next).unwrap().is_none(), "no successor row may survive refusal");
    assert!(db.execution_binding(next).unwrap().is_none());
}

#[test]
fn cold_wake_refuses_an_unsupported_legacy_execution_binding() {
    let mut db = KernelDb::temporary().unwrap();
    let f = fixture(&mut db);
    let actor = db.suspend_actor(f.worker, None).unwrap();
    // A persisted checkpoint may carry a binding even though today's sleep refuses one.
    db.insert_execution_binding(f.worker, &crate::execution::Binding {
        provider: "fixture-key".into(), fingerprint: "fixture-key".into(),
        workspace: "src".into(), generation: "g1".into(),
    }).unwrap();
    let next = ContextId::new();
    assert!(db.resume_actor_into(actor, f.worker, next, |_| Ok(())).is_err(),
        "wake must not drop an unsupported execution binding and resume locally");
    assert!(db.get_context(next).unwrap().is_none());
    assert_eq!(db.actor_checkpoint(actor).unwrap().previous, f.worker);
}

#[test]
fn an_answer_stays_with_the_issuing_context_until_redeemed() {
    for allow in [false, true] {
        let mut db = KernelDb::temporary().unwrap();
        let f = fixture(&mut db);
        let performer = db.context_holder(f.worker).unwrap().unwrap();
        let reviewer = db.context_holder(f.lead).unwrap().unwrap();
        let ask = db.create_approval_ask(&NewAsk {
            context_id: f.worker.as_bytes().to_vec(), actor_id: performer.as_bytes().to_vec(),
            reviewer_id: reviewer.as_bytes().to_vec(), principal_id: f.requester.as_bytes().to_vec(),
            origin: Origin::KjVerb, instance: None, tool: None, hook_id: None,
            description: "actor checkpoint test".into(), statements: vec![], authorized_label: None,
            rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
            exec_source: None, exec_stdin: None, continuation_epoch: None, env: vec![],
        }, false).unwrap();
        assert!(db.suspend_actor(f.worker, None).unwrap_err().to_string().contains(&ask));
        decide(db.conn_for_ledger(), &ask, DecideInput { allow, ..Default::default() }).unwrap();
        assert!(db.undelivered_answers().unwrap().iter().any(|a| a.request_id == ask));
        assert!(db.suspend_actor(f.worker, None).unwrap_err().to_string().contains(&ask));
        assert!(db.actor_instance(f.worker).unwrap().is_some());
        db.redeem_ask(&ask).unwrap();
        db.suspend_actor(f.worker, None).unwrap();
    }
}
