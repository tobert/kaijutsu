//! Offline `kaijutsu-server authority check|seed` administration.
//!
//! - `check`: read-only comparison of every live character and its live
//!   contexts' `context_bindings` against `<rc>/<character>/authority.toml`.
//!   Never mutates `kernel.db` or writes any file, and never auto-copies
//!   runtime grants. Exits non-zero if any non-internal character lacks a
//!   valid `authority.toml`.
//! - `seed`: writes shipped template files ONLY for never-latched characters
//!   that do not already have an `authority.toml`. NEVER seeds over a missing
//!   already-latched character, and never touches `context_binding_revocations`
//!   or `context_binding_activations`.

use std::collections::BTreeSet;
use std::path::Path;

use kaijutsu_kernel::authority::{self, AUTHORITY_FILE, AuthorityService};
use kaijutsu_kernel::authority_seed;
use kaijutsu_kernel::kernel_db::{CharacterAuthorityState, ContextPlacement, KernelDb};
use kaijutsu_kernel::kj::binding::cap_label;
use serde::Serialize;

/// Status of one live character reported by `authority check`.
#[derive(Debug, Clone, Serialize)]
pub struct CharacterCheck {
    pub name: String,
    pub rc_dir: Option<String>,
    pub root: bool,
    pub latched: bool,
    pub file: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub contexts: Vec<ContextDelta>,
}

/// Effective placement delta for one live context.
#[derive(Debug, Clone, Serialize)]
pub struct ContextDelta {
    pub context_id: String,
    pub label: Option<String>,
    pub placement: String,
    /// Capabilities in stored binding that the current ceiling cuts.
    pub cut_by_ceiling: Vec<String>,
    /// Capabilities granted by the authority file that are not in the stored binding.
    pub missing_from_stored: Vec<String>,
    /// Stored revocations preserved on this context.
    pub revocations: Vec<String>,
    /// Stored optional activations preserved on this context.
    pub activations: Vec<String>,
}

/// Read-only report produced by [`check_authority`].
#[derive(Debug, Clone, Serialize)]
pub struct AuthorityCheckReport {
    pub ok: bool,
    pub characters: Vec<CharacterCheck>,
}

/// Outcome produced by [`seed_authority`].
#[derive(Debug, Clone, Default)]
pub struct AuthoritySeedReport {
    pub written: Vec<String>,
    pub skipped_existing: Vec<String>,
    pub refused_latched_missing: Vec<String>,
    pub missing_template: Vec<String>,
}

fn sorted_labels(caps: impl IntoIterator<Item = kaijutsu_kernel::mcp::Capability>) -> Vec<String> {
    caps.into_iter().map(|c| cap_label(&c)).collect::<BTreeSet<_>>().into_iter().collect()
}

