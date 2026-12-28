//! Mirrors ACP `SessionNotification` updates into Kaijutsu context blocks.
//!
//! All authored blocks use `PrincipalId::for_agent_session(&session_id)` so
//! attribution survives sidecar restarts. Duplicate `kaijutsu` MCP `shell`
//! tool calls are suppressed because `kaijutsu-mcp` already authors them in
//! the same context.

use std::collections::{HashMap, HashSet};

use agent_client_protocol::v1::schema::{
    ContentBlock, Meta, ToolCall, ToolCallContent, ToolCallId, ToolCallStatus, ToolCallUpdate,
};
use anyhow::Result;
use kaijutsu_client::ActorHandle;
use kaijutsu_client::rpc::AuthorBlock;
use kaijutsu_types::{BlockId, BlockKind, ContextId, PrincipalId, Role, Status, ToolKind};
use serde_json::{Value, json};

/// True when `tool_call` is a duplicate of `kaijutsu-mcp`'s `shell` tool,
/// which already authors its own `ToolCall`/`ToolResult` pair in the context.
pub fn is_suppressed_kaijutsu_shell(
    name: Option<&str>,
    title: Option<&str>,
    raw_input: Option<&Value>,
    meta: Option<&Meta>,
) -> bool {
    const EXACT_NAMES: &[&str] = &["mcp__kaijutsu__shell", "kaijutsu:shell", "kaijutsu/shell"];

    let matches_prefixed = |s: &str| {
        let trimmed = s.trim();
        EXACT_NAMES.iter().any(|pat| {
            trimmed == *pat
                || trimmed
                    .strip_prefix(pat)
                    .is_some_and(|rest| rest.starts_with(char::is_whitespace) || rest.starts_with(':'))
        })
    };

    if let Some(name) = name {
        if EXACT_NAMES.contains(&name) {
            return true;
        }
        if name == "shell" && meta_names_kaijutsu_server(meta) {
            return true;
        }
    }
    if let Some(title) = title {
        if matches_prefixed(title) {
            return true;
        }
        let first_word = title.split_whitespace().next().unwrap_or("");
        if first_word == "shell" && meta_names_kaijutsu_server(meta) {
            return true;
        }
    }
    if is_lazy_mcp_wrapper_name(name, title) && raw_input_targets_kaijutsu_shell(raw_input) {
        return true;
    }
    false
}

fn is_lazy_mcp_wrapper_name(name: Option<&str>, title: Option<&str>) -> bool {
    name == Some("call_mcp_tool")
        || (name.is_none()
            && title.is_some_and(|t| {
                let first = t.split_whitespace().next().unwrap_or("");
                first == "call_mcp_tool" || first == "call_mcp_tool:"
            }))
}

fn raw_input_targets_kaijutsu_shell(raw_input: Option<&Value>) -> bool {
    let Some(obj) = raw_input.and_then(Value::as_object) else {
        return false;
    };
    let is_kj = ["ServerName", "serverName", "server_name", "server"]
        .iter()
        .any(|key| obj.get(*key).and_then(Value::as_str) == Some("kaijutsu"));
    let is_shell = ["ToolName", "toolName", "tool_name", "tool"]
        .iter()
        .any(|key| obj.get(*key).and_then(Value::as_str) == Some("shell"));
    is_kj && is_shell
}

fn meta_names_kaijutsu_server(meta: Option<&Meta>) -> bool {
    let Some(meta) = meta else {
        return false;
    };
    let is_kj = |val: Option<&Value>| val.and_then(Value::as_str) == Some("kaijutsu");
    if ["server", "serverName", "server_name", "mcpServer", "mcp_server"]
        .iter()
        .any(|key| is_kj(meta.get(*key)))
    {
        return true;
    }
    if let Some(mcp) = meta.get("mcp").and_then(Value::as_object)
        && ["server", "serverName", "server_name"]
            .iter()
            .any(|key| is_kj(mcp.get(*key)))
    {
        return true;
    }
    false
}

fn map_tool_kind(kind: agent_client_protocol::v1::schema::ToolKind) -> ToolKind {
    match kind {
        agent_client_protocol::v1::schema::ToolKind::Execute => ToolKind::Shell,
        _ => ToolKind::Mcp,
    }
}

