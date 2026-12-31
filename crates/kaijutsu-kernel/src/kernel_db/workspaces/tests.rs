use super::*;

#[test]
fn workspace_lifecycle() {
    let db = KernelDb::temporary().unwrap();
    let creator = PrincipalId::new();
    let now = now_millis();

    let ws = WorkspaceRow {
        workspace_id: WorkspaceId::new(),
                    label: "kaijutsu".into(),
        description: Some("Main project".into()),
        created_at: now,
        created_by: creator,
        archived_at: None,
    };

    db.insert_workspace(&ws).unwrap();

    // Add paths
    let p1 = WorkspacePathRow {
        workspace_id: ws.workspace_id,
        path: "/home/user/src/kaijutsu".into(),
        read_only: false,
        created_at: now,
    };
    let p2 = WorkspacePathRow {
        workspace_id: ws.workspace_id,
        path: "/home/user/src/kaish".into(),
        read_only: false,
        created_at: now,
    };
    db.insert_workspace_path(&p1).unwrap();
    db.insert_workspace_path(&p2).unwrap();

    // List paths
    let paths = db.list_workspace_paths(ws.workspace_id).unwrap();
    assert_eq!(paths.len(), 2);

    // Archive workspace
    assert!(db.archive_workspace(ws.workspace_id).unwrap());
    let active = db.list_workspaces().unwrap();
    assert!(active.is_empty());
}

#[test]
fn workspace_soft_delete() {
    let db = KernelDb::temporary().unwrap();
    let creator = PrincipalId::new();
    let now = now_millis();

    let ws = WorkspaceRow {
        workspace_id: WorkspaceId::new(),
                    label: "project".into(),
        description: None,
        created_at: now,
        created_by: creator,
        archived_at: None,
    };
    db.insert_workspace(&ws).unwrap();

    // Create context referencing this workspace
    let mut ctx = make_context_row(Some("ctx-ws"));
    ctx.workspace_id = Some(ws.workspace_id);
    insert_context_with_doc(&db, &ctx, ws.workspace_id);

    // Archive workspace
    db.archive_workspace(ws.workspace_id).unwrap();

    // Context still references the workspace
    let loaded = db.get_context(ctx.context_id).unwrap().unwrap();
    assert_eq!(loaded.workspace_id, Some(ws.workspace_id));

    // get_workspace still returns it (it's archived, not deleted)
    let loaded_ws = db.get_workspace(ws.workspace_id).unwrap().unwrap();
    assert!(loaded_ws.archived_at.is_some());
}

#[test]
fn workspace_path_read_only_roundtrip() {
    let db = KernelDb::temporary().unwrap();
    let creator = PrincipalId::new();
    let now = now_millis();

    let ws = WorkspaceRow {
        workspace_id: WorkspaceId::new(),
                    label: "ro-test".into(),
        description: None,
        created_at: now,
        created_by: creator,
        archived_at: None,
    };
    db.insert_workspace(&ws).unwrap();

    let rw = WorkspacePathRow {
        workspace_id: ws.workspace_id,
        path: "/home/user/src".into(),
        read_only: false,
        created_at: now,
    };
    let ro = WorkspacePathRow {
        workspace_id: ws.workspace_id,
        path: "/home/user/docs".into(),
        read_only: true,
        created_at: now,
    };
    db.insert_workspace_path(&rw).unwrap();
    db.insert_workspace_path(&ro).unwrap();

    let paths = db.list_workspace_paths(ws.workspace_id).unwrap();
    assert_eq!(paths.len(), 2);
    // Ordered by path
    assert_eq!(paths[0].path, "/home/user/docs");
    assert!(paths[0].read_only);
    assert_eq!(paths[1].path, "/home/user/src");
    assert!(!paths[1].read_only);
}

