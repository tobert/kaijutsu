//! LLM backends, models, aliases, and embedding config.

use super::*;

// Both the write guard and the audit use these predicates. Bindings that name
// a guardian conservatively protect its models; only live snapshots contribute
// additional models beyond the character's sheet.
const DB_JUDGE: &str = "COALESCE(c.rc_dir IN ('guardian', 'judge'), 0)
    OR EXISTS (SELECT 1 FROM characters WHERE guardian_id = c.principal_id)
    OR EXISTS (SELECT 1 FROM contexts WHERE guardian_id = c.principal_id)";
const LIVE_CONTEXT: &str = "ctx.archived_at IS NULL AND ctx.concluded_at IS NULL";
const LIVE_CHARACTER: &str = "c.retired_at IS NULL";

/// One configured LLM endpoint. `name` is the free-form handle; `kind` is the
/// closed code-owned enum. See the `backends` table comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendRow {
    pub backend_id: BackendId,
    pub name: String,
    pub kind: String,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub api_key_file: Option<String>,
    pub key_optional: bool,
    pub request_timeout_secs: Option<i64>,
    pub idle_timeout_secs: Option<i64>,
    pub max_concurrent: Option<i64>,
    pub created_at: i64,
    pub created_by: PrincipalId,
}

/// Per-model metadata for one backend (a `backend_models` row).
#[derive(Debug, Clone, PartialEq)]
pub struct BackendModelRow {
    pub backend_id: BackendId,
    pub model_id: String,
    /// Total context window (input + output) in tokens. `None` = unknown,
    /// never a guess.
    pub context_window: Option<i64>,
    /// Sparse provider-specific JSON.
    pub extra: Option<String>,
    /// This model's own tunables on this backend.
    pub tunables: ModelTunablesRow,
    /// The prompt profile the semantic index uses with this model, as an
    /// [`kaijutsu_index::EmbeddingProfile`] token. `None` for a model the
    /// index has not been told how to prompt.
    pub embedding_profile: Option<String>,
}

/// A model's tunables on its backend. A binding copies each into a slot whose
/// own value is `None`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelTunablesRow {
    pub max_tokens: Option<i64>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub effort: Option<String>,
    pub thinking_budget: Option<i64>,
    pub thinking_style: Option<String>,
}

/// A `--model` shorthand: alias → (backend, model).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelAliasRow {
    pub alias: String,
    pub backend_id: BackendId,
    pub model: String,
}

/// The singleton `embedding_config` row: the `backend_models` row the
/// semantic index embeds with, which holds the model's prompt profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingConfigRow {
    pub enabled: bool,
    pub backend_id: BackendId,
    pub model: String,
    pub dimensions: i64,
    pub timeout_ms: i64,
    pub max_in_flight: i64,
    pub max_context_bytes: i64,
}

/// Why a backend of `kind` whose model has `profile` cannot serve the
/// semantic index, or `None` when it can. Embeddings need an `openai` kind
/// backend (an `/embeddings` route) or a `council` one; a council server
/// renders its own task prompts, so its model takes the `plain` profile.
pub fn embedding_refusal(kind: &str, profile: &str) -> Option<String> {
    match kind {
        "openai" => None,
        "council" if profile == "plain" => None,
        "council" => Some(format!(
            "a council server renders its own task prompts, so its model takes the plain \
             embedding profile, not `{profile}` (`--embedding-profile plain`)"
        )),
        other => Some(format!(
            "embeddings need a backend of kind `openai` (with an /embeddings route) or `council`, \
             and this one is `{other}`"
        )),
    }
}

pub(super) const BACKEND_COLS: &str = "backend_id, name, kind, base_url, api_key_env, api_key_file, \
                            key_optional, request_timeout_secs, idle_timeout_secs, created_at, \
                            created_by, max_concurrent";

