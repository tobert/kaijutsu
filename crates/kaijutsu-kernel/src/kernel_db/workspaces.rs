//! Workspaces and their paths.

use super::*;
use std::collections::BTreeMap;

fn parse_project_defaults(json: &str) -> KernelDbResult<BTreeMap<String, String>> {
    let defaults: BTreeMap<String, String> = serde_json::from_str(json)
        .map_err(|_| KernelDbError::Validation("project defaults must map names to strings".into()))?;
    for (key, value) in &defaults {
        validate_env_key(key)?;
        if matches!(key.as_str(), "HOME" | "SSH_AUTH_SOCK") || value.contains('\0') {
            return Err(KernelDbError::Validation(format!("invalid project default for {key}")));
        }
    }
    Ok(defaults)
}

/// A workspace row.
#[derive(Debug, Clone)]
pub struct WorkspaceRow {
    pub workspace_id: WorkspaceId,
    pub label: String,
    pub description: Option<String>,
    pub created_at: i64,
    pub created_by: PrincipalId,
    pub archived_at: Option<i64>,
}

/// A workspace path row.
#[derive(Debug, Clone)]
pub struct WorkspacePathRow {
    pub workspace_id: WorkspaceId,
    pub path: String,
    pub read_only: bool,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum ProjectSelector<'a> {
    Id(WorkspaceId),
    Label(&'a str),
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum ProjectAction {
    Discover { context_id: ContextId },
    Place { supervisor: ContextId, worker: PrincipalId },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PinnedProjectExport {
    pub(crate) fingerprint: String,
    pub(crate) export: String,
    pub(crate) generation: String,
    pub(crate) accepted_root: String,
    pub(crate) accepted_profile: kaijutsu_types::kaishd::Profile,
}

impl PinnedProjectExport {
    pub(crate) fn binding(&self) -> crate::execution::Binding {
        crate::execution::Binding {
            provider: self.fingerprint.clone(),
            fingerprint: self.fingerprint.clone(),
            workspace: self.export.clone(),
            generation: self.generation.clone(),
        }
    }

    pub(crate) fn online(&self, registry: &crate::execution::Registry) -> Option<crate::execution::ProviderInfo> {
        registry.info_for_binding(&self.binding()).filter(|info| {
            info.workspace_root == self.accepted_root && info.profile == self.accepted_profile
        })
    }
}

/// A visibility check returns only what workspace discovery needs. The
/// absence of a result means hidden, not a path group with no paths.
pub(crate) enum VisibleWorkspace {
    Paths,
    Project { operations: u8, pin: Option<PinnedProjectExport> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProjectPlacer {
    supervisor: ContextId,
    performer: PrincipalId,
    grant_id: uuid::Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedProject {
    placer: Option<ProjectPlacer>,
    pub(crate) workspace_id: WorkspaceId,
    pub(crate) revision: i64,
    pub(crate) pinned_export: Option<PinnedProjectExport>,
    pub(crate) start_rel_cwd: String,
    pub(crate) operations: u8,
    pub(crate) grant_id: uuid::Uuid,
    export_revision: i64,
    lineage_root: PrincipalId,
    performer: PrincipalId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectAccess {
    pub(crate) workspace_id: WorkspaceId,
    pub(crate) admitted_revision: i64,
    pub(crate) grant_id: uuid::Uuid,
    pub(crate) operations: u8,
    pub(crate) pinned_export: Option<PinnedProjectExport>,
}

impl KernelDb {
    /// Run inside the transaction that creates the child, after checking ordinary
    /// create authority and validating the initial directory on the provider.
    pub(crate) fn admit_project(&self, child: ContextId, project: &ResolvedProject) -> KernelDbResult<()> {
        if self.conn.is_autocommit() {
            return Err(KernelDbError::Validation("project admission requires the create transaction".into()));
        }
        let refused = || KernelDbError::Validation("project placement is no longer available".into());
        let placer = project.placer.as_ref().ok_or_else(refused)?;
        let row = self.get_context(child)?.ok_or_else(refused)?;
        if row.supervisor_ctx != Some(placer.supervisor) || row.performer != Some(project.performer)
            || row.context_state != ContextState::Live || row.archived_at.is_some()
            || row.workspace_id.is_some() || self.execution_binding(child)?.is_some()
        {
            return Err(refused());
        }
        let action = ProjectAction::Place { supervisor: placer.supervisor, worker: project.performer };
        if self.resolve_project(ProjectSelector::Id(project.workspace_id), action)?.as_ref() != Some(project) {
            return Err(refused());
        }
        let defaults: String = self.conn.query_row(
            "SELECT defaults_json FROM workspace_projects WHERE workspace_id = ?1 AND revision = ?2",
            params![blob_param(project.workspace_id.as_bytes()), project.revision], |r| r.get(0),
        )?;
        parse_project_defaults(&defaults)?;
        if let Some(pin) = &project.pinned_export {
            Self::write_execution_binding(&self.conn, child, &pin.binding(), &project.start_rel_cwd)?;
        }
        self.conn.execute(
            "INSERT INTO context_project (context_id, workspace_id, admitted_revision, admitted_grant_id,
                                          admitted_lineage_root, admitted_by, defaults_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![blob_param(child.as_bytes()), blob_param(project.workspace_id.as_bytes()),
                    project.revision, blob_param(project.grant_id.as_bytes()),
                    blob_param(project.lineage_root.as_bytes()), blob_param(placer.performer.as_bytes()), defaults],
        )?;
        Ok(())
    }

    pub(crate) fn project_defaults(&self, context_id: ContextId) -> KernelDbResult<BTreeMap<String, String>> {
        if self.project_access(context_id)?.is_none() {
            return Ok(BTreeMap::new());
        }
        self.project_orientation_defaults(context_id)
    }

    /// The caller has already resolved the placement. Installed create scripts
    /// need to see which settings are taken before the worker can run.
    pub(crate) fn project_orientation_defaults(&self, context_id: ContextId) -> KernelDbResult<BTreeMap<String, String>> {
        let json: String = self.conn.query_row(
            "SELECT defaults_json FROM context_project WHERE context_id = ?1",
            params![blob_param(context_id.as_bytes())], |r| r.get(0),
        )?;
        parse_project_defaults(&json)
    }

    /// Keep the worker inert across cancellation, crashes and failed archive
    /// writes. Only the create lifecycle holds the insertion admission.
    pub(crate) fn begin_project_create(&self, child: ContextId, project: &ResolvedProject) -> KernelDbResult<()> {
        self.admit_project(child, project)?;
        self.conn.execute("UPDATE context_project SET pending_create = 1 WHERE context_id = ?1",
            params![blob_param(child.as_bytes())])?;
        Ok(())
    }

    pub(crate) fn require_project_ready(&self, context: ContextId) -> KernelDbResult<()> {
        let pending: bool = self.conn.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM context_project WHERE context_id = ?1 AND pending_create = 1)",
        )?.query_row(params![blob_param(context.as_bytes())], |r| r.get(0))?;
        if pending {
            return Err(KernelDbError::Validation("project worker did not finish its create lifecycle".into()));
        }
        Ok(())
    }

    pub(crate) fn finish_project_create(&self, child: ContextId, project: &ResolvedProject) -> KernelDbResult<()> {
        let refused = || KernelDbError::Validation("project placement changed during startup".into());
        let placer = project.placer.as_ref().ok_or_else(refused)?;
        let action = ProjectAction::Place { supervisor: placer.supervisor, worker: project.performer };
        if self.conn.is_autocommit() || self.supervisor_of(child)? != Some(placer.supervisor)
            || self.resolve_project(ProjectSelector::Id(project.workspace_id), action)?.as_ref() != Some(project)
            || !self.project_orientation(child)?.is_some_and(|p| p.grant_id == project.grant_id)
            || self.conn.execute("UPDATE context_project SET pending_create = 0 WHERE context_id = ?1 AND pending_create = 1",
                params![blob_param(child.as_bytes())])? != 1
        {
            return Err(refused());
        }
        Ok(())
    }

    /// Only an unplaced context returns `None`. An invalid placement must
    /// never send a caller back to local execution or to the legacy path rules.
    pub(crate) fn project_access(&self, context_id: ContextId) -> KernelDbResult<Option<ProjectAccess>> {
        let project = self.project_orientation(context_id)?;
        if project.is_some() {
            self.require_project_ready(context_id)?;
        }
        Ok(project)
    }

    /// Metadata for installed create scripts and tool discovery, not permission
    /// to run a program. The worker may still be starting.
    pub(crate) fn project_orientation(&self, context_id: ContextId) -> KernelDbResult<Option<ProjectAccess>> {
        let admission = self.conn.query_row(
            "SELECT workspace_id, admitted_revision, admitted_grant_id, admitted_lineage_root
             FROM context_project WHERE context_id = ?1",
            params![blob_param(context_id.as_bytes())],
            |r| Ok((read_workspace_id(r, 0)?, r.get::<_, i64>(1)?, read_uuid(r, 2)?, read_principal_id(r, 3)?)),
        ).optional()?;
        let Some((workspace_id, admitted_revision, grant_id, root)) = admission else { return Ok(None) };
        let stale = || KernelDbError::Validation("project admission is no longer valid".into());
        let project = self.resolve_project(ProjectSelector::Id(workspace_id), ProjectAction::Discover { context_id })?
            .ok_or_else(stale)?;
        // Defaults can advance without moving an admitted context. Changing
        // the export invalidates every earlier snapshot, even after a revert.
        if project.lineage_root != root || project.grant_id != grant_id
            || !(project.export_revision..=project.revision).contains(&admitted_revision)
            || self.execution_binding(context_id)? != project.pinned_export.as_ref().map(PinnedProjectExport::binding)
        {
            return Err(stale());
        }
        Ok(Some(ProjectAccess {
            workspace_id, admitted_revision, grant_id,
            operations: project.operations,
            pinned_export: project.pinned_export,
        }))
    }

    /// Carry execution and the original project admission into a fork or
    /// rotation. Run after assigning the successor's performer and supervisor,
    /// inside the transaction that inserts it.
    pub(crate) fn copy_context_execution_and_project(&self, source: ContextId, target: ContextId) -> KernelDbResult<()> {
        self.copy_project_admission(source, target)?;
        self.copy_context_execution(source, target)?;
        self.require_same_live_project(source, target)
    }

    /// Copy the snapshot, not today's defaults. The caller validates the new
    /// admission after assigning the successor's execution binding, if any.
    fn copy_project_admission(&self, source: ContextId, target: ContextId) -> KernelDbResult<()> {
        self.require_project_ready(source)?;
        if self.conn.is_autocommit() {
            return Err(KernelDbError::Validation("project inheritance requires the successor transaction".into()));
        }
        self.conn.execute(
            "INSERT INTO context_project (context_id, workspace_id, admitted_revision, admitted_grant_id,
                                          admitted_lineage_root, admitted_by, defaults_json)
             SELECT ?1, workspace_id, admitted_revision, admitted_grant_id,
                        admitted_lineage_root, admitted_by, defaults_json
             FROM context_project WHERE context_id = ?2",
            params![blob_param(target.as_bytes()), blob_param(source.as_bytes())],
        )?;
        Ok(())
    }

    /// The checkpoint already verified the archived performer. Only the new
    /// context has a live lineage against which to check the original grant.
    pub(super) fn restore_sleep_project(&self, source: ContextId, target: ContextId) -> KernelDbResult<()> {
        if self.execution_binding(source)?.is_some() {
            return Err(KernelDbError::Validation("cannot wake an actor with an execution binding".into()));
        }
        self.copy_project_admission(source, target)?;
        if self.has_project(source)? != self.project_access(target)?.is_some() {
            return Err(KernelDbError::Validation("the actor's project admission was not restored".into()));
        }
        Ok(())
    }

    /// Both contexts must still qualify for the copied admission. A prepared
    /// rotation may settle long after its successor was inserted.
    pub(super) fn require_same_live_project(&self, source: ContextId, target: ContextId) -> KernelDbResult<()> {
        let before = self.project_access(source)?;
        let after = self.project_access(target)?;
        if before.is_none() && after.is_none() {
            return Ok(());
        }
        let performer = self.context_holder(source)?;
        // Each access check resolves the current lineage and compares it with
        // the original grant and export. Also verify who is inheriting the seat.
        if before != after
            || performer.is_none() || performer != self.context_holder(target)?
            || self.execution_binding_with_cwd(source)? != self.execution_binding_with_cwd(target)?
        {
            return Err(KernelDbError::Validation("successor no longer matches the project's admission or execution directory".into()));
        }
        Ok(())
    }

    /// Resolve membership from the live supervisor chain, never from the
    /// conversation's workspace or the principal who requested the context.
    pub(crate) fn resolve_project(
        &self,
        selector: ProjectSelector<'_>,
        action: ProjectAction,
    ) -> KernelDbResult<Option<ResolvedProject>> {
        let context_id = match action {
            ProjectAction::Discover { context_id } => context_id,
            ProjectAction::Place { supervisor, .. } => supervisor,
        };
        let Some(context) = self.get_context(context_id)? else { return Ok(None) };
        if context.context_state != ContextState::Live || context.archived_at.is_some() {
            return Ok(None);
        }
        let Some(performer) = context.performer else { return Ok(None) };
        let Ok(root) = self.lineage_root_of_context(context_id)? else { return Ok(None) };
        let Some(member) = self.project_grant(selector, root, performer)? else { return Ok(None) };
        let ProjectAction::Place { supervisor, worker } = action else { return Ok(Some(member)) };
        let allowed: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_project_place
             WHERE workspace_id = ?1 AND lineage_root = ?2 AND placer = ?3 AND worker = ?4)",
            params![blob_param(member.workspace_id.as_bytes()), blob_param(root.as_bytes()),
                    blob_param(performer.as_bytes()), blob_param(worker.as_bytes())],
            |row| row.get(0),
        )?;
        if !allowed {
            return Ok(None);
        }
        let selector = ProjectSelector::Id(member.workspace_id);
        let Some(mut project) = self.project_grant(selector, root, worker)? else { return Ok(None) };
        project.placer = Some(ProjectPlacer { supervisor, performer, grant_id: member.grant_id });
        Ok(Some(project))
    }

    fn project_grant(
        &self,
        selector: ProjectSelector<'_>,
        lineage_root: PrincipalId,
        performer: PrincipalId,
    ) -> KernelDbResult<Option<ResolvedProject>> {
        let (id, label) = match selector {
            ProjectSelector::Id(id) => (Some(id), None),
            ProjectSelector::Label(label) => (None, Some(label)),
        };
        let mut stmt = self.conn.prepare_cached(
            "SELECT p.workspace_id, p.revision, p.export_revision, p.fingerprint, p.export,
                    p.generation, p.accepted_root, p.accepted_profile, p.start_rel_cwd,
                    u.operations, u.grant_id
             FROM workspace_project_use u
             JOIN characters c ON c.principal_id = u.performer
             JOIN workspace_projects p ON p.workspace_id = u.workspace_id
             JOIN workspaces w ON w.workspace_id = p.workspace_id
             WHERE u.lineage_root = ?1 AND u.performer = ?2 AND c.retired_at IS NULL
               AND w.archived_at IS NULL AND w.label <> '__default'
               AND (w.workspace_id = ?3 OR w.label = ?4)",
        )?;
        let mut rows = stmt.query(params![
            blob_param(lineage_root.as_bytes()), blob_param(performer.as_bytes()),
            id.as_ref().map(|id| blob_param(id.as_bytes())), label,
        ])?;
        let Some(row) = rows.next()? else { return Ok(None) };
        let pinned_export = match row.get::<_, Option<String>>(3)? {
            None => None,
            Some(fingerprint) => Some(PinnedProjectExport {
                fingerprint,
                export: row.get(4)?,
                generation: row.get(5)?,
                accepted_root: row.get(6)?,
                accepted_profile: match row.get::<_, String>(7)?.as_str() {
                    "read_only" => kaijutsu_types::kaishd::Profile::ReadOnly,
                    "exec" => kaijutsu_types::kaishd::Profile::Exec,
                    _ => return Err(KernelDbError::Corrupt("invalid project execution profile".into())),
                },
            }),
        };
        Ok(Some(ResolvedProject {
            placer: None,
            workspace_id: read_workspace_id(row, 0)?,
            revision: row.get(1)?,
            export_revision: row.get(2)?,
            pinned_export,
            start_rel_cwd: row.get(8)?,
            operations: row.get(9)?,
            grant_id: read_uuid(row, 10)?,
            lineage_root,
            performer,
        }))
    }

    fn is_project_workspace(&self, id: WorkspaceId) -> KernelDbResult<bool> {
        Ok(self.conn.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM workspace_projects WHERE workspace_id = ?1)",
        )?.query_row(params![blob_param(id.as_bytes())], |r| r.get(0))?)
    }

