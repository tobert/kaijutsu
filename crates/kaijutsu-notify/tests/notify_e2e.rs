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

/// Start an ephemeral server with root `ann` and the ephemeral performer,
/// returning the listener address, the owner's `user` key, the notify daemon's
/// own unclassified key (both ann's), and the auth tempdir.
fn start_ephemeral_server() -> (std::net::SocketAddr, PrivateKey, PrivateKey, tempfile::TempDir) {
    let temp = tempfile::tempdir().expect("tempdir");
    let auth_path = temp.path().join("auth.db");
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let pubkey = key.public_key().clone();
    let daemon_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let daemon_pub = daemon_key.public_key().clone();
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
            let mut config = SshServerConfig::ephemeral_with_root(addr.port(), "ann");
            let db_path = config.data_dir.as_ref().unwrap().join("kernel.db");
            let amy_id = kaijutsu_kernel::KernelDb::open(&db_path)
                .unwrap()
                .get_character_by_name("ann")
                .unwrap()
                .expect("ann root")
                .principal_id;

            let auth = AuthDb::open(&auth_path_srv).unwrap();
            let fingerprint = auth.add_key(amy_id, &pubkey, Some("notify-test")).unwrap();
            auth.set_key_role(&fingerprint, kaijutsu_server::KeyRole::User).unwrap();
            let daemon_fp = auth.add_key(amy_id, &daemon_pub, Some("notify-daemon")).unwrap();
            auth.set_key_role(&daemon_fp, kaijutsu_server::KeyRole::Device).unwrap();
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
    (addr, key, daemon_key, temp)
}

