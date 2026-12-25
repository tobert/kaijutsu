use super::*;
use super::routes::{issuing, rotated, started};
use crate::mcp::{Capability, ContextToolBinding};

fn drift(db: &mut KernelDb, contexts: &[ContextId]) {
    let mut binding = ContextToolBinding::new();
    binding.grant(Capability::Drift);
    for context in contexts {
        db.upsert_context_binding(*context, &binding).unwrap();
    }
}
fn deliver(db: &KernelDb, delivery: &ActorDelivery, seq: u64) -> BlockId {
    let block = BlockId::new(delivery.target_context, delivery.performer, seq);
    db.in_transaction(|tx| tx.record_actor_delivery(delivery, block)).unwrap();
    block
}
fn world(db: &mut KernelDb) -> (WorkspaceId, ContextRow, Vec<PrincipalId>) {
    let ws = setup_test_db(db);
    let console = console_row(db);
    (ws, console, seed_characters(db, &["sender", "worker", "lead", "asker-a", "asker-b", "replacement"]))
}

#[test]
fn durable_assignment_gates_reply_and_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel.db");
    let (sender, worker, worker_performer, requester, assignment) = {
        let mut db = KernelDb::open(&path).unwrap();
        let (ws, console, chars) = world(&mut db);
        let (sender_performer, worker_performer, requester) = (chars[0], chars[1], chars[3]);
        let worker = started(&db, ws, &console, worker_performer, "worker");
        let sender = started(&db, ws, &console, sender_performer, "sender");
        drift(&mut db, &[sender, worker]);
        let inv = issuing(&db, sender, requester);
        let delivery = db.reserve_actor_assignment(&inv, worker, "review").unwrap();
        assert_eq!((delivery.source_context, delivery.target_context, delivery.performer), (sender, worker, sender_performer));
        assert!(delivery.content.contains(&delivery.assignment.to_hex()));
        assert_eq!(db.check_actor_delivery(&delivery).unwrap(), None);
        db.finish_turn(inv.turn.unwrap(), 2000, "end_turn").unwrap();
        (sender, worker, worker_performer, requester, delivery)
    };
    let db = KernelDb::open(&path).unwrap();
    let next_sender = issuing(&db, sender, requester);
    let pending = db.pending_actor_delivery(&next_sender, assignment.id).unwrap().expect("pending assignment survives reopen");
    assert_eq!((pending.id, pending.assignment, pending.target_context), (assignment.id, assignment.assignment, worker));
    let worker_inv = issuing(&db, worker, worker_performer);
    assert!(db.reserve_actor_reply(&worker_inv, Some(assignment.assignment), "result").is_err(), "no reply before delivery");
    assert!(db.check_actor_delivery(&assignment).is_err(), "a new turn must authorize retry after the old one ended");
    let block = deliver(&db, &pending, 1);
    assert_eq!(db.check_actor_delivery(&assignment).unwrap(), Some(block));
    assert!(db.pending_actor_delivery(&next_sender, assignment.id).unwrap().is_none(), "delivered message is not pending");
    let reply = db.reserve_actor_reply(&worker_inv, Some(assignment.assignment), "result").unwrap();
    assert_eq!((reply.assignment, reply.source_context, reply.target_context, reply.performer), (assignment.assignment, worker, sender, worker_performer));
    assert!(reply.content.contains(&reply.assignment.to_hex()));
    drop(db);
    let reopened = KernelDb::open(&path).unwrap();
    assert_eq!(reopened.check_actor_delivery(&assignment).unwrap(), Some(block));
    let next_worker = issuing(&reopened, worker, worker_performer);
    assert_eq!(reopened.pending_actor_delivery(&next_worker, reply.id).unwrap().expect("pending reply survives reopen").target_context, sender);
}

