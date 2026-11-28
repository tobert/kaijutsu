//! Integration tests for server-side MCP Tasks and `notifications/cancelled`
//! tracking on `KaijutsuMcp`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use kaijutsu_client::{KeySource, SshConfig};
use kaijutsu_mcp::KaijutsuMcp;
use kaijutsu_server::{SshServer, SshServerConfig};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CancelTaskParams, CancelledNotificationParam,
    ClientCapabilities, ClientConfig, GetTaskParams, Implementation, ProtocolVersion, RequestId,
    TaskPayload, TaskStatus,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt};
use rmcp::ServiceExt;
use tokio::net::TcpListener;
use tokio::task::LocalSet;
use tokio_util::sync::CancellationToken;

/// capnp-rpc requires a current-thread runtime with a LocalSet.
fn run_local<F: std::future::Future<Output = ()>>(f: F) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = LocalSet::new();
    rt.block_on(local.run_until(f));
}

static ROOT_KEYS: OnceLock<Mutex<HashMap<SocketAddr, KeySource>>> = OnceLock::new();

fn root_keys() -> &'static Mutex<HashMap<SocketAddr, KeySource>> {
    ROOT_KEYS.get_or_init(|| Mutex::new(HashMap::new()))
}

const MCP_CHARACTER: &str = "mcp-session";

async fn start_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = SshServerConfig::ephemeral(addr.port());
    kaijutsu_kernel::kernel_db::KernelDb::open(
        config
            .data_dir
            .as_ref()
            .expect("an ephemeral config has a data dir")
            .join("kernel.db"),
    )
    .expect("open the ephemeral kernel.db")
    .insert_character(&kaijutsu_kernel::kernel_db::CharacterRow {
        rc_dir: Some("mcp".into()),
        console_ctx: None,
        mcp_hub_ctx: None,
        principal_id: kaijutsu_types::PrincipalId::new(),
        name: MCP_CHARACTER.to_string(),
        created_at: 0,
        retired_at: None,
        handoff_ctx: None,
        root_ctx: None,
        root: false,
    })
    .expect("seed the mcp session character");
    root_keys()
        .lock()
        .unwrap()
        .insert(addr, KeySource::InMemory(config.root_key()));

    tokio::task::spawn_local(async move {
        let server = SshServer::new(config);
        if let Err(e) = server.run_on_listener(listener).await {
            log::error!("Server error: {}", e);
        }
    });

    tokio::task::yield_now().await;
    addr
}

async fn connect_mcp(addr: SocketAddr) -> KaijutsuMcp {
    let key_source = root_keys()
        .lock()
        .unwrap()
        .get(&addr)
        .cloned()
        .expect("connect_mcp requires a server started through start_server");
    let config = SshConfig {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "test_user".to_string(),
        key_source,
        insecure: true,
    };
    KaijutsuMcp::connect_with_config(config, "mrtr-test", Some("tasks-test-session"))
        .with_character(Some(MCP_CHARACTER.to_string()))
}

fn discover_2026() -> ClientLifecycleMode {
    ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    }
}

