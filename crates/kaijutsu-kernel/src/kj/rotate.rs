//! `kj context rotate`: replace a context with a fresh successor, and settle
//! or abandon the rotation (`docs/character.md`).

use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, ContextId, ContextState, PrincipalId, Role};

mod estimate;

use crate::kernel_db::{ContextRow, ContextShellRow};

use super::context::{insert_new_context_rows, CharacterPlacement};
use super::{KjCaller, KjDispatcher, KjResult};

/// How long a rotation waits for the beat scheduler to answer one detach.
/// The scheduler answers a command as it takes it, so a longer wait means
/// it is stuck.
const ROTATION_DETACH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// A rotation between the insert of its successor and its commit. Every
/// stop before the commit goes through [`Self::abandon`]
/// ([`KjDispatcher::abandon_rotation`]). An attempt dropped while open —
/// its future dropped, or a panic — abandons the rotation too and logs it.
/// [`Self::committed`] closes it after the commit, and [`Self::deferred`]
/// when a running turn's end takes the rotation over.
pub(crate) struct RotationAttempt<'a> {
    kj: &'a KjDispatcher,
    predecessor: ContextId,
    successor: ContextId,
    /// The tracks the predecessor may have left: the abandon attaches it to
    /// them again and to no others.
    left: Vec<String>,
    open: bool,
}

impl<'a> RotationAttempt<'a> {
    fn new(kj: &'a KjDispatcher, predecessor: ContextId, successor: ContextId) -> Self {
        Self { kj, predecessor, successor, left: Vec::new(), open: true }
    }

    /// Abandon the rotation; the text is for the caller's message.
    fn abandon(mut self) -> String {
        self.open = false;
        self.kj.abandon_rotation(self.predecessor, self.successor, &self.left)
    }

    fn committed(mut self) {
        self.open = false;
    }

    fn deferred(mut self) {
        self.open = false;
    }
}

impl Drop for RotationAttempt<'_> {
    fn drop(&mut self) {
        if self.open {
            tracing::error!(
                predecessor = %self.predecessor.short(),
                successor = %self.successor.short(),
                "a rotation stopped before its commit without settling; abandoning it"
            );
            let fate = self.kj.abandon_rotation(self.predecessor, self.successor, &self.left);
            tracing::warn!(predecessor = %self.predecessor.short(), "abandoned rotation: {fate}");
        }
    }
}

/// What `kj context rotate --compact` chose from one version of a
/// predecessor's blocks.
struct CompactSelection {
    /// History-eligible blocks before the carried turns, for the summary.
    earlier: Vec<kaijutsu_types::BlockSnapshot>,
    /// The user and model text of the carried turns.
    carried: std::collections::HashSet<BlockId>,
    /// How many turns the carried text comes from.
    turns: usize,
    /// The blocks of those turns that are not carried.
    left_out: Vec<kaijutsu_types::BlockSnapshot>,
}

/// What a compact rotation put in the successor, for its note.
struct CompactCarry {
    turns: usize,
    summarized: bool,
    /// How many of the oldest earlier turn groups the summary's input bound
    /// left out.
    omitted_turns: usize,
    instruction_path: Option<String>,
    left_out: Vec<kaijutsu_types::BlockSnapshot>,
}

/// Pick the last `keep` turns of `blocks`, the text of them to carry and
/// everything eligible before them to summarize.
///
/// A turn is a turn group whose first history-eligible block is user text,
/// so the carried text always opens on the person's words. A group led by
/// anything else, such as an earlier summary or a person's shell command,
/// counts as no turn: before the first kept turn it is summarized, and
/// after it its text is carried with the turn it follows.
fn select_compact_tail(blocks: &[kaijutsu_types::BlockSnapshot], keep: usize) -> CompactSelection {
    use kaijutsu_types::{BlockKind, Role};
    use crate::llm::hydrate::is_history_eligible;
    let ranges = crate::drift::closed_eligible_turn_ranges(blocks);
    let is_turn = |range: &std::ops::Range<usize>| {
        blocks[range.clone()]
            .iter()
            .find(|b| is_history_eligible(b))
            .is_some_and(|b| b.role == Role::User && b.kind == BlockKind::Text)
    };
    let mut turns = 0;
    let mut cut = blocks.len();
    for range in ranges.iter().rev() {
        if turns == keep {
            break;
        }
        if is_turn(range) {
            turns += 1;
            cut = range.start;
        }
    }
    let earlier = blocks[..cut].iter().filter(|b| is_history_eligible(b)).cloned().collect();
    let mut carried = std::collections::HashSet::new();
    let mut left_out = Vec::new();
    for block in &blocks[cut..] {
        if is_history_eligible(block) && block.kind == BlockKind::Text && matches!(block.role, Role::User | Role::Model) {
            carried.insert(block.id);
        } else if is_history_eligible(block) || block.kind == BlockKind::File {
            left_out.push(block.clone());
        }
    }
    CompactSelection { earlier, carried, turns, left_out }
}

fn migration_filter(blocks: &[BlockSnapshot], drop: Option<crate::blocks::DropSpec>) -> crate::blocks::ForkBlockFilter {
    let exclude_block_ids = blocks.iter()
        .filter(|b| (b.role == Role::System && b.kind == BlockKind::Text) || b.kind == BlockKind::Trace)
        .map(|b| b.id.to_key())
        .collect();
    crate::blocks::ForkBlockFilter { exclude_block_ids, drop, ..Default::default() }
}

