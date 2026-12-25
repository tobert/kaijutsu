use super::*;

mod routes;
#[cfg(feature = "actor-delivery")]
mod assignments;
#[cfg(feature = "actor-delivery")]
mod notebook;
#[cfg(feature = "actor-delivery")]
mod sleep;

fn console_row(db: &KernelDb) -> ContextRow {
    let (_, console) = db.seed_test_root_console().unwrap();
    db.get_context(console).unwrap().unwrap()
}

fn seed_performed(
    db: &KernelDb,
    ws: WorkspaceId,
    supervisor: &ContextRow,
    performer: PrincipalId,
    label: &str,
) -> ContextId {
    supervisor_ctx_row(db, ws, label, Some(supervisor), Some(performer)).context_id
}

fn start_projection(db: &KernelDb, context: ContextId) {
    db.in_transaction(|tx| tx.start_actor_instance(context)).unwrap();
}

fn membership(db: &KernelDb, context: ContextId) -> Option<(ActorInstanceId, ContextId, i64)> {
    db.actor_instance(context).unwrap().map(|a| (a.id, a.current_context, a.generation))
}

#[test]
fn start_binds_fresh_context_and_leaves_raw_rows_unbound_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel.db");
    let (fresh, raw, before) = {
        let db = KernelDb::open(&path).unwrap();
        let ws = setup_test_db(&db);
        let console = console_row(&db);
        let who = seed_characters(&db, &["coder"])[0];

        let fresh = seed_performed(&db, ws, &console, who, "fresh");
        start_projection(&db, fresh);
        let bound = db.actor_instance(fresh).unwrap().expect("fresh performed context gets an actor instance");
        assert_eq!(bound.current_context, fresh);

        let raw = seed_performed(&db, ws, &console, who, "legacy");
        assert!(db.actor_instance(raw).unwrap().is_none(), "a raw legacy row is never bound automatically");
        (fresh, raw, (bound.id, bound.current_context, bound.generation))
    };

    let reopened = KernelDb::open(&path).unwrap();
    assert_eq!(membership(&reopened, fresh), Some(before), "the binding survives reopen");
    assert!(membership(&reopened, raw).is_none(), "the raw row remains unbound after reopen");
}

#[test]
fn rotation_moves_membership_only_at_commit_and_bumps_generation() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let console = console_row(&db);
    let who = seed_characters(&db, &["coder"])[0];

    let predecessor = seed_performed(&db, ws, &console, who, "pred");
    start_projection(&db, predecessor);
    let before = membership(&db, predecessor).unwrap();

    let successor = seed_performed(&db, ws, &console, who, "succ");
    db.record_rotation_start(predecessor, successor).unwrap();
    assert_eq!(membership(&db, predecessor), Some(before), "predecessor stays current while the rotation is pending");
    assert_eq!(membership(&db, successor), None, "successor is unbound until commit");

    db.commit_rotation(predecessor, successor).unwrap();
    let after = membership(&db, successor).expect("successor takes the identity at commit");
    assert_eq!(after.0, before.0, "the actor instance id is preserved");
    assert_eq!(after.1, successor);
    assert_eq!(after.2, before.2 + 1, "generation increments once");
    assert_eq!(membership(&db, predecessor), None, "predecessor holds no current membership");

    // Rotation gave the successor the old label. Free it before promoting
    // the historical context so the test reaches membership lookup.
    db.update_label(successor, Some("current")).unwrap();
    db.promote_context(predecessor).unwrap();
    assert_eq!(membership(&db, predecessor), None, "promoting the predecessor does not rebind it");
}

#[test]
fn abandoning_a_rotation_keeps_predecessor_bound() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let console = console_row(&db);
    let who = seed_characters(&db, &["coder"])[0];

    let predecessor = seed_performed(&db, ws, &console, who, "pred");
    start_projection(&db, predecessor);
    let before = membership(&db, predecessor).unwrap();

    let successor = seed_performed(&db, ws, &console, who, "succ");
    db.record_rotation_start(predecessor, successor).unwrap();
    db.abandon_rotation(successor).unwrap();

    assert_eq!(membership(&db, predecessor), Some(before), "abandon leaves the predecessor current");
    assert_eq!(membership(&db, successor), None, "abandon leaves the successor unbound");
    assert!(!db.get_context(predecessor).unwrap().unwrap().is_archived(), "abandon leaves the predecessor live");
}

#[test]
fn rotation_with_mismatched_performer_moves_no_identity() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let console = console_row(&db);
    let [who, other] = [seed_characters(&db, &["coder"])[0], seed_characters(&db, &["other"])[0]];

    let predecessor = seed_performed(&db, ws, &console, who, "pred");
    start_projection(&db, predecessor);
    let before = membership(&db, predecessor).unwrap();

    let successor = seed_performed(&db, ws, &console, other, "succ");
    let refused = db
        .record_rotation_start(predecessor, successor)
        .and_then(|_| db.commit_rotation(predecessor, successor).map(|_| ()));
    assert!(refused.is_err(), "a successor of another character cannot take the identity");
    assert_eq!(membership(&db, predecessor), Some(before), "predecessor keeps its membership");
    assert_eq!(membership(&db, successor), None, "successor gains no membership");
    assert!(!db.get_context(predecessor).unwrap().unwrap().is_archived(), "the refusal does not archive the predecessor");
}

