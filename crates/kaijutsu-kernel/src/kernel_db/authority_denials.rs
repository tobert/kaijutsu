//! Authority-file refusals of an rc lifecycle's `kj binding allow`.

use super::*;

/// One refusal: the entry's cap label, the placement table, and the
/// character's authority file path. No script or file text is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorityDenial {
    pub entry: String,
    pub placement: String,
    pub file: String,
}

impl KernelDb {
    pub fn record_authority_denial(&self, context: ContextId, denial: &AuthorityDenial) -> KernelDbResult<()> {
        self.conn.execute(
            "INSERT INTO authority_denials (context_id, entry, placement, file) VALUES (?1, ?2, ?3, ?4)",
            params![blob_param(context.as_bytes()), denial.entry, denial.placement, denial.file],
        )?;
        Ok(())
    }

    /// Refusals for `context` recorded within one rc run: at or after
    /// `from_ms` and, for a finished run, at or before `until_ms`. Oldest
    /// first, without repeats.
    pub fn authority_denials_within(&self, context: ContextId, from_ms: i64, until_ms: Option<i64>) -> KernelDbResult<Vec<AuthorityDenial>> {
        let mut stmt = self.conn.prepare(
            "SELECT entry, placement, file FROM authority_denials
             WHERE context_id = ?1 AND created_at >= ?2 AND (?3 IS NULL OR created_at <= ?3)
             GROUP BY entry, placement, file ORDER BY MIN(id)",
        )?;
        let rows = stmt.query_map(params![blob_param(context.as_bytes()), from_ms, until_ms], |r| {
            Ok(AuthorityDenial { entry: r.get(0)?, placement: r.get(1)?, file: r.get(2)? })
        })?;
        Ok(rows.collect::<SqliteResult<_>>()?)
    }
}
