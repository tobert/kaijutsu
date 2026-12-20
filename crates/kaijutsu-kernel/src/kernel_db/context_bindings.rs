//! Context tool bindings: storage and CRUD.

use super::*;

/// What [`KernelDb::binding_read`] saw, all under one hold of the handle.
#[derive(Debug)]
pub struct BindingRead {
    /// The stored binding with its checks attached; `None` with no row.
    pub binding: Option<ContextToolBinding>,
    /// Only the checks (ceiling, revocations): empty for an unconverted context.
    pub checks: ContextToolBinding,
    /// [`KernelDb::binding_generation`] at the read.
    pub generation: u64,
}

/// What [`KernelDb::record_binding_revocation`] changed.
#[derive(Debug)]
pub struct RevocationUndo {
    label: String,
    added: bool,
    activations: Vec<String>,
}

impl KernelDb {
    /// Upsert a full `ContextToolBinding` for `context_id`.
    ///
    /// Transactional: bumps the parent row's `updated_at`, then wholesale
    /// replaces the child `context_binding_instances` / `context_binding_names`
    /// rows. Callers treat the binding as the unit of write. This matches the
    /// in-memory model (`Broker::set_binding` is also wholesale) and keeps
    /// restoration trivial (read parent → read children → fold).
    pub fn upsert_context_binding(
        &mut self,
        context_id: ContextId,
        binding: &ContextToolBinding,
    ) -> KernelDbResult<()> {
        let tx = self.conn.transaction()?;
        Self::write_binding(&tx, context_id, binding)?;
        tx.commit()?;
        self.bump_binding_generation(context_id);
        Ok(())
    }

    /// How many committed writes of `context_id`'s stored binding rows this
    /// handle has made, a prune included. A reader that holds a copy taken at
    /// an earlier count holds a stale one.
    pub fn binding_generation(&self, context_id: ContextId) -> u64 {
        self.binding_generations.lock().unwrap_or_else(|p| p.into_inner()).get(&context_id).copied().unwrap_or(0)
    }

    fn bump_binding_generation(&self, context_id: ContextId) {
        *self.binding_generations.lock().unwrap_or_else(|p| p.into_inner()).entry(context_id).or_insert(0) += 1;
    }

