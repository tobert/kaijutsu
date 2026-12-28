//! Read projections for the fixture-only Steward proposal prototype.

use serde::Serialize;

use super::{BackendId, KernelDb, KernelDbResult, OptionalExtension, blob_param, params, read_backend_id};

pub(crate) const PAGE_SIZE: usize = 8;
pub(crate) const MAX_MODEL_ID_BYTES: usize = 192;
pub(crate) type ModelKey<'a> = (BackendId, &'a str);

pub(crate) struct ModelTarget {
    pub backend_id: BackendId,
    pub model_id: String,
    pub backend_label: Option<String>,
}

#[derive(Clone, Copy, Serialize)]
pub(crate) struct Defaults {
    pub context_window: Option<i64>,
    pub max_tokens: Option<i64>,
    pub thinking_budget: Option<i64>,
}

// These queries never select URLs, key locations, or arbitrary JSON. Treat
// labels as display data only and omit them if not short printable ASCII.
const LABEL: &str = "CASE WHEN length(CAST(b.name AS BLOB)) BETWEEN 1 AND 64
    AND b.name NOT GLOB '*[^ -~]*' AND instr(b.name, char(0)) = 0 THEN b.name END";
const CATALOG: &str = "FROM backend_models m JOIN backends b ON b.backend_id = m.backend_id";

impl KernelDb {
    pub(crate) fn steward_model_targets(&self, after: Option<ModelKey<'_>>) -> KernelDbResult<Vec<ModelTarget>> {
        // Every backend UUID is a 16-byte blob, so the empty blob sorts before the first one.
        let (backend, model) = match &after {
            Some((id, model)) => (blob_param(id.as_bytes()), *model),
            None => (&[][..], ""),
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT m.backend_id, m.model_id, {LABEL} {CATALOG}
             WHERE (m.backend_id, m.model_id) > (?1, ?2)
               AND length(CAST(m.model_id AS BLOB)) BETWEEN 1 AND ?3
               AND m.model_id NOT GLOB '*[^ -~]*' AND instr(m.model_id, char(0)) = 0
               AND trim(m.model_id) <> ''
             ORDER BY m.backend_id, m.model_id LIMIT ?4"
        ))?;
        let rows = stmt.query_map(
            params![backend, model, MAX_MODEL_ID_BYTES as i64, (PAGE_SIZE + 1) as i64],
            |row| Ok(ModelTarget {
                backend_id: read_backend_id(row, 0)?,
                model_id: row.get(1)?,
                backend_label: row.get(2)?,
            }),
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub(crate) fn steward_model_defaults(&self, (backend, model): ModelKey<'_>) -> KernelDbResult<Option<(Option<String>, Defaults)>> {
        Ok(self.conn.query_row(
            &format!("SELECT {LABEL}, m.context_window, m.max_tokens, m.thinking_budget {CATALOG}
                WHERE m.backend_id = ?1 AND m.model_id = ?2"),
            params![blob_param(backend.as_bytes()), model],
            |row| Ok((row.get(0)?, Defaults { context_window: row.get(1)?, max_tokens: row.get(2)?, thinking_budget: row.get(3)? })),
        ).optional()?)
    }
}