fn render_tool_call_output(content: Option<&[ToolCallContent]>, raw_output: Option<&Value>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(items) = content {
        for item in items {
            match item {
                ToolCallContent::Content(c) => {
                    if let ContentBlock::Text(text) = &c.content {
                        parts.push(text.text.clone());
                    } else {
                        parts.push(crate::prompt_text(std::slice::from_ref(&c.content)));
                    }
                }
                ToolCallContent::Diff(diff) => {
                    parts.push(format!("diff: {}", diff.path.display()));
                }
                ToolCallContent::Terminal(term) => {
                    parts.push(format!("[terminal {}]", term.terminal_id.0));
                }
                _ => {}
            }
        }
    }
    if parts.is_empty()
        && let Some(raw) = raw_output
    {
        if let Some(s) = raw.as_str() {
            parts.push(s.to_string());
        } else if let Ok(s) = serde_json::to_string_pretty(raw) {
            parts.push(s);
        }
    }
    parts.join("\n")
}

/// Active buffered mirroring state for a single turn.
#[derive(Debug)]
pub struct TurnMirror {
    context_id: ContextId,
    principal: PrincipalId,
    thought_buf: String,
    text_buf: String,
    last_output_block: Option<BlockId>,
    /// Authored external tool call IDs mapped to their Kaijutsu block IDs.
    open_tools: HashMap<String, (BlockId, ToolKind)>,
    /// Lazy MCP wrapper calls waiting for `raw_input` so we can suppress
    /// `call_mcp_tool(kaijutsu, shell)` before authoring its initial block.
    pending_lazy: HashMap<String, ToolCall>,
    /// ACP tool call IDs skipped as duplicates of `kaijutsu-mcp`'s `shell`.
    suppressed_tools: HashSet<String>,
}

impl TurnMirror {
    pub fn new(context_id: ContextId, principal: PrincipalId) -> Self {
        Self {
            context_id,
            principal,
            thought_buf: String::new(),
            text_buf: String::new(),
            last_output_block: None,
            open_tools: HashMap::new(),
            pending_lazy: HashMap::new(),
            suppressed_tools: HashSet::new(),
        }
    }

    pub fn last_output_block(&self) -> Option<BlockId> {
        self.last_output_block
    }

    pub fn reset_for_turn(&mut self) {
        self.thought_buf.clear();
        self.text_buf.clear();
        self.last_output_block = None;
        self.open_tools.clear();
        self.pending_lazy.clear();
        self.suppressed_tools.clear();
    }

    pub fn push_thought(&mut self, text: &str) {
        self.thought_buf.push_str(text);
    }

    pub async fn push_message(&mut self, actor: &ActorHandle, text: &str) -> Result<()> {
        if !self.thought_buf.is_empty() {
            self.flush_thought(actor).await?;
        }
        self.text_buf.push_str(text);
        Ok(())
    }

    pub async fn on_tool_call(&mut self, actor: &ActorHandle, call: &ToolCall) -> Result<()> {
        let id = call.tool_call_id.0.to_string();
        if is_suppressed_kaijutsu_shell(
            call.name.as_deref(),
            Some(&call.title),
            call.raw_input.as_ref(),
            call.meta.as_ref(),
        ) {
            tracing::debug!(tool_call_id = %id, title = %call.title, "suppressing duplicate kaijutsu MCP shell block");
            self.suppressed_tools.insert(id);
            return Ok(());
        }
        if is_lazy_mcp_wrapper_name(call.name.as_deref(), Some(&call.title))
            && call.raw_input.is_none()
            && !matches!(call.status, ToolCallStatus::Completed | ToolCallStatus::Failed)
        {
            self.pending_lazy.insert(id, call.clone());
            return Ok(());
        }
        self.flush_thought(actor).await?;
        self.flush_text(actor).await?;

        let tool_name = call.name.clone().unwrap_or_else(|| call.title.clone());
        let tool_input = call.raw_input.clone().unwrap_or_else(|| json!({ "title": call.title }));
        let kind = map_tool_kind(call.kind);
        let block_id = actor
            .author_block(AuthorBlock::tool_call(
                self.context_id,
                self.principal,
                tool_name,
                tool_input,
                Some(kind),
            ))
            .await?;
        self.open_tools.insert(id.clone(), (block_id, kind));

        if matches!(call.status, ToolCallStatus::Completed | ToolCallStatus::Failed) {
            let is_error = matches!(call.status, ToolCallStatus::Failed);
            let output = render_tool_call_output(Some(&call.content), call.raw_output.as_ref());
            self.finish_tool(actor, &id, output, is_error).await?;
        }
        Ok(())
    }

