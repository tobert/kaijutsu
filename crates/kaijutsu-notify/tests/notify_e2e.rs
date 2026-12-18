//! End-to-end test: `kj drift notify` on an ephemeral `kaijutsu-server` →
//! `ServerEvent::BlockInserted` over SSH → `PolicyGate` → `NtfyPublisher` HTTP
//! POST to a loopback mock `ntfy` server → verified by
//! `kaijutsu_android_core::parse_notify_payload`.

use std::sync::Arc;
use std::time::Duration;

use kaijutsu_client::{
    ActorHandle, ConnectionStatus, HostKeyPolicy, KeySource, ServerEvent, SshConfig,
    spawn_actor_thread,
};
use kaijutsu_notify::{FilterDecision, NotifyPolicy, NtfyPublisher, PolicyGate};
use kaijutsu_server::{AuthDb, SshServer, SshServerConfig};
use kaijutsu_types::{
    AskFilter, AskOrigin, AskStatus, AskVerdict, BlockKind, ContextId, DriftKind,
};
use russh::keys::{Algorithm, PrivateKey};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Start an ephemeral server with root `amy` and the ephemeral performer,
/// returning the listener address, the client key, and the auth tempdir.
fn start_ephemeral_server() -> (std::net::SocketAddr, PrivateKey, tempfile::TempDir) {
    let temp = tempfile::tempdir().expect("tempdir");
    let auth_path = temp.path().join("auth.db");
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let pubkey = key.public_key().clone();
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    let auth_path_srv = auth_path.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut config = SshServerConfig::ephemeral_with_root(addr.port(), "amy");
            let db_path = config.data_dir.as_ref().unwrap().join("kernel.db");
            let amy_id = kaijutsu_kernel::KernelDb::open(&db_path)
                .unwrap()
                .get_character_by_name("amy")
                .unwrap()
                .expect("amy root")
                .principal_id;

            let auth = AuthDb::open(&auth_path_srv).unwrap();
            auth.add_key(amy_id, &pubkey, Some("notify-test")).unwrap();
            drop(auth);
            config.auth_db_path = Some(auth_path_srv);

            let (k_tx, k_rx) = tokio::sync::oneshot::channel();
            tokio::task::spawn_local(async move {
                let _ = SshServer::new(config)
                    .run_on_listener_with_kernel_sink(listener, k_tx)
                    .await;
            });
            let _kernel = k_rx.await.unwrap();
            addr_tx.send(addr).unwrap();
            std::future::pending::<()>().await;
        });
    });
    let addr = addr_rx.recv().unwrap();
    (addr, key, temp)
}

async fn connect_actor(addr: std::net::SocketAddr, key: PrivateKey) -> ActorHandle {
    let actor = spawn_actor_thread(
        SshConfig {
            host: addr.ip().to_string(),
            port: addr.port(),
            username: "amy".into(),
            key_source: KeySource::InMemory(Arc::new(key)),
            host_key_policy: HostKeyPolicy::AcceptAny,
        },
        None,
        "notify-e2e-test".into(),
        false,
    )
    .unwrap();
    let mut status = actor.watch_status();
    tokio::time::timeout(
        Duration::from_secs(10),
        status.wait_for(|s| matches!(s, ConnectionStatus::Connected { .. })),
    )
    .await
    .expect("connect timeout")
    .expect("status watch");
    actor
}

async fn next_notification_event(
    events: &mut tokio::sync::broadcast::Receiver<ServerEvent>,
) -> (ContextId, kaijutsu_types::BlockSnapshot) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(ServerEvent::BlockInserted { context_id, block }) = events.recv().await
                && block.kind == BlockKind::Drift
                && block.drift_kind == Some(DriftKind::Notification)
            {
                return (context_id, *block);
            }
        }
    })
    .await
    .expect("timed out waiting for notification drift event")
}

