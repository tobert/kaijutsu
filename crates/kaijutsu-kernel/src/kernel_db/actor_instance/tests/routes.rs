use super::*;
use crate::invocation::Invocation;
use kaijutsu_types::SessionId;

pub(super) fn started(db: &KernelDb, ws: WorkspaceId, parent: &ContextRow, performer: PrincipalId, label: &str) -> ContextId {
    let context = seed_performed(db, ws, parent, performer, label);
    start_projection(db, context);
    context
}

pub(super) fn rotated(db: &KernelDb, ws: WorkspaceId, from: ContextId, label: &str) -> ContextId {
    let row = db.get_context(from).unwrap().unwrap();
    let parent = db.get_context(row.supervisor_ctx.unwrap()).unwrap().unwrap();
    let next = seed_performed(db, ws, &parent, row.performer.unwrap(), label);
    db.record_rotation_start(from, next).unwrap();
    db.commit_rotation(from, next).unwrap();
    next
}

pub(super) fn issuing(db: &KernelDb, sender: ContextId, requester: PrincipalId) -> Invocation {
    let performer = db.context_holder(sender).unwrap().unwrap();
    let epoch = db.begin_continuation(sender, 1).unwrap().epoch;
    let start = TurnStart { performer, role: crate::model_resolution::MODEL.into(), ..turn_start(sender) };
    db.begin_turn(&start).unwrap();
    let mut inv = Invocation::new(requester, Some(sender), SessionId::new()).with_actor(performer, None);
    inv.bind_turn(start.turn_id, Some(epoch));
    inv
}

#[test]
fn two_requests_follow_their_own_senders_and_the_workers_current_supervisor() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let console = console_row(&db);
    let chars = seed_characters(&db, &["sender", "worker", "lead", "first", "second"]);
    let lead = started(&db, ws, &console, chars[2], "lead");
    let parent = db.get_context(lead).unwrap().unwrap();
    let worker = started(&db, ws, &parent, chars[1], "worker");
    let a = started(&db, ws, &console, chars[0], "sender-a");
    let b = started(&db, ws, &console, chars[0], "sender-b");
    let first = issuing(&db, a, chars[3]);
    let second = issuing(&db, b, chars[4]);
    let changes = db.conn.total_changes();
    let request_a = db.preview_actor_request(&first, worker).unwrap().expect("first bound request");
    let request_b = db.preview_actor_request(&second, worker).unwrap().expect("second bound request");
    let before_a = db.actor_request_routes(&request_a).unwrap();
    let before_b = db.actor_request_routes(&request_b).unwrap();
    assert_eq!(db.conn.total_changes(), changes, "preview and lookup must not write");
    assert_ne!(before_a.id, before_b.id);
    assert_eq!((before_a.requester, before_b.requester), (chars[3], chars[4]));
    assert_eq!(before_a.reply_to, db.actor_instance(a).unwrap());
    assert_eq!(before_b.reply_to, db.actor_instance(b).unwrap());
    assert_ne!(before_a.reply_to.unwrap().id, before_b.reply_to.unwrap().id);
    assert_eq!(before_a.worker.unwrap().current_context, worker);
    assert_eq!(before_a.worker, before_b.worker);
    assert_eq!(before_a.supervisor.unwrap().current_context, lead);
    assert_eq!(before_a.supervisor, before_b.supervisor);
    for inv in [first, second] {
        db.finish_turn(inv.turn.unwrap(), 2000, "end_turn").unwrap();
    }

    let next_worker = rotated(&db, ws, worker, "worker-next");
    let next_a = rotated(&db, ws, a, "a-next");
    let next_b = rotated(&db, ws, b, "b-next");
    let next_lead = rotated(&db, ws, lead, "lead-next");
    let requests = [(&request_a, before_a, next_a), (&request_b, before_b, next_b)];
    for (request, before, reply) in requests {
        let after = db.actor_request_routes(request).unwrap();
        assert_eq!((after.id, after.requester), (before.id, before.requester));
        for (old, new, expected) in [
            (before.reply_to, after.reply_to, reply), (before.worker, after.worker, next_worker),
            (before.supervisor, after.supervisor, next_lead),
        ] {
            let current = new.expect("the address must still resolve after committed rotation");
            assert_eq!(current.id, old.unwrap().id);
            assert_eq!(current.current_context, expected);
        }
    }
    let replacement = started(&db, ws, &console, chars[2], "other-lead");
    db.set_context_supervisor(next_worker, Some(replacement)).unwrap();
    for (request, before, reply) in requests {
        let moved = db.actor_request_routes(request).unwrap();
        assert_eq!((moved.id, moved.requester), (before.id, before.requester));
        assert_eq!(moved.reply_to.unwrap().current_context, reply);
        assert_eq!(moved.worker.unwrap().current_context, next_worker);
        assert_eq!(moved.supervisor.unwrap().current_context, replacement);
        assert_ne!(moved.supervisor.unwrap().id, before.supervisor.unwrap().id);
    }

    db.upsert_track(&make_track("timed", 1000)).unwrap();
    db.upsert_attachment(&make_attachment("timed", next_a)).unwrap();
    db.archive_context(next_b).unwrap();
    for request in [&request_a, &request_b] {
        let unavailable = db.actor_request_routes(request).unwrap();
        assert_eq!(unavailable.reply_to, None, "a historical context is not a fallback");
        assert_eq!(unavailable.supervisor.unwrap().current_context, replacement);
    }
    db.retire_character(chars[1], now_millis()).unwrap();
    let retired = db.actor_request_routes(&request_a).unwrap();
    assert_eq!((retired.worker, retired.supervisor), (None, None));
}

