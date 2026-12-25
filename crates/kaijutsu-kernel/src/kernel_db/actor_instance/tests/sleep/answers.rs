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
    let id = db.suspend_actor(f.worker, None).unwrap();
    let next = db.resume_actor(id).unwrap().current_context;
    assert_eq!(db.get_context_guardian(next).unwrap(), Some(f.requester));
    let env = db.get_context_env(next).unwrap();
    assert!(env.iter().any(|v| v.key == "FIXTURE_KIND" && v.value == "worker"));
    assert!(!env.iter().any(|v| v.key.starts_with("ROTATED_")));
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
