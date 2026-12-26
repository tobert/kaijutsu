use super::*;

/// Insert `row` answering to the kernel's root console, as every live
/// context but a root console does.
fn insert_actor_with_doc(db: &KernelDb, row: &ContextRow, ws_id: WorkspaceId) {
    insert_context_with_doc(db, row, ws_id);
    let (_, console) = db.seed_test_root_console().unwrap();
    db.set_context_supervisor(row.context_id, Some(console)).unwrap();
}

#[test]
fn conclude_context_sets_state_timestamp_and_is_idempotent() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let row = make_context_row(Some("worky"));
    let cid = row.context_id;
    insert_context_with_doc(&db, &row, ws_id);

    // Fresh context: open (no concluded_at, Live).
    let loaded = db.get_context(cid).unwrap().unwrap();
    assert_eq!(loaded.concluded_at, None);
    assert_eq!(loaded.context_state, ContextState::Live);

    // First conclude: newly concluded → true, stamps state + timestamp.
    assert!(db.conclude_context(cid).unwrap());
    let loaded = db.get_context(cid).unwrap().unwrap();
    assert_eq!(loaded.context_state, ContextState::Concluded);
    let stamp = loaded.concluded_at.expect("concluded_at set");
    assert!(stamp > 0);

    // Idempotent: re-conclude → false, original timestamp preserved.
    assert!(!db.conclude_context(cid).unwrap());
    let loaded = db.get_context(cid).unwrap().unwrap();
    assert_eq!(loaded.concluded_at, Some(stamp));

    // Concluded is NOT archived — still visible to list_active_contexts.
    let active = db.list_active_contexts().unwrap();
    assert_eq!(active.len(), 1, "concluded context stays active (not hidden)");
}

#[test]
fn conclude_context_rejects_archived() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let row = make_context_row(Some("gone"));
    let cid = row.context_id;
    insert_context_with_doc(&db, &row, ws_id);

    assert!(db.archive_context(cid).unwrap());
    // Archived contexts can't be concluded (guard in the UPDATE).
    assert!(!db.conclude_context(cid).unwrap());
}

#[test]
fn unpinning_or_archiving_does_not_renumber_other_pins() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let [a, b, c] = ["first", "second", "third"].map(|label| {
        let row = make_context_row(Some(label));
        insert_context_with_doc(&db, &row, ws);
        db.promote_context(row.context_id).unwrap();
        row.context_id
    });
    let slot = |id| db.get_context(id).unwrap().unwrap().pinned_slot;
    assert_eq!([slot(a), slot(b), slot(c)], [Some(0), Some(1), Some(2)]);
    db.demote_context(a).unwrap();
    db.archive_context(b).unwrap();
    assert_eq!([slot(a), slot(b), slot(c)], [None, None, Some(2)]);
    assert_eq!(db.promote_context(c).unwrap(), PromoteOutcome::AlreadyPromoted);
    db.promote_context(a).unwrap();
    assert_eq!([slot(a), slot(c)], [Some(0), Some(2)]);
}

#[test]
fn moving_a_pin_releases_the_source_and_displaces_only_the_destination() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let [a, b] = ["first", "second"].map(|label| {
        let row = make_context_row(Some(label));
        insert_context_with_doc(&db, &row, ws);
        row.context_id
    });
    let row = |id| db.get_context(id).unwrap().unwrap();
    db.promote_context_to_slot(a, Some(0)).unwrap();
    db.promote_context_to_slot(b, Some(9)).unwrap();
    let original = row(a).promoted_at;
    let moved = db.promote_context_to_slot(a, Some(9)).unwrap();
    assert_eq!(moved, Promotion { outcome: PromoteOutcome::Promoted, slot: 9, displaced: Some(b) });
    assert_eq!((row(a).promoted_at, row(a).pinned_slot), (original, Some(9)));
    assert_eq!((row(b).promoted_at, row(b).pinned_slot, row(b).demoted_at), (None, None, None));
    assert_eq!(db.promote_context_to_slot(a, Some(9)).unwrap().outcome, PromoteOutcome::AlreadyPromoted);
    assert!(matches!(db.promote_context_to_slot(a, Some(10)), Err(KernelDbError::Validation(_))));
    assert_eq!(row(a).pinned_slot, Some(9));
    db.promote_context(b).unwrap();
    assert_eq!(row(b).pinned_slot, Some(0));
}

