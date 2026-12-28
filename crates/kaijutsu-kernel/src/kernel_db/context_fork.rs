//! Forked contexts: config, binding, and character copies.

use super::*;

impl KernelDb {
    /// Atomically create a forked context: the document row, the context row,
    /// the child's `cwd`, and the env + egress + capability-binding config
    /// copied from `source`, all in ONE transaction.
    ///
    /// `cwd` is the caller's: `kj fork` passes the source's cwd or `--pwd`
    /// after checking that `cd` enters it. `None` leaves the child without
    /// a cwd.
    ///
    /// One all-or-nothing write: a failure on any write rolls the whole fork
    /// back and leaves no context row, so no fork is left committed without
    /// its config (under deny-by-default, one with no loadout is locked out).
    ///
    /// The source config is read up front (SELECTs) so the transaction holds
    /// only the writes.
    pub fn insert_forked_context(
        &mut self,
        row: &ContextRow,
        default_workspace_id: WorkspaceId,
        source: ContextId,
        cwd: Option<&str>,
    ) -> KernelDbResult<()> {
        self.insert_forked_context_then(row, default_workspace_id, source, cwd, |_| Ok(()))
    }

    /// Atomically fork a context AND copy its unchanged live block rows via
    /// `INSERT ... SELECT` inside the same SQLite transaction.
    pub fn insert_forked_context_with_block_copy(
        &mut self,
        row: &ContextRow,
        default_workspace_id: WorkspaceId,
        source: ContextId,
        cwd: Option<&str>,
    ) -> KernelDbResult<()> {
        let target = row.context_id;
        self.insert_forked_context_then(row, default_workspace_id, source, cwd, |tx| {
            Self::copy_block_rows_for_fork(tx, source, target)
        })
    }

    /// [`Self::insert_forked_context`], running `then` inside the same
    /// transaction after the child's `documents` and `contexts` rows exist.
    pub(crate) fn insert_forked_context_then(
        &mut self,
        row: &ContextRow,
        default_workspace_id: WorkspaceId,
        source: ContextId,
        cwd: Option<&str>,
        then: impl FnOnce(&Connection) -> KernelDbResult<()>,
    ) -> KernelDbResult<()> {
        let execution = self.execution_binding_with_cwd(source)?;
        let env = self.get_context_env(source)?;
        let egress = self.list_context_egress(source)?;
        // A parent's context-scoped MCP grants name servers declared for the
        // parent alone; the child keeps the rest of the loadout.
        // Read outside the transaction, where an observed file change is pruned.
        let (binding, basis) = self.forkable_binding(source)?;

        let ws_id = row.workspace_id.unwrap_or(default_workspace_id);
        let doc = DocumentRow {
            document_id: row.context_id,
            workspace_id: ws_id,
            doc_kind: DocKind::Conversation,
            language: None,
            path: None,
            created_at: row.created_at,
            created_by: row.created_by,
        };

        let tx = self.conn.transaction()?;
        Self::write_document_or_ignore(&tx, &doc)?;
        Self::write_context(&tx, row)?;
        if let Some(cwd) = cwd {
            Self::write_context_shell(
                &tx,
                &ContextShellRow {
                    context_id: row.context_id,
                    cwd: Some(cwd.to_string()),
                    updated_at: now_millis(),
                },
            )?;
        }
        for var in &env {
            Self::write_context_env(&tx, row.context_id, &var.key, &var.value)?;
        }
        for host in &egress {
            Self::write_context_egress(&tx, row.context_id, host)?;
        }
        if let Some((binding, rel_cwd)) = &execution {
            Self::write_execution_binding(&tx, row.context_id, binding, rel_cwd)?;
        }
        if let Some(binding) = binding {
            Self::write_binding(&tx, row.context_id, &binding)?;
        }
        // The cut to the file's grants is what the file wrote into the child.
        if let Some(basis) = &basis {
            Self::write_basis_on(&tx, row.context_id, basis)?;
        }
        Self::copy_binding_revocations_on(&tx, source, row.context_id)?;
        // Attachments travel with the fork: the child joins the SAME tracks as the
        // parent (docs/time.md §3 — "The context binds; the child inherits the
        // bind at fork"). The child re-binds via create/fork rc on the way up so
        // the track never has to watch for forks. A non-musician parent has no
        // attachments — the copy is a clean no-op.
        Self::copy_attachments_for_fork(&tx, source, row.context_id)?;
        Self::copy_controls_for_fork(&tx, source, row.context_id)?;
        // The child is the same character as its source, answering to it.
        super::context_characters::copy_character_into(&tx, source, row.context_id)?;
        Self::start_actor_on(&tx, row.context_id)?;
        then(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// The binding a child starts from: the source's, without its
    /// context-scoped servers and, for a converted source, only the entries
    /// that pass every check, so a child never holds more than its source.
    ///
    /// A converted source's child is a kernel context performed by the same
    /// character, so its binding is also cut to the character's `[native]`
    /// grants (not the ceiling: an activated optional entry does not follow),
    /// and a character with no usable `[native]` table refuses the fork.
    /// The second value is the child's grant basis when its source is
    /// converted: the binding itself, or, for a source with no binding row (a
    /// reset context), the source's own basis cut to the same grants minus
    /// what the source revoked, so the child can take back what the file
    /// gave its source.
    fn forkable_binding(
        &self,
        source: ContextId,
    ) -> KernelDbResult<(Option<crate::mcp::ContextToolBinding>, Option<crate::mcp::ContextToolBinding>)> {
        let table = match self.get_context(source)?.and_then(|row| row.performer) {
            Some(performer) => self.placement_authority_for(performer, ContextPlacement::Kernel)?,
            None => None,
        };
        let binding = self.get_context_binding(source)?.map(|binding| {
            let binding = if binding.ceiling.is_some() || table.is_some() { binding.effective_stored() } else { binding };
            let mut binding = binding.without_context_scoped().without_not_inherited();
            if let Some(table) = &table {
                let mut cut = crate::mcp::ContextToolBinding::new();
                for cap in binding.capabilities().into_iter().filter(|cap| table.grants.allows(cap)) {
                    cut.grant(cap);
                }
                let mut names = std::mem::take(&mut binding.name_map);
                names.retain(|_, (instance, tool)| cut.allows_tool(instance, tool));
                cut.name_map = names;
                binding = cut;
            }
            binding
        });
        let basis = match (&table, &binding) {
            (None, _) => None,
            (Some(_), Some(binding)) => Some(binding.clone()),
            (Some(table), None) => {
                let revoked = self.binding_revocations(source)?;
                let mut basis = crate::mcp::ContextToolBinding::new();
                for cap in self.binding_basis(source)? {
                    if table.grants.allows(&cap) && !revoked.iter().any(|r| r.covers_in(&cap, Some(source))) {
                        basis.grant(cap);
                    }
                }
                Some(basis.without_not_inherited())
            }
        };
        Ok((binding, basis))
    }
}

#[cfg(test)]
mod tests;
