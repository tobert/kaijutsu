//! `BuiltinBindingsServer` — admin MCP surface for per-context tool binding
//! management.
//!
//! Three tools delegate to `Broker::{bind, unbind, binding}`:
//! - `bind    { instance }` — add `instance` to the calling context's
//!   binding. Triggers the per-tool diff pump so `tool_added`
//!   notifications surface on the next LLM turn.
//! - `unbind  { instance }` — symmetric; fires `tool_removed`.
//! - `show    { }` — return the calling context's current
//!   `allowed_instances` + `name_map`.
//!
//! One resource, owned by this server directly (not delegated):
//! - `kj://kernel/tools` — kernel-wide instance-grouped listing of every
//!   registered instance and its tools, with a per-calling-context
//!   `bound: bool` flag. Subscribable — the bindings server's
//!   `notif_tx` is bridged in kernel bootstrap to
//!   `Broker::notifications()`, so kernel-level `ToolsChanged` (fired by
//!   `register` / `unregister`) becomes a `ResourceUpdated` that flows
//!   through the broker pump and emits a child Resource block under the
//!   original read.
//!
//! Hooks evaluate this server like any other: an overbroad `PreCall Deny(*)`
//! locks a context out of `bind`/`unbind`.
//!
//! **Restarting the kernel does NOT recover this.** Hooks are persisted and
//! rehydrated from SQLite at `Broker::set_db`, so a
//! self-lockout survives the restart. Recovery: `kj hook remove <id>` (`kj/hook.rs`)
//! talks to `Broker::persist_hook_delete`
//! and the in-memory `HookTables` directly, never through `Broker::call_tool`/
//! `evaluate_phase` — so it is unaffected by the very lockout it exists to
//! undo. No hand-editing kernel SQLite required anymore.
//!
//! Holds `Weak<Broker>` to avoid the Arc-cycle.

use std::sync::{Arc, Weak};

use crate::mcp::Capability;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use super::super::broker::Broker;
use super::super::context::CallContext;
use super::super::error::{McpError, McpResult};
use super::super::schema::tool_input_schema;
use super::super::server_like::{McpServerLike, ServerNotification};
use super::super::types::{
    InstanceId, KernelCallParams, KernelReadResource, KernelResource, KernelResourceContents,
    KernelResourceList, KernelTool, KernelToolResult, ToolContent,
};