#[test]
fn resurrection_and_displacement_commit_or_roll_back_together() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let old = make_context_row(Some("shared"));
    insert_actor_with_doc(&db, &old, ws);
    let old = old.context_id;
    db.archive_context(old).unwrap();
    let replacement = make_context_row(Some("shared"));
    insert_actor_with_doc(&db, &replacement, ws);
    let live = replacement.context_id;
    db.promote_context_to_slot(live, Some(7)).unwrap();

    // The archived label is in use. The second write fails after the unpin.
    db.in_transaction(|db| {
        assert!(db.promote_context_to_slot(old, Some(7)).is_err());
        Ok(())
    }).unwrap();
    assert!(db.get_context(old).unwrap().unwrap().is_archived());
    assert_eq!(db.pinned_context(7).unwrap(), Some(live));
    assert!(db.get_context(live).unwrap().unwrap().promoted_at.is_some());

    db.update_label(live, Some("replacement")).unwrap();
    let restored = db.promote_context_to_slot(old, Some(7)).unwrap();
    assert_eq!(restored.outcome, PromoteOutcome::Resurrected { concluded: false });
    assert_eq!(restored.displaced, Some(live));
    assert_eq!(db.pinned_context(7).unwrap(), Some(old));
    assert!(db.get_context(live).unwrap().unwrap().promoted_at.is_none());
}

#[test]
fn promote_context_stamps_and_is_append_stable() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let row = make_context_row(Some("candidate"));
    let cid = row.context_id;
    insert_context_with_doc(&db, &row, ws_id);

    let loaded = db.get_context(cid).unwrap().unwrap();
    assert_eq!(loaded.promoted_at, None);

    assert_eq!(
        db.promote_context(cid).unwrap(),
        PromoteOutcome::Promoted,
        "first promote is new"
    );
    let loaded = db.get_context(cid).unwrap().unwrap();
    let stamp = loaded.promoted_at.expect("promoted_at set");
    assert!(stamp > 0);

    // Re-promote: no-op, original timestamp preserved (append-stable).
    assert_eq!(
        db.promote_context(cid).unwrap(),
        PromoteOutcome::AlreadyPromoted,
        "re-promote is a no-op"
    );
    let loaded = db.get_context(cid).unwrap().unwrap();
    assert_eq!(loaded.promoted_at, Some(stamp));
}

#[test]
fn promote_clears_demoted_and_demote_clears_promoted() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let row = make_context_row(Some("seesaw"));
    let cid = row.context_id;
    insert_context_with_doc(&db, &row, ws_id);

    // Promote → demoted_at stays clear.
    assert_eq!(db.promote_context(cid).unwrap(), PromoteOutcome::Promoted);
    let loaded = db.get_context(cid).unwrap().unwrap();
    assert!(loaded.promoted_at.is_some());
    assert_eq!(loaded.demoted_at, None);

    // Demote a promoted context: one step in from ring 0 → unpromoted,
    // NOT straight to demoted (each demote call is one step outward).
    assert_eq!(
        db.demote_context(cid).unwrap(),
        DemoteOutcome::Unpromoted
    );
    let loaded = db.get_context(cid).unwrap().unwrap();
    assert_eq!(loaded.promoted_at, None);
    assert_eq!(loaded.demoted_at, None);

    // Demote again from neutral → demoted.
    assert_eq!(db.demote_context(cid).unwrap(), DemoteOutcome::Demoted);
    let loaded = db.get_context(cid).unwrap().unwrap();
    assert!(loaded.demoted_at.is_some());

    // Promote a demoted context → clears demoted_at.
    assert_eq!(db.promote_context(cid).unwrap(), PromoteOutcome::Promoted);
    let loaded = db.get_context(cid).unwrap().unwrap();
    assert!(loaded.promoted_at.is_some());
    assert_eq!(loaded.demoted_at, None);
}

#[test]
fn demote_ladder_ends_archived() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let row = make_context_row(Some("ladder"));
    let cid = row.context_id;
    insert_context_with_doc(&db, &row, ws_id);

    assert_eq!(db.promote_context(cid).unwrap(), PromoteOutcome::Promoted);

    // promoted → unpromoted (back to automatic placement)
    assert_eq!(db.demote_context(cid).unwrap(), DemoteOutcome::Unpromoted);
    // neither → demoted
    assert_eq!(db.demote_context(cid).unwrap(), DemoteOutcome::Demoted);
    // already demoted → archived (one step further outward)
    assert_eq!(db.demote_context(cid).unwrap(), DemoteOutcome::Archived);

    let loaded = db.get_context(cid).unwrap().unwrap();
    assert!(loaded.archived_at.is_some());

    // Further demote on an archived context is a loud error, not a
    // silent no-op — nothing further out to step to.
    let err = db.demote_context(cid).unwrap_err();
    assert!(matches!(err, KernelDbError::Validation(_)));
}

#[test]
fn conclude_context_clears_promoted_seat() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let row = make_context_row(Some("mux-exit"));
    let cid = row.context_id;
    insert_context_with_doc(&db, &row, ws_id);

    assert_eq!(db.promote_context(cid).unwrap(), PromoteOutcome::Promoted);
    assert!(db.conclude_context(cid).unwrap());

    let loaded = db.get_context(cid).unwrap().unwrap();
    assert_eq!(loaded.promoted_at, None, "conclude gives up the ring-0 seat");
    assert_eq!(loaded.pinned_slot, None);
}

