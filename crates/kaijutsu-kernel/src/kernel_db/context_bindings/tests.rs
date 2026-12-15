use super::*;

/// A database fault while reading a binding is an error, not "unbound":
/// callers would read it as a context that grants nothing.
#[test]
fn get_context_binding_reports_a_database_fault() {
    let db = KernelDb::temporary().unwrap();
    db.conn.execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE context_bindings;").unwrap();
    assert!(db.get_context_binding(ContextId::new()).is_err());
}

#[test]
fn context_binding_roundtrip_preserves_order_and_sticky_names() {
    let mut db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let ctx = make_context_row(Some("binding-roundtrip"));
    insert_context_with_doc(&db, &ctx, ws_id);

    let original = binding_with(
        &["builtin.block", "builtin.file", "external.gpal"],
        &[
            ("read", "builtin.file", "file_read"),
            ("write", "builtin.file", "file_write"),
            ("consult", "external.gpal", "consult_gemini"),
        ],
    );
    db.upsert_context_binding(ctx.context_id, &original).unwrap();

    let loaded = db
        .get_context_binding(ctx.context_id)
        .unwrap()
        .expect("binding should exist after upsert");

    // Order of `allowed_instances` must survive the roundtrip (D-20:
    // order is the tiebreaker for Auto resolution).
    assert_eq!(loaded.allowed_instances.len(), 3);
    assert_eq!(loaded.allowed_instances[0].as_str(), "builtin.block");
    assert_eq!(loaded.allowed_instances[1].as_str(), "builtin.file");
    assert_eq!(loaded.allowed_instances[2].as_str(), "external.gpal");

    // Name map content must match exactly — sticky resolution is the
    // whole point of persisting name_map across restart.
    assert_eq!(loaded.name_map.len(), 3);
    assert_eq!(
        loaded.name_map.get("read").unwrap(),
        &(InstanceId::new("builtin.file"), "file_read".into())
    );
    assert_eq!(
        loaded.name_map.get("consult").unwrap(),
        &(InstanceId::new("external.gpal"), "consult_gemini".into())
    );
}

#[test]
fn context_binding_roundtrip_preserves_tool_and_facade_grants() {
    use crate::mcp::Capability;
    let mut db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let ctx = make_context_row(Some("binding-caps"));
    insert_context_with_doc(&db, &ctx, ws_id);

    // A tool-granular role bundle: no instance-wide grants, just specific
    // tools plus a facade.
    let mut original = ContextToolBinding::new();
    original.grant(Capability::Tool {
        instance: InstanceId::new("builtin.file"),
        tool: "read".into(),
    });
    original.grant(Capability::Tool {
        instance: InstanceId::new("builtin.file"),
        tool: "grep".into(),
    });
    original.grant(Capability::Facade("shell".into()));
    db.upsert_context_binding(ctx.context_id, &original).unwrap();

    let loaded = db
        .get_context_binding(ctx.context_id)
        .unwrap()
        .expect("binding should exist after upsert");

    assert!(
        loaded.allowed_instances.is_empty(),
        "no instance-wide grants were written"
    );
    assert!(!loaded.is_empty(), "tool/facade grants make it non-empty");
    assert_eq!(loaded.allowed_tools.len(), 2, "both tool grants survived");
    assert!(loaded.allows_tool(&InstanceId::new("builtin.file"), "read"));
    assert!(loaded.allows_tool(&InstanceId::new("builtin.file"), "grep"));
    assert!(
        !loaded.allows_tool(&InstanceId::new("builtin.file"), "write"),
        "ungranted sibling tool stays denied across restart"
    );
    assert_eq!(loaded.allowed_facades, vec!["shell".to_string()]);
}

#[test]
fn context_binding_flags_roundtrip() {
    use crate::mcp::Capability;
    let mut db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let ctx = make_context_row(Some("binding-flags"));
    insert_context_with_doc(&db, &ctx, ws_id);

    let mut original = ContextToolBinding::new();
    original.grant(Capability::AllInstances);
    original.grant(Capability::AllFacades);
    original.grant(Capability::Admin);
    db.upsert_context_binding(ctx.context_id, &original).unwrap();

    let loaded = db
        .get_context_binding(ctx.context_id)
        .unwrap()
        .expect("binding should exist");
    assert!(loaded.all_instances, "all_instances survived restart");
    assert!(loaded.all_facades, "all_facades survived restart");
    assert!(loaded.binding_admin, "binding_admin survived restart");
}

