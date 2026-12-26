//! The schema floor: the oldest `kernel.db` this build opens.
//!
//! A database passes when it carries [`FLOOR_MARKER`] and none of
//! [`LEGACY_TABLES`]. `contrib/check-schema-floor.sh` applies the same two
//! rules read-only.
//!
//! A migration that lands below the floor needs a new
//! [`LAST_MIGRATING_COMMIT`], here and in the script, and a regenerated
//! `floor/floor.sql`
//! (`cargo test -p kaijutsu-kernel --lib -- --ignored regenerate_floor_fixture`).

use super::*;

/// The `kernel_migrations` row written after the whole ladder has run.
pub(super) const FLOOR_MARKER: &str = "schema-floor-v1";

/// The last commit that can bring a database below the floor up to it.
pub(super) const LAST_MIGRATING_COMMIT: &str = "db675a253";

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
        if reasons.is_empty() {
            return Ok(false);
        }
        let path = conn.path().unwrap_or_default();
        Err(KernelDbError::BelowFloor(format!(
            "{path} is older than this build can open, and was not changed: {}. \
             Open it once with a build of commit {LAST_MIGRATING_COMMIT} (start that server, then stop it), \
             then start this one; `contrib/check-schema-floor.sh '{path}'` checks it",
            reasons.join("; ")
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
