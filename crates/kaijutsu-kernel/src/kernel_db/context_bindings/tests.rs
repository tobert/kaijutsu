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

pub(super) mod authority {
    use super::*;
    use crate::authority::AuthorityService;
    use crate::mcp::{Broker, Capability};
    use std::sync::Arc;

    const FILE: &str = "version = 1\n[native]\ngrants = [\"drift\"]\n[client]\ngrants = [\"*\", \"cc\"]\n";

    pub(super) struct Rig {
        pub(super) db: KernelDb,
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
        pub(super) fn new() -> Self {
            Self::named(format!("p-{}", ContextId::new().short()))
        }

        fn named(name: String) -> Self {
            let mut db = KernelDb::temporary().unwrap();
            let root = tempfile::tempdir().unwrap();
            let performer = seed_characters(&db, &[&name])[0];
            db.set_authority(Arc::new(AuthorityService::with_root(root.path())));
            Rig { db, root, name, performer }
        }

        pub(super) fn write_file(&self, text: &str) {
            let dir = self.root.path().join(&self.name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("authority.toml"), text).unwrap();
        }

        /// A context of the character storing `drive`, `drift` and `*`.
        pub(super) fn context(&mut self, client: bool) -> ContextId {
            let ws = setup_test_db(&self.db);
            let supervisor = make_context_row(None);
            insert_context_with_doc(&self.db, &supervisor, ws);
            let row = make_context_row(None);
            insert_context_with_doc(&self.db, &row, ws);
            if client {
                self.db.write_context_character_client(row.context_id, self.performer, Some(supervisor.context_id)).unwrap();
            } else {
                self.db.write_context_character(row.context_id, self.performer, Some(supervisor.context_id), None).unwrap();
            }
            self.db.upsert_context_binding(row.context_id, &caps(&["drive", "drift", "cc", "*"])).unwrap();
            row.context_id
        }

        pub(super) fn effective(&self, ctx: ContextId) -> ContextToolBinding {
            self.db.get_context_binding(ctx).unwrap().unwrap()
        }

        fn latched(&self) -> bool {
            self.db
                .list_character_authority_states()
                .unwrap()
                .into_iter()
                .find(|s| s.principal_id == self.performer)
                .is_some_and(|s| s.authority_latched)
        }
    }

    /// Universal `authority.toml`: a missing file fails closed with an empty
    /// ceiling and does not latch.
    #[test]
    fn no_file_leaves_the_binding_and_the_latch_alone() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        let b = rig.effective(ctx);
        assert!(b.ceiling.is_some(), "missing authority.toml must fail closed");
        assert!(!b.allows(&Capability::Drive));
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
        assert!(!stored.capabilities().contains(&Capability::Cc), "the source's revoked entry is not copied into the child's rows");
        assert!(!stored.allows(&Capability::Drive), "stored `drive` is above the file: not copied");
        assert!(!stored.allows(&Capability::AllInstances), "stored `*` is above the file: not copied");
        assert_eq!(rig.db.binding_revocations(child.context_id).unwrap(), vec![Capability::Cc], "revocations follow the fork");