#[test]
fn two_senders_sharing_a_performer_keep_distinct_replies_and_refuse_guesses() {
    let mut db = KernelDb::temporary().unwrap();
    let (ws, console, chars) = world(&mut db);
    let lead = started(&db, ws, &console, chars[2], "lead");
    let lead_row = db.get_context(lead).unwrap().unwrap();
    let worker = started(&db, ws, &lead_row, chars[1], "worker");
    let a = started(&db, ws, &console, chars[0], "sender-a");
    let b = started(&db, ws, &console, chars[0], "sender-b");
    drift(&mut db, &[a, b, worker]);
    assert_eq!(db.supervisor_of(worker).unwrap(), Some(lead), "worker has its own direct supervisor");
    let inv_a = issuing(&db, a, chars[3]);
    let inv_b = issuing(&db, b, chars[4]);
    let assign_a = db.reserve_actor_assignment(&inv_a, worker, "first").unwrap();
    let assign_b = db.reserve_actor_assignment(&inv_b, worker, "second").unwrap();
    assert_ne!(assign_a.assignment, assign_b.assignment);
    deliver(&db, &assign_a, 1);
    deliver(&db, &assign_b, 2);
    let worker_inv = issuing(&db, worker, chars[1]);
    assert!(db.reserve_actor_reply(&worker_inv, None, "result").is_err(), "two open assignments make an unnamed reply ambiguous");
    let sibling = started(&db, ws, &lead_row, chars[1], "worker-sibling");
    drift(&mut db, &[sibling]);
    let sibling_inv = issuing(&db, sibling, chars[1]);
    assert!(db.reserve_actor_reply(&sibling_inv, Some(assign_b.assignment), "wrong").is_err(), "a sibling sharing the worker's performer cannot answer");
    let reply_a = db.reserve_actor_reply(&worker_inv, Some(assign_a.assignment), "result-a").unwrap();
    let reply_b = db.reserve_actor_reply(&worker_inv, Some(assign_b.assignment), "result-b").unwrap();
    assert_eq!((reply_a.source_context, reply_a.target_context), (worker, a));
    assert_eq!((reply_b.source_context, reply_b.target_context), (worker, b));
}

#[test]
fn rotation_and_supervisor_reassignment_never_redirect_reply() {
    let mut db = KernelDb::temporary().unwrap();
    let (ws, console, chars) = world(&mut db);
    let lead = started(&db, ws, &console, chars[2], "lead");
    let lead_row = db.get_context(lead).unwrap().unwrap();
    let worker = started(&db, ws, &lead_row, chars[1], "worker");
    let sender = started(&db, ws, &console, chars[0], "sender");
    let replacement = started(&db, ws, &console, chars[5], "replacement");
    drift(&mut db, &[sender, worker]);
    let inv = issuing(&db, sender, chars[3]);
    let assignment = db.reserve_actor_assignment(&inv, worker, "review").unwrap();
    deliver(&db, &assignment, 1);
    let worker_next = rotated(&db, ws, worker, "worker-next");
    let sender_next = rotated(&db, ws, sender, "sender-next");
    let lead_next = rotated(&db, ws, lead, "lead-next");
    drift(&mut db, &[worker_next, sender_next]);
    db.set_context_supervisor(worker_next, Some(replacement)).unwrap();
    assert_eq!(db.supervisor_of(worker_next).unwrap(), Some(replacement), "worker has a replacement supervisor");
    let worker_inv = issuing(&db, worker_next, chars[1]);
    let reply = db.reserve_actor_reply(&worker_inv, Some(assignment.assignment), "result").unwrap();
    assert_eq!((reply.source_context, reply.target_context, reply.performer), (worker_next, sender_next, chars[1]));
    assert_ne!(reply.target_context, replacement);
    assert_ne!(reply.target_context, lead_next);
    let later = db.reserve_actor_assignment(&issuing(&db, sender_next, chars[3]), worker_next, "follow").unwrap();
    deliver(&db, &later, 2);
    db.archive_context(sender_next).unwrap();
    assert!(db.reserve_actor_reply(&worker_inv, Some(later.assignment), "result").is_err(), "unresolvable reply_to is refused, not redirected");
}

