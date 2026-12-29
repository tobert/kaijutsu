//! Agent sessions: which context mirrors an external agent session.

use super::*;
use kaijutsu_types::{BlockId, SourcePos};

/// One row of `agent_sessions`. `subagent_id` is empty for the top-level
/// session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSessionRow {
    pub agent: String,
    pub session_id: String,
    pub subagent_id: String,
    pub subagent_type: Option<String>,
    pub context_id: ContextId,
    pub created_at: i64,
}

impl AgentSessionRow {
    pub fn is_top_level(&self) -> bool {
        self.subagent_id.is_empty()
    }
}

const COLUMNS: &str = "agent, session_id, subagent_id, subagent_type, context_id, created_at";

fn read_row(r: &rusqlite::Row<'_>) -> SqliteResult<AgentSessionRow> {
    Ok(AgentSessionRow {
        agent: r.get(0)?,
        session_id: r.get(1)?,
        subagent_id: r.get(2)?,
        subagent_type: r.get(3)?,
        context_id: read_context_id(r, 4)?,
        created_at: r.get(5)?,
    })
}

impl KernelDb {
    /// The binding for one session or subagent (`subagent_id` empty for the
    /// session itself).
    pub fn get_agent_session(&self, agent: &str, session_id: &str, subagent_id: &str) -> KernelDbResult<Option<AgentSessionRow>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM agent_sessions WHERE agent = ?1 AND session_id = ?2 AND subagent_id = ?3"),
                params![agent, session_id, subagent_id],
                read_row,
            )
            .optional()?)
    }

    /// The binding that holds `context`, if it mirrors an agent session.
    pub fn agent_session_of_context(&self, context: ContextId) -> KernelDbResult<Option<AgentSessionRow>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM agent_sessions WHERE context_id = ?1"),
                params![blob_param(context.as_bytes())],
                read_row,
            )
            .optional()?)
    }

    /// Bind a session to `row.context_id`, repointing the key's existing
    /// binding when there is one. A context already bound to another key
    /// refuses (the column is unique).
    pub fn upsert_agent_session(&self, row: &AgentSessionRow) -> KernelDbResult<()> {
        self.conn.execute(
            "INSERT INTO agent_sessions (agent, session_id, subagent_id, subagent_type, context_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (agent, session_id, subagent_id) DO UPDATE SET
                 subagent_type = excluded.subagent_type,
                 context_id = excluded.context_id,
                 created_at = excluded.created_at",
            params![
                row.agent,
                row.session_id,
                row.subagent_id,
                row.subagent_type,
                blob_param(row.context_id.as_bytes()),
                row.created_at,
            ],
        )?;
        Ok(())
    }

    /// The block `context` mirrored from log position `at`, if it has one.
    pub fn mirrored_block(&self, context: ContextId, at: SourcePos) -> KernelDbResult<Option<BlockId>> {
        let key: Option<String> = self
            .conn
            .query_row(
                "SELECT block_key FROM mirrored_blocks WHERE context_id = ?1 AND step = ?2 AND part = ?3",
                params![blob_param(context.as_bytes()), at.step as i64, at.part],
                |r| r.get(0),
            )
            .optional()?;
        key.map(|key| {
            BlockId::from_key(&key)
                .ok_or_else(|| KernelDbError::Validation(format!("mirrored_blocks holds a bad block key '{key}'")))
        })
        .transpose()
    }

    /// Record that `block` mirrors log position `at`. The caller's transaction
    /// also inserts the block.
    pub fn record_mirrored_block(&self, context: ContextId, at: SourcePos, block: &BlockId) -> KernelDbResult<()> {
        self.conn.execute(
            "INSERT INTO mirrored_blocks (context_id, step, part, block_key) VALUES (?1, ?2, ?3, ?4)",
            params![blob_param(context.as_bytes()), at.step as i64, at.part, block.to_key()],
        )?;
        Ok(())
    }

    /// The newest log position `context` has mirrored.
    pub fn mirror_cursor(&self, context: ContextId) -> KernelDbResult<Option<SourcePos>> {
        Ok(self
            .conn
            .query_row(
                "SELECT step, part FROM mirrored_blocks WHERE context_id = ?1 ORDER BY step DESC, part DESC LIMIT 1",
                params![blob_param(context.as_bytes())],
                |r| Ok(SourcePos { step: r.get::<_, i64>(0)? as u64, part: r.get(1)? }),
            )
            .optional()?)
    }

    /// Bindings, oldest first, of one agent or of all. A session's row
    /// precedes its subagents' (`subagent_id` is empty).
    pub fn list_agent_sessions(&self, agent: Option<&str>) -> KernelDbResult<Vec<AgentSessionRow>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM agent_sessions WHERE ?1 IS NULL OR agent = ?1
             ORDER BY created_at, agent, session_id, subagent_id"
        ))?;
        let rows = stmt.query_map(params![agent], read_row)?;
        Ok(rows.collect::<SqliteResult<_>>()?)
    }

    /// Default per-`(enrolled_principal, owner_id)` capacity of `agent_session_lru`.
    pub const AGENT_SESSION_LRU_CAP: usize = 256;

    /// Record or refresh `(enrolled_principal, owner_id, agent, session_key) -> context_id`
    /// in `agent_session_lru`, pruning least-recently-used rows beyond `cap`
    /// for that `(enrolled_principal, owner_id)` pair. Returns the pruned
    /// `context_id`s in eviction order.
    pub fn upsert_agent_session_lru(
        &self,
        enrolled_principal: PrincipalId,
        owner_id: PrincipalId,
        agent: &str,
        session_key: &str,
        context_id: ContextId,
        now_ms: i64,
        cap: usize,
    ) -> KernelDbResult<Vec<ContextId>> {
        self.conn.execute(
            "INSERT INTO agent_session_lru (enrolled_principal, owner_id, agent, session_key, context_id, created_at, last_used_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT (enrolled_principal, owner_id, agent, session_key) DO UPDATE SET
                 context_id = excluded.context_id,
                 last_used_at = excluded.last_used_at",
            params![
                blob_param(enrolled_principal.as_bytes()),
                blob_param(owner_id.as_bytes()),
                agent,
                session_key,
                blob_param(context_id.as_bytes()),
                now_ms,
            ],
        )?;
        let cap = cap.max(1) as i64;
        let overflow: Vec<(String, String, ContextId)> = {
            let mut stmt = self.conn.prepare(
                "SELECT agent, session_key, context_id FROM agent_session_lru
                 WHERE enrolled_principal = ?1 AND owner_id = ?2
                 ORDER BY last_used_at DESC, rowid DESC
                 LIMIT -1 OFFSET ?3",
            )?;
            let rows = stmt.query_map(
                params![blob_param(enrolled_principal.as_bytes()), blob_param(owner_id.as_bytes()), cap],
                |r| Ok((r.get(0)?, r.get(1)?, read_context_id(r, 2)?)),
            )?;
            rows.collect::<SqliteResult<_>>()?
        };
        let mut evicted = Vec::with_capacity(overflow.len());
        for (ev_agent, ev_key, ev_ctx) in overflow {
            self.conn.execute(
                "DELETE FROM agent_session_lru WHERE enrolled_principal = ?1 AND owner_id = ?2 AND agent = ?3 AND session_key = ?4",
                params![blob_param(enrolled_principal.as_bytes()), blob_param(owner_id.as_bytes()), ev_agent, ev_key],
            )?;
            evicted.push(ev_ctx);
        }
        Ok(evicted)
    }

    /// Look up the reserved `context_id` for `(enrolled_principal, owner_id, agent, session_key)`.
    pub fn get_agent_session_lru(
        &self,
        enrolled_principal: PrincipalId,
        owner_id: PrincipalId,
        agent: &str,
        session_key: &str,
    ) -> KernelDbResult<Option<ContextId>> {
        Ok(self.conn.query_row(
            "SELECT context_id FROM agent_session_lru
             WHERE enrolled_principal = ?1 AND owner_id = ?2 AND agent = ?3 AND session_key = ?4",
            params![blob_param(enrolled_principal.as_bytes()), blob_param(owner_id.as_bytes()), agent, session_key],
            |r| read_context_id(r, 0),
        ).optional()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> (KernelDb, WorkspaceId) {
        let db = KernelDb::temporary().unwrap();
        let ws = setup_test_db(&db);
        (db, ws)
    }

    fn bound(db: &KernelDb, ws: WorkspaceId, agent: &str, session: &str, subagent: &str) -> AgentSessionRow {
        let ctx = make_context_row(Some(&format!("{agent}-{session}-{subagent}")));
        insert_context_with_doc(db, &ctx, ws);
        let row = AgentSessionRow {
            agent: agent.into(),
            session_id: session.into(),
            subagent_id: subagent.into(),
            subagent_type: (!subagent.is_empty()).then(|| "explore".to_string()),
            context_id: ctx.context_id,
            created_at: 5,
        };
        db.upsert_agent_session(&row).unwrap();
        row
    }

    #[test]
    fn a_binding_reads_back_by_key_and_by_context() {
        let (db, ws) = db();
        let top = bound(&db, ws, "claude-code", "s1", "");
        let child = bound(&db, ws, "claude-code", "s1", "a1");
        assert_eq!(db.get_agent_session("claude-code", "s1", "").unwrap(), Some(top.clone()));
        assert_eq!(db.agent_session_of_context(child.context_id).unwrap(), Some(child.clone()));
        assert_eq!(db.get_agent_session("claude-code", "s2", "").unwrap(), None);
        assert_eq!(db.list_agent_sessions(Some("codex")).unwrap(), vec![]);
        assert_eq!(db.list_agent_sessions(None).unwrap(), vec![top, child]);
    }

    /// Repointing replaces the key's context; the old context is unbound.
    #[test]
    fn upsert_repoints_a_key_and_frees_the_old_context() {
        let (db, ws) = db();
        let first = bound(&db, ws, "claude-code", "s1", "");
        let fresh = make_context_row(Some("fresh"));
        insert_context_with_doc(&db, &fresh, ws);
        db.upsert_agent_session(&AgentSessionRow { context_id: fresh.context_id, created_at: 9, ..first.clone() }).unwrap();
        assert_eq!(db.get_agent_session("claude-code", "s1", "").unwrap().unwrap().context_id, fresh.context_id);
        assert_eq!(db.agent_session_of_context(first.context_id).unwrap(), None);
        assert_eq!(db.list_agent_sessions(None).unwrap().len(), 1);
    }

    #[test]
    fn a_context_binds_to_one_key_only() {
        let (db, ws) = db();
        let first = bound(&db, ws, "claude-code", "s1", "");
        let err = db.upsert_agent_session(&AgentSessionRow { session_id: "s2".into(), ..first }).unwrap_err();
        assert!(err.to_string().to_lowercase().contains("unique"), "{err}");
    }

    #[test]
    fn agent_session_lru_evicts_least_recently_used_per_owner_and_agent() {
        let (db, ws) = db();
        let agent_p = PrincipalId::new();
        let owner = PrincipalId::new();
        let c1 = make_context_row(Some("lru-1"));
        let c2 = make_context_row(Some("lru-2"));
        let c3 = make_context_row(Some("lru-3"));
        insert_context_with_doc(&db, &c1, ws);
        insert_context_with_doc(&db, &c2, ws);
        insert_context_with_doc(&db, &c3, ws);

        assert!(db.upsert_agent_session_lru(agent_p, owner, "claude-code", "k1", c1.context_id, 10, 2).unwrap().is_empty());
        assert!(db.upsert_agent_session_lru(agent_p, owner, "claude-code", "k2", c2.context_id, 20, 2).unwrap().is_empty());
        // Touch k1 so k2 becomes least recently used.
        assert!(db.upsert_agent_session_lru(agent_p, owner, "claude-code", "k1", c1.context_id, 30, 2).unwrap().is_empty());
        let evicted = db.upsert_agent_session_lru(agent_p, owner, "claude-code", "k3", c3.context_id, 40, 2).unwrap();
        assert_eq!(evicted, vec![c2.context_id]);
        assert_eq!(db.get_agent_session_lru(agent_p, owner, "claude-code", "k1").unwrap(), Some(c1.context_id));
        assert_eq!(db.get_agent_session_lru(agent_p, owner, "claude-code", "k2").unwrap(), None);
        assert_eq!(db.get_agent_session_lru(agent_p, owner, "claude-code", "k3").unwrap(), Some(c3.context_id));
    }
}
