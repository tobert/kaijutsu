//! Project and legacy path workspace commands.

use std::collections::BTreeMap;

use clap::{Args, Parser, Subcommand, ValueEnum};
use kaijutsu_types::WorkspaceId;

use crate::kernel_db::{PinnedProjectExport, VisibleWorkspace, WorkspacePathRow, WorkspaceRow};

use super::{KjCaller, KjDispatcher, KjResult};

/// Shared by discovery and context info. The grant describes the performer;
/// the profile describes the export, even when it is offline.
#[derive(serde::Serialize)]
pub(crate) struct ProjectSummary<'a> {
    pub label: &'a str,
    pub access: &'static str,
    pub status: &'static str,
    pub profile: Option<&'static str>,
}

impl<'a> ProjectSummary<'a> {
    pub(crate) fn new(label: &'a str, operations: u8, pin: Option<&PinnedProjectExport>, online: bool) -> Self {
        let profile = pin.map(|p| p.accepted_profile.as_str());
        let status = match (profile, online) {
            (None, _) => "board_only",
            (_, true) => "available",
            _ => "unavailable",
        };
        let access = match (operations, profile) {
            (7, Some("exec")) => "writable",
            (1, Some(_)) => "read_only",
            _ => "member",
        };
        Self { label, status, access, profile }
    }