fn count_phrase(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// The `instance` of the typed payload on a rotation receipt.
const ROTATION_RECEIPT_INSTANCE: &str = "kernel.rotate";

/// The note a compact rotation leaves in the successor.
fn compaction_note(name: &str, predecessor: &str, carry: &CompactCarry) -> String {
    use kaijutsu_types::BlockKind;
    let turns = count_phrase(carry.turns, "turn", "turns");
    let mut note = if carry.summarized {
        format!("Rotated from '{name}' ({predecessor}) with a summary of the earlier conversation and its last {turns} (text only).")
    } else {
        format!("Rotated from '{name}' ({predecessor}) with its last {turns} (text only).")
    };
    if let Some(path) = &carry.instruction_path {
        note.push_str(&format!(" Instruction: {path}."));
    }
    if carry.omitted_turns > 0 {
        note.push_str(&format!(
            " The summary left out the oldest {}, which did not fit KJ_DISTILL_INPUT_BYTES.",
            count_phrase(carry.omitted_turns, "turn", "turns"),
        ));
    }
    note.push_str(" The predecessor's system instructions stayed behind; this context's create lifecycle wrote fresh ones.");
    let mut kinds: Vec<(&str, &str, usize)> = vec![
        ("tool call", "tool calls", 0),
        ("tool result", "tool results", 0),
        ("thinking block", "thinking blocks", 0),
        ("notification", "notifications", 0),
        ("drift block", "drift blocks", 0),
        ("error", "errors", 0),
        ("file", "files", 0),
        ("other block", "other blocks", 0),
    ];
    for block in &carry.left_out {
        let slot = match block.kind {
            BlockKind::ToolCall => 0,
            BlockKind::ToolResult => 1,
            BlockKind::Thinking => 2,
            BlockKind::Notification => 3,
            BlockKind::Drift => 4,
            BlockKind::Error => 5,
            BlockKind::File => 6,
            _ => 7,
        };
        kinds[slot].2 += 1;
    }
    let left: Vec<String> = kinds.iter().filter(|k| k.2 > 0).map(|(one, many, n)| count_phrase(*n, one, many)).collect();
    if !left.is_empty() {
        note.push_str(&format!(" Left out of those turns: {}.", left.join(", ")));
    }
    let mut files: Vec<String> = Vec::new();
    for block in &carry.left_out {
        let path = match block.kind {
            BlockKind::File => block.file_path.clone(),
            BlockKind::ToolCall => block
                .tool_input
                .as_deref()
                .and_then(|input| serde_json::from_str::<serde_json::Value>(input).ok())
                .and_then(|input| input.get("path").and_then(|p| p.as_str()).map(str::to_string)),
            _ => None,
        };
        if let Some(path) = path
            && !files.contains(&path)
        {
            files.push(path);
        }
    }
    if !files.is_empty() {
        note.push_str(&format!(" Files those turns named, without their content: {}.", files.join(", ")));
    }
    note
}

impl KjDispatcher {
    /// Copy `predecessor`'s conversation into the new `successor` document
    /// for `kj context rotate --migrate`: every block except system
    /// instructions, rc traces and unsent drafts, thinned by `drop`. Blocks left open
    /// are closed in the successor. Runs before the successor's rows exist,
    /// as a fork's copy does.
    fn migrate_conversation(
        &self,
        predecessor: ContextId,
        successor: ContextId,
        drop: Option<crate::blocks::DropSpec>,
    ) -> Result<crate::blocks::DropReport, String> {
        let store = self.block_store();
        let filter = migration_filter(&store.block_snapshots(predecessor).map_err(|e| e.to_string())?, drop);
        let report = store
            .fork_document_slimmed(predecessor, successor, kaijutsu_types::now_millis(), &filter, self.kernel().cas())
            .map_err(|e| e.to_string())?;
        store
            .abandon_open_blocks(successor, "left open in the predecessor when this context was rotated; nothing is being retried here")
            .map_err(|e| e.to_string())?;
        Ok(report)
    }

    /// Record in the successor what `kj context rotate --migrate` carried.
    fn note_handoff(
        &self,
        predecessor: ContextId,
        successor: ContextId,
        handoff: &str,
        name: &str,
        author: PrincipalId,
    ) -> Result<(), String> {
        let store = self.block_store();
        if store.get(successor).is_none() {
            store
                .create_document(successor, crate::block_store::DocumentKind::Conversation, None)
                .map_err(|e| e.to_string())?;
        }
        let body = format!(
            "<handoff from=\"{name}\" id=\"{}\">\n{handoff}\n\n\
             Read earlier blocks with: `kj block list -c '{}'` or `kj search '<query>'`\n</handoff>",
            predecessor.short(),
            predecessor.to_hex(),
        );
        let after = store.last_block_id(successor);
        store
            .insert_block_as(
                successor,
                None,
                after.as_ref(),
                kaijutsu_types::Role::System,
                kaijutsu_types::BlockKind::Notification,
                body,
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
                Some(author),
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Append `note` to `context` as a rotation receipt: a log notification
    /// from the kernel with a typed payload. Without the payload a
    /// `(System, Notification)` block by the system principal is a kernel
    /// instruction and would reach the model as system or developer text
    /// (`llm::hydrate::is_kernel_instruction`); with it the receipt hydrates as
    /// a user-side notice like any other typed notification, and clients show
    /// it as a notification.
    fn write_receipt(&self, context: ContextId, note: String) -> Result<(), String> {
        let payload = kaijutsu_types::NotificationPayload {
            instance: ROTATION_RECEIPT_INSTANCE.to_string(),
            kind: kaijutsu_types::NotificationKind::Log,
            level: Some(kaijutsu_types::LogLevel::Info),
            tools: Vec::new(),
            count: None,
            detail: None,
        };
        self.block_store()
            .insert_notification_block_as(context, None, &payload, note, Some(PrincipalId::system()))
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn note_migration(&self, predecessor: ContextId, successor: ContextId, report: &crate::blocks::DropReport, name: &str) -> Result<(), String> {
        let mut note = format!(
            "Rotated from '{name}' ({}) and migrated its conversation; its system instructions stayed behind, \
             and this context's create lifecycle wrote fresh ones.",
            predecessor.short()
        );
        if let Some(dropped) = report.note() {
            note.push_str(&format!(" It {dropped}."));
        }
        self.write_receipt(successor, note)
    }

    /// Carry a summary and the recent conversation of `predecessor` into the
    /// new `successor` document for `kj context rotate --compact`, as
    /// `kj fork --compact` does. The selection, the summary, and the copy all
    /// come from one version of the predecessor's blocks, and the model call
    /// runs before the successor's document exists: a failed summary leaves
    /// nothing behind. The summary block comes first in the successor.
    async fn compact_conversation(
        &self,
        predecessor: &ContextRow,
        performer: Option<PrincipalId>,
        successor: ContextId,
        keep: usize,
        caller: &KjCaller,
    ) -> Result<CompactCarry, String> {
        let source = predecessor.context_id;
        let store = self.block_store();
        let (version, blocks) = {
            let entry = store.get(source).ok_or("the predecessor's document is missing")?;
            (entry.doc.version(), entry.doc.blocks_ordered())
        };
        let selection = select_compact_tail(&blocks, keep);

        let mut instruction_path = None;
        let summary = if selection.earlier.is_empty() {
            None
        } else {
            let performer = performer.ok_or("a context with no performer has no distill slot to write the summary")?;
            let sheet = self.kernel_db().lock().get_character(performer).map_err(|e| e.to_string())?
                .ok_or_else(|| format!("performer {} has no character sheet, so no rc directory names its rotation instruction", performer.short()))?;
            let rc_dir = crate::rc::performer_rc_dir(&sheet)?;
            let instruction = crate::config_seed::load_rotation_prompt(self.kernel().vfs().as_ref(), &rc_dir)
                .await
                .map_err(|e| format!("rotation instruction: {e}"))?;
            instruction_path = Some(instruction.path);
            Some(self.summarize_for_rotation(source, selection.earlier.clone(), instruction.body).await?)
        };
        let omitted_turns = summary.as_ref().map_or(0, |(_, omitted)| *omitted);

        // An excluded message is carried as it is, excluded: no model reads it,
        // and a judge is still told that it is there. Of the drifts only the
        // supervisor's are a message; a peer's may be one a person dismissed,
        // which no copy carries.
        let supervisor = {
            let db = self.kernel_db().lock();
            match db.supervisor_of(source).map_err(|e| e.to_string())? {
                Some(context) => db.get_context(context).map_err(|e| e.to_string())?.and_then(|row| row.performer),
                None => None,
            }
        };
        let withheld = |b: &kaijutsu_types::BlockSnapshot| {
            use kaijutsu_types::{BlockKind, Role};
            b.excluded && match (b.kind, b.role) {
                (BlockKind::Text, Role::User) => true,
                (BlockKind::Drift, _) => supervisor == Some(b.id.principal_id),
                _ => false,
            }
        };
        let filter = crate::blocks::ForkBlockFilter {
            exclude_block_ids: blocks.iter().filter(|b| !selection.carried.contains(&b.id) && !withheld(b))
                .map(|b| b.id.to_key()).collect(),
            ..Default::default()
        };
        store
            .fork_document_filtered_checked(source, successor, kaijutsu_types::now_millis(), &filter, Some(version))
            .map_err(|e| e.to_string())?;
        store
            .abandon_open_blocks(successor, "left open in the predecessor when this context was rotated; nothing is being retried here")
            .map_err(|e| e.to_string())?;
        if let Some((summary, _)) = &summary {
            // The summary is the performer's, as a compact fork's is; the
            // successor's `created_by` names the requester
            // (`docs/approval-identity.md`, "Three identities").
            let id = store
                .insert_drift_block_as(
                    successor,
                    None,
                    None,
                    summary,
                    source,
                    self.bound_model_name(source),
                    kaijutsu_types::DriftKind::Distill,
                    Some(performer.unwrap_or(caller.inv.actor_id)),
                )
                .map_err(|e| format!("failed to insert the summary: {e}"))?;
            store.move_block(successor, &id, None).map_err(|e| format!("failed to order the summary: {e}"))?;
        }
        Ok(CompactCarry {
            turns: selection.turns,
            summarized: summary.is_some(),
            omitted_turns,
            instruction_path,
            left_out: selection.left_out,
        })
    }

    /// Record in the successor what `kj context rotate --compact` carried.
    fn note_compaction(&self, predecessor: ContextId, successor: ContextId, carry: &CompactCarry, name: &str) -> Result<(), String> {
        let note = compaction_note(name, &predecessor.short(), carry);
        self.write_receipt(successor, note)
    }

    /// `kj context rotate [<ctx>]` — replace a context with a fresh successor
    /// (`docs/character.md`).
    ///
    /// Creates an unlabeled successor with fresh character slots, copied
    /// env/cwd, and runs its `create` lifecycle. If it gains a usable loadout,
    /// archives the predecessor (after its `archive` lifecycle), reparents live
    /// actor, and moves label/ring seat/`handoff_ctx`/`root_ctx`. Supports
    /// `--migrate` (copy conversation without old system prompt) and `--compact`
    /// (summary + last `--keep` turns). Handoff logs have no performer and swap
    /// `characters.handoff_ctx` without a loadout check.
    pub(super) async fn context_rotate(
        &self,
        ctx_ref: Option<&str>,
        migrate: Option<&[String]>,
        compact: Option<usize>,
        handoff: Option<&str>,
        continue_work: bool,
        dry_run: bool,
        caller: &KjCaller,
    ) -> KjResult {
        let (predecessor, character, handoff_owner) = {
            let db = self.kernel_db().lock();
            // The estimate discloses block sizes, so it takes the read gate.
            // Rotation itself refuses assist contexts as a control verb.
            let resolved = if dry_run {
                super::refs::resolve_context_arg(ctx_ref, caller, &db)
            } else {
                super::refs::resolve_context_arg_from(ctx_ref, caller.inv.context_id, &db)
            };
            let id = match resolved {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
            };
            let named = match db.get_context(id) {
                Ok(Some(row)) => row,
                Ok(None) => return KjResult::Err(format!("kj context rotate: context {} not found", id.short())),
                Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
            };
            let character = match db.context_character(id) {
                Ok(character) => character,
                Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
            };
            let handoff_owner = match db.list_characters(true) {
                Ok(sheets) => sheets.into_iter().find(|sheet| sheet.handoff_ctx == Some(id)),
                Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
            };
            (named, character, handoff_owner)
        };
        let name = predecessor.label.clone().unwrap_or_else(|| predecessor.context_id.short());
        if predecessor.is_archived() {
            return KjResult::Err(format!("kj context rotate: {name} is archived; rotate a live context"));
        }
        // A successor would perform as the same internal actor. Its create
        // lifecycle cannot run (the actor has no rc directory), so the
        // rotation would build a successor and archive it. Refuse first.
        match self.kernel_db().lock().context_performed_by_internal_actor(predecessor.context_id) {
            Ok(false) => {}
            Ok(true) => return KjResult::Err(format!(
                "kj context rotate: {name} is a console assist context; it is not rotated. Stop it and submit again"
            )),
            Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
        }
        // A successor would re-copy the character's current model; refuse
        // before anything is written.
        match self.kernel_db().lock().context_placement(predecessor.context_id) {
            Ok(crate::kernel_db::ContextPlacement::Kernel) => {}
            Ok(crate::kernel_db::ContextPlacement::Client) => {
                return KjResult::Err(format!("kj context rotate: {}", super::context::client_rotation_refusal(&name)));
            }
            Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
        }
        // Rotation archives the predecessor at its last step; refuse before
        // the successor and its lifecycle run.
        match self.kernel_db().lock().held_drift_refusal(predecessor.context_id) {
            Ok(None) => {}
            Ok(Some(why)) => return KjResult::Err(format!("kj context rotate: {why}")),
            Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
        }
        let placement = match (&character, &handoff_owner) {
            (Some(character), _) => {
                // Check supervisor-actor authority, plus allow the context's own performer.
                if character.principal_id != caller.inv.actor_id {
                    // A rotation from an rc lifecycle is checked with the seat
                    // whose lifecycle runs as the actor, as archive is.
                    let in_rc_lifecycle = caller.privileged && caller.inv.rc_depth > 0;
                    let authority = if in_rc_lifecycle {
                        self.require_lifecycle_authority(predecessor.context_id, caller, crate::kernel_db::GovernedAct::Rotate)
                    } else {
                        self.require_authority(predecessor.context_id, caller, crate::kernel_db::GovernedAct::Rotate).map(|_| ())
                    };
                    if let Err(refusal) = authority {
                        return KjResult::Err(format!("kj context rotate: {refusal}; its performer may also rotate it"));
                    }
                }
                CharacterPlacement::Rotate { predecessor: predecessor.context_id }
            }
            (None, Some(owner)) => {
                // A fresh handoff log: its character, or a live root character, may start one.
                if owner.principal_id != caller.inv.actor_id {
                    let root = self.kernel_db().lock().get_character(caller.inv.actor_id);
                    match root {
                        Ok(Some(sheet)) if sheet.root && sheet.retired_at.is_none() => {}
                        Ok(_) => return KjResult::Err(format!(
                            "kj context rotate: only {} or a live root character may rotate its handoff log", owner.name
                        )),
                        Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
                    }
                }
                match predecessor.supervisor_ctx {
                    Some(supervisor) => CharacterPlacement::Supervisor(supervisor),
                    None => return KjResult::Err(format!(
                        "kj context rotate: {name} has no supervisor for its successor to answer to; \
                         `kj context set '<ctx>' --supervisor '<ctx>'` gives it one"
                    )),
                }
            }
            (None, None) => return KjResult::Err(format!(
                "kj context rotate: {name} has no performer and is no character's handoff log, \
                 so there is no character to give a successor to"
            )),
        };
        let is_handoff_log = matches!(placement, CharacterPlacement::Supervisor(_));
        if continue_work {
            if let Err(refusal) = self.validate_rotate_continue(&predecessor, &name, is_handoff_log, caller) {
                return refusal;
            }
        }
        let defaults;
        let migration = match migrate {
            None => None,
            Some(entries) => {
                let entries = if entries.is_empty() {
                    defaults = super::fork::MIGRATE_DROP.iter().map(|e| e.to_string()).collect::<Vec<_>>();
                    defaults.as_slice()
                } else {
                    entries
                };
                match self.resolve_drop(predecessor.context_id, entries) {
                    Ok(drop) => Some((entries, drop)),
                    Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
                }
            }
        };
        if dry_run {
            return self.estimate_rotation(&predecessor, migration, compact)
                .unwrap_or_else(|e| KjResult::Err(format!("kj context rotate: could not estimate the conversation: {e}")));
        }
        // Claim the context after the authority above and before anything
        // moves. The check and the claim are one atomic act, so a second
        // rotation is refused with no successor created and nothing detached,
        // and only a caller who may rotate learns that one is under way.
        let Some(reservation) = self.kernel().turns().try_reserve_rotation(predecessor.context_id) else {
            return KjResult::Err(format!(
                "kj context rotate: {name} already has a rotation in progress; it must finish first"
            ));
        };
        // The row read above may be stale: an archive can land between it and
        // this claim. Refuse before any side effect when the predecessor is no
        // longer live, whatever archived it.
        match self.kernel_db().lock().get_context(predecessor.context_id) {
            Ok(Some(row)) if !row.is_archived() => {}
            Ok(Some(_)) => return KjResult::Err(format!(
                "kj context rotate: {name} was archived before this rotation could start; nothing changed"
            )),
            Ok(None) => return KjResult::Err(format!(
                "kj context rotate: {name} has no row any more; nothing changed"
            )),
            Err(e) => return KjResult::Err(format!("kj context rotate: {e}")),
        }
        // The reservation is free, so no rotation of this context is running
        // and no turn will settle one: a recorded rotation is one whose turn
        // ended without settling it. Abandon it before starting another.
        if let Some(stale) = self.orphaned_rotation_of(predecessor.context_id) {
            let tracks = match self.attached_tracks(predecessor.context_id) {
                Ok(tracks) => tracks,
                Err(e) => return KjResult::Err(format!("kj context rotate: {e}; nothing changed")),
            };
            self.abandon_orphaned_rotation(predecessor.context_id, stale, &tracks, "was never settled; its turn ended first");
        }

        let successor_id = ContextId::new();
        // The carried conversation is copied before the successor's rows,
        // which accept an existing document. Until the rows exist, a failure
        // deletes the copy, which no context would own.
        let migrated = match migration {
            None => None,
            Some((_, drop)) => match self.migrate_conversation(predecessor.context_id, successor_id, drop) {
                Ok(report) => Some(report),
                Err(e) => {
                    let copy = self.discard_unowned_document(successor_id);
                    return KjResult::Err(format!("kj context rotate: could not carry the conversation: {e}; {copy}{name} stays live"));
                }
            },
        };
        let compacted = match compact {
            None => None,
            Some(keep) => match self.compact_conversation(&predecessor, character.as_ref().map(|c| c.principal_id), successor_id, keep, caller).await {
                Ok(carry) => Some(carry),
                Err(e) => {
                    let copy = self.discard_unowned_document(successor_id);
                    return KjResult::Err(format!("kj context rotate: could not compact the conversation: {e}; {copy}{name} stays live"));
                }
            },
        };
        let parent = predecessor.forked_from;
        let successor = ContextRow {
            context_id: successor_id,
            label: None,
            context_state: ContextState::Live,
            created_at: kaijutsu_types::now_millis() as i64,
            created_by: caller.inv.principal_id,
            fork_kind: None,
            archived_at: None,
            concluded_at: None,
            last_activity_at: None,
            promoted_at: None,
            pinned_slot: None,
            demoted_at: None,
            paused_at: None,
            performer: None, supervisor_ctx: None, persona: None, board_id: None,
            ..predecessor.clone()
        };
        let admission = {
            let db = self.kernel_db().lock();
            // Resolve the performer's authority file before the transaction so
            // a refused rotation keeps the latch.
            if let Some(performer) = predecessor.performer
                && let Err(e) = db.settle_authority(performer)
            {
                return KjResult::Err(format!("kj context rotate: {e}; {name} stays live"));
            }
            let inserted = db.in_transaction(|db| {
                insert_new_context_rows(db, &successor, placement)?;
                db.copy_context_env(predecessor.context_id, successor_id)?;
                db.copy_context_egress(predecessor.context_id, successor_id)?;
                db.copy_context_controls(predecessor.context_id, successor_id)?;
                db.copy_context_execution(predecessor.context_id, successor_id)?;
                db.set_context_env(successor_id, "ROTATED_FROM", &predecessor.context_id.to_hex())?;
                db.record_rotation_start(predecessor.context_id, successor_id)?;
                // The env copy carries a predecessor's own mark; only a
                // migration or a compaction sets it.
                if migrated.is_some() || compacted.is_some() {
                    db.set_context_env(successor_id, "ROTATED_MIGRATED", "1")?;
                } else {
                    db.delete_context_env(successor_id, "ROTATED_MIGRATED")?;
                }
                if handoff.is_some() {
                    db.set_context_env(successor_id, "ROTATED_HANDOFF", "1")?;
                } else {
                    db.delete_context_env(successor_id, "ROTATED_HANDOFF")?;
                }
                if let Some(shell) = db.get_context_shell(predecessor.context_id)? {
                    db.upsert_context_shell(&ContextShellRow {
                        context_id: successor_id,
                        updated_at: kaijutsu_types::now_millis() as i64,
                        ..shell
                    })?;
                }
                Ok(())
            });
            if let Err(e) = inserted {
                drop(db);
                let copy = self.discard_unowned_document(successor_id);
                return KjResult::Err(format!("kj context rotate: {e}; {copy}{name} stays live"));
            }
            crate::runtime::admission::ContextAdmission::for_inserted(&successor)
        };
        // From here every stop before the commit abandons the attempt.
        let mut attempt = RotationAttempt::new(self, predecessor.context_id, successor_id);
        {
            let mut drift = self.drift_router().write();
            if let Err(e) = drift.register(successor_id, None, parent, caller.inv.principal_id) {
                drop(drift);
                let fate = attempt.abandon();
                return KjResult::Err(format!("kj context rotate: {e}; {fate}{name} stays live"));
            }
        }

        if let Some(report) = &migrated
            && let Err(e) = self.note_migration(predecessor.context_id, successor_id, report, &name)
        {
            let fate = attempt.abandon();
            return KjResult::Err(format!(
                "kj context rotate: could not note the migration in the successor {successor_id}; {fate}{name} stays live: {e}"
            ));
        }

        if let Some(carry) = &compacted
            && let Err(e) = self.note_compaction(predecessor.context_id, successor_id, carry, &name)
        {
            let fate = attempt.abandon();
            return KjResult::Err(format!(
                "kj context rotate: could not note the compaction in the successor {successor_id}; {fate}{name} stays live: {e}"
            ));
        }

        // Rotation is a gap, not an overlap: the predecessor leaves its tracks
        // before the successor's `create` lifecycle attaches the same performer.
        // A plain detach keeps the attachment rows the successor copied. The
        // abandon attaches the predecessor to the tracks it left, a partial
        // detach included.
        if let Err(e) = self.detach_from_scheduler(predecessor.context_id, &mut attempt.left).await {
            let fate = attempt.abandon();
            return KjResult::Err(format!(
                "kj context rotate: the successor {successor_id} ran no lifecycle; {fate}{name} stays live: {e}"
            ));
        }

        let rotate_mode = if migrated.is_some() { "migrate" } else if compacted.is_some() { "compact" } else { "fresh" };
        let mut create = crate::rc::RcInvocation::new("create", &admission, &caller.cancel);
        create.parent = parent;
        create.vars.insert("KJ_ROTATE_MODE".into(), rotate_mode.into());
        let lifecycle = crate::rc::run(self, create, caller).await;
        if caller.cancel.is_cancelled() {
            let fate = attempt.abandon();
            return KjResult::Err(format!(
                "kj context rotate: owner cancelled after creating successor {successor_id}; {fate}{name} stays live"
            ));
        }
        if let Err(e) = lifecycle {
            let fate = attempt.abandon();
            return KjResult::Err(format!(
                "kj context rotate: successor {successor_id} was created, but its rc create lifecycle could not settle; {fate}{name} stays live: {e}"
            ));
        }
        if let Some(brief) = handoff
            && let Err(e) = self.note_handoff(predecessor.context_id, successor_id, brief, &name, caller.inv.actor_id)
        {
            let fate = attempt.abandon();
            return KjResult::Err(format!(
                "kj context rotate: could not write the handoff brief in the successor {successor_id}; {fate}{name} stays live: {e}"
            ));
        }
        // A handoff log runs no tools, so it has no loadout to check.
        if !is_handoff_log {
            match self.has_usable_loadout(successor_id) {
                Ok(true) => {}
                Ok(false) => {
                    let fate = attempt.abandon();
                    return KjResult::Err(format!(
                        "kj context rotate: the successor {successor_id} has no loadout after its create lifecycle, so {name} stays live; \
                         {fate}its Error blocks say why"
                    ));
                }
                Err(e) => {
                    let fate = attempt.abandon();
                    return KjResult::Err(format!(
                        "kj context rotate: could not read the successor's loadout; {fate}{name} stays live: {e}"
                    ));
                }
            }
            match self.bound_with_nothing_loaded(successor_id, caller.inv.principal_id).await {
                Ok(None) => {}
                Ok(Some(n)) => {
                    let fate = attempt.abandon();
                    return KjResult::Err(format!(
                        "kj context rotate: the successor {successor_id} is bound to {n} tools with none loaded, \
                         so every turn would refuse; {fate}{name} stays live. Its create lifecycle needs a \
                         `kj tool load` line that worked; its Error blocks say why"
                    ));
                }
                Err(e) => {
                    let fate = attempt.abandon();
                    return KjResult::Err(format!(
                        "kj context rotate: could not list the successor's bound tools or read its loads; {fate}{name} stays live: {e}"
                    ));
                }
            }
        }

        // Boxed: the rotation's tail carries the archive lifecycle and the
        // signoff branch, and every `kj context` dispatch future would hold
        // them inline otherwise — the same reason `run_archive_lifecycle` boxes
        // its lifecycle. A test thread's stack is small.
        Box::pin(self.rotate_after_successor(
            &predecessor, &name, is_handoff_log, continue_work, caller, reservation, attempt,
        ))
        .await
    }

    /// The tail of `kj context rotate`, after the successor exists, its
    /// `create` lifecycle ran, and its handoff brief is written.
    ///
    /// A rotation this context starts inside its own running turn defers the
    /// rest to that turn's end (`docs/contexts.md`, "Rotation, handoffs, and
    /// archive"): the turn takes one signoff inference with only `done`
    /// offered, and its end runs the archive lifecycle and commits. Nothing
    /// moves before then, so the label, ring seat, and handoff pointer never
    /// name a successor that does not answer yet. Otherwise the archive
    /// lifecycle runs while the predecessor is live and the rotation commits
    /// after it, as `kj context archive` would.
    ///
    /// The reservation claims the predecessor for this rotation. A turn that
    /// takes the signoff owns it until its end; the immediate path keeps it
    /// through the commit and releases it when this returns. The attempt
    /// goes with the reservation: a deferred rotation's settlement abandons
    /// or commits it.
    async fn rotate_after_successor(
        &self,
        predecessor: &ContextRow,
        name: &str,
        is_handoff_log: bool,
        continue_work: bool,
        caller: &KjCaller,
        reservation: crate::runtime::turn_state::RotationReservation,
        attempt: RotationAttempt<'_>,
    ) -> KjResult {
        use crate::runtime::turn_state::SignoffAsk;
        let successor_id = attempt.successor;
        let _reservation = match self.ask_running_turn_to_sign_off(
            predecessor, successor_id, name, continue_work, caller, reservation,
        ) {
            SignoffAsk::Taken => {
                attempt.deferred();
                return self.rotation_under_way_result(predecessor, successor_id, name, is_handoff_log, continue_work);
            }
            SignoffAsk::Finishing(_reservation) => {
                let fate = attempt.abandon();
                return KjResult::Err(format!("kj context rotate: turn already yielding; {fate}{name} stays live. Retry after it finishes"));
            }
            SignoffAsk::Idle(reservation) => reservation,
        };

        // The predecessor's archive lifecycle runs while it is still live,
        // as `kj context archive` runs it; the rotation commits after it.
        if let Err(e) = self.run_archive_lifecycle(predecessor.context_id, caller).await {
            let fate = attempt.abandon();
            return KjResult::Err(format!(
                "kj context rotate: {e}; {fate}{name} stays live. \
                 Scripts its archive lifecycle already ran keep their effects, and a retry runs it again"
            ));
        }
        if caller.cancel.is_cancelled() {
            let fate = attempt.abandon();
            return KjResult::Err(format!(
                "kj context rotate: owner cancelled before committing successor {successor_id}; \
                 {fate}{name} stays live, and its archive lifecycle already ran"
            ));
        }
        let moved = match self.hand_over_to_successor(predecessor.context_id, successor_id) {
            Ok((moved, label_error)) => {
                attempt.committed();
                match label_error {
                    None => moved,
                    // The row is committed by now; a restart converges the label.
                    Some(error) => return KjResult::Err(format!(
                        "kj context rotate: rotated in the database but the live label index failed to update ({error}); a kernel restart will converge"
                    )),
                }
            }
            Err(e) => {
                let fate = attempt.abandon();
                return KjResult::Err(format!(
                    "kj context rotate: {e}; {fate}{name} stays live, and its archive lifecycle already ran"
                ));
            }
        };

        let mut msg = format!(
            "Rotated {name}: predecessor {} is now archived.\nSuccessor: {}",
            predecessor.context_id.to_hex(),
            successor_id.to_hex()
        );
        if moved > 0 {
            msg.push_str("\nThe character's handoff log now points at the successor.");
        }
        // Say so when the successor has no model.
        let no_model = self.successor_no_model_notice(is_handoff_log, successor_id);
        if let Some(line) = &no_model {
            msg.push('\n');
            msg.push_str(line);
        }
        let mut continued = false;
        let mut turn_id: Option<String> = None;
        let mut continue_error: Option<String> = None;
        if continue_work {
            if no_model.is_some() {
                msg.push_str("\nSuccessor turn did not start: successor has no model.");
                continue_error = Some("successor has no model".to_string());
            } else {
                match self.continue_rotated_successor(successor_id, caller) {
                    Ok(id) => {
                        continued = true;
                        msg.push_str(&format!("\nSuccessor turn started: {id}."));
                        turn_id = Some(id);
                    }
                    Err(err) => {
                        msg.push_str(&format!("\nSuccessor turn did not start: {err}."));
                        continue_error = Some(err);
                    }
                }
            }
        }
        KjResult::ok_with_data(msg, serde_json::json!({
            "context_id": successor_id.to_hex(),
            "rotated_from": predecessor.context_id.to_hex(),
            "no_model": no_model,
            "continued": continued,
            "turn_id": turn_id,
            "continue_error": continue_error,
        }))
    }

    /// Check `--continue` preconditions before creating a successor or
    /// detaching the predecessor so refusals leave no side effects.
    fn validate_rotate_continue(
        &self,
        predecessor: &ContextRow,
        name: &str,
        is_handoff_log: bool,
        caller: &KjCaller,
    ) -> Result<(), KjResult> {
        if is_handoff_log {
            return Err(KjResult::Err(
                "kj context rotate: --continue cannot drive a handoff log".to_string(),
            ));
        }
        self.require_cap(caller, crate::mcp::Capability::Drive, "context rotate --continue")?;
        self.require_drive_scope(caller, predecessor.context_id, "context rotate")?;
        let facts = self
            .kernel_db()
            .lock()
            .context_facts(predecessor.context_id)
            .map_err(|e| KjResult::Err(format!("kj context rotate: {e}")))?;
        if facts.is_root_console || facts.is_console {
            return Err(KjResult::Err(format!(
                "kj context rotate: '{name}' is a console and cannot be driven with --continue"
            )));
        }
        if let Err(refusal) = crate::runtime::turn_identity::refuse_a_persons_context(
            &self.kernel_db().lock(),
            predecessor.context_id,
        ) {
            return Err(KjResult::Err(format!("kj context rotate: {refusal}")));
        }
        if let Err(why) = self.kernel().refusal_hold(predecessor.context_id) {
            return Err(KjResult::Err(format!("kj context rotate: {why}")));
        }
        if let Err(why) = self.kernel().client_placement_hold(predecessor.context_id) {
            return Err(KjResult::Err(format!("kj context rotate: {why}")));
        }
        Ok(())
    }

    /// Start one autonomous turn on a freshly committed rotation successor.
    /// Mirrors `kj drive --if-idle --prompt ...` safety checks so a console,
    /// person's context, client-placed context, or held context is never driven.
    fn continue_rotated_successor(
        &self,
        successor: ContextId,
        caller: &KjCaller,
    ) -> Result<String, String> {
        {
            let db = self.kernel_db().lock();
            let facts = db.context_facts(successor).map_err(|e| e.to_string())?;
            if facts.is_root_console || facts.is_console {
                return Err("successor is a console and cannot be driven".to_string());
            }
            crate::runtime::turn_identity::refuse_a_persons_context(&db, successor)?;
        }
        self.kernel().refusal_hold(successor)?;
        self.kernel().client_placement_hold(successor)?;
        if self.kernel().turn_in_flight(successor) {
            return Err("successor already has a turn in flight".to_string());
        }
        let slot = self
            .kernel()
            .reserve_runtime_slot()
            .map_err(|e| format!("turn was not admitted: {e}"))?;
        let admission = {
            let db = self.kernel_db().lock();
            let row = db
                .get_context(successor)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("successor {} not found", successor.short()))?;
            if row.archived_at.is_some() || row.context_state != ContextState::Live {
                return Err("successor is not live".to_string());
            }
            crate::runtime::admission::ContextAdmission::acquire(&db, successor)
                .map_err(|e| format!("turn was not admitted: {e}"))?
        };
        let tail = self
            .block_store()
            .last_block_id(successor)
            .ok_or_else(|| "successor has no blocks to anchor a turn after".to_string())?;
        let prompt = "Continue from the rotation handoff.";
        let after = self
            .block_store()
            .insert_block_marked(
                successor,
                None,
                Some(&tail),
                kaijutsu_types::Role::User,
                kaijutsu_types::BlockKind::Text,
                prompt.to_string(),
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
                Some(caller.inv.actor_id),
                caller.inv.context_id.map(|id| crate::blocks::InsertMark { drive: Some(id), ..Default::default() }),
            )
            .map_err(|e| format!("failed to write continuation seed block: {e}"))?;
        let request = crate::runtime::turn_request::TurnRequest {
            score: None,
            context_id: successor,
            after_block_id: after,
            content: prompt.to_string(),
            principal_id: caller.inv.actor_id,
            continuation_epoch: None,
        };
        match self.kernel().request_turn_if_idle_admitted(request, slot, admission) {
            Ok(crate::runtime::turn_request::TurnAdmission::Accepted { turn_id, .. }) => {
                Ok(turn_id.to_string())
            }
            Ok(crate::runtime::turn_request::TurnAdmission::AlreadyActive) => {
                Err("successor already has a turn in flight".to_string())
            }
            Err(e) => Err(format!("turn was not admitted: {e}")),
        }
    }

    /// Give up a rotation that stopped before its commit. The successor is
    /// archived with its shadows, its track attachments are detached and
    /// deleted, and its record in `context_rotations` goes in the same
    /// transaction; its blocks stay for inspection. Its archive lifecycle
    /// does not run: it never took the predecessor's place. When the
    /// predecessor is still live, it is attached again to the `reattach`
    /// tracks, queued after the successor's detach. Returns what happened to
    /// the successor for the caller's message, ending in "; ".
    pub(crate) fn abandon_rotation(&self, predecessor: ContextId, successor: ContextId, reattach: &[String]) -> String {
        let archived = self.kernel_db().lock().abandon_rotation(successor);
        let fate = match archived {
            Ok(archived) => {
                let gone: Vec<ContextId> = std::iter::once(successor).chain(archived.shadows).collect();
                self.archived_in_router(gone.iter().copied());
                self.delete_persisted_attachments(gone);
                if archived.swept_asks > 0 {
                    crate::kj::gate::announce_ledger_change(self.kernel_db(), self.kernel().ledger_flows());
                }
                format!("archived the successor {successor}; ")
            }
            Err(e) => {
                tracing::error!(successor = %successor.short(), "could not archive the successor of an abandoned rotation: {e}");
                format!("could not archive the successor {successor} ({e}), which stays live; ")
            }
        };
        if !reattach.is_empty() {
            let live = self.kernel_db().lock().get_context(predecessor);
            match live {
                Ok(Some(row)) if !row.is_archived() => {
                    if let Err(e) = self.attach_from_rows(predecessor, Some(reattach)) {
                        tracing::error!(predecessor = %predecessor.short(), "re-attaching predecessor after abandoned rotation failed: {e}");
                    }
                }
                Ok(_) => {}
                Err(e) => tracing::error!(
                    predecessor = %predecessor.short(),
                    "could not read the predecessor of an abandoned rotation, so it is not attached to its tracks again: {e}"
                ),
            }
        }
        fate
    }

    /// Abandon every rotation `context_rotations` still records: one the
    /// kernel stopped in the middle of, or a deferred one whose turn ended
    /// without settling it. The kernel calls this at start, before any
    /// context is attached to a track, so nothing is attached again. Each
    /// predecessor gets a notice in its log saying so.
    pub(crate) fn abandon_unfinished_rotations(&self) -> Result<Vec<ContextId>, String> {
        let unfinished = self.kernel_db().lock().unfinished_rotations().map_err(|e| e.to_string())?;
        let mut abandoned = Vec::new();
        for (predecessor, successor) in unfinished {
            self.abandon_orphaned_rotation(predecessor, successor, &[], "did not finish before the kernel stopped");
            abandoned.push(successor);
        }
        Ok(abandoned)
    }

    /// Abandon a rotation nothing is running any more and say so in the
    /// predecessor's log. `cause` finishes the sentence "The rotation to
    /// <successor> ...".
    fn abandon_orphaned_rotation(&self, predecessor: ContextId, successor: ContextId, reattach: &[String], cause: &str) {
        let fate = self.abandon_rotation(predecessor, successor, reattach);
        tracing::warn!(
            predecessor = %predecessor.short(),
            successor = %successor.short(),
            "abandoned a rotation that never committed: {fate}"
        );
        if !self.block_store().contains(predecessor)
            && let Err(e) = self.block_store().load_one_from_db(predecessor)
        {
            tracing::error!(predecessor = %predecessor.short(), "could not load the log to note the abandoned rotation: {e}");
        }
        self.record_rotation_notice(
            predecessor,
            &format!("The rotation to {successor} {cause}; {fate}this context stays live."),
        );
    }

    /// Abandon the rotation a turn ended without settling. A rotation that
    /// started since holds the predecessor's slot and abandons any record
    /// left over itself, so a busy slot is not this pass's to clear.
    pub(crate) fn abandon_unsettled_rotation(&self, rotation: &crate::runtime::turn_state::PendingRotation) {
        let predecessor = rotation.predecessor;
        let Some(_reservation) = self.kernel().turns().try_reserve_rotation(predecessor) else {
            return;
        };
        if self.orphaned_rotation_of(predecessor) != Some(rotation.successor) {
            return;
        }
        let tracks = match self.attached_tracks(predecessor) {
            Ok(tracks) => tracks,
            Err(e) => {
                tracing::error!(context = %predecessor.short(), "the unsettled rotation is left for a later pass: {e}");
                return;
            }
        };
        self.abandon_orphaned_rotation(predecessor, rotation.successor, &tracks, "was never settled; its turn ended first");
    }

    /// Settle the loose ends of a `rotate` lifecycle the beat scheduler ran
    /// for `context` after detaching it at its rotate horizon. A rotation
    /// that committed archived the context, and one a running turn settles
    /// later holds the context's reservation; for any other ending (a
    /// failed rotation, a script that never rotates, a rotation row no
    /// turn will settle), the context goes back on its tracks. An attach
    /// never rewinds a pulse, so a context the scheduler still holds keeps
    /// its own.
    pub(crate) fn attach_after_rotate_verb(&self, context: ContextId) {
        let Some(_reservation) = self.kernel().turns().try_reserve_rotation(context) else {
            return;
        };
        let tracks = match self.attached_tracks(context) {
            Ok(tracks) => tracks,
            Err(e) => {
                tracing::error!(context = %context.short(), "the context may stay off its tracks after its rotate lifecycle: {e}");
                return;
            }
        };
        if let Some(successor) = self.orphaned_rotation_of(context) {
            self.abandon_orphaned_rotation(context, successor, &tracks, "was never settled; its turn ended first");
            return;
        }
        let live = self.kernel_db().lock().get_context(context);
        match live {
            Ok(Some(row)) if !row.is_archived() => {
                if let Err(e) = self.attach_from_rows(context, None) {
                    tracing::error!(context = %context.short(), "re-attaching context after rotate lifecycle failed: {e}");
                }
            }
            Ok(_) => {}
            Err(e) => tracing::error!(context = %context.short(), "could not read the context to attach it after its rotate lifecycle: {e}"),
        }
    }

    /// The successor of a rotation recorded for `predecessor`. The caller
    /// holds the predecessor's rotation reservation, so no rotation runs
    /// and no turn will settle one: a row is left over.
    fn orphaned_rotation_of(&self, predecessor: ContextId) -> Option<ContextId> {
        match self.kernel_db().lock().pending_rotation_successor(predecessor) {
            Ok(successor) => successor,
            Err(e) => {
                tracing::error!(predecessor = %predecessor.short(), "could not read the predecessor's recorded rotation: {e}");
                None
            }
        }
    }

    /// Ask `predecessor`'s running turn to take a signoff call before the
    /// rotation commits, and record what that turn's end must settle.
    ///
    /// Only a rotation asked from the predecessor's own context defers: the
    /// signoff call belongs to the turn running there. A rotation asked from
    /// anywhere else, or with no turn holding that context's conversation
    /// lock, takes the immediate path under the reservation it passes in. A
    /// shell in the context that is not the turn's own tool call asks the same
    /// way — a rotation under a running turn is what the turn cannot see — so
    /// the deferral follows the lock, not the caller's identity.
    fn ask_running_turn_to_sign_off(
        &self,
        predecessor: &crate::ContextRow,
        successor: ContextId,
        name: &str,
        continue_successor: bool,
        caller: &KjCaller,
        reservation: crate::runtime::turn_state::RotationReservation,
    ) -> crate::runtime::turn_state::SignoffAsk {
        if caller.inv.context_id != Some(predecessor.context_id) {
            return crate::runtime::turn_state::SignoffAsk::Idle(reservation);
        }
        self.kernel().turns().begin_rotation_signoff(
            predecessor.context_id,
            reservation,
            crate::runtime::turn_state::PendingRotation {
                predecessor: predecessor.context_id,
                successor,
                name: name.to_string(),
                principal: caller.inv.principal_id,
                actor: caller.inv.actor_id,
                reviewer: caller.inv.reviewer_id,
                session: caller.inv.session_id,
                continue_successor,
            },
        )
    }

    /// The `kj context rotate` result for a rotation a running turn settles at
    /// its end: name the successor, what moves then, and what the turn's one
    /// signoff call offers.
    fn rotation_under_way_result(
        &self,
        predecessor: &crate::ContextRow,
        successor: ContextId,
        name: &str,
        is_handoff_log: bool,
        continue_successor: bool,
    ) -> KjResult {
        let no_model = self.successor_no_model_notice(is_handoff_log, successor);
        let mut msg = format!(
            "Rotation of {name} is under way: successor {} is created and takes over when this turn ends, \
             archiving {} with its archive lifecycle. The label, ring seat, and handoff pointer move with it. \
             This turn gets one more call, offering only `done`: call it with your signoff.",
            successor.to_hex(),
            predecessor.context_id.to_hex()
        );
        if continue_successor {
            msg.push_str("\nOnce it takes over, the successor starts its first turn automatically.");
        }
        if let Some(line) = &no_model {
            msg.push('\n');
            msg.push_str(line);
        }
        KjResult::ok_with_data(msg, serde_json::json!({
            "context_id": successor.to_hex(),
            "rotated_from": predecessor.context_id.to_hex(),
            "pending": true,
            "continue": continue_successor,
            "no_model": no_model,
        }))
    }

    /// Say when a successor has no model, for a rotation's result and the
    /// notice a deferred rotation writes. A handoff log runs no model.
    fn successor_no_model_notice(&self, is_handoff_log: bool, successor: ContextId) -> Option<String> {
        if is_handoff_log {
            return None;
        }
        match crate::model_resolution::context_model(&self.kernel_db().lock(), successor) {
            Ok(crate::model_resolution::ContextModelLookup::None(none)) => none.notice(),
            Ok(_) => None,
            Err(e) => Some(format!("could not read the context slots: {e}")),
        }
    }

    /// Archive `predecessor` and hand its place to `successor`: one
    /// transaction archives it with its shadows and moves the label, ring
    /// seat, `console_ctx`, `root_ctx`, and `handoff_ctx`, then the live
    /// router and label index follow.
    ///
    /// Returns how many handoff logs moved, and the live label index's failure
    /// when it has one: the rows are committed by then, and a kernel restart
    /// converges the index.
    fn hand_over_to_successor(
        &self,
        predecessor: ContextId,
        successor: ContextId,
    ) -> Result<(usize, Option<String>), String> {
        let commit = self.kernel_db().lock().commit_rotation(predecessor, successor).map_err(|e| e.to_string())?;
        self.archived_in_router(commit.shadows.iter().copied());
        self.archived_in_router(std::iter::once(predecessor));
        self.archived_membership_changed(
            commit.shadows.iter().copied().chain(std::iter::once(predecessor)),
        );
        if commit.swept_asks > 0 {
            crate::kj::gate::announce_ledger_change(self.kernel_db(), self.kernel().ledger_flows());
        }
        self.delete_persisted_attachments(commit.shadows.iter().copied().chain(std::iter::once(predecessor)));
        let attach_error = self.attach_from_rows(successor, None).err();
        self.kernel().repls().rebind_context(predecessor, successor);
        // The committed label, not one read when the rotation began: a rename
        // or retag during the signoff is what the row transferred.
        let label_error = commit.label.as_deref().and_then(|label| {
            let mut drift = self.drift_router().write();
            drift.rename(successor, Some(label)).err().map(|e| e.to_string())
        });
        let post_commit_error = match (label_error, attach_error) {
            (Some(l), Some(a)) => Some(format!("{l}; {a}")),
            (Some(e), None) | (None, Some(e)) => Some(e),
            (None, None) => None,
        };
        Ok((commit.handoffs_moved, post_commit_error))
    }

    /// Settle a rotation a turn deferred to its end.
    ///
    /// The successor exists, its `create` lifecycle ran, and its handoff brief
    /// is in place. This runs the predecessor's `archive` lifecycle while it is
    /// still live, then hands its place to the successor, exactly as an
    /// immediate rotation does. The turn is over, so the outcome — either way —
    /// lands as a kernel notice in the predecessor's log, which archive keeps.
    ///
    /// The archive lifecycle gets a fresh cancellation token: a turn that was
    /// cancelled or failed still settles the rotation its caller asked for, and
    /// the lifecycle's scripts keep their own timeouts.
    pub(crate) async fn settle_rotation(
        &self,
        rotation: crate::runtime::turn_state::PendingRotation,
    ) -> Result<String, String> {
        use crate::runtime::turn_state::PendingRotation;
        let PendingRotation {
            predecessor, successor, name, principal, actor, reviewer, session, continue_successor,
        } = rotation;
        let caller = KjCaller::new(
            crate::invocation::Invocation::new(principal, Some(predecessor), session)
                .with_actor(actor, reviewer),
        );
        let settled = self.settle_rotation_steps(&caller, predecessor, successor, &name, continue_successor).await;
        match settled {
            Ok(message) => {
                self.record_rotation_notice(predecessor, &message);
                Ok(message)
            }
            Err(message) => {
                self.record_rotation_notice(predecessor, &format!("The rotation of {name} did not settle: {message}"));
                Err(message)
            }
        }
    }

    /// The steps of [`Self::settle_rotation`], for one place that writes the
    /// outcome into the log whichever way they end.
    async fn settle_rotation_steps(
        &self,
        caller: &KjCaller,
        predecessor: ContextId,
        successor: ContextId,
        name: &str,
        continue_successor: bool,
    ) -> Result<String, String> {
        // The predecessor left its tracks when the rotation began.
        let mut attempt = RotationAttempt::new(self, predecessor, successor);
        match self.attached_tracks(predecessor) {
            Ok(tracks) => attempt.left = tracks,
            Err(e) => tracing::error!(predecessor = %predecessor.short(), "the predecessor of a settling rotation may stay off its tracks if it is abandoned: {e}"),
        }
        // Another writer archived the predecessor first. The commit refuses a
        // rotation whose predecessor is gone, so say why before running the
        // lifecycle. The row is read into a binding first: a match scrutinee's
        // database guard lives across the arms, and the abandon reads the
        // database again.
        let row = self.kernel_db().lock().get_context(predecessor);
        match row {
            Ok(Some(row)) if row.is_archived() => {
                let fate = attempt.abandon();
                return Err(format!(
                    "{fate}{name} was archived before the rotation could settle, so the successor {successor} takes over nothing"
                ));
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                let fate = attempt.abandon();
                return Err(format!("{fate}{name} has no row any more, so the successor {successor} takes over nothing"));
            }
            Err(e) => {
                let fate = attempt.abandon();
                return Err(format!("{fate}could not read {name}: {e}"));
            }
        }
        // Skip the predecessor's archive scripts if the successor is already
        // gone. The commit repeats this check inside the transaction in case
        // another writer archives the successor while the scripts run.
        let successor_check = self.kernel_db().lock().require_live_rotation_successor(predecessor, successor);
        if let Err(e) = successor_check {
            let fate = attempt.abandon();
            return Err(format!("{e}; {fate}{name} stays live and its archive lifecycle did not run"));
        }
        if let Err(e) = self.run_archive_lifecycle(predecessor, caller).await {
            let fate = attempt.abandon();
            return Err(format!(
                "{e}; {fate}{name} stays live. Scripts its archive lifecycle already ran keep their effects"
            ));
        }
        match self.hand_over_to_successor(predecessor, successor) {
            Ok((moved, label_error)) => {
                attempt.committed();
                // A turn queued behind this one would start on a context that
                // is archived now, and spend an inference its tools would
                // refuse. Stop it before its first call, as the rotation
                // stopped this one; input it accepted waits in the log.
                self.kernel().turns().interrupt(predecessor, false);
                let mut message = format!(
                    "--- End of context (archived) ---\nRotated {name}: predecessor {} is now archived.\nSuccessor: {}",
                    predecessor.to_hex(),
                    successor.to_hex()
                );
                if moved > 0 {
                    message.push_str("\nThe character's handoff log now points at the successor.");
                }
                if let Some(error) = label_error {
                    message.push_str(&format!(
                        "\nThe live label index did not take the new label ({error}); a kernel restart will converge."
                    ));
                }
                if continue_successor {
                    if self.successor_no_model_notice(false, successor).is_some() {
                        message.push_str("\nSuccessor turn did not start: successor has no model.");
                    } else {
                        match self.continue_rotated_successor(successor, caller) {
                            Ok(turn_id) => message.push_str(&format!("\nSuccessor turn started: {turn_id}.")),
                            Err(err) => message.push_str(&format!("\nSuccessor turn did not start: {err}.")),
                        }
                    }
                }
                Ok(message)
            }
            Err(e) => {
                let fate = attempt.abandon();
                Err(format!(
                    "{name}'s rotation could not commit: {e}; {fate}{name} stays live, and its archive lifecycle already ran"
                ))
            }
        }
    }

    /// Write a settled rotation's outcome as a kernel notice in the
    /// predecessor's log. Archive keeps the log, so this outlives the context.
    /// A write fault is logged: the turn is over and there is no caller left.
    fn record_rotation_notice(&self, predecessor: ContextId, text: &str) {
        let store = self.block_store();
        if store.get(predecessor).is_none() {
            // A context with no conversation document has nowhere to write.
            return;
        }
        if let Err(e) = self.write_receipt(predecessor, text.to_string()) {
            tracing::error!(context = %predecessor.short(), "could not record the rotation's outcome: {e}");
        }
    }

    /// Delete the copied document of a rotation that stopped before its
    /// successor's rows were written, so no document is left that no
    /// context owns. Returns text for the caller's message, ending in "; ",
    /// when there was a copy.
    pub(super) fn discard_unowned_document(&self, successor: ContextId) -> String {
        if !self.block_store().exists(successor) {
            return String::new();
        }
        match self.block_store().delete_document(successor) {
            Ok(()) => "deleted the copied conversation; ".to_string(),
            Err(e) => {
                tracing::error!(successor = %successor.short(), "could not delete the copied conversation of a rotation that stopped: {e}");
                format!("could not delete the copied conversation {successor} ({e}); ")
            }
        }
    }

    /// Detach `context` from every track it is attached to in the beat
    /// scheduler and wait for each acknowledgement. A detach keeps the
    /// persisted attachment row, which a successor copied. With no scheduler
    /// wired, nothing is live and nothing is sent. A refused detach, or one
    /// unanswered within [`ROTATION_DETACH_TIMEOUT`], is an error: the caller
    /// must not go on to attach a second context of the same performer.
    /// `left` collects each track the scheduler may have detached the
    /// context from: every track but one it refused.
    async fn detach_from_scheduler(&self, context: ContextId, left: &mut Vec<String>) -> Result<(), String> {
        for track in self.attached_tracks(context)? {
            let track_id = kaijutsu_types::TrackId::new(track.clone())
                .map_err(|e| format!("track '{track}' of {} is not a valid track id: {e}", context.short()))?;
            let command = crate::hyoushigi::BeatCommand::Detach { track: track_id, context_id: context };
            let reply = match self.kernel().send_beat_request(command) {
                Ok(reply) => reply,
                Err(crate::hyoushigi::BeatSendError::NotWired) => return Ok(()),
                Err(crate::hyoushigi::BeatSendError::Full) => {
                    return Err(format!(
                        "the beat scheduler ingress queue is full; could not detach {} from track '{track}'",
                        context.short()
                    ));
                }
                Err(crate::hyoushigi::BeatSendError::Closed) => {
                    return Err(format!(
                        "the beat scheduler is closed; could not detach {} from track '{track}'",
                        context.short()
                    ));
                }
            };
            left.push(track.clone());
            match tokio::time::timeout(ROTATION_DETACH_TIMEOUT, reply).await {
                Ok(Ok(Ok(_))) => {}
                Ok(Ok(Err(reason))) => {
                    left.pop();
                    return Err(format!("the beat scheduler refused to detach {} from track '{track}': {reason}", context.short()));
                }
                Ok(Err(_)) => return Err(format!("the beat scheduler dropped the detach of {} from track '{track}'", context.short())),
                Err(_) => return Err(format!(
                    "the beat scheduler did not answer the detach of {} from track '{track}' within {} s",
                    context.short(),
                    ROTATION_DETACH_TIMEOUT.as_secs()
                )),
            }
        }
        Ok(())
    }

    /// Delete persisted track attachment rows for archived contexts after
    /// their detach commands have been queued. Failures are logged because the
    /// rotation commit has already landed.
    fn delete_persisted_attachments(&self, contexts: impl IntoIterator<Item = ContextId>) {
        let db = self.kernel_db().lock();
        for context in contexts {
            match db.list_attachments_for_context(context) {
                Ok(rows) => {
                    for row in rows {
                        if let Err(e) = db.delete_attachment(&row.track_id, context) {
                            tracing::error!(
                                context = %context.short(),
                                track = %row.track_id,
                                "failed to delete archived context's persisted attachment: {e}"
                            );
                        }
                    }
                }
                Err(e) => tracing::error!(
                    context = %context.short(),
                    "failed to list archived context's persisted attachments for cleanup: {e}"
                ),
            }
        }
    }

    /// Attach `context` to every track its persisted attachment rows name,
    /// with each track's policy, and resume a cold (unarmed) track whose row
    /// says it was playing. Live tracks already own their authoritative
    /// `playing` state in the scheduler, so a stale persisted `playing = true`
    /// never overwrites a newer `Pause`/`Stop`.
    fn attach_from_rows(&self, context: ContextId, only: Option<&[String]>) -> Result<(), String> {
        let entries: Vec<_> = {
            let db = self.kernel_db().lock();
            let rows = match db.list_attachments_for_context(context) {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::error!(
                        context = %context.short(),
                        "could not read the track attachments to attach in the beat scheduler: {e}"
                    );
                    return Err(format!("could not read track attachments: {e}"));
                }
            };
            rows.into_iter()
                .filter(|row| only.is_none_or(|tracks| tracks.contains(&row.track_id)))
                .map(|row| {
                    let (policy, was_playing) = match db.get_track(&row.track_id) {
                        Ok(Some(t)) => (
                            crate::hyoushigi::BeatPolicy {
                                period: std::time::Duration::from_millis(t.period_ms),
                                beats_per_phrase: t.beats_per_phrase,
                            },
                            t.playing,
                        ),
                        Ok(None) => (crate::hyoushigi::BeatPolicy::musician_default(), false),
                        Err(e) => {
                            tracing::warn!(
                                context = %context.short(),
                                track = %row.track_id,
                                "could not read the track policy to attach in the beat scheduler; using default: {e}"
                            );
                            (crate::hyoushigi::BeatPolicy::musician_default(), false)
                        }
                    };
                    (row, policy, was_playing)
                })
                .collect()
        };

        let mut errors: Vec<String> = Vec::new();
        for (row, policy, was_playing) in entries {
            let track = match kaijutsu_types::TrackId::new(row.track_id.clone()) {
                Ok(track) => track,
                Err(e) => {
                    tracing::error!(
                        context = %context.short(),
                        track = %row.track_id,
                        "persisted attachment names an invalid track id: {e}"
                    );
                    continue;
                }
            };
            let attachment = crate::hyoushigi::Attachment {
                wakeup: crate::hyoushigi::Cadence::new(row.wakeup_every),
                rotate: row.rotate_every_phrases.map(crate::hyoushigi::Cadence::new),
                ooda_armed: row.ooda_armed,
                pulse: 0,
            };
            let track_is_cold = self.kernel().track_timeline(&track).is_none();
            match self.kernel().send_beat_request(crate::hyoushigi::BeatCommand::Attach {
                track: track.clone(),
                context_id: context,
                attachment,
                policy,
            }) {
                Ok(_rx) => {}
                Err(crate::hyoushigi::BeatSendError::NotWired) => return Ok(()),
                Err(err) => {
                    let msg = format!(
                        "could not queue beat attach of {} on track '{}': {err}",
                        context.short(),
                        track.as_str()
                    );
                    tracing::error!(context = %context.short(), track = track.as_str(), "{msg}");
                    errors.push(msg);
                    continue;
                }
            }
            if was_playing && track_is_cold {
                match self.kernel().send_beat_request(crate::hyoushigi::BeatCommand::Play(track.clone())) {
                    Ok(_rx) => {}
                    Err(crate::hyoushigi::BeatSendError::NotWired) => return Ok(()),
                    Err(err) => {
                        let msg = format!(
                            "could not queue beat play on cold track '{}' after attaching {}: {err}",
                            track.as_str(),
                            context.short()
                        );
                        tracing::error!(context = %context.short(), track = track.as_str(), "{msg}");
                        errors.push(msg);
                    }
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

#[cfg(test)]
mod tests;