        rig.write_file("version = 1\n[native]\ngrants = []\n");
        assert!(!rig.effective(child.context_id).allows(&Capability::Drift), "the child's own file still bounds it");
    }

    /// Falsified by a fork that reads its character's file inside its
    /// transaction: an edit no check has seen yet would refuse the fork
    /// instead of being observed and pruned before the copy.
    #[test]
    fn a_fork_after_an_unobserved_file_edit_settles_and_succeeds() {
        let mut rig = Rig::new();
        let src = rig.context(false);
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"cc\"]\n");
        assert!(rig.effective(src).allows(&Capability::Cc), "latched and cached");
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\"]\n");
        let child = make_context_row(None);
        let ws = rig.db.get_context(src).unwrap().unwrap().workspace_id.unwrap_or_else(|| setup_test_db(&rig.db));
        rig.db.insert_forked_context(&child, ws, src, None).expect("the fork observes the edited file first");

        let stored = {
            let service = rig.db.authority.take();
            let stored = rig.effective(child.context_id);
            rig.db.authority = service;
            stored
        };
        assert!(stored.allows(&Capability::Drift));
        assert!(!stored.capabilities().contains(&Capability::Cc), "the edit was observed before the copy");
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

    /// A `/` in the character name maps to a nested directory under the rc
    /// root; before the file exists, universal `authority.toml` fails closed.
    #[test]
    fn a_slash_named_character_maps_to_a_nested_directory() {
        let mut rig = Rig::named("audio/moltar".into());
        let ctx = rig.context(false);
        let before = rig.effective(ctx);
        assert!(before.ceiling.is_some() && !before.allows(&Capability::Drive), "missing file fails closed");
        assert!(!rig.latched(), "no file never latches");

        rig.write_file(FILE);
        assert!(rig.root.path().join("audio").join("moltar").join("authority.toml").exists());
        let b = rig.effective(ctx);
        assert!(b.allows(&Capability::Drift) && !b.allows(&Capability::Drive), "bounded by the nested file");
        assert!(rig.latched());
    }

    /// Falsified by a check that reads the stored rows and the ceiling only:
    /// a crash between recording a revocation and writing the binding leaves
    /// the entry stored, and it must stay denied.
    #[test]
    fn a_recorded_revocation_denies_an_entry_the_store_still_holds() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"cc\"]\n");
        rig.db.add_binding_revocation(ctx, "cc").unwrap();
        let b = rig.effective(ctx);
        assert!(b.capabilities().contains(&Capability::Cc), "the crash window: still stored");
        assert!(!b.allows(&Capability::Cc), "denied by the stored revocation");
        assert!(b.allows(&Capability::Drift), "what was not revoked stays");
    }

    /// Under universal `authority.toml`, a missing file fails closed and
    /// revocation rows remain stored.
    #[test]
    fn a_context_no_file_bounds_ignores_revocation_rows() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.db.add_binding_revocation(ctx, "drive").unwrap();
        let b = rig.effective(ctx);
        assert!(b.ceiling.is_some());
        assert!(!b.allows(&Capability::Drive));
    }

    /// Falsified by a revoked broader entry still letting a narrower one pass.
    #[test]
    fn a_broader_revocation_denies_the_narrower_stored_entry() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"builtin.file\"]\n");
        rig.db.upsert_context_binding(ctx, &caps(&["builtin.file:read", "drift"])).unwrap();
        rig.db.add_binding_revocation(ctx, "builtin.file").unwrap();
        let b = rig.effective(ctx);
        assert!(!b.allows_tool(&InstanceId::new("builtin.file"), "read"));
        assert!(b.allows(&Capability::Drift));
    }

    /// Falsified by a revoked label that fails to parse being dropped.
    #[test]
    fn an_unparseable_revocation_fails_the_read() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\"]\n");
        rig.db
            .conn
            .execute(
                "INSERT INTO context_binding_revocations (context_id, capability) VALUES (?1, 'builtin.file:')",
                params![blob_param(ctx.as_bytes())],
            )
            .unwrap();
        assert!(rig.db.get_context_binding(ctx).is_err(), "a restriction that cannot be read is an error, not a lifted one");
    }

    /// Falsified by `bind` writing an instance a stored revocation covers.
    #[tokio::test]
    async fn bind_does_not_restore_a_revocation() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"builtin.file\"]\n");
        rig.db.upsert_context_binding(ctx, &caps(&["drift"])).unwrap();
        rig.db.add_binding_revocation(ctx, "builtin.file").unwrap();
        let db = Arc::new(parking_lot::Mutex::new(rig.db));
        let broker = Arc::new(Broker::new());
        broker.set_db(db.clone()).await;
        let err = broker.bind(ctx, InstanceId::new("builtin.file")).await.expect_err("a revoked entry is not re-added");
        let msg = err.to_string();
        assert!(msg.contains("builtin.file") && msg.contains("kj binding allow"), "{msg}");
        let stored = db.lock().get_context_binding(ctx).unwrap().unwrap();
        assert!(!stored.capabilities().contains(&Capability::Instance(InstanceId::new("builtin.file"))));
        assert!(!broker.binding(&ctx).await.unwrap().allows_tool(&InstanceId::new("builtin.file"), "read"));
    }

    /// Falsified by `Capability::covers` not knowing the facade projection: a
    /// revoked `facade:shell` must also stand over the tools it projects.
    #[tokio::test]
    async fn a_revoked_facade_blocks_re_adding_the_tool_it_projects() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"facade:shell\", \"builtin.shell\"]\n");
        rig.db.upsert_context_binding(ctx, &caps(&["drift"])).unwrap();
        rig.db.add_binding_revocation(ctx, "facade:shell").unwrap();
        let db = Arc::new(parking_lot::Mutex::new(rig.db));
        let broker = Arc::new(Broker::new());
        broker.set_db(db.clone()).await;
        assert!(broker.bind(ctx, InstanceId::new("builtin.shell")).await.is_err());
        // A stored projected-tool grant is denied while the facade stays revoked.
        db.lock().upsert_context_binding(ctx, &caps(&["drift", "builtin.shell"])).unwrap();
        let b = broker.binding(&ctx).await.unwrap();
        assert!(!b.allows_tool(&InstanceId::new("builtin.shell"), "run"));
    }

    /// Falsified by a narrow tool revocation that only works while the
    /// stored row is absent: a refresh or rotation re-realizes a covering
    /// grant, and the revocation must still deny the tool.
    #[test]
    fn a_narrow_tool_revocation_survives_a_covering_regrant() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"builtin.file\"]\n");
        rig.db.upsert_context_binding(ctx, &caps(&["drift"])).unwrap();
        rig.db.add_binding_revocation(ctx, "builtin.file:write").unwrap();
        let table = rig.db.context_authority_table(ctx).unwrap().unwrap();
        let realized = rig.db.realized_binding(ctx, &table).unwrap();
        rig.db.upsert_context_binding(ctx, &realized).unwrap();
        let b = rig.effective(ctx);
        let file = InstanceId::new("builtin.file");
        assert!(b.capabilities().contains(&Capability::Instance(file.clone())), "the covering grant is back in the rows");
        assert!(b.allows_tool(&file, "read"));
        assert!(!b.allows_tool(&file, "write"), "the revocation is checked, not only subtracted");
    }

    /// Falsified by a fork that copies the source's stored rows but not what
    /// the source had given up, or one that reads the rows without the file.
    #[test]
    fn a_fork_child_does_not_hold_what_its_source_revoked() {
        let mut rig = Rig::new();
        let src = rig.context(false);
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"cc\"]\n");
        rig.db.add_binding_revocation(src, "cc").unwrap();
        let child = make_context_row(None);
        let ws = rig.db.get_context(src).unwrap().unwrap().workspace_id.unwrap_or_else(|| setup_test_db(&rig.db));
        rig.db.insert_forked_context(&child, ws, src, None).unwrap();
        let b = rig.effective(child.context_id);
        assert!(!b.capabilities().contains(&Capability::Cc));
        assert!(!b.allows(&Capability::Cc));
        assert!(b.allows(&Capability::Drift));
    }

    /// Falsified by a fork of a converted source with no binding row (a
    /// context that was reset) leaving the child with no grant basis, so a
    /// companion-style reset and re-allow is refused.
    #[test]
    fn a_fork_of_a_reset_source_writes_the_childs_basis() {
        let mut rig = Rig::new();
        let src = rig.context(false);
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"cc\"]\n");
        rig.effective(src);
        rig.db.write_binding_basis(src, &caps(&["drift", "cc"])).unwrap();
        rig.db.add_binding_revocation(src, "cc").unwrap();
        assert!(rig.db.delete_context_binding(src).unwrap());
        let child = make_context_row(None);
        let ws = rig.db.get_context(src).unwrap().unwrap().workspace_id.unwrap_or_else(|| setup_test_db(&rig.db));
        rig.db.insert_forked_context(&child, ws, src, None).unwrap();
        assert_eq!(
            rig.db.binding_basis(child.context_id).unwrap(),
            vec![Capability::Drift],
            "the source's basis cut to the child's grants, minus what the source revoked"
        );
    }

    /// Falsified by the reset-source branch of a fork copying a
    /// `builtin.perform` basis entry to the child: the binding branch strips
    /// instances a child never inherits, and the basis must agree.
    #[test]
    fn a_fork_of_a_reset_source_does_not_pass_on_a_non_inherited_basis() {
        let mut rig = Rig::new();
        let src = rig.context(false);
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"builtin.perform\"]\n");
        rig.effective(src);
        rig.db.write_binding_basis(src, &caps(&["drift", "builtin.perform"])).unwrap();
        assert!(rig.db.delete_context_binding(src).unwrap());
        let child = make_context_row(None);
        let ws = rig.db.get_context(src).unwrap().unwrap().workspace_id.unwrap_or_else(|| setup_test_db(&rig.db));
        rig.db.insert_forked_context(&child, ws, src, None).unwrap();
        assert_eq!(rig.db.binding_basis(child.context_id).unwrap(), vec![Capability::Drift]);
    }

    /// Falsified by a second reader returning a stored binding from before a
    /// prune another reader committed: the pruned entry stays dropped when
    /// the file lists it again.
    #[tokio::test]
    async fn a_second_broker_cannot_return_a_pre_prune_binding() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"drive\"]\n");
        let db = Arc::new(parking_lot::Mutex::new(rig.db));
        let first = Arc::new(Broker::new());
        first.set_db(db.clone()).await;
        let second = Arc::new(Broker::new());
        second.set_db(db.clone()).await;
        assert!(first.binding(&ctx).await.unwrap().allows(&Capability::Drive));
        assert!(second.binding(&ctx).await.unwrap().allows(&Capability::Drive));

        let file = rig.root.path().join(&rig.name).join("authority.toml");
        std::fs::write(&file, "version = 1\n[native]\ngrants = [\"drift\"]\n").unwrap();
        // One reader observes the edit and prunes; the other cached before it.
        assert!(!second.binding(&ctx).await.unwrap().allows(&Capability::Drive));
        std::fs::write(&file, "version = 1\n[native]\ngrants = [\"drift\", \"drive\"]\n").unwrap();
        assert!(!second.binding(&ctx).await.unwrap().allows(&Capability::Drive), "the pruned entry does not return");
        assert!(!first.binding(&ctx).await.unwrap().allows(&Capability::Drive), "a stale cache does not revive it");
        assert!(!first.binding_checked(&ctx).await.unwrap().allows(&Capability::Drive));
    }

    /// A server whose `list_tools` waits for the test, so a prune can land
    /// while `list_visible_tools` is mid-flight.
    struct GatedServer {
        id: InstanceId,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        /// Registration lists tools once; only later listings wait.
        armed: Arc<std::sync::atomic::AtomicBool>,
        notif: tokio::sync::broadcast::Sender<crate::mcp::server_like::ServerNotification>,
    }

    #[async_trait::async_trait]
    impl crate::mcp::server_like::McpServerLike for GatedServer {
        fn instance_id(&self) -> &InstanceId {
            &self.id
        }
        async fn list_tools(&self, _ctx: &crate::mcp::CallContext) -> crate::mcp::McpResult<Vec<crate::mcp::types::KernelTool>> {
            if self.armed.load(std::sync::atomic::Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(vec![crate::mcp::types::KernelTool {
                instance: self.id.clone(),
                name: "t".into(),
                description: None,
                input_schema: serde_json::json!({ "type": "object" }),
            }])
        }
        async fn call_tool(
            &self,
            _params: crate::mcp::types::KernelCallParams,
            _ctx: &crate::mcp::CallContext,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> crate::mcp::McpResult<crate::mcp::types::KernelToolResult> {
            Ok(Default::default())
        }
        fn notifications(&self) -> tokio::sync::broadcast::Receiver<crate::mcp::server_like::ServerNotification> {
            self.notif.subscribe()
        }
    }

    /// Falsified by `list_visible_tools` caching the binding it read before
    /// a prune that landed while it listed tools.
    #[tokio::test]
    async fn a_listing_in_flight_cannot_recache_a_pruned_binding() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        // No sticky name for "t" yet, so the listing has a name to write back.
        let stored = caps(&["drift", "drive", "gated"]);
        rig.db.upsert_context_binding(ctx, &stored).unwrap();
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"drive\", \"gated\"]\n");
        let db = Arc::new(parking_lot::Mutex::new(rig.db));
        let broker = Arc::new(Broker::new());
        broker.set_db(db.clone()).await;
        let (entered, release) = (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
        let (notif, _) = tokio::sync::broadcast::channel(8);
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server = GatedServer { id: InstanceId::new("gated"), entered: entered.clone(), release: release.clone(), armed: armed.clone(), notif };
        broker.register_silently(Arc::new(server), crate::mcp::policy::InstancePolicy::default()).await.unwrap();
        armed.store(true, std::sync::atomic::Ordering::SeqCst);

        let mut listing = {
            let broker = broker.clone();
            tokio::spawn(async move { broker.list_visible_tools(ctx, &crate::mcp::CallContext::system_for_context(ctx)).await })
        };
        tokio::select! {
            _ = entered.notified() => {}
            done = &mut listing => panic!("the listing ended before it reached the server: {done:?}"),
            _ = tokio::time::sleep(std::time::Duration::from_secs(20)) => panic!("the listing never reached the server"),
        }
        let file = rig.root.path().join(&rig.name).join("authority.toml");
        std::fs::write(&file, "version = 1\n[native]\ngrants = [\"drift\", \"gated\"]\n").unwrap();
        assert!(!broker.binding(&ctx).await.unwrap().allows(&Capability::Drive), "the prune lands mid-listing");
        release.notify_one();
        let visible = tokio::time::timeout(std::time::Duration::from_secs(20), listing).await.expect("the listing finishes").unwrap().unwrap();
        assert_eq!(visible.len(), 1, "{visible:?}");

        std::fs::write(&file, "version = 1\n[native]\ngrants = [\"drift\", \"drive\", \"gated\"]\n").unwrap();
        assert!(!broker.binding(&ctx).await.unwrap().allows(&Capability::Drive), "the listing did not revive the pruned entry");
    }

    /// Falsified by a sticky-name write that is not compare-and-set: a reset
    /// that lands between the listing's read and its write is written back.
    #[tokio::test]
    async fn a_listing_cannot_revive_a_binding_reset_mid_write() {
        let mut rig = Rig::new();
        rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"gated\"]\n");
        let ctx = rig.context(false);
        rig.db.upsert_context_binding(ctx, &caps(&["drift", "gated"])).unwrap();
        let db = Arc::new(parking_lot::Mutex::new(rig.db));
        let broker = Arc::new(Broker::new());
        broker.set_db(db.clone()).await;
        let (notif, _) = tokio::sync::broadcast::channel(8);
        let server = GatedServer {
            id: InstanceId::new("gated"),
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            armed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            notif,
        };
        broker.register_silently(Arc::new(server), crate::mcp::policy::InstancePolicy::default()).await.unwrap();
        let reset_db = db.clone();
        *broker.sticky_write_hook.lock().unwrap() = Some(Box::new(move || {
            assert!(reset_db.lock().delete_context_binding(ctx).unwrap(), "the reset lands in the window");
        }));

        let ctx_call = crate::mcp::CallContext::system_for_context(ctx);
        let visible = tokio::time::timeout(std::time::Duration::from_secs(20), broker.list_visible_tools(ctx, &ctx_call))
            .await
            .expect("the listing finishes")
            .unwrap();
        assert_eq!(visible.len(), 1, "the listing itself still answers: {visible:?}");
        assert!(db.lock().get_context_binding(ctx).unwrap().is_none(), "the reset was written back");
        assert!(broker.binding(&ctx).await.is_none_or(|b| b.is_empty()), "the cache serves the revived binding");
    }

    /// Falsified by a revocation inserted before its label is parsed: a label
    /// that cannot be read would leave a row that fails every later read.
    #[test]
    fn a_revocation_that_does_not_parse_leaves_no_row() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        assert!(rig.db.add_binding_revocation(ctx, "builtin.file:").is_err());
        assert!(rig.db.record_binding_revocation(ctx, "builtin.file:").is_err());
        assert!(rig.db.stored_labels("context_binding_revocations", ctx).unwrap().is_empty());
    }

    /// Falsified by a revocation whose activation deletes are not one unit
    /// with its insert: a failed delete would leave the row recorded.
    #[test]
    fn a_failed_activation_delete_leaves_no_revocation() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.db.add_binding_activation(ctx, "builtin.file:read").unwrap();
        rig.db
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_activation_delete BEFORE DELETE ON context_binding_activations \
                 BEGIN SELECT RAISE(ABORT, 'simulated delete failure'); END;",
            )
            .unwrap();
        for result in [
            rig.db.add_binding_revocation(ctx, "builtin.file").map(|()| ()),
            rig.db.record_binding_revocation(ctx, "builtin.file").map(|_| ()),
        ] {
            let e = result.unwrap_err().to_string();
            assert!(e.contains("simulated delete failure"), "{e}");
            assert!(rig.db.stored_labels("context_binding_revocations", ctx).unwrap().is_empty(), "the row outlived the error");
            assert_eq!(rig.db.stored_labels("context_binding_activations", ctx).unwrap(), vec!["builtin.file:read".to_string()]);
        }
    }

    /// An unusable file is not an error to `settle_authority`; a prune the
    /// database cannot do is.
    #[test]
    fn settling_tolerates_an_unusable_file_but_not_a_failed_prune() {
        let mut rig = Rig::new();
        let ctx = rig.context(false);
        rig.write_file(FILE);
        rig.effective(ctx);
        assert!(rig.latched());
        rig.write_file("this is not toml [[[");
        rig.db.settle_authority(rig.performer).expect("an unusable file is refused at the check, not at settle");
        rig.write_file(FILE);
        rig.db.settle_authority(rig.performer).unwrap();
        rig.db.conn.execute_batch("DROP TABLE context_binding_activations").unwrap();
        rig.write_file("version = 1\n[native]\ngrants = []\n");
        let e = rig.db.settle_authority(rig.performer).unwrap_err().to_string();
        assert!(e.contains("could not be cleared"), "{e}");
    }

    /// An unmappable name (`..`) fails closed and never latches.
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
        assert!(b.ceiling.is_some() && !b.allows(&Capability::Drive), "unmappable name fails closed");
        assert!(!rig.latched());
    }
}

