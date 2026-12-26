//! Folding a person's model console into their own console.

use super::*;

impl KernelDb {
    /// Offline only. Keep the person's identity, shell, approval lineage
    /// and credentials. The former model log remains addressable by ID.
    pub fn consolidate_console(&self, name: &str, previous: ContextId) -> KernelDbResult<ContextId> {
        self.in_transaction(|db| {
            let owner = db.get_character_by_name(name)?
                .filter(|c| c.is_live_root())
                .ok_or_else(|| KernelDbError::Validation(format!("'{name}' is not a live person")))?;
            let root = owner.root_ctx.ok_or_else(|| KernelDbError::Validation("missing human console".into()))?;
            if owner.console_ctx != Some(previous) || previous == root || db.console_owner(previous)? != Some(owner.principal_id) {
                return Err(KernelDbError::Validation("the selected model console does not match the person's sheet".into()));
            }
            let shell = db.get_context(root)?.ok_or_else(|| KernelDbError::NotFound(root.to_string()))?;
            let old = db.get_context(previous)?.ok_or_else(|| KernelDbError::NotFound(previous.to_string()))?;
            if shell.is_archived() || shell.concluded_at.is_some() || shell.supervisor_ctx.is_some()
                || shell.performer != Some(owner.principal_id) || old.is_archived()
                || old.supervisor_ctx != Some(root) || old.performer.is_none() || owner.mcp_hub_ctx == Some(previous)
            {
                return Err(KernelDbError::Validation("invalid human and model console pair".into()));
            }
            if !db.list_unresolved_asks()?.is_empty() {
                return Err(KernelDbError::Validation("settle pending and claimed ledger requests before consolidation".into()));
            }
            if let Some(holder) = db.find_context_by_label("console")?
                && holder.context_id != root && holder.context_id != previous
            {
                return Err(KernelDbError::Validation(format!(
                    "context {} already holds console, cannot move the label to {}", holder.context_id.short(), root.short()
                )));
            }
            let archived = db.archive_with_shadows(previous)?;
            if !archived.context {
                return Err(KernelDbError::Validation("the model console is already archived".into()));
            }
            for source in std::iter::once(previous).chain(archived.shadows) {
                for child in db.actors_of(source)? {
                    db.set_context_supervisor(child, Some(root))?;
                }
            }
            if let Some(hub) = owner.mcp_hub_ctx
                && let Some(row) = db.get_context(hub)?
                && !row.is_archived() && row.label == Some(format!("mcp/{name}"))
            {
                db.update_label(hub, Some("mcp/console"))?;
            }
            db.update_label(root, Some("console"))?;
            db.conn.execute("UPDATE characters SET name = 'console' WHERE principal_id = ?1", [blob_param(owner.principal_id.as_bytes())])?;
            Ok(root)
        })
    }
}

#[cfg(test)]
mod tests;
