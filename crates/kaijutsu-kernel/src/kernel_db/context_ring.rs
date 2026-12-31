//! Context state, archive, promote and demote, and rotation.

use super::*;

/// Number of independently pinnable roster digits.
pub const ACTIVE_RING_CAPACITY: i64 = kaijutsu_types::RING_SLOTS as i64;

/// The slot and any previous occupant changed together in the promotion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Promotion {
    pub outcome: PromoteOutcome,
    pub slot: u8,
    pub displaced: Option<ContextId>,
}

/// Outcome of one step on the demote ladder — see
/// [`KernelDb::demote_context`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemoteOutcome {
    /// Was promoted (ring 0) → `promoted_at` cleared, back to automatic placement.
    Unpromoted,
    /// Was neither promoted nor demoted → `demoted_at` set (pushed to the demoted ring).
    Demoted,
    /// Was already demoted → archived (one step further outward, past the rim).
    Archived,
}

/// Outcome of a promote — see [`KernelDb::promote_context`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromoteOutcome {
    /// Newly seated in ring 0 (`promoted_at` stamped, `demoted_at` cleared).
    Promoted,
    /// Already held a seat — no-op, original timestamp preserved.
    AlreadyPromoted,
    /// Was archived — resurrected: promote is the resurrection door (the
    /// archive is memory to drift back from, not trash). `archived_at`
    /// cleared, a FRESH `promoted_at` stamped (the old seat was surrendered
    /// at archive time), `demoted_at` cleared. `concluded` reports whether
    /// the row is still concluded — placement is orthogonal to conclusion
    /// ("concluded but seated for review" is a legit state), and callers
    /// need it to restore the right DriftRouter lifecycle state.
    Resurrected {
        /// The resurrected row's `concluded_at` is still set.
        concluded: bool,
    },
}

/// What an archive changed: whether the context was live, the judge
/// shadows archived with it, and how many unresolved asks were swept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Archived {
    /// The context was live before the archive.
    pub context: bool,
    /// The live shadows of the context that the same transaction
    /// archived, oldest first.
    pub shadows: Vec<ContextId>,
    /// Unresolved asks abandoned by archiving the context and its shadows.
    pub swept_asks: usize,
}

/// What [`KernelDb::commit_rotation`] changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RotationCommit {
    /// How many characters' `handoff_ctx` moved to the successor.
    pub handoffs_moved: usize,
    /// The predecessor's shadows, archived with it.
    pub shadows: Vec<ContextId>,
    /// The label the successor took: the predecessor's at the commit.
    pub label: Option<String>,
    /// Unresolved asks abandoned by archiving the predecessor and its shadows.
    pub swept_asks: usize,
}

/// What [`KernelDb::retire_with_contexts`] changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Retirement {
    /// The contexts the character performed, concluded and archived.
    pub archived: Vec<ContextId>,
    /// Their shadows, archived with them.
    pub shadows: Vec<ContextId>,
    /// Unresolved asks abandoned by archiving those contexts and shadows.
    pub swept_asks: usize,
}

/// What [`KernelDb::demote_person`] changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Demotion {
    /// The live contexts the sheet's `root_ctx`, `console_ctx` and
    /// `mcp_hub_ctx` named, archived in that order.
    pub archived: Vec<ContextId>,
    /// Their shadows, archived with them.
    pub shadows: Vec<ContextId>,
    /// Unresolved asks abandoned by archiving those contexts and shadows.
    pub swept_asks: usize,
}

impl KernelDb {
    /// Archive a context while retaining its history. Returns true if it was
    /// active. Its live shadows are archived with it;
    /// [`Self::archive_with_shadows`] also returns them, for a caller that
    /// keeps the drift router in step.
    pub fn archive_context(&self, id: ContextId) -> KernelDbResult<bool> {
        Ok(self.archive_with_shadows(id)?.context)
    }

    /// Archive a context and its live shadows in one transaction, while
    /// retaining their history. Clears ring placement and abandons unresolved
    /// asks without deleting their records. Decided asks retain their
    /// answers. State and sweep commit together; an already archived row
    /// retries unresolved ask cleanup and still archives a live shadow. This
    /// method does not stop running work.
    pub fn archive_with_shadows(&self, id: ContextId) -> KernelDbResult<Archived> {
        self.archive_with_shadows_by(id, None)
    }

    /// [`Self::archive_with_shadows`] on behalf of `by`, a verb's caller:
    /// the write also refuses what [`Self::console_archive_refusal`] refuses
    /// for `by`, so a console pointer that moved after the verb's check
    /// cannot let `by` archive a console it may not. `None` names no caller
    /// and checks no console owner.
    pub fn archive_with_shadows_by(
        &self,
        id: ContextId,
        by: Option<PrincipalId>,
    ) -> KernelDbResult<Archived> {
        if self.conn.is_autocommit() {
            return self.in_transaction(|db| db.archive_context_writes(id, by));
        }
        self.conn.execute_batch("SAVEPOINT archive_context")?;
        let result = self.archive_context_writes(id, by);
        match result {
            Ok(archived) => {
                self.conn.execute_batch("RELEASE SAVEPOINT archive_context")?;
                Ok(archived)
            }
            Err(error) => {
                self.conn.execute_batch(
                    "ROLLBACK TO SAVEPOINT archive_context; RELEASE SAVEPOINT archive_context",
                )?;
                Err(error)
            }
        }
    }