    pub async fn on_tool_call_update(
        &mut self,
        actor: &ActorHandle,
        update: &ToolCallUpdate,
    ) -> Result<()> {
        let id = update.tool_call_id.0.to_string();
        if self.suppressed_tools.contains(&id) {
            return Ok(());
        }
        if is_suppressed_kaijutsu_shell(
            update.fields.name.as_deref(),
            update.fields.title.as_deref(),
            update.fields.raw_input.as_ref(),
            update.meta.as_ref(),
        ) {
            self.pending_lazy.remove(&id);
            self.suppressed_tools.insert(id);
            return Ok(());
        }
        if let Some(pending) = self.pending_lazy.get(&id) {
            if raw_input_targets_kaijutsu_shell(update.fields.raw_input.as_ref()) {
                self.pending_lazy.remove(&id);
                self.suppressed_tools.insert(id);
                return Ok(());
            }
            if update.fields.raw_input.is_none()
                && !matches!(
                    update.fields.status,
                    Some(ToolCallStatus::Completed | ToolCallStatus::Failed)
                )
            {
                return Ok(());
            }
            let mut deferred = pending.clone();
            self.pending_lazy.remove(&id);
            if let Some(raw_input) = &update.fields.raw_input {
                deferred.raw_input = Some(raw_input.clone());
            }
            self.flush_thought(actor).await?;
            self.flush_text(actor).await?;
            let tool_name = deferred.name.clone().unwrap_or_else(|| deferred.title.clone());
            let tool_input = deferred.raw_input.clone().unwrap_or_else(|| json!({ "title": deferred.title }));
            let kind = update.fields.kind.or(Some(deferred.kind)).map(map_tool_kind).unwrap_or(ToolKind::Mcp);
            let block_id = actor
                .author_block(AuthorBlock::tool_call(
                    self.context_id,
                    self.principal,
                    tool_name,
                    tool_input,
                    Some(kind),
                ))
                .await?;
            self.open_tools.insert(id.clone(), (block_id, kind));
        }

        if !self.open_tools.contains_key(&id)
            && (update.fields.title.is_some() || update.fields.name.is_some())
        {
            self.flush_thought(actor).await?;
            self.flush_text(actor).await?;
            let title = update.fields.title.clone().unwrap_or_else(|| id.clone());
            let tool_name = update.fields.name.clone().unwrap_or_else(|| title.clone());
            let tool_input = update.fields.raw_input.clone().unwrap_or_else(|| json!({ "title": title }));
            let kind = update.fields.kind.map(map_tool_kind).unwrap_or(ToolKind::Mcp);
            let block_id = actor
                .author_block(AuthorBlock::tool_call(
                    self.context_id,
                    self.principal,
                    tool_name,
                    tool_input,
                    Some(kind),
                ))
                .await?;
            self.open_tools.insert(id.clone(), (block_id, kind));
        }

        let Some(status) = update.fields.status else {
            return Ok(());
        };
        if matches!(status, ToolCallStatus::Completed | ToolCallStatus::Failed) {
            let is_error = matches!(status, ToolCallStatus::Failed);
            let output = render_tool_call_output(
                update.fields.content.as_deref(),
                update.fields.raw_output.as_ref(),
            );
            self.finish_tool(actor, &id, output, is_error).await?;
        }
        Ok(())
    }

    async fn finish_tool(
        &mut self,
        actor: &ActorHandle,
        id: &str,
        output: String,
        is_error: bool,
    ) -> Result<()> {
        let Some((call_id, kind)) = self.open_tools.remove(id) else {
            return Ok(());
        };
        actor
            .author_block(AuthorBlock::tool_result(
                self.context_id,
                self.principal,
                call_id,
                output,
                is_error,
                Some(kind),
            ))
            .await?;
        actor
            .complete_block(
                self.context_id,
                call_id,
                if is_error { Status::Error } else { Status::Done },
                is_error,
                None,
            )
            .await?;
        Ok(())
    }

    pub async fn flush_thought(&mut self, actor: &ActorHandle) -> Result<()> {
        if self.thought_buf.is_empty() {
            return Ok(());
        }
        let content = std::mem::take(&mut self.thought_buf);
        actor
            .author_block(AuthorBlock {
                context_id: self.context_id,
                principal_id: self.principal,
                role: Role::Model,
                kind: BlockKind::Thinking,
                status: Status::Done,
                content,
                content_type: None,
                parent_id: None,
                after_id: None,
                tool_name: None,
                tool_input: None,
                tool_kind: None,
            })
            .await?;
        Ok(())
    }

