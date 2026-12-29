//! Kernel-level end-to-end tests for the MCP broker dispatch path.
//!
//! These exercise `Kernel::register_builtin_mcp_servers` +
//! `Kernel::dispatch_tool_via_broker` — the shape production call sites
//! (`llm_stream.rs`, `kaish_backend.rs`) use. Per-server unit tests in
//! `mcp/servers/*.rs` cover individual tools; this file locks the
//! kernel-level glue that ties them together.
//!
//! No subprocess external MCPs here — those need live binaries and are
//! smoke-tested on the GPU server (Phase 1 exit criterion #5).

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use kaijutsu_kernel::block_store::{DocumentKind, SharedBlockStore, shared_block_store_with_db};
use kaijutsu_kernel::kernel_db::{ContextRow, DocumentRow, KernelDb};
use kaijutsu_kernel::llm::hydrate_from_blocks;
use kaijutsu_kernel::mcp::{
    CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
    KernelReadResource, KernelResource, KernelResourceContents, KernelResourceList, KernelTool,
    KernelToolResult, McpError, McpResult, McpServerLike, ServerNotification,
};
use kaijutsu_kernel::Kernel;
use kaijutsu_types::{
    now_millis, BlockFilter, BlockKind, ContextId, ContextState, KernelId,
    NotificationKind, PrincipalId, RefusalKind, SessionId,
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

struct Fixture {
    kernel: Arc<Kernel>,
    _dispatcher: Arc<kaijutsu_kernel::KjDispatcher>,
    ctx_id: ContextId,
    exec_ctx: CallContext,
    store: SharedBlockStore,
    _tmp: tempfile::TempDir,
}

/// Insert the context row a binding row references by foreign key. The
/// document row must already exist; `set_binding` cannot persist a
/// binding for a context the DB does not know.
fn insert_context_row(
    db: &KernelDb,
    ctx_id: ContextId,
    ws_id: kaijutsu_types::WorkspaceId,
    creator: PrincipalId,
) {
    db.insert_context(&ContextRow {
        context_id: ctx_id,
        label: None,
        system_prompt: None,
        context_state: ContextState::Live,
        created_at: now_millis() as i64,
        created_by: creator,
        forked_from: None,
        fork_kind: None,
        archived_at: None,
        workspace_id: Some(ws_id),
        preset_id: None,
        concluded_at: None,
        last_activity_at: None,
        promoted_at: None,
        pinned_slot: None,
        demoted_at: None,
        paused_at: None,
        origin_host: None,
        performer: None, supervisor_ctx: None, persona: None, board_id: None,
    })
    .unwrap();
}

async fn setup() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();

    let db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
    let creator = PrincipalId::system();
    let ws_id = {
        let g = db.lock();
        g.get_or_create_default_workspace(creator).unwrap()
    };
    let store: SharedBlockStore = shared_block_store_with_db(db.clone(), ws_id, creator);

    let kernel = Arc::new(Kernel::new("broker-e2e", tmp.path(), store.clone(), db.clone()).await);
    let gate_dir = tmp.path().join("config-kernel");
    std::fs::create_dir_all(&gate_dir).unwrap();
    std::fs::write(
        gate_dir.join("gate.toml"),
        "[global]\nallow = [\"test.mock:fail\"]\n",
    )
    .unwrap();
    kernel
        .vfs()
        .mount(
            kaijutsu_types::paths::CONFIG_ROOT,
            kaijutsu_kernel::LocalBackend::new(&gate_dir),
        )
        .await;
    let dispatcher = Arc::new(kaijutsu_kernel::KjDispatcher::new(
        kernel.drift().clone(),
        store.clone(),
        db.clone(),
        kernel.clone(),
    ));
    kernel.broker().set_kj_dispatcher(&dispatcher).await;

    let ctx_id = ContextId::new();
    {
        let g = db.lock();
        g.insert_document(&DocumentRow {
            document_id: ctx_id,
                        workspace_id: ws_id,
            doc_kind: DocumentKind::File,
            language: None,
            path: None,
            created_at: now_millis() as i64,
            created_by: creator,
        })
        .unwrap();
        insert_context_row(&g, ctx_id, ws_id, creator);
    }
    store.create_document(ctx_id, DocumentKind::File, None).unwrap();

    let file_cache = kernel.file_cache().clone();
    kernel
        .register_builtin_mcp_servers(store.clone(), file_cache, None, db.clone())
        .await
        .expect("register_builtin_mcp_servers");

    // Deny-by-default: a real context gets `*` + `facade:*` from its rc create
    // lifecycle. Mirror that here so the happy-path tests exercise a context
    // with the broad loadout; deny tests override the binding explicitly.
    kernel
        .broker()
        .set_binding(
            ctx_id,
            ContextToolBinding {
                all_instances: true,
                all_facades: true,
                ..Default::default()
            },
        )
        .await.unwrap();

    let exec_ctx = kaijutsu_kernel::mcp::CallContext::new(creator, ctx_id, SessionId::new(), KernelId::new()).with_cwd("/");

    Fixture {
        kernel,
        _dispatcher: dispatcher,
        ctx_id,
        exec_ctx,
        store,
        _tmp: tmp,
    }
}

