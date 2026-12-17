//! Who may be on the peer roster, who may pop an editor, and who may be an
//! audio node.
//!
//! The kernel no longer calls peers back. A nick belongs to the principal
//! holding it; `invokePeer` is retired; an editor pop-up reaches only the
//! principals that opened the session; and `kj audio` reaches a daemon only
//! when its connection authenticated as the character named exactly the node.

use crate::common;
use common::*;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use capnp::capability::Promise;
use kaijutsu_client::{
    EditorState, KernelHandle, PeerConfig, RpcClient, ServerEvent, editor_events_channel,
};
use russh::keys::{Algorithm, PrivateKey};
use tokio::sync::broadcast::Receiver;

/// A principal the test server knows besides its root.
struct Extra {
    /// SSH username presented (the kernel authenticates by key, not name).
    name: &'static str,
    /// The character this principal is, if any.
    character: Option<&'static str>,
}

struct World {
    addr: SocketAddr,
    kernel: kaijutsu_server::SharedKernel,
    keys: HashMap<&'static str, Arc<PrivateKey>>,
}

/// A server with `extras` bound next to the root principal.
async fn world(extras: &[Extra]) -> World {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = kaijutsu_server::SshServerConfig::ephemeral(addr.port());
    register_root_key(addr, config.root_key());

    let auth = kaijutsu_server::AuthDb::open(config.auth_db_path.as_ref().expect("an ephemeral auth db")).unwrap();
    let db = kaijutsu_kernel::kernel_db::KernelDb::open(
        config.data_dir.as_ref().expect("an ephemeral data dir").join("kernel.db"),
    )
    .unwrap();
    let mut keys = HashMap::new();
    keys.insert("root", config.root_key());
    for extra in extras {
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let principal = kaijutsu_types::PrincipalId::new();
        auth.add_key(principal, key.public_key(), Some(extra.name)).unwrap();
        if let Some(name) = extra.character {
            db.insert_character(&kaijutsu_kernel::kernel_db::CharacterRow {
                rc_dir: None,
                console_ctx: None,
                mcp_hub_ctx: None,
                principal_id: principal,
                name: name.to_string(),
                created_at: kaijutsu_types::now_millis() as i64,
                retired_at: None,
                handoff_ctx: None,
                root_ctx: None,
                root: false,
            })
            .unwrap();
        }
        keys.insert(extra.name, Arc::new(key));
    }
    drop(db);

    let (kernel_tx, kernel_rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_local(async move {
        kaijutsu_server::SshServer::new(config)
            .run_on_listener_with_kernel_sink(listener, kernel_tx)
            .await
            .unwrap();
    });
    let kernel = kernel_rx.await.expect("the server hands over its kernel");
    tokio::task::yield_now().await;
    World { addr, kernel, keys }
}

impl World {
    async fn client(&self, who: &str) -> RpcClient {
        let key = self.keys[who].clone();
        let config = kaijutsu_client::SshConfig {
            host: self.addr.ip().to_string(),
            port: self.addr.port(),
            username: who.to_string(),
            key_source: kaijutsu_client::KeySource::InMemory(key),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        };
        let mut ssh = kaijutsu_client::SshClient::new(config);
        let channel = ssh.connect().await.unwrap();
        let mut client = RpcClient::new(channel.into_stream()).await.unwrap();
        client.retain_ssh_session(ssh);
        client
    }

    async fn handle(&self, who: &str) -> (RpcClient, KernelHandle) {
        let client = self.client(who).await;
        let (handle, _) = client.bind_kernel().await.unwrap();
        (client, handle)
    }

    /// The raw kernel capability of `who`, for calls the client library no
    /// longer makes (a retired method) and for impersonating an older client.
    async fn raw_kernel(&self, who: &str) -> (kaijutsu_client::kaijutsu_capnp::kernel::Client, kaijutsu_client::SshClient) {
        let config = kaijutsu_client::SshConfig {
            host: self.addr.ip().to_string(),
            port: self.addr.port(),
            username: who.to_string(),
            key_source: kaijutsu_client::KeySource::InMemory(self.keys[who].clone()),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        };
        let mut ssh = kaijutsu_client::SshClient::new(config);
        let channel = ssh.connect().await.unwrap();
        let compat = tokio_util::compat::TokioAsyncReadCompatExt::compat(channel.into_stream());
        let (reader, writer) = futures::AsyncReadExt::split(compat);
        let network = Box::new(capnp_rpc::twoparty::VatNetwork::new(
            futures::io::BufReader::new(reader),
            futures::io::BufWriter::new(writer),
            capnp_rpc::rpc_twoparty_capnp::Side::Client,
            Default::default(),
        ));
        let mut system = capnp_rpc::RpcSystem::new(network, None);
        let world: kaijutsu_client::kaijutsu_capnp::world::Client =
            system.bootstrap(capnp_rpc::rpc_twoparty_capnp::Side::Server);
        tokio::task::spawn_local(system);
        let mut request = world.bind_kernel_request();
        request.get().set_wire_version(kaijutsu_types::WIRE_VERSION);
        let response = request.send().promise.await.unwrap();
        (response.get().unwrap().get_kernel().unwrap(), ssh)
    }
}

fn peer(nick: &str, instance: &str) -> PeerConfig {
    PeerConfig { nick: nick.to_string(), instance: instance.to_string() }
}

fn audio_node_channel() -> std::sync::mpsc::Sender<kaijutsu_client::AudioNodeInvocation> {
    std::sync::mpsc::channel().0
}

const OTHER: Extra = Extra { name: "other", character: None };
const ZORAK: Extra = Extra { name: "zorak", character: Some("audio/zorak") };
const MOLTAR: Extra = Extra { name: "moltar", character: Some("audio/moltar") };

/// A script the server seeds into rc on a fresh kernel.
const RC_PATH: &str = "/config/rc/kohai/create/S00-stance.kai";

async fn roster(handle: &KernelHandle) -> Vec<String> {
    let mut nicks: Vec<String> = handle.list_peers().await.unwrap().into_iter().map(|p| p.nick).collect();
    nicks.sort();
    nicks
}

// ── invokePeer is retired ───────────────────────────────────────────────────

#[test]
fn invoke_peer_is_refused_for_every_caller() {
    run_local(|| async {
        let w = world(&[OTHER]).await;
        // A peer to aim at: under the old method this call reached it.
        let (_c, victim) = w.handle("root").await;
        victim.attach_peer(&peer("kaijutsu-app", "win")).await.unwrap();

        for who in ["root", "other"] {
            let (kernel, _ssh) = w.raw_kernel(who).await;
            let err = kernel
                .retired73_request()
                .send()
                .promise
                .await
                .err()
                .unwrap_or_else(|| panic!("{who}: the retired invokePeer slot must refuse the call"));
            assert_eq!(err.kind, capnp::ErrorKind::Unimplemented, "{who}: {err}");
        }
    });
}

// ── a nick belongs to the principal holding it ──────────────────────────────

#[test]
fn a_held_nick_refuses_another_principal_and_only_the_owner_detaches() {
    run_local(|| async {
        let w = world(&[OTHER]).await;
        let (_root_client, root) = w.handle("root").await;
        let (_other_client, other) = w.handle("other").await;
        root.attach_peer(&peer("kaijutsu-app", "root-win")).await.unwrap();

        let err = other
            .attach_peer(&peer("kaijutsu-app", "other-win"))
            .await
            .expect_err("another principal must not attach under a held nick");
        assert!(err.to_string().contains("held by another principal"), "{err}");
        assert_eq!(roster(&root).await, vec!["kaijutsu-app".to_string()], "the refused attach registered nothing");

        let (raw_other, _ssh_other) = w.raw_kernel("other").await;
        let mut detach = raw_other.detach_peer_request();
        detach.get().set_nick("kaijutsu-app");
        let err = detach.send().promise.await.err().expect("a non-owner must not detach");
        assert!(err.to_string().contains("belongs to another principal"), "{err}");
        assert_eq!(roster(&root).await.len(), 1, "the refused detach removed nothing");

        let (raw_root, _ssh_root) = w.raw_kernel("root").await;
        let mut detach = raw_root.detach_peer_request();
        detach.get().set_nick("kaijutsu-app");
        detach.send().promise.await.expect("the owner detaches");
        assert!(roster(&root).await.is_empty());

        other.attach_peer(&peer("kaijutsu-app", "other-win")).await.expect("a freed nick can be taken");
    });
}

// ── editor pop-up ───────────────────────────────────────────────────────────

async fn next_open(rx: &mut Receiver<ServerEvent>) -> EditorState {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), rx.recv()).await {
            Ok(Ok(ServerEvent::EditorOpen { state })) => return state,
            Ok(Ok(_)) => continue,
            Ok(Err(e)) => panic!("editor push channel error: {e}"),
            Err(_) => panic!("timed out waiting for an EditorOpen push"),
        }
    }
}