    pub(super) fn require_path_workspace(&self, id: WorkspaceId) -> KernelDbResult<()> {
        if self.is_project_workspace(id)? {
            return Err(KernelDbError::Validation("a project cannot be used as a local path filter".into()));
        }
        Ok(())
    }

    /// Even a revoked or providerless placement rules out a local fallback.
    pub(crate) fn has_project(&self, context: ContextId) -> KernelDbResult<bool> {
        Ok(self.conn.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM context_project WHERE context_id = ?1)",
        )?.query_row(params![blob_param(context.as_bytes())], |r| r.get(0))?)
    }

    pub(super) fn require_no_project(&self, context: ContextId) -> KernelDbResult<()> {
        if self.has_project(context)? {
            return Err(KernelDbError::Validation("a project context cannot use a local workspace".into()));
        }
        Ok(())
    }

    /// Legacy path lists stay visible. Project discovery requires the actor's
    /// own context, even for a request addressed to someone else's workspace.
    pub(crate) fn visible_workspace(
        &self,
        id: WorkspaceId,
        context_id: Option<ContextId>,
        actor: PrincipalId,
    ) -> KernelDbResult<Option<VisibleWorkspace>> {
        if !self.is_project_workspace(id)? {
            return Ok(Some(VisibleWorkspace::Paths));
        }
        let Some(context_id) = context_id else { return Ok(None) };
        let action = ProjectAction::Discover { context_id };
        Ok(self.resolve_project(ProjectSelector::Id(id), action)?
            .filter(|p| p.performer == actor)
            .map(|p| VisibleWorkspace::Project { operations: p.operations, pin: p.pinned_export }))
    }

    /// Get or create the `__default` workspace (for conversations and file cache).
    /// Returns the workspace ID.
    pub fn get_or_create_default_workspace(
        &self,
        created_by: PrincipalId,
    ) -> KernelDbResult<WorkspaceId> {
        self.get_or_create_builtin_workspace("__default", "Default workspace", created_by)
    }

    /// Get or create a built-in workspace by label.
    pub(super) fn get_or_create_builtin_workspace(
        &self,
        label: &str,
        description: &str,
        created_by: PrincipalId,
    ) -> KernelDbResult<WorkspaceId> {
        if let Some(ws) = self.get_workspace_by_label(label)? {
            return Ok(ws.workspace_id);
        }
        let ws_id = WorkspaceId::new();
        let row = WorkspaceRow {
            workspace_id: ws_id,
            label: label.to_string(),
            description: Some(description.to_string()),
            created_at: now_millis(),
            created_by,
            archived_at: None,
        };
        self.insert_workspace(&row)?;
        info!(workspace_id = %ws_id.to_hex(), label, "Created built-in workspace");
        Ok(ws_id)
    }

    /// Insert a new workspace.
    pub fn insert_workspace(&self, row: &WorkspaceRow) -> KernelDbResult<()> {
        validate_label(&row.label)?;

        self.conn
            .execute(
                "INSERT INTO workspaces (
                workspace_id, label, description, created_at,
                created_by, archived_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    blob_param(row.workspace_id.as_bytes()),
                    row.label,
                    row.description,
                    row.created_at,
                    blob_param(row.created_by.as_bytes()),
                    row.archived_at,
                ],
            )
            .map_err(|e| {
                map_unique_violation(e, format!("workspace label '{}' already in use", row.label))
            })?;
        Ok(())
    }

    /// Get a workspace by ID.
    pub fn get_workspace(&self, id: WorkspaceId) -> KernelDbResult<Option<WorkspaceRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT workspace_id, label, description, created_at,
                    created_by, archived_at
             FROM workspaces WHERE workspace_id = ?1",
        )?;

        let mut rows = stmt.query(params![blob_param(id.as_bytes())])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row_to_workspace_row(row)?))
        } else {
            Ok(None)
        }
    }

    /// Get a workspace by label.
    pub fn get_workspace_by_label(&self, label: &str) -> KernelDbResult<Option<WorkspaceRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT workspace_id, label, description, created_at,
                    created_by, archived_at
             FROM workspaces WHERE label = ?1",
        )?;

        let mut rows = stmt.query(params![label])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row_to_workspace_row(row)?))
        } else {
            Ok(None)
        }
    }

    /// List active (non-archived) workspaces.
    pub fn list_workspaces(&self) -> KernelDbResult<Vec<WorkspaceRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT workspace_id, label, description, created_at,
                    created_by, archived_at
             FROM workspaces
             WHERE archived_at IS NULL
             ORDER BY label",
        )?;

        let rows = stmt.query_map([], row_to_workspace_row)?;
        Ok(rows.collect::<SqliteResult<Vec<_>>>()?)
    }

    /// Archive a workspace (soft delete). Returns true if it was active.
    pub fn archive_workspace(&self, id: WorkspaceId) -> KernelDbResult<bool> {
        let now = now_millis();
        let updated = self.conn.execute(
            "UPDATE workspaces SET archived_at = ?1
             WHERE workspace_id = ?2 AND archived_at IS NULL",
            params![now, blob_param(id.as_bytes())],
        )?;
        Ok(updated > 0)
    }

    /// Insert a workspace path.
    pub fn insert_workspace_path(&self, row: &WorkspacePathRow) -> KernelDbResult<()> {
        self.require_path_workspace(row.workspace_id)?;
        self.conn
            .execute(
                "INSERT INTO workspace_paths (workspace_id, path, read_only, created_at)
             VALUES (?1, ?2, ?3, ?4)",
                params![
                    blob_param(row.workspace_id.as_bytes()),
                    row.path,
                    row.read_only as i64,
                    row.created_at,
                ],
            )
            .map_err(|e| {
                map_unique_violation(e, format!("workspace path '{}' already exists", row.path))
            })?;
        Ok(())
    }

    /// List paths for a workspace.
    pub fn list_workspace_paths(
        &self,
        workspace_id: WorkspaceId,
    ) -> KernelDbResult<Vec<WorkspacePathRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT workspace_id, path, read_only, created_at
             FROM workspace_paths WHERE workspace_id = ?1
             ORDER BY path",
        )?;

        let rows = stmt.query_map(params![blob_param(workspace_id.as_bytes())], |row| {
            let ro: i64 = row.get(2)?;
            Ok(WorkspacePathRow {
                workspace_id: read_workspace_id(row, 0)?,
                path: row.get(1)?,
                read_only: ro != 0,
                created_at: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<SqliteResult<Vec<_>>>()?)
    }

    /// Get workspace paths for a context (via contexts.workspace_id FK).
    /// Returns None if context has no workspace bound.
    pub fn context_workspace_paths(
        &self,
        context_id: ContextId,
    ) -> KernelDbResult<Option<Vec<WorkspacePathRow>>> {
        let ctx = self
            .get_context(context_id)?
            .ok_or_else(|| KernelDbError::NotFound(format!("context {}", context_id.short())))?;
        match ctx.workspace_id {
            Some(ws_id) => {
                let paths = self.list_workspace_paths(ws_id)?;
                Ok(Some(paths))
            }
            None => Ok(None),
        }
    }

    /// Check whether a path is allowed by a context's workspace.
    ///
    /// Returns `None` if the context has no workspace (unbound = kernel perimeter
    /// defaults, no restriction). Returns `Some(read_only)` if the path falls
    /// under a workspace path. Returns an error if the path is outside all
    /// workspace paths (bound context, path not in scope).
    pub fn check_workspace_path(
        &self,
        context_id: ContextId,
        path: &str,
    ) -> KernelDbResult<Option<bool>> {
        self.require_no_project(context_id)?;
        let ws_paths = match self.context_workspace_paths(context_id)? {
            None => return Ok(None), // unbound context — no workspace restriction
            Some(paths) => paths,
        };

        // Find longest-prefix match among workspace paths
        let mut best: Option<&WorkspacePathRow> = None;
        for wp in &ws_paths {
            if path == wp.path || path.starts_with(&format!("{}/", wp.path)) {
                match best {
                    None => best = Some(wp),
                    Some(prev) if wp.path.len() > prev.path.len() => best = Some(wp),
                    _ => {}
                }
            }
        }

        match best {
            Some(wp) => Ok(Some(wp.read_only)),
            None => Err(KernelDbError::Validation(format!(
                "path '{}' is outside workspace scope",
                path,
            ))),
        }
    }
}

mod operator;

#[cfg(test)]
mod tests;
