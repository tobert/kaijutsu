//! Observe the invocation inside a real prompt's tool call, before the turn
//! ends. The tool has no reply, drift, or assignment behavior.

use crate::common::*;
use std::{sync::Arc, time::Duration};
use kaijutsu_kernel::invocation::Invocation;
use kaijutsu_kernel::llm::{MockClient, Provider, stream::StreamEvent};
use kaijutsu_kernel::mcp::{
    CallContext, Capability, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams, KernelTool,
    KernelToolResult, McpResult, McpServerLike, ServerNotification,
};

struct Probe {
    id: InstanceId,
    notifications: tokio::sync::broadcast::Sender<ServerNotification>,
    inspect: Box<dyn Fn(&Invocation) + Send + Sync>,
}

#[async_trait::async_trait]
impl McpServerLike for Probe {
    fn instance_id(&self) -> &InstanceId { &self.id }
    async fn list_tools(&self, _: &CallContext) -> McpResult<Vec<KernelTool>> {
        Ok(vec![KernelTool {
            instance: self.id.clone(), name: "inspect_request".into(), description: None,
            input_schema: serde_json::json!({"type": "object"}),
        }])
    }
    async fn call_tool(&self, _: KernelCallParams, call: &CallContext, _: tokio_util::sync::CancellationToken) -> McpResult<KernelToolResult> {
        (self.inspect)(&call.inv);
        Ok(KernelToolResult::text("observed"))
    }
    fn notifications(&self) -> tokio::sync::broadcast::Receiver<ServerNotification> { self.notifications.subscribe() }
    async fn shutdown(&self) -> McpResult<()> { Ok(()) }
}

#[test]
fn authenticated_prompt_and_performing_sender_are_separate_from_supervision() {
    run_local(|| async {
        let (addr, server) = start_server_with_mock_llm_kernel_handle().await;
        let rc_root = server
            .kernel
            .vfs()
            .resolve_real_path_sync(std::path::Path::new(kaijutsu_types::paths::RC_ROOT))
            .expect("ephemeral kernel mounts /config/rc on a host directory");
        let auth_path = rc_root.join(PERFORMER).join("authority.toml");
        let existing = std::fs::read_to_string(&auth_path).unwrap();
        let updated = existing.replace("\"facade:shell\",", "\"facade:shell\",\n    \"test.request\",");
        assert_ne!(updated, existing, "expected performer authority.toml to contain facade:shell:\n{existing}");
        std::fs::write(&auth_path, updated).unwrap();
        let cfg_root = server
            .kernel
            .vfs()
            .resolve_real_path_sync(std::path::Path::new(kaijutsu_types::paths::CONFIG_ROOT))
            .expect("ephemeral kernel mounts /config/kernel on a host directory");
        std::fs::write(
            cfg_root.join("gate.toml"),
            "[global]\nallow = [\"test.request\"]\n",
        )
        .unwrap();
        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap().context_id;
        let requester = server.kernel_db.lock().context_holder(root).unwrap().unwrap();
        let sender = create_context(&kj, "sender").await.unwrap();
        let lead = create_context_with_rc_dir(&kj, "lead", "actor").await.unwrap();
        let worker = create_context(&kj, "worker").await.unwrap();
        let moved = kj.execute_kj_quiet(root, &["context", "set", "worker", "--supervisor", "lead"].map(String::from)).await.unwrap();
        assert_eq!(moved.exit_code, 0, "{}", moved.stderr);

        let id = InstanceId::new("test.request");
        let (notifications, _) = tokio::sync::broadcast::channel(1);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let db = server.kernel_db.clone();
        let inspect = Box::new(move |inv: &Invocation| {
            tx.send((inv.clone(), db.lock().preview_actor_request(inv, worker))).unwrap();
        });
        let probe = Probe { id: id.clone(), notifications, inspect };
        let broker = server.kernel.broker();
        broker.register(Arc::new(probe), InstancePolicy::for_kernel(&server.kernel)).await.unwrap();
        let mut binding = ContextToolBinding::with_instances(vec![id.clone()]);
        binding.grant(Capability::Facade("submit_input".into()));
        broker.set_binding(sender, binding).await.unwrap();
        let load = kaijutsu_kernel::mcp::loaded::load_payload(&id, vec!["inspect_request".into()]);
        server.kernel.blocks().insert_notification_block_as(sender, None, &load, "load", None).unwrap();
        let done = |reason: &str| StreamEvent::Done { stop_reason: Some(reason.into()), input_tokens: None, output_tokens: None, extra: None };
        let mock = MockClient::new("").with_scripted_stream(vec![
            vec![StreamEvent::ToolUse { id: "inspect".into(), name: "inspect_request".into(), input: serde_json::json!({}), signature: None }, done("tool_use")],
            vec![StreamEvent::TextStart, StreamEvent::TextDelta("observed".into()), StreamEvent::TextEnd, done("end_turn")],
        ]);
        server.kernel.llm().write().await.register("mock", Arc::new(Provider::Mock(mock)));
        kj.join_context(sender, "sender").await.unwrap();
        kj.prompt("observe requester", sender).await.unwrap();
        let (inv, request) = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.expect("tool call").unwrap();
        let request = request.unwrap().expect("the request was captured during the model turn");
        let waited = kj.execute_kj_quiet(root, &["wait", "sender", "--timeout", "10"].map(String::from)).await.unwrap();
        assert_eq!(waited.exit_code, 0, "{}", waited.stderr);
        let db = server.kernel_db.lock();
        let view = db.actor_request_routes(&request).unwrap();
        assert_eq!(Some(view.turn), inv.turn);
        assert_eq!(view.requester, requester);
        assert_ne!(view.requester, inv.actor_id);
        assert_eq!(Some(inv.actor_id), db.context_holder(sender).unwrap());
        assert_eq!(view.reply_to.unwrap().current_context, sender);
        assert_eq!(view.worker.unwrap().current_context, worker);
        assert_eq!(view.supervisor.unwrap().current_context, lead);
        assert!(db.get_turn(view.turn).unwrap().unwrap().ended_at.is_some());
        assert!(db.preview_actor_request(&inv, worker).unwrap().is_none(), "the old call cannot issue a second request after settlement");
    });
}