    pub(super) fn line(&self) -> String {
        format!("Project: {} ({}, {})", self.label, self.access, self.status)
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "workspace",
    visible_alias = "ws",
    about = "Discover projects and manage project grants or legacy path workspaces",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct WorkspaceArgs {
    #[command(subcommand)]
    command: WorkspaceCommand,
}

#[derive(Subcommand, Debug)]
enum WorkspaceCommand {
    /// List visible projects and legacy path workspaces.
    #[command(alias = "ls")]
    List,
    /// Show your project access and provider status, or a legacy workspace's paths.
    Show {
        /// Workspace label
        label: String,
    },
    /// Create a workspace with optional description and initial paths.
    #[command(alias = "new")]
    Create {
        /// Workspace label
        label: String,
        /// Description text
        #[arg(long, alias = "description")]
        desc: Option<String>,
        /// Initial path (repeatable)
        #[arg(long)]
        path: Vec<String>,
    },
    /// Add a path to an existing workspace.
    Add {
        /// Workspace label
        label: String,
        /// Path to add
        path: String,
        /// Mark the path read-only
        #[arg(long)]
        read_only: bool,
    },
    /// Bind a workspace to a context.
    Bind {
        /// Workspace label
        label: String,
        /// Target context: . (default) | .parent | <label> | <hex prefix>
        context: Option<String>,
    },
    /// Archive a workspace (latched).
    #[command(alias = "rm")]
    Remove {
        /// Workspace label
        label: String,
    },
    /// Create a new project without grants or local paths (operator only).
    Project {
        /// New project label
        label: String,
        /// Connected provider fingerprint or unique label; omit for a board-only project
        #[arg(long, requires = "export")]
        execution: Option<String>,
        /// Provider export name
        #[arg(long, requires = "execution")]
        export: Option<String>,
        /// Starting directory relative to the export (default: export root)
        #[arg(long, requires = "execution")]
        dir: Option<String>,
        /// Nonsecret default KEY=VALUE (repeatable)
        #[arg(long, value_name = "KEY=VALUE")]
        env: Vec<String>,
    },
    /// Grant project use or permission to place a worker (operator only).
    Grant {
        /// Project label
        label: String,
        #[command(flatten)]
        subject: ProjectGrantSubject,
        /// Project access: member (no file access), read (no writes or native programs), or build (requires an exec export)
        #[arg(long, value_enum, requires = "use_performer", required_unless_present = "place")]
        access: Option<ProjectGrantAccess>,
    },
    /// Revoke project use or placement permission (operator only).
    Revoke {
        /// Project label
        label: String,
        #[command(flatten)]
        subject: ProjectGrantSubject,
    },
    /// List connected provider exports (operator only).
    Exports,
}

#[derive(Args, Debug)]
struct ProjectGrantSubject {
    /// Live lineage root character name
    #[arg(long)]
    root: String,
    /// Live character permitted to use the project
    #[arg(long = "use", value_name = "PERFORMER", required_unless_present = "place", conflicts_with = "place")]
    use_performer: Option<String>,
    /// Live character permitted to place the named worker
    #[arg(long, value_name = "PLACER", requires = "worker")]
    place: Option<String>,
    /// Live character the placer may place
    #[arg(long, requires = "place")]
    worker: Option<String>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ProjectGrantAccess {
    Member,
    Read,
    Build,
}

impl ProjectGrantAccess {
    fn operations(self) -> u8 {
        match self {
            Self::Member => 0,
            Self::Read => 1,
            Self::Build => 7,
        }
    }
}

impl KjDispatcher {
    pub(crate) async fn dispatch_workspace(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let parsed = match super::parse_or_help::<WorkspaceArgs>("workspace", argv) {
            Ok(parsed) => parsed,
            Err(answer) => return answer,
        };

        // Workspace mutation is operator authority; list/show stay ungated.
        if matches!(
            parsed.command,
            WorkspaceCommand::Create { .. }
                | WorkspaceCommand::Add { .. }
                | WorkspaceCommand::Bind { .. }
                | WorkspaceCommand::Remove { .. }
                | WorkspaceCommand::Project { .. }
                | WorkspaceCommand::Grant { .. }
                | WorkspaceCommand::Revoke { .. }
                | WorkspaceCommand::Exports
        ) && let Err(denied) =
            self.require_cap(caller, crate::mcp::Capability::Operator, "workspace")
        {
            return denied;
        }

        match parsed.command {
            WorkspaceCommand::List => self.workspace_list(caller),
            WorkspaceCommand::Show { label } => self.workspace_show(&label, caller),
            WorkspaceCommand::Create { label, desc, path } => {
                self.workspace_create(&label, desc, &path, caller)
            }
            WorkspaceCommand::Add {
                label,
                path,
                read_only,
            } => self.workspace_add(&label, &path, read_only),
            WorkspaceCommand::Bind { label, context } => {
                self.workspace_bind(&label, context.as_deref(), caller)
            }
            WorkspaceCommand::Remove { label } => self.workspace_remove(&label),
            WorkspaceCommand::Project { label, execution, export, dir, env } => {
                match self.workspace_project(&label, execution.zip(export), dir.as_deref(), &env, caller).await {
                    Ok(()) => KjResult::ok(format!("created project {label:?}")),
                    Err(e) => KjResult::Err(format!("kj workspace project: {e}")),
                }
            }
            WorkspaceCommand::Grant { label, subject, access } => self.workspace_project_grant(&label, subject, access, true, caller),
            WorkspaceCommand::Revoke { label, subject } => self.workspace_project_grant(&label, subject, None, false, caller),
            WorkspaceCommand::Exports => self.workspace_exports(),
        }
    }

    async fn workspace_project(
        &self,
        label: &str,
        provider_export: Option<(String, String)>,
        dir: Option<&str>,
        env: &[String],
        caller: &KjCaller,
    ) -> Result<(), String> {
        let mut defaults = BTreeMap::new();
        for entry in env {
            let (key, value) = entry.split_once('=')
                .ok_or("expected KEY=VALUE for a project default")?;
            if defaults.insert(key.to_string(), value.to_string()).is_some() {
                return Err(format!("duplicate project default {key:?}"));
            }
        }
        let registry = self.kernel().execution();
        let cwd = dir.unwrap_or_default();
        let pin = if let Some((provider, export)) = provider_export {
            let binding = registry.resolve(&provider, &export)
                .map_err(|e| format!("cannot resolve export {export:?} on provider {provider:?}: {e}"))?;
            let info = registry.info_for_binding(&binding)
                .ok_or_else(|| format!("export {export:?} is no longer available"))?;
            registry.validate_project_cwd(&binding, &info.workspace_root, info.profile, cwd).await?;
            Some(crate::kernel_db::PinnedProjectExport {
                fingerprint: binding.fingerprint,
                export: binding.workspace,
                generation: binding.generation,
                accepted_root: info.workspace_root,
                accepted_profile: info.profile,
            })
        } else {
            None
        };
        let row = WorkspaceRow {
            workspace_id: WorkspaceId::new(), label: label.into(), description: None,
            created_at: kaijutsu_types::now_millis() as i64, created_by: caller.inv.principal_id,
            archived_at: None,
        };
        let db = self.kernel_db().lock();
        self.require_project_operator(&db, caller)?;
        if let Some(pin) = &pin
            && pin.online(registry).is_none()
        {
            return Err(format!("export {:?} changed or disconnected during validation", pin.export));
        }
        db.create_workspace_project(&row, pin.as_ref(), cwd, &defaults).map_err(|e| e.to_string())
    }

    // Repeat the holder and effective loadout checks under the write lock. Do
    // not call require_cap here: it takes that lock itself.
    fn require_project_operator(&self, db: &crate::kernel_db::KernelDb, caller: &KjCaller) -> Result<(), String> {
        if caller.privileged {
            return Ok(());
        }
        let denied = || "this operation requires the 'operator' capability in a live context the caller performs or owns".to_string();
        let ctx = caller.inv.context_id.ok_or_else(denied)?;
        let row = db.get_context(ctx).map_err(|e| e.to_string())?
            .filter(|row| row.context_state == kaijutsu_types::ContextState::Live && !row.is_archived())
            .ok_or_else(denied)?;
        let holds = row.performer == Some(caller.inv.actor_id)
            || (self.kernel().session_acts_as_owner(caller.inv.session_id)
                && db.live_lineage_root(ctx).map_err(|e| e.to_string())? == Some(caller.inv.principal_id));
        if !holds || !db.get_context_binding(ctx).map_err(|e| e.to_string())?
            .is_some_and(|b| b.allows(&crate::mcp::Capability::Operator))
        {
            return Err(denied());
        }
        Ok(())
    }

    fn workspace_project_grant(
        &self, label: &str, subject: ProjectGrantSubject, access: Option<ProjectGrantAccess>, grant: bool, caller: &KjCaller,
    ) -> KjResult {
        let verb = if grant { "grant" } else { "revoke" };
        let db = self.kernel_db().lock();
        if let Err(e) = self.require_project_operator(&db, caller) {
            return KjResult::Err(format!("kj workspace {verb}: {e}"));
        }
        let root = &subject.root;
        let change = match (subject.use_performer, subject.place, subject.worker, access) {
            (Some(performer), None, None, Some(access)) if grant => {
                db.change_workspace_project_use(label, root, &performer, Some(access.operations()))
            }
            (Some(performer), None, None, None) if !grant => db.change_workspace_project_use(label, root, &performer, None),
            (None, Some(placer), Some(worker), None) => db.change_workspace_project_placement(label, root, &placer, &worker, grant),
            _ => return KjResult::Err(format!("kj workspace {verb}: select either project use or placement")),
        };
        match change {
            Ok(()) => KjResult::ok(format!("project {verb} applied to {label:?}")),
            Err(e) => KjResult::Err(format!("kj workspace {verb}: {e}")),
        }
    }

    fn workspace_exports(&self) -> KjResult {
        let registry = self.kernel().execution();
        let exports: Vec<_> = registry.snapshot_heartbeats().into_iter()
            .filter_map(|node| registry.info_for(&node.provider, &node.workspace)).collect();
        if exports.is_empty() {
            return KjResult::ok("(no connected exports)");
        }
        let lines: Vec<_> = exports.into_iter().map(|info| format!(
            "Export {} — provider {} ({}), generation {}, profile {}, root {}",
            info.binding.workspace, info.label.as_deref().unwrap_or("no label"), info.binding.fingerprint,
            info.binding.generation, info.profile.as_str(), info.workspace_root,
        )).collect();
        KjResult::ok(lines.join("\n"))
    }

    fn workspace_list(&self, caller: &KjCaller) -> KjResult {
        let db = self.kernel_db().lock();
        let visible = db.list_workspaces().and_then(|rows| {
            let mut visible = Vec::new();
            for row in rows {
                if db.visible_workspace(row.workspace_id, caller.inv.context_id, caller.inv.actor_id)?.is_some() {
                    visible.push(row);
                }
            }
            Ok(visible)
        });
        match visible {
            Ok(workspaces) => {
                // Workspace labels are the resolver key (`get_workspace_by_label`)
                // and are required by the schema, so labels are the canonical
                // full handle — no truncation.
                let labels = serde_json::Value::Array(
                    workspaces
                        .iter()
                        .map(|w| serde_json::Value::String(w.label.clone()))
                        .collect(),
                );
                if workspaces.is_empty() {
                    return KjResult::ok_with_data("(no workspaces)".to_string(), labels);
                }
                let lines: Vec<String> = workspaces
                    .iter()
                    .map(|w| {
                        let desc = w
                            .description
                            .as_deref()
                            .map(|d| format!("  — {d}"))
                            .unwrap_or_default();
                        format!("  {}{}", w.label, desc)
                    })
                    .collect();
                KjResult::ok_with_data(lines.join("\n"), labels)
            }
            Err(e) => KjResult::Err(format!("kj workspace list: {e}")),
        }
    }

    fn workspace_show(&self, label: &str, caller: &KjCaller) -> KjResult {
        let db = self.kernel_db().lock();
        let visible = db.get_workspace_by_label(label).and_then(|row| {
            let Some(row) = row else { return Ok(None) };
            Ok(db.visible_workspace(row.workspace_id, caller.inv.context_id, caller.inv.actor_id)?.map(|view| (row, view)))
        });
        match visible {
            Ok(Some((w, VisibleWorkspace::Project { operations, pin }))) => {
                let online = pin.as_ref().and_then(|pin| pin.online(self.kernel().execution())).is_some();
                let project = ProjectSummary::new(&w.label, operations, pin.as_ref(), online);
                let mut lines = vec![project.line()];
                if let Some(profile) = project.profile {
                    lines.push(format!("Profile: {profile}"));
                }
                if let Some(desc) = &w.description {
                    lines.push(format!("Description: {desc}"));
                }
                KjResult::ok_with_data(lines.join("\n"), serde_json::json!({"project": project}))
            }
            Ok(Some((w, VisibleWorkspace::Paths))) => {
                let mut lines = vec![format!("Workspace: {}", w.label)];
                if let Some(desc) = &w.description {
                    lines.push(format!("Description: {desc}"));
                }

                // List paths
                match db.list_workspace_paths(w.workspace_id) {
                    Ok(paths) => {
                        if !paths.is_empty() {
                            lines.push("Paths:".to_string());
                            for p in &paths {
                                let ro = if p.read_only { " (ro)" } else { "" };
                                lines.push(format!("  {}{}", p.path, ro));
                            }
                        }
                    }
                    Err(e) => {
                        lines.push(format!("(paths error: {e})"));
                    }
                }

                KjResult::ok(lines.join("\n"))
            }
            Ok(None) => KjResult::Err(format!("kj workspace show: '{}' not found", label)),
            Err(e) => KjResult::Err(format!("kj workspace show: {e}")),
        }
    }

    /// `kj workspace create <label> [--desc text] [--path p ...]`
    fn workspace_create(
        &self,
        label: &str,
        desc: Option<String>,
        paths: &[String],
        caller: &KjCaller,
    ) -> KjResult {
        let db = self.kernel_db().lock();
        let ws_id = WorkspaceId::new();

        let row = WorkspaceRow {
            workspace_id: ws_id,
                        label: label.to_string(),
            description: desc,
            created_at: kaijutsu_types::now_millis() as i64,
            created_by: caller.inv.principal_id,
            archived_at: None,
        };
        if let Err(e) = db.insert_workspace(&row) {
            return KjResult::Err(format!("kj workspace create: {e}"));
        }

        // Add initial paths
        for path in paths {
            let path_row = WorkspacePathRow {
                workspace_id: ws_id,
                path: path.clone(),
                read_only: false,
                created_at: kaijutsu_types::now_millis() as i64,
            };
            if let Err(e) = db.insert_workspace_path(&path_row) {
                tracing::warn!("failed to add path '{}': {e}", path);
            }
        }

        let path_msg = if paths.is_empty() {
            String::new()
        } else {
            format!(" ({} paths)", paths.len())
        };
        KjResult::ok(format!("created workspace '{}'{}", label, path_msg))
    }

    /// `kj workspace add <label> <path> [--mount m] [--read-only]`
    fn workspace_add(&self, label: &str, path: &str, read_only: bool) -> KjResult {
        let db = self.kernel_db().lock();

        let ws = match db.get_workspace_by_label(label) {
            Ok(Some(w)) => w,
            Ok(None) => {
                return KjResult::Err(format!("kj workspace add: workspace '{}' not found", label));
            }
            Err(e) => return KjResult::Err(format!("kj workspace add: {e}")),
        };

        let path_row = WorkspacePathRow {
            workspace_id: ws.workspace_id,
            path: path.to_string(),
            read_only,
            created_at: kaijutsu_types::now_millis() as i64,
        };
        match db.insert_workspace_path(&path_row) {
            Ok(()) => KjResult::ok(format!("added path '{}' to workspace '{}'", path, label)),
            Err(e) => KjResult::Err(format!("kj workspace add: {e}")),
        }
    }

    /// `kj workspace bind <label> [ctx]`
    fn workspace_bind(&self, label: &str, ctx_arg: Option<&str>, caller: &KjCaller) -> KjResult {
        let db = self.kernel_db().lock();

        let target_id = match super::refs::resolve_context_arg(ctx_arg, caller, &db) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj workspace bind: {e}")),
        };

        let ws = match db.get_workspace_by_label(label) {
            Ok(Some(w)) => w,
            Ok(None) => {
                return KjResult::Err(format!(
                    "kj workspace bind: workspace '{}' not found",
                    label
                ));
            }
            Err(e) => return KjResult::Err(format!("kj workspace bind: {e}")),
        };

        if let Err(e) = db.require_local_execution(target_id) {
            return KjResult::Err(format!("kj workspace bind: {e}"));
        }
        if let Err(e) = db.update_workspace(target_id, Some(ws.workspace_id)) {
            return KjResult::Err(format!("kj workspace bind: {e}"));
        }

        // Set cwd to workspace's first rw path if context has no cwd yet
        let has_cwd = db
            .get_context_shell(target_id)
            .ok()
            .flatten()
            .and_then(|s| s.cwd)
            .is_some();

        if !has_cwd
            && let Ok(paths) = db.list_workspace_paths(ws.workspace_id)
            && let Some(first_rw) = paths.iter().find(|p| !p.read_only)
        {
            let shell = crate::kernel_db::ContextShellRow {
                context_id: target_id,
                cwd: Some(first_rw.path.clone()),
                updated_at: kaijutsu_types::now_millis() as i64,
            };
            if let Err(e) = db.upsert_context_shell(&shell) {
                tracing::warn!("failed to set cwd on workspace bind: {e}");
            }
        }

        KjResult::ok(format!(
            "bound workspace '{}' to context {}",
            label,
            target_id.short()
        ))
    }

    /// `kj workspace remove <label>` — archive a workspace. `Destroy`-classed
    /// (`kj/effect.rs`); the dispatcher latches an unconfirmed call
    /// before this handler runs.
    fn workspace_remove(&self, label: &str) -> KjResult {
        let db = self.kernel_db().lock();

        let ws = match db.get_workspace_by_label(label) {
            Ok(Some(w)) => w,
            Ok(None) => {
                return KjResult::Err(format!("kj workspace remove: '{}' not found", label));
            }
            Err(e) => return KjResult::Err(format!("kj workspace remove: {e}")),
        };

        match db.archive_workspace(ws.workspace_id) {
            Ok(true) => KjResult::ok(format!("archived workspace '{}'", label)),
            Ok(false) => {
                KjResult::Err(format!("kj workspace remove: '{}' already archived", label))
            }
            Err(e) => KjResult::Err(format!("kj workspace remove: {e}")),
        }
    }
}

// Verb class: kj/effect.rs
use super::effect::{Classify, Effect};

impl Classify for WorkspaceArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for WorkspaceCommand {
    fn effect(&self) -> Effect {
        match self {
            Self::List | Self::Show { .. } | Self::Exports => Effect::Read,
            Self::Create { .. } | Self::Add { .. } | Self::Bind { .. }
                | Self::Project { .. } | Self::Grant { .. } | Self::Revoke { .. } => Effect::Write,
            Self::Remove { .. } => Effect::Destroy,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::kj::test_helpers::*;
    use kaijutsu_types::PrincipalId;

    #[tokio::test]
    async fn workspace_list_empty() {
        let d = test_dispatcher().await;
        let c = test_caller();
        let result = d.dispatch(&[s("workspace"), s("list")], &c).await;
        assert!(result.is_ok());
        // __default workspace is auto-created by test_dispatcher
        assert!(result.message().contains("__default"));
    }

    /// Workspaces emit their labels as the iteration handle.
    #[tokio::test]
    async fn workspace_list_emits_label_array() {
        use crate::kj::KjResult;
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("ctx"), None, principal);
        let c = performer_caller(&d, ctx);

        d.dispatch(&[s("workspace"), s("create"), s("alpha-ws")], &c).await;
        d.dispatch(&[s("workspace"), s("create"), s("beta-ws")], &c).await;

        let result = d.dispatch(&[s("workspace"), s("list")], &c).await;
        match result {
            KjResult::Ok { data: Some(v), .. } => {
                let labels: Vec<&str> = v
                    .as_array()
                    .expect("array")
                    .iter()
                    .filter_map(|x| x.as_str())
                    .collect();
                assert!(labels.contains(&"alpha-ws"), "got: {labels:?}");
                assert!(labels.contains(&"beta-ws"), "got: {labels:?}");
            }
            other => panic!("expected Ok with data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn project_visibility_follows_the_live_actor_and_grant() {
        let d = test_dispatcher().await;
        let member = PrincipalId::new();
        let seat = register_rooted_context(&d, Some("member"), member);
        let caller = performer_caller(&d, seat);
        let other_seat = register_rooted_context(&d, Some("outsider"), PrincipalId::new());
        let outsider = performer_caller(&d, other_seat);
        {
            let mut db = d.kernel_db().lock();
            let root = db.lineage_root(seat).unwrap();
            let sql = db.conn_for_test_mut();
            sql.execute_batch(
                "INSERT INTO workspaces (workspace_id, label, description, created_by)
                 VALUES (randomblob(16), 'private-demo', 'private details', randomblob(16));
                 INSERT INTO workspace_projects (workspace_id, revision)
                 SELECT workspace_id, 1 FROM workspaces WHERE label = 'private-demo';",
            ).unwrap();
            sql.execute(
                "INSERT INTO workspace_project_use (workspace_id, lineage_root, performer, operations, grant_id)
                 SELECT workspace_id, ?1, ?2, 0, randomblob(16) FROM workspace_projects",
                rusqlite::params![root.as_bytes().as_slice(), member.as_bytes().as_slice()],
            ).unwrap();
        }
        let list = [s("workspace"), s("list")];
        let show = [s("workspace"), s("show"), s("private-demo")];
        let before = d.dispatch(&list, &caller).await;
        assert!(before.message().contains("private-demo"));
        let detail = d.dispatch(&show, &caller).await;
        assert!(detail.message().contains("private details") && detail.message().contains("board_only"), "{detail:?}");
        let crate::kj::KjResult::Ok { data: Some(detail), .. } = detail else { panic!("no project details") };
        assert_eq!(detail["project"], serde_json::json!({
            "label": "private-demo", "status": "board_only", "access": "member", "profile": null,
        }));
        for who in [&outsider, &caller] {
            if who.inv.actor_id == member {
                d.kernel_db().lock().conn_for_test_mut().execute("DELETE FROM workspace_project_use", []).unwrap();
            }
            let result = d.dispatch(&list, who).await;
            assert!(result.is_ok(), "{}", result.message());
            assert!(result.message().contains("__default"));
            assert!(!result.message().contains("private"), "{}", result.message());
            let crate::kj::KjResult::Ok { data: Some(labels), .. } = result else { panic!("no label array") };
            assert!(!labels.to_string().contains("private-demo"));
            let hidden = d.dispatch(&show, who).await;
            assert!(!hidden.is_ok());
            assert_eq!(hidden.message(), "kj workspace show: 'private-demo' not found");
        }
    }

    #[tokio::test]
    async fn workspace_show_not_found() {
        let d = test_dispatcher().await;
        let c = test_caller();
        let result = d
            .dispatch(&[s("workspace"), s("show"), s("nonexistent")], &c)
            .await;
        assert!(!result.is_ok());
        assert!(result.message().contains("not found"));
    }

    #[tokio::test]
    async fn workspace_alias() {
        let d = test_dispatcher().await;
        let c = test_caller();
        let result = d.dispatch(&[s("ws"), s("list")], &c).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn workspace_create_and_list() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("ctx"), None, principal);
        let c = performer_caller(&d, ctx);

        let result = d
            .dispatch(
                &[
                    s("workspace"),
                    s("create"),
                    s("myws"),
                    s("--desc"),
                    s("Test workspace"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        assert!(result.message().contains("myws"));

        let result = d.dispatch(&[s("workspace"), s("list")], &c).await;
        assert!(result.is_ok());
        assert!(
            result.message().contains("myws"),
            "msg: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn workspace_create_with_paths() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("ctx"), None, principal);
        let c = performer_caller(&d, ctx);

        let result = d
            .dispatch(
                &[
                    s("workspace"),
                    s("create"),
                    s("ws2"),
                    s("--path"),
                    s("/src"),
                    s("--path"),
                    s("/docs"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        assert!(
            result.message().contains("2 paths"),
            "msg: {}",
            result.message()
        );

        // Show should list paths
        let result = d.dispatch(&[s("workspace"), s("show"), s("ws2")], &c).await;
        assert!(result.is_ok());
        let msg = result.message();
        assert!(msg.contains("/src"), "msg: {msg}");
        assert!(msg.contains("/docs"), "msg: {msg}");
    }

    #[tokio::test]
    async fn workspace_add_path() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("ctx"), None, principal);
        let c = performer_caller(&d, ctx);

        d.dispatch(&[s("workspace"), s("create"), s("ws3")], &c)
            .await;

        let result = d
            .dispatch(
                &[s("workspace"), s("add"), s("ws3"), s("/extra")],
                &c,
            )
            .await;
        assert!(result.is_ok(), "add failed: {}", result.message());

        // `--mount` was never implemented (no DB column); it used to be parsed
        // and silently ignored. It's now removed, so clap rejects it loudly
        // rather than dropping the value.
        let rejected = d
            .dispatch(
                &[s("workspace"), s("add"), s("ws3"), s("/extra2"), s("--mount"), s("/mnt/x")],
                &c,
            )
            .await;
        assert!(
            !rejected.is_ok() && rejected.message().contains("--mount"),
            "removed --mount must fail loud, got: {}",
            rejected.message()
        );
    }

    #[tokio::test]
    async fn workspace_bind_to_context() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("ctx"), None, principal);
        let c = performer_caller(&d, ctx);

        d.dispatch(&[s("workspace"), s("create"), s("ws4")], &c)
            .await;

        let result = d.dispatch(&[s("workspace"), s("bind"), s("ws4")], &c).await;
        assert!(result.is_ok(), "bind failed: {}", result.message());
        assert!(
            result.message().contains("bound"),
            "msg: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn project_cannot_be_used_as_a_legacy_path_filter() {
        let d = test_dispatcher().await;
        let seat = register_context(&d, Some("operator"), None, PrincipalId::new());
        let caller = performer_caller(&d, seat);
        let created = d.dispatch(&[s("workspace"), s("create"), s("demo")], &caller).await;
        assert!(created.is_ok(), "{}", created.message());
        d.kernel_db().lock().conn_for_test_mut().execute(
            "INSERT INTO workspace_projects (workspace_id, revision)
             SELECT workspace_id, 1 FROM workspaces WHERE label = 'demo'", [],
        ).unwrap();
        let add = d.dispatch(&[s("workspace"), s("add"), s("demo"), s("/work/decoy")], &caller).await;
        let bind = d.dispatch(&[s("workspace"), s("bind"), s("demo")], &caller).await;
        assert!(!add.is_ok() && !bind.is_ok(), "add: {add:?}; bind: {bind:?}");
        let db = d.kernel_db().lock();
        let project = db.get_workspace_by_label("demo").unwrap().unwrap();
        assert!(db.list_workspace_paths(project.workspace_id).unwrap().is_empty());
        assert!(db.context_workspace_paths(seat).unwrap().is_none());
    }

    #[tokio::test]
    async fn workspace_remove_requires_latch() {
        let d = test_dispatcher().await;
        let c = test_caller();

        let created = d.dispatch(&[s("workspace"), s("create"), s("ws5")], &c).await;
        assert!(created.is_ok(), "{created:?}");

        let result = d
            .dispatch(&[s("workspace"), s("remove"), s("ws5")], &c)
            .await;
        assert!(result.is_latch(), "expected latch, got: {:?}", result);
    }

    #[tokio::test]
    async fn workspace_remove_confirmed() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("ctx"), None, principal);

        let c = performer_caller(&d, ctx);
        d.dispatch(&[s("workspace"), s("create"), s("ws6")], &c)
            .await;

        let c = confirmed_caller(ctx);
        let result = d
            .dispatch(&[s("workspace"), s("remove"), s("ws6")], &c)
            .await;
        assert!(result.is_ok(), "remove failed: {}", result.message());
        assert!(
            result.message().contains("archived"),
            "msg: {}",
            result.message()
        );
    }

    async fn project_command(d: &crate::kj::KjDispatcher, caller: &crate::kj::KjCaller, args: &[&str]) -> crate::kj::KjResult {
        let argv: Vec<_> = std::iter::once("workspace").chain(args.iter().copied()).map(s).collect();
        d.dispatch(&argv, caller).await
    }

    #[tokio::test]
    async fn operator_project_creates_board_only_and_manages_separate_grants() {
        let d = test_dispatcher().await;
        let seat = register_rooted_context(&d, Some("operator-seat"), PrincipalId::new());
        let mut caller = performer_caller(&d, seat);
        caller.confirmed = true;
        {
            let db = d.kernel_db().lock();
            for (name, root) in [("project-owner", true), ("project-lead", false), ("project-worker", false)] {
                db.insert_character(&crate::kernel_db::CharacterRow {
                    root, ..character_row(PrincipalId::new(), name)
                }).unwrap();
            }
        }
        let created = project_command(&d, &caller, &["project", "demo", "--env", "MODE=review=one"]).await;
        assert!(created.is_ok(), "{created:?}");
        {
            let mut db = d.kernel_db().lock();
            let ws = db.get_workspace_by_label("demo").unwrap().unwrap();
            assert!(db.list_workspace_paths(ws.workspace_id).unwrap().is_empty());
            assert!(db.project_access(seat).unwrap().is_none(), "creation must not enroll the caller");
            let sql = db.conn_for_test_mut();
            let (revision, fingerprint, cwd, defaults): (i64, Option<String>, String, String) = sql.query_row(
                "SELECT revision, fingerprint, start_rel_cwd, defaults_json FROM workspace_projects WHERE workspace_id = ?1",
                [ws.workspace_id.as_bytes().as_slice()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            ).unwrap();
            assert_eq!((revision, fingerprint, cwd.as_str()), (1, None, ""));
            assert_eq!(serde_json::from_str::<serde_json::Value>(&defaults).unwrap(), serde_json::json!({"MODE": "review=one"}));
        }
        let counts = || {
            d.kernel_db().lock().conn_for_test_mut().query_row(
                "SELECT (SELECT count(*) FROM workspace_project_use), (SELECT count(*) FROM workspace_project_place)",
                [], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            ).unwrap()
        };
        assert_eq!(counts(), (0, 0));
        for args in [
            ["grant", "demo", "--root", "project-lead", "--use", "project-worker", "--access", "member"],
            ["grant", "demo", "--root", "project-owner", "--use", "project-worker", "--access", "read"],
            ["grant", "demo", "--root", "project-owner", "--use", "project-worker", "--access", "build"],
        ] {
            let refused = project_command(&d, &caller, &args).await;
            assert!(!refused.is_ok(), "{args:?}: {refused:?}");
        }
        assert_eq!(counts(), (0, 0));
        let place = project_command(&d, &caller, &["grant", "demo", "--root", "project-owner", "--place", "project-lead", "--worker", "project-worker"]).await;
        assert!(place.is_ok(), "{place:?}");
        assert_eq!(counts(), (0, 1), "placement must not grant use");
        let member = project_command(&d, &caller, &["grant", "demo", "--root", "project-owner", "--use", "project-worker", "--access", "member"]).await;
        assert!(member.is_ok(), "{member:?}");
        assert_eq!(counts(), (1, 1));
        let revoke = project_command(&d, &caller, &["revoke", "demo", "--root", "project-owner", "--use", "project-worker"]).await;
        assert!(revoke.is_ok(), "{revoke:?}");
        assert_eq!(counts(), (0, 1), "revoking use must keep the separate placement grant");
        let revoke = project_command(&d, &caller, &["revoke", "demo", "--root", "project-owner", "--place", "project-lead", "--worker", "project-worker"]).await;
        assert!(revoke.is_ok(), "{revoke:?}");
        assert_eq!(counts(), (0, 0));
        let exports = project_command(&d, &caller, &["exports"]).await;
        assert!(exports.is_ok(), "{exports:?}");
    }

    #[tokio::test]
    async fn project_operator_commands_refuse_a_caller_without_operator() {
        let d = test_dispatcher().await;
        let seat = register_rooted_context(&d, Some("review-seat"), PrincipalId::new());
        let caller = performer_caller(&d, seat);
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(crate::mcp::Capability::House);
        d.kernel_db().lock().upsert_context_binding(seat, &binding).unwrap();
        for args in [
            &["project", "demo"][..],
            &["grant", "demo", "--root", "project-owner", "--use", "project-worker", "--access", "member"],
            &["revoke", "demo", "--root", "project-owner", "--use", "project-worker"],
            &["exports"],
        ] {
            let result = project_command(&d, &caller, args).await;
            assert!(!result.is_ok() && !result.is_latch() && result.message().contains("'operator' capability"), "{args:?}: {result:?}");
        }
        assert!(d.kernel_db().lock().get_workspace_by_label("demo").unwrap().is_none());
    }

    #[tokio::test]
    async fn project_configuration_refuses_reserved_defaults_and_existing_labels() {
        let d = test_dispatcher().await;
        let seat = register_rooted_context(&d, Some("operator-seat"), PrincipalId::new());
        let caller = performer_caller(&d, seat);
        for value in ["HOME=/work/other", "KJ_TURN=fixture", "SSH_AUTH_SOCK=/work/fixture.sock", "missing-value"] {
            let result = project_command(&d, &caller, &["project", "bad-default", "--env", value]).await;
            let diagnostic = value.split_once('=').map_or("KEY=VALUE", |(key, _)| key);
            assert!(!result.is_ok() && result.message().contains(diagnostic), "{value:?}: {result:?}");
            assert!(d.kernel_db().lock().get_workspace_by_label("bad-default").unwrap().is_none());
        }
        let legacy = project_command(&d, &caller, &["create", "legacy", "--path", "/work/legacy"]).await;
        assert!(legacy.is_ok(), "{legacy:?}");
        let created = project_command(&d, &caller, &["project", "demo"]).await;
        assert!(created.is_ok(), "{created:?}");
        for label in ["__default", "legacy", "demo"] {
            let result = project_command(&d, &caller, &["project", label, "--env", "MODE=changed"]).await;
            assert!(!result.is_ok(), "must not adopt or overwrite {label}: {result:?}");
        }
        let mut db = d.kernel_db().lock();
        let legacy = db.get_workspace_by_label("legacy").unwrap().unwrap();
        assert_eq!(db.list_workspace_paths(legacy.workspace_id).unwrap()[0].path, "/work/legacy");
        let stored: Vec<(String, String)> = db.conn_for_test_mut().prepare(
            "SELECT label, defaults_json FROM workspaces JOIN workspace_projects USING (workspace_id)",
        ).unwrap().query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap();
        assert_eq!(stored, vec![("demo".into(), "{}".into())]);
    }

    #[tokio::test]
    async fn project_workspace_help_emits_operator_commands_and_flags() {
        let d = test_dispatcher().await;
        let caller = test_caller();
        for (args, needles) in [
            (&["--help"][..], &["project", "grant", "revoke", "exports", "visible projects", "provider status"][..]),
            (&["project", "--help"][..], &["--execution", "--export", "--dir", "--env"][..]),
            (&["grant", "--help"][..], &["--root", "--use", "--access", "member", "read", "build", "--place", "--worker"][..]),
            (&["revoke", "--help"][..], &["--root", "--use", "--place", "--worker"][..]),
        ] {
            let result = project_command(&d, &caller, args).await;
            assert!(result.is_ok(), "{args:?}: {result:?}");
            for needle in needles {
                assert!(result.message().contains(*needle), "{args:?}: missing {needle:?}: {}", result.message());
            }
        }
    }

    /// A caller who may not remove is told so, and is not asked to confirm.
    #[tokio::test]
    async fn workspace_remove_checks_the_capability_before_the_latch() {
        let d = test_dispatcher().await;
        let ctx = register_context(&d, Some("house"), None, PrincipalId::new());
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(crate::mcp::Capability::House);
        d.kernel_db().lock().upsert_context_binding(ctx, &binding).unwrap();
        let c = performer_caller(&d, ctx);

        let result = d.dispatch(&[s("workspace"), s("remove"), s("any")], &c).await;
        assert!(!result.is_latch(), "asked to confirm: {result:?}");
        assert!(result.message().contains("'operator' capability"), "{result:?}");
    }
}