async fn connect_actor(addr: std::net::SocketAddr, key: PrivateKey) -> ActorHandle {
    let actor = spawn_actor_thread(
        SshConfig {
            host: addr.ip().to_string(),
            port: addr.port(),
            username: "ann".into(),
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
    // The owner's `user` key sends; the daemon's own key, which production
    // runs, observes.
    let (addr, key, daemon_key, _temp) = start_ephemeral_server();
    let actor = connect_actor(addr, key).await;
    let daemon = connect_actor(addr, daemon_key).await;
    let mut events = daemon.subscribe_events();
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

    // The owner's `user` key sends and answers; the daemon's own key, which
    // production runs, observes the feed and the ledger.
    let (addr, key, daemon_key, _temp) = start_ephemeral_server();
    let actor = connect_actor(addr, key).await;
    let daemon = connect_actor(addr, daemon_key).await;
    let mut events = daemon.subscribe_events();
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
        // The daemon's key is not a `user` key: the firehose carries the block as a placeholder.
        assert!(!block.content.contains("ask=sender-ask-7") && !block.content.contains("Sensitive body"), "{}", block.content);
        assert_eq!(
            gate.evaluate(context_id, Some(root.label.clone()), "astra".into(), &block, 1_000, 600),
            FilterDecision::Skip("held_or_excluded_drift"),
            "held console notification must not page"
        );

        let listing = daemon.list_asks(AskFilter::default()).await.unwrap();
        let ask = listing
            .asks
            .iter()
            .find(|ask| ask.origin == AskOrigin::Drift && ask.context_id == Some(root.id))
            .unwrap_or_else(|| panic!("held notification ask must be visible in the ledger: {listing:?}"));
        assert_eq!(ask.status, AskStatus::Pending);
        // The daemon's key is not a `user` key, so the ask withholds the held body.
        assert!(!ask.description.contains(title) && !ask.description.contains("Sensitive body"),
            "{}", ask.description);
        assert_ne!(ask.request_id, "sender-ask-7", "the ledger ask id is kernel-generated");

        let answered = actor.decide_ask(ask.request_id.clone(), verdict, None).await.unwrap();
        assert!(answered.is_ok(), "root answers its console ask: {answered:?}");
        wait_for_ask_gone(&daemon, &ask.request_id).await;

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

/// An ephemeral server whose root `ann` has two keys, a `user` key (the
/// owner's) and an unknown-role one (the notifier daemon's), and a private
/// console assist whose transcript holds `ASSIST_SECRET`. Models are never run.
fn start_with_private_assist() -> (std::net::SocketAddr, PrivateKey, PrivateKey, ContextId, ContextId, tempfile::TempDir) {
    use kaijutsu_kernel::kernel_db::{BackendRow, CharacterModelRow};
    use kaijutsu_kernel::runtime::console_assist::{HumanOrigin, ensure_child};
    use kaijutsu_types::{BackendId, ContentType, DocKind, PrincipalId, Role, Status};

    let temp = tempfile::tempdir().expect("tempdir");
    let auth_path = temp.path().join("auth.db");
    let owner_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let notifier_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let (owner_pub, notifier_pub) = (owner_key.public_key().clone(), notifier_key.public_key().clone());
    let (tx, rx) = std::sync::mpsc::channel();
    let auth_path_srv = auth_path.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut config = SshServerConfig::ephemeral_with_root(addr.port(), "ann");
            let db_path = config.data_dir.as_ref().unwrap().join("kernel.db");
            let ann = kaijutsu_kernel::KernelDb::open(&db_path).unwrap()
                .get_character_by_name("ann").unwrap().expect("ann root").principal_id;
            let auth = AuthDb::open(&auth_path_srv).unwrap();
            let fingerprint = auth.add_key(ann, &owner_pub, Some("owner")).unwrap();
            auth.set_key_role(&fingerprint, kaijutsu_server::KeyRole::User).unwrap();
            auth.add_key(ann, &notifier_pub, Some("notifier")).unwrap();
            drop(auth);
            config.auth_db_path = Some(auth_path_srv);

            let (k_tx, k_rx) = tokio::sync::oneshot::channel();
            tokio::task::spawn_local(async move {
                let _ = SshServer::new(config).run_on_listener_with_kernel_sink(listener, k_tx).await;
            });
            let kernel = k_rx.await.unwrap();
            let console = kernel.kernel_db.lock().root_console(ann).unwrap().expect("ann's root console");
            let backend = kernel.kernel_db.lock().upsert_backend(&BackendRow {
                backend_id: BackendId::new(), name: "unused".into(), kind: "anthropic".into(), base_url: None,
                api_key_env: None, api_key_file: None, key_optional: true, request_timeout_secs: None,
                idle_timeout_secs: None, max_concurrent: None, created_at: 0, created_by: PrincipalId::system(),
            }).unwrap();
            let model = CharacterModelRow {
                principal_id: PrincipalId::new(), backend_id: backend.backend_id, model: "mock-model".into(),
                max_tokens: Some(4096), temperature: None, top_p: None, effort: None, thinking_budget: None,
                thinking_style: None, decide: None, preview_kib: None, verbosity: None, reasoning_summary: None,
                context_cap: None, replay_phase: None,
            };
            let origin = HumanOrigin::from_verified_user_key(ann);
            let assist = ensure_child(&kernel.kernel, &origin, console, model).expect("make the assist");
            let blocks = kernel.kernel.blocks();
            let _ = blocks.create_document_in_workspace(assist, DocKind::Conversation, None, None);
            blocks.insert_block_as(
                assist, None, blocks.last_block_id(assist).as_ref(), Role::User, BlockKind::Text,
                ASSIST_SECRET, Status::Done, ContentType::Plain, Some(ann),
            ).expect("plant the assist transcript");
            tx.send((addr, assist, console)).unwrap();
            std::future::pending::<()>().await;
        });
    });
    let (addr, assist, console) = rx.recv().unwrap();
    (addr, owner_key, notifier_key, assist, console, temp)
}

const ASSIST_SECRET: &str = "AMBER-HERON-9";
const HELD_BODY: &str = "HELD-CONSOLE-BODY-7";
const ASSIST_BODY: &str = "ASSIST-NOTE-BODY-5";

