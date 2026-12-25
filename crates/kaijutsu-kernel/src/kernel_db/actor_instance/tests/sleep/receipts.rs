//! Tracked background checks survive suspension and are readable by the
//! actor's successor context, never by another issuer.

use super::*;
use std::sync::Arc;
use parking_lot::Mutex;
use crate::invocation::Invocation;
use crate::shell_operations::ShellOperationRegistry;
use kaijutsu_types::shell_envelope::{ShellEnvelope, ShellStatus};

struct Rig {
    db: Arc<Mutex<KernelDb>>,
    ops: ShellOperationRegistry,
    f: Fixture,
}

fn rig() -> Rig {
    let db = Arc::new(Mutex::new(KernelDb::temporary().unwrap()));
    let ops = ShellOperationRegistry::new(db.clone()).unwrap();
    let f = {
        let mut guard = db.lock();
        fixture(&mut guard)
    };
    Rig { db, ops, f }
}

fn issuing_in(rig: &Rig, context: ContextId, requester: PrincipalId) -> Invocation {
    let db = rig.db.lock();
    issuing(&db, context, requester)
}

fn register_op(
    rig: &Rig, context: ContextId, principal: PrincipalId, actor: PrincipalId,
    seq: u64, epoch: Option<i64>,
) -> String {
    let command = BlockId::new(context, actor, seq);
    let output = BlockId::new(context, actor, seq + 1);
    rig.ops.register(context, principal, actor, command, output, "check", epoch).unwrap().operation_id
}

fn operation(rig: &Rig, inv: &Invocation, seq: u64, epoch: Option<i64>) -> String {
    register_op(rig, inv.context_id.unwrap(), inv.principal_id, inv.actor_id, seq, epoch)
}

fn finish_turn(rig: &Rig, inv: &Invocation) {
    rig.db.lock().finish_turn(inv.turn.unwrap(), 2_000, "end_turn").unwrap();
}

fn attach_job(rig: &Rig, op: &str) {
    rig.db.lock().conn_for_ledger().execute(
        "UPDATE shell_operations SET job_id = 'job-1' WHERE operation_id = ?1",
        rusqlite::params![op],
    ).unwrap();
}

fn settle(rig: &Rig, op: &str, stdout: &str) {
    let mut envelope = ShellEnvelope::new(ShellStatus::Done);
    envelope.stdout = stdout.to_string();
    envelope.exit_code = Some(0);
    rig.ops.complete(op, envelope).unwrap();
}

fn denied_home(result: KernelDbResult<Option<ContextId>>) {
    assert!(result.is_err(), "a tracked check must reject a wrong issuer: {result:?}");
}

#[test]
fn tracked_check_sleeps_and_its_successor_reads_it_without_rerun() {
    let rig = rig();
    let f = &rig.f;
    let inv = issuing_in(&rig, f.worker, f.requester);
    let op = operation(&rig, &inv, 1, inv.issuing_epoch());
    rig.db.lock().track_actor_check(&inv, &op).unwrap();
    attach_job(&rig, &op);
    let performer = rig.db.lock().context_holder(f.worker).unwrap().unwrap();
    finish_turn(&rig, &inv);

    let actor = rig.db.lock().suspend_actor(f.worker, None).unwrap();
    settle(&rig, &op, "checked");
    let resumed = rig.db.lock().resume_actor(actor).unwrap();
    let fresh = issuing_in(&rig, resumed.current_context, f.requester);
    {
        let db = rig.db.lock();
        assert_eq!(db.actor_check_home(&fresh, &op).unwrap(), Some(f.worker));
        assert_eq!(db.actor_check_index(actor).unwrap(), vec![op.clone()]);
        denied_home(db.actor_check_home(&inv, &op));
        let lead = db.get_context(f.lead).unwrap().unwrap();
        let sibling = started(&db, f.ws, &lead, performer, "sibling");
        let sibling_inv = issuing(&db, sibling, f.requester);
        denied_home(db.actor_check_home(&sibling_inv, &op));
        let other_perf = seed_characters(&db, &["other"])[0];
        let other = started(&db, f.ws, &f.console, other_perf, "other");
        let other_inv = issuing(&db, other, f.requester);
        denied_home(db.actor_check_home(&other_inv, &op));
        assert!(db.track_actor_check(&other_inv, &op).is_err(), "another performer cannot claim the check");
        assert_eq!(db.actor_check_home(&fresh, "unknown-operation").unwrap(), None);
        let count: i64 = db.conn.query_row("SELECT count(*) FROM shell_operations", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 1, "reading the check never reruns it");
    }
    let state = rig.ops.get(&op, f.worker).unwrap().unwrap();
    assert!(state.completed_at.is_some());
    assert_eq!(state.envelope.as_ref().unwrap().stdout, "checked");
}