#[test]
fn already_bound_successor_or_wrong_pair_does_not_steal_identity() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let console = console_row(&db);
    let who = seed_characters(&db, &["coder"])[0];

    let pred_bound = seed_performed(&db, ws, &console, who, "pred-bound");
    let succ_bound = seed_performed(&db, ws, &console, who, "succ-bound");
    start_projection(&db, pred_bound);
    start_projection(&db, succ_bound);
    let pred_before = membership(&db, pred_bound).unwrap();
    let succ_before = membership(&db, succ_bound).unwrap();
    let refused = db
        .record_rotation_start(pred_bound, succ_bound)
        .and_then(|_| db.commit_rotation(pred_bound, succ_bound).map(|_| ()));
    assert!(refused.is_err(), "an already-bound successor cannot take a second identity");
    assert_eq!(membership(&db, pred_bound), Some(pred_before));
    assert_eq!(membership(&db, succ_bound), Some(succ_before));
    assert!(!db.get_context(pred_bound).unwrap().unwrap().is_archived());

    let predecessor = seed_performed(&db, ws, &console, who, "pred-pair");
    start_projection(&db, predecessor);
    let before = membership(&db, predecessor).unwrap();
    let successor = seed_performed(&db, ws, &console, who, "succ-pair");
    let other = seed_performed(&db, ws, &console, who, "other-pair");
    db.record_rotation_start(predecessor, successor).unwrap();
    assert!(db.commit_rotation(predecessor, other).is_err(), "committing a pair that did not start a rotation is refused");
    assert_eq!(membership(&db, predecessor), Some(before));
    assert_eq!(membership(&db, successor), None);
    assert_eq!(membership(&db, other), None);
    assert!(!db.get_context(predecessor).unwrap().unwrap().is_archived());
}

#[test]
fn fork_gets_independent_actor_instance_only_when_eligible() {
    let mut db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let console = console_row(&db);
    let who = seed_characters(&db, &["coder"])[0];

    let source = seed_performed(&db, ws, &console, who, "source");
    start_projection(&db, source);
    let source_before = membership(&db, source).unwrap();

    let mut child = make_context_row(Some("fork-child"));
    child.forked_from = Some(source);
    db.insert_forked_context(&child, ws, source, None).unwrap();
    let forked = membership(&db, child.context_id).expect("an eligible fork gets its own actor instance");
    assert_eq!(forked.1, child.context_id);
    assert_ne!(forked.0, source_before.0, "the fork does not share its source's identity");
    assert_eq!(membership(&db, source), Some(source_before), "the source keeps its identity");

    let bare = make_context_row(Some("bare"));
    insert_context_with_doc(&db, &bare, ws);
    let mut bare_child = make_context_row(Some("bare-fork"));
    bare_child.forked_from = Some(bare.context_id);
    db.insert_forked_context(&bare_child, ws, bare.context_id, None).unwrap();
    assert!(membership(&db, bare_child.context_id).is_none(), "an ineligible fork stays unbound");
}

#[test]
fn only_ordinary_local_workers_have_addresses() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let console = console_row(&db);
    let who = seed_characters(&db, &["worker"])[0];
    let worker = |name| seed_performed(&db, ws, &console, who, name);
    let client = make_context_row(Some("external"));
    insert_context_with_doc(&db, &client, ws);
    db.write_context_character_client(client.context_id, who, Some(console.context_id)).unwrap();
    let remote = worker("remote");
    db.insert_execution_binding(remote, &crate::execution::Binding {
        provider: "example".into(), workspace: "test".into(), generation: "1".into(), fingerprint: "fixture".into(),
    }).unwrap();
    let shadow = worker("shadow");
    db.mark_shadow(shadow, "judge").unwrap();
    let internal = db.ensure_internal_actor(console.performer.unwrap()).unwrap();
    let private = seed_performed(&db, ws, &console, internal, "internal");
    for id in [console.context_id, client.context_id, remote, shadow, private] {
        start_projection(&db, id);
        assert_eq!(membership(&db, id), None);
    }
    let ordinary = worker("ordinary");
    start_projection(&db, ordinary);
    assert!(membership(&db, ordinary).is_some());
    assert!(db.retire_character(who, now_millis()).unwrap());
    assert_eq!(membership(&db, ordinary), None);
}

#[test]
fn staged_fork_has_an_independent_address_only_once_live() {
    let mut db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let console = console_row(&db);
    let who = seed_characters(&db, &["worker"])[0];
    let parent = seed_performed(&db, ws, &console, who, "parent");
    start_projection(&db, parent);
    let mut fork = make_context_row(Some("staged"));
    fork.context_state = ContextState::Staging;
    fork.forked_from = Some(parent);
    db.insert_forked_context(&fork, ws, parent, None).unwrap();
    assert_eq!(membership(&db, fork.context_id), None);
    db.update_context_state(fork.context_id, ContextState::Live).unwrap();
    let address = membership(&db, fork.context_id).expect("live staged fork gets an address");
    assert_ne!(address.0, membership(&db, parent).unwrap().0);
    assert_eq!(address.2, 1);
}

#[test]
fn a_track_attached_during_rotation_suppresses_projection_not_the_rotation() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let console = console_row(&db);
    let who = seed_characters(&db, &["worker"])[0];
    db.upsert_track(&make_track("timed", 1000)).unwrap();
    for (suffix, attach_to_successor) in [("before", false), ("after", true)] {
        let old = seed_performed(&db, ws, &console, who, &format!("old-{suffix}"));
        let next = seed_performed(&db, ws, &console, who, &format!("next-{suffix}"));
        start_projection(&db, old);
        assert!(membership(&db, old).is_some());
        db.record_rotation_start(old, next).unwrap();
        let attached = if attach_to_successor { next } else { old };
        db.upsert_attachment(&make_attachment("timed", attached)).unwrap();
        assert_eq!(membership(&db, attached), None);
        db.commit_rotation(old, next).expect("a track does not veto a valid handover");
        assert!(db.get_context(old).unwrap().unwrap().is_archived());
        assert_eq!(membership(&db, old), None);
        assert_eq!(membership(&db, next), None, "a handover outside the pilot creates no address");
    }
}