/// Canonical resource URI for the kernel-wide instance listing.
/// `kj://kernel/*` is reserved for binding-agnostic kernel-wide views;
/// `kj://context/*` is reserved for per-calling-context filtered views
/// (follow-up).
pub const KERNEL_TOOLS_URI: &str = "kj://kernel/tools";

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InstanceParams {
    /// MCP instance id to add to / remove from the calling context's
    /// binding (e.g. `builtin.file`, `gpal`, `bevy_brp`).
    pub instance: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowParams {}

pub struct BuiltinBindingsServer {
    instance_id: InstanceId,
    broker: Weak<Broker>,
    notif_tx: broadcast::Sender<ServerNotification>,
}

impl BuiltinBindingsServer {
    pub const INSTANCE: &'static str = "builtin.bindings";

    pub fn new(broker: Weak<Broker>) -> Self {
        let (notif_tx, _) = broadcast::channel(16);
        Self {
            instance_id: InstanceId::new(Self::INSTANCE),
            broker,
            notif_tx,
        }
    }

    fn broker(&self) -> McpResult<Arc<Broker>> {
        self.broker.upgrade().ok_or_else(|| McpError::InstanceDown {
            instance: self.instance_id.clone(),
            reason: "broker dropped".to_string(),
        })
    }

    /// Sender handle for the kernel bootstrap to bridge broker-level
    /// `KernelNotification::ToolsChanged` into
    /// `ServerNotification::ResourceUpdated { uri: KERNEL_TOOLS_URI }`.
    /// See `Kernel::spawn_kernel_tools_resource_pump` at the bootstrap
    /// site; this method is the one hand-off point for the bridging task.
    pub fn resource_update_sender(&self) -> broadcast::Sender<ServerNotification> {
        self.notif_tx.clone()
    }

    /// Build the JSON payload for a `kj://kernel/tools` read. Honest about
    /// the kernel-wide installed set — does **not** apply
    /// `ListTools` hook filtering (that's a binding-scoped concern;
    /// discovery is binding-agnostic).
    async fn build_kernel_tools_payload(
        broker: &Arc<Broker>,
        ctx: &CallContext,
    ) -> McpResult<serde_json::Value> {
        // A read made for no context has no binding: every instance is
        // reported unbound. Use the full effective check so ceiling-cut and
        // revoked instances never read as bound, and surface DB read errors.
        let binding = match ctx.inv.context_id {
            Some(context) => Some(broker.binding_checked(&context).await?),
            None => None,
        };

        let instance_ids = broker.list_instances().await;
        let instances_snapshot = broker.instances_snapshot().await;

        let sys_ctx = match ctx.inv.context_id {
            Some(context) => CallContext::system_for_context(context),
            None => CallContext::system(),
        };
        let mut instances_json: Vec<serde_json::Value> = Vec::new();
        for id in instance_ids {
            let server = match instances_snapshot.get(&id) {
                Some(s) => s.clone(),
                None => continue,
            };
            let tools = server.list_tools(&sys_ctx).await.unwrap_or_default();
            let tools_json: Vec<serde_json::Value> = tools
                .into_iter()
                .map(|kt| {
                    serde_json::json!({
                        "name": kt.name,
                        "description": kt.description,
                    })
                })
                .collect();
            let is_bound = binding.as_ref().is_some_and(|b| b.is_allowed(&id));
            instances_json.push(serde_json::json!({
                "id": id.as_str(),
                "bound": is_bound,
                "tools": tools_json,
            }));
        }

        Ok(serde_json::json!({ "instances": instances_json }))
    }
}

#[async_trait]
impl McpServerLike for BuiltinBindingsServer {
    fn instance_id(&self) -> &InstanceId {
        &self.instance_id
    }

    async fn list_tools(&self, _ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
        let instance_value = tool_input_schema::<InstanceParams>();
        let show_value = tool_input_schema::<ShowParams>();
        Ok(vec![
            KernelTool {
                instance: self.instance_id.clone(),
                name: "bind".to_string(),
                description: Some(
                    "Add a registered MCP instance to the calling context's \
                     loadout. Requires the `admin` capability."
                        .to_string(),
                ),
                input_schema: instance_value.clone(),
            },
            KernelTool {
                instance: self.instance_id.clone(),
                name: "unbind".to_string(),
                description: Some(
                    "Remove an MCP instance from the calling context's loadout."
                        .to_string(),
                ),
                input_schema: instance_value,
            },
            KernelTool {
                instance: self.instance_id.clone(),
                name: "show".to_string(),
                description: Some(
                    "Return the calling context's current loadout: allowed \
                     instances and resolved tool names."
                        .to_string(),
                ),
                input_schema: show_value,
            },
        ])
    }

    async fn call_tool(
        &self,
        params: KernelCallParams,
        ctx: &CallContext,
        cancel: CancellationToken,
    ) -> McpResult<KernelToolResult> {
        let context = ctx.require_context()?;
        let broker = self.broker()?;
        match params.tool.as_str() {
            "bind" => {
                let p: InstanceParams = serde_json::from_value(params.arguments.clone()).map_err(McpError::InvalidParams)?;
                // `bind` widens the loadout. Loadout-write policy: a context may
                // not widen itself unless it holds binding-admin. (`unbind` is
                // self-narrowing and stays open.) Mirrors `kj binding`'s guard
                // for the non-broker setter; MCP tools are never rc-privileged.
                let is_admin = broker
                    .binding(&context)
                    .await
                    .map(|b| b.is_admin())
                    .unwrap_or(false);
                if !is_admin {
                    return Err(McpError::CapabilityDenied {
                        instance: self.instance_id.clone(),
                        tool: "bind".to_string(),
                    });
                }
                let argv = vec!["binding".to_string(), "allow".to_string(), p.instance.clone()];
                if let Some(held) = broker.hold_for_person("builtin.bindings:bind", argv, ctx, cancel).await {
                    return Ok(KernelToolResult { is_error: true, content: vec![ToolContent::Text(held)], structured: None });
                }
                let instance = InstanceId::new(p.instance.clone());
                broker.bind(context, instance).await?;
                let json = serde_json::json!({ "instance": p.instance });
                Ok(KernelToolResult {
                    is_error: false,
                    content: vec![ToolContent::Json(json.clone())],
                    structured: Some(json),
                })
            }
            "unbind" => {
                let p: InstanceParams = serde_json::from_value(params.arguments.clone()).map_err(McpError::InvalidParams)?;
                let instance = InstanceId::new(p.instance.clone());
                // Same rule the `kj binding revoke` verb applies: a broad
                // `*` out-ranks every granular entry, so unbinding one
                // instance under it changes nothing. Say so instead of
                // reporting a removal and sending tool_removed events that
                // will never come.
                let current = broker.binding_checked(&context).await?;
                if let Some(cover) = current.revoke_cover(&Capability::Instance(instance.clone())) {
                    return Ok(KernelToolResult {
                        is_error: true,
                        content: vec![ToolContent::Text(format!(
                            "nothing unbound — this context holds '{cover}', which allows \
                             '{}' regardless of instance grants. Revoke '{cover}' first, then \
                             bind back only what it should keep.",
                            p.instance
                        ))],
                        structured: None,
                    });
                }
                broker.unbind(context, &instance).await?;
                let json = serde_json::json!({ "instance": p.instance });
                Ok(KernelToolResult {
                    is_error: false,
                    content: vec![ToolContent::Json(json.clone())],
                    structured: Some(json),
                })
            }
            "show" => {
                let _: ShowParams = serde_json::from_value(params.arguments.clone()).map_err(McpError::InvalidParams)?;
                let raw = broker.binding_checked(&context).await?;
                let binding = if raw.ceiling.is_some() || !raw.revoked.is_empty() {
                    raw.effective_stored()
                } else {
                    raw
                };
                let allowed: Vec<&str> = binding
                    .allowed_instances
                    .iter()
                    .map(|i| i.as_str())
                    .collect();
                let names: serde_json::Value = binding
                    .name_map
                    .iter()
                    .map(|(visible, (inst, tool))| {
                        (
                            visible.clone(),
                            serde_json::json!({ "instance": inst.as_str(), "tool": tool }),
                        )
                    })
                    .collect::<serde_json::Map<_, _>>()
                    .into();
                let json = serde_json::json!({
                    "allowed_instances": allowed,
                    "name_map": names,
                });
                Ok(KernelToolResult {
                    is_error: false,
                    content: vec![ToolContent::Json(json.clone())],
                    structured: Some(json),
                })
            }
            other => Err(McpError::ToolNotFound {
                instance: self.instance_id.clone(),
                tool: other.to_string(),
            }),
        }
    }

    async fn list_resources(&self, _ctx: &CallContext) -> McpResult<KernelResourceList> {
        Ok(KernelResourceList {
            resources: vec![KernelResource {
                instance: self.instance_id.clone(),
                uri: KERNEL_TOOLS_URI.to_string(),
                name: "kernel tools".to_string(),
                description: Some(
                    "Kernel-wide instance and tool listing. `bound` indicates \
                     visibility to the calling context."
                        .to_string(),
                ),
                mime_type: Some("application/json".to_string()),
                size: None,
            }],
        })
    }

    async fn read_resource(
        &self,
        uri: &str,
        ctx: &CallContext,
    ) -> McpResult<KernelReadResource> {
        if uri != KERNEL_TOOLS_URI {
            return Err(McpError::Protocol(format!(
                "{} does not host resource {uri:?}",
                self.instance_id
            )));
        }
        let broker = self.broker()?;
        let json = Self::build_kernel_tools_payload(&broker, ctx).await?;
        let text = serde_json::to_string_pretty(&json).map_err(McpError::InvalidParams)?;
        Ok(KernelReadResource {
            contents: vec![KernelResourceContents::Text {
                uri: uri.to_string(),
                mime_type: Some("application/json".to_string()),
                text,
            }],
        })
    }

    /// Accepts subscription to `KERNEL_TOOLS_URI`. The broker records the
    /// subscription in its own table; updates flow via `notif_tx` which
    /// the kernel bootstrap bridges from `Broker::notifications()`
    /// (`KernelNotification::ToolsChanged`) to
    /// `ServerNotification::ResourceUpdated`.
    async fn subscribe(&self, uri: &str, _ctx: &CallContext) -> McpResult<()> {
        if uri != KERNEL_TOOLS_URI {
            return Err(McpError::Protocol(format!(
                "{} does not host resource {uri:?}",
                self.instance_id
            )));
        }
        Ok(())
    }

    async fn unsubscribe(&self, uri: &str, _ctx: &CallContext) -> McpResult<()> {
        if uri != KERNEL_TOOLS_URI {
            return Err(McpError::Protocol(format!(
                "{} does not host resource {uri:?}",
                self.instance_id
            )));
        }
        Ok(())
    }

    fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
        self.notif_tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::super::broker::Broker;
    use super::super::super::error::McpError;
    use super::super::super::hook_table::{GlobPattern, HookAction, HookEntry};
    use super::super::super::policy::InstancePolicy;
    use super::super::super::types::KernelCallParams;
    use async_trait::async_trait;
    use kaijutsu_types::{ContextId, PrincipalId, RefusalKind};
    use tokio::sync::broadcast;

    /// Minimal target mock that advertises a couple of tools and nothing
    /// else. Used to populate the broker's instance set for
    /// `kj://kernel/tools` read tests.
    struct ToolsMock {
        id: InstanceId,
        tools: Vec<KernelTool>,
        notif_tx: broadcast::Sender<ServerNotification>,
    }

    impl ToolsMock {
        fn new(id: &str, tool_names: &[&str]) -> Self {
            let (notif_tx, _) = broadcast::channel(8);
            let id = InstanceId::new(id);
            let tools = tool_names
                .iter()
                .map(|name| KernelTool {
                    instance: id.clone(),
                    name: (*name).to_string(),
                    description: None,
                    input_schema: serde_json::json!({ "type": "object" }),
                })
                .collect();
            Self {
                id,
                tools,
                notif_tx,
            }
        }
    }

    #[async_trait]
    impl McpServerLike for ToolsMock {
        fn instance_id(&self) -> &InstanceId {
            &self.id
        }
        async fn list_tools(&self, _ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
            Ok(self.tools.clone())
        }
        async fn call_tool(
            &self,
            _params: KernelCallParams,
            _ctx: &CallContext,
            _cancel: CancellationToken,
        ) -> McpResult<KernelToolResult> {
            Ok(KernelToolResult::default())
        }
        fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
            self.notif_tx.subscribe()
        }
    }

    fn call_ctx_for(ctx_id: ContextId) -> CallContext {
        let mut c = CallContext::test();
        c.inv.context_id = Some(ctx_id);
        c
    }

    /// A binding that cannot be read is an error from `unbind` and `show`, not
    /// an empty loadout in their answer.
    #[tokio::test]
    async fn unbind_and_show_report_an_unreadable_binding() {
        let broker = Arc::new(Broker::new());
        let server = BuiltinBindingsServer::new(Arc::downgrade(&broker));
        for (tool, args) in [("unbind", serde_json::json!({ "instance": "target" })), ("show", serde_json::json!({}))] {
            broker.fail_next_binding_read_for_test();
            let result = server
                .call_tool(call_params(tool, args), &call_ctx_for(ContextId::new()), CancellationToken::new())
                .await;
            assert!(matches!(result, Err(McpError::BindingUnavailable { .. })), "{tool}: {result:?}");
        }
    }

    fn call_params(tool: &str, args: serde_json::Value) -> KernelCallParams {
        KernelCallParams {
            instance: InstanceId::new(BuiltinBindingsServer::INSTANCE),
            tool: tool.to_string(),
            arguments: args,
        }
    }

    /// `bind` via the admin tool mutates the context binding and the
    /// subsequent `show` reflects it. The full LLM-visible
    /// notification path is covered in broker_e2e.
    #[tokio::test]
    async fn bindings_admin_bind_roundtrip() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(BuiltinBindingsServer::new(Arc::downgrade(&broker)));
        broker
            .register_silently(
                Arc::new(ToolsMock::new("target", &["alpha", "beta"])),
                InstancePolicy::default(),
            )
            .await
            .unwrap();
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();

        let ctx_id = ContextId::new();
        // `bind` widens the loadout, so it requires binding-admin (loadout-write
        // policy). Grant admin + the broad surface so the bindings tool is
        // callable; `allowed_instances` (the explicit list `show` reports) stays
        // empty because `all_instances` is a flag, not a list entry.
        broker
            .set_binding(
                ctx_id,
                crate::mcp::ContextToolBinding {
                    all_instances: true,
                    binding_admin: true,
                    ..Default::default()
                },
            )
            .await.unwrap();
        // A bare broker has nobody to ask, so only the kernel itself may bind.
        let mut call_ctx = call_ctx_for(ctx_id);
        call_ctx.inv.actor_id = kaijutsu_types::PrincipalId::system();

        // Initially empty.
        let show0 = broker
            .call_tool(
                call_params("show", serde_json::json!({})),
                &call_ctx,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let s0 = show0.structured.unwrap();
        assert_eq!(
            s0["allowed_instances"].as_array().unwrap().len(),
            0,
            "fresh context must show no explicit instance grants",
        );

        // Bind "target".
        let result = broker
            .call_tool(
                call_params("bind", serde_json::json!({ "instance": "target" })),
                &call_ctx,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(!result.is_error);

        // show reflects it.
        let show1 = broker
            .call_tool(
                call_params("show", serde_json::json!({})),
                &call_ctx,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let s1 = show1.structured.unwrap();
        let allowed: Vec<String> = s1["allowed_instances"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert!(
            allowed.contains(&"target".to_string()),
            "bind must add target, got {allowed:?}"
        );
    }

    /// `unbind` admin tool removes the instance from the binding.
    #[tokio::test]
    async fn bindings_admin_unbind_roundtrip() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(BuiltinBindingsServer::new(Arc::downgrade(&broker)));
        broker
            .register_silently(
                Arc::new(ToolsMock::new("target", &["alpha"])),
                InstancePolicy::default(),
            )
            .await
            .unwrap();
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();

        let ctx_id = ContextId::new();
        // Keep the admin instance bound so its tool stays callable after we
        // unbind "target" (the capability gate refuses tools outside a
        // narrowed allow-set, the admin tool included).
        broker
            .bind(ctx_id, InstanceId::new("builtin.bindings"))
            .await
            .unwrap();
        broker.bind(ctx_id, InstanceId::new("target")).await.unwrap();
        let call_ctx = call_ctx_for(ctx_id);

        broker
            .call_tool(
                call_params("unbind", serde_json::json!({ "instance": "target" })),
                &call_ctx,
                CancellationToken::new(),
            )
            .await
            .unwrap();

        let show = broker
            .call_tool(
                call_params("show", serde_json::json!({})),
                &call_ctx,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let allowed: Vec<String> = show.structured.as_ref().unwrap()["allowed_instances"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert!(
            !allowed.contains(&"target".to_string()),
            "unbind must remove target, got {allowed:?}"
        );
    }

    /// `unbind` under a broad `*` refuses instead of reporting a removal it
    /// did not make.
    ///
    /// The `kj binding revoke` verb and this tool are two surfaces over one
    /// rule (`ContextToolBinding::revoke_is_inert`), and a test on either one
    /// alone leaves the other free to drop its check: falsifying the rule to
    /// `false` fails only the surface that is covered. Both are needed.
    #[tokio::test]
    async fn unbind_under_a_star_binding_refuses_loudly() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(BuiltinBindingsServer::new(Arc::downgrade(&broker)));
        broker
            .register_silently(
                Arc::new(ToolsMock::new("target", &["alpha"])),
                InstancePolicy::default(),
            )
            .await
            .unwrap();
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();

        let ctx_id = ContextId::new();
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(Capability::AllInstances);
        broker.set_binding(ctx_id, binding).await.unwrap();
        let call_ctx = call_ctx_for(ctx_id);

        let out = broker
            .call_tool(
                call_params("unbind", serde_json::json!({ "instance": "target" })),
                &call_ctx,
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(out.is_error, "an inert unbind must be an error result");
        let text = match out.content.first() {
            Some(ToolContent::Text(t)) => t.clone(),
            other => panic!("expected a text refusal, got {other:?}"),
        };
        assert!(
            text.contains("nothing unbound"),
            "the refusal must say nothing changed, got: {text}"
        );
        assert!(
            text.contains("Revoke '*' first"),
            "the refusal must name the next step, got: {text}"
        );

        // And the capability really is still allowed — the refusal is not
        // merely cosmetic caution.
        let after = broker.binding(&ctx_id).await.unwrap_or_default();
        assert!(
            after.allows(&Capability::Instance(InstanceId::new("target"))),
            "precondition of the whole finding: `*` still allows it"
        );
    }

    /// The inert-unbind refusal names the entry that actually holds the
    /// instance: a facade-only context holds `builtin.shell` through
    /// `facade:shell`, not through `*`.
    #[tokio::test]
    async fn unbind_of_a_facade_projected_instance_names_the_facade() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(BuiltinBindingsServer::new(Arc::downgrade(&broker)));
        broker.register_silently(server, InstancePolicy::default()).await.unwrap();
        let ctx_id = ContextId::new();
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(Capability::Facade("shell".into()));
        binding.allow(InstanceId::new(BuiltinBindingsServer::INSTANCE));
        broker.set_binding(ctx_id, binding).await.unwrap();
        let out = broker
            .call_tool(
                call_params("unbind", serde_json::json!({ "instance": "builtin.shell" })),
                &call_ctx_for(ctx_id),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(out.is_error);
        let text = match out.content.first() {
            Some(ToolContent::Text(t)) => t.clone(),
            other => panic!("expected a text refusal, got {other:?}"),
        };
        assert!(text.contains("holds 'facade:shell'") && text.contains("Revoke 'facade:shell' first"), "{text}");
        assert!(!text.contains("'*'"), "{text}");
    }

    /// `show` on a never-bound context returns empty rather than erroring.
    /// The kernel defaults to "bind all registered" elsewhere — but the
    /// admin tool itself must honestly report "no binding set."
    #[tokio::test]
    async fn bindings_admin_show_without_binding_returns_empty() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(BuiltinBindingsServer::new(Arc::downgrade(&broker)));
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();

        let ctx_id = ContextId::new();
        let show = broker
            .call_tool(
                call_params("show", serde_json::json!({})),
                &call_ctx_for(ctx_id),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let s = show.structured.unwrap();
        assert!(s["allowed_instances"].as_array().unwrap().is_empty());
        assert!(
            s["name_map"].as_object().unwrap().is_empty(),
            "name_map is empty when no binding is set"
        );
    }

    /// `kj://kernel/tools` returns every registered instance
    /// with per-tool detail and a `bound` flag relative to the calling
    /// context.
    #[tokio::test]
    async fn kernel_tools_resource_read_returns_all_instances() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(BuiltinBindingsServer::new(Arc::downgrade(&broker)));
        broker
            .register_silently(
                Arc::new(ToolsMock::new("a", &["alpha"])),
                InstancePolicy::default(),
            )
            .await
            .unwrap();
        broker
            .register_silently(
                Arc::new(ToolsMock::new("b", &["beta", "gamma"])),
                InstancePolicy::default(),
            )
            .await
            .unwrap();
        broker
            .register_silently(server.clone(), InstancePolicy::default())
            .await
            .unwrap();

        let ctx_id = ContextId::new();
        let call_ctx = call_ctx_for(ctx_id);

        let read = server
            .read_resource(KERNEL_TOOLS_URI, &call_ctx)
            .await
            .unwrap();
        let content = match &read.contents[0] {
            KernelResourceContents::Text { text, .. } => text.clone(),
            _ => panic!("expected text content"),
        };
        let v: serde_json::Value = serde_json::from_str(&content).unwrap();
        let instances: &Vec<serde_json::Value> = v["instances"].as_array().unwrap();
        let ids: Vec<&str> = instances
            .iter()
            .map(|x| x["id"].as_str().unwrap())
            .collect();
        // Both "a", "b", and the bindings server itself should appear.
        assert!(ids.contains(&"a"));
        assert!(ids.contains(&"b"));
        assert!(ids.contains(&BuiltinBindingsServer::INSTANCE));

        // Verify per-instance tool listing.
        let b_entry = instances
            .iter()
            .find(|x| x["id"].as_str() == Some("b"))
            .unwrap();
        let b_tools: Vec<&str> = b_entry["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(b_tools.contains(&"beta"));
        assert!(b_tools.contains(&"gamma"));
    }

    /// The `bound` flag in the resource payload reflects the calling
    /// context's current binding. A never-bound context sees false; after
    /// binding, the same context sees true.
    #[tokio::test]
    async fn kernel_tools_resource_bound_flag_reflects_context() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(BuiltinBindingsServer::new(Arc::downgrade(&broker)));
        broker
            .register_silently(
                Arc::new(ToolsMock::new("target", &["alpha"])),
                InstancePolicy::default(),
            )
            .await
            .unwrap();
        broker
            .register_silently(server.clone(), InstancePolicy::default())
            .await
            .unwrap();

        let ctx_id = ContextId::new();
        let call_ctx = call_ctx_for(ctx_id);

        let read_before = server
            .read_resource(KERNEL_TOOLS_URI, &call_ctx)
            .await
            .unwrap();
        let bound_before = {
            let content = match &read_before.contents[0] {
                KernelResourceContents::Text { text, .. } => text.clone(),
                _ => panic!(),
            };
            let v: serde_json::Value = serde_json::from_str(&content).unwrap();
            v["instances"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["id"].as_str() == Some("target"))
                .unwrap()["bound"]
                .as_bool()
                .unwrap()
        };
        assert!(!bound_before, "unbound context should see bound=false");

        broker.bind(ctx_id, InstanceId::new("target")).await.unwrap();

        let read_after = server
            .read_resource(KERNEL_TOOLS_URI, &call_ctx)
            .await
            .unwrap();
        let bound_after = {
            let content = match &read_after.contents[0] {
                KernelResourceContents::Text { text, .. } => text.clone(),
                _ => panic!(),
            };
            let v: serde_json::Value = serde_json::from_str(&content).unwrap();
            v["instances"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["id"].as_str() == Some("target"))
                .unwrap()["bound"]
                .as_bool()
                .unwrap()
        };
        assert!(bound_after, "after bind, context should see bound=true");
    }

    /// `builtin.bindings` is subject to hook evaluation: a `PreCall Deny` on
    /// the bindings server blocks the call.
    #[tokio::test]
    async fn bindings_server_subject_to_hooks() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(BuiltinBindingsServer::new(Arc::downgrade(&broker)));
        broker
            .register_silently(
                Arc::new(ToolsMock::new("target", &["alpha"])),
                InstancePolicy::default(),
            )
            .await
            .unwrap();
        broker
            .register_silently(server, InstancePolicy::default())
            .await
            .unwrap();

        // Register a PreCall Deny targeting builtin.bindings.
        broker
            .hooks()
            .write()
            .await
            .pre_call
            .entries
            .push(HookEntry {
                id: super::super::super::error::HookId("no-bindings".to_string()),
                match_instance: Some(GlobPattern(
                    BuiltinBindingsServer::INSTANCE.to_string(),
                )),
                match_tool: None,
                match_context: None,
                kaish_script_id: None,
                match_principal: None,
                action: HookAction::Deny("read-only session".to_string()),
                priority: 0,
            });

        let ctx_id = ContextId::new();
        let err = broker
            .call_tool(
                call_params("bind", serde_json::json!({ "instance": "target" })),
                &call_ctx_for(ctx_id),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            err.is_refusal(RefusalKind::Denied),
            "expected Denied, got {err:?}",
        );

        // The binding must NOT have been mutated.
        let binding = broker.binding(&ctx_id).await.unwrap_or_default();
        assert!(binding.allowed_instances.is_empty());
    }

    /// `read_resource` rejects unknown URIs rather than silently returning
    /// empty content — a regression guard against "any URI reads OK."
    #[tokio::test]
    async fn read_resource_rejects_unknown_uri() {
        let broker = Arc::new(Broker::new());
        let server = Arc::new(BuiltinBindingsServer::new(Arc::downgrade(&broker)));
        let _ = PrincipalId::new();  // silence unused import on some platforms
        let err = server
            .read_resource("kj://kernel/unknown", &CallContext::test())
            .await
            .unwrap_err();
        assert!(matches!(err, McpError::Protocol(_)));
    }

    /// `builtin.bindings:show` and `kj://kernel/tools` must report effective
    /// (ceiling-cut and non-revoked) grants rather than raw stored rows.
    #[tokio::test]
    async fn show_and_kernel_tools_report_effective_not_raw_stored_grants() {
        use crate::mcp::ContextToolBinding;
        let broker = Arc::new(Broker::new());
        let server = Arc::new(BuiltinBindingsServer::new(Arc::downgrade(&broker)));
        broker.register_silently(server.clone(), InstancePolicy::default()).await.unwrap();
        let db = Arc::new(parking_lot::Mutex::new(crate::kernel_db::KernelDb::temporary().unwrap()));
        let ws = db.lock().get_or_create_default_workspace(PrincipalId::system()).unwrap();
        let root_dir = tempfile::tempdir().unwrap();
        let performer = PrincipalId::new();
        let ctx_id = ContextId::new();
        {
            let mut d = db.lock();
            d.set_authority(Arc::new(crate::authority::AuthorityService::with_root(root_dir.path())));
            d.insert_character(&crate::kernel_db::CharacterRow {
                principal_id: performer,
                name: "effective-char".into(),
                created_at: 1,
                retired_at: None,
                handoff_ctx: None,
                root_ctx: None,
                console_ctx: None,
                mcp_hub_ctx: None,
                rc_dir: Some("actor".into()),
                root: false,
            })
            .unwrap();
            let row = crate::kernel_db::ContextRow {
                context_id: ctx_id,
                label: Some("eff".into()),
                system_prompt: None,
                context_state: kaijutsu_types::ContextState::Live,
                created_at: 1,
                created_by: performer,
                forked_from: None,
                fork_kind: None,
                archived_at: None,
                workspace_id: Some(ws),
                preset_id: None,
                concluded_at: None,
                last_activity_at: None,
                promoted_at: None,
                pinned_slot: None,
                demoted_at: None,
                paused_at: None,
                origin_host: None,
                performer: Some(performer),
                supervisor_ctx: None,
                persona: None,
                board_id: None,
            };
            d.insert_context_with_document(&row, ws).unwrap();
            let char_dir = root_dir.path().join("effective-char");
            std::fs::create_dir_all(&char_dir).unwrap();
            std::fs::write(
                char_dir.join("authority.toml"),
                "version = 1\n[native]\ngrants = [\"builtin.bindings\", \"alpha\"]\n",
            )
            .unwrap();
            let mut raw = ContextToolBinding::with_instances(vec![
                InstanceId::new("builtin.bindings"),
                InstanceId::new("alpha"),
                InstanceId::new("beta"),
            ]);
            raw.name_map.insert("alpha_t".into(), (InstanceId::new("alpha"), "t".into()));
            raw.name_map.insert("beta_t".into(), (InstanceId::new("beta"), "t".into()));
            d.upsert_context_binding(ctx_id, &raw).unwrap();
        }
        broker.set_db(db.clone()).await;
        broker.register_silently(Arc::new(ToolsMock::new("alpha", &["t"])), InstancePolicy::default()).await.unwrap();
        broker.register_silently(Arc::new(ToolsMock::new("beta", &["t"])), InstancePolicy::default()).await.unwrap();

        let call_ctx = call_ctx_for(ctx_id);
        let res = broker
            .call_tool(call_params("show", serde_json::json!({})), &call_ctx, CancellationToken::new())
            .await
            .unwrap();
        let shown = res.structured.unwrap();
        let allowed: Vec<&str> = shown["allowed_instances"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(allowed.contains(&"alpha"), "{allowed:?}");
        assert!(!allowed.contains(&"beta"), "beta is cut by authority ceiling: {allowed:?}");
        assert!(shown["name_map"].get("beta_t").is_none(), "beta_t must be cut: {shown}");

        // Also verify revocation on `alpha` takes effect on `kj://kernel/tools`.
        db.lock().add_binding_revocation(ctx_id, "alpha").unwrap();
        let read = server.read_resource(KERNEL_TOOLS_URI, &call_ctx).await.unwrap();
        let body: serde_json::Value = match &read.contents[0] {
            KernelResourceContents::Text { text, .. } => serde_json::from_str(text).unwrap(),
            other => panic!("expected text, got {other:?}"),
        };
        let entry = |id: &str| body["instances"].as_array().unwrap().iter().find(|e| e["id"] == id).unwrap().clone();
        assert_eq!(entry("alpha")["bound"], false, "revoked alpha must read unbound: {body}");
        assert_eq!(entry("beta")["bound"], false, "beta is cut by authority ceiling: {body}");
    }
}