/// True when no `EditorOpen` arrives within `wait`.
async fn no_open(rx: &mut Receiver<ServerEvent>, wait: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Ok(ServerEvent::EditorOpen { .. })) => return false,
            Ok(Ok(_)) => continue,
            Ok(Err(_)) | Err(_) => return true,
        }
    }
}

async fn subscribed(handle: &KernelHandle) -> Receiver<ServerEvent> {
    let (callback, rx) = editor_events_channel(64);
    handle.subscribe_editor(callback).await.unwrap();
    rx
}

#[test]
fn an_editor_open_reaches_only_the_openers_subscriptions() {
    run_local(|| async {
        let w = world(&[OTHER]).await;
        let (_c1, a1) = w.handle("root").await;
        let (_c2, a2) = w.handle("root").await;
        let (_c3, other) = w.handle("other").await;
        let mut rx_a1 = subscribed(&a1).await;
        let mut rx_a2 = subscribed(&a2).await;
        let mut rx_other = subscribed(&other).await;
        // The old fallback addressed the newest app peer of ANY principal.
        other.attach_peer(&peer("kaijutsu-app", "others-app")).await.unwrap();

        let ctx = create_context(&a1, "editor-open").await.unwrap();
        a1.join_context(ctx, "app-instance").await.unwrap();
        a1.execute(&format!("vi {RC_PATH}")).await.expect("execute vi");

        for (name, rx) in [("a1", &mut rx_a1), ("a2", &mut rx_a2)] {
            let state = next_open(rx).await;
            assert_eq!(state.path, RC_PATH, "{name}: the push carries the path");
            assert!(!state.text.is_empty(), "{name}: the push carries the text to draw");
        }
        assert!(
            no_open(&mut rx_other, Duration::from_secs(1)).await,
            "another principal's window must never be asked to open the opener's file"
        );

        // `fg` re-foregrounds through the same push.
        a1.execute("fg").await.expect("execute fg");
        assert_eq!(next_open(&mut rx_a1).await.path, RC_PATH, "fg pops the editor again");
    });
}

