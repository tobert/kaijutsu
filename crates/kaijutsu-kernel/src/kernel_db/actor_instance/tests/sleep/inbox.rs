//! Dormant inbox queueing and atomic wake delivery, including distinct actors
//! sharing one performer principal.

use super::*;
use crate::flows::FlowBus;
use std::sync::Arc;

#[test]
fn two_same_performer_actors_deliver_atomically_on_wake_with_distinct_cursors() {
    let dir = tempfile::tempdir().unwrap();
    let db_arc = Arc::new(parking_lot::Mutex::new(
        KernelDb::open(dir.path().join("kernel.db")).unwrap(),
    ));
    let (ws, worker_id, previous, sender_performer, sender_a, sender_b, letters) = {
        let mut db = db_arc.lock();
        let f = fixture(&mut db);
        let sender_performer = db.context_holder(f.sender).unwrap().unwrap();
        let sender_b = started(&db, f.ws, &f.console, sender_performer, "sender-b");
        db.upsert_context_binding(sender_b, &f.drift).unwrap();
        let worker_id = db.suspend_actor(f.worker, Some("handoff")).unwrap();
        let inv_a = issuing(&db, f.sender, f.requester);
        let inv_b = issuing(&db, sender_b, f.requester);
        let stmt_a = format!("kj drift push '{}' --assign --reply-to . 'goal a'", worker_id.to_hex());
        let stmt_b = format!("kj drift push '{}' --assign --reply-to . 'goal b'", worker_id.to_hex());
        let (req_a, msg_a) = db.queue_actor_assignment(&inv_a, worker_id, f.worker, "goal a", &stmt_a).unwrap();
        let (req_b, msg_b) = db.queue_actor_assignment(&inv_b, worker_id, f.worker, "goal b", &stmt_b).unwrap();
        assert_ne!(req_a, req_b);
        assert_ne!(msg_a, msg_b);
        let letters = db.actor_inbox(worker_id).unwrap();
        assert_eq!(letters.len(), 2);
        (f.ws, worker_id, f.worker, sender_performer, f.sender, sender_b, letters)
    };

    let bus = Arc::new(FlowBus::new(64));
    let store = crate::block_store::BlockStore::with_db_and_flows(
        db_arc.clone(),
        ws,
        PrincipalId::system(),
        bus,
    );
    let next = ContextId::new();
    store
        .create_document(next, crate::block_store::DocumentKind::Conversation, None)
        .unwrap();
    let entries: Vec<_> = letters.iter().cloned().map(|l| (l, None)).collect();
    let woke = store
        .commit_actor_wake(
            next,
            &entries,
            |db, write_ops| db.resume_actor_into(worker_id, previous, next, write_ops),
            |tx, receipts| tx.accept_actor_inbox(worker_id, next, &letters, receipts, |_, _| Ok(())),
        )
        .unwrap();
    assert_eq!(woke.current_context, next);

    // Both letters delivered with distinct monotonic cursors; inbox is drained.
    let db = db_arc.lock();
    assert!(db.actor_inbox(worker_id).unwrap().is_empty());
    let deliveries = db.drift_deliveries_after(next, sender_performer, 0).unwrap();
    assert_eq!(deliveries.len(), 2);
    assert!(deliveries[1].0 > deliveries[0].0, "distinct same-performer cursors: {deliveries:?}");
    let head_after_wake = deliveries[1].0;
    drop(db);

    // A later ordinary drift from the same performer receives a strictly larger cursor.
    let later = store
        .insert_delivered_drift_as(
            next,
            store.last_block_id(next).as_ref(),
            "later drift",
            sender_a,
            None,
            kaijutsu_types::DriftKind::Push,
            sender_performer,
        )
        .unwrap();
    let after = db_arc.lock().drift_deliveries_after(next, sender_performer, head_after_wake).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].1, later);
    assert!(after[0].0 > head_after_wake);

    // Duplicate block delivery fails loudly.
    assert!(db_arc.lock().record_drift_delivery(later, after[0].0).is_err());
    let _ = sender_b;
}

#[test]
fn revoked_sender_grant_rolls_back_wake_and_leaves_inbox_and_checkpoint_intact() {
    let dir = tempfile::tempdir().unwrap();
    let db_arc = Arc::new(parking_lot::Mutex::new(
        KernelDb::open(dir.path().join("kernel.db")).unwrap(),
    ));
    let (ws, worker_id, previous, letters) = {
        let mut db = db_arc.lock();
        let f = fixture(&mut db);
        let worker_id = db.suspend_actor(f.worker, None).unwrap();
        let inv = issuing(&db, f.sender, f.requester);
        let stmt = format!("kj drift push '{}' --assign --reply-to . 'goal'", worker_id.to_hex());
        db.queue_actor_assignment(&inv, worker_id, f.worker, "goal", &stmt).unwrap();
        // Revoke sender's Drift grant before wake.
        db.upsert_context_binding(f.sender, &ContextToolBinding::new()).unwrap();
        let letters = db.actor_inbox(worker_id).unwrap();
        (f.ws, worker_id, f.worker, letters)
    };

    let bus = Arc::new(FlowBus::new(64));
    let store = crate::block_store::BlockStore::with_db_and_flows(
        db_arc.clone(),
        ws,
        PrincipalId::system(),
        bus,
    );
    let next = ContextId::new();
    store
        .create_document(next, crate::block_store::DocumentKind::Conversation, None)
        .unwrap();
    let entries: Vec<_> = letters.iter().cloned().map(|l| (l, None)).collect();
    let err = store
        .commit_actor_wake(
            next,
            &entries,
            |db, write_ops| db.resume_actor_into(worker_id, previous, next, write_ops),
            |tx, receipts| tx.accept_actor_inbox(worker_id, next, &letters, receipts, |_, _| Ok(())),
        )
        .unwrap_err();
    assert!(err.to_string().contains("drift authority"), "{err}");

    let db = db_arc.lock();
    assert!(db.actor_by_id(worker_id).unwrap().is_none(), "lease rolled back");
    assert_eq!(db.actor_checkpoint(worker_id).unwrap().previous, previous);
    assert_eq!(db.actor_inbox(worker_id).unwrap().len(), 1, "letter stays queued");
}
