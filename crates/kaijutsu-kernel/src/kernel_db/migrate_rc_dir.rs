//! Migration `rc-dir-backfill-v1`: every character gets the rc directory its
//! contexts run, and every root its console pointer, where the database can
//! say which; then `rc-dir-rename-v1` moves the retired directories to the
//! ones that absorbed them (`docs/character.md`, "Migrations").

use super::*;

/// The `contexts.context_type` a model console was stored with before
/// `type-melt-v1`.
const CONSOLE_TYPE: &str = "console";

/// The rc directory the backfill gives a root character;
/// `rc-dir-rename-v1` moves it to `person`.
const ROOT_RC_DIR: &str = "root";

/// A character as the backfill reads it.
struct BackfillCharacter {
    id: PrincipalId,
    name: String,
    root: bool,
    context_type: Option<String>,
    rc_dir: Option<String>,
    root_ctx: Option<ContextId>,
    console_ctx: Option<ContextId>,
}

impl KernelDb {
    pub(super) const RC_DIR_BACKFILL_MIGRATION: &'static str = "rc-dir-backfill-v1";

    /// Where a database is copied before `rc-dir-backfill-v1` changes it:
    /// `kernel.db.pre-rc-dir`.
    pub(super) fn pre_rc_dir_backup_path(path: &Path) -> std::path::PathBuf {
        let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
        name.push(".pre-rc-dir");
        path.with_file_name(name)
    }