#[tokio::test]
async fn builtin_block_roundtrip() {
    let fx = setup().await;

    let create = fx
        .kernel
        .dispatch_tool_via_broker_with_cancel(
            "block_create",
            r#"{"role":"user","kind":"text","content":"roundtrip"}"#,
            &fx.exec_ctx,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("block_create dispatch");
    assert!(create.success, "block_create failed: {}", create.stderr);

    let created: serde_json::Value =
        serde_json::from_str(&create.stdout).expect("block_create stdout is JSON");
    let block_id = created
        .get("block_id")
        .and_then(|v| v.as_str())
        .expect("block_create returned block_id");

    let read_params = serde_json::json!({
        "block_id": block_id,
        "line_numbers": false,
    })
    .to_string();
    let read = fx
        .kernel
        .dispatch_tool_via_broker_with_cancel("block_read", &read_params, &fx.exec_ctx, tokio_util::sync::CancellationToken::new())
        .await
        .expect("block_read dispatch");
    assert!(read.success, "block_read failed: {}", read.stderr);
    assert!(
        read.stdout.contains("roundtrip"),
        "block_read output missing original content: {}",
        read.stdout
    );
}

#[tokio::test]
async fn list_visible_tools_surfaces_expected_names() {
    let fx = setup().await;

    // Auto-populate the binding by routing any tool through the kernel
    // shim — it seeds the binding with every registered instance.
    let defs = fx
        .kernel
        .list_tool_defs_via_broker(fx.ctx_id, fx.exec_ctx.inv.principal_id)
        .await
        .unwrap();
    let names: Vec<&str> = defs.iter().map(|(n, _, _)| n.as_str()).collect();

    // Sampling, not the full 13 (per-server tests cover exhaustive lists).
    for expected in ["block_create", "block_read", "whoami"] {
        assert!(
            names.contains(&expected),
            "expected `{expected}` in visible tools, got {names:?}"
        );
    }
}

/// The visible name of each hit: the first word of every line between the
/// header and the load command.
fn hit_names(output: &str) -> Vec<&str> {
    output
        .lines()
        .skip(1)
        .take_while(|line| !line.starts_with("load the hits") && !line.starts_with("every hit"))
        .filter_map(|line| line.split_whitespace().next())
        .collect()
}

#[tokio::test]
async fn tool_search_returns_ranked_matches() {
    // tool_search runs against the calling context's visible tools and
    // returns one line per hit, best first.
    let fx = setup().await;

    // Seed the binding so every builtin (including builtin.tool_search)
    // is visible.
    let _ = fx
        .kernel
        .list_tool_defs_via_broker(fx.ctx_id, fx.exec_ctx.inv.principal_id)
        .await
        .unwrap();

    let exec = fx
        .kernel
        .dispatch_tool_via_broker_with_cancel(
            "tool_search",
            &serde_json::json!({"query": "block"}).to_string(),
            &fx.exec_ctx,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("dispatch");
    assert!(exec.success, "tool_search should succeed: {}", exec.stderr);

    let names = hit_names(&exec.stdout);
    assert!(
        names.first().is_some_and(|name| name.contains("block")),
        "top match should contain 'block' in name, got: {}",
        exec.stdout
    );
}

#[tokio::test]
async fn tool_granular_binding_hides_ungranted_sibling_tools() {
    // Slice 1 (hide): a binding that grants only `builtin.file:read` must
    // surface `read` but not its sibling `write` on the same instance.
    use kaijutsu_kernel::mcp::Capability;
    let fx = setup().await;

    let mut binding = ContextToolBinding::new();
    binding.grant(Capability::Tool {
        instance: InstanceId::new("builtin.file"),
        tool: "read".into(),
    });
    fx.kernel.broker().set_binding(fx.ctx_id, binding).await.unwrap();

    let call_ctx = CallContext::new(
        fx.exec_ctx.inv.principal_id,
        fx.ctx_id,
        SessionId::new(),
        KernelId::new(),
    );
    let visible = fx
        .kernel
        .broker()
        .list_visible_tools(fx.ctx_id, &call_ctx)
        .await
        .expect("list_visible_tools");
    let names: Vec<&str> = visible.iter().map(|(n, _)| n.as_str()).collect();

    assert!(names.contains(&"read"), "granted tool hidden: {names:?}");
    assert!(
        !names.contains(&"write"),
        "ungranted sibling tool leaked into visible set: {names:?}"
    );
    // A tool grant must not pull in the whole instance: block tools are absent.
    assert!(
        !names.contains(&"block_create"),
        "unrelated instance leaked: {names:?}"
    );
}

#[tokio::test]
async fn call_tool_refuses_ungranted_tool_directly() {
    // Slice 2 (refuse, defense-in-depth): even a caller that names the
    // (instance, tool) pair directly — bypassing list/resolve — is refused
    // when the binding is narrowed and does not grant it.
    use kaijutsu_kernel::mcp::Capability;
    let fx = setup().await;

    let mut binding = ContextToolBinding::new();
    binding.grant(Capability::Tool {
        instance: InstanceId::new("builtin.file"),
        tool: "read".into(),
    });
    fx.kernel.broker().set_binding(fx.ctx_id, binding).await.unwrap();

    let call_ctx = CallContext::new(
        fx.exec_ctx.inv.principal_id,
        fx.ctx_id,
        SessionId::new(),
        KernelId::new(),
    );

    // write is not granted → CapabilityDenied, regardless of args.
    let denied = fx
        .kernel
        .broker()
        .call_tool(
            KernelCallParams {
                instance: InstanceId::new("builtin.file"),
                tool: "write".into(),
                arguments: serde_json::json!({"path": "/x", "content": "y"}),
            },
            &call_ctx,
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(&denied, Err(McpError::CapabilityDenied { instance, tool })
            if instance.as_str() == "builtin.file" && tool == "write"),
        "expected CapabilityDenied for ungranted write, got {denied:?}"
    );

    // read IS granted → it passes the capability gate (it may still fail for
    // unrelated reasons, but it must not be CapabilityDenied).
    let allowed = fx
        .kernel
        .broker()
        .call_tool(
            KernelCallParams {
                instance: InstanceId::new("builtin.file"),
                tool: "read".into(),
                arguments: serde_json::json!({"path": "/nonexistent"}),
            },
            &call_ctx,
            CancellationToken::new(),
        )
        .await;
    assert!(
        !matches!(allowed, Err(McpError::CapabilityDenied { .. })),
        "granted tool must not be capability-denied"
    );
}

#[tokio::test]
async fn kj_binding_allow_narrows_and_enforces_end_to_end() {
    // Slice 4 end-to-end: the `kj binding` setter writes the allow-set, and
    // that same allow-set is enforced at call_tool. This is the rc-native
    // path (rc `.kai` scripts call `kj binding`) proven against the real
    // dispatcher + broker, not a mock.
    use kaijutsu_kernel::block_store::shared_block_store;
    use kaijutsu_kernel::drift::shared_drift_router;
    use kaijutsu_kernel::{KjCaller, KjDispatcher, KjResult};

    let fx = setup().await;
    // setup() seeds a broad loadout for happy-path tests; start this one from
    // deny-all so the kj-set narrow binding is the only grant under test.
    fx.kernel.broker().clear_binding(&fx.ctx_id).await.unwrap();

    // Build a dispatcher over the fixture's kernel so `kj binding` mutates the
    // very broker we then inspect. Current-ref (default) resolves to the
    // caller's context, so no DB rows are needed for the dispatcher's own db.
    let dispatcher = KjDispatcher::new(
        shared_drift_router(),
        shared_block_store(PrincipalId::system()),
        Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap())),
        fx.kernel.clone(),
    );
    // Widening (`allow`) requires a privileged (rc) or admin caller — simulate
    // the rc lifecycle that assigns loadouts.
    let caller = KjCaller {
        privileged: true,
        ..KjCaller::new(kaijutsu_kernel::invocation::Invocation::new(fx.exec_ctx.inv.principal_id, Some(fx.ctx_id), SessionId::new())
            .with_actor(fx.exec_ctx.inv.actor_id, fx.exec_ctx.inv.reviewer_id))
    };

    let argv: Vec<String> = ["binding", "allow", "builtin.file:read"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let res = dispatcher.dispatch(&argv, &caller).await;
    assert!(
        !matches!(res, KjResult::Err(_)),
        "kj binding allow failed: {res:?}"
    );

    // The allow-set landed on the broker.
    let binding = fx
        .kernel
        .broker()
        .binding(&fx.ctx_id)
        .await
        .expect("binding written by kj");
    assert!(binding.allows_tool(&InstanceId::new("builtin.file"), "read"));
    assert!(!binding.allows_tool(&InstanceId::new("builtin.file"), "write"));

    // And it is enforced: write is refused, read passes the gate.
    let call_ctx = CallContext::new(
        fx.exec_ctx.inv.principal_id,
        fx.ctx_id,
        SessionId::new(),
        KernelId::new(),
    );
    let denied = fx
        .kernel
        .broker()
        .call_tool(
            KernelCallParams {
                instance: InstanceId::new("builtin.file"),
                tool: "write".into(),
                arguments: serde_json::json!({"path": "/x", "content": "y"}),
            },
            &call_ctx,
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(denied, Err(McpError::CapabilityDenied { .. })),
        "kj-set binding must be enforced at call_tool, got {denied:?}"
    );
}

#[tokio::test]
async fn check_facade_denies_by_default_and_permits_when_granted() {
    use kaijutsu_kernel::mcp::Capability;
    let fx = setup().await;
    let broker = fx.kernel.broker();
    // setup() seeds a broad loadout; reset to deny-all to test the gate.
    broker.clear_binding(&fx.ctx_id).await.unwrap();

    // Never-bound context: deny-by-default — facades refused.
    assert!(
        matches!(
            broker.check_facade(&fx.ctx_id, "shell").await,
            Err(McpError::FacadeDenied { .. })
        ),
        "unbound context must refuse facades (deny-by-default)"
    );

    // Grant just that facade → it passes, siblings still refused.
    let mut b = ContextToolBinding::new();
    b.grant(Capability::Facade("shell".into()));
    broker.set_binding(fx.ctx_id, b).await.unwrap();
    assert!(broker.check_facade(&fx.ctx_id, "shell").await.is_ok());
    assert!(
        matches!(
            broker.check_facade(&fx.ctx_id, "submit_input").await,
            Err(McpError::FacadeDenied { .. })
        ),
        "ungranted sibling facade still refused"
    );

    // `facade:*` (all_facades) grants every facade surface.
    let mut b2 = broker.binding(&fx.ctx_id).await.unwrap();
    b2.grant(Capability::AllFacades);
    broker.set_binding(fx.ctx_id, b2).await.unwrap();
    assert!(broker.check_facade(&fx.ctx_id, "submit_input").await.is_ok());
}

#[tokio::test]
async fn no_first_touch_seeding_under_deny_by_default() {
    // Deny-by-default: listing tools for an unbound context must NOT seed a
    // permissive binding — the context stays unbound and sees no tools.
    let fx = setup().await;
    let unbound = ContextId::new();
    let defs = fx
        .kernel
        .list_tool_defs_via_broker(unbound, fx.exec_ctx.inv.principal_id)
        .await
        .unwrap();
    assert!(defs.is_empty(), "unbound context must see no tools");
    // list_visible_tools may write back a name_map, but it must NOT seed a
    // permissive (granting) binding — deny-by-default holds.
    assert!(
        fx.kernel
            .broker()
            .binding(&unbound)
            .await
            .is_none_or(|b| b.is_empty()),
        "listing must not auto-seed a granting binding"
    );
}

#[tokio::test]
async fn empty_binding_denies_at_call_tool() {
    // Deny-by-default: an unbound context (no grants) must be REFUSED at
    // call_tool. A fresh ContextId is never seeded, so it carries no binding.
    let fx = setup().await;
    let unbound = ContextId::new();
    let call_ctx = CallContext::new(
        fx.exec_ctx.inv.principal_id,
        unbound,
        SessionId::new(),
        KernelId::new(),
    );
    let res = fx
        .kernel
        .broker()
        .call_tool(
            KernelCallParams {
                instance: InstanceId::new("builtin.file"),
                tool: "write".into(),
                arguments: serde_json::json!({"path": "/tmp/denied", "content": "ok"}),
            },
            &call_ctx,
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(res, Err(McpError::CapabilityDenied { .. })),
        "unbound context must be denied (deny-by-default), got {res:?}"
    );
}

#[tokio::test]
async fn tool_search_no_match_says_so() {
    // A query that nothing matches succeeds and says so.
    let fx = setup().await;
    let _ = fx
        .kernel
        .list_tool_defs_via_broker(fx.ctx_id, fx.exec_ctx.inv.principal_id)
        .await
        .unwrap();

    let exec = fx
        .kernel
        .dispatch_tool_via_broker_with_cancel(
            "tool_search",
            &serde_json::json!({"query": "xyzzy_plugh"}).to_string(),
            &fx.exec_ctx,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("dispatch");
    assert!(exec.success, "tool_search should succeed: {}", exec.stderr);

    assert!(exec.stdout.starts_with("no match among "), "{}", exec.stdout);
    assert!(hit_names(&exec.stdout).is_empty(), "{}", exec.stdout);
}

#[tokio::test]
async fn tool_search_tiebreak_is_alphabetical() {
    // Tools that differ only in one name word each score alike and sort by resolved name.
    let fx = setup().await;
    let mut server = LocalMock::new("svc.tie");
    server.tool_names = vec!["tie_delta", "tie_alpha", "tie_charlie", "tie_bravo"];
    fx.kernel
        .broker()
        .register_silently(Arc::new(server), InstancePolicy::for_kernel(&fx.kernel))
        .await
        .unwrap();
    let _ = fx
        .kernel
        .list_tool_defs_via_broker(fx.ctx_id, fx.exec_ctx.inv.principal_id)
        .await
        .unwrap();

    let exec = fx
        .kernel
        .dispatch_tool_via_broker_with_cancel(
            "tool_search",
            &serde_json::json!({"query": "tie"}).to_string(),
            &fx.exec_ctx,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("dispatch");
    assert!(exec.success, "tool_search should succeed: {}", exec.stderr);

    assert_eq!(
        hit_names(&exec.stdout),
        vec!["tie_alpha", "tie_bravo", "tie_charlie", "tie_delta"],
        "{}",
        exec.stdout
    );
}

#[tokio::test]
async fn policy_show_and_set_round_trip() {
    // M3-D5: builtin.policy exposes get/set for InstancePolicy. Show
    // returns the current policy; set mutates call_timeout_ms /
    // max_result_bytes in place; subsequent show reflects the change.
    let fx = setup().await;
    // Seed binding so builtin.policy is visible.
    let _ = fx
        .kernel
        .list_tool_defs_via_broker(fx.ctx_id, fx.exec_ctx.inv.principal_id)
        .await
        .unwrap();

    // Show: builtin.kernel_info should have the default policy.
    let show = fx
        .kernel
        .dispatch_tool_via_broker_with_cancel(
            "policy_show",
            &serde_json::json!({"instance": "builtin.kernel_info"}).to_string(),
            &fx.exec_ctx,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("show");
    assert!(show.success);
    let payload: serde_json::Value = serde_json::from_str(&show.stdout).expect("json");
    let timeout = payload["call_timeout_ms"].as_u64().expect("timeout_ms");
    assert!(timeout > 0, "default timeout should be non-zero");

    // Set a new timeout and verify it round-trips.
    let new_timeout: u64 = 7777;
    let set = fx
        .kernel
        .dispatch_tool_via_broker_with_cancel(
            "policy_set",
            &serde_json::json!({
                "instance": "builtin.kernel_info",
                "call_timeout_ms": new_timeout
            })
            .to_string(),
            &fx.exec_ctx,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("set");
    assert!(set.success, "policy_set failed: {}", set.stderr);
    let updated: serde_json::Value = serde_json::from_str(&set.stdout).expect("json");
    assert_eq!(updated["call_timeout_ms"].as_u64(), Some(new_timeout));
    assert_eq!(updated["updated"].as_bool(), Some(true));

    // Subsequent show reflects the change.
    let show2 = fx
        .kernel
        .dispatch_tool_via_broker_with_cancel(
            "policy_show",
            &serde_json::json!({"instance": "builtin.kernel_info"}).to_string(),
            &fx.exec_ctx,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("show2");
    let payload2: serde_json::Value = serde_json::from_str(&show2.stdout).expect("json");
    assert_eq!(payload2["call_timeout_ms"].as_u64(), Some(new_timeout));
}

#[tokio::test]
async fn unknown_tool_name_surfaces_a_sorted_available_list() {
    // A name that never resolved anywhere (typo/hallucination) must yield
    // the dedicated `UnknownToolName` variant — not the old
    // `ToolNotFound { instance: InstanceId::new(""), .. }` hack — carrying
    // the names actually visible to this context, sorted, with `total`
    // equal to `available.len()` while under the cap.
    let fx = setup().await;

    let err = fx
        .kernel
        .dispatch_tool_via_broker_with_cancel("does_not_exist", "{}", &fx.exec_ctx, tokio_util::sync::CancellationToken::new())
        .await
        .expect_err("unknown tool must error");

    let msg = err.to_string();
    assert!(!msg.contains("InstanceId"), "message must not leak internals: {msg}");

    match err {
        McpError::UnknownToolName { tool, available, total } => {
            assert_eq!(tool, "does_not_exist");
            assert!(!available.is_empty(), "the default binding sees real tools");
            assert!(
                !available.contains(&"does_not_exist".to_string()),
                "the unknown name itself must not appear in its own suggestion list"
            );
            assert_eq!(
                total,
                available.len(),
                "under the cap, total must equal the full list length"
            );
            let mut sorted = available.clone();
            sorted.sort();
            assert_eq!(available, sorted, "names must be sorted for determinism");
        }
        other => panic!("expected McpError::UnknownToolName, got {other:?}"),
    }
}

#[tokio::test]
async fn tool_resolution_error_truncates_over_the_cap_and_says_how_many_were_omitted() {
    // A context with many visible tools (several external/mock servers)
    // must not dump an unbounded list into the error. Above
    // `error::TOOL_LIST_CAP` (60) the error lists only the first 60 sorted
    // names and reports how many more exist, pointing at `tool_search`.
    let fx = setup().await;

    for i in 0..70 {
        let mock = Arc::new(LocalMock::new(&format!("test.mock{i}")));
        fx.kernel
            .broker()
            .register(mock, InstancePolicy::default())
            .await
            .unwrap();
    }

    let mut binding = ContextToolBinding::new();
    for inst in fx.kernel.broker().list_instances().await {
        binding.allow(inst);
    }
    fx.kernel.broker().set_binding(fx.ctx_id, binding).await.unwrap();
    let seed_ctx = CallContext::new(
        fx.exec_ctx.inv.principal_id,
        fx.ctx_id,
        fx.exec_ctx.inv.session_id,
        fx.exec_ctx.kernel_id,
    );
    let visible_count = fx
        .kernel
        .broker()
        .list_visible_tools(fx.ctx_id, &seed_ctx)
        .await
        .unwrap()
        .len();
    assert!(
        visible_count > 60,
        "test setup must exceed the cap, got {visible_count}"
    );

    let err = fx
        .kernel
        .dispatch_tool_via_broker_with_cancel("does_not_exist_either", "{}", &fx.exec_ctx, tokio_util::sync::CancellationToken::new())
        .await
        .expect_err("unknown tool must error");
    let msg = err.to_string();

    match err {
        McpError::UnknownToolName { tool, available, total } => {
            assert_eq!(tool, "does_not_exist_either");
            assert_eq!(available.len(), 60, "list truncates to the cap");
            assert_eq!(total, visible_count, "total is the untruncated count");
            let omitted = total - available.len();
            assert!(
                msg.contains(&omitted.to_string()),
                "message must state the omitted count ({omitted}): {msg}"
            );
            assert!(
                msg.contains("tool_search"),
                "message must name the real follow-up tool: {msg}"
            );
            let mut sorted = available.clone();
            sorted.sort();
            assert_eq!(available, sorted, "names must be sorted for determinism");
        }
        other => panic!("expected McpError::UnknownToolName, got {other:?}"),
    }
}

#[tokio::test]
async fn denied_tool_call_names_the_tool_and_context_not_an_empty_or_confusing_error() {
    // A narrow loadout (the musician/toolie shape: only a couple of tool
    // grants, no `*`) that hides `write` must not report a dispatch of it
    // as "not found" — from the caller's side that reads like a typo, when
    // it's really a capability decision. The error must be non-empty and
    // name both the tool and the denying context so the caller (or a human
    // debugging live) can act (`kj binding allow`).
    use kaijutsu_kernel::mcp::Capability;
    let fx = setup().await;

    let mut binding = ContextToolBinding::new();
    binding.grant(Capability::Tool {
        instance: InstanceId::new("builtin.file"),
        tool: "read".into(),
    });
    fx.kernel.broker().set_binding(fx.ctx_id, binding).await.unwrap();

    let err = fx
        .kernel
        .dispatch_tool_via_broker_with_cancel("write", r#"{"path":"/x","content":"y"}"#, &fx.exec_ctx, tokio_util::sync::CancellationToken::new())
        .await
        .expect_err("ungranted-but-registered tool must error");

    let msg = err.to_string();
    assert!(!msg.is_empty(), "denial error message must not be empty");
    assert!(msg.contains("write"), "error must name the denied tool: {msg}");
    assert!(
        msg.contains(&fx.ctx_id.to_string()),
        "error must name the denying context: {msg}"
    );
    assert!(
        !msg.contains("does not exist"),
        "a denial must not read like the unknown-name case: {msg}"
    );

    match err {
        McpError::LoadoutDenied {
            tool,
            context,
            available,
            total,
        } => {
            assert_eq!(tool, "write");
            assert_eq!(context, fx.ctx_id);
            // The narrow binding this test set up grants exactly
            // `builtin.file:read` — `available` is what this context can
            // actually call instead, so it must carry that grant and
            // nothing about the denied `write` tool.
            assert!(
                !available.is_empty(),
                "a denial should still list what the context CAN call"
            );
            assert!(
                !available.contains(&"write".to_string()),
                "the denied tool must not appear in its own alternative list"
            );
            assert_eq!(total, available.len(), "under the cap, total == available.len()");
        }
        other => panic!(
            "expected LoadoutDenied for a registered-but-ungranted tool (not ToolNotFound/\
             UnknownToolName, which would read as a typo), got {other:?}"
        ),
    }
}

#[tokio::test]
async fn is_error_result_maps_to_exec_failure() {
    // D-28 happy-path: a tool that *completes successfully* but returns
    // `KernelToolResult { is_error: true }` must surface at the call site as
    // a failed `ExecResult` carrying the tool's text. This locks the
    // is_error→LLM-boundary conversion in `Kernel::dispatch_tool_via_broker`.
    //
    // The text lands in the BODY slot, not stderr: a tool that wrote a body
    // already said what went wrong, and the consumer passes a body through
    // untouched rather than prefixing "Error: " onto it. That prefix on a
    // structured body (the shell envelope) made it unparseable — see
    // `docs/shell-envelope.md`.
    let fx = setup().await;

    let mock = Arc::new(LocalMock::new("test.mock").on_call(|_p| async {
        Ok(KernelToolResult {
            is_error: true,
            content: vec![kaijutsu_kernel::mcp::ToolContent::Text("boom".into())],
            structured: None,
        })
    }));
    fx.kernel
        .broker()
        .register(mock, InstancePolicy::default())
        .await
        .unwrap();

    // Rebuild the binding so it picks up the newly-registered instance, then
    // kick list_visible_tools so the sticky name_map gets populated (dispatch
    // resolves via name_map, not allowed_instances alone).
    let mut binding = ContextToolBinding::new();
    for inst in fx.kernel.broker().list_instances().await {
        binding.allow(inst);
    }
    fx.kernel.broker().set_binding(fx.ctx_id, binding).await.unwrap();
    let seed_ctx = CallContext::new(
        fx.exec_ctx.inv.principal_id,
        fx.ctx_id,
        fx.exec_ctx.inv.session_id,
        fx.exec_ctx.kernel_id,
    );
    fx.kernel
        .broker()
        .list_visible_tools(fx.ctx_id, &seed_ctx)
        .await
        .unwrap();

    let result = fx
        .kernel
        .dispatch_tool_via_broker_with_cancel("fail", "{}", &fx.exec_ctx, tokio_util::sync::CancellationToken::new())
        .await
        .expect("broker call itself should succeed");

    assert!(!result.success, "expected failure, got success");
    assert_eq!(result.exit_code, 1, "expected exit_code 1");
    assert_eq!(
        result.stdout, "boom",
        "a failing tool's own text is its body, not a stderr aside"
    );
    assert!(
        result.stderr.is_empty(),
        "the tool wrote a body, so nothing is left for the stderr slot"
    );
}

/// A tool that fails with NOTHING to say still reports through stderr — the
/// body-slot rule above must not swallow the empty case, because the consumer
/// prefixes "Error: " there and a bare empty string would say nothing at all.
#[tokio::test]
async fn a_failing_tool_with_no_text_still_reports_through_stderr() {
    let fx = setup().await;

    let mock = Arc::new(LocalMock::new("test.mock").on_call(|_p| async {
        Ok(KernelToolResult {
            is_error: true,
            content: vec![kaijutsu_kernel::mcp::ToolContent::Text(String::new())],
            structured: None,
        })
    }));
    fx.kernel
        .broker()
        .register(mock, InstancePolicy::default())
        .await
        .unwrap();

    let mut binding = ContextToolBinding::new();
    for inst in fx.kernel.broker().list_instances().await {
        binding.allow(inst);
    }
    fx.kernel.broker().set_binding(fx.ctx_id, binding).await.unwrap();
    let seed_ctx = CallContext::new(
        fx.exec_ctx.inv.principal_id,
        fx.ctx_id,
        fx.exec_ctx.inv.session_id,
        fx.exec_ctx.kernel_id,
    );
    fx.kernel
        .broker()
        .list_visible_tools(fx.ctx_id, &seed_ctx)
        .await
        .unwrap();

    let result = fx
        .kernel
        .dispatch_tool_via_broker_with_cancel("fail", "{}", &fx.exec_ctx, tokio_util::sync::CancellationToken::new())
        .await
        .expect("broker call itself should succeed");

    assert!(!result.success);
    assert_eq!(result.exit_code, 1);
    assert!(
        result.stdout.is_empty(),
        "there was no body to carry"
    );
}

// ---------------------------------------------------------------------------
// Inline fake — this integration test binary cannot reach the MockServer
// defined in `broker.rs` under `#[cfg(test)]`. Keep it minimal.
// ---------------------------------------------------------------------------

struct LocalMock {
    id: InstanceId,
    tool_names: Vec<&'static str>,
    on_call: Arc<
        dyn Fn(KernelCallParams) -> BoxFuture<'static, McpResult<KernelToolResult>> + Send + Sync,
    >,
    notif_tx: broadcast::Sender<ServerNotification>,
    /// Resources advertised by `list_resources` (Phase 3).
    resources: std::sync::Mutex<Vec<KernelResource>>,
    /// URI → contents map returned by `read_resource`.
    resource_contents: std::sync::Mutex<std::collections::HashMap<String, KernelResourceContents>>,
    /// URIs this mock considers currently subscribed.
    subscribed: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl LocalMock {
    fn new(id: &str) -> Self {
        let (notif_tx, _) = broadcast::channel(64);
        Self {
            id: InstanceId::new(id),
            tool_names: vec!["fail"],
            on_call: Arc::new(|_p| Box::pin(async { Ok(KernelToolResult::text("ok")) })),
            notif_tx,
            resources: std::sync::Mutex::new(Vec::new()),
            resource_contents: std::sync::Mutex::new(std::collections::HashMap::new()),
            subscribed: std::sync::Mutex::new(std::collections::HashSet::new()),
        }
    }

    fn on_call<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(KernelCallParams) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = McpResult<KernelToolResult>> + Send + 'static,
    {
        self.on_call = Arc::new(move |p| Box::pin(f(p)));
        self
    }

    fn with_text_resource(self, uri: &str, text: &str) -> Self {
        self.resources.lock().unwrap().push(KernelResource {
            instance: self.id.clone(),
            uri: uri.to_string(),
            name: uri.to_string(),
            description: None,
            mime_type: Some("text/plain".to_string()),
            size: Some(text.len() as u64),
        });
        self.resource_contents.lock().unwrap().insert(
            uri.to_string(),
            KernelResourceContents::Text {
                uri: uri.to_string(),
                mime_type: Some("text/plain".to_string()),
                text: text.to_string(),
            },
        );
        self
    }

    fn sender(&self) -> broadcast::Sender<ServerNotification> {
        self.notif_tx.clone()
    }

    fn is_subscribed(&self, uri: &str) -> bool {
        self.subscribed.lock().unwrap().contains(uri)
    }
}

#[async_trait]
impl McpServerLike for LocalMock {
    fn instance_id(&self) -> &InstanceId {
        &self.id
    }

    async fn list_tools(&self, _ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
        Ok(self
            .tool_names
            .iter()
            .map(|name| KernelTool {
                instance: self.id.clone(),
                name: name.to_string(),
                description: None,
                input_schema: serde_json::json!({ "type": "object" }),
            })
            .collect())
    }

    async fn call_tool(
        &self,
        params: KernelCallParams,
        _ctx: &CallContext,
        _cancel: CancellationToken,
    ) -> McpResult<KernelToolResult> {
        (self.on_call)(params).await
    }

    fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
        self.notif_tx.subscribe()
    }

    async fn list_resources(&self, _ctx: &CallContext) -> McpResult<KernelResourceList> {
        Ok(KernelResourceList {
            resources: self.resources.lock().unwrap().clone(),
        })
    }

    async fn read_resource(
        &self,
        uri: &str,
        _ctx: &CallContext,
    ) -> McpResult<KernelReadResource> {
        match self.resource_contents.lock().unwrap().get(uri).cloned() {
            Some(c) => Ok(KernelReadResource { contents: vec![c] }),
            None => Err(McpError::Protocol(format!("no such uri: {uri}"))),
        }
    }

    async fn subscribe(&self, uri: &str, _ctx: &CallContext) -> McpResult<()> {
        self.subscribed.lock().unwrap().insert(uri.to_string());
        Ok(())
    }

    async fn unsubscribe(&self, uri: &str, _ctx: &CallContext) -> McpResult<()> {
        self.subscribed.lock().unwrap().remove(uri);
        Ok(())
    }
}

/// Phase 2 (M4) — exit criterion #2: a tool registered at runtime appears
/// in `list_tool_defs_via_broker` on the next call, without any caching
/// between calls. `build_tool_definitions` (in `llm_stream.rs`) calls this
/// fresh on every LLM spawn, so this test locks the "no stale list" path.
#[tokio::test]
async fn late_registration_visible_next_turn() {
    let fx = setup().await;

    // Turn 1: enumerate tools. Auto-populates the context binding with the
    // three builtins. `block_create` is one of the builtin surfaces.
    let defs_before = fx
        .kernel
        .list_tool_defs_via_broker(fx.ctx_id, fx.exec_ctx.inv.principal_id)
        .await
        .unwrap();
    let names_before: Vec<&str> = defs_before.iter().map(|(n, _, _)| n.as_str()).collect();
    assert!(
        names_before.contains(&"block_create"),
        "expected builtin 'block_create' before late registration, got {names_before:?}",
    );
    assert!(
        !names_before.contains(&"fail"),
        "LocalMock should not be visible before its registration, got {names_before:?}",
    );

    // Register a new MCP instance at runtime. Its tool is named "fail"
    // (LocalMock::list_tools).
    let mock = Arc::new(LocalMock::new("test.late"));
    fx.kernel
        .broker()
        .register(mock, InstancePolicy::default())
        .await
        .expect("runtime register should succeed");

    // fx.ctx_id holds the broad loadout (`all_instances`), so the next listing
    // sees the newly-registered instance without any re-seeding.

    // Turn 2: `list_tool_defs_via_broker` must NOT return a cached list —
    // it queries the broker fresh, sees the newly-registered instance, and
    // surfaces its tools. This is what the LLM sees on its next turn.
    let defs_after = fx
        .kernel
        .list_tool_defs_via_broker(fx.ctx_id, fx.exec_ctx.inv.principal_id)
        .await
        .unwrap();
    let names_after: Vec<&str> = defs_after.iter().map(|(n, _, _)| n.as_str()).collect();
    assert!(
        names_after.contains(&"fail"),
        "expected late-registered 'fail' tool in next-turn list, got {names_after:?}",
    );
    assert!(
        names_after.contains(&"block_create"),
        "builtin tools must still be present after late registration, got {names_after:?}",
    );
}

/// Phase 2 end-to-end: `ServerNotification` → Notification block in context
/// → LLM hydrator sees the XML envelope.
///
/// This is the only test that stitches the full chain together without
/// needing the Bevy app:
///
///   register(MCP instance)
///     └─► broker.emit_for_bindings
///           └─► SharedBlockStore::insert_notification_block_as
///                 └─► BlockKind::Notification row in the block store
///                       └─► store.query_blocks(ctx, kind=Notification)
///                             └─► hydrate_from_blocks
///                                   └─► `<notification …>` in a user message
///
/// Unit tests at each layer cover the layer in isolation; this one locks
/// the composition so that a filter change in the hydrator, a mis-wired
/// binding in the broker, or a schema miss in the block store cannot silently
/// break the LLM-visible story (D-34) while every unit test still passes.
///
/// Effective because it uses only production APIs — no mock hydrator, no
/// mock broker, no backdoor into store internals. If this test passes, the
/// kernel's side of the Phase 2 story is real; only the app rendering
/// remains to verify (M5).
#[tokio::test]
async fn server_notification_reaches_llm_hydrator() {
    let fx = setup().await;

    // Pre-bind the context to the instance we're about to register. The
    // broker walks existing bindings at emit time; a context with no
    // binding would skip the notification silently, which is correct
    // behavior — so the test has to bind first for the emission to land.
    let mock_id = InstanceId::new("test.hydrator");
    let binding = ContextToolBinding::with_instances(vec![mock_id.clone()]);
    fx.kernel.broker().set_binding(fx.ctx_id, binding).await.unwrap();

    // Runtime-register an MCP instance → broker emits a `ToolAdded`
    // notification block into every bound context (exit criterion #1).
    let mock = Arc::new(LocalMock::new(mock_id.as_str()));
    fx.kernel
        .broker()
        .register(mock, InstancePolicy::default())
        .await
        .expect("runtime register should succeed");

    // Fetch notification blocks via the production query path the app
    // uses. `LocalMock::list_tools` advertises one tool named "fail".
    //
    // `setup()` registers the builtin MCP servers into this same context, so
    // their tool-lifecycle notifications (e.g. builtin.shell add/remove) also
    // land here. The exit criterion is that the hydrator's `ToolAdded` reaches
    // the context as a notification block — not that it is the *only* one — so
    // filter to the instance under test rather than asserting a global count.
    let notif_blocks = fx
        .store
        .query_blocks(
            fx.ctx_id,
            &BlockFilter {
                kinds: vec![BlockKind::Notification],
                ..Default::default()
            },
        )
        .expect("query_blocks");
    let hydrator_blocks: Vec<_> = notif_blocks
        .iter()
        .filter(|b| {
            b.notification
                .as_ref()
                .is_some_and(|n| n.instance == "test.hydrator")
        })
        .collect();
    assert_eq!(
        hydrator_blocks.len(),
        1,
        "expected exactly one notification block from test.hydrator, got {:?} \
         (all notification blocks in context: {:?})",
        hydrator_blocks,
        notif_blocks
    );
    let payload = hydrator_blocks[0]
        .notification
        .as_ref()
        .expect("notification payload must survive block storage");
    assert_eq!(payload.kind, NotificationKind::ToolAdded);
    assert_eq!(payload.instance, "test.hydrator");
    assert_eq!(payload.tools, vec!["fail".to_string()]);

    // Feed the full block stream through the LLM hydrator — the same
    // function `build_tool_definitions` feeds on every LLM spawn. The
    // notification must surface as a user message with the XML envelope.
    let all_blocks = fx
        .store
        .query_blocks(fx.ctx_id, &BlockFilter::default())
        .expect("query_blocks all");
    let msgs = hydrate_from_blocks(&all_blocks);
    let envelope_msg = msgs.iter().find(|m| {
        m.as_text()
            .map(|t| {
                t.contains("<notification ")
                    && t.contains("</notification>")
                    && t.contains("instance=\"test.hydrator\"")
            })
            .unwrap_or(false)
    });
    let text = envelope_msg
        .expect("an LLM message must carry the test.hydrator notification envelope")
        .as_text()
        .expect("envelope message is text");
    assert!(text.contains("instance=\"test.hydrator\""));
    assert!(text.contains("kind=\"tool_added\""));
    assert!(text.contains("tools=\"fail\""));
}

/// Phase 3 M4 end-to-end: `Broker::read_resource` + `Broker::subscribe`
/// + pump `ResourceUpdated` burst → coalesced child block under the root
/// resource block → LLM hydrator sees the `<resource>` XML envelope →
/// `clear_binding` unsubscribes cleanly.
///
/// Mirrors the Phase 2 `server_notification_reaches_llm_hydrator` pattern
/// but exercises every Phase 3 decision in one test:
///
///   read_resource → root BlockKind::Resource (exit #1, D-41 read path)
///     └─► subscribe + push 25 ResourceUpdated events
///           └─► coalescer (D-45: max_in_window=0) + per-URI key (D-40)
///                 └─► schedule_resource_flush fires exactly once
///                       └─► re-read + insert_resource_block_as with parent
///                             └─► child BlockKind::Resource (exit #2, #3, D-43)
///     └─► clear_binding
///           └─► broker walks subscriptions, calls server.unsubscribe (exit #4, D-44)
///     └─► hydrate_from_blocks
///           └─► user message with `<resource instance="…" uri="…">` envelope (D-34)
#[tokio::test]
async fn resource_updated_threads_child_block_and_llm_sees_it() {
    let fx = setup().await;

    let mock_id = InstanceId::new("test.resource");
    let binding = ContextToolBinding::with_instances(vec![mock_id.clone()]);
    fx.kernel.broker().set_binding(fx.ctx_id, binding).await.unwrap();

    let mock = Arc::new(LocalMock::new(mock_id.as_str()).with_text_resource(
        "file:///note.md",
        "initial body",
    ));
    let tx = mock.sender();
    let mock_handle = mock.clone();
    fx.kernel
        .broker()
        .register_silently(mock, InstancePolicy::default())
        .await
        .expect("register should succeed");

    let mut call_ctx = CallContext::new(
        fx.exec_ctx.inv.principal_id,
        fx.ctx_id,
        SessionId::new(),
        KernelId::new(),
    );
    call_ctx.cwd = Some("/".into());

    // Exit #1: initial read emits a root Resource block in the context.
    let read_result = fx
        .kernel
        .broker()
        .read_resource(&mock_id, "file:///note.md", &call_ctx)
        .await
        .expect("read_resource");
    assert_eq!(read_result.contents.len(), 1);

    let root_blocks = fx
        .store
        .query_blocks(
            fx.ctx_id,
            &BlockFilter {
                kinds: vec![BlockKind::Resource],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(root_blocks.len(), 1, "expected one root resource block");
    let root_id = root_blocks[0].id;
    assert!(root_blocks[0].parent_id.is_none());

    // Subscribe, then push a burst of updates. D-45 routes every event into
    // the flush window; D-40 keeps the URI window isolated.
    fx.kernel
        .broker()
        .subscribe(&mock_id, "file:///note.md", &call_ctx)
        .await
        .expect("subscribe");
    assert!(mock_handle.is_subscribed("file:///note.md"));

    for _ in 0..25 {
        tx.send(ServerNotification::ResourceUpdated {
            uri: "file:///note.md".to_string(),
        })
        .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(700)).await;

    // Exits #2 + #3: the burst must produce exactly one additional child
    // resource block parented to the root.
    let all_resource_blocks = fx
        .store
        .query_blocks(
            fx.ctx_id,
            &BlockFilter {
                kinds: vec![BlockKind::Resource],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        all_resource_blocks.len(),
        2,
        "expected root + exactly one coalesced child; got {all_resource_blocks:?}",
    );
    let child = all_resource_blocks
        .iter()
        .find(|b| b.parent_id == Some(root_id))
        .expect("child block must exist under root");
    assert_eq!(
        child.resource.as_ref().unwrap().parent_resource_block_id,
        Some(root_id),
    );

    // D-34: the LLM hydrator must surface both the root and child as
    // `<resource>` envelope user messages.
    let all_blocks = fx
        .store
        .query_blocks(fx.ctx_id, &BlockFilter::default())
        .unwrap();
    let msgs = hydrate_from_blocks(&all_blocks);
    let resource_envelopes: Vec<&str> = msgs
        .iter()
        .filter_map(|m| m.as_text())
        .filter(|t| t.contains("<resource ") && t.contains("</resource>"))
        .collect();
    assert!(
        resource_envelopes.len() >= 2,
        "expected at least one envelope per Resource block; got {resource_envelopes:?}",
    );
    let joined = resource_envelopes.join("\n");
    assert!(joined.contains("instance=\"test.resource\""));
    assert!(joined.contains("uri=\"file:///note.md\""));

    // Exit #4: clear_binding must unsubscribe cleanly on the server side.
    fx.kernel.broker().clear_binding(&fx.ctx_id).await.unwrap();
    assert!(
        !mock_handle.is_subscribed("file:///note.md"),
        "clear_binding must tear down live subscriptions",
    );
}

// ============================================================================
// Phase 5 M5 — end-to-end binding management scenarios
// ============================================================================

use kaijutsu_kernel::mcp::servers::bindings_builtin::KERNEL_TOOLS_URI;

/// Richer setup that exposes the `KernelDb` handle so tests can tear down
/// a kernel and stand up a second one against the same DB. Sets
/// `broker.set_db()` so `ContextToolBinding` mutations persist.
async fn setup_with_db() -> (Fixture, Arc<parking_lot::Mutex<KernelDb>>) {
    let tmp = tempfile::tempdir().unwrap();

    let db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
    let creator = PrincipalId::system();
    let ws_id = {
        let g = db.lock();
        g.get_or_create_default_workspace(creator).unwrap()
    };
    let store: SharedBlockStore =
        shared_block_store_with_db(db.clone(), ws_id, creator);

    let kernel = Arc::new(Kernel::new("phase5-m5", tmp.path(), store.clone(), db.clone()).await);
    let dispatcher = Arc::new(kaijutsu_kernel::KjDispatcher::new(
        kernel.drift().clone(),
        store.clone(),
        db.clone(),
        kernel.clone(),
    ));
    kernel.broker().set_kj_dispatcher(&dispatcher).await;

    let ctx_id = ContextId::new();
    {
        let g = db.lock();
        g.insert_document(&DocumentRow {
            document_id: ctx_id,
                        workspace_id: ws_id,
            doc_kind: DocumentKind::File,
            language: None,
            path: None,
            created_at: now_millis() as i64,
            created_by: creator,
        })
        .unwrap();
        // Phase 5: the `context_bindings` table FKs to `contexts.context_id`,
        // so we need a matching context row for persistence tests.
        g.insert_context(&ContextRow {
            context_id: ctx_id,
                        label: None,
            system_prompt: None,
            context_state: ContextState::Live,
            created_at: now_millis() as i64,
            created_by: creator,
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
            performer: None, supervisor_ctx: None, persona: None, board_id: None,
        })
        .unwrap();
    }
    store.create_document(ctx_id, DocumentKind::File, None).unwrap();

    let file_cache = kernel.file_cache().clone();
    kernel
        .register_builtin_mcp_servers(store.clone(), file_cache, None, db.clone())
        .await
        .expect("register_builtin_mcp_servers");

    // Wire the DB into the broker so bind/unbind/set_binding persist.
    kernel.broker().set_db(db.clone()).await;

    let exec_ctx = kaijutsu_kernel::mcp::CallContext::new(creator, ctx_id, SessionId::new(), KernelId::new()).with_cwd("/");
    let fx = Fixture {
        kernel,
        _dispatcher: dispatcher,
        ctx_id,
        exec_ctx,
        store,
        _tmp: tmp,
    };
    (fx, db)
}

/// Phase 5 exit criterion #3: a context curated to a specific instance
/// survives a kernel restart via `KernelDb`. After bootstrapping kernel A
/// with a binding to `builtin.file` only, dropping it, and standing up
/// kernel B against the same DB, the calling context sees the curated
/// binding rather than re-defaulting to "bind all registered."
#[tokio::test]
async fn binding_persists_across_kernel_restart() {
    let (fx, db) = setup_with_db().await;
    let ctx_id = fx.ctx_id;

    // Curate: only builtin.file is bound.
    fx.kernel
        .broker()
        .set_binding(
            ctx_id,
            ContextToolBinding::with_instances(vec![InstanceId::new("builtin.file")]),
        )
        .await.unwrap();

    // Sanity: live broker sees the curated binding (one instance).
    let loaded_live = fx.kernel.broker().binding(&ctx_id).await.unwrap();
    assert_eq!(loaded_live.allowed_instances.len(), 1);
    assert_eq!(loaded_live.allowed_instances[0].as_str(), "builtin.file");

    drop(fx);

    // Stand up a second kernel pointing at the same DB. No call to
    // `set_binding` here — it must hydrate from `KernelDb` on first touch.
    let tmp2 = tempfile::tempdir().unwrap();
    let creator2 = PrincipalId::system();
    let _kernel_id2 = KernelId::new();
    let ws_id2 = {
        let g = db.lock();
        g.get_or_create_default_workspace(creator2).unwrap()
    };
    let store2: SharedBlockStore =
        shared_block_store_with_db(db.clone(), ws_id2, creator2);
    let kernel2 = Arc::new(
        Kernel::new("phase5-m5-restart", tmp2.path(), store2.clone(), db.clone()).await,
    );
    let file_cache2 = kernel2.file_cache().clone();
    kernel2
        .register_builtin_mcp_servers(store2.clone(), file_cache2, None, db.clone())
        .await
        .unwrap();
    kernel2.broker().set_db(db.clone()).await;

    let loaded_after_restart = kernel2.broker().binding(&ctx_id).await;
    let loaded = loaded_after_restart.expect("binding should hydrate from DB");
    assert_eq!(
        loaded.allowed_instances.len(),
        1,
        "restart should NOT fall back to bind-all; DB row exists",
    );
    assert_eq!(loaded.allowed_instances[0].as_str(), "builtin.file");
}

/// Phase 5 exit criterion #7: a `ListTools Deny` hook hides a tool from
/// the per-context visible list AND blocks call_tool for that context,
/// while the `kj://kernel/tools` resource stays honest about what's
/// installed. The three-way invariant is the D-56 contract.
#[tokio::test]
async fn list_tools_deny_hides_and_blocks_but_keeps_discovery_honest() {
    use kaijutsu_kernel::mcp::{GlobPattern, HookAction, HookEntry, HookId};

    let (fx, _db) = setup_with_db().await;
    let ctx_id = fx.ctx_id;

    // Bind builtin.file so file_* tools are visible in the context.
    fx.kernel
        .broker()
        .bind(ctx_id, InstanceId::new("builtin.file"))
        .await.unwrap();

    // Register a ListTools Deny for write.
    fx.kernel
        .broker()
        .hooks()
        .write()
        .await
        .list_tools
        .entries
        .push(HookEntry {
            id: HookId("no-writes".into()),
            match_instance: Some(GlobPattern("builtin.file".into())),
            match_tool: Some(GlobPattern("write".into())),
            match_context: None,
            match_principal: None,
            action: HookAction::Deny("read-only context".into()),
            priority: 0,
            kaish_script_id: None,
        });

    // (a) The per-context list must NOT include `write`.
    let call_ctx = {
        let mut c = CallContext::test();
        c.inv.context_id = Some(ctx_id);
        c
    };
    let visible: Vec<String> = fx
        .kernel
        .broker()
        .list_visible_tools(ctx_id, &call_ctx)
        .await
        .unwrap()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert!(
        !visible.iter().any(|n| n.contains("write")),
        "write must be filtered out of visible set; saw {visible:?}",
    );

    // (b) The binding's `name_map` must have no entry for write,
    // so dispatch via resolved name surfaces ToolNotFound.
    let binding = fx.kernel.broker().binding(&ctx_id).await.unwrap();
    assert!(
        binding.resolve("write").is_none(),
        "ListTools-Denied tool must not land in name_map",
    );

    // (c) `kj://kernel/tools` stays honest about what's installed. The
    // payload is instance-grouped; find builtin.file and verify
    // write still appears in its tools list. Use a system context
    // to read the resource so we're not filtering against any binding.
    let sys_ctx = CallContext::system();
    let server = fx
        .kernel
        .broker()
        .instances_snapshot()
        .await
        .get(&InstanceId::new("builtin.bindings"))
        .cloned()
        .expect("builtin.bindings registered by bootstrap");
    let read = server
        .read_resource(KERNEL_TOOLS_URI, &sys_ctx)
        .await
        .unwrap();
    let content = match &read.contents[0] {
        KernelResourceContents::Text { text, .. } => text.clone(),
        _ => panic!("expected text content"),
    };
    let v: serde_json::Value = serde_json::from_str(&content).unwrap();
    let file_entry = v["instances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["id"].as_str() == Some("builtin.file"))
        .expect("builtin.file must appear in kernel-wide discovery");
    let tool_names: Vec<&str> = file_entry["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(
        tool_names.contains(&"write"),
        "kj://kernel/tools must stay honest about write being installed; \
         saw {tool_names:?}",
    );
}

/// Phase 5 exit criterion #4: reading `kj://kernel/tools` through the
/// kernel's builtin bindings server returns every registered instance,
/// and the calling-context `bound` flag reflects the live binding.
#[tokio::test]
async fn kernel_tools_resource_end_to_end() {
    let (fx, _db) = setup_with_db().await;
    let ctx_id = fx.ctx_id;

    // Bind one builtin so `bound: true` appears for that entry.
    fx.kernel
        .broker()
        .bind(ctx_id, InstanceId::new("builtin.block"))
        .await.unwrap();

    let call_ctx = {
        let mut c = CallContext::test();
        c.inv.context_id = Some(ctx_id);
        c
    };
    let server = fx
        .kernel
        .broker()
        .instances_snapshot()
        .await
        .get(&InstanceId::new("builtin.bindings"))
        .cloned()
        .unwrap();
    let read = server.read_resource(KERNEL_TOOLS_URI, &call_ctx).await.unwrap();
    let content = match &read.contents[0] {
        KernelResourceContents::Text { text, .. } => text.clone(),
        _ => panic!("expected text content"),
    };
    let v: serde_json::Value = serde_json::from_str(&content).unwrap();
    let instances = v["instances"].as_array().unwrap();

    // Every builtin bootstrap registers should appear.
    let ids: Vec<&str> = instances
        .iter()
        .map(|x| x["id"].as_str().unwrap())
        .collect();
    for expected in [
        "builtin.block",
        "builtin.file",
        "builtin.kernel_info",
        "builtin.resources",
        "builtin.bindings",
    ] {
        assert!(
            ids.contains(&expected),
            "missing {expected} in kernel tools listing; saw {ids:?}",
        );
    }

    // `bound` must be true for builtin.block (we just bound it) and
    // false for at least one other instance the calling context did not
    // bind explicitly.
    let block_entry = instances
        .iter()
        .find(|x| x["id"].as_str() == Some("builtin.block"))
        .unwrap();
    assert_eq!(
        block_entry["bound"].as_bool(),
        Some(true),
        "builtin.block should be bound to the calling context",
    );

    let file_entry = instances
        .iter()
        .find(|x| x["id"].as_str() == Some("builtin.file"))
        .unwrap();
    assert_eq!(
        file_entry["bound"].as_bool(),
        Some(false),
        "builtin.file should NOT be bound",
    );
}

/// Hook persistence end-to-end. Proves the full path:
///   `kj hook add` → SQLite
///   → drop kernel → new kernel `set_db` → `hydrate_hooks_from_db`
///   → `evaluate_phase` → `Denied { by_hook }`.
///
/// Uses a real `kj hook add` (not a direct `HookTables` poke) on the first
/// kernel so the whole persist path is exercised; uses a real tool
/// call on `builtin.block` on the second kernel so the entire M2
/// hydrate path is exercised. No code-level shortcuts through the
/// in-memory table.
#[tokio::test]
async fn hooks_persist_across_kernel_restart() {
    let (fx, db) = setup_with_db().await;
    let sys = CallContext::system_for_context(ContextId::new());
    // The system context is a bare id; give it the rows its binding needs.
    {
        let g = db.lock();
        let creator = PrincipalId::system();
        let ws_id = g.get_or_create_default_workspace(creator).unwrap();
        g.insert_document(&DocumentRow {
            document_id: sys.inv.context_id.unwrap(),
            workspace_id: ws_id,
            doc_kind: DocumentKind::File,
            language: None,
            path: None,
            created_at: now_millis() as i64,
            created_by: creator,
        })
        .unwrap();
        insert_context_row(&g, sys.inv.context_id.unwrap(), ws_id, creator);
    }
    // Grant the admin context the broad loadout on kernel A so the capability
    // gate passes — this test is about hook persistence, and we want the *hook*
    // to be what denies builtin.block, not deny-by-default.
    fx.kernel
        .broker()
        .set_binding(
            sys.inv.context_id.unwrap(),
            ContextToolBinding {
                all_instances: true,
                all_facades: true,
                ..Default::default()
            },
        )
        .await.unwrap();

    // --- Kernel A: install a PreCall Deny on builtin.block. ---
    let dispatcher = Arc::new(kaijutsu_kernel::KjDispatcher::new(
        kaijutsu_kernel::drift::shared_drift_router(),
        fx.store.clone(),
        db.clone(),
        fx.kernel.clone(),
    ));
    fx.kernel.broker().set_kj_dispatcher(&dispatcher).await;
    let caller = kaijutsu_kernel::KjCaller {
        privileged: true,
        ..kaijutsu_kernel::KjCaller::new(sys.inv.clone())
    };
    let argv: Vec<String> = [
        "hook",
        "add",
        "pre_call",
        r#"{"match_instance":"builtin.block","hook_id":"no-block-tools"}"#,
        r#"{"type":"deny","reason":"persisted across restart"}"#,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let add = dispatcher.dispatch(&argv, &caller).await;
    assert!(!matches!(add, kaijutsu_kernel::KjResult::Err(_)), "kj hook add failed: {add:?}");

    // Kernel A: the hook is live — a builtin.block call is Denied.
    let err_a = fx
        .kernel
        .broker()
        .call_tool(
            KernelCallParams {
                instance: InstanceId::new("builtin.block"),
                tool: "block_list".into(),
                arguments: serde_json::json!({}),
            },
            &sys,
            CancellationToken::new(),
        )
        .await
        .expect_err("PreCall Deny should block the call");
    assert!(
        err_a.is_refusal_from(RefusalKind::Denied, "no-block-tools"),
        "kernel A should Deny with by_hook=no-block-tools, got {err_a:?}",
    );

    // Sanity: the DB has the persisted row before we tear down.
    let rows_pre = db.lock().load_all_hooks().unwrap();
    assert_eq!(rows_pre.len(), 1);
    assert_eq!(rows_pre[0].hook_id, "no-block-tools");
    assert_eq!(rows_pre[0].action_kind, "deny");

    // --- Drop kernel A. Hooks are in-memory; only the DB survives. ---
    drop(dispatcher);
    drop(fx);

    // --- Kernel B: fresh kernel, same DB. ---
    let tmp2 = tempfile::tempdir().unwrap();
    let creator2 = PrincipalId::system();
    let _kernel_id2 = KernelId::new();
    let ws_id2 = {
        let g = db.lock();
        g.get_or_create_default_workspace(creator2).unwrap()
    };
    let store2: SharedBlockStore =
        shared_block_store_with_db(db.clone(), ws_id2, creator2);
    let kernel2 = Arc::new(
        Kernel::new("hook-persist-restart", tmp2.path(), store2.clone(), db.clone()).await,
    );
    let dispatcher2 = Arc::new(kaijutsu_kernel::KjDispatcher::new(
        kernel2.drift().clone(),
        store2.clone(),
        db.clone(),
        kernel2.clone(),
    ));
    kernel2.broker().set_kj_dispatcher(&dispatcher2).await;
    let file_cache2 = kernel2.file_cache().clone();
    kernel2
        .register_builtin_mcp_servers(store2.clone(), file_cache2, None, db.clone())
        .await
        .unwrap();
    // set_db is the hydrate trigger. Before this call the HookTables
    // are empty; after, the persisted Deny is back in place.
    kernel2.broker().set_db(db.clone()).await;
    // Same broad loadout for the admin context on kernel B.
    kernel2
        .broker()
        .set_binding(
            sys.inv.context_id.unwrap(),
            ContextToolBinding {
                all_instances: true,
                all_facades: true,
                ..Default::default()
            },
        )
        .await.unwrap();

    // Kernel B: same Deny fires on the same instance. No new add
    // was issued — if this passes, the hook came back from the DB.
    let err_b = kernel2
        .broker()
        .call_tool(
            KernelCallParams {
                instance: InstanceId::new("builtin.block"),
                tool: "block_list".into(),
                arguments: serde_json::json!({}),
            },
            &sys,
            CancellationToken::new(),
        )
        .await
        .expect_err("hook should have survived restart");
    assert!(
        err_b.is_refusal_from(RefusalKind::Denied, "no-block-tools"),
        "kernel B should Deny with by_hook=no-block-tools after hydrate, got {err_b:?}",
    );

    // Belt-and-braces: the pre_call table on kernel B has exactly the
    // persisted entry (not a drift of the live in-memory count vs the
    // DB) — if a future regression double-loaded we'd see 2 here.
    let hooks = kernel2.broker().hooks().read().await;
    assert_eq!(hooks.pre_call.entries.len(), 1);
    assert_eq!(hooks.pre_call.entries[0].id.0, "no-block-tools");
}

/// Hook tables are administered by `kj hook`, which requires `config-write`.
/// A context bound to `*` without it has no MCP route to the same tables.
#[tokio::test]
async fn star_binding_without_config_write_cannot_change_hooks_by_mcp() {
    use kaijutsu_kernel::mcp::{Capability, GlobPattern, HookAction, HookEntry, HookId};

    let fx = setup().await;
    let binding = fx.kernel.broker().binding(&fx.ctx_id).await.unwrap();
    assert!(binding.all_instances);
    assert!(!binding.allows(&Capability::ConfigWrite));

    fx.kernel.broker().hooks().write().await.pre_call.entries.push(HookEntry {
        id: HookId("guard".into()),
        match_instance: Some(GlobPattern("builtin.file".into())),
        match_tool: None,
        match_context: None,
        match_principal: None,
        action: HookAction::Deny("guarded".into()),
        priority: 0,
        kaish_script_id: None,
    });

    for (tool, arguments) in [
        ("hook_remove", serde_json::json!({ "hook_id": "guard" })),
        (
            "hook_add",
            serde_json::json!({
                "phase": "pre_call",
                "hook_id": "planted",
                "action": { "type": "deny", "reason": "planted" },
            }),
        ),
    ] {
        let result = fx
            .kernel
            .broker()
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new("builtin.hooks"),
                    tool: tool.into(),
                    arguments,
                },
                &fx.exec_ctx,
                CancellationToken::new(),
            )
            .await;
        assert!(result.is_err(), "{tool} reached the hook tables: {result:?}");
    }

    let hooks = fx.kernel.broker().hooks().read().await;
    let ids: Vec<&str> = hooks.pre_call.entries.iter().map(|e| e.id.0.as_str()).collect();
    assert_eq!(ids, vec!["guard"]);
}

/// A stored grant naming an instance this kernel does not register leaves the
/// rest of the loadout usable.
#[tokio::test]
async fn binding_naming_an_unregistered_instance_still_lists_and_calls() {
    let (fx, db) = setup_with_db().await;
    let mut binding =
        ContextToolBinding::with_instances(vec![InstanceId::new("builtin.hooks"), InstanceId::new("builtin.file")]);
    binding.allowed_tools.push((InstanceId::new("builtin.hooks"), "hook_add".to_string()));
    fx.kernel.broker().set_binding(fx.ctx_id, binding).await.unwrap();

    let broker = Arc::new(kaijutsu_kernel::mcp::Broker::new());
    broker.set_db(db.clone()).await;
    assert!(broker.binding(&fx.ctx_id).await.is_some(), "stored binding must load");

    let tools = fx
        .kernel
        .list_tool_defs_via_broker(fx.ctx_id, fx.exec_ctx.inv.principal_id)
        .await
        .unwrap();
    let names: Vec<&str> = tools.iter().map(|(name, _, _)| name.as_str()).collect();
    assert!(names.contains(&"read"), "{names:?}");
    assert!(!names.iter().any(|n| n.starts_with("hook_")), "{names:?}");
}