    /// Why `id` may not be archived yet: it holds drifts whose asks are
    /// unanswered or unsettled. A held drift is settled by its ask, and an
    /// archived context answers nothing, so archiving would leave the drift
    /// held with no ask that can release it. Verbs that archive check this
    /// before they run anything; [`Self::archive_context_writes`] checks it
    /// again inside the write.
    pub(crate) fn held_drift_refusal(&self, id: ContextId) -> KernelDbResult<Option<String>> {
        let held = approval_ledger::ask::list_unsettled_asks(&self.conn, id.as_bytes(), approval_ledger::types::Origin::Drift)?;
        if held.is_empty() {
            return Ok(None);
        }
        let asks = held.iter().map(|id| id.split('-').next().unwrap_or(id)).collect::<Vec<_>>().join(", ");
        Ok(Some(format!(
            "context {} holds {} drift(s) waiting for its human (ask {asks}); answer each with \
             `kj ledger allow '<id>'` or `kj ledger deny '<id>'`, then run the verb again",
            id.short(), held.len()
        )))
    }

    /// Why `id` may not be archived by any path, whoever asks: it is a root
    /// console, which its character would be left without, or an MCP hub
    /// that live sessions have as their parent. Verbs check this before
    /// they run anything, for their message; [`Self::archive_context_writes`]
    /// checks it again inside the write. A rotation and a retirement move or
    /// clear `root_ctx` first, in the transaction that archives.
    pub(crate) fn archive_refusal(&self, id: ContextId) -> KernelDbResult<Option<String>> {
        let label = self.get_context(id)?.and_then(|row| row.label).unwrap_or_else(|| id.short());
        if self.is_root_console(id)? {
            return Ok(Some(format!(
                "{label} is a root console, and archiving it would leave its character with none; \
                 `kj context rotate '{label}'` replaces it"
            )));
        }
        let sessions = self.live_mcp_sessions(id)?;
        if !sessions.is_empty() {
            let names = sessions.iter().map(|id| self.context_name(*id)).collect::<Vec<_>>().join(", ");
            return Ok(Some(format!(
                "{label} is an MCP hub, and its live sessions {names} have it as their parent; \
                 end them first (`kj context archive '<session>' --confirm`)"
            )));
        }
        Ok(None)
    }

    /// Why `by` may not archive `id`, a console (a context a sheet's
    /// `console_ctx` names): only the person whose console it is archives it
    /// while that person is a live root, and after that only a live person
    /// may. `None` when `id` is no console or `by` may archive it. `kj
    /// context archive` checks this before it runs anything, for its message,
    /// and the demote ladder checks the same rule with its placement
    /// authority; the archive write checks it again
    /// ([`Self::archive_with_shadows_by`]).
    pub(crate) fn console_archive_refusal(&self, id: ContextId, by: PrincipalId) -> KernelDbResult<Option<String>> {
        let Some(owner) = self.console_owner(id)? else { return Ok(None) };
        let label = self.context_name(id);
        let person = self.name_for(owner);
        if self.is_live_person(owner)? {
            return Ok((owner != by).then(|| format!("{label} is {person}'s console, and only {person} may archive it")));
        }
        if self.is_live_person(by)? {
            return Ok(None);
        }
        Ok(Some(format!(
            "{label} is the console of {person}, who is not a live root, and only a live person may archive it"
        )))
    }

    pub(super) fn archive_context_writes(
        &self,
        id: ContextId,
        by: Option<PrincipalId>,
    ) -> KernelDbResult<Archived> {
        if let Some(by) = by
            && let Some(why) = self.console_archive_refusal(id, by)?
        {
            return Err(KernelDbError::Validation(why));
        }
        let (context, mut swept_asks) = self.archive_one_context(id)?;
        let mut shadows = Vec::new();
        for child in self.fork_children(id)? {
            if self.shadow_kind(&child)?.is_some() {
                let (was_live, swept) = self.archive_one_context(child.context_id)?;
                swept_asks += swept;
                if was_live {
                    shadows.push(child.context_id);
                }
            }
        }
        if !shadows.is_empty() {
            info!(context = %id.short(), shadows = shadows.len(), "archived the context's shadows with it");
        }
        Ok(Archived { context, shadows, swept_asks })
    }

    /// The archive of one context, with no shadows: the state, the ring
    /// placement, the ask sweep, and the `console_ctx` and `mcp_hub_ctx`
    /// pointers that name it, which are cleared. A context that
    /// [`Self::archive_refusal`] or [`Self::held_drift_refusal`] refuses
    /// stays live.
    fn archive_one_context(&self, id: ContextId) -> KernelDbResult<(bool, usize)> {
        if let Some(why) = self.archive_refusal(id)? {
            return Err(KernelDbError::Validation(why));
        }
        if let Some(why) = self.held_drift_refusal(id)? {
            return Err(KernelDbError::Validation(why));
        }
        let now = now_millis();
        let updated = self.conn.execute(
            "UPDATE contexts
                SET archived_at = ?1, context_state = 'archived',
                    promoted_at = NULL, pinned_slot = NULL, demoted_at = NULL
             WHERE context_id = ?2 AND archived_at IS NULL",
            params![now, blob_param(id.as_bytes())],
        )?;
        self.end_actor_membership(id)?;
        let swept = approval_ledger::decide::abandon_unresolved_for_archived_context(
            &self.conn,
            id.as_bytes(),
            "the context that raised this was archived; this ask cannot authorize further work",
        )?;
        if swept > 0 {
            info!(context = %id.short(), swept, "archived context: swept unresolved asks");
        }
        let consoles = self.conn.execute(
            "UPDATE characters SET console_ctx = NULL WHERE console_ctx = ?1",
            params![blob_param(id.as_bytes())],
        )?;
        let hubs = self.conn.execute(
            "UPDATE characters SET mcp_hub_ctx = NULL WHERE mcp_hub_ctx = ?1",
            params![blob_param(id.as_bytes())],
        )?;
        if consoles + hubs > 0 {
            info!(context = %id.short(), consoles, hubs, "archived context: cleared the character pointers that named it");
        }
        if updated > 0
            && let Some(board_id) = self.get_context(id)?.and_then(|row| row.board_id)
            && self.count_live_contexts_for_board(board_id)? == 0
        {
            self.archive_board(board_id)?;
        }
        Ok((updated > 0, swept))
    }