#[test]
fn context_workspace_paths_bound() {
    let db = KernelDb::temporary().unwrap();
    let creator = PrincipalId::new();
    let now = now_millis();

    let ws = WorkspaceRow {
        workspace_id: WorkspaceId::new(),
                    label: "project".into(),
        description: None,
        created_at: now,
        created_by: creator,
        archived_at: None,
    };
    db.insert_workspace(&ws).unwrap();

    db.insert_workspace_path(&WorkspacePathRow {
        workspace_id: ws.workspace_id,
        path: "/home/user/src/project".into(),
        read_only: false,
        created_at: now,
    })
    .unwrap();
    db.insert_workspace_path(&WorkspacePathRow {
        workspace_id: ws.workspace_id,
        path: "/home/user/docs".into(),
        read_only: true,
        created_at: now,
    })
    .unwrap();

    // Create context with workspace bound
    let mut ctx = make_context_row(Some("bound"));
    ctx.workspace_id = Some(ws.workspace_id);
    insert_context_with_doc(&db, &ctx, ws.workspace_id);

    let paths = db.context_workspace_paths(ctx.context_id).unwrap();
    let paths = paths.unwrap();
    assert_eq!(paths.len(), 2);
}

#[test]
fn context_workspace_paths_unbound() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let ctx = make_context_row(Some("unbound"));
    insert_context_with_doc(&db, &ctx, ws_id);

    let paths = db.context_workspace_paths(ctx.context_id).unwrap();
    assert!(paths.is_none());
}

#[test]
fn check_workspace_path_unbound_context() {
    let db = KernelDb::temporary().unwrap();
    let ws_id = setup_test_db(&db);
    let ctx = make_context_row(Some("unbound"));
    insert_context_with_doc(&db, &ctx, ws_id);

    // Unbound context → None (no restriction)
    let result = db
        .check_workspace_path(ctx.context_id, "/anywhere")
        .unwrap();
    assert!(result.is_none());
}

#[test]
fn check_workspace_path_allowed_rw() {
    let db = KernelDb::temporary().unwrap();
    let creator = PrincipalId::new();
    let now = now_millis();

    let ws = WorkspaceRow {
        workspace_id: WorkspaceId::new(),
                    label: "proj".into(),
        description: None,
        created_at: now,
        created_by: creator,
        archived_at: None,
    };
    db.insert_workspace(&ws).unwrap();
    db.insert_workspace_path(&WorkspacePathRow {
        workspace_id: ws.workspace_id,
        path: "/home/user/src/kaijutsu".into(),
        read_only: false,
        created_at: now,
    })
    .unwrap();

    let mut ctx = make_context_row(Some("bound"));
    ctx.workspace_id = Some(ws.workspace_id);
    insert_context_with_doc(&db, &ctx, ws.workspace_id);

    // Path inside workspace rw path → Some(false)
    let result = db
        .check_workspace_path(ctx.context_id, "/home/user/src/kaijutsu/src/main.rs")
        .unwrap();
    assert_eq!(result, Some(false));
}

#[test]
fn check_workspace_path_allowed_ro() {
    let db = KernelDb::temporary().unwrap();
    let creator = PrincipalId::new();
    let now = now_millis();

    let ws = WorkspaceRow {
        workspace_id: WorkspaceId::new(),
                    label: "proj".into(),
        description: None,
        created_at: now,
        created_by: creator,
        archived_at: None,
    };
    db.insert_workspace(&ws).unwrap();
    db.insert_workspace_path(&WorkspacePathRow {
        workspace_id: ws.workspace_id,
        path: "/home/user/docs".into(),
        read_only: true,
        created_at: now,
    })
    .unwrap();

    let mut ctx = make_context_row(Some("bound"));
    ctx.workspace_id = Some(ws.workspace_id);
    insert_context_with_doc(&db, &ctx, ws.workspace_id);

    // Path inside workspace ro path → Some(true)
    let result = db
        .check_workspace_path(ctx.context_id, "/home/user/docs/README.md")
        .unwrap();
    assert_eq!(result, Some(true));
}

#[test]
fn check_workspace_path_outside_scope() {
    let db = KernelDb::temporary().unwrap();
    let creator = PrincipalId::new();
    let now = now_millis();

    let ws = WorkspaceRow {
        workspace_id: WorkspaceId::new(),
                    label: "proj".into(),
        description: None,
        created_at: now,
        created_by: creator,
        archived_at: None,
    };
    db.insert_workspace(&ws).unwrap();
    db.insert_workspace_path(&WorkspacePathRow {
        workspace_id: ws.workspace_id,
        path: "/home/user/src/kaijutsu".into(),
        read_only: false,
        created_at: now,
    })
    .unwrap();

    let mut ctx = make_context_row(Some("bound"));
    ctx.workspace_id = Some(ws.workspace_id);
    insert_context_with_doc(&db, &ctx, ws.workspace_id);

    // Path outside all workspace paths → Validation error
    let err = db
        .check_workspace_path(ctx.context_id, "/etc/passwd")
        .unwrap_err();
    assert!(matches!(err, KernelDbError::Validation(_)));
}

