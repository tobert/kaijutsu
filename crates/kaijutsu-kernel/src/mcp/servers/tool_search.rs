//! `BuiltinToolSearchServer` — ranked search over the tools bound to the
//! calling context (`docs/tools.md`).
//!
//! One tool, `tool_search { query, limit? }`, over [`crate::mcp::tool_rank`],
//! which `kj tool search` shares.

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::block_store::SharedBlockStore;

use super::super::broker::Broker;
use super::super::context::CallContext;
use super::super::error::{McpError, McpResult};
use super::super::loaded::loaded_set;
use super::super::schema::tool_input_schema;
use super::super::server_like::{McpServerLike, ServerNotification};
use super::super::tool_rank;
use super::super::types::{InstanceId, KernelCallParams, KernelTool, KernelToolResult, ToolContent};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolSearchParams {
    /// Words that describe the task or the tool, such as `open a pull request`.
    /// Whole words match, ignoring case.
    pub query: String,
    /// Most hits to return (default 10, at most 50). 0 means the default.
    #[serde(default)]
    pub limit: Option<u32>,
}

pub struct BuiltinToolSearchServer {
    instance_id: InstanceId,
    broker: Weak<Broker>,
    /// Where the context's loads are recorded.
    documents: SharedBlockStore,
    notif_tx: broadcast::Sender<ServerNotification>,
}

impl BuiltinToolSearchServer {
    pub const INSTANCE: &'static str = "builtin.tool_search";

    pub fn new(broker: Weak<Broker>, documents: SharedBlockStore) -> Self {
        let (notif_tx, _) = broadcast::channel(16);
        Self {
            instance_id: InstanceId::new(Self::INSTANCE),
            broker,
            documents,
            notif_tx,
        }
    }

    fn broker(&self) -> McpResult<Arc<Broker>> {
        self.broker.upgrade().ok_or_else(|| McpError::InstanceDown {
            instance: self.instance_id.clone(),
            reason: "broker dropped".to_string(),
        })
    }
}

#[async_trait]
impl McpServerLike for BuiltinToolSearchServer {
    fn instance_id(&self) -> &InstanceId {
        &self.instance_id
    }

    async fn list_tools(&self, _ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
        Ok(vec![KernelTool {
            instance: self.instance_id.clone(),
            name: "tool_search".to_string(),
            description: Some(
                "Find tools this context is bound to by words that describe the \
                 task, ranked over each tool's instance, name, description, and \
                 parameters. Returns one line per hit, best first: name, \
                 instance, loaded or not, first sentence of the description, \
                 and parameter names; then the command that loads the hits not \
                 yet loaded. It only searches: load a hit with \
                 `kj tool load '<name>'` or `kj tool load '<instance>:<tool>'` \
                 through `shell`; the load applies to your next request. \
                 `kj tool show '<name>'` prints one tool's full input schema."
                    .to_string(),
            ),
            input_schema: tool_input_schema::<ToolSearchParams>(),
        }])
    }

    async fn call_tool(
        &self,
        params: KernelCallParams,
        ctx: &CallContext,
        _cancel: CancellationToken,
    ) -> McpResult<KernelToolResult> {
        let context = ctx.require_context()?;
        if params.tool != "tool_search" {
            return Err(McpError::ToolNotFound {
                instance: self.instance_id.clone(),
                tool: params.tool,
            });
        }
        let parsed: ToolSearchParams =
            serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;

        // The visible list is the bound set under the binding and the
        // ListTools hooks, with the names a call would use.
        let broker = self.broker()?;
        let visible = broker.list_visible_tools(context, ctx).await?;
        let blocks = self.documents.block_snapshots(context).map_err(|e| {
            McpError::Protocol(format!("could not read the log of {}: {e}", context.short()))
        })?;

        let found = match tool_rank::search(&visible, &loaded_set(&blocks), &parsed.query, parsed.limit) {
            Ok(found) => found,
            Err(refusal) => {
                return Ok(KernelToolResult {
                    is_error: true,
                    content: vec![ToolContent::Text(refusal)],
                    structured: None,
                });
            }
        };
        Ok(KernelToolResult {
            is_error: false,
            content: vec![ToolContent::Text(found.text)],
            structured: Some(serde_json::json!({
                "query": parsed.query,
                "matches": found.hits,
            })),
        })
    }

    fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
        self.notif_tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kj::test_helpers::{register_context, test_dispatcher};
    use crate::kj::KjDispatcher;
    use crate::mcp::loaded::load_payload;
    use crate::mcp::types::KernelCallParams;
    use crate::mcp::{Capability, ContextToolBinding};
    use kaijutsu_types::{ContextId, DocKind, PrincipalId};