#[test]
fn missing_drift_is_refused_without_granting() {
    let mut db = KernelDb::temporary().unwrap();
    let (ws, console, chars) = world(&mut db);
    let worker = started(&db, ws, &console, chars[1], "worker");
    let sender = started(&db, ws, &console, chars[0], "sender");
    let unbound = started(&db, ws, &console, chars[0], "unbound-sender");
    drift(&mut db, &[sender, worker]);
    assert!(db.reserve_actor_assignment(&issuing(&db, unbound, chars[3]), worker, "review").is_err());
    assert!(db.get_context_binding(unbound).unwrap().is_none_or(|b| !b.allows(&Capability::Drift)), "refusal grants nothing");
    let inv = issuing(&db, sender, chars[3]);
    let assignment = db.reserve_actor_assignment(&inv, worker, "review").unwrap();
    deliver(&db, &assignment, 1);
    db.upsert_context_binding(worker, &ContextToolBinding::new()).unwrap();
    let worker_inv = issuing(&db, worker, chars[1]);
    assert!(db.reserve_actor_reply(&worker_inv, Some(assignment.assignment), "result").is_err());
    assert!(!db.get_context_binding(worker).unwrap().unwrap().allows(&Capability::Drift), "refusal grants nothing");
}

#[test]
fn pending_retry_after_both_rotations_uses_fresh_turn_and_rejects_changed_receipt() {
    let mut db = KernelDb::temporary().unwrap();
    let (ws, console, chars) = world(&mut db);
    let sender = started(&db, ws, &console, chars[0], "sender");
    let worker = started(&db, ws, &console, chars[1], "worker");
    drift(&mut db, &[sender, worker]);
    let old_inv = issuing(&db, sender, chars[3]);
    let assignment = db.reserve_actor_assignment(&old_inv, worker, "review").unwrap();
    let worker_next = rotated(&db, ws, worker, "worker-next");
    let sender_next = rotated(&db, ws, sender, "sender-next");
    drift(&mut db, &[sender_next, worker_next]);
    let fresh = issuing(&db, sender_next, chars[3]);
    let retry = db.pending_actor_delivery(&fresh, assignment.id).unwrap().expect("fresh turn retries pending assignment");
    assert_eq!((retry.source_context, retry.target_context, retry.performer), (sender, worker_next, chars[0]));
    assert_eq!(retry.content, assignment.content);
    assert!(db.pending_actor_delivery(&old_inv, assignment.id).is_err(), "stale invocation is denied");
    assert!(db.check_actor_delivery(&assignment).is_err(), "stale delivery is denied");
    let sibling = started(&db, ws, &console, chars[0], "sender-sibling");
    drift(&mut db, &[sibling]);
    let sibling_inv = issuing(&db, sibling, chars[3]);
    assert!(db.pending_actor_delivery(&sibling_inv, assignment.id).is_err(), "same-character sibling cannot retry");
    let block = deliver(&db, &retry, 1);
    assert_eq!(db.check_actor_delivery(&retry).unwrap(), Some(block));
    assert!(db.pending_actor_delivery(&fresh, assignment.id).unwrap().is_none());
    assert!(db.in_transaction(|tx| tx.record_actor_delivery(&retry, block)).is_err(), "duplicate receipt is rejected");
    let mut changed = retry.clone();
    changed.content.push_str(" changed");
    assert!(db.check_actor_delivery(&changed).is_err(), "changed contents are rejected");
    assert!(db.in_transaction(|tx| tx.record_actor_delivery(&changed, BlockId::new(worker_next, chars[0], 2))).is_err());
}

