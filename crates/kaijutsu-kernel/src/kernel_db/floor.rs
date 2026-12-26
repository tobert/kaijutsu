//! The schema floor: the oldest `kernel.db` this build opens.
//!
//! A database passes when it carries [`FLOOR_MARKER`] and
//! [`REQUIRED_COLUMNS`] and none of [`LEGACY_TABLES`].
//! `contrib/check-schema-floor.sh` applies the same rules read-only.
//!
//! A migration that lands below the floor needs the `last-migrations` tag on
//! a commit that has it, and a regenerated `floor/floor.sql`
//! (`cargo test -p kaijutsu-kernel --lib -- --ignored regenerate_floor_fixture`).
//! "A database too old to open" in `docs/operating.md` is the operator's side.

use super::*;

/// The `kernel_migrations` row written after the whole ladder has run.
pub(super) const FLOOR_MARKER: &str = "schema-floor-v1";

/// Tables the ladder empties and drops; one still there holds rows that
/// never moved.
pub(super) const LEGACY_TABLES: &[&str] = &[
    "casts",
    "cast_slots",
    "context_characters",
    "judge_shadows",
    "council_voice_skips",
    "approval_identity_config",
    "approval_reviewer_delegations",
    "approval_reviewer_delegation_events",
    "llm_defaults",
];

/// Columns the ladder gained after builds that already wrote the marker, as
/// `(table, column)`. A database marked by such a build lacks them.
pub(super) const REQUIRED_COLUMNS: &[(&str, &str)] = &[("context_execution", "rel_cwd")];

impl KernelDb {
    /// Whether the database behind `conn` holds no table yet. Refuses one
    /// that holds tables and is below the floor. Reads only.
    pub(super) fn check_schema_floor(conn: &Connection) -> KernelDbResult<bool> {
        let tables: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            [],
            |r| r.get(0),
        )?;
        if tables == 0 {
            return Ok(true);
        }
        let marked = Self::has_table(conn, "kernel_migrations")?
            && conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM kernel_migrations WHERE name = ?1)",
                [FLOOR_MARKER],
                |r| r.get(0),
            )?;
        let mut reasons = Vec::new();
        if !marked {
            reasons.push(format!("the floor marker {FLOOR_MARKER} is missing"));
        }
        for table in LEGACY_TABLES {
            if Self::has_table(conn, table)? {
                reasons.push(format!("the old table {table} is still there"));
            }
        }
        for (table, column) in REQUIRED_COLUMNS {
            let present: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
                [table, column],
                |r| r.get(0),
            )?;
            if !present {
                reasons.push(format!("the column {table}.{column} is missing"));
            }
        }
        if reasons.is_empty() {
            return Ok(false);
        }
        let path = conn.path().unwrap_or_default();
        Err(KernelDbError::BelowFloor(format!(
            "nothing was written: {path} is too old for this build because {}. Migrate a copy with the build \
             tagged `last-migrations`; see docs/operating.md, \"A database too old to open\"",
            reasons.join(" and ")
        )))
    }

    /// Mark a new database as at the floor.
    pub(super) fn record_schema_floor(conn: &Connection) -> KernelDbResult<()> {
        conn.execute("INSERT OR IGNORE INTO kernel_migrations (name) VALUES (?1)", [FLOOR_MARKER])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
