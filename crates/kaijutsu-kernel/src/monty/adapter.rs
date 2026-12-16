//! The typed `monty(python)` broker tool. It re-enters `builtin.shell`, so the
//! kaish builtin's own checks, the gate and the ledger run for both entry points.
use std::sync::Weak;

use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use super::{INSTANCE, guest};
use crate::mcp::{
    Broker, CallContext, InstanceId, KernelCallParams, KernelTool, KernelToolResult, McpError, McpResult,
    McpServerLike, ServerNotification, schema::tool_input_schema, servers::ShellServer,
};

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Input {
    /// Python subset source, 1 to 4096 UTF-8 bytes. The last expression is the result.
    pub python: String,
}

pub fn shell_request(arguments: Value) -> McpResult<KernelCallParams> {
    let Input { python } = serde_json::from_value(arguments).map_err(McpError::InvalidParams)?;
    if python.is_empty() || python.len() > guest::MAX_BYTES {
        return Err(McpError::Protocol("expected 1..4096 bytes of Python".into()));
    }
    Ok(KernelCallParams { instance: InstanceId::new(ShellServer::INSTANCE), tool: ShellServer::TOOL.into(),
        arguments: json!({"command":"monty", "stdin":python, "timeout_ms":2000}) })
}

pub struct Adapter {
    id: InstanceId,
    broker: Weak<Broker>,
    notices: broadcast::Sender<ServerNotification>,
}

impl Adapter {
    pub fn new(broker: Weak<Broker>) -> Self {
        Self { id: InstanceId::new(INSTANCE), broker, notices: broadcast::channel(1).0 }
    }
}

#[async_trait::async_trait]
impl McpServerLike for Adapter {
    fn instance_id(&self) -> &InstanceId { &self.id }
    fn notifications(&self) -> broadcast::Receiver<ServerNotification> { self.notices.subscribe() }
    async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
        Ok(vec![KernelTool { instance: self.id.clone(), name: "monty".into(),
            description: Some("Experimental Python computation. No host calls. Print is discarded. Returns the shell envelope with a JSON result in data (4096 bytes, 128 values, depth 6).".into()),
            input_schema: tool_input_schema::<Input>() }])
    }
    async fn call_tool(&self, params: KernelCallParams, ctx: &CallContext, cancel: CancellationToken) -> McpResult<KernelToolResult> {
        if params.tool != "monty" {
            return Err(McpError::ToolNotFound { instance: self.id.clone(), tool: params.tool });
        }
        let broker = self.broker.upgrade().ok_or_else(|| McpError::Protocol("broker unavailable".into()))?;
        // Re-enter the broker, not ShellServer directly: shell grants, hooks,
        // admission, ledger and cancellation must run for both entry points.
        broker.call_tool(shell_request(params.arguments)?, ctx, cancel).await
    }
}


