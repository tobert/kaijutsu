//! Integration tests for synchronous `shell` and `notifications/cancelled`
//! tracking on `KaijutsuMcp`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use kaijutsu_client::{KeySource, SshConfig};
use kaijutsu_mcp::KaijutsuMcp;
use kaijutsu_server::{SshServer, SshServerConfig};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CancelledNotificationParam, ClientCapabilities,
    ClientConfig, Implementation, ProtocolVersion, RequestId,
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
    if let Some(mcp_tmpl) = kaijutsu_kernel::authority_seed::authority_template("mcp") {
        let rc_root = config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
        kaijutsu_kernel::authority_seed::write_authority_file_if_absent(&rc_root, MCP_CHARACTER, mcp_tmpl)
            .expect("seed mcp-session authority.toml");
    }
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
        host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
    };
    KaijutsuMcp::connect_with_config(config, Some("tasks-test-session"))
        .with_character(Some(MCP_CHARACTER.to_string()))
}

fn discover_2026() -> ClientLifecycleMode {
    ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    }
}

/// `shell` answers in the call even for a client that supports MCP Tasks:
/// Claude Code moves a task to the background and later injects its result
/// as a user message, so a task-shaped `shell` turns every call into an
/// async round trip. Long work goes through `run_in_background` and
/// `kj wait --operation` instead.
/// Falsified by materializing `shell` as a task for a task-capable client.
#[test]
fn shell_answers_in_the_call_for_a_client_that_supports_tasks() {
    run_local(async {
        let addr = start_server().await;
        let mcp = connect_mcp(addr).await;

        for _ in 0..100 {
            if mcp.bind_own_session().await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let (server_io, client_io) = tokio::io::duplex(16384);
        let server_task = tokio::task::spawn_local(async move {
            let running = mcp.serve(server_io).await.unwrap();
            let _ = running.waiting().await;
        });

        let task_caps = ClientCapabilities::builder().enable_tasks().build();
        let client = ClientConfig::new(task_caps, Implementation::new("tasks-test-client", "0.1.0"))
            .serve_with_lifecycle(client_io, discover_2026())
            .await
            .unwrap();

        let info = client.peer_info().expect("the server answered initialize");
        assert!(!info.capabilities.supports_tasks(), "the server advertises no MCP Tasks: {:?}", info.capabilities.extensions);

        let mut args = serde_json::Map::new();
        args.insert("command".to_string(), serde_json::json!("echo hello-sync"));
        let response = client
            .peer()
            .call_tool_once(CallToolRequestParams::new("shell").with_arguments(args))
            .await
            .expect("call_tool_once for shell");
        match response {
            CallToolResponse::Complete(res) => {
                let stdout = res
                    .structured_content
                    .as_ref()
                    .and_then(|s| s.get("stdout"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("");
                assert!(stdout.contains("hello-sync"), "got {res:?}");
            }
            other => panic!("expected CallToolResponse::Complete, got {other:?}"),
        }

        client.cancel().await.unwrap();
        server_task.await.unwrap();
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