#[test]
fn check_workspace_path_longest_prefix() {
    let db = KernelDb::temporary().unwrap();
    let creator = PrincipalId::new();
    let now = now_millis();

    let ws = WorkspaceRow {
        workspace_id: WorkspaceId::new(),
                    label: "proj".into(),
        description: None,
        created_at: now,
        created_by: creator,
        archived_at: None,
    };
    db.insert_workspace(&ws).unwrap();
    db.insert_workspace_path(&WorkspacePathRow {
        workspace_id: ws.workspace_id,
        path: "/home/user/src".into(),
        read_only: false,
        created_at: now,
    })
    .unwrap();
    db.insert_workspace_path(&WorkspacePathRow {
        workspace_id: ws.workspace_id,
        path: "/home/user/src/kaijutsu/docs".into(),
        read_only: true,
        created_at: now,
    })
    .unwrap();

    let mut ctx = make_context_row(Some("bound"));
    ctx.workspace_id = Some(ws.workspace_id);
    insert_context_with_doc(&db, &ctx, ws.workspace_id);

    // /home/user/src/kaijutsu/src → matches /home/user/src (rw)
    assert_eq!(
        db.check_workspace_path(ctx.context_id, "/home/user/src/kaijutsu/src/main.rs")
            .unwrap(),
        Some(false),
    );

    // /home/user/src/kaijutsu/docs/README.md → matches /home/user/src/kaijutsu/docs (ro, longer prefix)
    assert_eq!(
        db.check_workspace_path(ctx.context_id, "/home/user/src/kaijutsu/docs/README.md")
            .unwrap(),
        Some(true),
    );
}

#[test]
fn project_discovery_is_bound_to_the_active_project_grant() {
    let db = KernelDb::temporary().unwrap();
    let default = setup_test_db(&db);
    let [owner, reviewer, outsider] = seed_characters(&db, &["owner", "reviewer", "outsider"])[..] else { unreachable!() };
    db.update_character_root(owner, true).unwrap();
    let console = supervisor_ctx_row(&db, default, "console", None, Some(owner));

    let fingerprint = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let project = |label: &str, cwd: &str| {
        let id = WorkspaceId::new();
        db.insert_workspace(&WorkspaceRow {
            workspace_id: id,
            label: label.into(),
            description: None,
            created_at: now_millis(),
            created_by: owner,
            archived_at: None,
        }).unwrap();
        db.conn.execute(
            "INSERT INTO workspace_projects
                (workspace_id, revision, fingerprint, export, generation, start_rel_cwd, accepted_root, accepted_profile)
             VALUES (?1, 1, ?2, 'files', 'fixture-v1', ?3, '/work/export', 'exec')",
            params![blob_param(id.as_bytes()), fingerprint, cwd],
        ).unwrap();
        id
    };
    let files = project("files", "checkouts/review");
    let other = project("other", "checkouts/other");
    let member = supervisor_ctx_row(&db, default, "reviewer", Some(&console), Some(reviewer));
    let origin_only = supervisor_ctx_row(&db, files, "outsider", Some(&console), Some(outsider));
    let grant_read = || {
        db.conn.execute(
            "INSERT INTO workspace_project_use (workspace_id, lineage_root, performer, operations, grant_id)
             VALUES (?1, ?2, ?3, 1, randomblob(16))",
            params![blob_param(files.as_bytes()), blob_param(owner.as_bytes()), blob_param(reviewer.as_bytes())],
        ).unwrap();
    };
    grant_read();

    let discover = |selector, context_id| {
        db.resolve_project(selector, ProjectAction::Discover { context_id }).unwrap()
    };
    let resolved = discover(ProjectSelector::Label("files"), member.context_id)
        .expect("the reviewer has a current grant on the project named files");
    assert_eq!(resolved.workspace_id, files);
    assert_eq!(resolved.revision, 1);
    assert_eq!(resolved.start_rel_cwd, "checkouts/review");
    let pin = resolved.pinned_export.unwrap();
    assert_eq!(pin.fingerprint, fingerprint);
    assert_eq!(pin.export, "files");
    assert_eq!(pin.generation, "fixture-v1");
    assert_eq!(pin.accepted_root, "/work/export");
    assert_eq!(pin.accepted_profile, kaijutsu_types::kaishd::Profile::Exec);
    assert_eq!(resolved.operations, 1);
    assert!(discover(ProjectSelector::Id(other), member.context_id).is_none());
    assert!(discover(ProjectSelector::Id(default), member.context_id).is_none());
    assert!(discover(ProjectSelector::Id(files), origin_only.context_id).is_none());

    db.conn.execute(
        "DELETE FROM workspace_project_use WHERE workspace_id = ?1 AND performer = ?2",
        params![blob_param(files.as_bytes()), blob_param(reviewer.as_bytes())],
    ).unwrap();
    assert!(discover(ProjectSelector::Label("files"), member.context_id).is_none());

    grant_read();
    assert!(discover(ProjectSelector::Id(files), member.context_id).is_some());
    assert!(db.archive_workspace(files).unwrap());
    assert!(discover(ProjectSelector::Id(files), member.context_id).is_none());
}

