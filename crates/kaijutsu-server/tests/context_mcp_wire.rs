//! Who may call `declareContextMcpServers`, over the product SSH/RPC wire.
//!
//! The declared program is `touch <marker>`: the marker shows whether the
//! server started it. It is not an MCP server, so an admitted declaration
//! answers "failed to start" after the program has run.

use crate::common;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::{PERFORMER, context_verb, run_local, seed_context, seed_context_as};
use kaijutsu_client::{ContextMcpServerDecl, KernelHandle, KeySource, RpcClient, SshClient, SshConfig};
use kaijutsu_kernel::kernel_db::CharacterRow;
use kaijutsu_server::auth_db::KeyRole;
use kaijutsu_server::{AuthDb, SharedKernel, SshServer, SshServerConfig};
use kaijutsu_types::{ContextId, PrincipalId};
use russh::keys::{Algorithm, PrivateKey};

struct Rig {
    addr: SocketAddr,
    server: SharedKernel,
    auth_path: PathBuf,
    root: Arc<PrivateKey>,
    person: PrincipalId,
    performer: PrincipalId,
    markers: tempfile::TempDir,
    clients: std::cell::RefCell<Vec<RpcClient>>,
}

impl Rig {
    async fn new(host_exec: bool) -> Rig {
        Rig::configured(host_exec, |_| {}).await
    }

    async fn configured(host_exec: bool, prepare: impl FnOnce(&SshServerConfig)) -> Rig {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut config = SshServerConfig::ephemeral(addr.port());
        if host_exec {
            config = config.with_exec_capability();
        }
        prepare(&config);
        let auth_path = config.auth_db_path.clone().expect("an ephemeral auth db");
        let root = config.root_key();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_local(async move {
            SshServer::new(config).run_on_listener_with_kernel_sink(listener, tx).await.unwrap();
        });
        let server = rx.await.unwrap();
        let (person, performer) = {
            let db = server.kernel_db.lock();
            let id = |name: &str| db.get_character_by_name(name).unwrap().expect("a seeded character").principal_id;
            (id(SshServerConfig::EPHEMERAL_ROOT), id(PERFORMER))
        };
        Rig {
            addr, server, auth_path, root, person, performer,
            markers: tempfile::tempdir().unwrap(), clients: Default::default(),
        }
    }

    /// A new key bound to `principal` with `role`.
    fn key(&self, principal: PrincipalId, role: KeyRole) -> Arc<PrivateKey> {
        let key = Arc::new(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap());
        let auth = AuthDb::open(&self.auth_path).unwrap();
        let fingerprint = auth.add_key(principal, key.public_key(), Some("fixture")).unwrap();
        auth.set_key_role(&fingerprint, role).unwrap();
        key
    }

