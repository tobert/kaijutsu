use std::sync::Arc;

use kaijutsu_types::{BackendId, ContextId, SessionId};
use serde_json::{Value, json};

use super::*;
use crate::kernel_db::{BackendModelRow, BackendRow};
use crate::kj::test_helpers::{character_row, register_rooted_context, test_dispatcher};
use crate::mcp::{Broker, Capability, ContextToolBinding, InstancePolicy, ToolContent};

struct Fixture {
    _dispatcher: crate::kj::KjDispatcher,
    db: DbHandle,
    broker: Arc<Broker>,
    call: CallContext,
    other: CallContext,
    target: Value,
    model: BackendModelRow,
}

impl Fixture {
    async fn new() -> Self {
        let dispatcher = test_dispatcher().await;
        let db = dispatcher.kernel_db().clone();
        let steward = PrincipalId::new();
        let other = PrincipalId::new();
        let model = {
            let db = db.lock();
            for (id, name) in [(steward, "config-helper"), (other, "other-helper")] {
                db.insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: Some("steward".into()), ..character_row(id, name)
                }).unwrap();
            }
            let backend = db.upsert_backend(&BackendRow {
                backend_id: BackendId::new(), name: "local".into(), kind: "openai".into(),
                base_url: Some("https://backend.example.ts.net".into()),
                api_key_env: Some("FIXTURE_KEY".into()), api_key_file: Some("/work/key".into()),
                key_optional: false, request_timeout_secs: None, idle_timeout_secs: None,
                max_concurrent: None, created_at: 0, created_by: steward,
            }).unwrap();
            let model = BackendModelRow {
                backend_id: backend.backend_id, model_id: "example/small".into(),
                context_window: Some(8192), extra: Some(r#"{"private":"not-for-tool-output"}"#.into()),
                tunables: crate::kernel_db::ModelTunablesRow {
                    max_tokens: Some(1024), thinking_budget: Some(256), ..Default::default()
                },
                embedding_profile: None,
            };
            db.set_backend_model(&model).unwrap();
            model
        };
        let broker = Arc::new(Broker::new());
        broker.set_db(db.clone()).await;
        broker.register_silently(Arc::new(StewardConfig::new(db.clone(), steward)), InstancePolicy::default()).await.unwrap();
        let context = register_rooted_context(&dispatcher, Some("config-session"), steward);
        let other_context = register_rooted_context(&dispatcher, Some("other-session"), other);
        for context in [context, other_context] {
            broker.set_binding(context, binding(true)).await.unwrap();
        }
        let call = |context, actor| {
            CallContext::new(PrincipalId::new(), context, SessionId::new(), dispatcher.kernel_id())
                .with_actor(actor, None)
        };
        Self {
            db, broker, call: call(context, steward), other: call(other_context, other),
            target: json!({"kind":"model_defaults", "backend_id":model.backend_id, "model_id":model.model_id}),
            model, _dispatcher: dispatcher,
        }
    }

    async fn invoke(&self, ctx: &CallContext, tool: &str, arguments: Value) -> McpResult<KernelToolResult> {
        self.broker.call_tool(KernelCallParams {
            instance: InstanceId::new(INSTANCE), tool: tool.into(), arguments,
        }, ctx, CancellationToken::new()).await
    }

    async fn run(&self, tool: &str, arguments: Value) -> KernelToolResult {
        self.invoke(&self.call, tool, arguments).await.unwrap()
    }

    async fn roster(&self, ctx: &CallContext, context: ContextId) -> Vec<(String, KernelTool)> {
        self.broker.list_visible_tools(context, ctx).await.unwrap()
    }
}

fn binding(catalog: bool) -> ContextToolBinding {
    let mut binding = ContextToolBinding::new();
    binding.grant(Capability::Instance(InstanceId::new(INSTANCE)));
    if catalog { binding.grant(Capability::Catalog); }
    binding
}

fn result(result: KernelToolResult) -> Value {
    assert!(!result.is_error, "{:?}", result.content);
    let structured = result.structured.expect("structured configuration result");
    let [ToolContent::Text(text)] = result.content.as_slice() else {
        panic!("expected one text result: {:?}", result.content);
    };
    assert_eq!(serde_json::from_str::<Value>(text).unwrap(), structured);
    structured
}

fn refusal(result: McpResult<KernelToolResult>, needle: &str) {
    let text = match result {
        Err(err) => err.to_string(),
        Ok(result) => {
            assert!(result.is_error, "{:?}", result.content);
            assert!(result.structured.is_none());
            let [ToolContent::Text(text)] = result.content.as_slice() else {
                panic!("expected one refusal: {:?}", result.content);
            };
            text.clone()
        }
    };
    assert!(text.contains(needle), "expected {needle:?}: {text}");
}