pub(super) fn row_to_backend(row: &rusqlite::Row<'_>) -> SqliteResult<BackendRow> {
    Ok(BackendRow {
        backend_id: read_backend_id(row, 0)?,
        name: row.get(1)?,
        kind: row.get(2)?,
        base_url: row.get(3)?,
        api_key_env: row.get(4)?,
        api_key_file: row.get(5)?,
        key_optional: row.get::<_, i64>(6)? != 0,
        request_timeout_secs: row.get(7)?,
        idle_timeout_secs: row.get(8)?,
        created_at: row.get(9)?,
        created_by: read_principal_id(row, 10)?,
        max_concurrent: row.get(11)?,
    })
}

impl KernelDb {
    /// Insert or update a backend, keyed on its unique `name`. Returns the
    /// row as stored (with the id that was kept or minted).
    ///
    /// Upsert semantics: an existing row with the same name keeps its
    /// `backend_id` — so cast slots and aliases pointing at it survive a
    /// re-`set` — and every other column is replaced by what the caller
    /// passed. There is no partial merge: `kj backend set` is a declaration
    /// of the whole row, and a half-applied config is worse than a loud
    /// re-type.
    pub fn upsert_backend(&self, row: &BackendRow) -> KernelDbResult<BackendRow> {
        validate_label(&row.name)?;
        // `kind` is a closed set and this is the one write path, so the set is
        // enforced here. `BackendRow.kind` is a `String` because the column is,
        // and a kind the code cannot dispatch on must fail at the write that
        // introduces it rather than at the next registry build — by then the
        // row is durable and the caller who typo'd it is gone.
        crate::llm::config::BackendKind::parse(&row.kind).map_err(KernelDbError::Validation)?;
        let existing = self.get_backend_by_name(&row.name)?;
        let backend_id = existing.as_ref().map(|b| b.backend_id).unwrap_or(row.backend_id);
        if let Some(config) = self.get_embedding_config()?.filter(|c| c.backend_id == backend_id) {
            let profile = self.embedding_profile(backend_id, &config.model)?.unwrap_or_default();
            if let Some(why) = embedding_refusal(&row.kind, &profile) {
                return Err(KernelDbError::Validation(format!(
                    "backend '{}' serves the embedding model {}/{}: {why}; \
                     change the embedding model with `kj embedding set` first",
                    row.name, row.name, config.model
                )));
            }
        }
        let created_at = existing.as_ref().map(|b| b.created_at).unwrap_or(row.created_at);
        self.conn.execute(
            "INSERT INTO backends (backend_id, name, kind, base_url, api_key_env, api_key_file,
                                   key_optional, request_timeout_secs, idle_timeout_secs,
                                   created_at, created_by, max_concurrent)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(backend_id) DO UPDATE SET
                 name = excluded.name,
                 kind = excluded.kind,
                 base_url = excluded.base_url,
                 api_key_env = excluded.api_key_env,
                 api_key_file = excluded.api_key_file,
                 key_optional = excluded.key_optional,
                 request_timeout_secs = excluded.request_timeout_secs,
                 idle_timeout_secs = excluded.idle_timeout_secs,
                 max_concurrent = excluded.max_concurrent",
            params![
                blob_param(backend_id.as_bytes()),
                row.name,
                row.kind,
                row.base_url,
                row.api_key_env,
                row.api_key_file,
                row.key_optional as i64,
                row.request_timeout_secs,
                row.idle_timeout_secs,
                created_at,
                blob_param(row.created_by.as_bytes()),
                row.max_concurrent,
            ],
        )?;
        Ok(BackendRow {
            backend_id,
            created_at,
            ..row.clone()
        })
    }

    /// Fetch a backend by its unique name.
    pub fn get_backend_by_name(&self, name: &str) -> KernelDbResult<Option<BackendRow>> {
        let sql = format!("SELECT {BACKEND_COLS} FROM backends WHERE name = ?1");
        let mut stmt = self.conn.prepare(&sql)?;
        Ok(stmt.query_row(params![name], row_to_backend).optional()?)
    }

    /// Fetch a backend by its id.
    pub fn get_backend(&self, backend_id: BackendId) -> KernelDbResult<Option<BackendRow>> {
        let sql = format!("SELECT {BACKEND_COLS} FROM backends WHERE backend_id = ?1");
        let mut stmt = self.conn.prepare(&sql)?;
        Ok(stmt.query_row(params![blob_param(backend_id.as_bytes())], row_to_backend).optional()?)
    }

    /// Every backend, ordered by name.
    pub fn list_backends(&self) -> KernelDbResult<Vec<BackendRow>> {
        let sql = format!("SELECT {BACKEND_COLS} FROM backends ORDER BY name");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_backend)?;
        Ok(rows.collect::<SqliteResult<Vec<_>>>()?)
    }

    /// Delete a backend by name.
    ///
    /// Refuses loudly while a character slot, a context's slot or a
    /// model alias still points at it. The FK would reject the DELETE anyway,
    /// but a named list of the referents is the difference between "fix this"
    /// and "SQLITE_CONSTRAINT".
    pub fn delete_backend(&self, name: &str) -> KernelDbResult<()> {
        let Some(backend) = self.get_backend_by_name(name)? else {
            return Err(KernelDbError::NotFound(format!("backend '{name}'")));
        };
        let id = blob_param(backend.backend_id.as_bytes());
        let slots: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT c.name || '/' || s.role FROM character_slots s
                 JOIN characters c ON c.principal_id = s.principal_id
                 WHERE s.backend_id = ?1 ORDER BY 1",
            )?;
            stmt.query_map(params![id], |r| r.get::<_, String>(0))?
                .collect::<SqliteResult<Vec<_>>>()?
        };
        let models: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT c.name FROM character_models m
                 JOIN characters c ON c.principal_id = m.principal_id
                 WHERE m.backend_id = ?1 ORDER BY 1",
            )?;
            stmt.query_map(params![id], |r| r.get::<_, String>(0))?
                .collect::<SqliteResult<Vec<_>>>()?
        };
        let bindings: Vec<String> = {
            let mut stmt = self.conn.prepare(
                "SELECT DISTINCT cs.context_id FROM context_slots cs
                 WHERE cs.backend_id = ?1 ORDER BY 1",
            )?;
            stmt.query_map(params![id], |r| Ok(read_context_id(r, 0)?.short()))?
                .collect::<SqliteResult<Vec<_>>>()?
        };
        let aliases: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT alias FROM model_aliases WHERE backend_id = ?1 ORDER BY alias")?;
            stmt.query_map(params![id], |r| r.get::<_, String>(0))?
                .collect::<SqliteResult<Vec<_>>>()?
        };
        let embedding: Option<String> = self
            .conn
            .query_row("SELECT model FROM embedding_config WHERE backend_id = ?1", params![id], |r| r.get(0))
            .optional()?;
        if !slots.is_empty() || !models.is_empty() || !aliases.is_empty() || !bindings.is_empty() || embedding.is_some() {
            let mut parts = Vec::new();
            if let Some(model) = &embedding {
                parts.push(format!("the embedding model {name}/{model} (`kj embedding`)"));
            }
            if !slots.is_empty() {
                parts.push(format!("character slots [{}]", slots.join(", ")));
            }
            if !models.is_empty() {
                parts.push(format!("the models of characters [{}]", models.join(", ")));
            }
            if !bindings.is_empty() {
                parts.push(format!("context slots of [{}]", bindings.join(", ")));
            }
            if !aliases.is_empty() {
                parts.push(format!("aliases [{}]", aliases.join(", ")));
            }
            return Err(KernelDbError::Validation(format!(
                "backend '{name}' is still referenced by {} — remove those first",
                parts.join(" and ")
            )));
        }
        self.conn
            .execute("DELETE FROM backends WHERE backend_id = ?1", params![id])?;
        Ok(())
    }

    /// Protect judging models beyond the shipped guardian and judge roles.
    /// A supervisor's binding can judge other contexts, gate.toml can name a
    /// character no database binding refers to, and a live guardian/judge
    /// context may still hold the model in `context_slots`.
    pub(crate) fn judge_using_model(
        &self,
        backend: BackendId,
        model: &str,
        configured: &[String],
    ) -> KernelDbResult<Option<String>> {
        // Keep this lookup character-led: context_slots has no backend index,
        // but contexts is indexed by performer, and slots by context ID.
        let sql = format!(
            "SELECT DISTINCT c.name, {DB_JUDGE}
             FROM characters c
             WHERE {LIVE_CHARACTER}
               AND (
                   EXISTS (
                       SELECT 1 FROM character_models m
                       WHERE m.principal_id = c.principal_id AND m.backend_id = ?1 AND m.model = ?2
                   )
                   OR EXISTS (
                       SELECT 1 FROM character_slots s
                       WHERE s.principal_id = c.principal_id AND s.backend_id = ?1 AND s.model = ?2
                   )
                   OR EXISTS (
                       SELECT 1 FROM context_slots cs
                       JOIN contexts ctx ON ctx.context_id = cs.context_id
                       WHERE ctx.performer = c.principal_id
                         AND {LIVE_CONTEXT} AND cs.backend_id = ?1 AND cs.model = ?2
                   )
               )",
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query(params![blob_param(backend.as_bytes()), model])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(0)?;
            if row.get::<_, bool>(1)? || configured.contains(&name) {
                return Ok(Some(name));
            }
        }
        Ok(None)
    }

    /// The same protection check in bulk, without returning the users to the audit.
    pub(crate) fn protected_models(&self, configured: &[String]) -> KernelDbResult<HashSet<(BackendId, String)>> {
        let sql = format!(
            "WITH model_uses(principal_id, backend_id, model) AS (
                SELECT principal_id, backend_id, model FROM character_models
                UNION
                SELECT principal_id, backend_id, model FROM character_slots
                UNION
                SELECT ctx.performer, s.backend_id, s.model FROM context_slots s
                JOIN contexts ctx ON ctx.context_id = s.context_id
                WHERE {LIVE_CONTEXT}
             )
             SELECT u.backend_id, u.model, c.name, {DB_JUDGE}
             FROM model_uses u JOIN characters c ON c.principal_id = u.principal_id
             WHERE {LIVE_CHARACTER}",
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        let configured: HashSet<&str> = configured.iter().map(String::as_str).collect();
        let mut models = HashSet::new();
        while let Some(row) = rows.next()? {
            let name: String = row.get(2)?;
            if row.get::<_, bool>(3)? || configured.contains(name.as_str()) {
                models.insert((read_backend_id(row, 0)?, row.get(1)?));
            }
        }
        Ok(models)
    }

    /// Insert or replace one backend's per-model metadata row.
    pub fn set_backend_model(&self, row: &BackendModelRow) -> KernelDbResult<()> {
        if row.model_id.trim().is_empty() {
            return Err(KernelDbError::Validation(
                "model id must not be empty".to_string(),
            ));
        }
        if let Some(w) = row.context_window
            && w <= 0
        {
            return Err(KernelDbError::Validation(format!(
                "context_window must be a positive integer (got {w}) — 0 is a typo, \
                 and a zero denominator makes every usage gauge garbage"
            )));
        }
        let t = &row.tunables;
        validate_tunables(t.max_tokens, t.temperature, t.top_p, t.thinking_budget, t.thinking_style.as_deref())?;
        match &row.embedding_profile {
            Some(profile) => {
                profile.parse::<kaijutsu_index::EmbeddingProfile>().map_err(KernelDbError::Validation)?;
                if self.is_embedding_model(row.backend_id, &row.model_id)? {
                    let kind = self.get_backend(row.backend_id)?.map(|b| b.kind).unwrap_or_default();
                    if let Some(why) = embedding_refusal(&kind, profile) {
                        return Err(KernelDbError::Validation(format!(
                            "model '{}' is the embedding model: {why}; \
                             change the embedding model with `kj embedding set` first",
                            row.model_id
                        )));
                    }
                }
            }
            None if self.is_embedding_model(row.backend_id, &row.model_id)? => {
                return Err(KernelDbError::Validation(format!(
                    "model '{}' is the embedding model, so it keeps its embedding profile; \
                     change the embedding model with `kj embedding set` first",
                    row.model_id
                )));
            }
            None => {}
        }
        self.conn.execute(
            "INSERT INTO backend_models (backend_id, model_id, context_window, extra,
                 max_tokens, temperature, top_p, effort, thinking_budget, thinking_style, embedding_profile)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(backend_id, model_id) DO UPDATE SET
                 context_window = excluded.context_window,
                 extra = excluded.extra,
                 max_tokens = excluded.max_tokens,
                 temperature = excluded.temperature,
                 top_p = excluded.top_p,
                 effort = excluded.effort,
                 thinking_budget = excluded.thinking_budget,
                 thinking_style = excluded.thinking_style,
                 embedding_profile = excluded.embedding_profile",
            params![
                blob_param(row.backend_id.as_bytes()),
                row.model_id,
                row.context_window,
                row.extra,
                t.max_tokens,
                t.temperature,
                t.top_p,
                t.effort,
                t.thinking_budget,
                t.thinking_style,
                row.embedding_profile,
            ],
        )?;
        Ok(())
    }

    /// The embedding profile of one model row, `None` when the row is absent
    /// or has none.
    fn embedding_profile(&self, backend_id: BackendId, model_id: &str) -> KernelDbResult<Option<String>> {
        Ok(self.conn.query_row(
            "SELECT embedding_profile FROM backend_models WHERE backend_id = ?1 AND model_id = ?2",
            params![blob_param(backend_id.as_bytes()), model_id], |r| r.get::<_, Option<String>>(0),
        ).optional()?.flatten())
    }

    /// Whether `(backend_id, model_id)` is the model `embedding_config` names.
    fn is_embedding_model(&self, backend_id: BackendId, model_id: &str) -> KernelDbResult<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM embedding_config WHERE backend_id = ?1 AND model = ?2)",
            params![blob_param(backend_id.as_bytes()), model_id], |r| r.get(0),
        )?)
    }

    /// Remove one backend's per-model metadata row. Returns whether a row went.
    /// Refused while the row is the embedding model.
    pub fn delete_backend_model(
        &self,
        backend_id: BackendId,
        model_id: &str,
    ) -> KernelDbResult<bool> {
        if self.is_embedding_model(backend_id, model_id)? {
            return Err(KernelDbError::Validation(format!(
                "model '{model_id}' is the embedding model; change it with `kj embedding set` first"
            )));
        }
        let n = self.conn.execute(
            "DELETE FROM backend_models WHERE backend_id = ?1 AND model_id = ?2",
            params![blob_param(backend_id.as_bytes()), model_id],
        )?;
        Ok(n > 0)
    }

    /// One backend's per-model metadata rows, ordered by model id.
    pub fn list_backend_models(
        &self,
        backend_id: BackendId,
    ) -> KernelDbResult<Vec<BackendModelRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT model_id, context_window, extra, max_tokens, temperature, top_p,
                    effort, thinking_budget, thinking_style, embedding_profile
             FROM backend_models WHERE backend_id = ?1 ORDER BY model_id",
        )?;
        let rows = stmt.query_map(params![blob_param(backend_id.as_bytes())], |row| {
            Ok(BackendModelRow {
                backend_id,
                model_id: row.get(0)?,
                context_window: row.get(1)?,
                extra: row.get(2)?,
                tunables: ModelTunablesRow {
                    max_tokens: row.get(3)?,
                    temperature: row.get(4)?,
                    top_p: row.get(5)?,
                    effort: row.get(6)?,
                    thinking_budget: row.get(7)?,
                    thinking_style: row.get(8)?,
                },
                embedding_profile: row.get(9)?,
            })
        })?;
        Ok(rows.collect::<SqliteResult<Vec<_>>>()?)
    }

    /// Insert or replace a `--model` alias.
    pub fn set_model_alias(&self, row: &ModelAliasRow) -> KernelDbResult<()> {
        if row.alias.trim().is_empty() {
            return Err(KernelDbError::Validation("alias must not be empty".into()));
        }
        if row.model.trim().is_empty() {
            return Err(KernelDbError::Validation("model must not be empty".into()));
        }
        self.conn.execute(
            "INSERT INTO model_aliases (alias, backend_id, model) VALUES (?1, ?2, ?3)
             ON CONFLICT(alias) DO UPDATE SET
                 backend_id = excluded.backend_id,
                 model = excluded.model",
            params![
                row.alias,
                blob_param(row.backend_id.as_bytes()),
                row.model
            ],
        )?;
        Ok(())
    }

    /// Remove an alias. Returns whether a row went.
    pub fn delete_model_alias(&self, alias: &str) -> KernelDbResult<bool> {
        let n = self
            .conn
            .execute("DELETE FROM model_aliases WHERE alias = ?1", params![alias])?;
        Ok(n > 0)
    }

    /// Every alias, ordered by name.
    pub fn list_model_aliases(&self) -> KernelDbResult<Vec<ModelAliasRow>> {
        let mut stmt = self
            .conn
            .prepare("SELECT alias, backend_id, model FROM model_aliases ORDER BY alias")?;
        let rows = stmt.query_map([], |row| {
            Ok(ModelAliasRow {
                alias: row.get(0)?,
                backend_id: read_backend_id(row, 1)?,
                model: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<SqliteResult<Vec<_>>>()?)
    }

    /// The singleton embedding row, or `None` when never set.
    pub fn get_embedding_config(&self) -> KernelDbResult<Option<EmbeddingConfigRow>> {
        Ok(self.conn.query_row(
            "SELECT enabled, backend_id, model, dimensions, timeout_ms, max_in_flight, max_context_bytes
             FROM embedding_config WHERE id = 1",
            [], |row| Ok(EmbeddingConfigRow {
                enabled: row.get::<_, i64>(0)? != 0, backend_id: read_backend_id(row, 1)?, model: row.get(2)?,
                dimensions: row.get(3)?,
                timeout_ms: row.get(4)?, max_in_flight: row.get(5)?, max_context_bytes: row.get(6)?,
            }),
        ).optional()?)
    }

    /// Replace the singleton embedding service configuration. The model must
    /// be a `backend_models` row with an embedding profile.
    pub fn set_embedding_config(&self, row: &EmbeddingConfigRow) -> KernelDbResult<()> {
        if row.model.trim().is_empty() {
            return Err(KernelDbError::Validation("the embedding model must be nonempty".into()));
        }
        if row.dimensions <= 0 || row.timeout_ms <= 0 || row.max_in_flight <= 0 || row.max_context_bytes <= 0 {
            return Err(KernelDbError::Validation("embedding dimensions, timeout_ms, max_in_flight and max_context_bytes must be positive".into()));
        }
        let backend = self.get_backend(row.backend_id)?
            .ok_or_else(|| KernelDbError::NotFound("the embedding backend".into()))?;
        let Some(profile) = self.embedding_profile(row.backend_id, &row.model)? else {
            return Err(KernelDbError::Validation(format!(
                "{}/{} has no embedding profile, so the index cannot prompt it; record one with \
                 `kj backend model set '{}' '{}' --embedding-profile '<plain|qwen3|embeddinggemma>'`",
                backend.name, row.model, backend.name, row.model
            )));
        };
        if let Some(why) = embedding_refusal(&backend.kind, &profile) {
            return Err(KernelDbError::Validation(format!("{}/{}: {why}", backend.name, row.model)));
        }
        self.conn.execute(
            "INSERT INTO embedding_config (id, enabled, backend_id, model, dimensions, timeout_ms, max_in_flight, max_context_bytes)
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET enabled = excluded.enabled, backend_id = excluded.backend_id,
                 model = excluded.model, dimensions = excluded.dimensions,
                 timeout_ms = excluded.timeout_ms, max_in_flight = excluded.max_in_flight,
                 max_context_bytes = excluded.max_context_bytes",
            params![row.enabled as i64, blob_param(row.backend_id.as_bytes()), row.model, row.dimensions,
                row.timeout_ms, row.max_in_flight, row.max_context_bytes],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
