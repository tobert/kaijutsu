//! `KernelInfoServer` — virtual MCP server exposing context/kernel identity
//! tools. Phase 1 tool set: `whoami`.

use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use parking_lot::{Mutex, RwLock};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::drift::DriftRouter;
use crate::kernel_db::KernelDb;
use crate::kj::format::hex32;

use super::super::context::CallContext;
use super::super::error::{McpError, McpResult};
use super::super::schema::tool_input_schema;
use super::super::server_like::{McpServerLike, ServerNotification};
use super::super::types::{InstanceId, KernelCallParams, KernelTool, KernelToolResult};

/// `whoami` takes no parameters. Empty struct derives an object schema with
/// no properties — matches the legacy hand-written schema.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WhoamiParams {}

pub struct KernelInfoServer {
    instance_id: InstanceId,
    drift_router: Arc<RwLock<DriftRouter>>,
    kernel_db: Arc<Mutex<KernelDb>>,
    /// Seat for notifications. Phase 1 never emits onto this channel;
    /// subscribers will get nothing.
    notif_tx: broadcast::Sender<ServerNotification>,
}

impl KernelInfoServer {
    pub const INSTANCE: &'static str = "builtin.kernel_info";

    pub fn new(drift: Arc<RwLock<DriftRouter>>, kernel_db: Arc<Mutex<KernelDb>>) -> Self {
        let (notif_tx, _) = broadcast::channel(16);
        Self {
            instance_id: InstanceId::new(Self::INSTANCE),
            drift_router: drift,
            kernel_db,
            notif_tx,
        }
    }
}

#[async_trait]
impl McpServerLike for KernelInfoServer {
    fn instance_id(&self) -> &InstanceId {
        &self.instance_id
    }

    async fn list_tools(&self, _ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
        Ok(vec![KernelTool {
            instance: self.instance_id.clone(),
            name: "whoami".to_string(),
            description: Some("Show current context identity: ID, label, model, provider, performer, supervisor, trace, parent.".to_string()),
            input_schema: tool_input_schema::<WhoamiParams>(),
        }])
    }

    async fn call_tool(
        &self,
        params: KernelCallParams,
        ctx: &CallContext,
        _cancel: CancellationToken,
    ) -> McpResult<KernelToolResult> {
        let context = ctx.require_context()?;
        if params.tool != "whoami" {
            return Err(McpError::ToolNotFound {
                instance: self.instance_id.clone(),
                tool: params.tool,
            });
        }

        // Validate params shape even though it's empty — catches accidental
        // extras via `deny_unknown_fields`.
        let _: WhoamiParams = serde_json::from_value(params.arguments.clone()).map_err(McpError::InvalidParams)?;

        let router = self.drift_router.read();
        let handle = router.get(context);

        let row = self
            .kernel_db
            .lock()
            .get_context(context)
            .map_err(|e| McpError::Protocol(format!("whoami: failed to read context row: {e}")))?;

        if handle.is_some() && row.is_none() {
            let id = context.to_hex();
            tracing::error!(
                context_id = %id,
                "whoami: drift handle exists with no context row — invariant violated"
            );
            return Err(McpError::Protocol(format!(
                "whoami: context {id} has a drift handle but no persisted row (state corruption)"
            )));
        }

        let (performer, supervisor) = {
            let db = self.kernel_db.lock();
            let performer = row.as_ref().and_then(|r| r.performer).map(|p| db.name_for(p));
            let supervisor = row.as_ref().and_then(|r| r.supervisor_ctx).map(|s_id| {
                let s_row = db.get_context(s_id).ok().flatten();
                let s_char = s_row.as_ref().and_then(|r| r.performer).map(|p| db.name_for(p));
                serde_json::json!({
                    "context_id": s_id.to_hex(),
                    "context_id_short": s_id.short(),
                    "label": s_row.and_then(|r| r.label),
                    "character": s_char,
                })
            });
            (performer, supervisor)
        };
        // The model of the context's `model` slot; absent when it has none.
        let bound = crate::model_resolution::context_model(&self.kernel_db.lock(), context)
            .map_err(|e| McpError::Protocol(format!("whoami: failed to read the model binding: {e}")))?;
        let (provider, model) = match &bound {
            crate::model_resolution::ContextModelLookup::Model(m) => (Some(m.backend.as_str()), Some(m.model.as_str())),
            crate::model_resolution::ContextModelLookup::None(_) => (None, None),
        };

        let info = serde_json::json!({
            "context_id": context.to_hex(),
            "context_id_short": context.short(),
            "label": handle.and_then(|h| h.label.as_deref()),
            "model": model,
            "provider": provider,
            "performer": performer,
            "supervisor": supervisor,
            "trace_id": handle.map(|h| hex32(h.trace_id)),
            "forked_from": handle.and_then(|h| h.forked_from.map(|p| p.short())),
        });

        Ok(KernelToolResult::text(
            serde_json::to_string_pretty(&info).unwrap_or_default(),
        ))
    }

    fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
        self.notif_tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drift::shared_drift_router;
    use crate::kernel_db::{ContextRow, DocumentRow};
    use crate::mcp::{Broker, InstancePolicy, ToolContent};
    use kaijutsu_types::{ContextId, ContextState, DocKind, PrincipalId};

    fn ctx_row(id: ContextId, performer: Option<PrincipalId>) -> ContextRow {
        ContextRow {
            context_id: id,
            label: Some("ctx".to_string()),
            system_prompt: None,
            context_state: ContextState::Live,
            created_at: kaijutsu_types::now_millis() as i64,
            created_by: PrincipalId::new(),
            forked_from: None,
            fork_kind: None,
            archived_at: None,
            workspace_id: None,
            preset_id: None,
            concluded_at: None,
            last_activity_at: None,
            promoted_at: None,
            pinned_slot: None,
            demoted_at: None,
            paused_at: None,
            origin_host: None,
            performer, supervisor_ctx: None, persona: None, board_id: None,
        }
    }