    /// Refuse a rotation whose successor cannot take the predecessor's
    /// place: it has no row any more, or it is archived. A rotation creates
    /// its successor long before it commits, and a turn's end can be far
    /// away, so another writer can archive the successor in between.
    /// [`Self::commit_rotation`] runs this inside its transaction, before
    /// the pointer and archive writes; a caller that defers a rotation runs
    /// it before the archive lifecycle, so a lost successor refuses without
    /// running scripts.
    pub(crate) fn require_live_rotation_successor(
        &self,
        predecessor: ContextId,
        successor: ContextId,
    ) -> KernelDbResult<()> {
        let successor_name = match self.get_context(successor)? {
            Some(row) if row.is_archived() => format!("{} was archived", Self::context_display(&row)),
            Some(_) => return Ok(()),
            None => format!("{} has no row any more", successor.short()),
        };
        Err(KernelDbError::Validation(format!(
            "the successor {successor_name}, so it cannot take the place of {}",
            self.context_name(predecessor)
        )))
    }

    /// Finish a rotation in one transaction: archive `predecessor` and its
    /// shadows ([`Self::archive_with_shadows`]), reparent live actor of
    /// `predecessor` to `successor`, give `successor` its label and ring
    /// placement, and point a character's `handoff_ctx` at the successor when
    /// it named the predecessor. A predecessor that is missing or already
    /// archived refuses. A successor that is missing or archived refuses too,
    /// before the pointers move ([`Self::require_live_rotation_successor`]); a
    /// refused rotation rolls back, so the predecessor stays live. Moves a
    /// character's `root_ctx` and `console_ctx` the same way; the archived
    /// root console then takes the successor as its supervisor. Both pointers
    /// move before the archive, which would otherwise refuse a root console
    /// and clear the console pointer. Archived actor — including the
    /// predecessor's shadows — keep their historical `senpai_ctx`.
    pub fn commit_rotation(
        &self,
        predecessor: ContextId,
        successor: ContextId,
    ) -> KernelDbResult<RotationCommit> {
        let commit = self.in_transaction(|db| {
            let row = db.get_context(predecessor)?.ok_or_else(|| {
                KernelDbError::NotFound(format!("context {}", predecessor.short()))
            })?;
            // Refuse a successor that is gone before any pointer moves: it
            // has no live place to take, and the predecessor keeps its own.
            db.require_live_rotation_successor(predecessor, successor)?;
            db.require_same_live_project(predecessor, successor)?;
            db.rotate_actor_instance(predecessor, successor)?;
            // A console pointer moving does not touch the predecessor's supervisor.
            db.conn.execute(
                "UPDATE characters SET console_ctx = ?1 WHERE console_ctx = ?2",
                params![blob_param(successor.as_bytes()), blob_param(predecessor.as_bytes())],
            )?;
            let root_ctx_moved = db.conn.execute(
                "UPDATE characters SET root_ctx = ?1 WHERE root_ctx = ?2",
                params![blob_param(successor.as_bytes()), blob_param(predecessor.as_bytes())],
            )?;
            // Copy predecessor's working board pointer onto successor BEFORE
            // archiving predecessor so the board stays live while predecessor
            // keeps its pointer for historical/archived actor.
            if let Some(board_id) = row.board_id {
                db.set_context_board_id(successor, board_id)?;
            }
            if let Some(guardian_id) = db.get_context_guardian(predecessor)?
                && db.get_context_guardian(successor)?.is_none()
            {
                let successor_performer = db.get_context(successor)?.and_then(|r| r.performer);
                match db.validate_guardian_target(guardian_id, successor_performer) {
                    Ok(_) => {
                        db.conn.execute(
                            "UPDATE contexts SET guardian_id = ?1 WHERE context_id = ?2",
                            params![blob_param(guardian_id.as_bytes()), blob_param(successor.as_bytes())],
                        )?;
                    }
                    Err(e) => {
                        tracing::warn!(
                            predecessor = %predecessor.short(),
                            successor = %successor.short(),
                            error = %e,
                            "rotation did not carry invalid guardian binding to successor"
                        );
                    }
                }
            }
            let archived = db.archive_with_shadows(predecessor)?;
            if !archived.context {
                return Err(KernelDbError::Validation(format!(
                    "context {} was archived before the rotation finished",
                    predecessor.short()
                )));
            }
            // Only a committed handover retires the predecessor's remaining
            // automatic wakes. An abort preserves the original window.
            db.sign_off_continuation(predecessor, kaijutsu_types::now_millis() as i64)?;
            // Reparent live actor to the successor so workers follow their
            // rotating supervisor (root -> banto, banto -> supervisor/actor,
            // supervisor -> actor). Archived actor — including the predecessor's
            // shadows archived above — stay pointing at the predecessor.
            db.conn.execute(
                "UPDATE contexts SET senpai_ctx = ?1 WHERE senpai_ctx = ?2 AND archived_at IS NULL AND context_id != ?1",
                params![blob_param(successor.as_bytes()), blob_param(predecessor.as_bytes())],
            )?;
            db.conn.execute(
                "UPDATE contexts SET label = ?1, promoted_at = ?2, demoted_at = ?3, pinned_slot = ?4 WHERE context_id = ?5",
                params![row.label, row.promoted_at, row.demoted_at, row.pinned_slot, blob_param(successor.as_bytes())],
            )?;
            // Preserve explicit isolation across rotation so an isolated context's
            // successor never loses its isolated_contexts row.
            db.conn.execute(
                "INSERT OR IGNORE INTO isolated_contexts (context_id, owner_id)
                 SELECT ?1, owner_id FROM isolated_contexts WHERE context_id = ?2",
                params![blob_param(successor.as_bytes()), blob_param(predecessor.as_bytes())],
            )?;
            let moved = db.conn.execute(
                "UPDATE characters SET handoff_ctx = ?1 WHERE handoff_ctx = ?2",
                params![blob_param(successor.as_bytes()), blob_param(predecessor.as_bytes())],
            )?;
            if root_ctx_moved > 0 {
                // The archived console answers to its successor, so it can be
                // promoted or moved again.
                db.conn.execute(
                    "UPDATE contexts SET senpai_ctx = ?1 WHERE context_id = ?2 AND senpai_ctx IS NULL",
                    params![blob_param(successor.as_bytes()), blob_param(predecessor.as_bytes())],
                )?;
            }
            db.conn.execute(
                "DELETE FROM context_rotations WHERE successor_id = ?1",
                params![blob_param(successor.as_bytes())],
            )?;
            Ok(RotationCommit {
                handoffs_moved: moved,
                shadows: archived.shadows,
                label: row.label,
                swept_asks: archived.swept_asks,
            })
        })?;
        // Skip recording rotations of isolated or console-private contexts so
        // hidden traffic cannot evict unread public rotations from the ring.
        let hidden = self.is_db_hidden_context(predecessor).unwrap_or(true)
            || self.is_db_hidden_context(successor).unwrap_or(true);
        if !hidden {
            self.record_committed_rotation(predecessor, successor);
        }
        Ok(commit)
    }