async fn wait_for_ask_gone(actor: &ActorHandle, request_id: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let listing = actor.list_asks(AskFilter::default()).await.unwrap();
            if !listing.asks.iter().any(|ask| ask.request_id == request_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("ask did not settle");
}

#[tokio::test]
async fn drift_notify_flows_over_ssh_into_content_free_ntfy_post() {
    // 1. Start a one-shot loopback mock `ntfy` HTTP server.
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    let (http_tx, http_rx) = tokio::sync::oneshot::channel::<String>();
    tokio::spawn(async move {
        let (mut sock, _) = mock_listener.accept().await.unwrap();
        let mut buf = vec![0u8; 8192];
        let n = sock.read(&mut buf).await.unwrap();
        let req = String::from_utf8_lossy(&buf[..n]).to_string();
        let _ = sock
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await;
        let _ = http_tx.send(req);
    });

    // 2. Start an ephemeral kaijutsu-server and connect.
    let (addr, key, _temp) = start_ephemeral_server();
    let actor = connect_actor(addr, key).await;
    let mut events = actor.subscribe_events();
    let contexts = actor.list_contexts().await.unwrap();
    let root = contexts
        .iter()
        .find(|c| c.is_root_console)
        .expect("root console");

    // An ordinary, non-console target keeps the positive notification path.
    let target = actor
        .create_context_under(
            root.id,
            "notify-target",
            SshServerConfig::EPHEMERAL_PERFORMER,
            None,
        )
        .await
        .expect("create non-console target");
    let contexts = actor.list_contexts().await.unwrap();
    let target_info = contexts.iter().find(|c| c.id == target).expect("target context");
    assert!(
        !target_info.is_root_console && !target_info.is_console && !target_info.performed_by_person,
        "target must be an ordinary non-console context"
    );

    // 3. Fire an intentional notification drift via `kj drift notify`.
    let exec = actor
        .execute_kj(
            root.id,
            vec![
                "drift".into(),
                "notify".into(),
                "notify-target".into(),
                "--priority".into(),
                "high".into(),
                "--category".into(),
                "review".into(),
                "--title".into(),
                "Astra".into(),
                "Sensitive body that must stay off ntfy".into(),
            ],
        )
        .await
        .unwrap();
    assert_eq!(exec.exit_code, 0, "kj drift notify failed: {}", exec.stderr);

    // 4. Observe the `BlockInserted` event and push through PolicyGate -> NtfyPublisher.
    let (context_id, block) = next_notification_event(&mut events).await;
    assert_eq!(context_id, target);
    assert!(!block.is_held_drift() && !block.excluded, "{block:?}");
    let mut gate = PolicyGate::new(NotifyPolicy::default());
    let publisher = NtfyPublisher::new(
        format!("http://{mock_addr}/up-kaijutsu-test"),
        Some("test-token".into()),
    )
    .unwrap();
    let FilterDecision::Publish(payload) = gate.evaluate(
        context_id,
        Some("notify-target".into()),
        "astra".into(),
        &block,
        1_000,
        600,
    ) else {
        panic!("ordinary non-console notification must publish");
    };
    publisher.publish(&payload).await.unwrap();
    assert_eq!(payload.summary, None);
    assert_eq!(payload.context_id, target.to_string());
    assert_eq!(payload.context_label.as_deref(), Some("notify-target"));

    // 5. Inspect the raw HTTP request received by the mock `ntfy` server.
    let raw_http = tokio::time::timeout(Duration::from_secs(5), http_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(raw_http.contains("POST /up-kaijutsu-test HTTP/1.1"));
    assert!(raw_http.to_ascii_lowercase().contains("authorization: bearer test-token"));
    assert!(raw_http.to_ascii_lowercase().contains("content-type: text/plain; charset=utf-8"));
    let body = raw_http.split("\r\n\r\n").nth(1).unwrap();
    assert!(
        !body.contains("Sensitive body"),
        "content-free default must not leak raw message text: {body}"
    );
    let parsed = kaijutsu_android_core::parse_notify_payload(body).expect("android parser accepts");
    assert_eq!(parsed.title, "Astra");
    assert_eq!(parsed.category, "review");
    assert_eq!(parsed.summary, None);
}

/// Console-bound notifications are held ledger asks: neither the held insert
/// nor an allow/deny decision pages the phone. Sender ask metadata does not
/// bypass the guard, and the kernel ledger ask remains visible and answerable.
#[tokio::test]
async fn held_console_notify_never_pages_through_denial_or_allow_and_keeps_ledger_ask() {
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    let (http_tx, mut http_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = mock_listener.accept().await else { break };
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await;
            let _ = http_tx.send(req);
        }
    });

    let (addr, key, _temp) = start_ephemeral_server();
    let actor = connect_actor(addr, key).await;
    let mut events = actor.subscribe_events();
    let contexts = actor.list_contexts().await.unwrap();
    let root = contexts
        .iter()
        .find(|c| c.is_root_console)
        .expect("root console")
        .clone();
    let mut gate = PolicyGate::new(NotifyPolicy::default());
    let publisher = NtfyPublisher::new(
        format!("http://{mock_addr}/up-kaijutsu-test"),
        Some("test-token".into()),
    )
    .unwrap();

    for (verdict, title) in [(AskVerdict::Deny, "Held Deny"), (AskVerdict::Allow, "Held Allow")] {
        let exec = actor
            .execute_kj(
                root.id,
                vec![
                    "drift".into(),
                    "notify".into(),
                    root.label.clone(),
                    "--priority".into(),
                    "high".into(),
                    "--category".into(),
                    "review".into(),
                    "--ask".into(),
                    "sender-ask-7".into(),
                    "--title".into(),
                    title.into(),
                    "Sensitive body that must stay off prompt".into(),
                ],
            )
            .await
            .unwrap();
        assert_eq!(exec.exit_code, 0, "kj drift notify failed: {}", exec.stderr);

        let (context_id, block) = next_notification_event(&mut events).await;
        assert_eq!(context_id, root.id);
        assert!(block.is_held_drift() && block.excluded, "{block:?}");
        assert!(block.content.contains("ask=sender-ask-7"), "{}", block.content);
        assert_eq!(
            gate.evaluate(context_id, Some(root.label.clone()), "astra".into(), &block, 1_000, 600),
            FilterDecision::Skip("held_or_excluded_drift"),
            "held console notification must not page"
        );

        let listing = actor.list_asks(AskFilter::default()).await.unwrap();
        let ask = listing
            .asks
            .iter()
            .find(|ask| ask.origin == AskOrigin::Drift && ask.context_id == Some(root.id))
            .unwrap_or_else(|| panic!("held notification ask must be visible in the ledger: {listing:?}"));
        assert_eq!(ask.status, AskStatus::Pending);
        assert!(ask.description.contains(title) && ask.description.contains("Sensitive body"),
            "{}", ask.description);
        assert_ne!(ask.request_id, "sender-ask-7", "the ledger ask id is kernel-generated");

        let answered = actor.decide_ask(ask.request_id.clone(), verdict, None).await.unwrap();
        assert!(answered.is_ok(), "root answers its console ask: {answered:?}");
        wait_for_ask_gone(&actor, &ask.request_id).await;

        // Decisions release/dismiss the block; neither may produce a page.
        let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, events.recv()).await {
                Ok(Ok(ServerEvent::BlockInserted { context_id, block })) => {
                    if let FilterDecision::Publish(payload) = gate.evaluate(
                        context_id,
                        Some(root.label.clone()),
                        "astra".into(),
                        &block,
                        1_000,
                        600,
                    ) {
                        publisher.publish(&payload).await.unwrap();
                    }
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) => break,
                Err(_) => break,
            }
        }
    }

    assert!(
        tokio::time::timeout(Duration::from_millis(100), http_rx.recv()).await.is_err(),
        "no sender-directed page may reach ntfy for a held console notification"
    );
}
