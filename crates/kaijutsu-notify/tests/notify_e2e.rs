//! End-to-end test: `kj drift notify` on an ephemeral `kaijutsu-server` →
//! `ServerEvent::BlockInserted` over SSH → `PolicyGate` → `NtfyPublisher` HTTP
//! POST to a loopback mock `ntfy` server → verified by
//! `kaijutsu_android_core::parse_notify_payload`.

use std::sync::Arc;
use std::time::Duration;

use kaijutsu_client::{
    ConnectionStatus, HostKeyPolicy, KeySource, ServerEvent, SshConfig, spawn_actor_thread,
};
use kaijutsu_notify::{FilterDecision, NotifyPolicy, NtfyPublisher, PolicyGate};
use kaijutsu_server::{AuthDb, SshServer, SshServerConfig};
use russh::keys::{Algorithm, PrivateKey};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::test]
async fn drift_notify_flows_over_ssh_into_content_free_ntfy_post() {
    let temp = tempfile::tempdir().expect("tempdir");
    let auth_path = temp.path().join("auth.db");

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

    // 2. Start an ephemeral kaijutsu-server.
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

    // 3. Connect client actor and subscribe to kernel-wide events.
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

    let mut events = actor.subscribe_events();
    let contexts = actor.list_contexts().await.unwrap();
    let root = contexts
        .iter()
        .find(|c| c.is_root_console)
        .expect("root console");

    // 4. Fire an intentional notification drift via `kj drift notify`.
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
                "--title".into(),
                "Astra".into(),
                "Sensitive body that must stay off ntfy".into(),
            ],
        )
        .await
        .unwrap();
    assert_eq!(exec.exit_code, 0, "kj drift notify failed: {}", exec.stderr);

    // 5. Observe the `BlockInserted` event and push through PolicyGate -> NtfyPublisher.
    let mut gate = PolicyGate::new(NotifyPolicy::default());
    let publisher = NtfyPublisher::new(
        format!("http://{mock_addr}/up-kaijutsu-test"),
        Some("test-token".into()),
    )
    .unwrap();

    let published = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(ServerEvent::BlockInserted { context_id, block }) = events.recv().await
                && let FilterDecision::Publish(payload) = gate.evaluate(
                    context_id,
                    Some(root.label.clone()),
                    "astra".into(),
                    &block,
                    1_000,
                    600,
                )
            {
                publisher.publish(&payload).await.unwrap();
                break payload;
            }
        }
    })
    .await
    .expect("timed out waiting for DriftKind::Notification event");

    assert_eq!(published.summary, None);

    // 6. Inspect the raw HTTP request received by the mock `ntfy` server.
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