#[test]
fn context_binding_get_absent_returns_none() {
    let db = KernelDb::temporary().unwrap();
    // No context, no upsert: get must return None. Deny-by-default — the
    // broker treats None as "grants nothing", no first-touch fallback.
    assert!(db.get_context_binding(ContextId::new()).unwrap().is_none());
}

#[test]
fn context_binding_upsert_replaces_wholesale() {
    // Phase 5 writes bindings as whole units; a second upsert must
    // wholly replace the children, not accumulate. Regression guard
    // against "leftover rows from a previous binding leak through."
    let mut db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let ctx = make_context_row(Some("binding-replace"));
    insert_context_with_doc(&db, &ctx, ws_id);

    let first = binding_with(
        &["builtin.block", "builtin.file"],
        &[("read", "builtin.file", "file_read")],
    );
    db.upsert_context_binding(ctx.context_id, &first).unwrap();

    let second = binding_with(
        &["external.gpal"],
        &[("consult", "external.gpal", "consult_gemini")],
    );
    db.upsert_context_binding(ctx.context_id, &second).unwrap();

    let loaded = db.get_context_binding(ctx.context_id).unwrap().unwrap();
    assert_eq!(loaded.allowed_instances.len(), 1, "stale instances leaked");
    assert_eq!(loaded.allowed_instances[0].as_str(), "external.gpal");
    assert_eq!(loaded.name_map.len(), 1, "stale name_map entries leaked");
    assert!(loaded.name_map.contains_key("consult"));
    assert!(!loaded.name_map.contains_key("read"));
}

#[test]
fn context_binding_delete_returns_whether_existed() {
    let mut db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let ctx = make_context_row(Some("binding-delete"));
    insert_context_with_doc(&db, &ctx, ws_id);

    // Delete of absent row returns false.
    assert!(!db.delete_context_binding(ctx.context_id).unwrap());

    db.upsert_context_binding(
        ctx.context_id,
        &binding_with(&["builtin.file"], &[]),
    )
    .unwrap();

    // Delete of present row returns true and clears children via CASCADE.
    assert!(db.delete_context_binding(ctx.context_id).unwrap());
    assert!(db.get_context_binding(ctx.context_id).unwrap().is_none());
}

#[test]
fn context_binding_cascades_on_context_delete() {
    // Parent context gone → all three binding tables cascade-clear.
    // Guards against orphaned rows in binding_instances / binding_names.
    let mut db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let ctx = make_context_row(Some("binding-cascade"));
    insert_context_with_doc(&db, &ctx, ws_id);

    db.upsert_context_binding(
        ctx.context_id,
        &binding_with(
            &["builtin.file", "builtin.block"],
            &[("read", "builtin.file", "file_read")],
        ),
    )
    .unwrap();
    assert!(db.get_context_binding(ctx.context_id).unwrap().is_some());

    db.conn.execute("DELETE FROM contexts WHERE context_id = ?1",
        params![blob_param(ctx.context_id.as_bytes())]).unwrap();
    assert!(db.get_context_binding(ctx.context_id).unwrap().is_none());

    // Children rows must also be gone (belt-and-suspenders on the
    // CASCADE — a future FK misstep would be caught here).
    let inst_rows: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM context_binding_instances WHERE context_id = ?1",
            params![blob_param(ctx.context_id.as_bytes())],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(inst_rows, 0);
    let name_rows: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM context_binding_names WHERE context_id = ?1",
            params![blob_param(ctx.context_id.as_bytes())],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(name_rows, 0);
}

mod authority {
    use super::*;
    use crate::authority::AuthorityService;
    use crate::mcp::{Broker, Capability};
    use std::sync::Arc;

    const FILE: &str = "version = 1\n[native]\ngrants = [\"drift\"]\n[client]\ngrants = [\"*\", \"cc\"]\n";

    struct Rig {
        db: KernelDb,
        root: tempfile::TempDir,
        name: String,
        performer: PrincipalId,
    }

    fn caps(list: &[&str]) -> ContextToolBinding {
        let mut b = ContextToolBinding::new();
        for entry in list {
            b.grant(crate::kj::binding::parse_capability(entry).unwrap());
        }
        b
    }

    impl Rig {
        fn new() -> Self {
            Self::named(format!("p-{}", ContextId::new().short()))
        }

        fn named(name: String) -> Self {
            let mut db = KernelDb::temporary().unwrap();
            let root = tempfile::tempdir().unwrap();
            let performer = seed_characters(&db, &[&name])[0];
            db.set_authority(Arc::new(AuthorityService::with_root(root.path())));
            Rig { db, root, name, performer }
        }

        fn write_file(&self, text: &str) {
            let dir = self.root.path().join(&self.name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("authority.toml"), text).unwrap();
        }

