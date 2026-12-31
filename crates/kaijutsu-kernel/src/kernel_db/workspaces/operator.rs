//! Operator writes for project definitions and grants.

use super::*;
use kaijutsu_types::kaishd::normalize_rel_cwd;

impl KernelDb {
    pub(crate) fn create_workspace_project(
        &self,
        row: &WorkspaceRow,
        pin: Option<&PinnedProjectExport>,
        start_rel_cwd: &str,
        defaults: &BTreeMap<String, String>,
    ) -> KernelDbResult<()> {
        if row.label == "__default" {
            return Err(KernelDbError::Validation("the default workspace cannot become a project".into()));
        }
        let cwd = normalize_rel_cwd(start_rel_cwd).map_err(KernelDbError::Validation)?;
        if pin.is_none() && !cwd.is_empty() {
            return Err(KernelDbError::Validation("a board-only project cannot have a starting directory".into()));
        }
        let json = serde_json::to_string(defaults)
            .map_err(|_| KernelDbError::Validation("project defaults must map names to strings".into()))?;
        parse_project_defaults(&json)?;
        self.in_transaction(|db| {
            db.insert_workspace(row)?;
            db.conn.execute(
                "INSERT INTO workspace_projects
                 (workspace_id, revision, fingerprint, export, generation, accepted_root, accepted_profile,
                  start_rel_cwd, defaults_json)
                 VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![blob_param(row.workspace_id.as_bytes()), pin.map(|p| p.fingerprint.as_str()),
                    pin.map(|p| p.export.as_str()), pin.map(|p| p.generation.as_str()),
                    pin.map(|p| p.accepted_root.as_str()), pin.map(|p| p.accepted_profile.as_str()), cwd, json],
            )?;
            Ok(())
        })
    }

    pub(crate) fn change_workspace_project_use(
        &self, label: &str, root: &str, performer: &str, operations: Option<u8>,
    ) -> KernelDbResult<()> {
        self.in_transaction(|db| {
            let (project, profile) = db.active_operator_project(label)?;
            let root = db.project_character(root, true)?;
            let performer = db.project_character(performer, false)?;
            let project = blob_param(project.as_bytes());
            let root = blob_param(root.as_bytes());
            let performer = blob_param(performer.as_bytes());
            if let Some(operations) = operations {
                match (operations, profile.as_deref()) {
                    (0, _) | (1, Some("read_only" | "exec")) | (7, Some("exec")) => (),
                    _ => return Err(KernelDbError::Validation("requested use exceeds the project's export profile".into())),
                }
                let grant = uuid::Uuid::new_v4();
                db.conn.execute(
                    "INSERT INTO workspace_project_use (workspace_id, lineage_root, performer, operations, grant_id)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![project, root, performer, operations, blob_param(grant.as_bytes())],
                ).map_err(|e| map_unique_violation(e, "project use is already granted; revoke it before granting again"))?;
            } else if db.conn.execute(
                "DELETE FROM workspace_project_use WHERE workspace_id = ?1 AND lineage_root = ?2 AND performer = ?3",
                params![project, root, performer],
            )? == 0 {
                return Err(KernelDbError::Validation("no matching project use grant".into()));
            }
            Ok(())
        })
    }

    pub(crate) fn change_workspace_project_placement(
        &self, label: &str, root: &str, placer: &str, worker: &str, grant: bool,
    ) -> KernelDbResult<()> {
        self.in_transaction(|db| {
            let (project, _) = db.active_operator_project(label)?;
            let root = db.project_character(root, true)?;
            let placer = db.project_character(placer, false)?;
            let worker = db.project_character(worker, false)?;
            let project = blob_param(project.as_bytes());
            let root = blob_param(root.as_bytes());
            let placer = blob_param(placer.as_bytes());
            let worker = blob_param(worker.as_bytes());
            let keys = params![project, root, placer, worker];
            if grant {
                db.conn.execute(
                    "INSERT INTO workspace_project_place (workspace_id, lineage_root, placer, worker)
                     VALUES (?1, ?2, ?3, ?4)", keys,
                ).map_err(|e| map_unique_violation(e, "project placement is already granted"))?;
            } else if db.conn.execute(
                "DELETE FROM workspace_project_place
                 WHERE workspace_id = ?1 AND lineage_root = ?2 AND placer = ?3 AND worker = ?4", keys,
            )? == 0 {
                return Err(KernelDbError::Validation("no matching project placement grant".into()));
            }
            Ok(())
        })
    }

    fn active_operator_project(&self, label: &str) -> KernelDbResult<(WorkspaceId, Option<String>)> {
        self.conn.query_row(
            "SELECT p.workspace_id, p.accepted_profile FROM workspace_projects p JOIN workspaces w USING (workspace_id)
             WHERE w.label = ?1 AND w.label <> '__default' AND w.archived_at IS NULL",
            [label], |row| Ok((read_workspace_id(row, 0)?, row.get(1)?)),
        ).optional()?.ok_or_else(|| KernelDbError::Validation(format!("active project {label:?} not found")))
    }

    fn project_character(&self, name: &str, root: bool) -> KernelDbResult<PrincipalId> {
        let row = self.get_character_by_name(name)?.filter(|row| row.retired_at.is_none())
            .ok_or_else(|| KernelDbError::Validation(format!("live character {name:?} not found")))?;
        if root && !row.root {
            return Err(KernelDbError::Validation(format!("character {name:?} is not a lineage root")));
        }
        Ok(row.principal_id)
    }
}