/// Falsified by a binding write that does not advance the generation: the
/// broker would keep serving a copy cached before a refresh or rebind.
#[test]
fn every_binding_write_advances_the_generation() {
    let mut db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let ctx = make_context_row(Some("binding-generation"));
    insert_context_with_doc(&db, &ctx, ws_id);
    let binding = binding_with(&["builtin.block"], &[]);

    let start = db.binding_generation(ctx.context_id);
    db.upsert_context_binding(ctx.context_id, &binding).unwrap();
    let after_upsert = db.binding_generation(ctx.context_id);
    assert!(after_upsert > start, "upsert_context_binding");
    db.upsert_context_binding_and_basis(ctx.context_id, &binding, &ContextToolBinding::new()).unwrap();
    let after_basis = db.binding_generation(ctx.context_id);
    assert!(after_basis > after_upsert, "upsert_context_binding_and_basis");
    db.write_initial_binding(ctx.context_id, &binding).unwrap();
    let after_initial = db.binding_generation(ctx.context_id);
    assert!(after_initial > after_basis, "write_initial_binding");
    assert!(db.delete_context_binding(ctx.context_id).unwrap());
    assert!(db.binding_generation(ctx.context_id) > after_initial, "delete_context_binding");
}

/// Falsified by a prune that cuts stored entries without advancing the
/// generation: a broker copy cached before the prune would be served after it.
#[test]
fn a_prune_that_cuts_entries_advances_the_generation() {
    let mut rig = authority::Rig::new();
    let ctx = rig.context(false);
    rig.write_file("version = 1\n[native]\ngrants = [\"drift\", \"drive\", \"cc\", \"*\"]\n");
    rig.effective(ctx);
    let before = rig.db.binding_generation(ctx);
    rig.write_file("version = 1\n[native]\ngrants = [\"drift\"]\n");
    let pruned = rig.effective(ctx);
    assert!(!pruned.allows(&crate::mcp::Capability::Drive));
    assert!(rig.db.binding_generation(ctx) > before, "the prune did not advance the generation");
    // A check that cuts nothing leaves it alone.
    let settled = rig.db.binding_generation(ctx);
    rig.effective(ctx);
    assert_eq!(rig.db.binding_generation(ctx), settled);
}
