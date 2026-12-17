//! End-to-end tests driving `MobileSession` against an ephemeral in-process
//! `kaijutsu-server` over real SSH + Cap'n Proto RPC.

use kaijutsu_android_core::{
    MobileConnectConfig, MobileConnectionState, MobileSession, generate_ed25519_keypair,
};
use kaijutsu_server::{AuthDb, SshServer, SshServerConfig};
use russh::keys::PublicKey;

/// Stand up an ephemeral kernel with a freshly generated phone keypair
/// registered in `auth.db`, then verify:
/// 1. TOFU via app-private `known_hosts` learns and authenticates over SSH.
/// 2. `list_contexts` and `refresh_transcript` hydrate without triggering
///    `fresh_public_replies` on existing history.
/// 3. `suspend()` parks cleanly in `Suspended` and `resume()` reconnects.
/// 4. `execute_kj` runs against the connected root console.
#[test]
fn mobile_session_roundtrip_tofu_suspend_and_resume() {
    let temp = tempfile::tempdir().expect("tempdir");
    let auth_path = temp.path().join("auth.db");
    let known_hosts_path = temp.path().join("app-private/known_hosts");

    // 1. Generate an on-device phone keypair just like Android first launch.
    let phone_kp = generate_ed25519_keypair("pixel11-test").expect("generate keypair");
    let phone_pub = PublicKey::from_openssh(&phone_kp.public_key_openssh).expect("parse pubkey");

    // 2. Start an ephemeral server in a background thread.
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    let auth_path_srv = auth_path.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut config = SshServerConfig::ephemeral_with_root(addr.port(), "amy");
            let db_path = config.data_dir.as_ref().unwrap().join("kernel.db");
            let amy_id = kaijutsu_kernel::KernelDb::open(&db_path)
                .unwrap()
                .get_character_by_name("amy")
                .unwrap()
                .expect("amy root character")
                .principal_id;

            let auth = AuthDb::open(&auth_path_srv).unwrap();
            auth.add_key(amy_id, &phone_pub, Some("pixel11-test"))
                .unwrap();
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

    let addr = addr_rx.recv().expect("server address");

    // 3. Connect MobileSession using the phone key and app-private known_hosts.
    let session = MobileSession::connect(MobileConnectConfig {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "amy".into(),
        private_key_openssh: phone_kp.private_key_openssh,
        known_hosts_path: Some(known_hosts_path.display().to_string()),
        pinned_fingerprint: None,
        insecure: false,
    })
    .expect("spawn MobileSession");

    let state = session
        .wait_connected(10_000)
        .expect("wait_connected succeeds");
    match state {
        MobileConnectionState::Connected {
            principal_name, ..
        } => {
            assert_eq!(principal_name.as_deref(), Some("amy"));
        }
        other => panic!("expected Connected, got {other:?}"),
    }
    assert!(
        known_hosts_path.exists(),
        "TOFU must persist server host key in app-private known_hosts"
    );

    // 4. List contexts and hydrate transcript baseline (never speaks history).
    let contexts = session.list_contexts().expect("list_contexts");
    let root = contexts
        .iter()
        .find(|c| c.is_root_console)
        .expect("root console present");
    let snap = session
        .refresh_transcript(&root.context_id, false)
        .expect("refresh_transcript");
    assert!(
        snap.fresh_public_replies.is_empty(),
        "initial baseline attach must never emit spoken replies"
    );

    // 5. Quick `kj` works over the mobile session.
    let kj_res = session
        .execute_kj(&root.context_id, vec!["whoami".into()])
        .expect("execute_kj whoami");
    assert!(kj_res.ok, "kj whoami should succeed: {}", kj_res.message);

    // 6. Ledger listing works (empty on fresh kernel).
    let asks = session.list_asks(false).expect("list_asks");
    assert!(asks.is_empty());

    // 7. Suspend (Android background) parks cleanly, then resume reconnects.
    session.suspend().expect("suspend");
    assert_eq!(session.connection_state(), MobileConnectionState::Suspended);

    session.resume().expect("resume");
    let resumed = session.wait_connected(10_000).expect("reconnect on resume");
    assert!(
        matches!(resumed, MobileConnectionState::Connected { .. }),
        "expected Connected after resume, got {resumed:?}"
    );
}
