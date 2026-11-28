//! Agent sessions: which context mirrors an external agent session.

use super::*;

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
}