#[test]
fn an_editor_open_with_no_subscriber_of_the_opener_signals_nobody() {
    run_local(|| async {
        let w = world(&[OTHER]).await;
        let (_c1, root) = w.handle("root").await;
        let (_c2, other) = w.handle("other").await;
        let mut rx_other = subscribed(&other).await;
        other.attach_peer(&peer("kaijutsu-app", "others-app")).await.unwrap();

        let ctx = create_context(&root, "editor-open-headless").await.unwrap();
        root.join_context(ctx, "tui-instance").await.unwrap();
        root.execute(&format!("vi {RC_PATH}")).await.expect("execute vi");

        assert!(
            no_open(&mut rx_other, Duration::from_secs(2)).await,
            "with no renderer of the opener's, nobody is signalled (no newest-app fallback)"
        );
    });
}

/// A client that predates `onEditorOpen` answers it as unimplemented.
struct OldEditorClient {
    states: tokio::sync::mpsc::UnboundedSender<u64>,
}

#[allow(refining_impl_trait)]
impl kaijutsu_client::kaijutsu_capnp::editor_events::Server for OldEditorClient {
    fn on_editor_state(
        self: Rc<Self>,
        params: kaijutsu_client::kaijutsu_capnp::editor_events::OnEditorStateParams,
        _results: kaijutsu_client::kaijutsu_capnp::editor_events::OnEditorStateResults,
    ) -> Promise<(), capnp::Error> {
        let session = params.get().and_then(|p| p.get_state()).map(|s| s.get_session());
        match session {
            Ok(session) => {
                let _ = self.states.send(session);
                Promise::ok(())
            }
            Err(e) => Promise::err(e),
        }
    }
}

