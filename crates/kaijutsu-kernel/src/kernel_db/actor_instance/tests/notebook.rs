use super::*;
use super::routes::{issuing, rotated, started};

#[test]
fn one_board_owner_survives_rotation_and_reopen_without_a_context_attachment() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kernel.db");
    let db = KernelDb::open(&path).unwrap();
    let ws = setup_test_db(&db);
    let console = console_row(&db);
    let who = seed_characters(&db, &["reviewer"])[0];
    let first = started(&db, ws, &console, who, "first");
    let sibling = started(&db, ws, &console, who, "sibling");
    let owner = db.actor_instance(first).unwrap().unwrap().id;
    let inv = issuing(&db, first, who);
    assert!(db.actor_board(owner, "work").unwrap().is_none());
    assert!(db.create_actor_board(&inv, "fixtures", "", true).is_err());
    let work = db.create_actor_board(&inv, "work", "", true).unwrap();
    assert_eq!(db.create_actor_board(&inv, "work", "", true).unwrap(), work);
    assert!(db.create_actor_board(&inv, "work", "", false).is_err());
    assert!(db.get_context(first).unwrap().unwrap().board_id.is_none());
    assert_eq!(db.actor_board_owner(work.board_id).unwrap(), Some((owner, "work".into())));
    assert!(db.conn.execute("UPDATE contexts SET board_id = ?1 WHERE context_id = ?2",
        params![blob_param(work.board_id.as_bytes()), blob_param(sibling.as_bytes())]).is_err());
    assert!(db.conn.execute("UPDATE boards SET owner_character = ?1, slug = 'work' WHERE board_id = ?2",
        params![blob_param(who.as_bytes()), blob_param(work.board_id.as_bytes())]).is_err());
    let other = issuing(&db, sibling, who);
    assert!(db.require_actor_board_writer(work.board_id, &other).is_err());
    let next = rotated(&db, ws, first, "next");
    drop(db);
    let db = KernelDb::open(&path).unwrap();
    let resumed = issuing(&db, next, who);
    assert!(db.require_actor_board_writer(work.board_id, &inv).is_err());
    assert_eq!(db.require_actor_board_writer(work.board_id, &resumed).unwrap(), Some(owner));
    assert_eq!(db.actor_boards(Some(owner)).unwrap(), vec![(owner, "work".into(), work.clone())]);
    db.archive_context(next).unwrap();
    assert_eq!(db.actor_board(owner, "work").unwrap(), Some(work.clone()));
    assert!(db.require_actor_board_writer(work.board_id, &resumed).is_err());
}