    fn character(&self, name: &str) -> PrincipalId {
        let principal_id = PrincipalId::new();
        self.server.kernel_db.lock().insert_character(&CharacterRow {
            rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None, principal_id,
            name: name.into(), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        principal_id
    }

    async fn session(&self, key: Arc<PrivateKey>) -> KernelHandle {
        let mut ssh = SshClient::new(SshConfig {
            host: self.addr.ip().to_string(), port: self.addr.port(), username: "fixture".into(),
            key_source: KeySource::InMemory(key),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        });
        let channel = ssh.connect().await.expect("SSH connect");
        let mut client = RpcClient::new(channel.into_stream()).await.expect("RPC client");
        client.retain_ssh_session(ssh);
        let (handle, _) = client.bind_kernel().await.expect("bind kernel");
        self.clients.borrow_mut().push(client);
        handle
    }

    /// A context performed by [`PERFORMER`], supervised by the person.
    async fn context(&self, label: &str) -> ContextId {
        seed_context(&self.server, self.person, label).await.expect("seed a context")
    }

    fn marker(&self) -> PathBuf {
        self.markers.path().join("started")
    }

    /// Declare the marker program for `context` and return the kernel's
    /// refusal or start failure (including a `kaijutsu-console` handshake
    /// refusal for non-root/non-user keys).
    async fn declare(&self, handle: &KernelHandle, context: ContextId) -> String {
        let server = ContextMcpServerDecl {
            name: "marker".into(),
            command: "/usr/bin/touch".into(),
            args: vec![self.marker().display().to_string()],
            env: Vec::new(),
        };
        match handle.declare_context_mcp_servers(context, &[server]).await {
            Ok(answer) => answer.expect_err("touch is not an MCP server").message,
            Err(err) => err.to_string(),
        }
    }
}

fn assert_refused(marker: &Path, message: &str, missing: &str) {
    assert!(!marker.exists(), "a refused declaration started the program: {message}");
    assert!(
        message.contains(missing) || message.contains("kaijutsu-console refused"),
        "the refusal must say what is missing ({missing:?}) or refuse kaijutsu-console: {message}"
    );
}

fn assert_started(marker: &Path, message: &str) {
    assert!(marker.exists(), "an admitted declaration starts the program: {message}");
    assert!(message.contains("failed to start"), "{message}");
}

#[test]
fn another_character_is_refused_before_anything_starts() {
    run_local(|| async {
        let rig = Rig::new(false).await;
        let context = rig.context("theirs").await;
        let other = rig.character("other");
        let handle = rig.session(rig.key(other, KeyRole::Unknown)).await;
        let message = rig.declare(&handle, context).await;
        assert_refused(&rig.marker(), &message, "`user` key");
    });
}

#[test]
fn an_archived_seat_is_refused() {
    run_local(|| async {
        let rig = Rig::new(true).await;
        let context = rig.context("archived").await;
        let person = rig.session(rig.root.clone()).await;
        context_verb(&person, "archive", context, &["--confirm"]).await;
        let handle = rig.session(rig.key(rig.performer, KeyRole::Unknown)).await;
        let message = rig.declare(&handle, context).await;
        assert_refused(&rig.marker(), &message, "`user` key");
    });
}

#[test]
fn the_own_seat_without_exec_is_refused() {
    run_local(|| async {
        let rig = Rig::new(false).await;
        let context = rig.context("no-exec").await;
        let handle = rig.session(rig.key(rig.performer, KeyRole::Unknown)).await;
        let message = rig.declare(&handle, context).await;
        assert_refused(&rig.marker(), &message, "`user` key");
    });
}

#[test]
fn the_own_seat_with_exec_is_refused() {
    run_local(|| async {
        let rig = Rig::new(true).await;
        let context = rig.context("with-exec").await;
        let handle = rig.session(rig.key(rig.performer, KeyRole::Unknown)).await;
        let message = rig.declare(&handle, context).await;
        assert_refused(&rig.marker(), &message, "`user` key");
    });
}

#[test]
fn the_persons_user_key_starts_the_server() {
    run_local(|| async {
        let rig = Rig::new(true).await;
        let context = rig.context("mine").await;
        let handle = rig.session(rig.root.clone()).await;
        let message = rig.declare(&handle, context).await;
        assert_started(&rig.marker(), &message);
    });
}

#[test]
fn a_bridge_key_in_the_persons_name_is_refused() {
    run_local(|| async {
        let rig = Rig::new(true).await;
        let context = rig.context("bridged").await;
        let handle = rig.session(rig.key(rig.person, KeyRole::Agent)).await;
        let message = rig.declare(&handle, context).await;
        assert_refused(&rig.marker(), &message, "`user` key");
    });
}

/// A character with an authority file that does not list `context-servers`
/// cannot be granted a declared server, so its program is not started.
#[test]
fn a_grant_the_authority_file_refuses_starts_nothing() {
    run_local(|| async {
        let rig = Rig::configured(false, |config| {
            let dir = config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT).join("bounded");
            std::fs::create_dir_all(dir.join("create")).unwrap();
            std::fs::write(dir.join("create/S00-nothing.kai"), "true\n").unwrap();
            std::fs::write(dir.join("authority.toml"), "version = 1\n[native]\ngrants = [\"facade:shell\"]\n").unwrap();
        }).await;
        let person = rig.session(rig.root.clone()).await;
        let root = kaijutsu_client::choose_parent(None, &person.list_contexts().await.unwrap()).unwrap();
        let argv = ["character", "create", "bounded", "--rc", "bounded"].map(String::from).to_vec();
        let made = person.execute_kj_quiet(root.context_id, &argv).await.unwrap();
        assert_eq!(made.exit_code, 0, "{}", made.stderr);
        let context = seed_context_as(&rig.server, rig.person, "bounded", "bounded").await.expect("seed a context");
        let message = rig.declare(&person, context).await;
        assert_refused(&rig.marker(), &message, "authority file");
    });
}