    /// Copy a database that `rc-dir-backfill-v1` is about to change aside
    /// first. A database needs the copy when the migration is not recorded and
    /// would change a row: a character with no `rc_dir`, or a root with no
    /// `console_ctx` that has a live console to point at. The copy is a
    /// consistent snapshot; an existing copy stays as it is, and a copy that
    /// cannot be made fails the open.
    pub(super) fn back_up_before_rc_dir_backfill(conn: &Connection, path: &Path) -> KernelDbResult<()> {
        if !Self::has_table(conn, "characters")? {
            return Ok(());
        }
        if Self::has_table(conn, "kernel_migrations")? {
            let done: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM kernel_migrations WHERE name = ?1)",
                [Self::RC_DIR_BACKFILL_MIGRATION],
                |r| r.get(0),
            )?;
            if done {
                return Ok(());
            }
        }
        // An older shape lacks the columns the checks read; it has rows the
        // backfill will change, so it is copied.
        let any: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM characters)", [], |r| r.get(0))?;
        if !any {
            return Ok(());
        }
        let current_shape = Self::has_column(conn, "characters", "rc_dir")?
            && Self::has_column(conn, "characters", "console_ctx")?
            && Self::has_column(conn, "characters", "root_ctx")?
            && Self::has_column(conn, "contexts", "context_type")?
            && Self::has_column(conn, "contexts", "senpai_ctx")?
            && Self::has_column(conn, "contexts", "archived_at")?;
        if current_shape {
            let changes: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM characters WHERE rc_dir IS NULL OR rc_dir = '')
                    OR EXISTS(SELECT 1 FROM characters c
                              WHERE c.root AND c.console_ctx IS NULL AND c.root_ctx IS NOT NULL
                                AND EXISTS(SELECT 1 FROM contexts x
                                           WHERE x.senpai_ctx = c.root_ctx AND x.context_type = ?1
                                             AND x.archived_at IS NULL))",
                [CONSOLE_TYPE],
                |r| r.get(0),
            )?;
            if !changes {
                return Ok(());
            }
        }
        Self::back_up_aside(conn, &Self::pre_rc_dir_backup_path(path), "the characters take their rc directories")
    }

    /// Give each character with no `rc_dir` one, once, in one transaction.
    ///
    /// A root character gets `root`. A character with a `context_type` gets
    /// that value. Any other gets the `context_type` most of its live
    /// contexts have, not counting `judge` contexts: before `slot-roles-v1`
    /// a seat's character performed its judge shadows, which ran `judge/`.
    /// A character with no live vote takes the vote of
    /// all its contexts, archived included (an MCP lead's sessions archive
    /// when their process ends). A tie or no vote leaves `rc_dir` NULL; each
    /// such character is listed in `context_character_migration_report`
    /// (kind `rc_dir_unset`, naming the character by `principal_id`) and
    /// logged, and a create for it refuses until `kj character set <name>
    /// --rc <dir>` names one. An empty `rc_dir` counts as unset.
    ///
    /// A database without `contexts.context_type` or `characters.context_type`
    /// has nothing to vote with: the migration records itself and changes
    /// nothing.
    ///
    /// The same pass points a root with no `console_ctx` at its console when
    /// exactly one live `console` context answers to the root's root console.
    /// Several leave the pointer NULL, and each is listed (kind
    /// `console_ambiguous`) and logged. The migration never refuses.
    pub(super) fn migrate_rc_dir_backfill(conn: &Connection) -> KernelDbResult<()> {
        let done: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM kernel_migrations WHERE name = ?1)",
            [Self::RC_DIR_BACKFILL_MIGRATION],
            |r| r.get(0),
        )?;
        if done {
            return Ok(());
        }
        if !Self::has_column(conn, "contexts", "context_type")? || !Self::has_column(conn, "characters", "context_type")? {
            conn.execute("INSERT INTO kernel_migrations (name) VALUES (?1)", [Self::RC_DIR_BACKFILL_MIGRATION])?;
            return Ok(());
        }
        let tx = conn.unchecked_transaction()?;
        let characters: Vec<BackfillCharacter> = {
            let mut stmt = tx.prepare(
                "SELECT principal_id, name, root, context_type, rc_dir, root_ctx, console_ctx
                 FROM characters ORDER BY name",
            )?;
            stmt.query_map([], |r| {
                Ok(BackfillCharacter {
                    id: read_principal_id(r, 0)?,
                    name: r.get(1)?,
                    root: r.get(2)?,
                    context_type: r.get(3)?,
                    rc_dir: r.get(4)?,
                    root_ctx: read_opt_context_id(r, 5)?,
                    console_ctx: read_opt_context_id(r, 6)?,
                })
            })?
            .collect::<SqliteResult<_>>()?
        };
        let recorded_at = now_millis();
        let report = |kind: &str, context: Option<ContextId>, principal: Option<PrincipalId>, note: String| -> KernelDbResult<()> {
            tx.execute(
                "INSERT INTO context_character_migration_report (kind, context_id, principal_id, note, recorded_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    kind,
                    context.map(|c| c.as_bytes().to_vec()),
                    principal.map(|p| p.as_bytes().to_vec()),
                    note,
                    recorded_at
                ],
            )?;
            Ok(())
        };
        let mut assigned = 0usize;
        let mut unset: Vec<String> = Vec::new();
        for c in &characters {
            if c.rc_dir.as_deref().is_some_and(|dir| !dir.is_empty()) {
                continue;
            }
            let chosen = if c.root {
                Ok(ROOT_RC_DIR.to_string())
            } else if let Some(context_type) = &c.context_type {
                Ok(context_type.clone())
            } else {
                // Live contexts vote; with none, every context does.
                let votes = |live_only: bool| -> KernelDbResult<Vec<(String, i64)>> {
                    let archived = if live_only { "AND archived_at IS NULL" } else { "" };
                    let mut stmt = tx.prepare(&format!(
                        "SELECT context_type, COUNT(*) FROM contexts
                         WHERE performer = ?1 {archived} AND context_type != ?2
                         GROUP BY context_type ORDER BY COUNT(*) DESC, context_type"
                    ))?;
                    let rows = stmt
                        .query_map(params![blob_param(c.id.as_bytes()), crate::council::shadow::JUDGE], |r| {
                            Ok((r.get(0)?, r.get(1)?))
                        })?
                        .collect::<SqliteResult<_>>()?;
                    Ok(rows)
                };
                let (counts, which) = match votes(true)? {
                    live if !live.is_empty() => (live, "live contexts"),
                    _ => (votes(false)?, "contexts (none is live)"),
                };
                match counts.as_slice() {
                    [] => {
                        let judges: bool = tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM contexts WHERE performer = ?1)",
                            params![blob_param(c.id.as_bytes())],
                            |r| r.get(0),
                        )?;
                        if judges {
                            Err(format!(
                                "{} has no context type and plays only judge contexts, which cast no vote; \
                                 `kj character set '{}' --rc '<dir>'` names its rc directory",
                                c.name, c.name
                            ))
                        } else {
                            Err(format!(
                                "{} has no context type and plays no context; `kj character set '{}' --rc '<dir>'` names its rc directory",
                                c.name, c.name
                            ))
                        }
                    }
                    [(top, n), (next, m), ..] if n == m => Err(format!(
                        "{}'s {which} are as often '{top}' as '{next}' ({n} each), so the migration did not choose; \
                         `kj character set '{}' --rc '<dir>'` names its rc directory",
                        c.name, c.name
                    )),
                    [(top, _), ..] => Ok(top.clone()),
                }
            };
            match chosen {
                Ok(dir) => {
                    tx.execute(
                        "UPDATE characters SET rc_dir = ?1 WHERE principal_id = ?2",
                        params![dir, blob_param(c.id.as_bytes())],
                    )?;
                    assigned += 1;
                }
                Err(note) => {
                    warn!(character = %c.name, "{note}");
                    report("rc_dir_unset", None, Some(c.id), note)?;
                    unset.push(c.name.clone());
                }
            }
        }

        let mut consoles_set = 0usize;
        for c in characters.iter().filter(|c| c.root && c.console_ctx.is_none()) {
            let Some(root_ctx) = c.root_ctx else { continue };
            let consoles: Vec<(ContextId, Option<String>)> = {
                let mut stmt = tx.prepare(
                    "SELECT context_id, label FROM contexts
                     WHERE senpai_ctx = ?1 AND context_type = ?2 AND archived_at IS NULL
                     ORDER BY created_at, context_id",
                )?;
                stmt.query_map(
                    params![blob_param(root_ctx.as_bytes()), CONSOLE_TYPE],
                    |r| Ok((read_context_id(r, 0)?, r.get(1)?)),
                )?
                .collect::<SqliteResult<_>>()?
            };
            match consoles.as_slice() {
                [] => {}
                [(only, _)] => {
                    tx.execute(
                        "UPDATE characters SET console_ctx = ?1 WHERE principal_id = ?2",
                        params![blob_param(only.as_bytes()), blob_param(c.id.as_bytes())],
                    )?;
                    consoles_set += 1;
                }
                several => {
                    let named: Vec<String> = several
                        .iter()
                        .map(|(id, label)| label.as_ref().map_or_else(|| id.short(), |l| format!("{l} ({})", id.short())))
                        .collect();
                    let note = format!(
                        "{} live console contexts answer to {}'s root console ({}), so its console pointer stays unset; \
                         `kj character set '{}' --console '<ctx>'` points it at one",
                        several.len(),
                        c.name,
                        named.join(", "),
                        c.name
                    );
                    warn!(character = %c.name, "{note}");
                    for (id, _) in several {
                        report("console_ambiguous", Some(*id), None, note.clone())?;
                    }
                }
            }
        }

        tx.execute("INSERT INTO kernel_migrations (name) VALUES (?1)", [Self::RC_DIR_BACKFILL_MIGRATION])?;
        tx.commit()?;
        if assigned > 0 || consoles_set > 0 || !unset.is_empty() {
            info!(
                assigned,
                consoles_set,
                unset = unset.len(),
                "backfilled the characters' rc directories and console pointers"
            );
        }
        Ok(())
    }
}