#[test]
fn sep2663_shell_task_round_trip_and_non_task_client_sync() {
    run_local(async {
        let addr = start_server().await;
        let mcp = connect_mcp(addr).await;

        // Bind the session up front so `shell` runs without waiting on the
        // freshly-spawned actor to connect.
        for _ in 0..100 {
            if mcp.bind_own_session().await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // --- Client 1: declares tasks capability ---
        let mcp_for_tasks = mcp.clone();
        let (server_io, client_io) = tokio::io::duplex(16384);
        let server_task = tokio::task::spawn_local(async move {
            let running = mcp_for_tasks.serve(server_io).await.unwrap();
            let _ = running.waiting().await;
        });

        let task_caps = ClientCapabilities::builder().enable_tasks().build();
        let client = ClientConfig::new(task_caps, Implementation::new("tasks-test-client", "0.1.0"))
            .serve_with_lifecycle(client_io, discover_2026())
            .await
            .unwrap();

        let mut args = serde_json::Map::new();
        args.insert("command".to_string(), serde_json::json!("echo hello-task"));
        let response = client
            .peer()
            .call_tool_once(CallToolRequestParams::new("shell").with_arguments(args))
            .await
            .expect("call_tool_once for shell");

        let task_id = match response {
            CallToolResponse::Task(create_task) => {
                assert_eq!(create_task.task.status, TaskStatus::Working);
                create_task.task.task_id
            }
            other => panic!("expected CallToolResponse::Task, got {other:?}"),
        };

        // Poll tasks/get until Completed.
        let mut completed_result = None;
        for _ in 0..100 {
            let got = client
                .peer()
                .get_task(GetTaskParams::new(task_id.clone()))
                .await
                .expect("tasks/get");
            if got.task.status().is_terminal() {
                match got.task.payload {
                    TaskPayload::Completed { result } => {
                        completed_result = Some(result);
                        break;
                    }
                    other => panic!("expected Completed payload, got {other:?}"),
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let completed = completed_result.expect("task should reach Completed");
        let stdout = completed
            .get("structuredContent")
            .and_then(|s| s.get("stdout"))
            .and_then(|s| s.as_str())
            .unwrap_or("");
        assert!(
            stdout.contains("hello-task"),
            "expected stdout to contain 'hello-task', got {completed:?}"
        );

        // Cooperative cancel on a long-running sleep task.
        let mut sleep_args = serde_json::Map::new();
        sleep_args.insert("command".to_string(), serde_json::json!("sleep 30"));
        let sleep_resp = client
            .peer()
            .call_tool_once(CallToolRequestParams::new("shell").with_arguments(sleep_args))
            .await
            .expect("call_tool_once for sleep");
        let sleep_task_id = match sleep_resp {
            CallToolResponse::Task(ct) => ct.task.task_id,
            other => panic!("expected Task for sleep, got {other:?}"),
        };
        client
            .peer()
            .cancel_task(CancelTaskParams::new(sleep_task_id.clone()))
            .await
            .expect("tasks/cancel");

        let mut cancelled = false;
        for _ in 0..100 {
            let got = client
                .peer()
                .get_task(GetTaskParams::new(sleep_task_id.clone()))
                .await
                .expect("tasks/get after cancel");
            if got.task.status().is_terminal() {
                assert_eq!(got.task.status(), TaskStatus::Cancelled);
                cancelled = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(cancelled, "sleep task should settle to Cancelled");

        client.cancel().await.unwrap();
        server_task.await.unwrap();

        // --- Client 2: does NOT declare tasks capability ---
        let (server_io2, client_io2) = tokio::io::duplex(16384);
        let server_task2 = tokio::task::spawn_local(async move {
            let running = mcp.serve(server_io2).await.unwrap();
            let _ = running.waiting().await;
        });

        let sync_client = ClientConfig::default()
            .serve_with_lifecycle(client_io2, discover_2026())
            .await
            .unwrap();

        let mut sync_args = serde_json::Map::new();
        sync_args.insert("command".to_string(), serde_json::json!("echo sync-shell"));
        let sync_resp = sync_client
            .peer()
            .call_tool_once(CallToolRequestParams::new("shell").with_arguments(sync_args))
            .await
            .expect("sync call_tool_once for shell");
        match sync_resp {
            CallToolResponse::Complete(res) => {
                let stdout = res
                    .structured_content
                    .as_ref()
                    .and_then(|s| s.get("stdout"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("");
                assert!(stdout.contains("sync-shell"), "got {res:?}");
            }
            other => panic!("expected CallToolResponse::Complete for non-task client, got {other:?}"),
        }

        sync_client.cancel().await.unwrap();
        server_task2.await.unwrap();
    });
}

#[tokio::test]
async fn on_cancelled_cancels_matching_inflight_token() {
    let server = KaijutsuMcp::new();
    let req_id = RequestId::Number(4242);
    let token = CancellationToken::new();
    server.track_inflight_token(req_id.clone(), token.clone());
    assert!(!token.is_cancelled());

    let (server_io, client_io) = tokio::io::duplex(8192);
    let server_task = tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });

    let client = ClientConfig::default()
        .serve_with_lifecycle(client_io, discover_2026())
        .await
        .unwrap();

    // Complete inline bootstrap with a first request before sending notifications.
    let _ = client.list_tools(None).await.expect("list_tools bootstrap");

    client
        .peer()
        .notify_cancelled(CancelledNotificationParam::new(
            Some(req_id),
            Some("test cancellation".to_string()),
        ))
        .await
        .expect("send notifications/cancelled");

    tokio::time::timeout(Duration::from_secs(2), token.cancelled())
        .await
        .expect("inflight token should be cancelled by notifications/cancelled");

    client.cancel().await.unwrap();
    server_task.await.unwrap();
}