/// Read-only comparison of live characters and `context_bindings` in `data_dir/kernel.db`
/// against `<rc_root>/<character>/authority.toml`.
pub fn check_authority(data_dir: &Path, rc_root: &Path) -> Result<AuthorityCheckReport, String> {
    if !rc_root.is_dir() {
        return Err(format!("rc directory does not exist: {}", rc_root.display()));
    }
    let db_path = data_dir.join("kernel.db");
    if !db_path.is_file() {
        return Err(format!("no database at {}", db_path.display()));
    }
    let db = KernelDb::open_read_only(&db_path).map_err(|e| format!("open {}: {e}", db_path.display()))?;
    let service = AuthorityService::with_root(rc_root);
    let characters = db
        .list_character_authority_states()
        .map_err(|e| format!("list characters: {e}"))?;
    let contexts: Vec<_> = db
        .list_all_contexts()
        .map_err(|e| format!("list contexts: {e}"))?
        .into_iter()
        .filter(|c| !c.is_archived())
        .collect();

    let mut report = AuthorityCheckReport { ok: true, characters: Vec::new() };
    for ch in characters {
        let file = format!("rc/{}/{AUTHORITY_FILE}", ch.name);
        let loaded = service.load(&ch.name);
        let (status, error, parsed) = match loaded {
            Ok(Some(parsed)) => ("ok".to_string(), None, Some(parsed)),
            Ok(None) => {
                report.ok = false;
                ("missing".to_string(), Some(format!("missing {file}")), None)
            }
            Err(e) => {
                report.ok = false;
                ("invalid".to_string(), Some(e), None)
            }
        };

        let mut deltas = Vec::new();
        for ctx in contexts.iter().filter(|c| c.performer == Some(ch.principal_id)) {
            let placement = db.context_placement(ctx.context_id).unwrap_or(ContextPlacement::Kernel);
            let placement_name = authority::placement_table(placement).to_string();
            let revocations = db
                .binding_revocations(ctx.context_id)
                .map_err(|e| format!("context {} revocations: {e}", ctx.context_id.short()))?;
            let revocation_labels = sorted_labels(revocations.iter().cloned());
            let activations = db
                .binding_activations(ctx.context_id)
                .map(sorted_labels)
                .map_err(|e| format!("context {} activations: {e}", ctx.context_id.short()))?;
            let stored = db
                .get_context_binding(ctx.context_id)
                .map_err(|e| format!("context {} binding: {e}", ctx.context_id.short()))?;
            let (cut_by_ceiling, missing_from_stored) = match &parsed {
                Some(auth_file) => match auth_file.for_placement(placement) {
                    Some(table) => {
                        let ceiling = db
                            .context_ceiling(ctx.context_id, table)
                            .map_err(|e| format!("context {} ceiling: {e}", ctx.context_id.short()))?;
                        let cut = stored
                            .as_ref()
                            .map(|b| {
                                let mut checked = b.clone();
                                checked.ceiling = Some(Box::new(ceiling.clone()));
                                sorted_labels(checked.cut_by_ceiling())
                            })
                            .unwrap_or_default();
                        let missing = table
                            .grants
                            .capabilities()
                            .into_iter()
                            .filter(|cap| {
                                let held = stored.as_ref().is_some_and(|b| b.allows(cap));
                                let revoked = revocations.iter().any(|r| r.covers_in(cap, Some(ctx.context_id)));
                                !held && !revoked
                            })
                            .map(|c| cap_label(&c))
                            .collect::<BTreeSet<_>>()
                            .into_iter()
                            .collect();
                        (cut, missing)
                    }
                    None => {
                        report.ok = false;
                        (
                            stored.as_ref().map(|b| sorted_labels(b.capabilities())).unwrap_or_default(),
                            Vec::new(),
                        )
                    }
                },
                None => (Vec::new(), Vec::new()),
            };
            deltas.push(ContextDelta {
                context_id: ctx.context_id.to_hex(),
                label: ctx.label.clone(),
                placement: placement_name,
                cut_by_ceiling,
                missing_from_stored,
                revocations: revocation_labels,
                activations,
            });
        }

        report.characters.push(CharacterCheck {
            name: ch.name,
            rc_dir: ch.rc_dir,
            root: ch.root,
            latched: ch.authority_latched,
            file,
            status,
            error,
            contexts: deltas,
        });
    }

    Ok(report)
}

fn template_for(ch: &CharacterAuthorityState) -> Option<&'static str> {
    if ch.root {
        return authority_seed::authority_template("person");
    }
    authority_seed::authority_template(&ch.name)
}