    /// A kernel with its builtins, and a context bound to `builtin.file` and
    /// `builtin.tool_search` only.
    async fn bound_context() -> (KjDispatcher, ContextId, CallContext) {
        let d = test_dispatcher().await;
        d.kernel().broker().set_db(d.kernel_db().clone()).await;
        d.kernel()
            .register_builtin_mcp_servers(d.block_store().clone(), d.kernel().file_cache().clone(), None, d.kernel_db().clone())
            .await
            .expect("register builtin mcp servers");
        let context = register_context(&d, Some("seeker"), None, PrincipalId::system());
        d.block_store().create_document(context, DocKind::Conversation, None).expect("create_document");
        let mut binding = ContextToolBinding::new();
        for instance in ["builtin.file", BuiltinToolSearchServer::INSTANCE] {
            binding.grant(Capability::Instance(InstanceId::new(instance)));
        }
        d.kernel().broker().set_binding(context, binding).await.expect("set binding");
        let call = CallContext::new(
            PrincipalId::new(),
            context,
            kaijutsu_types::SessionId::new(),
            kaijutsu_types::KernelId::new(),
        );
        (d, context, call)
    }

    async fn call(d: &KjDispatcher, ctx: &CallContext, arguments: serde_json::Value) -> KernelToolResult {
        let params = KernelCallParams {
            instance: InstanceId::new(BuiltinToolSearchServer::INSTANCE),
            tool: "tool_search".to_string(),
            arguments,
        };
        d.kernel().broker().call_tool(params, ctx, CancellationToken::new()).await.expect("tool_search")
    }

    fn text(result: &KernelToolResult) -> &str {
        match result.content.as_slice() {
            [ToolContent::Text(text)] => text,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_call_ranks_the_bound_tools_and_marks_the_loaded_one() {
        let (d, context, ctx) = bound_context().await;
        let file = InstanceId::new("builtin.file");
        d.block_store()
            .insert_notification_block_as(context, None, &load_payload(&file, vec!["edit".into()]), "load", None)
            .unwrap();

        let result = call(&d, &ctx, serde_json::json!({"query": "read a file"})).await;
        assert!(!result.is_error);
        let out = text(&result);
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines[1].starts_with("read  builtin.file  not loaded  "), "{out}");
        assert!(lines.iter().any(|l| l.starts_with("edit  builtin.file  loaded  ")), "{out}");
        let load = lines.last().unwrap();
        assert!(load.starts_with("kj tool load ") && load.contains("'read'") && !load.contains("'edit'"), "{out}");
        let matches = &result.structured.as_ref().unwrap()["matches"];
        assert_eq!(matches[0]["name"], "read", "{matches}");

        let one = call(&d, &ctx, serde_json::json!({"query": "file", "limit": 1})).await;
        assert_eq!(one.structured.unwrap()["matches"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_tool_the_context_is_not_bound_to_is_not_found() {
        let (d, context, ctx) = bound_context().await;
        // `builtin.notes` is registered in this kernel and not bound here.
        assert!(d.kernel().broker().instances_snapshot().await.contains_key(&InstanceId::new("builtin.notes")));
        let result = call(&d, &ctx, serde_json::json!({"query": "notes"})).await;
        let out = text(&result);
        assert!(!out.contains("builtin.notes"), "{out}");

        // The same query finds it once it is bound.
        d.kernel().broker().bind(context, InstanceId::new("builtin.notes")).await.unwrap();
        let result = call(&d, &ctx, serde_json::json!({"query": "notes"})).await;
        assert!(text(&result).contains("builtin.notes"), "{}", text(&result));
    }

    #[tokio::test]
    async fn a_query_without_words_is_an_error_result() {
        let (d, _context, ctx) = bound_context().await;
        let result = call(&d, &ctx, serde_json::json!({"query": "  "})).await;
        assert!(result.is_error);
        assert!(text(&result).contains("no letters or digits"), "{}", text(&result));
    }

    /// Search only finds tools; a discovered bound tool stays out of the
    /// request until `kj tool load` puts it there. The description must say
    /// both, or a model cannot tell how to use a hit.
    #[tokio::test]
    async fn the_description_says_search_does_not_load_and_names_the_load_command() {
        let server = BuiltinToolSearchServer::new(
            Weak::new(),
            crate::block_store::shared_block_store(kaijutsu_types::PrincipalId::system()),
        );
        let ctx = CallContext::new(
            PrincipalId::new(),
            ContextId::new(),
            kaijutsu_types::SessionId::new(),
            kaijutsu_types::KernelId::new(),
        );
        let tools = server.list_tools(&ctx).await.unwrap();
        assert_eq!(tools.len(), 1);
        let description = tools[0].description.as_deref().unwrap();
        assert!(description.contains("only searches"), "{description}");
        assert!(description.contains("kj tool load '<name>'"), "{description}");
        assert!(description.contains("kj tool load '<instance>:<tool>'"), "{description}");
        assert!(description.contains("next request"), "{description}");
    }
}