#[test]
fn a_client_without_on_editor_open_keeps_its_subscription() {
    run_local(|| async {
        let w = world(&[]).await;
        let (client, handle) = w.handle("root").await;
        let identity = client.whoami().await.unwrap();
        let (old_kernel, _ssh) = w.raw_kernel("root").await;
        let (states_tx, mut states) = tokio::sync::mpsc::unbounded_channel();
        let callback: kaijutsu_client::kaijutsu_capnp::editor_events::Client =
            capnp_rpc::new_client(OldEditorClient { states: states_tx });
        let mut subscribe = old_kernel.subscribe_editor_request();
        subscribe.get().set_callback(callback);
        subscribe.send().promise.await.expect("subscribe as an old client");

        let ctx = create_context(&handle, "skew").await.unwrap();
        let opener = kaijutsu_kernel::editor::EditorOpener {
            principal: identity.principal_id,
            performer: identity.principal_id,
            reviewer: None,
            context_id: ctx,
            session_id: kaijutsu_types::SessionId::new(),
        };
        // Two opens: the first is answered unimplemented, the second must not even be sent.
        let (session, _) = w.kernel.kernel.editor_open_signaled(&[RC_PATH.to_string()], Some(opener.clone())).await.unwrap();
        w.kernel.kernel.editor_open_signaled(&[RC_PATH.to_string()], Some(opener)).await.unwrap();

        // The subscription lives: state pushes still reach the old client.
        handle.editor_keys(session.as_u64(), "ix<Esc>").await.unwrap();
        let pushed = tokio::time::timeout(Duration::from_secs(5), states.recv())
            .await
            .expect("an old client's subscription must survive an unimplemented onEditorOpen")
            .expect("state channel");
        assert_eq!(pushed, session.as_u64());
        handle.editor_quit(session.as_u64()).await.unwrap();
    });
}

// ── audio nodes ─────────────────────────────────────────────────────────────

#[test]
fn an_audio_node_name_must_have_the_audio_host_shape() {
    run_local(|| async {
        // Each character is named exactly what it attaches as, so only the
        // shape can refuse it.
        let w = world(&[
            Extra { name: "bare", character: Some("zorak") },
            Extra { name: "deep", character: Some("audio/a/b") },
            Extra { name: "hostless", character: Some("audio/") },
        ])
        .await;
        for (who, node) in [("bare", "zorak"), ("deep", "audio/a/b"), ("hostless", "audio/")] {
            let (_c, handle) = w.handle(who).await;
            let err = handle
                .attach_audio_node(&peer(node, "i1"), audio_node_channel())
                .await
                .expect_err(&format!("'{node}' is not an audio node name"));
            assert!(err.to_string().contains("not an audio node name"), "{node}: {err}");
        }
        assert_eq!(w.kernel.kernel.audio_nodes().read().count(), 0);
    });
}

#[test]
fn only_the_character_named_the_node_may_attach_it() {
    run_local(|| async {
        let w = world(&[OTHER, ZORAK, MOLTAR]).await;

        let wrong: [(&str, &str); 4] = [
            ("zorak", "audio/moltar"), // another node's name
            ("root", "audio/zorak"),   // a character that is not the node
            ("other", "audio/zorak"),  // a principal with no character
            ("moltar", "audio/zorak"),
        ];
        for (who, node) in wrong {
            let (_c, handle) = w.handle(who).await;
            let err = handle
                .attach_audio_node(&peer(node, "i1"), audio_node_channel())
                .await
                .expect_err(&format!("{who} must not attach {node}"));
            assert!(err.to_string().contains("not the character"), "{who} as {node}: {err}");
        }
        assert_eq!(w.kernel.kernel.audio_nodes().read().count(), 0, "no refused attach registers a node");
        assert!(w.kernel.kernel.list_peers().await.is_empty(), "nor a roster entry");

        let (_c, zorak) = w.handle("zorak").await;
        zorak.attach_audio_node(&peer("audio/zorak", "i1"), audio_node_channel()).await.expect("the node's own identity attaches");
        assert_eq!(w.kernel.kernel.audio_nodes().read().instances_of("audio/zorak").len(), 1);
        assert_eq!(roster(&zorak).await, vec!["audio/zorak".to_string()], "an audio node is on the roster too");
    });
}