#[test]
fn archive_context_clears_promoted_and_demoted() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let row = make_context_row(Some("archived-seat"));
    let cid = row.context_id;
    insert_context_with_doc(&db, &row, ws_id);

    assert_eq!(db.promote_context(cid).unwrap(), PromoteOutcome::Promoted);
    assert!(db.archive_context(cid).unwrap());

    let loaded = db.get_context(cid).unwrap().unwrap();
    assert_eq!(loaded.promoted_at, None);
    assert_eq!(loaded.demoted_at, None);
}

#[test]
fn set_context_paused_roundtrip() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let row = make_context_row(Some("pausable"));
    let cid = row.context_id;
    insert_context_with_doc(&db, &row, ws_id);

    let loaded = db.get_context(cid).unwrap().unwrap();
    assert_eq!(loaded.paused_at, None);

    db.set_context_paused(cid, true).unwrap();
    let loaded = db.get_context(cid).unwrap().unwrap();
    assert!(loaded.paused_at.is_some());

    db.set_context_paused(cid, false).unwrap();
    let loaded = db.get_context(cid).unwrap().unwrap();
    assert_eq!(loaded.paused_at, None);
}

#[test]
fn legacy_promotions_count_toward_capacity_and_require_explicit_displacement() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let mut legacy = make_context_row(Some("legacy"));
    legacy.promoted_at = Some(10);
    insert_context_with_doc(&db, &legacy, ws);
    for slot in 1..ACTIVE_RING_CAPACITY as u8 {
        let mut row = make_context_row(None);
        row.promoted_at = Some(20);
        row.pinned_slot = Some(slot);
        insert_context_with_doc(&db, &row, ws);
    }
    let next = make_context_row(Some("next"));
    insert_context_with_doc(&db, &next, ws);
    let err = db.promote_context(next.context_id).unwrap_err();
    assert!(matches!(err, KernelDbError::Validation(msg) if msg.contains("active ring full")));
    assert!(db.get_context(next.context_id).unwrap().unwrap().promoted_at.is_none());
    assert_eq!(db.pinned_context(0).unwrap(), Some(legacy.context_id));
    let moved = db.promote_context_to_slot(next.context_id, Some(0)).unwrap();
    assert_eq!(moved.displaced, Some(legacy.context_id));
    assert!(db.get_context(legacy.context_id).unwrap().unwrap().promoted_at.is_none());
}

#[test]
fn legacy_promotions_keep_their_order_when_the_later_one_is_pinned_first() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let [later, earlier] = [20, 10].map(|stamp| {
        let mut row = make_context_row(None);
        row.promoted_at = Some(stamp);
        insert_context_with_doc(&db, &row, ws);
        row.context_id
    });
    assert_eq!(db.promote_context_to_slot(later, None).unwrap().slot, 1);
    assert_eq!(db.promote_context_to_slot(earlier, None).unwrap().slot, 0);
    assert_eq!(db.get_context(later).unwrap().unwrap().promoted_at, Some(20));
}

#[test]
fn active_ring_cap_refuses_an_eleventh_seat_until_a_demote() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);

    let mut ids = Vec::new();
    for i in 0..ACTIVE_RING_CAPACITY {
        let row = make_context_row(Some(&format!("seat-{i}")));
        let cid = row.context_id;
        insert_context_with_doc(&db, &row, ws_id);
        assert_eq!(
            db.promote_context(cid).unwrap(),
            PromoteOutcome::Promoted,
            "seat {i} should promote"
        );
        ids.push(cid);
    }

    // 11th promote: ring full, fails loudly.
    let eleventh = make_context_row(Some("overflow"));
    let eleventh_id = eleventh.context_id;
    insert_context_with_doc(&db, &eleventh, ws_id);
    let err = db.promote_context(eleventh_id).unwrap_err();
    assert!(matches!(err, KernelDbError::Validation(_)), "err: {err:?}");

    // Demote one seat, freeing capacity for the 11th.
    assert_eq!(
        db.demote_context(ids[0]).unwrap(),
        DemoteOutcome::Unpromoted
    );
    assert_eq!(
        db.promote_context(eleventh_id).unwrap(),
        PromoteOutcome::Promoted,
        "11th promote should now succeed"
    );
}