/// What the notify daemon can be made to publish about a private assist and a
/// held console. Every `BlockInserted` that either the owner's `user` key or
/// the daemon's own key sees goes through the policy gate and the publisher to
/// a loopback ntfy; no request may carry assist text, a held body, or any drift
/// body, and an ordinary eligible notification still pages exactly once.
#[tokio::test]
async fn notifications_for_assist_and_held_console_drifts_leak_nothing() {
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    let (http_tx, mut http_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = mock_listener.accept().await else { break };
            let mut buf = vec![0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
            let _ = http_tx.send(req);
        }
    });

    let (addr, owner_key, notifier_key, assist, console, _temp) = start_with_private_assist();
    let owner = connect_actor(addr, owner_key).await;
    let notifier = connect_actor(addr, notifier_key).await;
    let mut owner_events = owner.subscribe_events();
    let mut notifier_events = notifier.subscribe_events();
    let contexts = owner.list_contexts().await.unwrap();
    let root = contexts.iter().find(|c| c.is_root_console).expect("root console").clone();
    assert_eq!(root.id, console);
    assert!(contexts.iter().any(|c| c.id == assist), "control: the owner's user key lists the assist");
    assert!(!notifier.list_contexts().await.unwrap().iter().any(|c| c.id == assist), "the daemon's key must not list the assist");
    let _target = owner.create_context_under(root.id, "notify-target", SshServerConfig::EPHEMERAL_PERFORMER, None).await.unwrap();

    let run = |args: Vec<String>| {
        let owner = owner.clone();
        let root = root.id;
        async move { owner.execute_kj(root, args).await.unwrap() }
    };
    let strs = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    // Held console correspondence, a notification and a push; the assist, by label and by id,
    // as a notification and as a push; and one ordinary eligible notification.
    let sent = [
        run(strs(&["drift", "notify", &root.label, "--priority", "urgent", "--title", "Held", HELD_BODY])).await,
        run(strs(&["drift", "push", &root.label, HELD_BODY])).await,
        run(strs(&["drift", "notify", &assist.to_hex(), "--priority", "urgent", "--title", "Assist", ASSIST_BODY])).await,
        run(strs(&["drift", "push", &assist.to_hex(), ASSIST_BODY])).await,
        run(strs(&["drift", "notify", "notify-target", "--priority", "high", "--title", "Ordinary", "ordinary body"])).await,
    ];
    let outcomes: Vec<(i32, String)> = sent.iter().map(|r| (r.exit_code, format!("{}{}", r.stdout, r.stderr))).collect();
    assert_eq!(outcomes[4].0, 0, "the ordinary notification: {}", outcomes[4].1);

    let mut gate = PolicyGate::new(NotifyPolicy::default());
    let publisher = NtfyPublisher::new(format!("http://{mock_addr}/up-kaijutsu-test"), Some("test-token".into())).unwrap();
    let mut daemon_saw_assist = false;
    let mut published = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() { break }
        // Both streams: the daemon's is what runs in production, the owner's is the worst case.
        for (stream, events) in [("daemon", &mut notifier_events), ("owner", &mut owner_events)] {
            while let Ok(event) = events.try_recv() {
                let ServerEvent::BlockInserted { context_id, block } = event else { continue };
                if stream == "daemon" && context_id == assist { daemon_saw_assist = true }
                if let FilterDecision::Publish(payload) = gate.evaluate(context_id, None, "astra".into(), &block, 1_000, 600) {
                    // Everything the daemon may page about is a non-console, non-assist notification.
                    assert!(context_id != assist && context_id != console, "{stream}: paged for {context_id}: {payload:?}");
                    published += 1;
                    publisher.publish(&payload).await.unwrap();
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!daemon_saw_assist, "the daemon's key was sent events of the private assist");
    assert!(published >= 1, "control: the ordinary notification pages");

    // What reached the phone.
    let mut requests = Vec::new();
    while let Ok(Some(req)) = tokio::time::timeout(Duration::from_millis(200), http_rx.recv()).await { requests.push(req) }
    assert!(!requests.is_empty());
    for req in &requests {
        for secret in [ASSIST_SECRET, HELD_BODY, ASSIST_BODY, "ordinary body"] {
            assert!(!req.contains(secret), "ntfy request leaked {secret}: {req}");
        }
        assert!(!req.contains("Held") && !req.contains("Assist"), "a held or assist notification title reached ntfy: {req}");
    }
    eprintln!("send outcomes (held console notify, held console push, assist notify, assist push, ordinary): {outcomes:?}");
}