#[test]
fn pending_tracked_check_requires_attached_job_and_blocks_retirement() {
    let rig = rig();
    let f = &rig.f;
    let inv = issuing_in(&rig, f.worker, f.requester);
    let op = operation(&rig, &inv, 1, inv.issuing_epoch());
    rig.db.lock().track_actor_check(&inv, &op).unwrap();
    finish_turn(&rig, &inv);
    assert!(rig.db.lock().suspend_actor(f.worker, None).is_err(), "pending check without a job blocks suspension");
    attach_job(&rig, &op);
    let actor = rig.db.lock().suspend_actor(f.worker, None).unwrap();
    assert!(rig.db.lock().retire_actor(actor).is_err(), "pending check blocks retirement");
    settle(&rig, &op, "done");
    assert!(rig.db.lock().actor_check_index(actor).unwrap().contains(&op));
    rig.db.lock().retire_actor(actor).unwrap();
}

#[test]
fn untracked_pending_check_blocks_suspend_until_settled() {
    let rig = rig();
    let f = &rig.f;
    let inv = issuing_in(&rig, f.worker, f.requester);
    let op = operation(&rig, &inv, 1, inv.issuing_epoch());
    attach_job(&rig, &op);
    finish_turn(&rig, &inv);
    assert!(rig.db.lock().suspend_actor(f.worker, None).is_err(), "untracked pending check blocks suspension");
    settle(&rig, &op, "done");
    assert!(rig.db.lock().suspend_actor(f.worker, None).is_ok(), "settled check no longer blocks");
}

#[test]
fn track_rejects_mismatched_metadata_asks_and_stale_issuers() {
    let rig = rig();
    let f = &rig.f;
    let inv = issuing_in(&rig, f.worker, f.requester);
    let epoch = inv.issuing_epoch();
    let other = {
        let db = rig.db.lock();
        seed_characters(&db, &["other"])[0]
    };
    let valid = operation(&rig, &inv, 60, epoch);
    let asked = operation(&rig, &inv, 50, epoch);
    rig.db.lock().conn_for_ledger().execute(
        "UPDATE shell_operations SET ask_id = 'ask-stub' WHERE operation_id = ?1",
        rusqlite::params![asked],
    ).unwrap();
    let bad = [
        operation(&rig, &inv, 10, Some(99)),
        register_op(&rig, f.worker, inv.principal_id, other, 20, epoch),
        register_op(&rig, f.worker, other, inv.actor_id, 30, epoch),
        register_op(&rig, f.sender, inv.principal_id, inv.actor_id, 40, epoch),
    ];
    {
        let db = rig.db.lock();
        for (label, id) in [("ask", asked), ("epoch", bad[0].clone()), ("actor", bad[1].clone()),
            ("principal", bad[2].clone()), ("context", bad[3].clone())] {
            assert!(db.track_actor_check(&inv, &id).is_err(), "{label} mismatch must refuse tracking");
        }
        assert!(db.track_actor_check(&inv, "unknown-operation").is_err());
        assert_eq!(db.actor_check_home(&inv, "unknown-operation").unwrap(), None);
        let actor = membership(&db, f.worker).unwrap().0;
        assert!(db.actor_check_index(actor).unwrap().is_empty());
        for forged in [
            Invocation { principal_id: other, ..inv.clone() },
            Invocation { actor_id: other, ..inv.clone() },
            Invocation { context_id: Some(f.sender), ..inv.clone() },
        ] {
            assert!(db.track_actor_check(&forged, &valid).is_err(), "forged issuer must be refused");
        }
        db.track_actor_check(&inv, &valid).unwrap();
    }
    finish_turn(&rig, &inv);
    assert!(rig.db.lock().track_actor_check(&inv, &valid).is_err(), "stale issuer cannot track");
}