#[test]
fn promote_resurrects_an_archived_context() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let row = make_context_row(Some("lazarus"));
    let cid = row.context_id;
    insert_actor_with_doc(&db, &row, ws_id);

    assert!(db.archive_context(cid).unwrap());

    // Promote is the resurrection door: unarchives + seats in one act.
    assert_eq!(
        db.promote_context(cid).unwrap(),
        PromoteOutcome::Resurrected { concluded: false }
    );
    let loaded = db.get_context(cid).unwrap().unwrap();
    assert_eq!(loaded.archived_at, None, "resurrection clears archived_at");
    assert!(loaded.promoted_at.is_some(), "resurrection takes a seat");
    assert_eq!(loaded.demoted_at, None);

    // Back among the living: visible to list_active_contexts again.
    let active = db.list_active_contexts().unwrap();
    assert!(active.iter().any(|c| c.context_id == cid));
}

#[test]
fn promote_resurrects_a_concluded_context_without_unconcluding() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let row = make_context_row(Some("done-but-back"));
    let cid = row.context_id;
    insert_actor_with_doc(&db, &row, ws_id);

    assert!(db.conclude_context(cid).unwrap());
    let concluded_stamp = db.get_context(cid).unwrap().unwrap().concluded_at.unwrap();
    assert!(db.archive_context(cid).unwrap());

    // Placement is orthogonal to conclusion: "concluded but seated for
    // review" is a legit state — resurrection must NOT clear concluded_at.
    assert_eq!(
        db.promote_context(cid).unwrap(),
        PromoteOutcome::Resurrected { concluded: true }
    );
    let loaded = db.get_context(cid).unwrap().unwrap();
    assert_eq!(loaded.archived_at, None);
    assert_eq!(loaded.concluded_at, Some(concluded_stamp));
    assert!(loaded.promoted_at.is_some());
}

#[test]
fn ring_full_resurrection_errors_and_stays_archived() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);

    for i in 0..ACTIVE_RING_CAPACITY {
        let row = make_context_row(Some(&format!("full-seat-{i}")));
        let cid = row.context_id;
        insert_context_with_doc(&db, &row, ws_id);
        assert_eq!(db.promote_context(cid).unwrap(), PromoteOutcome::Promoted);
    }

    let buried = make_context_row(Some("stays-buried"));
    let buried_id = buried.context_id;
    insert_context_with_doc(&db, &buried, ws_id);
    assert!(db.archive_context(buried_id).unwrap());

    // Resurrection needs a free seat exactly like any promote: full ring
    // → the same loud error, and NO partial write — the context stays
    // archived.
    let err = db.promote_context(buried_id).unwrap_err();
    assert!(matches!(err, KernelDbError::Validation(_)), "err: {err:?}");
    let loaded = db.get_context(buried_id).unwrap().unwrap();
    assert!(loaded.archived_at.is_some(), "failed resurrection must not unarchive");
    assert_eq!(loaded.promoted_at, None);
}

#[test]
fn resurrection_stamps_a_fresh_promoted_at() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let row = make_context_row(Some("stale-seat"));
    let cid = row.context_id;
    insert_actor_with_doc(&db, &row, ws_id);

    // Defensive shape `archive_context` can't produce (it clears
    // promoted_at): an archived row still carrying an old seat stamp.
    // Resurrection must stamp FRESH — the old seat was surrendered at
    // archive time; a stale stamp would jump the append order.
    let stale_stamp: i64 = 12_345;
    db.conn
        .execute(
            "UPDATE contexts SET archived_at = ?1, promoted_at = ?2 WHERE context_id = ?3",
            params![99_999_i64, stale_stamp, blob_param(cid.as_bytes())],
        )
        .unwrap();

    assert_eq!(
        db.promote_context(cid).unwrap(),
        PromoteOutcome::Resurrected { concluded: false }
    );
    let loaded = db.get_context(cid).unwrap().unwrap();
    let fresh = loaded.promoted_at.expect("seated");
    assert!(
        fresh > stale_stamp,
        "resurrection must restamp promoted_at fresh (got {fresh}, stale was {stale_stamp})"
    );
}

/// The ladder checks `demoted_at` FIRST, so a corrupt both-stamps row
/// (a shape the kernel's mutual-exclusion writes can't produce) agrees
/// with the app layout's demoted-wins rule: one demote archives it,
/// instead of no-op-looping through unpromote while the stale demoted
/// stamp keeps it visually in ring 3.
#[test]
fn demote_on_a_corrupt_both_stamps_row_archives() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let row = make_context_row(Some("both-stamps"));
    let cid = row.context_id;
    insert_context_with_doc(&db, &row, ws_id);

    db.conn
        .execute(
            "UPDATE contexts SET promoted_at = ?1, demoted_at = ?2 WHERE context_id = ?3",
            params![1_000_i64, 2_000_i64, blob_param(cid.as_bytes())],
        )
        .unwrap();

    assert_eq!(db.demote_context(cid).unwrap(), DemoteOutcome::Archived);
    let loaded = db.get_context(cid).unwrap().unwrap();
    assert!(loaded.archived_at.is_some());
}