/// The rc directories the characters' directories absorbed, and where each
/// moved (`docs/character.md`, "Migrations").
const RC_DIR_RENAMES: &[(&str, &str)] = &[
    ("console", "banto"),
    ("default", "coder"),
    ("director", "banto"),
    ("root", "person"),
    ("shell", "person"),
];

impl KernelDb {
    pub(super) const RC_DIR_RENAME_MIGRATION: &'static str = "rc-dir-rename-v1";

    /// Where a database is copied before `rc-dir-rename-v1` changes it:
    /// `kernel.db.pre-rc-dir-rename`.
    pub(super) fn pre_rc_dir_rename_backup_path(path: &Path) -> std::path::PathBuf {
        let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
        name.push(".pre-rc-dir-rename");
        path.with_file_name(name)
    }

    /// Copy a database that `rc-dir-rename-v1` is about to change aside
    /// first: the migration is not recorded and a character names a retired
    /// directory, or the database is older than `characters.rc_dir` and has
    /// characters, which the backfill gives the retired names, or the
    /// backfill has not run and a character has no directory for it to fill.
    /// An existing copy stays as it is, and a copy that cannot be made fails
    /// the open.
    pub(super) fn back_up_before_rc_dir_rename(conn: &Connection, path: &Path) -> KernelDbResult<()> {
        if !Self::has_table(conn, "characters")? {
            return Ok(());
        }
        if Self::has_table(conn, "kernel_migrations")? {
            let done: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM kernel_migrations WHERE name = ?1)",
                [Self::RC_DIR_RENAME_MIGRATION],
                |r| r.get(0),
            )?;
            if done {
                return Ok(());
            }
        }
        let changes: bool = if Self::has_column(conn, "characters", "rc_dir")? {
            let retired = RC_DIR_RENAMES.iter().map(|(from, _)| format!("'{from}'")).collect::<Vec<_>>().join(", ");
            // Until the backfill has run, a row with no directory may get a
            // retired name from it in the same open.
            let backfill_pending = !Self::has_table(conn, "kernel_migrations")?
                || !conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM kernel_migrations WHERE name = ?1)",
                    [Self::RC_DIR_BACKFILL_MIGRATION],
                    |r| r.get::<_, bool>(0),
                )?;
            let unset = if backfill_pending { " OR rc_dir IS NULL OR rc_dir = ''" } else { "" };
            conn.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM characters WHERE rc_dir IN ({retired}){unset})"),
                [],
                |r| r.get(0),
            )?
        } else {
            conn.query_row("SELECT EXISTS(SELECT 1 FROM characters)", [], |r| r.get(0))?
        };
        if !changes {
            return Ok(());
        }
        Self::back_up_aside(conn, &Self::pre_rc_dir_rename_backup_path(path), "the characters' rc directories are renamed")
    }

    /// Move every character on a retired rc directory to the directory that
    /// absorbed it, once, in one transaction: `director` and `console` to
    /// `banto`, `root` and `shell` to `person` for a root character, `default`
    /// to `coder`. A character that is not a root and is on `root` or `shell`
    /// is left with no directory (`person/` belongs to roots), and its report
    /// says so. Each
    /// move is listed in `context_character_migration_report` (kind
    /// `rc_dir_renamed`, naming the character by `principal_id`) and logged.
    /// Every other directory stays. Runs after `rc-dir-backfill-v1`, so a
    /// directory the backfill gave from an old type moves in the same open.
    /// The migration never refuses.
    pub(super) fn migrate_rc_dir_rename(conn: &Connection) -> KernelDbResult<()> {
        let done: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM kernel_migrations WHERE name = ?1)",
            [Self::RC_DIR_RENAME_MIGRATION],
            |r| r.get(0),
        )?;
        if done {
            return Ok(());
        }
        let tx = conn.unchecked_transaction()?;
        let recorded_at = now_millis();
        let mut moved = 0usize;
        for (from, to) in RC_DIR_RENAMES {
            let characters: Vec<(PrincipalId, String, bool)> = {
                let mut stmt = tx.prepare("SELECT principal_id, name, root FROM characters WHERE rc_dir = ?1 ORDER BY name")?;
                stmt.query_map([from], |r| Ok((read_principal_id(r, 0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<SqliteResult<_>>()?
            };
            for (id, name, root) in characters {
                // `person/` is the root loadout: a character that is not a root
                // gets no directory rather than a grant, and a context create
                // for it refuses until `kj character set --rc` names one.
                let withheld = *to == "person" && !root;
                tx.execute(
                    "UPDATE characters SET rc_dir = ?1 WHERE principal_id = ?2",
                    params![if withheld { None } else { Some(*to) }, blob_param(id.as_bytes())],
                )?;
                let note = if withheld {
                    format!(
                        "{name}'s rc directory '{from}' was retired into 'person', which belongs to root characters and \
                         {name} is not one, so {name} now has no rc directory: no rc lifecycle of a context {name} \
                         performs runs, so `kj context create` refuses for it and so does `kj context archive` of a \
                         context it already performs; `kj character set '{name}' --rc '<dir>'` names one"
                    )
                } else {
                    let effect = if *from == "default" { "narrower than" } else { "wider than" };
                    format!(
                        "{name}'s rc directory moved from '{from}' to '{to}', which absorbed it; \
                         {name}'s contexts now run '{to}' bindings, {effect} the '{from}' bindings they ran; \
                         `kj binding show` in any context {name} plays checks them, \
                         and `kj character set '{name}' --rc '<dir>'` names another directory"
                    )
                };
                info!(character = %name, from, to, "renamed a retired rc directory");
                tx.execute(
                    "INSERT INTO context_character_migration_report (kind, context_id, principal_id, note, recorded_at)
                     VALUES ('rc_dir_renamed', NULL, ?1, ?2, ?3)",
                    params![blob_param(id.as_bytes()), note, recorded_at],
                )?;
                moved += 1;
            }
        }
        tx.execute("INSERT INTO kernel_migrations (name) VALUES (?1)", [Self::RC_DIR_RENAME_MIGRATION])?;
        tx.commit()?;
        if moved > 0 {
            info!(moved, "moved the characters on retired rc directories");
        }
        Ok(())
    }

    pub(super) const RC_DIR_ACTOR_CUTOVER_MIGRATION: &'static str = "rc-dir-actor-cutover-v1";

    /// Move characters still pointing at the retired `senpai` and `kohai` rc
    /// directories to `supervisor` and `actor` (`docs/actors.md`, "Migration
    /// and first rehearsal"). Idempotent via `kernel_migrations`.
    pub(super) fn migrate_rc_dir_actor_cutover(conn: &Connection) -> KernelDbResult<()> {
        let done: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM kernel_migrations WHERE name = ?1)",
            [Self::RC_DIR_ACTOR_CUTOVER_MIGRATION],
            |r| r.get(0),
        )?;
        if done {
            return Ok(());
        }
        let tx = conn.unchecked_transaction()?;
        let recorded_at = now_millis();
        let mut moved = 0usize;
        for (from, to) in [("senpai", "supervisor"), ("kohai", "actor")] {
            let characters: Vec<(PrincipalId, String)> = {
                let mut stmt = tx.prepare("SELECT principal_id, name FROM characters WHERE rc_dir = ?1 ORDER BY name")?;
                stmt.query_map([from], |r| Ok((read_principal_id(r, 0)?, r.get(1)?)))?
                    .collect::<SqliteResult<_>>()?
            };
            for (id, name) in characters {
                tx.execute(
                    "UPDATE characters SET rc_dir = ?1 WHERE principal_id = ?2",
                    params![to, blob_param(id.as_bytes())],
                )?;
                let note = format!(
                    "{name}'s rc directory moved from '{from}' to '{to}'; \
                     `kj binding show` in any context {name} plays checks its bindings, \
                     and `kj character set '{name}' --rc '<dir>'` names another directory"
                );
                info!(character = %name, from, to, "migrated character rc directory to actor vocabulary");
                tx.execute(
                    "INSERT INTO context_character_migration_report (kind, context_id, principal_id, note, recorded_at)
                     VALUES ('rc_dir_renamed', NULL, ?1, ?2, ?3)",
                    params![blob_param(id.as_bytes()), note, recorded_at],
                )?;
                moved += 1;
            }
        }
        tx.execute("INSERT INTO kernel_migrations (name) VALUES (?1)", [Self::RC_DIR_ACTOR_CUTOVER_MIGRATION])?;
        tx.commit()?;
        if moved > 0 {
            info!(moved, "migrated characters from senpai/kohai rc directories to supervisor/actor");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