    /// Record that `successor` replaces `predecessor` once the rotation
    /// commits. Written in the transaction that inserts the successor;
    /// [`Self::commit_rotation`] and [`Self::abandon_rotation`] delete it.
    pub(crate) fn record_rotation_start(&self, predecessor: ContextId, successor: ContextId) -> KernelDbResult<()> {
        self.conn.execute(
            "INSERT INTO context_rotations (successor_id, predecessor_id, started_at) VALUES (?1, ?2, ?3)",
            params![blob_param(successor.as_bytes()), blob_param(predecessor.as_bytes()), now_millis()],
        )?;
        Ok(())
    }

    /// Give up a rotation that stopped before its commit, in one
    /// transaction: archive `successor` with its shadows and delete the
    /// rotation's record. A successor that is already archived stays so.
    /// The predecessor is not touched.
    pub(crate) fn abandon_rotation(&self, successor: ContextId) -> KernelDbResult<Archived> {
        self.in_transaction(|db| {
            db.conn.execute(
                "DELETE FROM context_rotations WHERE successor_id = ?1",
                params![blob_param(successor.as_bytes())],
            )?;
            db.archive_with_shadows(successor)
        })
    }

    /// The successor of the rotation of `predecessor` that started and
    /// neither committed nor was abandoned, if there is one.
    pub(crate) fn pending_rotation_successor(&self, predecessor: ContextId) -> KernelDbResult<Option<ContextId>> {
        let mut stmt = self.conn.prepare(
            "SELECT successor_id FROM context_rotations WHERE predecessor_id = ?1 ORDER BY started_at, successor_id LIMIT 1",
        )?;
        let mut rows = stmt.query_map(params![blob_param(predecessor.as_bytes())], |r| read_context_id(r, 0))?;
        Ok(rows.next().transpose()?)
    }

    /// The rotations that started and neither committed nor were abandoned,
    /// as `(predecessor, successor)`, oldest first.
    pub fn unfinished_rotations(&self) -> KernelDbResult<Vec<(ContextId, ContextId)>> {
        let mut stmt = self.conn.prepare(
            "SELECT predecessor_id, successor_id FROM context_rotations ORDER BY started_at, successor_id",
        )?;
        let rows = stmt.query_map([], |r| Ok((read_context_id(r, 0)?, read_context_id(r, 1)?)))?;
        Ok(rows.collect::<SqliteResult<Vec<_>>>()?)
    }

