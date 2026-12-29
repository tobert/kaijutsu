//! Who may be on the peer roster, who may pop an editor, and who may be an
//! audio node.
//!
//! The kernel does not call peers back. A nick belongs to the principal
//! holding it; an editor pop-up reaches only the principals that opened the
//! session; and `kj audio` reaches a daemon only when its connection
//! authenticated as the character named exactly the node.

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
pub(crate) struct Extra {
    /// SSH username presented (the kernel authenticates by key, not name).
    pub(crate) name: &'static str,
    /// The character this principal is, if any.
    pub(crate) character: Option<&'static str>,
    /// The character's row is retired.
    pub(crate) retired: bool,
}

pub(crate) struct World {
    pub(crate) addr: SocketAddr,
    pub(crate) kernel: kaijutsu_server::SharedKernel,
    keys: HashMap<&'static str, Arc<PrivateKey>>,
}

/// A server with `extras` bound next to the root principal.
pub(crate) async fn world(extras: &[Extra]) -> World {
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
        let role = if extra.character.is_some_and(|name| name.starts_with("audio/")) {
            kaijutsu_server::KeyRole::Audio
        } else {
            kaijutsu_server::KeyRole::Unknown
        };
        auth.add_key_with_role(principal, key.public_key(), Some(extra.name), role).unwrap();
        if let Some(name) = extra.character {
            db.insert_character(&kaijutsu_kernel::kernel_db::CharacterRow {
                rc_dir: None,
                console_ctx: None,
                mcp_hub_ctx: None,
                principal_id: principal,
                name: name.to_string(),
                created_at: kaijutsu_types::now_millis() as i64,
                retired_at: extra.retired.then_some(1),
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
    pub(crate) async fn client(&self, who: &str) -> RpcClient {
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

    /// A reconnecting actor for `who`, dialing `addr` (the server's own, or a
    /// proxy in front of it).
    pub(crate) fn actor(&self, addr: SocketAddr, who: &str, instance: &str) -> kaijutsu_client::ActorHandle {
        let config = kaijutsu_client::SshConfig {
            host: addr.ip().to_string(),
            port: addr.port(),
            username: who.to_string(),
            key_source: kaijutsu_client::KeySource::InMemory(self.keys[who].clone()),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        };
        kaijutsu_client::spawn_actor(config, None, instance.to_string(), false)
    }

    /// A reconnecting audio-rig actor for `who`, connecting directly on
    /// `kaijutsu-audio` without opening `kaijutsu-ui`.
    pub(crate) fn audio_actor(&self, addr: SocketAddr, who: &str, instance: &str) -> kaijutsu_client::ActorHandle {
        let config = kaijutsu_client::SshConfig {
            host: addr.ip().to_string(),
            port: addr.port(),
            username: who.to_string(),
            key_source: kaijutsu_client::KeySource::InMemory(self.keys[who].clone()),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        };
        kaijutsu_client::spawn_audio_actor(config, instance.to_string())
    }

    pub(crate) async fn handle(&self, who: &str) -> (RpcClient, KernelHandle) {
        let client = self.client(who).await;
        let (handle, _) = client.bind_kernel().await.unwrap();
        (client, handle)
    }

    /// Connect an audio rig over `kaijutsu-audio` directly (never opening
    /// `kaijutsu-ui`) and return `(RpcClient, KernelHandle)`.
    pub(crate) async fn try_audio_rig_handle(
        &self,
        who: &str,
    ) -> Result<(RpcClient, KernelHandle), kaijutsu_client::ConnectError> {
        let config = kaijutsu_client::SshConfig {
            host: self.addr.ip().to_string(),
            port: self.addr.port(),
            username: who.to_string(),
            key_source: kaijutsu_client::KeySource::InMemory(self.keys[who].clone()),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        };
        let client = kaijutsu_client::connect_ssh_audio(config).await?;
        let (handle, _) = client.bind_audio().await?;
        Ok((client, handle))
    }

    pub(crate) async fn audio_rig_handle(&self, who: &str) -> (RpcClient, KernelHandle) {
        self.try_audio_rig_handle(who).await.unwrap()
    }

    /// Open a dedicated `kaijutsu-audio` subsystem handle for an audio rig key.
    pub(crate) async fn audio_handle(&self, who: &str) -> (kaijutsu_client::audio_capnp::audio::Client, kaijutsu_client::SshClient, tokio::task::JoinHandle<capnp::Result<()>>) {
        let config = kaijutsu_client::SshConfig {
            host: self.addr.ip().to_string(),
            port: self.addr.port(),
            username: who.to_string(),
            key_source: kaijutsu_client::KeySource::InMemory(self.keys[who].clone()),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        };
        let mut ssh = kaijutsu_client::SshClient::new(config);
        let channel = ssh.connect_subsystem(kaijutsu_types::SSH_AUDIO_SUBSYSTEM).await.unwrap();
        let compat = tokio_util::compat::TokioAsyncReadCompatExt::compat(channel.into_stream());
        let (reader, writer) = futures::AsyncReadExt::split(compat);
        let network = Box::new(capnp_rpc::twoparty::VatNetwork::new(
            futures::io::BufReader::new(reader),
            futures::io::BufWriter::new(writer),
            capnp_rpc::rpc_twoparty_capnp::Side::Client,
            kaijutsu_wire::audio_reader_options(),
        ));
        let mut rpc_system = capnp_rpc::RpcSystem::new(network, None);
        let world: kaijutsu_client::audio_capnp::audio_world::Client =
            rpc_system.bootstrap(capnp_rpc::rpc_twoparty_capnp::Side::Server);
        let task = tokio::task::spawn_local(rpc_system);
        let mut req = world.bind_audio_request();
        req.get().set_wire_version(kaijutsu_types::AUDIO_WIRE_VERSION);
        let resp = req.send().promise.await.unwrap();
        let audio = resp.get().unwrap().get_audio().unwrap();
        (audio, ssh, task)
    }

    /// The raw kernel capability of `who`, for calls the client library does
    /// not make.
    async fn raw_kernel(&self, who: &str) -> (kaijutsu_client::ui_capnp::ui_kernel::Client, kaijutsu_client::SshClient) {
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
        let world: kaijutsu_client::ui_capnp::ui_world::Client =
            system.bootstrap(capnp_rpc::rpc_twoparty_capnp::Side::Server);
        tokio::task::spawn_local(system);
        let mut request = world.bind_ui_request();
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

const OTHER: Extra = Extra { name: "other", character: None, retired: false };
const ZORAK: Extra = Extra { name: "ember", character: Some("audio/ember"), retired: false };
const MOLTAR: Extra = Extra { name: "harbor", character: Some("audio/harbor"), retired: false };

/// A script the server seeds into rc on a fresh kernel.
const RC_PATH: &str = "/config/rc/actor/create/S00-stance.kai";

async fn roster(handle: &KernelHandle) -> Vec<String> {
    let mut nicks: Vec<String> = handle.list_peers().await.unwrap().into_iter().map(|p| p.nick).collect();
    nicks.sort();
    nicks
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

/// True when no push of any kind arrives within `wait`: a principal that is
/// not a session's typist hears nothing of it, not just no open.
async fn nothing_arrives(rx: &mut Receiver<ServerEvent>, wait: Duration) -> bool {
    match tokio::time::timeout(wait, rx.recv()).await {
        Ok(Ok(event)) => {
            eprintln!("unexpected push: {event:?}");
            false
        }
        Ok(Err(_)) | Err(_) => true,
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
        a1.shell_execute(&format!("vi {RC_PATH}"), ctx, true).await.expect("vi");

        for (name, rx) in [("a1", &mut rx_a1), ("a2", &mut rx_a2)] {
            let state = next_open(rx).await;
            assert_eq!(state.path, RC_PATH, "{name}: the push carries the path");
            assert!(!state.text.is_empty(), "{name}: the push carries the text to draw");
        }
        assert!(
            nothing_arrives(&mut rx_other, Duration::from_secs(1)).await,
            "another principal's window must never be asked to open the opener's file"
        );

        // `fg` re-foregrounds through the same push.
        a1.shell_execute("fg", ctx, true).await.expect("fg");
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
        root.shell_execute(&format!("vi {RC_PATH}"), ctx, true).await.expect("vi");

        assert!(
            nothing_arrives(&mut rx_other, Duration::from_secs(2)).await,
            "with no renderer of the opener's, nobody is signalled (no newest-app fallback)"
        );
    });
}

/// A client that predates `onEditorOpen` answers it as unimplemented.
struct OldEditorClient {
    states: tokio::sync::mpsc::UnboundedSender<u64>,
}

#[allow(refining_impl_trait)]
impl kaijutsu_client::ui_capnp::editor_events::Server for OldEditorClient {
    fn on_editor_state(
        self: Rc<Self>,
        params: kaijutsu_client::ui_capnp::editor_events::OnEditorStateParams,
        _results: kaijutsu_client::ui_capnp::editor_events::OnEditorStateResults,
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
        let callback: kaijutsu_client::ui_capnp::editor_events::Client =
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
            Extra { name: "bare", character: Some("ember"), retired: false },
            Extra { name: "deep", character: Some("audio/a/b"), retired: false },
            Extra { name: "hostless", character: Some("audio/"), retired: false },
            Extra { name: "dots", character: Some("audio/.."), retired: false },
            Extra { name: "dot", character: Some("audio/."), retired: false },
            Extra { name: "spaced", character: Some("audio/a b"), retired: false },
        ])
        .await;
        for (who, node) in [
            ("bare", "ember"),
            ("deep", "audio/a/b"),
            ("hostless", "audio/"),
            ("dots", "audio/.."),
            ("dot", "audio/."),
            ("spaced", "audio/a b"),
        ] {
            if who == "bare" {
                let (_c, handle) = w.handle(who).await;
                let err = handle
                    .attach_audio_node(&peer(node, "i1"), audio_node_channel())
                    .await
                    .expect_err(&format!("'{node}' is not an audio node name"));
                let text = err.to_string();
                assert!(
                    text.contains("not an audio node name") || text.contains("kaijutsu-audio refused"),
                    "{node}: {text}"
                );
            } else {
                let err = w
                    .try_audio_rig_handle(who)
                    .await
                    .err()
                    .expect(&format!("'{node}' must be refused on kaijutsu-audio"));
                let text = err.to_string();
                assert!(
                    text.contains("refused") || text.contains("not an audio node name"),
                    "{node}: {text}"
                );
            }
        }
        assert_eq!(w.kernel.kernel.audio_nodes().read().count(), 0);
    });
}

#[test]
fn only_the_character_named_the_node_may_attach_it() {
    run_local(|| async {
        let w = world(&[OTHER, ZORAK, MOLTAR]).await;

        // `KeyRole::Audio` rigs are strictly barred from `kaijutsu-ui`, while
        // non-audio principals are barred from `kaijutsu-audio`.
        for (who, node) in [("ember", "audio/harbor"), ("harbor", "audio/ember")] {
            let (_c, handle) = w.audio_rig_handle(who).await;
            let err = handle
                .attach_audio_node(&peer(node, "i1"), audio_node_channel())
                .await
                .expect_err(&format!("{who} must not attach {node}"));
            assert!(err.to_string().contains("not the character"), "{who} as {node}: {err}");
        }
        for (who, node) in [("root", "audio/ember"), ("other", "audio/ember")] {
            let (_c, handle) = w.handle(who).await;
            let err = handle
                .attach_audio_node(&peer(node, "i1"), audio_node_channel())
                .await
                .expect_err(&format!("{who} must not attach {node}"));
            assert!(
                err.to_string().contains("refused") || err.to_string().contains("not the character"),
                "{who} as {node}: {err}"
            );
        }
        assert_eq!(w.kernel.kernel.audio_nodes().read().count(), 0, "no refused attach registers a node");
        assert!(w.kernel.kernel.list_peers().await.is_empty(), "nor a roster entry");

        let (_c, ember) = w.audio_rig_handle("ember").await;
        let (_cr, root) = w.handle("root").await;
        ember.attach_audio_node(&peer("audio/ember", "i1"), audio_node_channel()).await.expect("the node's own identity attaches");
        assert_eq!(w.kernel.kernel.audio_nodes().read().instances_of("audio/ember").len(), 1);
        assert_eq!(roster(&root).await, vec!["audio/ember".to_string()], "an audio node is on the roster too");
    });
}

#[test]
fn an_audio_node_reconnect_replaces_and_a_stale_disconnect_is_harmless() {
    run_local(|| async {
        let w = world(&[ZORAK]).await;
        let (old, old_handle) = w.audio_rig_handle("ember").await;
        old_handle.attach_audio_node(&peer("audio/ember", "same"), audio_node_channel()).await.unwrap();

        // The daemon's network blipped: it reconnects before the kernel notices.
        let (_new_client, new_handle) = w.audio_rig_handle("ember").await;
        let (_cr, root) = w.handle("root").await;
        new_handle.attach_audio_node(&peer("audio/ember", "same"), audio_node_channel()).await.unwrap();
        let newest = w.kernel.kernel.audio_nodes().read().instances_of("audio/ember");
        assert_eq!(newest.len(), 1, "same principal, same instance: replaced");

        // The old connection dies AFTER the re-attach.
        drop(old_handle);
        drop(old);
        tokio::time::sleep(Duration::from_millis(600)).await;
        let left = w.kernel.kernel.audio_nodes().read().instances_of("audio/ember");
        assert_eq!(left.len(), 1, "the stale teardown must not detach the newer attach");
        assert_eq!(left[0].attach_id, newest[0].attach_id);
        assert_eq!(roster(&root).await, vec!["audio/ember".to_string()]);
    });
}

#[test]
fn an_audio_node_leaves_when_its_connection_does() {
    run_local(|| async {
        let w = world(&[ZORAK]).await;
        let (client, handle) = w.audio_rig_handle("ember").await;
        handle.attach_audio_node(&peer("audio/ember", "gone"), audio_node_channel()).await.unwrap();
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

/// `kj audio devices` reaches the daemon through `attachAudioNode`.
#[test]
fn kj_audio_reaches_a_node_that_attached() {
    run_local(|| async {
        let w = world(&[ZORAK]).await;
        let (_root_client, root) = w.handle("root").await;
        let roots = root.list_contexts().await.unwrap();
        let root_ctx = kaijutsu_client::choose_parent(None, &roots).unwrap().context_id;

        let (_c, ember) = w.audio_rig_handle("ember").await;
        let (tx, rx) = std::sync::mpsc::channel::<kaijutsu_client::AudioNodeInvocation>();
        ember.attach_audio_node(&peer("audio/ember", "daemon-1"), tx).await.unwrap();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            while let Ok(invocation) = rx.recv() {
                let _ = seen_tx.send(invocation.action.clone());
                let _ = invocation.reply.send(Ok(br#"{"endpoints":[],"marker":"from-daemon"}"#.to_vec()));
            }
        });
        let answered = root
            .execute_kj_quiet(root_ctx, &["audio".into(), "devices".into(), "--node".into(), "audio/ember".into()])
            .await
            .unwrap();
        assert_eq!(answered.exit_code, 0, "{}", answered.stderr);
        assert!(answered.stdout.contains("from-daemon"), "{}", answered.stdout);
        assert_eq!(seen_rx.recv_timeout(Duration::from_secs(5)).unwrap(), "inventory");
    });
}

const GONE: Extra = Extra { name: "gone", character: Some("audio/gone"), retired: true };

/// Only `attachAudioNode` holds an `audio/` nick, so a squatter on the roster
/// cannot keep the real daemon out, and a roster detach cannot drop a node.
#[test]
fn audio_nicks_are_reserved_for_audio_nodes() {
    run_local(|| async {
        let w = world(&[ZORAK]).await;
        let (_c1, root) = w.handle("root").await;
        let (_c2, ember) = w.audio_rig_handle("ember").await;

        let err = root
            .attach_peer(&peer("audio/ember", "squat"))
            .await
            .expect_err("root must not take an audio nick through attachPeer");
        assert!(err.to_string().contains("reserved for audio nodes"), "root: {err}");
        assert!(w.kernel.kernel.list_peers().await.is_empty(), "the squatter registered nothing");

        ember.attach_audio_node(&peer("audio/ember", "daemon"), audio_node_channel()).await.expect("the real daemon attaches");

        // Disconnecting is how a node leaves; detachPeer refuses even a UI caller.
        let (raw, _ssh) = w.raw_kernel("root").await;
        let mut detach = raw.detach_peer_request();
        detach.get().set_nick("audio/ember");
        let err = detach.send().promise.await.err().expect("detachPeer must refuse an audio nick");
        assert!(err.to_string().contains("reserved for audio nodes"), "{err}");
        assert_eq!(w.kernel.kernel.audio_nodes().read().instances_of("audio/ember").len(), 1);
        assert_eq!(roster(&root).await, vec!["audio/ember".to_string()]);
    });
}

/// The registry key of an instance-less peer is its nick, so an instance equal
/// to someone else's nick must not take that peer's entry.
#[test]
fn a_peer_instance_equal_to_anothers_nick_cannot_overwrite_it() {
    run_local(|| async {
        let w = world(&[OTHER]).await;
        let (_c1, root) = w.handle("root").await;
        let (_c2, other) = w.handle("other").await;
        root.attach_peer(&peer("kaijutsu-app", "")).await.unwrap();

        let err = other
            .attach_peer(&peer("evil", "kaijutsu-app"))
            .await
            .expect_err("an instance equal to a held key must be refused");
        assert!(err.to_string().contains("held by another principal or nick"), "{err}");

        // The same principal cannot alias its own entry under another nick either.
        let err = root.attach_peer(&peer("tui", "kaijutsu-app")).await.expect_err("another nick at the same key");
        assert!(err.to_string().contains("held by another principal or nick"), "{err}");

        let peers = w.kernel.kernel.list_peers().await;
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].nick, "kaijutsu-app", "the victim's entry is intact");
    });
}

/// A restarted daemon has a new instance token while the old connection may be
/// half open: the newest attach is the node.
#[test]
fn a_restarted_audiod_with_a_new_instance_replaces_the_old_one() {
    run_local(|| async {
        let w = world(&[ZORAK]).await;
        let (_old_client, old) = w.audio_rig_handle("ember").await;
        old.attach_audio_node(&peer("audio/ember", "old-instance"), audio_node_channel()).await.unwrap();
        let (_new_client, new) = w.audio_rig_handle("ember").await;
        new.attach_audio_node(&peer("audio/ember", "new-instance"), audio_node_channel()).await.unwrap();

        let nodes = w.kernel.kernel.audio_nodes().read().instances_of("audio/ember");
        assert_eq!(nodes.iter().map(|n| n.instance.as_str()).collect::<Vec<_>>(), ["new-instance"]);
        let peers = w.kernel.kernel.list_peers().await;
        assert_eq!(peers.iter().map(|p| p.instance.as_str()).collect::<Vec<_>>(), ["new-instance"], "the roster agrees");

        // The old connection finally dies; the new attach stands.
        drop(old);
        drop(_old_client);
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(w.kernel.kernel.audio_nodes().read().instances_of("audio/ember").len(), 1);
        assert_eq!(w.kernel.kernel.list_peers().await.len(), 1);
    });
}

/// An inventory report is the kernel's picture of a node's rig: only that
/// node's own identity may send it.
#[test]
fn an_audio_inventory_report_needs_the_nodes_own_identity() {
    run_local(|| async {
        let w = world(&[OTHER, ZORAK, GONE]).await;
        let report = br#"{"endpoints":[]}"#;
        let (_c, ember) = w.audio_rig_handle("ember").await;
        ember.report_audio_inventory("audio/ember", 1, 1, report).await.expect("the node reports for itself");

        for node in ["audio/harbor", "audio-ember", "audio/.."] {
            let err = ember
                .report_audio_inventory(node, 1, 1, report)
                .await
                .expect_err(&format!("ember must not report for {node}"));
            let text = err.to_string();
            assert!(text.contains("not the character") || text.contains("not an audio node name"), "ember/{node}: {text}");
        }
        for who in ["root", "other"] {
            let (_c, handle) = w.handle(who).await;
            let err = handle
                .report_audio_inventory("audio/ember", 1, 1, report)
                .await
                .expect_err(&format!("{who} must not report for audio/ember"));
            let text = err.to_string();
            assert!(text.contains("refused") || text.contains("not the character"), "{who}: {text}");
        }
        assert!(
            w.try_audio_rig_handle("gone").await.is_err(),
            "a retired audio character is refused at kaijutsu-audio handshake"
        );
    });
}

#[test]
fn a_retired_audio_character_is_told_it_is_retired() {
    run_local(|| async {
        let w = world(&[GONE]).await;
        let err = w
            .try_audio_rig_handle("gone")
            .await
            .err()
            .expect("a retired audio character must be refused on kaijutsu-audio");
        assert!(
            err.to_string().contains("refused") || err.to_string().contains("retired"),
            "{err}"
        );
        assert_eq!(w.kernel.kernel.audio_nodes().read().count(), 0);
    });
}

/// A client that implements neither `onEditorOpen` nor `onRegisterWrite`,
/// answering each as unimplemented while counting the calls it was sent.
struct CountingOldClient {
    opens: Rc<std::cell::Cell<u32>>,
    register_writes: Rc<std::cell::Cell<u32>>,
    states: tokio::sync::mpsc::UnboundedSender<u64>,
}

#[allow(refining_impl_trait)]
impl kaijutsu_client::ui_capnp::editor_events::Server for CountingOldClient {
    fn on_editor_state(
        self: Rc<Self>,
        params: kaijutsu_client::ui_capnp::editor_events::OnEditorStateParams,
        _results: kaijutsu_client::ui_capnp::editor_events::OnEditorStateResults,
    ) -> Promise<(), capnp::Error> {
        if let Ok(session) = params.get().and_then(|p| p.get_state()).map(|s| s.get_session()) {
            let _ = self.states.send(session);
        }
        Promise::ok(())
    }

    fn on_editor_open(
        self: Rc<Self>,
        _params: kaijutsu_client::ui_capnp::editor_events::OnEditorOpenParams,
        _results: kaijutsu_client::ui_capnp::editor_events::OnEditorOpenResults,
    ) -> Promise<(), capnp::Error> {
        self.opens.set(self.opens.get() + 1);
        Promise::err(capnp::Error::unimplemented("onEditorOpen".into()))
    }

    fn on_register_write(
        self: Rc<Self>,
        _params: kaijutsu_client::ui_capnp::editor_events::OnRegisterWriteParams,
        _results: kaijutsu_client::ui_capnp::editor_events::OnRegisterWriteResults,
    ) -> Promise<(), capnp::Error> {
        self.register_writes.set(self.register_writes.get() + 1);
        Promise::err(capnp::Error::unimplemented("onRegisterWrite".into()))
    }
}

/// Unimplemented answers latch: the method is not sent again, and the
/// subscription is not reaped as failing however many more would have come.
#[test]
fn an_unimplemented_newer_callback_is_latched_not_resent_and_never_reaps() {
    run_local(|| async {
        let w = world(&[]).await;
        let (client, handle) = w.handle("root").await;
        let (_second_client, second) = w.handle("root").await;
        let identity = client.whoami().await.unwrap();
        let (old_kernel, _ssh) = w.raw_kernel("root").await;
        let (states_tx, mut states) = tokio::sync::mpsc::unbounded_channel();
        let opens = Rc::new(std::cell::Cell::new(0));
        let register_writes = Rc::new(std::cell::Cell::new(0));
        let callback: kaijutsu_client::ui_capnp::editor_events::Client = capnp_rpc::new_client(CountingOldClient {
            opens: opens.clone(),
            register_writes: register_writes.clone(),
            states: states_tx,
        });
        let mut subscribe = old_kernel.subscribe_editor_request();
        subscribe.get().set_callback(callback);
        subscribe.send().promise.await.unwrap();

        let ctx = create_context(&handle, "latch").await.unwrap();
        let opener = kaijutsu_kernel::editor::EditorOpener {
            principal: identity.principal_id,
            performer: identity.principal_id,
            reviewer: None,
            context_id: ctx,
            session_id: kaijutsu_types::SessionId::new(),
        };
        // Far more opens than the reap threshold's failure count.
        let mut session = None;
        for _ in 0..8 {
            let (id, _) = w.kernel.kernel.editor_open_signaled(&[RC_PATH.to_string()], Some(opener)).await.unwrap();
            session = Some(id);
        }
        let session = session.unwrap().as_u64();
        // Register writes made on another connection of the same principal.
        for _ in 0..4 {
            second.editor_keys(session, "yy").await.unwrap();
        }
        // State pushes still arrive: the subscription was never dropped.
        handle.editor_keys(session, "ix<Esc>").await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), states.recv()).await.expect("alive").expect("channel");
        tokio::time::sleep(Duration::from_millis(300)).await;

        assert_eq!(opens.get(), 1, "onEditorOpen is sent once, then latched");
        assert_eq!(register_writes.get(), 1, "onRegisterWrite is sent once, then latched");
        handle.editor_quit(session).await.unwrap();
    });
}

/// A session's state and close pushes reach its typists' subscriptions only.
#[test]
fn editor_state_and_close_pushes_reach_only_the_sessions_typists() {
    run_local(|| async {
        let w = world(&[OTHER]).await;
        let (_c1, root) = w.handle("root").await;
        let (_c2, other) = w.handle("other").await;
        let mut rx_root = subscribed(&root).await;
        let mut rx_other = subscribed(&other).await;

        let session = root.editor_open(RC_PATH).await.unwrap().session;
        root.editor_keys(session, "ix<Esc>").await.unwrap();
        root.editor_quit(session).await.unwrap();

        let mut saw_state = false;
        let mut saw_close = false;
        while !(saw_state && saw_close) {
            match tokio::time::timeout(Duration::from_secs(5), rx_root.recv()).await.expect("root hears its own session").unwrap() {
                ServerEvent::EditorStateChanged { state } if state.session == session => saw_state = true,
                ServerEvent::EditorClosed { session_id } if session_id == session => saw_close = true,
                _ => {}
            }
        }
        assert!(
            nothing_arrives(&mut rx_other, Duration::from_secs(1)).await,
            "another principal's subscription hears nothing of the session's text or its close"
        );
    });
}