struct Placement {
    db: KernelDb,
    project: WorkspaceId,
    root: PrincipalId,
    lead: ContextRow,
    worker: ContextRow,
}

impl Placement {
    fn new() -> Self {
        let db = KernelDb::temporary().unwrap();
        let default = setup_test_db(&db);
        let [root, supervisor, builder] = seed_characters(&db, &["owner", "lead", "builder"])[..] else { unreachable!() };
        db.update_character_root(root, true).unwrap();
        let console = supervisor_ctx_row(&db, default, "console", None, Some(root));
        let lead = supervisor_ctx_row(&db, default, "lead", Some(&console), Some(supervisor));
        let worker = supervisor_ctx_row(&db, default, "builder", Some(&lead), Some(builder));
        let project = db.get_or_create_builtin_workspace("demo", "Demo", root).unwrap();
        db.conn.execute(
            r#"INSERT INTO workspace_projects
               (workspace_id, revision, fingerprint, export, generation, accepted_root, accepted_profile, start_rel_cwd, defaults_json)
               VALUES (?1, 1, 'provider', 'src', 'g1', '/work', 'exec', 'demo', '{"MODE":"original"}')"#,
            params![blob_param(project.as_bytes())],
        ).unwrap();
        db.conn.execute(
            "INSERT INTO workspace_project_place (workspace_id, lineage_root, placer, worker) VALUES (?1, ?2, ?3, ?4)",
            params![blob_param(project.as_bytes()), blob_param(root.as_bytes()),
                    blob_param(supervisor.as_bytes()), blob_param(builder.as_bytes())],
        ).unwrap();
        Self { db, project, root, lead, worker }
    }

    fn grant(&self, row: &ContextRow, operations: u8) {
        self.db.conn.execute(
            "INSERT INTO workspace_project_use (workspace_id, lineage_root, performer, operations, grant_id)
             VALUES (?1, ?2, ?3, ?4, randomblob(16))",
            params![blob_param(self.project.as_bytes()), blob_param(self.root.as_bytes()),
                    blob_param(row.performer.unwrap().as_bytes()), operations],
        ).unwrap();
    }

    fn proposal(&self) -> Option<ResolvedProject> {
        let action = ProjectAction::Place { supervisor: self.lead.context_id, worker: self.worker.performer.unwrap() };
        self.db.resolve_project(ProjectSelector::Id(self.project), action).unwrap()
    }
}