    pub async fn flush_text(&mut self, actor: &ActorHandle) -> Result<()> {
        if self.text_buf.is_empty() {
            return Ok(());
        }
        let content = std::mem::take(&mut self.text_buf);
        let id = actor
            .author_block(AuthorBlock::text(
                self.context_id,
                self.principal,
                Role::Model,
                content,
            ))
            .await?;
        self.last_output_block = Some(id);
        Ok(())
    }

    pub async fn flush_all(&mut self, actor: &ActorHandle, cancelled: bool) -> Result<()> {
        self.flush_thought(actor).await?;
        self.flush_text(actor).await?;
        let deferred: Vec<(String, ToolCall)> = self.pending_lazy.drain().collect();
        for (id, call) in deferred {
            let tool_name = call.name.clone().unwrap_or_else(|| call.title.clone());
            let tool_input = call.raw_input.clone().unwrap_or_else(|| json!({ "title": call.title }));
            let kind = map_tool_kind(call.kind);
            if let Ok(block_id) = actor
                .author_block(AuthorBlock::tool_call(
                    self.context_id,
                    self.principal,
                    tool_name,
                    tool_input,
                    Some(kind),
                ))
                .await
            {
                self.open_tools.insert(id, (block_id, kind));
            }
        }
        let pending: Vec<(String, BlockId)> = self
            .open_tools
            .drain()
            .map(|(id, (block_id, _))| (id, block_id))
            .collect();
        for (_id, block_id) in pending {
            let status = if cancelled { Status::Error } else { Status::Done };
            let _ = actor
                .complete_block(self.context_id, block_id, status, cancelled, None)
                .await;
        }
        Ok(())
    }

    /// Helper used by tests and diagnostics to check whether a tool call ID is suppressed.
    pub fn is_suppressed(&self, id: &ToolCallId) -> bool {
        self.suppressed_tools.contains(id.0.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppresses_kaijutsu_mcp_shell_variants_only() {
        assert!(is_suppressed_kaijutsu_shell(Some("mcp__kaijutsu__shell"), None, None, None));
        assert!(is_suppressed_kaijutsu_shell(Some("kaijutsu:shell"), None, None, None));
        assert!(is_suppressed_kaijutsu_shell(Some("kaijutsu/shell"), None, None, None));
        assert!(is_suppressed_kaijutsu_shell(None, Some("mcp__kaijutsu__shell status"), None, None));

        let kj_meta = json!({"server": "kaijutsu"}).as_object().cloned();
        assert!(is_suppressed_kaijutsu_shell(Some("shell"), None, None, kj_meta.as_ref()));

        let nested_meta = json!({"mcp": {"serverName": "kaijutsu"}}).as_object().cloned();
        assert!(is_suppressed_kaijutsu_shell(None, Some("shell ls"), None, nested_meta.as_ref()));

        let lazy_kj_shell = json!({
            "ServerName": "kaijutsu",
            "ToolName": "shell",
            "Arguments": {"command": "kj whoami"},
        });
        assert!(is_suppressed_kaijutsu_shell(
            Some("call_mcp_tool"),
            None,
            Some(&lazy_kj_shell),
            None
        ));
        assert!(is_suppressed_kaijutsu_shell(
            None,
            Some("call_mcp_tool: kaijutsu"),
            Some(&lazy_kj_shell),
            None
        ));

        let lazy_kj_other = json!({
            "ServerName": "kaijutsu",
            "ToolName": "list_kernel_tools",
            "Arguments": {},
        });
        assert!(!is_suppressed_kaijutsu_shell(
            Some("call_mcp_tool"),
            None,
            Some(&lazy_kj_other),
            None
        ));

        let lazy_other_server = json!({
            "ServerName": "kaibo",
            "ToolName": "oneshot",
            "Arguments": {},
        });
        assert!(!is_suppressed_kaijutsu_shell(
            Some("call_mcp_tool"),
            None,
            Some(&lazy_other_server),
            None
        ));

        assert!(!is_suppressed_kaijutsu_shell(Some("shell"), None, None, None));
        assert!(!is_suppressed_kaijutsu_shell(Some("bash"), Some("cargo test"), None, None));
        assert!(!is_suppressed_kaijutsu_shell(Some("mcp__other__shell"), None, None, None));
    }
}