    /// Wholesale-replace a context's binding (parent flags + every child row)
    /// against `conn`. The caller owns the transaction: `upsert_context_binding`
    /// wraps a fresh one, `insert_forked_context` reuses its multi-write tx so
    /// the binding lands atomically alongside the rest of the fork. Does NOT
    /// commit — that is the caller's job.
    pub(super) fn write_binding(
        conn: &Connection,
        context_id: ContextId,
        binding: &ContextToolBinding,
    ) -> KernelDbResult<()> {
        conn.execute(
            "INSERT INTO context_bindings
                 (context_id, all_instances, all_facades, binding_admin, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(context_id) DO UPDATE SET
                 all_instances    = excluded.all_instances,
                 all_facades      = excluded.all_facades,
                 binding_admin    = excluded.binding_admin,
                 updated_at       = excluded.updated_at",
            params![
                blob_param(context_id.as_bytes()),
                binding.all_instances as i64,
                binding.all_facades as i64,
                binding.binding_admin as i64,
                now_millis(),
            ],
        )?;
        conn.execute(
            "DELETE FROM context_binding_instances WHERE context_id = ?1",
            params![blob_param(context_id.as_bytes())],
        )?;
        conn.execute(
            "DELETE FROM context_binding_names WHERE context_id = ?1",
            params![blob_param(context_id.as_bytes())],
        )?;
        conn.execute(
            "DELETE FROM context_binding_tools WHERE context_id = ?1",
            params![blob_param(context_id.as_bytes())],
        )?;
        conn.execute(
            "DELETE FROM context_binding_facades WHERE context_id = ?1",
            params![blob_param(context_id.as_bytes())],
        )?;
        conn.execute(
            "DELETE FROM context_binding_authorities WHERE context_id = ?1",
            params![blob_param(context_id.as_bytes())],
        )?;
        for (idx, instance) in binding.allowed_instances.iter().enumerate() {
            conn.execute(
                "INSERT INTO context_binding_instances (context_id, instance_id, order_idx)
                 VALUES (?1, ?2, ?3)",
                params![
                    blob_param(context_id.as_bytes()),
                    instance.as_str(),
                    idx as i64,
                ],
            )?;
        }
        for (idx, (instance, tool)) in binding.allowed_tools.iter().enumerate() {
            conn.execute(
                "INSERT INTO context_binding_tools
                     (context_id, instance_id, original_tool, order_idx)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    blob_param(context_id.as_bytes()),
                    instance.as_str(),
                    tool,
                    idx as i64,
                ],
            )?;
        }
        for (idx, facade) in binding.allowed_facades.iter().enumerate() {
            conn.execute(
                "INSERT INTO context_binding_facades (context_id, facade_id, order_idx)
                 VALUES (?1, ?2, ?3)",
                params![blob_param(context_id.as_bytes()), facade, idx as i64],
            )?;
        }
        // Authorities are a set (BTreeSet iterates sorted) — no order_idx.
        for authority in &binding.authorities {
            conn.execute(
                "INSERT INTO context_binding_authorities (context_id, authority)
                 VALUES (?1, ?2)",
                params![blob_param(context_id.as_bytes()), authority],
            )?;
        }
        for (visible_name, (instance, tool)) in &binding.name_map {
            conn.execute(
                "INSERT INTO context_binding_names
                     (context_id, visible_name, instance_id, original_tool)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    blob_param(context_id.as_bytes()),
                    visible_name,
                    instance.as_str(),
                    tool,
                ],
            )?;
        }
        Ok(())
    }

    /// Load a `ContextToolBinding` for `context_id`, or `None` if the context
    /// has never been bound. Deny-by-default: callers treat `None` (and an
    /// all-empty binding) as "grants nothing" — there is no first-touch
    /// auto-populate.
    ///
    /// With an authority service installed the result carries the
    /// character's ceiling and the context's recorded revocations; the stored
    /// rows are never touched by either.
    pub fn get_context_binding(
        &self,
        context_id: ContextId,
    ) -> KernelDbResult<Option<ContextToolBinding>> {
        Ok(self.binding_read(context_id)?.binding)
    }

    /// One consistent read, for a caller holding this handle's lock: the
    /// stored binding (checks attached) or `None`, the checks themselves for
    /// a context with no row, and the binding generation the read is at.
    pub fn binding_read(&self, context_id: ContextId) -> KernelDbResult<BindingRead> {
        // The ceiling check can narrow the stored rows (an observed file
        // change), so it runs before they are read, and the generation after.
        let checks = self.attach_ceiling(context_id, ContextToolBinding::new())?;
        let binding = self.stored_context_binding(context_id)?.map(|mut b| {
            b.ceiling = checks.ceiling.clone();
            b.revoked = checks.revoked.clone();
            b.scope = checks.scope;
            b
        });
        Ok(BindingRead { binding, checks, generation: self.binding_generation(context_id) })
    }

    /// `binding` bounded by the context's current authority ceiling and
    /// recorded revocations, if its character is converted. A context an
    /// internal actor performs is bounded to the console assist instance. Existing checks on
    /// `binding` are replaced. A revocation that cannot be read is an error:
    /// dropping it would lift a restriction. A context no file bounds keeps
    /// its stored grants as they are, whatever revocation rows it has.
    pub fn attach_ceiling(&self, context_id: ContextId, mut binding: ContextToolBinding) -> KernelDbResult<ContextToolBinding> {
        binding.ceiling = None;
        binding.revoked.clear();
        binding.scope = None;
        // A context an internal actor performs is bounded to its one
        // instance whatever its stored rows or a character file say, so
        // `kj binding allow` by a person cannot widen it.
        if self.context_performed_by_internal_actor(context_id)? {
            return Ok(binding
                .with_ceiling(crate::runtime::console_assist::assist_binding())
                .with_revocations(self.binding_revocations(context_id)?)
                .with_scope(context_id));
        }
        match self.authority.as_ref().and_then(|a| a.ceiling_for(self, context_id)) {
            Some(ceiling) => Ok(binding.with_ceiling(ceiling).with_revocations(self.binding_revocations(context_id)?).with_scope(context_id)),
            None => Ok(binding),
        }
    }

    /// Resolve `performer`'s authority file and latch it, durably. Call this
    /// before opening the transaction that creates a context of `performer`: a
    /// latch written inside a refused transaction rolls back with it.
    pub fn settle_authority(&self, performer: PrincipalId) -> KernelDbResult<()> {
        let Some(service) = self.authority.as_ref() else { return Ok(()) };
        service.converted(self, performer).map_err(KernelDbError::Validation)?;
        // A latched character's file is read here too, so a change is pruned
        // outside the transaction rather than skipped inside it.
        if self.character_authority_latched(performer)? {
            service.observe(self, performer).map_err(KernelDbError::Validation)?;
        }
        Ok(())
    }

    /// Whether a transaction is open on this connection.
    pub(crate) fn in_transaction_open(&self) -> bool {
        !self.conn.is_autocommit()
    }

    /// The authority table for a new context of `performer` in `placement`:
    /// `None` when no service is installed or the character is not converted.
    /// A converted character the kernel cannot place is a `Validation` error
    /// naming the character, the placement and the file.
    pub fn placement_authority_for(
        &self,
        performer: PrincipalId,
        placement: ContextPlacement,
    ) -> KernelDbResult<Option<crate::authority::PlacementAuthority>> {
        self.placement_authority_outcome(performer, placement, "nothing was created")
    }

    fn placement_authority_outcome(
        &self,
        performer: PrincipalId,
        placement: ContextPlacement,
        outcome: &str,
    ) -> KernelDbResult<Option<crate::authority::PlacementAuthority>> {
        let Some(service) = self.authority.as_ref() else { return Ok(None) };
        // Resolving an unsettled file would write the latch, and a latch
        // written in a transaction rolls back with a refused create.
        if !self.conn.is_autocommit()
            && !self.character_authority_latched(performer)?
            && service.would_convert(self, performer).map_err(KernelDbError::Validation)?
        {
            return Err(KernelDbError::Validation(format!(
                "the authority file of character {} was not settled before this transaction; \
                 call `settle_authority` before opening it",
                performer.short()
            )));
        }
        service.placement_authority_with(self, performer, placement, outcome).map_err(KernelDbError::Validation)
    }

    /// Where a converted context's grants come from, for a denial:
    /// `rc/<character>/authority.toml (placement native)`. `None` when its
    /// performer is not converted.
    pub fn authority_origin(&self, context_id: ContextId) -> KernelDbResult<Option<String>> {
        if !self.context_is_converted(context_id)? {
            return Ok(None);
        }
        let Some(performer) = self.get_context(context_id)?.and_then(|row| row.performer) else { return Ok(None) };
        let name = self.get_character(performer)?.map(|c| c.name).unwrap_or_default();
        let placement = crate::authority::placement_table(self.context_placement(context_id)?);
        Ok(Some(format!("rc/{name}/{} (placement {placement})", crate::authority::AUTHORITY_FILE)))
    }

    /// [`Self::placement_authority_for`] for an existing context: its performer
    /// and stored placement. `None` for a context with no performer.
    pub fn context_authority_table(
        &self,
        context_id: ContextId,
    ) -> KernelDbResult<Option<crate::authority::PlacementAuthority>> {
        let Some(row) = self.get_context(context_id)? else { return Ok(None) };
        let Some(performer) = row.performer else { return Ok(None) };
        self.placement_authority_outcome(performer, self.context_placement(context_id)?, "nothing was changed")
    }

    /// Whether `context_id`'s performer has an authority file or is latched.
    pub fn context_is_converted(&self, context_id: ContextId) -> KernelDbResult<bool> {
        let Some(service) = self.authority.as_ref() else { return Ok(false) };
        let Some(performer) = self.get_context(context_id)?.and_then(|row| row.performer) else { return Ok(false) };
        service.converted(self, performer).map_err(KernelDbError::Validation)
    }

    /// Lift a recorded revocation (a person turning the entry back on).
    pub fn remove_binding_revocation(&self, context_id: ContextId, capability: &str) -> KernelDbResult<()> {
        self.conn.execute(
            "DELETE FROM context_binding_revocations WHERE context_id = ?1 AND capability = ?2",
            params![blob_param(context_id.as_bytes()), capability],
        )?;
        Ok(())
    }

    /// Write the binding a converted context starts with, in the caller's
    /// transaction (the context row must already exist there).
    pub(crate) fn write_initial_binding(
        &self,
        context_id: ContextId,
        binding: &ContextToolBinding,
    ) -> KernelDbResult<()> {
        Self::write_binding(&self.conn, context_id, binding)?;
        self.bump_binding_generation(context_id);
        Ok(())
    }

    /// Record that `capability` (a `kj binding allow` label) was revoked from a
    /// converted context.
    pub fn add_binding_revocation(&self, context_id: ContextId, capability: &str) -> KernelDbResult<()> {
        // A label that does not parse is refused before anything is written.
        let revoked = crate::kj::binding::parse_capability(capability)
            .map_err(|e| KernelDbError::Validation(format!("revocation '{capability}': {e}")))?;
        self.in_savepoint("add_revocation", || {
            self.conn.execute(
                "INSERT OR IGNORE INTO context_binding_revocations (context_id, capability) VALUES (?1, ?2)",
                params![blob_param(context_id.as_bytes()), capability],
            )?;
            // What was taken away, and what it covers, is no longer switched on.
            for label in self.stored_labels("context_binding_activations", context_id)? {
                let covered = crate::kj::binding::parse_capability(&label).map(|c| revoked.covers_in(&c, Some(context_id))).unwrap_or(label == capability);
                if covered {
                    self.remove_binding_activation(context_id, &label)?;
                }
            }
            Ok(())
        })
    }

    /// [`Self::add_binding_revocation`] that remembers what it changed, so a
    /// refused binding write can put the revocation and the activations it
    /// deleted back. The reads and the writes are one unit: a fault in any of
    /// them leaves no revocation row behind.
    pub fn record_binding_revocation(&self, context_id: ContextId, capability: &str) -> KernelDbResult<RevocationUndo> {
        self.in_savepoint("record_revocation", || {
            let added = !self.stored_labels("context_binding_revocations", context_id)?.iter().any(|l| l == capability);
            let before = self.stored_labels("context_binding_activations", context_id)?;
            self.add_binding_revocation(context_id, capability)?;
            let after = self.stored_labels("context_binding_activations", context_id)?;
            Ok(RevocationUndo {
                label: capability.to_string(),
                added,
                activations: before.into_iter().filter(|l| !after.contains(l)).collect(),
            })
        })
    }

    /// Run `body` as one unit inside the caller's transaction or alone: a
    /// failure rolls back everything it wrote.
    fn in_savepoint<T>(&self, name: &str, body: impl FnOnce() -> KernelDbResult<T>) -> KernelDbResult<T> {
        self.conn.execute_batch(&format!("SAVEPOINT {name}"))?;
        match body() {
            Ok(v) => {
                self.conn.execute_batch(&format!("RELEASE {name}"))?;
                Ok(v)
            }
            Err(e) => {
                let _ = self.conn.execute_batch(&format!("ROLLBACK TO {name}; RELEASE {name}"));
                Err(e)
            }
        }
    }

    /// Put back what [`Self::record_binding_revocation`] changed.
    pub fn undo_binding_revocation(&self, context_id: ContextId, undo: &RevocationUndo) -> KernelDbResult<()> {
        if undo.added {
            self.remove_binding_revocation(context_id, &undo.label)?;
        }
        for label in &undo.activations {
            self.add_binding_activation(context_id, label)?;
        }
        Ok(())
    }

    fn stored_labels(&self, table: &str, context_id: ContextId) -> KernelDbResult<Vec<String>> {
        let mut stmt = self.conn.prepare(&format!("SELECT capability FROM {table} WHERE context_id = ?1 ORDER BY capability"))?;
        let labels = stmt
            .query_map(params![blob_param(context_id.as_bytes())], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(labels)
    }

    /// Record that a person switched on the optional `capability` for
    /// `context_id`.
    pub fn add_binding_activation(&self, context_id: ContextId, capability: &str) -> KernelDbResult<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO context_binding_activations (context_id, capability) VALUES (?1, ?2)",
            params![blob_param(context_id.as_bytes()), capability],
        )?;
        Ok(())
    }

    /// Whether the activation row existed.
    pub fn remove_binding_activation(&self, context_id: ContextId, capability: &str) -> KernelDbResult<bool> {
        let n = self.conn.execute(
            "DELETE FROM context_binding_activations WHERE context_id = ?1 AND capability = ?2",
            params![blob_param(context_id.as_bytes()), capability],
        )?;
        Ok(n > 0)
    }

    /// The optional entries switched on for `context_id`, in label order. A
    /// label that no longer parses is an error, not a skipped row.
    pub fn binding_activations(&self, context_id: ContextId) -> KernelDbResult<Vec<crate::mcp::Capability>> {
        let mut stmt = self.conn.prepare(
            "SELECT capability FROM context_binding_activations WHERE context_id = ?1 ORDER BY capability",
        )?;
        let labels = stmt
            .query_map(params![blob_param(context_id.as_bytes())], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        labels
            .iter()
            .map(|label| {
                crate::kj::binding::parse_capability(label).map_err(|e| {
                    KernelDbError::Validation(format!("stored activation '{label}' on {}: {e}", context_id.short()))
                })
            })
            .collect()
    }

    /// Delete every activation, on every context `performer` performs, whose
    /// exact label `file` no longer lists under `optional` for that context's
    /// placement (moved to `grants`, removed, or no table). Idempotent.
    /// `Ok(false)` when an open transaction means it was not done.
    pub fn prune_stale_activations(
        &self,
        performer: PrincipalId,
        file: &crate::authority::AuthorityFile,
    ) -> KernelDbResult<bool> {
        if !self.conn.is_autocommit() {
            return Ok(false);
        }
        let rows: Vec<(ContextId, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT a.context_id, a.capability FROM context_binding_activations a \
                 JOIN contexts c ON c.context_id = a.context_id WHERE c.performer = ?1",
            )?;
            let rows = stmt
                .query_map(params![blob_param(performer.as_bytes())], |row| Ok((read_context_id(row, 0)?, row.get::<_, String>(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        for (context, label) in rows {
            let listed = file
                .for_placement(self.context_placement(context)?)
                .is_some_and(|table| {
                    crate::kj::binding::parse_capability(&label).is_ok_and(|cap| table.optional.contains(&cap))
                });
            if !listed {
                self.remove_binding_activation(context, &label)?;
            }
        }
        Ok(true)
    }

    /// The file grants the kernel wrote into `context_id`, as stored. Unlike
    /// [`Self::seeded_binding_basis`] this never seeds.
    pub fn binding_basis(&self, context_id: ContextId) -> KernelDbResult<Vec<crate::mcp::Capability>> {
        self.stored_labels("context_binding_basis", context_id)?
            .iter()
            .map(|label| {
                crate::kj::binding::parse_capability(label)
                    .map_err(|e| KernelDbError::Validation(format!("stored basis entry '{label}' on {}: {e}", context_id.short())))
            })
            .collect()
    }

    /// Replace `context_id`'s basis with the entries of `grants` (the binding
    /// the kernel is writing from the file), in the caller's transaction where
    /// there is one.
    pub(crate) fn write_binding_basis(&self, context_id: ContextId, grants: &ContextToolBinding) -> KernelDbResult<()> {
        Self::write_basis_on(&self.conn, context_id, grants)
    }

    /// One unit even when called alone: a failed insert keeps the old rows.
    pub(super) fn write_basis_on(conn: &Connection, context_id: ContextId, grants: &ContextToolBinding) -> KernelDbResult<()> {
        conn.execute_batch("SAVEPOINT basis_write")?;
        let written = (|| {
            conn.execute("DELETE FROM context_binding_basis WHERE context_id = ?1", params![blob_param(context_id.as_bytes())])?;
            for cap in grants.capabilities() {
                conn.execute(
                    "INSERT OR IGNORE INTO context_binding_basis (context_id, capability) VALUES (?1, ?2)",
                    params![blob_param(context_id.as_bytes()), crate::kj::binding::cap_label(&cap)],
                )?;
            }
            Ok::<(), KernelDbError>(())
        })();
        match written {
            Ok(()) => Ok(conn.execute_batch("RELEASE basis_write")?),
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK TO basis_write; RELEASE basis_write");
                Err(e)
            }
        }
    }

    /// [`Self::upsert_context_binding`] and the grant basis, in one transaction.
    pub fn upsert_context_binding_and_basis(
        &mut self,
        context_id: ContextId,
        binding: &ContextToolBinding,
        basis: &ContextToolBinding,
    ) -> KernelDbResult<()> {
        let tx = self.conn.transaction()?;
        Self::write_binding(&tx, context_id, binding)?;
        Self::write_basis_on(&tx, context_id, basis)?;
        tx.commit()?;
        self.bump_binding_generation(context_id);
        Ok(())
    }

    /// The basis as a binding, so "is this entry in it" is the one capability
    /// predicate. A context with no basis rows predates the table: its stored
    /// entries that `table.grants` allows are taken as its basis, once, here.
    /// An empty basis on a context whose stored binding is also empty seeds
    /// nothing, so a file that dropped every entry stays dropped.
    pub fn seeded_binding_basis(
        &self,
        context_id: ContextId,
        table: &crate::authority::PlacementAuthority,
    ) -> KernelDbResult<ContextToolBinding> {
        let mut caps = self.binding_basis(context_id)?;
        if caps.is_empty()
            && let Some(stored) = self.stored_context_binding(context_id)?
        {
            let mut seed = ContextToolBinding::new();
            for cap in stored.capabilities().into_iter().filter(|cap| table.grants.allows(cap)) {
                seed.grant(cap);
            }
            if !seed.is_empty() {
                self.write_binding_basis(context_id, &seed)?;
                caps = seed.capabilities();
            }
        }
        let mut out = ContextToolBinding::new();
        for cap in caps {
            out.grant(cap);
        }
        Ok(out)
    }

    /// Simulate a database from before the basis table existed.
    #[cfg(test)]
    pub(crate) fn clear_binding_basis_for_test(&self, context_id: ContextId) -> KernelDbResult<()> {
        self.conn.execute("DELETE FROM context_binding_basis WHERE context_id = ?1", params![blob_param(context_id.as_bytes())])?;
        Ok(())
    }

    /// Narrow, for every context `performer` performs, the stored binding to
    /// that context's ceiling under `file` (its placement's `grants` plus its
    /// activated optional entries) and the grant basis to `grants` (no table
    /// allows nothing). It never adds. A stored entry the file dropped stays dropped when the file
    /// lists it again: it comes back through a fresh context, a rotation, or
    /// `kj binding refresh`. Idempotent. `Ok(false)` when an open transaction
    /// means it was not done.
    pub fn prune_removed_grants(
        &self,
        performer: PrincipalId,
        file: &crate::authority::AuthorityFile,
    ) -> KernelDbResult<bool> {
        if !self.conn.is_autocommit() {
            return Ok(false);
        }
        let contexts: Vec<ContextId> = {
            let mut stmt = self.conn.prepare("SELECT context_id FROM contexts WHERE performer = ?1")?;
            let rows = stmt
                .query_map(params![blob_param(performer.as_bytes())], |row| read_context_id(row, 0))?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        for context in contexts {
            // Stored entries keep the context's own ceiling (grants plus its
            // activated optional entries), so a demoted, unactivated entry
            // cannot come back when the file promotes it again. The basis
            // keeps grants only: rc may re-allow nothing that left them.
            let (ceiling, grants) = match file.for_placement(self.context_placement(context)?) {
                Some(table) => (self.context_ceiling(context, table)?, table.grants.clone()),
                None => (ContextToolBinding::new(), ContextToolBinding::new()),
            };
            let stored = self.stored_context_binding(context)?;
            let basis = self.binding_basis(context)?;
            let cut_stored: Vec<_> = stored.iter().flat_map(|b| b.capabilities()).filter(|cap| !ceiling.ceiling_permits(cap)).collect();
            let cut_basis: Vec<_> = basis.iter().filter(|cap| !grants.allows(cap)).collect();
            if cut_stored.is_empty() && cut_basis.is_empty() {
                continue;
            }
            let tx = self.conn.unchecked_transaction()?;
            if let Some(stored) = stored.filter(|_| !cut_stored.is_empty()) {
                let mut kept = ContextToolBinding::new();
                for cap in stored.capabilities().into_iter().filter(|cap| ceiling.ceiling_permits(cap)) {
                    kept.grant(cap);
                }
                let snapshot = kept.clone();
                kept.name_map = stored.name_map;
                kept.name_map.retain(|_, (instance, tool)| snapshot.allows_tool(instance, tool));
                Self::write_binding(&tx, context, &kept)?;
            }
            for cap in cut_basis {
                tx.execute(
                    "DELETE FROM context_binding_basis WHERE context_id = ?1 AND capability = ?2",
                    params![blob_param(context.as_bytes()), crate::kj::binding::cap_label(cap)],
                )?;
            }
            tx.commit()?;
            if !cut_stored.is_empty() {
                self.bump_binding_generation(context);
            }
        }
        Ok(true)
    }

    /// Copy `source`'s activations to `target` within the caller's transaction
    /// (rotation: the successor keeps what its predecessor had switched on).
    pub(crate) fn copy_binding_activations(&self, source: ContextId, target: ContextId) -> KernelDbResult<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO context_binding_activations (context_id, capability)
             SELECT ?2, capability FROM context_binding_activations WHERE context_id = ?1",
            params![blob_param(source.as_bytes()), blob_param(target.as_bytes())],
        )?;
        Ok(())
    }

    /// The most `context_id` may hold under `table`: its `grants` plus the
    /// `optional` entries switched on for it. An activation row counts only
    /// when its exact label is listed under `optional`; any other is inert.
    pub fn context_ceiling(
        &self,
        context_id: ContextId,
        table: &crate::authority::PlacementAuthority,
    ) -> KernelDbResult<ContextToolBinding> {
        let mut out = table.grants.clone();
        out.scope = Some(context_id);
        for cap in self.binding_activations(context_id)? {
            if table.optional.contains(&cap) {
                out.grant(cap);
            }
        }
        Ok(out)
    }

    /// The capabilities revoked from `context_id`, in label order. A label that
    /// no longer parses is an error: dropping it would lift a restriction.
    pub fn binding_revocations(&self, context_id: ContextId) -> KernelDbResult<Vec<crate::mcp::Capability>> {
        let mut stmt = self.conn.prepare(
            "SELECT capability FROM context_binding_revocations WHERE context_id = ?1 ORDER BY capability",
        )?;
        let labels = stmt
            .query_map(params![blob_param(context_id.as_bytes())], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        labels
            .iter()
            .map(|label| {
                crate::kj::binding::parse_capability(label).map_err(|e| {
                    KernelDbError::Validation(format!("stored revocation '{label}' on {}: {e}", context_id.short()))
                })
            })
            .collect()
    }

    /// Copy `source`'s revocations to `target` within the caller's transaction.
    pub(crate) fn copy_binding_revocations(&self, source: ContextId, target: ContextId) -> KernelDbResult<()> {
        Self::copy_binding_revocations_on(&self.conn, source, target)
    }

    pub(super) fn copy_binding_revocations_on(conn: &Connection, source: ContextId, target: ContextId) -> KernelDbResult<()> {
        conn.execute(
            "INSERT OR IGNORE INTO context_binding_revocations (context_id, capability)
             SELECT ?2, capability FROM context_binding_revocations WHERE context_id = ?1",
            params![blob_param(source.as_bytes()), blob_param(target.as_bytes())],
        )?;
        Ok(())
    }

    /// `grants` with `context_id`'s revocations applied.
    pub fn grants_minus_revocations(
        &self,
        context_id: ContextId,
        mut grants: ContextToolBinding,
    ) -> KernelDbResult<ContextToolBinding> {
        let revoked = self.binding_revocations(context_id)?;
        for cap in &revoked {
            grants.revoke_cap(cap);
        }
        // An entry a broader revocation covers goes too: the stored rows
        // never hold what a write of them would be refused for.
        for cap in grants.capabilities() {
            if revoked.iter().any(|r| r.covers_in(&cap, Some(context_id))) {
                grants.revoke_cap(&cap);
            }
        }
        Ok(grants)
    }

    /// The stored binding of a converted context, rebuilt: its ceiling (the
    /// placement's `grants` plus its activated optional entries, which need
    /// no stored row), plus narrower stored entries within it, minus recorded
    /// revocations. Nothing is written.
    pub fn realized_binding(
        &self,
        context_id: ContextId,
        table: &crate::authority::PlacementAuthority,
    ) -> KernelDbResult<ContextToolBinding> {
        let stored = self.stored_context_binding(context_id)?.unwrap_or_default();
        let ceiling = self.context_ceiling(context_id, table)?;
        let mut out = ceiling.clone();
        for cap in stored.capabilities() {
            if ceiling.ceiling_permits(&cap) {
                out.grant(cap);
            }
        }
        out.name_map = stored.name_map;
        out = self.grants_minus_revocations(context_id, out)?;
        let kept = out.clone();
        out.name_map.retain(|_, (instance, tool)| kept.allows_tool(instance, tool));
        Ok(out)
    }

    fn stored_context_binding(
        &self,
        context_id: ContextId,
    ) -> KernelDbResult<Option<ContextToolBinding>> {
        let flags: Option<(bool, bool, bool)> = self
            .conn
            .query_row(
                "SELECT all_instances, all_facades, binding_admin
                 FROM context_bindings WHERE context_id = ?1",
                params![blob_param(context_id.as_bytes())],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)? != 0,
                        row.get::<_, i64>(1)? != 0,
                        row.get::<_, i64>(2)? != 0,
                    ))
                },
            )
            .optional()?;
        let Some((all_instances, all_facades, binding_admin)) = flags else {
            return Ok(None);
        };

        let mut allowed_instances: Vec<InstanceId> = {
            let mut stmt = self.conn.prepare(
                "SELECT instance_id FROM context_binding_instances
                 WHERE context_id = ?1
                 ORDER BY order_idx ASC",
            )?;
            let rows = stmt.query_map(params![blob_param(context_id.as_bytes())], |row| {
                let s: String = row.get(0)?;
                Ok(InstanceId::new(s))
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            out
        };
        allowed_instances.shrink_to_fit();

        let mut allowed_tools: Vec<(InstanceId, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT instance_id, original_tool FROM context_binding_tools
                 WHERE context_id = ?1
                 ORDER BY order_idx ASC",
            )?;
            let rows = stmt.query_map(params![blob_param(context_id.as_bytes())], |row| {
                let inst: String = row.get(0)?;
                let tool: String = row.get(1)?;
                Ok((InstanceId::new(inst), tool))
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            out
        };
        allowed_tools.shrink_to_fit();

        let mut allowed_facades: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT facade_id FROM context_binding_facades
                 WHERE context_id = ?1
                 ORDER BY order_idx ASC",
            )?;
            let rows = stmt.query_map(params![blob_param(context_id.as_bytes())], |row| {
                row.get::<_, String>(0)
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            out
        };
        allowed_facades.shrink_to_fit();

        let authorities: std::collections::BTreeSet<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT authority FROM context_binding_authorities
                 WHERE context_id = ?1",
            )?;
            let rows = stmt.query_map(params![blob_param(context_id.as_bytes())], |row| {
                row.get::<_, String>(0)
            })?;
            let mut out = std::collections::BTreeSet::new();
            for r in rows {
                out.insert(r?);
            }
            out
        };

        let mut name_map = std::collections::HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT visible_name, instance_id, original_tool
                 FROM context_binding_names
                 WHERE context_id = ?1",
            )?;
            let rows = stmt.query_map(params![blob_param(context_id.as_bytes())], |row| {
                let visible: String = row.get(0)?;
                let inst: String = row.get(1)?;
                let tool: String = row.get(2)?;
                Ok((visible, (InstanceId::new(inst), tool)))
            })?;
            for r in rows {
                let (visible, pair) = r?;
                name_map.insert(visible, pair);
            }
        }

        Ok(Some(ContextToolBinding {
            all_instances,
            all_facades,
            binding_admin,
            allowed_instances,
            allowed_tools,
            allowed_facades,
            authorities,
            name_map,
            ceiling: None,
            revoked: Vec::new(),
            scope: None,
        }))
    }

    /// Make the authority latch write fail. Never compiled outside test builds.
    #[cfg(test)]
    pub(crate) fn fail_authority_latch_for_test(&self) -> KernelDbResult<()> {
        self.conn.execute_batch(
            "CREATE TRIGGER fail_authority_latch BEFORE UPDATE OF authority_latched ON characters \
             BEGIN SELECT RAISE(ABORT, 'simulated latch failure'); END",
        )?;
        Ok(())
    }

    /// Test-only fault injection: drop a binding detail table out from under
    /// a context that already has a `context_bindings` parent row, so
    /// `get_context_binding` fails partway through instead of returning
    /// `Ok(None)`/`Ok(Some(_))`. Exists to exercise the "a real DB error must
    /// surface, not silently become deny-all" fix in `Broker::binding_checked`
    /// — there is no other way to force `get_context_binding` down its `Err`
    /// path through public API alone. Never compiled outside test builds.
    #[cfg(test)]
    pub(crate) fn poison_context_binding_detail_table_for_test(&self) -> KernelDbResult<()> {
        self.conn
            .execute_batch("DROP TABLE context_binding_instances")?;
        Ok(())
    }

    /// Store a revocation whose label does not parse, so every read of the
    /// context's checks fails (`binding_revocations`). Never compiled outside
    /// test builds.
    #[cfg(test)]
    pub(crate) fn corrupt_binding_revocation_for_test(&self, context_id: ContextId) -> KernelDbResult<()> {
        self.conn.execute(
            "INSERT INTO context_binding_revocations (context_id, capability) VALUES (?1, 'facade:')",
            params![blob_param(context_id.as_bytes())],
        )?;
        Ok(())
    }

    /// Make `delete_context_binding` fail, to exercise `Broker::clear_binding`'s
    /// ordering. Never compiled outside test builds.
    #[cfg(test)]
    pub(crate) fn fail_context_binding_deletes_for_test(&self) -> KernelDbResult<()> {
        self.conn.execute_batch(
            "CREATE TRIGGER fail_binding_delete BEFORE DELETE ON context_bindings \
             BEGIN SELECT RAISE(ABORT, 'simulated delete failure'); END",
        )?;
        Ok(())
    }

    /// Make every write of a stored binding fail, to exercise the callers that
    /// order other writes around it. Never compiled outside test builds.
    #[cfg(test)]
    pub(crate) fn fail_context_binding_writes_for_test(&self) -> KernelDbResult<()> {
        self.conn.execute_batch(
            "CREATE TRIGGER fail_binding_insert BEFORE INSERT ON context_bindings \
             BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END; \
             CREATE TRIGGER fail_binding_update BEFORE UPDATE ON context_bindings \
             BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END; \
             CREATE TRIGGER fail_binding_delete_w BEFORE DELETE ON context_bindings \
             BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END",
        )?;
        Ok(())
    }

    /// Make every write of a grant basis row fail. Never compiled outside
    /// test builds.
    #[cfg(test)]
    pub(crate) fn fail_binding_basis_writes_for_test(&self) -> KernelDbResult<()> {
        self.conn.execute_batch(
            "CREATE TRIGGER fail_basis_insert BEFORE INSERT ON context_binding_basis \
             BEGIN SELECT RAISE(ABORT, 'simulated basis failure'); END",
        )?;
        Ok(())
    }

    /// Delete the full binding for a context (cascades to instances + names).
    /// Returns true if a parent row existed.
    pub fn delete_context_binding(&self, context_id: ContextId) -> KernelDbResult<bool> {
        let rows = self.conn.execute(
            "DELETE FROM context_bindings WHERE context_id = ?1",
            params![blob_param(context_id.as_bytes())],
        )?;
        self.bump_binding_generation(context_id);
        Ok(rows > 0)
    }
}

#[cfg(test)]
mod tests;