#[tokio::test]
async fn discover_read_preview_only() {
    let f = Fixture::new().await;
    let listed = f.roster(&f.call, f.call.require_context().unwrap()).await;
    let mut names = listed.iter().map(|(_, tool)| tool.name.as_str()).collect::<Vec<_>>();
    names.sort_unstable();
    assert_eq!(names, [EDIT, READ]);
    for (_, tool) in listed {
        assert_eq!(tool.input_schema["type"], "object");
        assert!(!tool.input_schema.to_string().contains("\"path\""));
        assert!(!tool.input_schema.to_string().contains("\"argv\""));
    }
    let discovery = result(f.run(READ, json!({"operation":"discover"})).await);
    assert_eq!(discovery, json!({"models":[{"target":f.target, "backend_label":"local"}], "next_after":null}));
    let read = result(f.run(READ, json!({"operation":"read","target":discovery["models"][0]["target"]})).await);
    let revision = read["revision"].as_str().expect("snapshot revision");
    assert_eq!(read, json!({"target":f.target,"backend_label":"local","revision":revision,
        "defaults":{"context_window":8192,"max_tokens":1024,"thinking_budget":256}}));
    let preview = result(f.run(EDIT, json!({"target":f.target,"revision":revision,
        "change":{"field":"max_tokens","value":2048}})).await);
    assert_eq!(preview, json!({"status":"preview_only","target":f.target,"backend_label":"local","revision":revision,
        "before":read["defaults"], "after":{"context_window":8192,"max_tokens":2048,"thinking_budget":256}}));
    assert_eq!(f.db.lock().list_backend_models(f.model.backend_id).unwrap(), [f.model.clone()]);
    assert!(f.db.lock().list_unresolved_asks().unwrap().is_empty());
    assert_eq!(result(f.run(READ, json!({"operation":"read","target":f.target})).await), read);
}

#[tokio::test]
async fn discovery_is_bounded_and_unknown_tokens_are_not_guessed() {
    let f = Fixture::new().await;
    {
        let db = f.db.lock();
        for i in 0..9 {
            db.set_backend_model(&BackendModelRow {
                model_id: format!("example/model-{i}"), context_window: None,
                tunables: Default::default(), ..f.model.clone()
            }).unwrap();
        }
        db.set_backend_model(&BackendModelRow { model_id: "z".repeat(300), ..f.model.clone() }).unwrap();
        db.set_backend_model(&BackendModelRow { model_id: "example/\ncontrol".into(), ..f.model.clone() }).unwrap();
    }
    let first = result(f.run(READ, json!({"operation":"discover"})).await);
    assert_eq!(first["models"].as_array().unwrap().len(), 8);
    assert_eq!(first["next_after"], first["models"][7]["target"]);
    assert_eq!(first["next_after"]["model_id"], "example/model-7");
    let last = result(f.run(READ, json!({"operation":"discover","after":first["next_after"]})).await);
    assert_eq!(last["models"].as_array().unwrap().len(), 2);
    assert_eq!(last["models"][0]["target"]["model_id"], "example/model-8");
    assert!(last["next_after"].is_null());
    let target = &first["models"][0]["target"];
    let read = result(f.run(READ, json!({"operation":"read","target":target})).await);
    assert_eq!(read["defaults"], json!({"context_window":null,"max_tokens":null,"thinking_budget":null}));
    refusal(Ok(f.run(EDIT, json!({"target":target,"revision":read["revision"],
        "change":{"field":"max_tokens","value":1024}})).await), "context window is unknown");
}

#[tokio::test]
async fn stale_cross_target_and_out_of_scope_inputs_fail_closed() {
    let f = Fixture::new().await;
    let read = result(f.run(READ, json!({"operation":"read","target":f.target})).await);
    let mut other = f.model.clone();
    other.model_id = "example/medium".into();
    f.db.lock().set_backend_model(&other).unwrap();
    let mut other_target = f.target.clone();
    other_target["model_id"] = json!(other.model_id);
    let edit = |target: &Value, tokens: i64| json!({"target":target,"revision":read["revision"],
        "change":{"field":"max_tokens","value":tokens}});
    refusal(Ok(f.run(EDIT, edit(&other_target, 2048)).await), "changed; run config_read");
    for (tokens, needle) in [(0, "positive"), (8192, "context window"), (256, "thinking budget"), (1024, "already")] {
        refusal(Ok(f.run(EDIT, edit(&f.target, tokens)).await), needle);
    }
    for (tool, args) in [
        (READ, json!({"operation":"discover","path":"/work/settings.toml"})),
        (READ, json!({"operation":"read","target":{"kind":"arbitrary_file","path":"/work/settings.toml"}})),
        (EDIT, json!({"target":f.target,"revision":read["revision"],"change":{"field":"extra","value":1}})),
        (EDIT, json!({"target":f.target,"revision":read["revision"],"change":{"field":"max_tokens","value":2048},"argv":[]})),
    ] {
        refusal(f.invoke(&f.call, tool, args).await, "invalid params");
    }
    let mut changed = f.model.clone();
    changed.tunables.thinking_budget = Some(512);
    f.db.lock().set_backend_model(&changed).unwrap();
    refusal(Ok(f.run(EDIT, edit(&f.target, 2048)).await), "changed; run config_read");
    f.db.lock().delete_backend_model(f.model.backend_id, &f.model.model_id).unwrap();
    refusal(Ok(f.run(EDIT, edit(&f.target, 2048)).await), "no existing model defaults");
}

#[tokio::test]
async fn authority_is_pinned_to_the_performer_not_rc_or_requester() {
    let f = Fixture::new().await;
    let context = f.call.require_context().unwrap();
    let mut impostor = f.other.clone();
    impostor.inv.actor_id = f.call.inv.actor_id;
    let mut borrowed = f.call.clone();
    borrowed.inv.actor_id = f.other.inv.actor_id;
    borrowed.inv.principal_id = f.call.inv.actor_id;
    for ctx in [&f.other, &impostor, &borrowed] {
        assert!(f.roster(ctx, ctx.require_context().unwrap()).await.is_empty());
        for tool in [READ, EDIT] {
            refusal(f.invoke(ctx, tool, json!({})).await, "configured Steward performer");
        }
    }
    f.broker.set_binding(context, binding(false)).await.unwrap();
    assert!(f.roster(&f.call, context).await.is_empty());
    refusal(f.invoke(&f.call, READ, json!({"operation":"discover"})).await, "effective catalog");
}