        /// A context of the character storing `drive`, `drift` and `*`.
        fn context(&mut self, client: bool) -> ContextId {
            let ws = setup_test_db(&self.db);
            let senpai = make_context_row(None);
            insert_context_with_doc(&self.db, &senpai, ws);
            let row = make_context_row(None);
            insert_context_with_doc(&self.db, &row, ws);
            if client {
                self.db.write_context_character_client(row.context_id, self.performer, Some(senpai.context_id)).unwrap();
            } else {
                self.db.write_context_character(row.context_id, self.performer, Some(senpai.context_id), None).unwrap();
            }
            self.db.upsert_context_binding(row.context_id, &caps(&["drive", "drift", "cc", "*"])).unwrap();
            row.context_id
        }

        fn effective(&self, ctx: ContextId) -> ContextToolBinding {
            self.db.get_context_binding(ctx).unwrap().unwrap()
        }

        fn latched(&self) -> bool {
            self.db.character_authority_latched(self.performer).unwrap()
        }
    }

    /// Falsified by a ceiling attached when no file exists.
    #[test]
    fn no_file_leaves_the_binding_and_the_latch_alone() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        let b = rig.effective(ctx);
        assert!(b.ceiling.is_none());
        assert!(b.allows(&Capability::Drive));
        assert!(!rig.latched());
    }

    /// Falsified by dropping the intersection or the latch.
    #[test]
    fn a_file_bounds_the_stored_grants_and_latches() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.write_file(FILE);
        let b = rig.effective(ctx);
        assert!(!b.allows(&Capability::Drive), "stored but not in the file");
        assert!(!b.allows(&Capability::Cc), "the [client] table does not apply");
        assert!(b.allows(&Capability::Drift));
        assert!(rig.latched());
    }

    /// Falsified by reading the wrong placement table or falling back across tables.
    #[test]
    fn the_placement_picks_the_table_and_a_missing_table_denies() {
        let mut rig = Rig::new();
        let client = rig.context(true);
        rig.write_file(FILE);
        let b = rig.effective(client);
        assert!(b.allows(&Capability::Cc));
        assert!(!b.allows(&Capability::Drive));
        assert!(!b.allows(&Capability::Drift), "[native] does not apply");

        rig.write_file("version = 1\n[native]\ngrants = [\"drift\"]\n");
        let b = rig.effective(client);
        assert!(!b.allows(&Capability::Drift));
        assert!(!b.allows(&Capability::Cc));
        assert!(!b.allows(&Capability::AllInstances));
    }

    /// Falsified by an unlatch path or by treating absence as "no ceiling" after the latch.
    #[test]
    fn after_the_latch_a_deleted_file_denies_everything() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.write_file(FILE);
        assert!(rig.effective(ctx).allows(&Capability::Drift));
        std::fs::remove_file(rig.root.path().join(&rig.name).join("authority.toml")).unwrap();
        let b = rig.effective(ctx);
        assert!(!b.allows(&Capability::Drift));
        assert!(!b.allows(&Capability::Drive));
        assert!(rig.latched());
    }

    /// Falsified by a malformed file falling back to the stored grants.
    #[test]
    fn a_malformed_file_denies_everything_and_latches() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.write_file("version = 1\n[native\n");
        let b = rig.effective(ctx);
        assert!(!b.allows(&Capability::Drift));
        assert!(!b.allows(&Capability::Drive));
        assert!(rig.latched());
    }

    /// Falsified by caching the parsed file without checking its stamp.
    #[test]
    fn an_edit_takes_effect_at_the_next_read() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"drive\"]\n");
        assert!(rig.effective(ctx).allows(&Capability::Drive));
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\"]\n");
        let b = rig.effective(ctx);
        assert!(b.allows(&Capability::Drift));
        assert!(!b.allows(&Capability::Drive));
    }

    /// Falsified by a broker cache that keeps the ceiling it first read.
    #[tokio::test]
    async fn the_broker_rereads_the_ceiling_on_every_check() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"drive\"]\n");
        let db = Arc::new(parking_lot::Mutex::new(rig.db));
        let broker = Arc::new(Broker::new());
        broker.set_db(db.clone()).await;
        assert!(broker.binding(&ctx).await.unwrap().allows(&Capability::Drive));
        assert!(broker.bindings_cached(&ctx).await, "the binding is cached now");
        let file = rig.root.path().join(&rig.name).join("authority.toml");
        std::fs::write(&file, "version = 1\n[native]\ngrants = [\"drift\"]\n").unwrap();
        assert!(!broker.binding(&ctx).await.unwrap().allows(&Capability::Drive));
        assert!(!broker.binding_checked(&ctx).await.unwrap().allows(&Capability::Drive));
        std::fs::remove_file(&file).unwrap();
        assert!(!broker.binding(&ctx).await.unwrap().allows(&Capability::Drift));
        // set_binding with a ceiling-carrying binding caches only stored grants.
        let mut with_ceiling = caps(&["drift"]);
        with_ceiling.ceiling = Some(Box::new(ContextToolBinding::new()));
        broker.set_binding(ctx, with_ceiling).await.unwrap();
        assert!(!broker.bindings_cached_has_ceiling(&ctx).await);
    }

    /// Falsified by write_binding persisting anything of the ceiling.
    #[test]
    fn writing_an_effective_binding_stores_the_stored_grants_only() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.write_file(FILE);
        let effective = rig.effective(ctx);
        assert!(effective.ceiling.is_some());
        rig.db.upsert_context_binding(ctx, &effective).unwrap();
        rig.db.authority = None;
        let stored = rig.effective(ctx);
        assert!(stored.ceiling.is_none());
        assert!(stored.allows(&Capability::Drift), "stored grants survive the write-back");
        // The first check observed the file and removed what it does not list.
        assert!(!stored.allows(&Capability::Drive) && !stored.allows(&Capability::Cc));
    }

    /// Falsified by copying the source's raw stored grants: a fork may hold
    /// only what its source could use, and what its own file allows.
    #[test]
    fn a_fork_never_exceeds_its_source_or_its_file_and_inherits_revocations() {
        let mut rig = Rig::new();
        let src = rig.context(false);
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"cc\"]\n");
        rig.db.add_binding_revocation(src, "cc").unwrap();
        let child = make_context_row(None);
        let ws = rig.db.get_context(src).unwrap().unwrap().workspace_id.unwrap_or_else(|| setup_test_db(&rig.db));
        rig.db.insert_forked_context(&child, ws, src, None).unwrap();

        let stored = {
            let service = rig.db.authority.take();
            let stored = rig.effective(child.context_id);
            rig.db.authority = service;
            stored
        };
        assert!(stored.allows(&Capability::Drift));
        assert!(!stored.allows(&Capability::Drive), "stored `drive` is above the file: not copied");
        assert!(!stored.allows(&Capability::AllInstances), "stored `*` is above the file: not copied");
        assert_eq!(rig.db.binding_revocations(child.context_id).unwrap(), vec![Capability::Cc], "revocations follow the fork");

        rig.write_file("version = 1\n[native]\ngrants = []\n");
        assert!(!rig.effective(child.context_id).allows(&Capability::Drift), "the child's own file still bounds it");
    }

    /// Falsified by a realization that drops the optional entries an operator
    /// switched on, keeps ones the file no longer allows, or forgets a revocation.
    #[test]
    fn a_realized_binding_is_grants_plus_activated_optionals_minus_revocations() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"cc\", \"fork\"]\noptional = [\"exec\"]\n");
        rig.db.upsert_context_binding(ctx, &caps(&["drive", "exec", "fork"])).unwrap();
        rig.db.add_binding_revocation(ctx, "fork").unwrap();
        let table = rig.db.context_authority_table(ctx).unwrap().unwrap();
        assert!(!rig.db.realized_binding(ctx, &table).unwrap().allows(&Capability::Exec), "not until it is switched on");
        rig.db.add_binding_activation(ctx, "exec").unwrap();
        let b = rig.db.realized_binding(ctx, &table).unwrap();
        assert!(b.allows(&Capability::Drift) && b.allows(&Capability::Cc), "grants");
        assert!(b.allows(&Capability::Exec), "an activated optional entry survives");
        assert!(!b.allows(&Capability::Drive), "an entry outside the ceiling does not");
        assert!(!b.allows(&Capability::Fork), "a revocation is re-applied");
    }

    /// Falsified by a converted character the kernel cannot place being let through.
    #[test]
    fn a_converted_character_without_a_table_or_file_is_refused_by_name() {
        let rig = Rig::new();
        rig.write_file("version = 1\n[client]\ngrants = [\"cc\"]\n");
        let err = rig.db.placement_authority_for(rig.performer, ContextPlacement::Kernel).unwrap_err().to_string();
        for needle in [rig.name.as_str(), "native", "authority.toml"] {
            assert!(err.contains(needle), "{needle}: {err}");
        }
        assert!(rig.db.placement_authority_for(rig.performer, ContextPlacement::Client).unwrap().is_some());
        std::fs::remove_file(rig.root.path().join(&rig.name).join("authority.toml")).unwrap();
        let err = rig.db.placement_authority_for(rig.performer, ContextPlacement::Client).unwrap_err().to_string();
        assert!(err.contains("missing") && err.contains(&rig.name), "{err}");
    }

    /// Falsified by a revocation table without the context's cascade.
    #[test]
    fn revocations_die_with_their_context() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.db.add_binding_revocation(ctx, "drift").unwrap();
        assert_eq!(rig.db.binding_revocations(ctx).unwrap(), vec![Capability::Drift]);
        rig.db.conn.execute("DELETE FROM contexts WHERE context_id = ?1", params![blob_param(ctx.as_bytes())]).unwrap();
        assert!(rig.db.binding_revocations(ctx).unwrap().is_empty());
    }

    /// Falsified by a name that can name a file outside the rc root, or one
    /// that cannot map to a file being read as an error.
    #[test]
    fn a_character_name_cannot_leave_the_rc_root() {
        let outer = tempfile::tempdir().unwrap();
        let rc = outer.path().join("rc");
        // A file at every place a path-joining loader would reach for these names.
        let ok = "version = 1\n[native]\ngrants = [\"drift\"]\n";
        for dir in ["rc", "rc/..", "x", "rc/a", "rc/a/b", "rc/b"] {
            let dir = outer.path().join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("authority.toml"), ok).unwrap();
        }
        let svc = AuthorityService::with_root(&rc);
        for bad in ["", ".", "..", "../x", "a/../b", "a//b", "/a", "a/", "a\\b"] {
            assert!(svc.load(bad).unwrap().is_none(), "{bad:?} maps to no file");
        }
        assert!(svc.load("a").unwrap().is_some(), "the planted file is loadable under its real name");
        assert!(svc.load("absent-character").unwrap().is_none());
        assert!(svc.load("audio/absent").unwrap().is_none());
    }

    /// Falsified by change detection on (mtime, length): an equal-length edit
    /// with the old timestamp restored must still be seen.
    #[test]
    fn an_equal_length_edit_with_the_old_timestamp_is_seen() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"cc\"]\n");
        assert!(rig.effective(ctx).allows(&Capability::Drift));
        let path = rig.root.path().join(&rig.name).join("authority.toml");
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, "version = 1\n[native]\ngrants = [\"drive\", \"cc\"]\n").unwrap();
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), mtime);
        let b = rig.effective(ctx);
        assert!(b.allows(&Capability::Cc) && !b.allows(&Capability::Drift));
        // `drive` was not in the first file, so the first read removed it for good.
        assert!(!b.allows(&Capability::Drive));
    }

    /// Falsified by returning the file's ceiling when the latch did not persist.
    #[test]
    fn a_ceiling_is_not_returned_until_the_latch_is_durable() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.write_file(FILE);
        rig.db.fail_authority_latch_for_test().unwrap();
        let b = rig.effective(ctx);
        assert!(!b.allows(&Capability::Drift) && !b.allows(&Capability::Drive), "denied while the latch cannot be written");
        assert!(!rig.latched());
    }

    /// Falsified by a `/` in the name making the file unreadable, which
    /// latched and denied a character that never opted in.
    #[test]
    fn a_slash_named_character_maps_to_a_nested_directory() {
        let mut rig = Rig::named("audio/moltar".into());
        let ctx = rig.context(false);
        let before = rig.effective(ctx);
        assert!(before.ceiling.is_none() && before.allows(&Capability::Drive), "no file: legacy");
        assert!(!rig.latched(), "no file never latches");

        rig.write_file(FILE);
        assert!(rig.root.path().join("audio").join("moltar").join("authority.toml").exists());
        let b = rig.effective(ctx);
        assert!(b.allows(&Capability::Drift) && !b.allows(&Capability::Drive), "bounded by the nested file");
        assert!(rig.latched());
    }

    /// Falsified by an unmappable name latching.
    #[test]
    fn an_unmappable_name_never_latches() {
        let mut rig = Rig::named("..".into());
        // Plant the file where a traversal from the rc root would find it.
        let outer = tempfile::tempdir().unwrap();
        let rc = outer.path().join("rc");
        std::fs::create_dir(&rc).unwrap();
        std::fs::write(outer.path().join("authority.toml"), FILE).unwrap();
        rig.db.set_authority(Arc::new(AuthorityService::with_root(&rc)));
        let ctx = rig.context(false);
        let b = rig.effective(ctx);
        assert!(b.ceiling.is_none() && b.allows(&Capability::Drive));
        assert!(!rig.latched());
    }
}