/// Seed missing `authority.toml` templates ONLY for never-latched live
/// characters. Refuses to seed over a missing already-latched character.
/// Never touches `context_binding_revocations` or `context_binding_activations`.
pub fn seed_authority(data_dir: &Path, rc_root: &Path) -> Result<AuthoritySeedReport, String> {
    if !rc_root.is_dir() {
        return Err(format!("rc directory does not exist: {}", rc_root.display()));
    }
    let db_path = data_dir.join("kernel.db");
    if !db_path.is_file() {
        return Err(format!("no database at {}", db_path.display()));
    }
    let _lock = crate::offline::KernelLock::acquire(data_dir)?;
    let db = KernelDb::open_read_only(&db_path).map_err(|e| format!("open {}: {e}", db_path.display()))?;
    let service = AuthorityService::with_root(rc_root);
    let characters = db
        .list_character_authority_states()
        .map_err(|e| format!("list characters: {e}"))?;

    let mut report = AuthoritySeedReport::default();
    for ch in characters {
        let present = match service.load(&ch.name) {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(_) => {
                // Existing unusable file: never overwrite.
                report.skipped_existing.push(ch.name);
                continue;
            }
        };
        if present {
            report.skipped_existing.push(ch.name);
            continue;
        }
        if ch.authority_latched {
            report.refused_latched_missing.push(ch.name);
            continue;
        }
        let Some(template) = template_for(&ch) else {
            report.missing_template.push(ch.name);
            continue;
        };
        match authority_seed::write_authority_file_if_absent(rc_root, &ch.name, template) {
            Ok(true) => report.written.push(ch.name),
            Ok(false) => report.skipped_existing.push(ch.name),
            Err(e) => {
                return Err(format!(
                    "write rc/{}/{AUTHORITY_FILE}: {e}",
                    ch.name
                ));
            }
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaijutsu_types::{ContextId, ContextState, PrincipalId};

    fn insert_char(db: &KernelDb, name: &str, rc_dir: &str, root: bool, latched: bool) -> PrincipalId {
        let pid = PrincipalId::new();
        db.insert_character(&kaijutsu_kernel::kernel_db::CharacterRow {
            principal_id: pid,
            name: name.into(),
            created_at: 1,
            retired_at: None,
            handoff_ctx: None,
            root_ctx: None,
            console_ctx: None,
            mcp_hub_ctx: None,
            rc_dir: Some(rc_dir.into()),
            root,
        })
        .unwrap();
        if latched {
            db.latch_character_authority(pid).unwrap();
        }
        pid
    }

    #[test]
    fn seed_never_writes_over_missing_latched_character_and_preserves_revocations() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let rc = dir.path().join("rc");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&rc).unwrap();
        let db = KernelDb::open(data.join("kernel.db")).unwrap();
        let ws = db.get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let unlatched_root = insert_char(&db, "ann", "person", true, false);
        let _unlatched_coder = insert_char(&db, "coder", "coder", false, false);
        let _latched_missing = insert_char(&db, "reviewer", "reviewer", false, true);
        let _custom_name = insert_char(&db, "proj-coder", "coder", false, false);

        let ctx = ContextId::new();
        let row = kaijutsu_kernel::kernel_db::ContextRow {
            context_id: ctx,
            label: Some("ann-ctx".into()),
            system_prompt: None,
            context_state: ContextState::Live,
            created_at: 1,
            created_by: unlatched_root,
            forked_from: None,
            fork_kind: None,
            archived_at: None,
            workspace_id: Some(ws),
            preset_id: None,
            concluded_at: None,
            last_activity_at: None,
            promoted_at: None,
            pinned_slot: None,
            demoted_at: None,
            paused_at: None,
            origin_host: None,
            performer: Some(unlatched_root),
            supervisor_ctx: None,
            persona: None,
            board_id: None,
        };
        db.insert_context_with_document(&row, ws).unwrap();
        db.add_binding_revocation(ctx, "transport").unwrap();
        db.add_binding_activation(ctx, "exec").unwrap();
        drop(db);

        let report = seed_authority(&data, &rc).unwrap();
        assert_eq!(report.written, vec!["ann", "coder"]);
        assert_eq!(report.refused_latched_missing, vec!["reviewer"]);
        assert_eq!(report.missing_template, vec!["proj-coder"]);
        assert!(rc.join("ann/authority.toml").is_file());
        assert!(rc.join("coder/authority.toml").is_file());
        assert!(!rc.join("reviewer/authority.toml").exists(), "never seed over missing latched character");
        assert!(!rc.join("proj-coder/authority.toml").exists(), "never guess template for name != rc_dir");

        let db = KernelDb::open(data.join("kernel.db")).unwrap();
        assert_eq!(db.binding_revocations(ctx).unwrap().len(), 1);
        assert_eq!(db.binding_activations(ctx).unwrap().len(), 1);
    }

    #[test]
    fn check_reports_missing_and_placement_deltas_without_mutating() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let rc = dir.path().join("rc");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&rc).unwrap();
        let mut db = KernelDb::open(data.join("kernel.db")).unwrap();
        let ws = db.get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let coder = insert_char(&db, "coder", "coder", false, false);
        let ctx = ContextId::new();
        let row = kaijutsu_kernel::kernel_db::ContextRow {
            context_id: ctx,
            label: Some("c1".into()),
            system_prompt: None,
            context_state: ContextState::Live,
            created_at: 1,
            created_by: coder,
            forked_from: None,
            fork_kind: None,
            archived_at: None,
            workspace_id: Some(ws),
            preset_id: None,
            concluded_at: None,
            last_activity_at: None,
            promoted_at: None,
            pinned_slot: None,
            demoted_at: None,
            paused_at: None,
            origin_host: None,
            performer: Some(coder),
            supervisor_ctx: None,
            persona: None,
            board_id: None,
        };
        db.insert_context_with_document(&row, ws).unwrap();
        let mut stored = kaijutsu_kernel::mcp::ContextToolBinding::new();
        stored.grant(kaijutsu_kernel::mcp::Capability::Transport);
        db.upsert_context_binding(ctx, &stored).unwrap();
        drop(db);

        let missing = check_authority(&data, &rc).unwrap();
        assert!(!missing.ok);
        assert_eq!(missing.characters[0].status, "missing");

        std::fs::create_dir_all(rc.join("coder")).unwrap();
        std::fs::write(rc.join("coder/authority.toml"), "version = 1\n[native]\ngrants = [\"drift\"]\n").unwrap();
        let ok = check_authority(&data, &rc).unwrap();
        assert!(ok.ok);
        assert_eq!(ok.characters[0].contexts[0].cut_by_ceiling, vec!["transport"]);
        assert_eq!(ok.characters[0].contexts[0].missing_from_stored, vec!["drift"]);
        // Read-only: stored binding untouched.
        let db = KernelDb::open(data.join("kernel.db")).unwrap();
        let after = db.get_context_binding(ctx).unwrap().unwrap();
        assert!(after.allows(&kaijutsu_kernel::mcp::Capability::Transport));
    }

    #[test]
    fn internal_actors_are_excluded_from_check_and_seed() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let rc = dir.path().join("rc");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&rc).unwrap();
        let db = KernelDb::open(data.join("kernel.db")).unwrap();
        let owner = insert_char(&db, "ann", "person", true, false);
        let assist = db.ensure_internal_actor(owner).unwrap();
        drop(db);

        let seeded = seed_authority(&data, &rc).unwrap();
        assert_eq!(seeded.written, vec!["ann"]);
        assert!(seeded.missing_template.is_empty(), "internal actor must not require a template: {seeded:?}");
        let checked = check_authority(&data, &rc).unwrap();
        assert!(checked.ok, "internal actor must not fail authority check: {checked:?}");
        assert!(checked.characters.iter().all(|c| c.name != format!("assist.{}", owner.short()) && c.rc_dir.is_some()));
        let _ = assist;
    }

    #[test]
    fn check_is_strictly_read_only_and_flags_missing_placement_table() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let rc = dir.path().join("rc");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(rc.join("coder")).unwrap();
        std::fs::write(rc.join("coder/authority.toml"), "version = 1\n[client]\ngrants = []\n").unwrap();
        let db = KernelDb::open(data.join("kernel.db")).unwrap();
        let ws = db.get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let coder = insert_char(&db, "coder", "coder", false, false);
        let ctx = ContextId::new();
        let row = kaijutsu_kernel::kernel_db::ContextRow {
            context_id: ctx, label: Some("c1".into()), system_prompt: None,
            context_state: ContextState::Live, created_at: 1, created_by: coder,
            forked_from: None, fork_kind: None, archived_at: None, workspace_id: Some(ws),
            preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None,
            pinned_slot: None, demoted_at: None, paused_at: None, origin_host: None,
            performer: Some(coder), supervisor_ctx: None, persona: None, board_id: None,
        };
        db.insert_context_with_document(&row, ws).unwrap();
        drop(db);

        let db_path = data.join("kernel.db");
        let before_bytes = std::fs::read(&db_path).unwrap();
        let report = check_authority(&data, &rc).unwrap();
        let after_bytes = std::fs::read(&db_path).unwrap();
        assert_eq!(before_bytes, after_bytes, "authority check must not mutate kernel.db");
        assert!(!report.ok, "missing [native] placement table must fail authority check: {report:?}");
    }

    #[test]
    fn seed_errors_on_nonexistent_rc_root() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let db = KernelDb::open(data.join("kernel.db")).unwrap();
        insert_char(&db, "coder", "coder", false, false);
        drop(db);
        let missing = dir.path().join("does-not-exist");
        assert!(seed_authority(&data, &missing).is_err(), "nonexistent --rc root must fail loudly");
    }
}