    /// Retire `principal_id` in one transaction: stamp `retired_at`, clear
    /// its `root_ctx`, `console_ctx` and `mcp_hub_ctx`, then conclude and
    /// archive each live context it performs, with that context's judge
    /// shadows ([`Self::archive_with_shadows`]). For a root
    /// character, any `root_ctx` naming a context it performs clears first,
    /// so its root consoles are archived with it. Any refusal or fault rolls
    /// the whole retirement back. `None` when the character was already
    /// retired; an unknown character refuses.
    pub fn retire_with_contexts(
        &self,
        principal_id: PrincipalId,
        at: i64,
    ) -> KernelDbResult<Option<Retirement>> {
        self.in_transaction(|db| {
            let sheet = db.get_character(principal_id)?
                .ok_or_else(|| KernelDbError::NotFound(format!("character {}", principal_id.short())))?;
            if sheet.retired_at.is_some() {
                return Ok(None);
            }
            db.retire_character(principal_id, at)?;
            db.set_character_root_ctx(principal_id, None)?;
            db.set_character_console_ctx(principal_id, None)?;
            db.set_character_mcp_hub_ctx(principal_id, None)?;
            if sheet.root {
                db.conn.execute(
                    "UPDATE characters SET root_ctx = NULL
                     WHERE root_ctx IN (SELECT context_id FROM contexts WHERE performer = ?1 AND archived_at IS NULL)",
                    params![blob_param(principal_id.as_bytes())],
                )?;
            }
            let mut retirement = Retirement::default();
            for ctx in db.contexts_played_by(principal_id)? {
                db.conclude_context(ctx.context_id)?;
                let archived = db.archive_with_shadows(ctx.context_id)?;
                retirement.archived.push(ctx.context_id);
                retirement.shadows.extend(archived.shadows);
                retirement.swept_asks += archived.swept_asks;
            }
            Ok(Some(retirement))
        })
    }

    /// Why `by` may not make the person `sheet` an ordinary character now
    /// (`kj character set <name> --no-root`, `docs/character.md`, "Gate"):
    ///
    /// - Only a live person does it.
    /// - The character performs no live context but its root console.
    /// - Its MCP hub has no live sessions.
    /// - Another live person remains.
    /// - The contexts it archives hold no drifts waiting for an ask, and `by`
    ///   may archive the console ([`Self::console_archive_refusal`]).
    ///
    /// [`Self::demote_person`] checks it inside its write; the verb checks it
    /// first, for its message, before any archive lifecycle runs.
    pub(crate) fn demote_refusal(&self, sheet: &CharacterRow, by: PrincipalId) -> KernelDbResult<Option<String>> {
        let name = &sheet.name;
        if !self.is_live_person(by)? {
            return Ok(Some(format!(
                "{name} is a person (a root character), and only a live person may make a person an ordinary character"
            )));
        }
        let others: Vec<ContextId> = self
            .character_live_contexts(sheet.principal_id)?
            .into_iter()
            .filter(|ctx| Some(*ctx) != sheet.root_ctx)
            .collect();
        if !others.is_empty() {
            let names = others.iter().map(|ctx| self.context_name(*ctx)).collect::<Vec<_>>().join(", ");
            return Ok(Some(format!(
                "{name} performs the live contexts {names} besides its root console, and --no-root archives \
                 only the root console, the console and the MCP hub; archive them first"
            )));
        }
        if let Some(hub) = sheet.mcp_hub_ctx {
            let sessions = self.live_mcp_sessions(hub)?;
            if !sessions.is_empty() {
                let names = sessions.iter().map(|ctx| self.context_name(*ctx)).collect::<Vec<_>>().join(", ");
                return Ok(Some(format!(
                    "{name}'s MCP hub {} has the live sessions {names}; end them first \
                     (`kj context archive '<session>' --confirm`)",
                    self.context_name(hub)
                )));
            }
        }
        if let Some(why) = self.last_person_refusal(sheet)? {
            return Ok(Some(why));
        }
        for ctx in [sheet.root_ctx, sheet.console_ctx, sheet.mcp_hub_ctx].into_iter().flatten() {
            if let Some(why) = self.held_drift_refusal(ctx)? {
                return Ok(Some(why));
            }
        }
        if let Some(console) = sheet.console_ctx
            && let Some(why) = self.console_archive_refusal(console, by)?
        {
            return Ok(Some(why));
        }
        Ok(None)
    }

    /// Why the person `sheet` may not stop being one: it is the last live
    /// person, and a kernel keeps one to answer its asks. `--no-root` and a
    /// retirement both check it. `None` while another live person remains.
    pub(crate) fn last_person_refusal(&self, sheet: &CharacterRow) -> KernelDbResult<Option<String>> {
        let another = self
            .list_characters(false)?
            .into_iter()
            .any(|other| other.root && other.principal_id != sheet.principal_id);
        Ok((!another).then(|| format!(
            "{} is the last live person, and a kernel keeps one to answer its asks; \
             make another with `kj character create '<name>' --root` first",
            sheet.name
        )))
    }