#[test]
fn set_context_paused_rejects_archived_and_unknown() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let row = make_context_row(Some("buried-napper"));
    let cid = row.context_id;
    insert_context_with_doc(&db, &row, ws_id);
    assert!(db.archive_context(cid).unwrap());

    // Archived: loud Validation, symmetric with demote's guard.
    let err = db.set_context_paused(cid, true).unwrap_err();
    assert!(matches!(err, KernelDbError::Validation(_)), "err: {err:?}");

    // Unknown: still NotFound, not conflated with the archived case.
    let err = db.set_context_paused(ContextId::new(), true).unwrap_err();
    assert!(matches!(err, KernelDbError::NotFound(_)), "err: {err:?}");
}

/// `paused_at` is orthogonal to ring placement and lifecycle: promote,
/// demote, and conclude must all leave it alone.
#[test]
fn paused_at_survives_promote_demote_conclude() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let row = make_context_row(Some("sleeper"));
    let cid = row.context_id;
    insert_context_with_doc(&db, &row, ws_id);

    db.set_context_paused(cid, true).unwrap();
    let stamp = db.get_context(cid).unwrap().unwrap().paused_at.unwrap();

    assert_eq!(db.promote_context(cid).unwrap(), PromoteOutcome::Promoted);
    assert_eq!(db.get_context(cid).unwrap().unwrap().paused_at, Some(stamp));

    assert_eq!(db.demote_context(cid).unwrap(), DemoteOutcome::Unpromoted);
    assert_eq!(db.get_context(cid).unwrap().unwrap().paused_at, Some(stamp));

    assert!(db.conclude_context(cid).unwrap());
    assert_eq!(db.get_context(cid).unwrap().unwrap().paused_at, Some(stamp));
}

/// Conclude clears the ring-0 seat but deliberately preserves
/// `demoted_at`: explicit demotion is sticky through conclusion, so a
/// concluded-then-demoted (or demoted-then-concluded) context stays in
/// the demoted ring instead of floating back to the auto pool.
#[test]
fn conclude_preserves_demoted_at() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let row = make_context_row(Some("demoted-then-done"));
    let cid = row.context_id;
    insert_context_with_doc(&db, &row, ws_id);

    assert_eq!(db.demote_context(cid).unwrap(), DemoteOutcome::Demoted);
    let stamp = db.get_context(cid).unwrap().unwrap().demoted_at.unwrap();

    assert!(db.conclude_context(cid).unwrap());
    let loaded = db.get_context(cid).unwrap().unwrap();
    assert_eq!(
        loaded.demoted_at,
        Some(stamp),
        "conclude must not clear demoted_at — explicit demotion is sticky"
    );
}

#[test]
fn archiving_sets_the_state_as_well_as_the_timestamp() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let row = make_context_row(Some("to-archive"));
    insert_context_with_doc(&db, &row, ws_id);

    assert!(db.archive_context(row.context_id).unwrap());

    let loaded = db.get_context(row.context_id).unwrap().unwrap();
    assert_eq!(loaded.context_state, ContextState::Archived);
    assert!(loaded.archived_at.is_some());
    assert!(loaded.is_archived());
}

/// Resurrection derives the restored state from the timestamps that
/// survived the archive, rather than remembering one.
#[test]
fn resurrecting_restores_live_or_concluded_from_the_timestamps() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);

    let plain = make_context_row(Some("plain"));
    insert_actor_with_doc(&db, &plain, ws_id);
    db.archive_context(plain.context_id).unwrap();
    db.promote_context(plain.context_id).unwrap();
    let loaded = db.get_context(plain.context_id).unwrap().unwrap();
    assert_eq!(loaded.context_state, ContextState::Live);
    assert!(loaded.archived_at.is_none());
    assert!(!loaded.is_archived());

    let done = make_context_row(Some("done"));
    insert_actor_with_doc(&db, &done, ws_id);
    db.conclude_context(done.context_id).unwrap();
    db.archive_context(done.context_id).unwrap();
    assert_eq!(
        db.get_context(done.context_id).unwrap().unwrap().context_state,
        ContextState::Archived,
        "archiving a concluded context reads as archived — the outer state wins"
    );
    db.promote_context(done.context_id).unwrap();
    let loaded = db.get_context(done.context_id).unwrap().unwrap();
    assert_eq!(
        loaded.context_state,
        ContextState::Concluded,
        "concluded_at survived the archive, so the restored state is concluded"
    );
}