#[test]
fn a_missing_destination_does_not_redirect_or_hide_the_other_route() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let console = console_row(&db);
    let chars = seed_characters(&db, &["sender", "worker", "lead", "caller"]);
    let lead = started(&db, ws, &console, chars[2], "lead");
    let parent = db.get_context(lead).unwrap().unwrap();
    let worker = started(&db, ws, &parent, chars[1], "worker");
    let sender = started(&db, ws, &console, chars[0], "sender");
    let inv = issuing(&db, sender, chars[3]);
    let request = db.preview_actor_request(&inv, worker).unwrap().unwrap();
    db.set_context_supervisor(worker, Some(console.context_id)).unwrap();
    let root = db.actor_request_routes(&request).unwrap();
    assert_eq!(root.supervisor, None, "a console has no projected actor");
    assert_eq!(root.reply_to.unwrap().current_context, sender);
    db.set_context_supervisor(worker, Some(lead)).unwrap();
    db.finish_turn(inv.turn.unwrap(), 2000, "end_turn").unwrap();
    db.archive_context(sender).unwrap();
    let other = started(&db, ws, &console, chars[0], "sender");
    assert!(membership(&db, other).is_some());
    let gone = db.actor_request_routes(&request).unwrap();
    assert_eq!(gone.reply_to, None, "neither the new label holder nor the supervisor can receive the reply");
    assert_eq!(gone.supervisor.unwrap().current_context, lead);
    assert_eq!(gone.worker.unwrap().current_context, worker);
    assert!(db.retire_character(chars[1], now_millis()).unwrap());
    let retired = db.actor_request_routes(&request).unwrap();
    assert_eq!((retired.worker, retired.supervisor), (None, None));
}

#[test]
fn only_an_open_model_turn_can_preview_a_request() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let console = console_row(&db);
    let chars = seed_characters(&db, &["sender", "worker", "caller"]);
    let sender = started(&db, ws, &console, chars[0], "sender");
    let sibling = started(&db, ws, &console, chars[0], "sibling");
    let worker = started(&db, ws, &console, chars[1], "worker");
    let inv = issuing(&db, sender, chars[2]);
    let valid = |inv: &Invocation| db.preview_actor_request(inv, worker).unwrap().is_some();
    assert!(valid(&inv));
    let preview = || {
        let request = db.preview_actor_request(&inv, worker).unwrap().unwrap();
        db.actor_request_routes(&request).unwrap().id
    };
    assert_ne!(preview(), preview(), "one turn can issue distinct requests to the same worker");
    assert!(db.preview_actor_request(&inv, console.context_id).unwrap().is_none());
    assert!(!valid(&Invocation { principal_id: chars[0], ..inv.clone() }));
    assert!(!valid(&Invocation { context_id: Some(sibling), ..inv.clone() }));
    let mut missing = inv.clone();
    missing.bind_turn(TurnId::new(), inv.issuing_epoch());
    assert!(!valid(&missing), "a matching epoch does not prove a recorded turn");
    let mut foreign = issuing(&db, sibling, chars[2]);
    foreign.bind_turn(inv.turn.unwrap(), foreign.issuing_epoch());
    assert!(!valid(&foreign), "the other actor shares a performer, not a turn");
    let mut wrong_actor = inv.clone().with_actor(chars[1], None);
    wrong_actor.bind_turn(inv.turn.unwrap(), inv.issuing_epoch());
    assert!(!valid(&wrong_actor));
    db.begin_continuation(sender, 2).unwrap();
    assert!(!valid(&inv), "a newer epoch superseded the issuing epoch");
    let stopped = issuing(&db, sender, chars[2]);
    db.record_continuation_interrupt(sender, chars[2], 3).unwrap();
    assert!(!valid(&stopped), "an interrupted epoch can still be unsigned");
    let closed = issuing(&db, sender, chars[2]);
    assert!(valid(&closed), "a new turn in a fresh epoch clears the old interrupt");
    db.sign_off_continuation(sender, 4).unwrap();
    assert!(!valid(&closed));
    let ended = issuing(&db, sender, chars[2]);
    assert!(valid(&ended), "signoff on an earlier epoch does not close the next one");
    db.finish_turn(ended.turn.unwrap(), 2000, "end_turn").unwrap();
    assert!(!valid(&ended), "a copied invocation cannot start new work after its turn");
    assert!(!valid(&issuing(&db, sender, PrincipalId::system())), "a kernel wake is not a character request");
    let retired = issuing(&db, sender, chars[2]);
    assert!(db.retire_character(chars[2], now_millis()).unwrap());
    assert!(!valid(&retired));
}