    /// Make the person `principal_id` an ordinary character on behalf of
    /// `by`, in one transaction: archive each live context its `root_ctx`,
    /// `console_ctx` and `mcp_hub_ctx` name, with their shadows
    /// ([`Self::archive_with_shadows_by`]), clear the three
    /// pointers and the `root` flag, and set `rc_dir` when one is given. The
    /// `root_ctx` pointer clears first, so the root console archives; every
    /// other archive refusal still applies. [`Self::demote_refusal`] is
    /// checked inside the write. Any refusal or fault rolls the whole change
    /// back. A character that is not a root refuses.
    ///
    /// `pointers` are the sheet's `root_ctx`, `console_ctx` and
    /// `mcp_hub_ctx` as the caller read them before it ran their archive
    /// lifecycles. A sheet whose pointers differ from them refuses, naming
    /// the change, so the write archives only contexts whose lifecycles ran.
    pub fn demote_person(
        &self,
        principal_id: PrincipalId,
        pointers: [Option<ContextId>; 3],
        rc_dir: Option<&str>,
        by: PrincipalId,
    ) -> KernelDbResult<Demotion> {
        self.in_transaction(|db| {
            let sheet = db
                .get_character(principal_id)?
                .ok_or_else(|| KernelDbError::NotFound(format!("character {}", principal_id.short())))?;
            if !sheet.root {
                return Err(KernelDbError::Validation(format!("{} is not a root character", sheet.name)));
            }
            let now = [sheet.root_ctx, sheet.console_ctx, sheet.mcp_hub_ctx];
            if now != pointers {
                let name = |ctx: Option<ContextId>| ctx.map_or_else(|| "none".to_string(), |ctx| db.context_name(ctx));
                let moved = ["root console", "console", "MCP hub"]
                    .into_iter()
                    .zip(pointers.into_iter().zip(now))
                    .filter(|(_, (was, is))| was != is)
                    .map(|(what, (was, is))| format!("its {what} moved from {} to {}", name(was), name(is)))
                    .collect::<Vec<_>>()
                    .join(", and ");
                return Err(KernelDbError::Validation(format!(
                    "{}: {moved} after the archive lifecycles ran, so nothing was archived; run --no-root again",
                    sheet.name
                )));
            }
            if let Some(why) = db.demote_refusal(&sheet, by)? {
                return Err(KernelDbError::Validation(why));
            }
            db.set_character_root_ctx(principal_id, None)?;
            let mut demotion = Demotion::default();
            for ctx in [sheet.root_ctx, sheet.console_ctx, sheet.mcp_hub_ctx].into_iter().flatten() {
                if demotion.archived.contains(&ctx) || !db.get_context(ctx)?.is_some_and(|row| !row.is_archived()) {
                    continue;
                }
                let archived = db.archive_with_shadows_by(ctx, Some(by))?;
                demotion.archived.push(ctx);
                demotion.shadows.extend(archived.shadows);
                demotion.swept_asks += archived.swept_asks;
            }
            db.set_character_console_ctx(principal_id, None)?;
            db.set_character_mcp_hub_ctx(principal_id, None)?;
            if let Some(dir) = rc_dir {
                db.set_character_rc_dir(principal_id, Some(dir))?;
            }
            db.update_character_root(principal_id, false)?;
            Ok(demotion)
        })
    }

    /// Update the lifecycle state of a context. An archived context keeps its
    /// state: `false` means it is archived or unknown and nothing changed.
    pub fn update_context_state(
        &self,
        id: ContextId,
        state: ContextState,
    ) -> KernelDbResult<bool> {
        let updated = self.conn.execute(
            "UPDATE contexts SET context_state = ?1 WHERE context_id = ?2 AND archived_at IS NULL",
            params![state.as_str(), blob_param(id.as_bytes())],
        )?;
        Ok(updated > 0)
    }

    /// Conclude a context: set `context_state = 'concluded'` and stamp
    /// `concluded_at` (first time only — idempotent re-conclude keeps the
    /// original timestamp). Only an active (non-archived) context can be
    /// concluded. Returns `true` if a row was newly concluded, `false` if the
    /// context was unknown, archived, or already concluded. Also clears
    /// `promoted_at` — concluding is the mux-exit that gives up the ring-0
    /// seat — but deliberately preserves `demoted_at`: explicit demotion is
    /// sticky through conclusion, so a demoted context stays in the demoted
    /// ring instead of floating back to the auto pool.
    pub fn conclude_context(&self, id: ContextId) -> KernelDbResult<bool> {
        let now = now_millis();
        let updated = self.conn.execute(
            "UPDATE contexts
                SET context_state = 'concluded', concluded_at = ?1, promoted_at = NULL, pinned_slot = NULL
             WHERE context_id = ?2
               AND archived_at IS NULL
               AND concluded_at IS NULL",
            params![now, blob_param(id.as_bytes())],
        )?;
        Ok(updated > 0)
    }

    /// Keep a live pin or claim the lowest free digit. Never displaces another pin.
    pub fn promote_context(&self, id: ContextId) -> KernelDbResult<PromoteOutcome> {
        Ok(self.promote_context_to_slot(id, None)?.outcome)
    }

    /// Pin a context, restoring it from the archive if needed. Only an
    /// explicit digit can return another context to automatic placement.
    pub fn promote_context_to_slot(&self, id: ContextId, requested: Option<u8>) -> KernelDbResult<Promotion> {
        self.atomically(|db| db.promote_context_writes(id, requested))
    }

    /// Give every promotion without a pin the digit the roster draws it at,
    /// so that digit stays its own. Runs on every open: an upgraded database
    /// holds promotions with no pin, and so does a full ring's overflow once
    /// a digit frees.
    pub(super) fn pin_shown_roster_digits(conn: &Connection) -> KernelDbResult<()> {
        for (slot, id) in Self::promoted_slots(conn)?.into_iter().enumerate() {
            if let Some(id) = id {
                conn.execute(
                    "UPDATE contexts SET pinned_slot = ?1 WHERE context_id = ?2 AND pinned_slot IS NULL",
                    params![slot as u8, blob_param(id.as_bytes())],
                )?;
            }
        }
        Ok(())
    }