    /// In-memory DB seeded with a persisted context row performed by a
    /// character named `performer`, or by nobody.
    fn db_with_context(id: ContextId, performer: Option<&str>) -> Arc<Mutex<KernelDb>> {
        let db = Arc::new(Mutex::new(KernelDb::temporary().unwrap()));
        {
            let g = db.lock();
            let creator = PrincipalId::new();
            let ws_id = g.get_or_create_default_workspace(creator).unwrap();
            g.insert_document(&DocumentRow {
                document_id: id,
                workspace_id: ws_id,
                doc_kind: DocKind::Conversation,
                language: None,
                path: None,
                created_at: kaijutsu_types::now_millis() as i64,
                created_by: creator,
            })
            .unwrap();
            let performer = performer.map(|name| {
                let principal_id = PrincipalId::new();
                g.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id, name: name.into(), created_at: 0, retired_at: None,
                    handoff_ctx: None, root_ctx: None, root: false,
                }).unwrap();
                principal_id
            });
            g.insert_context(&ctx_row(id, performer)).unwrap();
        }
        db
    }

    #[tokio::test]
    async fn whoami_reaches_broker() {
        let ctx = CallContext::test();
        let drift = shared_drift_router();
        let db = db_with_context(ctx.inv.context_id.unwrap(), Some("coder"));
        let server = Arc::new(KernelInfoServer::new(drift, db));
        let broker = Arc::new(Broker::new());
        broker
            .register(server.clone(), InstancePolicy::default())
            .await
            .unwrap();

        let result = broker
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new(KernelInfoServer::INSTANCE),
                    tool: "whoami".to_string(),
                    arguments: serde_json::json!({}),
                },
                &ctx,
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(!result.is_error);
        match result.content.first().unwrap() {
            ToolContent::Text(s) => {
                assert!(s.contains(&ctx.inv.context_id.unwrap().to_hex()));
                // The DB-backed performer flows through the broker path.
                assert!(s.contains("\"performer\": \"coder\""), "{s}");
            }
            other => panic!("expected text content, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn whoami_surfaces_the_performer_and_trace_id() {
        let ctx = CallContext::test();
        let drift = shared_drift_router();
        drift
            .write()
            .register(ctx.inv.context_id.unwrap(), Some("ctx"), None, PrincipalId::new())
            .unwrap();

        let db = db_with_context(ctx.inv.context_id.unwrap(), Some("coder"));
        let server = Arc::new(KernelInfoServer::new(drift, db));
        let broker = Arc::new(Broker::new());
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let result = broker
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new(KernelInfoServer::INSTANCE),
                    tool: "whoami".to_string(),
                    arguments: serde_json::json!({}),
                },
                &ctx,
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(!result.is_error);
        match result.content.first().unwrap() {
            ToolContent::Text(s) => {
                let json: serde_json::Value = serde_json::from_str(s).unwrap();
                assert_eq!(json["performer"], "coder");
                let trace = json["trace_id"].as_str().expect("trace_id present");
                assert_eq!(trace.len(), 32);
                assert!(trace.chars().all(|c| c.is_ascii_hexdigit()));
            }
            other => panic!("expected text content, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn whoami_performer_is_null_for_a_context_with_none() {
        let ctx = CallContext::test();
        let drift = shared_drift_router();
        drift
            .write()
            .register(ctx.inv.context_id.unwrap(), None, None, PrincipalId::new())
            .unwrap();

        let db = db_with_context(ctx.inv.context_id.unwrap(), None);
        let server = Arc::new(KernelInfoServer::new(drift, db));
        let broker = Arc::new(Broker::new());
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let result = broker
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new(KernelInfoServer::INSTANCE),
                    tool: "whoami".to_string(),
                    arguments: serde_json::json!({}),
                },
                &ctx,
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(!result.is_error);
        match result.content.first().unwrap() {
            ToolContent::Text(s) => {
                let json: serde_json::Value = serde_json::from_str(s).unwrap();
                assert!(json["performer"].is_null(), "{json}");
                assert!(json["label"].is_null());
                assert!(json["trace_id"].is_string());
            }
            other => panic!("expected text content, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn whoami_errors_when_handle_has_no_row() {
        let ctx = CallContext::test();
        let drift = shared_drift_router();
        drift
            .write()
            .register(ctx.inv.context_id.unwrap(), Some("ghost"), None, PrincipalId::new())
            .unwrap();

        let db = Arc::new(Mutex::new(KernelDb::temporary().unwrap()));
        let server = Arc::new(KernelInfoServer::new(drift, db));
        let broker = Arc::new(Broker::new());
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let err = broker
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new(KernelInfoServer::INSTANCE),
                    tool: "whoami".to_string(),
                    arguments: serde_json::json!({}),
                },
                &ctx,
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .expect_err("handle without row must be fatal");

        assert!(err.to_string().contains("no persisted row"));
    }

    #[tokio::test]
    async fn whoami_rejects_unknown_tool() {
        let drift = shared_drift_router();
        let db = Arc::new(Mutex::new(KernelDb::temporary().unwrap()));
        let server = Arc::new(KernelInfoServer::new(drift, db));
        let broker = Arc::new(Broker::new());
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        let ctx = CallContext::test();
        let err = broker
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new(KernelInfoServer::INSTANCE),
                    tool: "does_not_exist".to_string(),
                    arguments: serde_json::json!({}),
                },
                &ctx,
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap_err();

        assert!(matches!(err, McpError::ToolNotFound { .. }));
    }
}