/// An archived context with no supervisor stays archived: promoting it would make
/// a live context that answers to no one. A root console resurrects.
#[test]
fn promoting_an_archived_context_with_no_supervisor_refuses() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let (_, console) = db.seed_test_root_console().unwrap();
    let bare = make_context_row(Some("bare"));
    insert_context_with_doc(&db, &bare, ws_id);
    db.archive_context(bare.context_id).unwrap();

    let error = db.promote_context(bare.context_id).unwrap_err().to_string();
    assert!(error.contains("has no supervisor"), "{error}");
    assert!(db.get_context(bare.context_id).unwrap().unwrap().is_archived(), "it stays archived");

    // A root console whose `root_ctx` was cleared, as retirement clears it,
    // is no root console once archived, so it too has no supervisor to come
    // back under.
    let (amy, _) = db.seed_test_root_console().unwrap();
    db.set_character_root_ctx(amy, None).unwrap();
    db.archive_context(console).unwrap();
    let error = db.promote_context(console).unwrap_err().to_string();
    assert!(error.contains("has no supervisor"), "{error}");
}

/// No archive path archives a root console: `archive_context` and the
/// demote ladder's last step refuse it inside the write, naming `kj context
/// rotate`, and the console stays live with its `root_ctx`. Falsified by
/// dropping the root console check from `archive_one_context`.
#[test]
fn archiving_a_root_console_refuses_inside_the_write() {
    let db = KernelDb::temporary().unwrap();
    setup_test_db(&db);
    let (amy, console) = db.seed_test_root_console().unwrap();
    let error = db.archive_context(console).unwrap_err().to_string();
    assert!(error.contains("root console") && error.contains("kj context rotate"), "{error}");
    assert_eq!(db.get_character(amy).unwrap().unwrap().root_ctx, Some(console), "the refusal keeps root_ctx");
    assert!(!db.get_context(console).unwrap().unwrap().is_archived());

    assert_eq!(db.demote_context(console).unwrap(), DemoteOutcome::Demoted);
    let error = db.demote_context(console).unwrap_err().to_string();
    assert!(error.contains("root console"), "the demote ladder refuses too: {error}");
    let row = db.get_context(console).unwrap().unwrap();
    assert!(!row.is_archived() && row.demoted_at.is_some(), "the refused step changes nothing");
    assert_eq!(db.get_character(amy).unwrap().unwrap().root_ctx, Some(console));
}

/// The demote write takes the step its caller decided. A step decided as a
/// demote does not archive a context another demote reached first, and a
/// step decided as the archive does not demote a context that was not
/// demoted. Falsified by deciding the step from the row alone.
#[test]
fn a_demote_refuses_a_step_that_changed_after_its_caller_decided_it() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let row = make_context_row(Some("raced"));
    let cid = row.context_id;
    insert_actor_with_doc(&db, &row, ws_id);

    let error = db.demote_context_with_shadows(cid, true, None).unwrap_err().to_string();
    assert!(error.contains("kj context demote"), "{error}");
    assert_eq!(db.get_context(cid).unwrap().unwrap().demoted_at, None, "a stale archive decision demotes nothing");

    assert_eq!(db.demote_context(cid).unwrap(), DemoteOutcome::Demoted);
    let error = db.demote_context_with_shadows(cid, false, None).unwrap_err().to_string();
    assert!(error.contains("kj context demote") && error.contains("--confirm"), "{error}");
    assert!(!db.get_context(cid).unwrap().unwrap().is_archived(), "a stale demote decision archives nothing");

    let (outcome, _) = db.demote_context_with_shadows(cid, true, None).unwrap();
    assert_eq!(outcome, DemoteOutcome::Archived);
}

/// An MCP hub with a live session refuses its archive inside the write,
/// naming the session, so a session made after a verb's check is not left
/// without its hub. Once the session is archived, the hub archives and its
/// pointer clears. Falsified by dropping the hub check from
/// `archive_one_context`.
#[test]
fn archiving_a_hub_with_a_live_session_refuses_inside_the_write() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let (amy, _) = db.seed_test_root_console().unwrap();
    let hub = make_context_row(Some("mcp/amy"));
    insert_actor_with_doc(&db, &hub, ws_id);
    db.set_character_mcp_hub_ctx(amy, Some(hub.context_id)).unwrap();
    let mut session = make_context_row(Some("session"));
    session.forked_from = Some(hub.context_id);
    insert_actor_with_doc(&db, &session, ws_id);

    let error = db.archive_context(hub.context_id).unwrap_err().to_string();
    assert!(error.contains("MCP hub") && error.contains("session"), "{error}");
    assert!(!db.get_context(hub.context_id).unwrap().unwrap().is_archived());
    assert_eq!(db.get_character(amy).unwrap().unwrap().mcp_hub_ctx, Some(hub.context_id));

    assert!(db.archive_context(session.context_id).unwrap());
    assert!(db.archive_context(hub.context_id).unwrap());
    assert_eq!(db.get_character(amy).unwrap().unwrap().mcp_hub_ctx, None, "the archive clears the pointer");
}