    // Match the roster: reserve pins first, then place legacy promotions in
    // the gaps. Migration, displacement authority and the write must agree
    // on who owns a digit even before a legacy promotion has a stored pin.
    pub(super) fn promoted_slots(conn: &Connection) -> KernelDbResult<[Option<ContextId>; kaijutsu_types::RING_SLOTS]> {
        let mut slots = [None; kaijutsu_types::RING_SLOTS];
        let mut stmt = conn.prepare(
            "SELECT context_id, pinned_slot FROM contexts
             WHERE archived_at IS NULL
               AND (pinned_slot IS NOT NULL OR (promoted_at IS NOT NULL AND demoted_at IS NULL))
             ORDER BY pinned_slot IS NULL, promoted_at, context_id
             LIMIT ?1",
        )?;
        let mut rows = stmt.query([ACTIVE_RING_CAPACITY])?;
        while let Some(row) = rows.next()? {
            let pin: Option<u8> = row.get(1)?;
            let slot = match pin {
                Some(digit) => slots.get_mut(usize::from(digit)),
                None => slots.iter_mut().find(|slot| slot.is_none()),
            }.ok_or_else(|| KernelDbError::Corrupt(format!("invalid roster pin {pin:?}")))?;
            *slot = Some(read_context_id(row, 0)?);
        }
        Ok(slots)
    }

    pub(crate) fn pinned_context(&self, slot: u8) -> KernelDbResult<Option<ContextId>> {
        if usize::from(slot) >= kaijutsu_types::RING_SLOTS {
            return Err(KernelDbError::Validation(format!("slot {slot} is outside 0–9")));
        }
        Ok(Self::promoted_slots(&self.conn)?[usize::from(slot)])
    }

    fn promote_context_writes(&self, id: ContextId, requested: Option<u8>) -> KernelDbResult<Promotion> {
        self.require_project_ready(id)?;
        let row = self.get_context(id)?
            .ok_or_else(|| KernelDbError::NotFound(format!("context {}", id.short())))?;
        if !row.is_archived() && row.promoted_at.is_some()
            && let Some(slot) = row.pinned_slot
            && requested.is_none_or(|n| n == slot)
        {
            return Ok(Promotion { outcome: PromoteOutcome::AlreadyPromoted, slot, displaced: None });
        }

        let (slot, displaced) = if let Some(slot) = requested {
            (slot, self.pinned_context(slot)?.filter(|old| *old != id))
        } else {
            let slots = Self::promoted_slots(&self.conn)?;
            let slot = slots.iter().position(|owner| *owner == Some(id))
                .or_else(|| slots.iter().position(Option::is_none))
                .ok_or_else(|| KernelDbError::Validation(format!(
                    "active ring full ({ACTIVE_RING_CAPACITY} slots) — demote a context or specify --slot to replace a pin"
                )))?;
            (slot as u8, None)
        };

        if row.is_archived() {
            if row.supervisor_ctx.is_none() && !self.is_root_console(id)? {
                // Only a live root performs a context with no supervisor, so one
                // whose performer is now an ordinary character was its root
                // console, and `--root` makes a new one instead.
                let former = match row.performer {
                    Some(performer) => self.get_character(performer)?.filter(|sheet| !sheet.root && sheet.retired_at.is_none()),
                    None => None,
                };
                if let Some(sheet) = former {
                    return Err(KernelDbError::Validation(format!(
                        "context {} has no supervisor: it was {name}'s root console while {name} was a person, and \
                         promote does not make a root console; `kj character set '{name}' --root` makes {name} a \
                         person again, with a new root console",
                        self.context_name(id),
                        name = sheet.name,
                    )));
                }
                return Err(KernelDbError::Validation(format!(
                    "context {} has no supervisor, and a live context answers to one; \
                     give it one with `kj context set '<ctx>' --supervisor '<ctx>'` before promoting it",
                    self.context_name(id)
                )));
            }
            // A live context answers to a live supervisor, as `kj context set
            // --supervisor` requires.
            // The remedies name both by full id, which reaches an archived
            // context.
            if let Some(supervisor) = row.supervisor_ctx
                && self.get_context(supervisor)?.is_some_and(|row| row.is_archived())
            {
                return Err(KernelDbError::Validation(format!(
                    "context {name} answers to {supervisor_name}, which is archived, and a live context answers to a \
                     live supervisor; bring {supervisor_name} back first with `kj context promote '{supervisor_id}'`, or move \
                     {name} under a live one with `kj context set '{id_hex}' --supervisor '<ctx>'`",
                    name = self.context_name(id),
                    supervisor_name = self.context_name(supervisor),
                    supervisor_id = supervisor.to_hex(),
                    id_hex = id.to_hex(),
                )));
            }
        }

        // Release the old pin before claiming it (the live-slot index is
        // unique). A failed resurrection or watch update rolls both writes back.
        if let Some(old) = displaced {
            self.unpin_context(old)?;
        }
        let at = now_millis();
        let outcome = if row.is_archived() {
            self.conn.execute(
                "UPDATE contexts SET archived_at = NULL,
                     context_state = CASE WHEN concluded_at IS NULL THEN 'live' ELSE 'concluded' END,
                     promoted_at = ?1, pinned_slot = ?2, demoted_at = NULL
                 WHERE context_id = ?3",
                params![at, slot, blob_param(id.as_bytes())],
            )?;
            // Resurrection does not re-arm watches.
            self.stop_watches(id, at)?;
            PromoteOutcome::Resurrected { concluded: row.concluded_at.is_some() }
        } else {
            self.conn.execute(
                "UPDATE contexts SET promoted_at = COALESCE(promoted_at, ?1), pinned_slot = ?2, demoted_at = NULL
                 WHERE context_id = ?3",
                params![at, slot, blob_param(id.as_bytes())],
            )?;
            PromoteOutcome::Promoted
        };
        Ok(Promotion { outcome, slot, displaced })
    }

