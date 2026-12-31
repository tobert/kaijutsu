//! Direct project placement. A failed create keeps its rc diagnostics, not
//! a worker that can be driven, promoted or copied into a fresh context.

use kaijutsu_types::{ContextId, PrincipalId, kaishd::Profile};

use crate::kernel_db::{KernelDb, KernelDbError, KernelDbResult, ProjectAction, ProjectSelector, ResolvedProject};
use crate::mcp::{Capability, InstanceId};
use super::{KjCaller, KjDispatcher};

pub(super) struct ProjectCreate<'a> {
    dispatcher: &'a KjDispatcher,
    supervisor: ContextId,
    actor: PrincipalId,
    project: ResolvedProject,
    pending: Option<ContextId>,
}

fn check_supervisor(db: &KernelDb, supervisor: ContextId, actor: PrincipalId) -> KernelDbResult<()> {
    db.require_project_ready(supervisor)?;
    if db.context_holder(supervisor)? != Some(actor)
        || !db.get_context_binding(supervisor)?.is_some_and(|b| {
            b.allows(&Capability::Supervise) || b.allows(&Capability::Operator)
        })
    {
        return Err(KernelDbError::Validation("project placement requires the direct supervisor's own authority".into()));
    }
    Ok(())
}

impl<'a> ProjectCreate<'a> {
    pub(super) async fn prepare(
        dispatcher: &'a KjDispatcher, label: &str, supervisor: ContextId, worker: PrincipalId, caller: &KjCaller,
    ) -> Result<Self, String> {
        let actor = caller.inv.actor_id;
        if caller.inv.context_id != Some(supervisor) {
            return Err("--supervisor must be your current context for project placement".into());
        }
        let unavailable = || format!("project '{label}' is not available for this placement");
        let project = {
            let db = dispatcher.kernel_db().lock();
            check_supervisor(&db, supervisor, actor).map_err(|e| e.to_string())?;
            let action = ProjectAction::Place { supervisor, worker };
            db.resolve_project(ProjectSelector::Label(label), action)
                .map_err(|e| e.to_string())?.ok_or_else(unavailable)?
        };
        if let Some(pin) = &project.pinned_export {
            match (project.operations, pin.accepted_profile) {
                (1, _) | (7, Profile::Exec) => {}
                _ => return Err(unavailable()),
            }
            dispatcher.kernel().execution().validate_project_cwd(
                &pin.binding(), &pin.accepted_root, pin.accepted_profile, &project.start_rel_cwd,
            ).await?;
        } else if project.operations != 0 {
            return Err(unavailable());
        }
        Ok(Self { dispatcher, supervisor, actor, project, pending: None })
    }

    pub(super) fn insert(&self, db: &KernelDb, child: ContextId) -> KernelDbResult<()> {
        check_supervisor(db, self.supervisor, self.actor)?;
        db.begin_project_create(child, &self.project)?;
        if self.project.pinned_export.is_none() {
            db.start_actor_instance(child)?;
        }
        Ok(())
    }

    pub(super) fn committed(&mut self, child: ContextId) {
        self.pending = Some(child);
    }

    pub(super) async fn activate(&mut self, caller: &KjCaller) -> Result<(), String> {
        let child = self.pending.ok_or("project worker was not committed")?;
        let d = self.dispatcher;
        if let Some(report) = super::session::create_lifecycle_report(&d.kernel_db().lock(), child)? {
            return Err(format!("rc create lifecycle did not succeed: {report}"));
        }
        if !d.has_usable_loadout(child)? || d.bound_with_nothing_loaded(child, caller.inv.principal_id).await?.is_some() {
            return Err("rc create lifecycle did not load a usable tool set".into());
        }
        let db = d.kernel_db().lock();
        db.in_transaction(|db| {
            if caller.cancel.is_cancelled() {
                return Err(KernelDbError::Validation("project create was cancelled".into()));
            }
            check_supervisor(db, self.supervisor, self.actor)?;
            let binding = db.get_context_binding(child)?.ok_or_else(|| KernelDbError::Validation("missing worker loadout".into()))?;
            let tool = |instance: &str, name: &str| binding.allows_tool(&InstanceId::new(instance), name);
            let compatible = match self.project.operations {
                0 => !binding.is_empty(),
                // On an exec export a reader's ordinary shell still runs
                // standalone kj, not provider programs. The shipped reviewer
                // reads through the typed file tool; do not add a facade.
                1 => tool("builtin.file", "read") && (tool("builtin.shell", "shell")
                    || tool("builtin.shell_readonly", "shell_readonly")),
                7 => binding.allows(&Capability::Exec) && tool("builtin.shell", "shell")
                    && ["read", "edit", "write"].iter().all(|name| tool("builtin.file", name)),
                _ => false,
            };
            if !compatible {
                return Err(KernelDbError::Validation("the worker's effective loadout cannot use the selected project access".into()));
            }
            db.finish_project_create(child, &self.project)
        }).map_err(|e| e.to_string())?;
        self.pending = None;
        drop(db);
        d.membership_changed();
        Ok(())
    }
}

impl Drop for ProjectCreate<'_> {
    fn drop(&mut self) {
        let Some(child) = self.pending else { return };
        let d = self.dispatcher;
        let archived = d.kernel_db().lock().archive_with_shadows(child);
        match archived {
            Ok(result) => {
                let ids = std::iter::once(child).chain(result.shadows.iter().copied());
                d.archived_in_router(ids.clone());
                d.archived_membership_changed(ids);
            }
            Err(error) => tracing::error!(%child, %error, "could not archive an inert project worker"),
        }
    }
}