/// A person, `amy`, with a root console and a console `con` performed by a
/// model character, and a second live person, `bob`.
fn console_fixture(db: &KernelDb, ws_id: WorkspaceId) -> (PrincipalId, ContextId, PrincipalId) {
    let (amy, root) = db.seed_test_root_console().unwrap();
    let banto = PrincipalId::new();
    let bob = PrincipalId::new();
    for (principal_id, name, root) in [(banto, "banto", false), (bob, "bob", true)] {
        db.insert_character(&CharacterRow { rc_dir: Some(name.into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id, name: name.into(), created_at: 0, retired_at: None,
            handoff_ctx: None, root_ctx: None, root,
        }).unwrap();
    }
    let con = make_context_row(Some("con"));
    insert_context_with_doc(db, &con, ws_id);
    db.write_context_character(con.context_id, banto, Some(root), None).unwrap();
    db.set_character_console_ctx(amy, Some(con.context_id)).unwrap();
    (amy, con.context_id, bob)
}

/// The console-owner rule holds inside the archive write: a caller who is
/// not the console's person cannot archive it, even when the console
/// pointer was set after the verb checked; the person can. Falsified by
/// dropping the owner check from `archive_context_writes`.
#[test]
fn archiving_a_console_checks_its_person_inside_the_write() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let (amy, con, bob) = console_fixture(&db, ws_id);

    let error = db.archive_with_shadows_by(con, Some(bob)).unwrap_err().to_string();
    assert!(error.contains("con") && error.contains("console") && error.contains("only"), "{error}");
    assert!(!db.get_context(con).unwrap().unwrap().is_archived(), "the refused write archives nothing");
    assert_eq!(db.get_character(amy).unwrap().unwrap().console_ctx, Some(con));

    assert!(db.archive_with_shadows_by(con, Some(amy)).unwrap().context);
    assert_eq!(db.get_character(amy).unwrap().unwrap().console_ctx, None);
}

/// Once the console's person is no longer a live root, the write lets any
/// live person archive it and still refuses a caller who is not one.
/// Falsified by checking the owner alone.
#[test]
fn a_console_whose_person_is_retired_is_archived_by_a_person_only() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let (amy, con, bob) = console_fixture(&db, ws_id);
    db.retire_character(amy, 1).unwrap();
    let model = PrincipalId::new();

    let error = db.archive_with_shadows_by(con, Some(model)).unwrap_err().to_string();
    assert!(error.contains("live person"), "{error}");
    assert!(!db.get_context(con).unwrap().unwrap().is_archived());
    assert!(db.archive_with_shadows_by(con, Some(bob)).unwrap().context);
}

/// The demote ladder's archive step checks the console's person inside
/// the write too. Falsified by archiving there without the caller.
#[test]
fn a_demote_that_archives_a_console_checks_its_person_inside_the_write() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let (amy, con, bob) = console_fixture(&db, ws_id);
    assert_eq!(db.demote_context(con).unwrap(), DemoteOutcome::Demoted);

    let error = db.demote_context_with_shadows(con, true, Some(bob)).unwrap_err().to_string();
    assert!(error.contains("console"), "{error}");
    assert!(!db.get_context(con).unwrap().unwrap().is_archived());
    let (outcome, _) = db.demote_context_with_shadows(con, true, Some(amy)).unwrap();
    assert_eq!(outcome, DemoteOutcome::Archived);
}

#[test]
fn only_a_committed_rotation_retires_the_predecessors_continuation() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let old = make_context_row(Some("old"));
    insert_actor_with_doc(&db, &old, ws);
    db.promote_context_to_slot(old.context_id, Some(7)).unwrap();
    let epoch = db.begin_continuation(old.context_id, 100).unwrap().epoch;
    db.record_continuation_request(old.context_id, epoch, 200).unwrap();
    db.record_continuation_yield(old.context_id, epoch, 300).unwrap();
    let next = make_context_row(Some("next"));
    insert_actor_with_doc(&db, &next, ws);
    let next_epoch = db.begin_continuation(next.context_id, 400).unwrap().epoch;
    db.commit_rotation(old.context_id, next.context_id).unwrap();
    assert_eq!(db.pinned_context(7).unwrap(), Some(next.context_id));
    assert_eq!(db.get_context(old.context_id).unwrap().unwrap().pinned_slot, None);
    assert_eq!(db.continuation_epoch(old.context_id).unwrap(), None);
    assert_eq!(db.continuation_epoch(next.context_id).unwrap(), Some(next_epoch));
}