    fn unpin_context(&self, id: ContextId) -> KernelDbResult<()> {
        self.conn.execute(
            "UPDATE contexts SET promoted_at = NULL, pinned_slot = NULL WHERE context_id = ?1",
            params![blob_param(id.as_bytes())],
        )?;
        Ok(())
    }

    /// Push a context outward one step on the demote ladder (kernel-owned
    /// policy, one place): already demoted → archives it (reuses
    /// [`Self::archive_context`]'s write — the context and its shadows,
    /// no other subtree recursion, no latch); promoted → clears `promoted_at` (back to
    /// automatic placement); neither → sets `demoted_at`. Each call is
    /// exactly one step outward. Errors if the context is unknown or already
    /// archived (nothing further out to step to).
    ///
    /// `demoted_at` is checked FIRST. On every legal state the order is
    /// irrelevant (the kernel keeps the two stamps mutually exclusive), but
    /// on a corrupt both-stamps row it makes this ladder agree with the app
    /// layout's demoted-wins rule (`kaijutsu_viz::layout::assign_ring_seats`)
    /// instead of no-op-looping through unpromote while the card sits in
    /// ring 3.
    pub fn demote_context(&self, id: ContextId) -> KernelDbResult<DemoteOutcome> {
        let archives = self.get_context(id)?.is_some_and(|row| row.demoted_at.is_some());
        Ok(self.demote_context_with_shadows(id, archives, None)?.0)
    }

    /// [`Self::demote_context`], whose archive step archives the context's
    /// shadows with it ([`Self::archive_with_shadows_by`], with
    /// `by`) and returns them. `archives` is the step the caller
    /// decided on and prepared for: true for the archive step, whose checks
    /// and archive lifecycle the caller ran. A row whose next step is no
    /// longer that one refuses and changes nothing. `by` is the verb's
    /// caller, whose right to archive a console the archive step checks
    /// again.
    pub fn demote_context_with_shadows(
        &self,
        id: ContextId,
        archives: bool,
        by: Option<PrincipalId>,
    ) -> KernelDbResult<(DemoteOutcome, Archived)> {
        let row = self.get_context(id)?
            .ok_or_else(|| KernelDbError::NotFound(format!("context {}", id.short())))?;
        let demoted_at = row.demoted_at;
        if row.is_archived() {
            return Err(KernelDbError::Validation(
                "cannot demote an archived context".to_string(),
            ));
        }
        if demoted_at.is_some() != archives {
            let name = self.context_name(id);
            return Err(KernelDbError::Validation(if archives {
                format!(
                    "context {name} is no longer demoted, so its next step does not archive it; \
                     run `kj context demote '<ctx>'` again"
                )
            } else {
                format!(
                    "context {name} was demoted while this demote ran, so its next step archives it; \
                     run `kj context demote '<ctx>' --confirm` to archive it"
                )
            }));
        }

        if demoted_at.is_some() {
            let archived = self.archive_with_shadows_by(id, by)?;
            Ok((DemoteOutcome::Archived, archived))
        } else if row.promoted_at.is_some() || row.pinned_slot.is_some() {
            self.unpin_context(id)?;
            Ok((DemoteOutcome::Unpromoted, Archived::default()))
        } else {
            self.conn.execute(
                "UPDATE contexts SET demoted_at = ?1 WHERE context_id = ?2",
                params![now_millis(), blob_param(id.as_bytes())],
            )?;
            Ok((DemoteOutcome::Demoted, Archived::default()))
        }
    }

    /// Set or clear a context's `paused_at`. Design-only for now — see the
    /// doc on [`ContextRow::paused_at`] for the intended (not yet wired)
    /// gating semantics. Unlike `promoted_at`'s first-write-wins, this is a
    /// plain on/off flag: it unconditionally overwrites on every call.
    /// Refuses archived contexts loudly (symmetric with demote's guard);
    /// unknown ids stay `NotFound`.
    pub fn set_context_paused(&self, id: ContextId, paused: bool) -> KernelDbResult<()> {
        let value = if paused { Some(now_millis()) } else { None };
        let updated = self.conn.execute(
            "UPDATE contexts SET paused_at = ?1
             WHERE context_id = ?2 AND archived_at IS NULL",
            params![value, blob_param(id.as_bytes())],
        )?;
        if updated == 0 {
            // Distinguish "no such row" from "row exists but is archived" —
            // conflating them would misreport a real context as unknown.
            let archived: Option<bool> = self
                .conn
                .query_row(
                    "SELECT archived_at IS NOT NULL FROM contexts WHERE context_id = ?1",
                    params![blob_param(id.as_bytes())],
                    |row| row.get(0),
                )
                .optional()?;
            let verb = if paused { "pause" } else { "resume" };
            return Err(match archived {
                Some(true) => {
                    KernelDbError::Validation(format!("cannot {verb} an archived context"))
                }
                _ => KernelDbError::NotFound(format!("context {}", id.short())),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