#[test]
fn an_audio_node_reconnect_replaces_and_a_stale_disconnect_is_harmless() {
    run_local(|| async {
        let w = world(&[ZORAK]).await;
        let old = w.client("zorak").await;
        let (old_handle, _) = old.bind_kernel().await.unwrap();
        old_handle.attach_audio_node(&peer("audio/zorak", "same"), audio_node_channel()).await.unwrap();

        // The daemon's network blipped: it reconnects before the kernel notices.
        let (_new_client, new_handle) = w.handle("zorak").await;
        new_handle.attach_audio_node(&peer("audio/zorak", "same"), audio_node_channel()).await.unwrap();
        let newest = w.kernel.kernel.audio_nodes().read().instances_of("audio/zorak");
        assert_eq!(newest.len(), 1, "same principal, same instance: replaced");

        // The old connection dies AFTER the re-attach.
        drop(old_handle);
        drop(old);
        tokio::time::sleep(Duration::from_millis(600)).await;
        let left = w.kernel.kernel.audio_nodes().read().instances_of("audio/zorak");
        assert_eq!(left.len(), 1, "the stale teardown must not detach the newer attach");
        assert_eq!(left[0].attach_id, newest[0].attach_id);
        assert_eq!(roster(&new_handle).await, vec!["audio/zorak".to_string()]);
    });
}

#[test]
fn an_audio_node_leaves_when_its_connection_does() {
    run_local(|| async {
        let w = world(&[ZORAK]).await;
        let (client, handle) = w.handle("zorak").await;
        handle.attach_audio_node(&peer("audio/zorak", "gone"), audio_node_channel()).await.unwrap();
        drop(handle);
        drop(client);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if w.kernel.kernel.audio_nodes().read().count() == 0 && w.kernel.kernel.list_peers().await.is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("an audio node outlived its connection");
    });
}

/// `kj audio devices` reaches the daemon through `attachAudioNode`, and a node
/// that attached only as an old-style roster peer is reported as too old.
#[test]
fn kj_audio_reaches_a_node_that_attached_and_names_one_that_is_too_old() {
    run_local(|| async {
        let w = world(&[ZORAK, MOLTAR]).await;
        let (_root_client, root) = w.handle("root").await;
        let roots = root.list_contexts().await.unwrap();
        let root_ctx = kaijutsu_client::choose_parent(None, &roots).unwrap().context_id;
        let devices = |node: &'static str| {
            let root = root.clone();
            async move {
                root.execute_kj_quiet(root_ctx, &["audio".into(), "devices".into(), "--node".into(), node.into()])
                    .await
                    .unwrap()
            }
        };

        let (_c, zorak) = w.handle("zorak").await;
        let (tx, rx) = std::sync::mpsc::channel::<kaijutsu_client::AudioNodeInvocation>();
        zorak.attach_audio_node(&peer("audio/zorak", "daemon-1"), tx).await.unwrap();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            while let Ok(invocation) = rx.recv() {
                let _ = seen_tx.send(invocation.action.clone());
                let _ = invocation.reply.send(Ok(br#"{"endpoints":[],"marker":"from-daemon"}"#.to_vec()));
            }
        });
        let answered = devices("audio/zorak").await;
        assert_eq!(answered.exit_code, 0, "{}", answered.stderr);
        assert!(answered.stdout.contains("from-daemon"), "{}", answered.stdout);
        assert_eq!(seen_rx.recv_timeout(Duration::from_secs(5)).unwrap(), "inventory");

        // An older audiod: roster presence only, no request channel.
        let (_c, moltar) = w.handle("moltar").await;
        moltar.attach_peer(&peer("audio/moltar", "old-daemon")).await.unwrap();
        let refused = devices("audio/moltar").await;
        assert_ne!(refused.exit_code, 0);
        assert!(refused.stderr.contains("too old"), "{}", refused.stderr);
    });
}