#[test]
fn failed_reply_keeps_open_and_completion_records_direct_supervisor_once() {
    let mut db = KernelDb::temporary().unwrap();
    let (ws, console, chars) = world(&mut db);
    let lead = started(&db, ws, &console, chars[2], "lead");
    let lead_row = db.get_context(lead).unwrap().unwrap();
    let worker = started(&db, ws, &lead_row, chars[1], "worker");
    let sender = started(&db, ws, &console, chars[0], "sender");
    let replacement = started(&db, ws, &console, chars[5], "replacement");
    drift(&mut db, &[sender, worker]);
    let assignment = db.reserve_actor_assignment(&issuing(&db, sender, chars[3]), worker, "review").unwrap();
    deliver(&db, &assignment, 1);
    let worker_inv = issuing(&db, worker, chars[1]);
    assert_eq!(db.actor_assignments(&worker_inv).unwrap()[0].state, "open");
    let sibling = started(&db, ws, &lead_row, chars[1], "worker-sibling");
    drift(&mut db, &[sibling]);
    let sibling_inv = issuing(&db, sibling, chars[1]);
    assert!(db.reserve_actor_reply(&sibling_inv, Some(assignment.assignment), "wrong").is_err());
    assert_eq!(db.actor_assignments(&worker_inv).unwrap()[0].state, "open", "failed reply leaves assignment open");
    db.set_context_supervisor(worker, Some(replacement)).unwrap();
    let reply = db.reserve_actor_reply(&worker_inv, Some(assignment.assignment), "result").unwrap();
    deliver(&db, &reply, 2);
    let worker_list = db.actor_assignments(&worker_inv).unwrap();
    assert_eq!(worker_list.len(), 1);
    assert_eq!((worker_list[0].id, worker_list[0].state.as_str()), (assignment.assignment, "complete"));
    assert_eq!((worker_list[0].goal_id, worker_list[0].result_id), (assignment.id, Some(reply.id)));
    assert_eq!(worker_list[0].supervisor, Some(replacement), "completion captures the direct supervisor");
    let replacement_next = rotated(&db, ws, replacement, "replacement-next");
    let replacement_inv = issuing(&db, replacement_next, chars[5]);
    let supervised = db.actor_assignments(&replacement_inv).unwrap();
    assert_eq!(supervised.len(), 1, "rotated supervisor sees the receipt once");
    assert_eq!((supervised[0].id, supervised[0].result_id, supervised[0].state.as_str()), (assignment.assignment, Some(reply.id), "complete"));
    assert_eq!(supervised[0].supervisor, Some(replacement));
    assert!(db.actor_assignments(&sibling_inv).unwrap().is_empty(), "no sibling access");
}

#[test]
fn excluded_targets_are_refused_without_mutation_or_fallthrough() {
    let mut db = KernelDb::temporary().unwrap();
    let (ws, console, chars) = world(&mut db);
    let sender = started(&db, ws, &console, chars[0], "sender");
    let root = started(&db, ws, &console, console.performer.unwrap(), "root-worker");
    let legacy = seed_performed(&db, ws, &console, chars[1], "legacy");
    let held = started(&db, ws, &console, chars[1], "model-console");
    db.set_character_console_ctx(console.performer.unwrap(), Some(held)).unwrap();
    assert!(db.context_facts(held).unwrap().is_console && db.actor_instance(held).unwrap().is_some());
    drift(&mut db, &[sender]);
    assert!(db.actor_instance(root).unwrap().is_none());
    assert!(db.actor_instance(legacy).unwrap().is_none());
    let inv = issuing(&db, sender, chars[3]);
    let before = db.conn.total_changes();
    for target in [console.context_id, root, legacy, held] {
        assert!(db.reserve_actor_assignment(&inv, target, "review").is_err(), "excluded target is refused");
    }
    assert_eq!(db.conn.total_changes(), before, "refused targets do not mutate the database");
    assert!(db.actor_assignments(&inv).unwrap().is_empty(), "no fallthrough assignment is created");
}
