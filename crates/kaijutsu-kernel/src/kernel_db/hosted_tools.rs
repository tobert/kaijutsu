//! Hosted tools on a character's model and on a context's slot
//! (docs/hosted-tools.md). A character's tools are checked against its
//! backend when they are set and when its model moves; a context copies
//! them into its `model` slot when it is made, checking again, and a fork
//! copies its source's verbatim.

use super::*;
use crate::llm::stream::HostedToolSpec;

/// Read tools and their domain lists. `tools_sql` selects
/// `name, wire_type, max_uses`; `domains_sql` selects `name, domain, rule`
/// ordered by domain; both bind `key`.
fn load(conn: &Connection, tools_sql: &str, domains_sql: &str, key: &[&dyn rusqlite::ToSql]) -> KernelDbResult<Vec<HostedToolSpec>> {
    let mut stmt = conn.prepare(tools_sql)?;
    let mut tools: Vec<HostedToolSpec> = stmt
        .query_map(key, |r| {
            Ok(HostedToolSpec {
                name: r.get(0)?,
                wire_type: r.get(1)?,
                max_uses: r.get::<_, Option<u32>>(2)?,
                allowed_domains: Vec::new(),
                blocked_domains: Vec::new(),
            })
        })?
        .collect::<Result<_, _>>()?;
    let mut stmt = conn.prepare(domains_sql)?;
    let rows = stmt.query_map(key, |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?;
    for row in rows {
        let (name, domain, rule) = row?;
        let tool = tools
            .iter_mut()
            .find(|tool| tool.name == name)
            .ok_or_else(|| KernelDbError::Validation(format!("a domain rule names hosted tool {name}, which has no row")))?;
        match rule.as_str() {
            "allow" => tool.allowed_domains.push(domain),
            _ => tool.blocked_domains.push(domain),
        }
    }
    Ok(tools)
}

/// Refuse a tool whose own fields cannot go on a request.
fn validate(tool: &HostedToolSpec) -> KernelDbResult<()> {
    if tool.name.trim().is_empty() || tool.wire_type.trim().is_empty() {
        return Err(KernelDbError::Validation("a hosted tool needs a name and a wire type".into()));
    }
    if tool.max_uses == Some(0) {
        return Err(KernelDbError::Validation(format!("{}: max_uses must be at least 1", tool.name)));
    }
    if !tool.allowed_domains.is_empty() && !tool.blocked_domains.is_empty() {
        return Err(KernelDbError::Validation(format!(
            "{}: name allowed domains or blocked domains, not both; the provider refuses a tool with both",
            tool.name
        )));
    }
    Ok(())
}

impl KernelDb {
    /// The hosted tools of a character's model, by name.
    pub fn character_hosted_tools(&self, principal_id: PrincipalId) -> KernelDbResult<Vec<HostedToolSpec>> {
        load(
            &self.conn,
            "SELECT name, wire_type, max_uses FROM character_model_hosted_tools WHERE principal_id = ?1 ORDER BY name",
            "SELECT name, domain, rule FROM character_model_hosted_tool_domains WHERE principal_id = ?1 ORDER BY domain",
            &[&blob_param(principal_id.as_bytes())],
        )
    }

    /// The hosted tools of a context's slot for `role`, by name. Only a
    /// `model` slot has any.
    pub fn context_slot_hosted_tools(&self, context_id: ContextId, role: &str) -> KernelDbResult<Vec<HostedToolSpec>> {
        load(
            &self.conn,
            "SELECT name, wire_type, max_uses FROM context_slot_hosted_tools WHERE context_id = ?1 AND role = ?2 ORDER BY name",
            "SELECT name, domain, rule FROM context_slot_hosted_tool_domains WHERE context_id = ?1 AND role = ?2 ORDER BY domain",
            &[&blob_param(context_id.as_bytes()), &role],
        )
    }

    /// Give a character's model the hosted tool `tool`, replacing one of the
    /// same name. Refused unless the model's backend runs the tool with its
    /// wire type. Contexts already made keep their copy.
    pub fn set_character_hosted_tool(&self, principal_id: PrincipalId, tool: &HostedToolSpec) -> KernelDbResult<()> {
        validate(tool)?;
        let model = self.get_character_model(principal_id)?.ok_or_else(|| {
            KernelDbError::Validation(format!(
                "character {} has no model to offer a hosted tool; `kj character model set` gives it one",
                principal_id.short()
            ))
        })?;
        self.check_backend_runs(model.backend_id, std::slice::from_ref(tool))?;
        self.in_transaction(|db| {
            db.delete_character_hosted_tool(principal_id, &tool.name)?;
            let key = blob_param(principal_id.as_bytes());
            db.conn.execute(
                "INSERT INTO character_model_hosted_tools (principal_id, name, wire_type, max_uses) VALUES (?1, ?2, ?3, ?4)",
                params![key, tool.name, tool.wire_type, tool.max_uses],
            )?;
            for (rule, domains) in [("allow", &tool.allowed_domains), ("block", &tool.blocked_domains)] {
                for domain in domains {
                    db.conn.execute(
                        "INSERT INTO character_model_hosted_tool_domains (principal_id, name, domain, rule) VALUES (?1, ?2, ?3, ?4)",
                        params![key, tool.name, domain, rule],
                    )?;
                }
            }
            Ok(())
        })
    }

    /// Take the hosted tool `name` off a character's model. Returns whether
    /// it had one. Contexts already made keep their copy.
    pub fn remove_character_hosted_tool(&self, principal_id: PrincipalId, name: &str) -> KernelDbResult<bool> {
        self.in_transaction(|db| db.delete_character_hosted_tool(principal_id, name))
    }

    fn delete_character_hosted_tool(&self, principal_id: PrincipalId, name: &str) -> KernelDbResult<bool> {
        let key = blob_param(principal_id.as_bytes());
        self.conn.execute(
            "DELETE FROM character_model_hosted_tool_domains WHERE principal_id = ?1 AND name = ?2",
            params![key, name],
        )?;
        let removed = self.conn.execute(
            "DELETE FROM character_model_hosted_tools WHERE principal_id = ?1 AND name = ?2",
            params![key, name],
        )?;
        Ok(removed > 0)
    }

    /// Refuse unless the backend `backend_id` runs every one of `tools`.
    pub(super) fn check_backend_runs(&self, backend_id: BackendId, tools: &[HostedToolSpec]) -> KernelDbResult<()> {
        if tools.is_empty() {
            return Ok(());
        }
        let backend = self.get_backend(backend_id)?.ok_or_else(|| KernelDbError::NotFound(format!("backend {backend_id}")))?;
        let kind = crate::llm::BackendKind::parse(&backend.kind).map_err(KernelDbError::Validation)?;
        for tool in tools {
            crate::llm::hosted::check_offer(kind, &backend.name, tool).map_err(KernelDbError::Validation)?;
        }
        Ok(())
    }

    /// Copy a character's hosted tools into a new context's `model` slot,
    /// refusing a tool the slot's backend does not run.
    pub(super) fn copy_character_hosted_tools(&self, context_id: ContextId, principal_id: PrincipalId, backend_id: BackendId) -> KernelDbResult<()> {
        let tools = self.character_hosted_tools(principal_id)?;
        self.check_backend_runs(backend_id, &tools)?;
        let key = blob_param(context_id.as_bytes());
        for tool in &tools {
            self.conn.execute(
                "INSERT INTO context_slot_hosted_tools (context_id, role, name, wire_type, max_uses) VALUES (?1, 'model', ?2, ?3, ?4)",
                params![key, tool.name, tool.wire_type, tool.max_uses],
            )?;
            for (rule, domains) in [("allow", &tool.allowed_domains), ("block", &tool.blocked_domains)] {
                for domain in domains {
                    self.conn.execute(
                        "INSERT INTO context_slot_hosted_tool_domains (context_id, role, name, domain, rule) VALUES (?1, 'model', ?2, ?3, ?4)",
                        params![key, tool.name, domain, rule],
                    )?;
                }
            }
        }
        Ok(())
    }
}

/// Copy `source`'s slot hosted tools to `child` verbatim, as a fork copies
/// its slots.
pub(super) fn copy_slot_hosted_tools(conn: &Connection, source: ContextId, child: ContextId) -> KernelDbResult<()> {
    let (source, child) = (blob_param(source.as_bytes()), blob_param(child.as_bytes()));
    conn.execute(
        "INSERT INTO context_slot_hosted_tools (context_id, role, name, wire_type, max_uses)
         SELECT ?2, role, name, wire_type, max_uses FROM context_slot_hosted_tools WHERE context_id = ?1",
        params![source, child],
    )?;
    conn.execute(
        "INSERT INTO context_slot_hosted_tool_domains (context_id, role, name, domain, rule)
         SELECT ?2, role, name, domain, rule FROM context_slot_hosted_tool_domains WHERE context_id = ?1",
        params![source, child],
    )?;
    Ok(())
}
