//! The schema floor: the oldest `kernel.db` shape this build opens.
//!
//! A database passes when it carries [`FLOOR_MARKER`] and `floor/check.sql`
//! returns no row for it. Both halves matter: the marker says the whole
//! migration ladder ran, and the shape catches a database that was marked by
//! a build whose ladder was shorter than this schema needs.
//! `contrib/check-schema-floor.sh` applies the same two rules read-only.
//!
//! A migration that lands below the floor needs, together: its columns and
//! removals in `check.sql`, a new [`LAST_MIGRATING_COMMIT`] here and in the
//! script, and a regenerated `floor/floor.sql`
//! (`cargo test -p kaijutsu-kernel --lib -- --ignored regenerate_floor_fixture`).

use super::*;

/// The `kernel_migrations` row written after the whole ladder has run.
pub(super) const FLOOR_MARKER: &str = "schema-floor-v1";

/// The last commit that can bring a database below the floor up to it.
pub(super) const LAST_MIGRATING_COMMIT: &str = "db675a253";

const CHECK: &str = include_str!("floor/check.sql");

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
        let mut stmt = conn.prepare(CHECK)?;
        for reason in stmt.query_map([], |r| r.get::<_, String>(0))? {
            reasons.push(reason?);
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
