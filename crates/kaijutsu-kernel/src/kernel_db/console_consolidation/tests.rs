use super::*;

#[test]
fn consolidating_a_console_preserves_the_person_and_both_histories() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let [amy, banto, agent] = seed_characters(&db, &["amy", "banto", "agent"])[..] else { unreachable!() };
    db.update_character_root(amy, true).unwrap();
    let human = supervisor_ctx_row(&db, ws, "amy", None, Some(amy));
    db.set_character_root_ctx(amy, Some(human.context_id)).unwrap();
    let old = supervisor_ctx_row(&db, ws, "console", Some(&human), Some(banto));
    db.set_character_console_ctx(amy, Some(old.context_id)).unwrap();
    let hub = supervisor_ctx_row(&db, ws, "mcp/amy", Some(&human), None);
    db.set_character_mcp_hub_ctx(amy, Some(hub.context_id)).unwrap();
    let child = supervisor_ctx_row(&db, ws, "worker", Some(&old), Some(agent));
    assert!(db.consolidate_console("amy", child.context_id).is_err());
    assert_eq!(db.supervisor_of(child.context_id).unwrap(), Some(old.context_id));
    assert_eq!(db.consolidate_console("amy", old.context_id).unwrap(), human.context_id);
    let owner = db.get_character_by_name("console").unwrap().unwrap();
    assert_eq!(owner.principal_id, amy);
    assert_eq!(owner.root_ctx, Some(human.context_id));
    assert_eq!(owner.mcp_hub_ctx, Some(hub.context_id));
    assert_eq!(owner.console_ctx, None);
    assert_eq!(db.resolve_context("mcp/console").unwrap(), hub.context_id);
    assert_eq!(db.resolve_context("console").unwrap(), human.context_id);
    assert_eq!(db.supervisor_of(child.context_id).unwrap(), Some(human.context_id));
    assert_eq!(db.lineage_root(child.context_id).unwrap(), amy);
    let history = db.get_context(old.context_id).unwrap().unwrap();
    assert!(history.is_archived());
    assert_eq!(history.performer, Some(banto));
    assert!(!db.get_context(human.context_id).unwrap().unwrap().is_archived());
}

#[test]
fn a_console_name_collision_rolls_back_the_whole_move() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let [amy, other, banto] = seed_characters(&db, &["amy", "console", "banto"])[..] else { unreachable!() };
    db.update_character_root(amy, true).unwrap();
    db.update_character_root(other, true).unwrap();
    let human = supervisor_ctx_row(&db, ws, "amy", None, Some(amy));
    db.set_character_root_ctx(amy, Some(human.context_id)).unwrap();
    let old = supervisor_ctx_row(&db, ws, "console", Some(&human), Some(banto));
    db.set_character_console_ctx(amy, Some(old.context_id)).unwrap();
    assert!(db.consolidate_console("amy", old.context_id).is_err());
    assert_eq!(db.get_character(amy).unwrap().unwrap().console_ctx, Some(old.context_id));
    assert_eq!(db.resolve_context("console").unwrap(), old.context_id);
    assert_eq!(db.get_character_by_name("console").unwrap().unwrap().principal_id, other);
}

#[test]
fn consolidation_names_a_conflicting_label_without_taking_it() {
    let db = KernelDb::temporary().unwrap();
    let ws = setup_test_db(&db);
    let [amy, banto] = seed_characters(&db, &["amy", "banto"])[..] else { unreachable!() };
    db.update_character_root(amy, true).unwrap();
    let human = supervisor_ctx_row(&db, ws, "amy", None, Some(amy));
    db.set_character_root_ctx(amy, Some(human.context_id)).unwrap();
    let old = supervisor_ctx_row(&db, ws, "assistant", Some(&human), Some(banto));
    db.set_character_console_ctx(amy, Some(old.context_id)).unwrap();
    let conflict = supervisor_ctx_row(&db, ws, "console", Some(&human), Some(banto));
    let err = db.consolidate_console("amy", old.context_id).unwrap_err().to_string();
    assert!(err.contains(&conflict.context_id.short()), "{err}");
    assert_eq!(db.resolve_context("console").unwrap(), conflict.context_id);
    assert_eq!(db.get_character(amy).unwrap().unwrap().console_ctx, Some(old.context_id));
    assert_eq!(db.resolve_context("assistant").unwrap(), old.context_id);
}
