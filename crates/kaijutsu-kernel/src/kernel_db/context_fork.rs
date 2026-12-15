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
        let env = self.get_context_env(source)?;
        let egress = self.list_context_egress(source)?;
        // A parent's context-scoped MCP grants name servers declared for the
        // parent alone; the child keeps the rest of the loadout.
        let (binding, converted) = self.forkable_binding(source)?;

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
        if let Some(binding) = binding {
            Self::write_binding(&tx, row.context_id, &binding)?;
            // The cut to the file's grants is what the file wrote into the child.
            if converted {
                Self::write_basis_on(&tx, row.context_id, &binding)?;
            }
        }
        Self::copy_binding_revocations_on(&tx, source, row.context_id)?;
        // Attachments travel with the fork: the child joins the SAME tracks as the
        // parent (docs/tracks.md §3 — "The context binds; the child inherits the
        // bind at fork"). The child re-binds via create/fork rc on the way up so
        // the track never has to watch for forks. A non-musician parent has no
        // attachments — the copy is a clean no-op.
        Self::copy_attachments_for_fork(&tx, source, row.context_id)?;
        Self::copy_controls_for_fork(&tx, source, row.context_id)?;
        // The child is the same character as its source, answering to it.
        super::context_characters::copy_character_into(&tx, source, row.context_id)?;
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
    /// The second value is whether the binding was cut to a character's file.
    fn forkable_binding(&self, source: ContextId) -> KernelDbResult<(Option<crate::mcp::ContextToolBinding>, bool)> {
        let table = match self.get_context(source)?.and_then(|row| row.performer) {
            Some(performer) => self.placement_authority_for(performer, ContextPlacement::Kernel)?,
            None => None,
        };
        let converted = table.is_some();
        let binding = self.get_context_binding(source)?.map(|binding| {
            let binding = if binding.ceiling.is_some() || table.is_some() { binding.effective_stored() } else { binding };
            let mut binding = binding.without_context_scoped();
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
        Ok((binding, converted))
    }

    /// Copy the capability binding (flags + instances + tools + facades +
    /// sticky names) from `source` to `target`. No-op if the source has no
    /// binding. The child can later attenuate (self-narrow) but inherits the
    /// parent's loadout as its starting point, without the parent's
    /// context-scoped MCP server grants.
    pub fn copy_context_binding(
        &mut self,
        source: ContextId,
        target: ContextId,
    ) -> KernelDbResult<bool> {
        match self.forkable_binding(source)? {
            (Some(binding), converted) => {
                self.upsert_context_binding(target, &binding)?;
                if converted {
                    self.write_binding_basis(target, &binding)?;
                }
                self.copy_binding_revocations(source, target)?;
                Ok(true)
            }
            (None, _) => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests;