#[test]
fn project_placement_needs_separate_membership_and_rechecks_at_commit() {
    let f = Placement::new();
    assert!(f.proposal().is_none());
    f.grant(&f.lead, 0);
    assert!(f.proposal().is_none(), "placing a worker does not grant it use");
    f.grant(&f.worker, 7);
    let proposal = f.proposal().expect("both members and the placement grant are present");
    assert_eq!(proposal.operations, 7);
    let child = f.worker.context_id;
    let admit = |project| f.db.in_transaction(|db| db.admit_project(child, project));
    f.db.conn.execute("UPDATE workspace_projects SET revision = 2", []).unwrap();
    assert!(admit(&proposal).is_err(), "a configuration edit must invalidate preflight");
    let fresh = f.proposal().unwrap();
    f.db.conn.execute("DELETE FROM workspace_project_place", []).unwrap();
    assert!(f.proposal().is_none());
    assert!(admit(&fresh).is_err());
    assert!(f.db.execution_binding(child).unwrap().is_none());
    assert!(f.db.project_access(child).unwrap().is_none());
}

#[test]
fn project_admission_snapshots_defaults_and_never_revives_a_grant() {
    let f = Placement::new();
    f.grant(&f.lead, 0);
    f.grant(&f.worker, 1);
    let proposal = f.proposal().expect("the reviewer can join with read access");
    let child = f.worker.context_id;
    f.db.in_transaction(|db| db.admit_project(child, &proposal)).unwrap();
    assert_eq!(f.db.execution_rel_cwd(child).unwrap().as_deref(), Some("demo"));
    assert!(f.db.context_workspace_paths(child).unwrap().is_none());
    f.db.conn.execute("UPDATE workspace_projects SET revision = 2, defaults_json = '{}'", []).unwrap();
    let access = f.db.project_access(child).unwrap().unwrap();
    assert_eq!((access.admitted_revision, access.grant_id, access.operations), (1, proposal.grant_id, 1));
    let snapshot: String = f.db.conn.query_row("SELECT defaults_json FROM context_project", [], |row| row.get(0)).unwrap();
    assert_eq!(snapshot, r#"{"MODE":"original"}"#);
    f.db.conn.execute("DELETE FROM workspace_project_use WHERE operations = 1", []).unwrap();
    assert!(f.db.project_access(child).is_err());
    f.grant(&f.worker, 1);
    assert_ne!(f.proposal().unwrap().grant_id, proposal.grant_id);
    assert!(f.db.project_access(child).is_err(), "a regrant needs fresh admission");
}

#[test]
fn project_exports_merge_the_snapshot_below_explicit_context_settings() {
    let f = Placement::new();
    f.grant(&f.lead, 0);
    f.grant(&f.worker, 7);
    let child = f.worker.context_id;
    let proposal = f.proposal().unwrap();
    f.db.in_transaction(|db| db.admit_project(child, &proposal)).unwrap();
    f.db.conn.execute("UPDATE workspace_projects SET revision = 2, defaults_json = '{}'", []).unwrap();
    let mode = || f.db.get_context_exports(child).unwrap().into_iter()
        .filter(|row| row.key == "MODE").map(|row| row.value).collect::<Vec<_>>();
    assert_eq!(mode(), ["original"], "new defaults must not alter a running context");
    assert!(f.db.get_context_env(child).unwrap().is_empty(), "defaults are not explicit settings");
    f.db.set_context_env(child, "MODE", "override").unwrap();
    assert_eq!(mode(), ["override"]);
    f.db.delete_context_env(child, "MODE").unwrap();
    assert_eq!(mode(), ["original"]);
}

#[test]
fn project_defaults_cannot_override_the_provider_or_invocation() {
    let f = Placement::new();
    f.grant(&f.lead, 0);
    f.grant(&f.worker, 7);
    let child = f.worker.context_id;
    for bad in [
        r#"{"HOME":"/work/other"}"#, r#"{"KJ_TURN":"old"}"#, r#"{"BAD KEY":"bad"}"#,
        r#"{"SSH_AUTH_SOCK":"/work/agent"}"#, r#"{"MODE":"broken\u0000value"}"#, "[]",
    ] {
        f.db.conn.execute("UPDATE workspace_projects SET revision = revision + 1, defaults_json = ?1", [bad]).unwrap();
        let proposal = f.proposal().unwrap();
        assert!(f.db.in_transaction(|db| db.admit_project(child, &proposal)).is_err(), "accepted {bad}");
        assert!(f.db.project_access(child).unwrap().is_none());
        assert!(f.db.execution_binding(child).unwrap().is_none());
    }
}

#[test]
fn a_providerless_project_never_grants_local_execution_or_path_access() {
    let f = Placement::new();
    f.db.conn.execute(
        "UPDATE workspace_projects SET revision = 2, export_revision = 2,
         fingerprint = NULL, export = NULL, generation = NULL,
         accepted_root = NULL, accepted_profile = NULL, start_rel_cwd = '', defaults_json = '{}'",
        [],
    ).unwrap();
    f.grant(&f.lead, 0);
    f.grant(&f.worker, 0);
    let child = f.worker.context_id;
    let proposal = f.proposal().unwrap();
    f.db.in_transaction(|db| db.admit_project(child, &proposal)).unwrap();
    assert!(f.db.project_access(child).unwrap().unwrap().pinned_export.is_none());
    assert!(f.db.execution_binding(child).unwrap().is_none());
    assert!(f.db.require_local_execution(child).is_err(), "board membership is not a local shell");
    assert!(f.db.check_workspace_path(child, "/work/decoy").is_err());
    assert!(f.db.require_local_execution(f.lead.context_id).is_ok());
    f.db.conn.execute("DELETE FROM workspace_project_use", []).unwrap();
    assert!(f.db.require_local_execution(child).is_err());
    assert!(f.db.check_workspace_path(child, "/work/decoy").is_err());
}

#[test]
fn project_updates_cannot_retarget_existing_admissions() {
    let f = Placement::new();
    f.grant(&f.lead, 0);
    f.grant(&f.worker, 1);
    let child = f.worker.context_id;
    let proposal = f.proposal().unwrap();
    f.db.in_transaction(|db| db.admit_project(child, &proposal)).unwrap();
    for update in [
        "UPDATE workspace_projects SET accepted_root = '/work/other'",
        "UPDATE workspace_projects SET revision = 2, accepted_profile = 'read_only'",
        "UPDATE workspace_projects SET revision = 2, export_revision = 2, accepted_root = '/work/other'",
        "UPDATE workspace_projects SET revision = 2, generation = 'g2'",
        "UPDATE workspace_project_use SET operations = 7 WHERE operations = 1",
    ] {
        assert!(f.db.conn.execute(update, []).is_err(), "silently retargeted an admission: {update}");
    }
    f.db.conn.execute(
        "UPDATE workspace_projects SET revision = 2, export_revision = 2, generation = 'g2', accepted_root = '/work/other'",
        [],
    ).unwrap();
    assert!(f.db.project_access(child).is_err());
    assert!(f.db.conn.execute("UPDATE workspace_projects SET revision = 3, export_revision = 1", []).is_err());
}

#[test]
fn an_admitted_grant_id_cannot_be_recycled_after_revocation() {
    let f = Placement::new();
    f.grant(&f.lead, 0);
    f.grant(&f.worker, 1);
    let child = f.worker.context_id;
    let proposal = f.proposal().unwrap();
    f.db.in_transaction(|db| db.admit_project(child, &proposal)).unwrap();
    f.db.conn.execute("DELETE FROM workspace_project_use WHERE operations = 1", []).unwrap();
    let restored = f.db.conn.execute(
        "INSERT INTO workspace_project_use (workspace_id, lineage_root, performer, operations, grant_id)
         SELECT workspace_id, admitted_lineage_root, ?1, 1, admitted_grant_id FROM context_project",
        params![blob_param(f.worker.performer.unwrap().as_bytes())],
    );
    assert!(restored.is_err(), "reused a grant that still identifies an existing admission");
    assert!(f.db.project_access(child).is_err());
}

#[test]
fn project_access_distinguishes_stale_admission_from_no_project() {
    let f = Placement::new();
    f.grant(&f.worker, 7);
    let child = f.worker.context_id;
    f.db.conn.execute(
        "INSERT INTO context_project
         (context_id, workspace_id, admitted_revision, admitted_grant_id, admitted_lineage_root, admitted_by)
         SELECT ?1, workspace_id, 1, grant_id, lineage_root, ?2 FROM workspace_project_use",
        params![blob_param(child.as_bytes()), blob_param(f.lead.performer.unwrap().as_bytes())],
    ).unwrap();
    assert!(f.db.project_access(child).is_err(), "missing execution must never mean local");
    let binding = crate::execution::Binding {
        provider: "provider".into(), fingerprint: "provider".into(), workspace: "src".into(), generation: "g1".into(),
    };
    f.db.insert_execution_binding(child, &binding).unwrap();
    let access = f.db.project_access(child).expect("valid pinned admission").unwrap();
    assert_eq!(access.workspace_id, f.project);
    assert!(f.db.project_access(f.lead.context_id).unwrap().is_none());
    f.db.conn.execute("UPDATE context_execution SET generation = 'g2'", []).unwrap();
    assert!(f.db.project_access(child).is_err());
    f.db.conn.execute("UPDATE context_execution SET generation = 'g1'", []).unwrap();
    f.db.conn.execute("UPDATE workspace_projects SET revision = 3, export_revision = 3", []).unwrap();
    assert!(f.db.project_access(child).is_err(), "restoring an old pin must not reactivate an old admission");
}

impl Placement {
    /// Grant the lead zero operations and the worker full operations, then
    /// admit the worker to the project with the fixture's stored defaults.
    fn admit_worker(&self) -> ResolvedProject {
        self.grant(&self.lead, 0);
        self.grant(&self.worker, 7);
        let proposal = self.proposal().expect("worker is placed and granted");
        let child = self.worker.context_id;
        self.db.in_transaction(|db| db.admit_project(child, &proposal)).unwrap();
        assert_eq!(
            self.db.project_access(child).unwrap().map(|a| a.grant_id),
            Some(proposal.grant_id),
            "fixture admitted the worker"
        );
        proposal
    }
}

/// A fork of an admitted same-performer, same-lineage context inherits its
/// admission, stored defaults snapshot, execution binding and relative cwd.
/// Later edits to the project's defaults must not resnapshot the child.
#[test]
fn fork_inherits_project_admission_snapshot_binding_and_relative_cwd() {
    let mut f = Placement::new();
    let proposal = f.admit_worker();
    let source = f.worker.context_id;
    let source_binding = f.db.execution_binding(source).unwrap().expect("admission writes a binding");
    assert_eq!(f.db.execution_rel_cwd(source).unwrap().as_deref(), Some("demo"));
    f.db.set_context_env(source, "EXTRA", "kept").unwrap();

    // A later defaults edit advances the project but keeps export_revision 1.
    // The source admission remains valid, and the fork must copy its snapshot.
    f.db.conn.execute(
        "UPDATE workspace_projects SET revision = 2, defaults_json = '{\"MODE\":\"changed\"}'",
        [],
    ).unwrap();
    let source_access = f.db.project_access(source).unwrap().expect("source admission survives defaults edit");
    let default_ws = setup_test_db(&f.db);
    let mut child = make_context_row(Some("builder-fork"));
    child.forked_from = Some(source);
    f.db.insert_forked_context(&child, default_ws, source, None)
        .expect("fork of a valid project admission succeeds");
    let child_id = child.context_id;

    let child_access = f.db.project_access(child_id).unwrap().expect("fork inherits project admission");
    assert_eq!(child_access.workspace_id, source_access.workspace_id);
    assert_eq!(child_access.admitted_revision, source_access.admitted_revision);
    assert_eq!(child_access.grant_id, proposal.grant_id);
    assert_eq!(child_access.operations, source_access.operations);
    assert_eq!(child_access.pinned_export, source_access.pinned_export);
    let snapshot: String = f.db.conn.query_row(
        "SELECT defaults_json FROM context_project WHERE context_id = ?1",
        params![blob_param(child_id.as_bytes())],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(snapshot, r#"{"MODE":"original"}"#, "fork inherits the stored defaults, not a resnapshot");
    assert_eq!(f.db.project_defaults(child_id).unwrap().get("MODE").map(String::as_str), Some("original"));
    let exports = f.db.get_context_exports(child_id).unwrap();
    assert!(exports.iter().any(|r| r.key == "MODE" && r.value == "original"), "defaults snapshot exports: {exports:?}");
    assert!(exports.iter().any(|r| r.key == "EXTRA" && r.value == "kept"), "explicit env survives: {exports:?}");
    assert_eq!(f.db.execution_binding(child_id).unwrap(), Some(source_binding));
    assert_eq!(f.db.execution_rel_cwd(child_id).unwrap().as_deref(), Some("demo"));
}

/// Revoking the worker's grant before the fork copy refuses the whole fork:
/// no child context, document, binding or admission row survives.
#[test]
fn fork_refuses_revoked_project_admission_without_partial_child() {
    let mut f = Placement::new();
    f.admit_worker();
    let source = f.worker.context_id;
    let performer = f.worker.performer.unwrap();
    f.db.conn.execute(
        "DELETE FROM workspace_project_use WHERE workspace_id = ?1 AND performer = ?2",
        params![blob_param(f.project.as_bytes()), blob_param(performer.as_bytes())],
    ).unwrap();
    assert!(f.db.project_access(source).is_err(), "revoked admission is stale before fork");

    let default_ws = setup_test_db(&f.db);
    let mut child = make_context_row(Some("builder-revoked-fork"));
    child.forked_from = Some(source);
    let err = f.db.insert_forked_context(&child, default_ws, source, None)
        .expect_err("fork must refuse a revoked project admission");
    let msg = err.to_string();
    assert!(msg.contains("project") || msg.contains("admission"), "unexpected refusal: {msg}");
    assert!(f.db.get_context(child.context_id).unwrap().is_none(), "no partial child context");
    assert!(f.db.get_document(child.context_id).unwrap().is_none(), "no partial child document");
    assert!(f.db.execution_binding(child.context_id).unwrap().is_none(), "no partial child binding");
    assert!(f.db.project_access(child.context_id).unwrap().is_none(), "no partial child admission");
}

/// Changing the source's lineage root before the fork copy refuses the fork
/// instead of copying an admission that no longer matches the lineage.
#[test]
fn fork_refuses_changed_lineage_root_without_partial_child() {
    let mut f = Placement::new();
    f.admit_worker();
    let source = f.worker.context_id;
    let default_ws = setup_test_db(&f.db);
    let [other_root] = seed_characters(&f.db, &["other-owner"])[..] else { unreachable!() };
    f.db.update_character_root(other_root, true).unwrap();
    let other_console = supervisor_ctx_row(&f.db, default_ws, "other-console", None, Some(other_root));
    f.db.set_context_supervisor(source, Some(other_console.context_id)).unwrap();
    assert!(f.db.project_access(source).is_err(), "changed lineage root makes admission stale");

    let mut child = make_context_row(Some("builder-wrong-root"));
    child.forked_from = Some(source);
    let err = f.db.insert_forked_context(&child, default_ws, source, None)
        .expect_err("fork must refuse a changed lineage root");
    let msg = err.to_string();
    assert!(msg.contains("project") || msg.contains("admission"), "unexpected refusal: {msg}");
    assert!(f.db.get_context(child.context_id).unwrap().is_none(), "no partial child context");
    assert!(f.db.get_document(child.context_id).unwrap().is_none(), "no partial child document");
    assert!(f.db.project_access(child.context_id).unwrap().is_none(), "no partial child admission");
}

/// A project admission whose pinned execution binding is missing must refuse
/// the fork rather than copy an admission without its execution location.
#[test]
fn fork_refuses_missing_project_binding_without_partial_child() {
    let mut f = Placement::new();
    f.admit_worker();
    let source = f.worker.context_id;
    f.db.conn.execute(
        "DELETE FROM context_execution WHERE context_id = ?1",
        params![blob_param(source.as_bytes())],
    ).unwrap();
    assert!(f.db.project_access(source).is_err(), "missing binding makes admission stale");

    let default_ws = setup_test_db(&f.db);
    let mut child = make_context_row(Some("builder-unbound-fork"));
    child.forked_from = Some(source);
    let err = f.db.insert_forked_context(&child, default_ws, source, None)
        .expect_err("fork must refuse missing project binding");
    let msg = err.to_string();
    assert!(msg.contains("project") || msg.contains("admission") || msg.contains("binding"), "unexpected refusal: {msg}");
    assert!(f.db.get_context(child.context_id).unwrap().is_none(), "no partial child context");
    assert!(f.db.get_document(child.context_id).unwrap().is_none(), "no partial child document");
    assert!(f.db.project_access(child.context_id).unwrap().is_none(), "no partial child admission");
}