/// A rotation whose successor was archived after it was created refuses
/// inside the write, before any pointer moves: the predecessor keeps its
/// label, ring seat, and handoff pointer, and stays live for another
/// rotation. Falsified by committing without reading the successor.
#[test]
fn a_rotate_to_an_archived_successor_leaves_the_predecessor_live() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let (amy, _console) = db.seed_test_root_console().unwrap();
    let old = make_context_row(Some("rot-old"));
    insert_actor_with_doc(&db, &old, ws_id);
    db.set_character_handoff_ctx(amy, Some(old.context_id)).unwrap();
    assert_eq!(db.promote_context(old.context_id).unwrap(), PromoteOutcome::Promoted);
    let successor = make_context_row(Some("rot-next"));
    insert_actor_with_doc(&db, &successor, ws_id);
    assert!(db.archive_context(successor.context_id).unwrap());

    let error = db.commit_rotation(old.context_id, successor.context_id).unwrap_err();
    assert!(matches!(&error, KernelDbError::Validation(_)), "{error}");
    let error = error.to_string();
    assert!(error.contains("rot-next") && error.contains("archived"), "{error}");
    assert!(error.contains("cannot take the place of rot-old"), "{error}");

    let loaded = db.get_context(old.context_id).unwrap().unwrap();
    assert!(!loaded.is_archived(), "the predecessor stays live");
    assert_eq!(loaded.label.as_deref(), Some("rot-old"), "its label does not move");
    assert!(loaded.promoted_at.is_some(), "its ring seat does not move");
    assert_eq!(
        db.get_character(amy).unwrap().unwrap().handoff_ctx,
        Some(old.context_id),
        "its handoff pointer does not move"
    );
    assert_eq!(
        db.get_context(successor.context_id).unwrap().unwrap().label.as_deref(),
        Some("rot-next"),
        "the archived successor takes nothing"
    );
}

/// A promotion with no pin gets the digit it is drawn at when the database
/// opens: after the stored pins, in promotion then id order, live and not
/// demoted only, and none past the tenth.
#[test]
fn an_open_pins_the_digits_the_roster_shows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel.db");
    let (pinned, archived, demoted) = {
        let db = KernelDb::open(&path).unwrap();
        let ws = setup_test_db(&db);
        let promoted = |stamp| {
            let mut row = make_context_row(None);
            row.promoted_at = Some(stamp);
            row
        };
        let mut pinned = promoted(30);
        pinned.pinned_slot = Some(1);
        insert_context_with_doc(&db, &pinned, ws);
        for n in (1..=10).rev() {
            let mut row = promoted(20);
            row.context_id = ContextId::from_bytes([n; 16]);
            insert_context_with_doc(&db, &row, ws);
        }
        let mut archived = promoted(10);
        archived.archived_at = Some(15);
        insert_context_with_doc(&db, &archived, ws);
        let mut demoted = promoted(10);
        demoted.demoted_at = Some(15);
        insert_context_with_doc(&db, &demoted, ws);
        (pinned.context_id, archived.context_id, demoted.context_id)
    };

    let db = KernelDb::open(&path).unwrap();
    let slot = |id| db.get_context(id).unwrap().unwrap().pinned_slot;
    assert_eq!(slot(pinned), Some(1));
    assert_eq!(slot(archived), None);
    assert_eq!(slot(demoted), None);
    assert_eq!(slot(ContextId::from_bytes([1; 16])), Some(0));
    for n in 2..=9 {
        assert_eq!(slot(ContextId::from_bytes([n; 16])), Some(n));
    }
    assert_eq!(slot(ContextId::from_bytes([10; 16])), None, "overflow stays unpinned");
}

#[test]
fn a_pin_is_a_digit_that_one_live_context_holds() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let [holder, other] = [(); 2].map(|_| {
        let row = make_context_row(None);
        insert_context_with_doc(&db, &row, ws);
        row.context_id
    });
    let pin = |id: ContextId, slot: i64| {
        db.conn.execute(
            "UPDATE contexts SET pinned_slot = ?1 WHERE context_id = ?2",
            params![slot, blob_param(id.as_bytes())],
        )
    };
    pin(holder, 0).unwrap();
    assert!(pin(other, -1).is_err());
    assert!(pin(other, 10).is_err());
    assert!(pin(other, 0).is_err(), "two live pins cannot hold one digit");
    db.conn
        .execute("UPDATE contexts SET archived_at = 1 WHERE context_id = ?1", params![blob_param(holder.as_bytes())])
        .unwrap();
    pin(other, 0).expect("an archived row claims no live digit");
}

#[test]
fn an_archived_context_keeps_its_state() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let row = make_context_row(Some("gone"));
    insert_context_with_doc(&db, &row, ws);
    db.archive_context(row.context_id).unwrap();

    assert!(!db.update_context_state(row.context_id, ContextState::Live).unwrap());
    assert_eq!(db.get_context(row.context_id).unwrap().unwrap().context_state, ContextState::Archived);
}
