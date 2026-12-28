//! `/config` over the connection surfaces that carry no context: the RPC `Vfs`
//! capability and SFTP. A character's key changes nothing under `/config`;
//! the person changes it only with their `user` key; the kernel's databases
//! are never served. See `kaijutsu_kernel::vfs::config_writes`.

use crate::common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use common::run_local;
use kaijutsu_client::{KernelHandle, KeySource, RpcClient, SshClient, SshConfig};
use kaijutsu_server::auth_db::KeyRole;
use kaijutsu_server::{AuthDb, SharedKernel, SshServer, SshServerConfig};
use russh::keys::{Algorithm, PrivateKey};
use russh_sftp::client::SftpSession;
use tokio::io::AsyncWriteExt;

struct Rig {
    addr: SocketAddr,
    kernel: SharedKernel,
    data_dir: std::path::PathBuf,
    keys: HashMap<&'static str, Arc<PrivateKey>>,
    _clients: std::cell::RefCell<Vec<RpcClient>>,
}

impl Rig {
    /// A server whose root `ann` holds a `user` and a `specialized-mcp` key,
    /// and whose ephemeral performer holds an agent's key.
    async fn new() -> Rig {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = SshServerConfig::ephemeral_with_root(addr.port(), "ann");
        let auth_path = config.auth_db_path.clone().expect("an ephemeral auth db");
        let data_dir = config.data_dir.clone().expect("an ephemeral data dir");
        let db = kaijutsu_kernel::KernelDb::open(data_dir.join("kernel.db")).unwrap();
        let ann = db.get_character_by_name("ann").unwrap().expect("ann is root").principal_id;
        let performer = db.get_character_by_name(common::PERFORMER).unwrap().expect("the ephemeral performer").principal_id;
        drop(db);
        let mut keys = HashMap::new();
        let auth = AuthDb::open(&auth_path).unwrap();
        for (name, principal, role) in [
            ("user", ann, KeyRole::User),
            ("mcp", ann, KeyRole::SpecializedMcp),
            ("agent", performer, KeyRole::Unknown),
        ] {
            let key = Arc::new(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap());
            let fingerprint = auth.add_key(principal, key.public_key(), Some(name)).unwrap();
            auth.set_key_role(&fingerprint, role).unwrap();
            keys.insert(name, key);
        }
        drop(auth);
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_local(async move {
            SshServer::new(config).run_on_listener_with_kernel_sink(listener, tx).await.unwrap();
        });
        let kernel = rx.await.unwrap();
        Rig { addr, kernel, data_dir, keys, _clients: Default::default() }
    }

    fn ssh(&self, who: &'static str) -> SshClient {
        SshClient::new(SshConfig {
            host: self.addr.ip().to_string(), port: self.addr.port(), username: who.to_string(),
            key_source: KeySource::InMemory(self.keys[who].clone()),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        })
    }

    async fn session(&self, who: &'static str) -> KernelHandle {
        let mut ssh = self.ssh(who);
        let channel = ssh.connect().await.expect("SSH connect");
        let mut client = RpcClient::new(channel.into_stream()).await.expect("RPC client");
        client.retain_ssh_session(ssh);
        let (handle, _) = client.bind_kernel().await.expect("bind kernel");
        self._clients.borrow_mut().push(client);
        handle
    }

    async fn sftp(&self, who: &'static str) -> (SshClient, SftpSession) {
        let mut ssh = self.ssh(who);
        let channel = ssh.connect_subsystem("sftp").await.expect("sftp subsystem");
        let session = SftpSession::new(channel.into_stream()).await.expect("sftp handshake");
        (ssh, session)
    }

    async fn read(&self, path: &str) -> Option<Vec<u8>> {
        use kaijutsu_kernel::VfsOps;
        self.kernel.kernel.vfs().read_all(std::path::Path::new(path)).await.ok()
    }
}

/// The RPC `Vfs` capability writes `/config` for the person's `user` key
/// only: an agent's key and the person's bridge key are refused, and the
/// refusal names the setting a person changes. Outside `/config`, raw
/// `Vfs.{write, create}` is restricted to verified `OwnerUserKey` too.
#[test]
fn the_vfs_capability_writes_config_only_for_the_persons_user_key() {
    run_local(|| async {
        let rig = Rig::new().await;
        for who in ["agent", "mcp"] {
            let kernel = rig.session(who).await;
            for path in ["/config/kernel/from-rpc.txt", "/config/rc/actor/from-rpc.txt", "/config/kernel/../kernel/spelled.txt",
                "/config/./kernel/spelled.txt", "/config/rc/../kernel/spelled.txt"] {
                let created = kernel.vfs_create(path, 0o644).await;
                let error = format!("{created:?}");
                assert!(created.is_err() && error.contains("read-only for") && error.contains("config-writes.toml"),
                    "{who} create {path}: {error}");
                let written = kernel.vfs_write("/config/kernel/theme.toml", 0, b"clobbered").await;
                assert!(written.is_err(), "{who} write: {written:?}");
                assert_eq!(rig.read(path).await, None, "{who}: {path}");
            }
            // Outside `/config`, raw VFS writes are also restricted to verified OwnerUserKey.
            let scratch = format!("/tmp/kaijutsu-config-writes-{who}-{}.txt", std::process::id());
            let created = kernel.vfs_create(&scratch, 0o644).await;
            assert!(created.is_err(), "{who} must not create {scratch} via raw Vfs");
            let written = kernel.vfs_write(&scratch, 0, b"ok").await;
            assert!(written.is_err(), "{who} must not write {scratch} via raw Vfs");
            let _ = std::fs::remove_file(&scratch);
        }
        assert_ne!(rig.read("/config/kernel/theme.toml").await.as_deref(), Some(b"clobbered".as_slice()));
        assert_eq!(rig.read("/config/kernel/spelled.txt").await, None);
        let kernel = rig.session("user").await;
        kernel.vfs_create("/config/kernel/from-rpc.txt", 0o644).await.expect("the person creates");
        kernel.vfs_write("/config/kernel/from-rpc.txt", 0, b"mine").await.expect("the person writes");
        assert_eq!(rig.read("/config/kernel/from-rpc.txt").await.as_deref(), Some(b"mine".as_slice()));
    });
}

/// Demoting a `user` key mid-session takes effect immediately on already-open
/// RPC `Vfs` capabilities and forward SFTP sessions (live `ConfigReach`).
#[test]
fn live_config_reach_revokes_open_vfs_and_sftp_sessions_after_demotion() {
    run_local(|| async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = SshServerConfig::ephemeral_with_root(addr.port(), "ann");
        let auth_path = config.auth_db_path.clone().expect("an ephemeral auth db");
        let data_dir = config.data_dir.clone().expect("an ephemeral data dir");
        let db = kaijutsu_kernel::KernelDb::open(data_dir.join("kernel.db")).unwrap();
        let ann = db.get_character_by_name("ann").unwrap().expect("ann is root").principal_id;
        drop(db);
        let key = Arc::new(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap());
        let auth = AuthDb::open(&auth_path).unwrap();
        let fp = auth.add_key(ann, key.public_key(), Some("demote-me")).unwrap();
        auth.set_key_role(&fp, KeyRole::User).unwrap();
        drop(auth);

        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_local(async move {
            SshServer::new(config).run_on_listener_with_kernel_sink(listener, tx).await.unwrap();
        });
        let kernel = rx.await.unwrap();

        let make_ssh = || SshClient::new(SshConfig {
            host: addr.ip().to_string(), port: addr.port(), username: "demote-me".to_string(),
            key_source: KeySource::InMemory(key.clone()),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        });
        let mut ssh_rpc = make_ssh();
        let ch = ssh_rpc.connect().await.unwrap();
        let mut client = RpcClient::new(ch.into_stream()).await.unwrap();
        client.retain_ssh_session(ssh_rpc);
        let (handle, _) = client.bind_kernel().await.unwrap();

        let mut ssh_sftp = make_ssh();
        let ch_sftp = ssh_sftp.connect_subsystem("sftp").await.unwrap();
        let sftp = SftpSession::new(ch_sftp.into_stream()).await.unwrap();

        // Both succeed while the key is a `user` key.
        handle.vfs_create("/config/kernel/before-demote-rpc.txt", 0o644).await.unwrap();
        let mut f = sftp.create("/config/kernel/before-demote-sftp.txt").await.unwrap();
        f.write_all(b"before").await.unwrap();
        f.shutdown().await.unwrap();

        // Demote the key in auth.db while both channels remain open.
        AuthDb::open(&auth_path).unwrap().set_key_role(&fp, KeyRole::SpecializedMcp).unwrap();

        assert!(handle.vfs_create("/config/kernel/after-demote-rpc.txt", 0o644).await.is_err(),
            "open Vfs capability must refuse create after key demotion");
        assert!(handle.vfs_write("/config/kernel/before-demote-rpc.txt", 0, b"after").await.is_err(),
            "open Vfs capability must refuse write after key demotion");
        assert!(sftp.create("/config/kernel/after-demote-sftp.txt").await.is_err(),
            "open SFTP session must refuse create after key demotion");
        assert!(sftp.remove_file("/config/kernel/before-demote-sftp.txt").await.is_err(),
            "open SFTP session must refuse remove after key demotion");

        use kaijutsu_kernel::VfsOps;
        assert!(kernel.kernel.vfs().read_all(std::path::Path::new("/config/kernel/after-demote-rpc.txt")).await.is_err());
        assert!(kernel.kernel.vfs().read_all(std::path::Path::new("/config/kernel/after-demote-sftp.txt")).await.is_err());
        assert_eq!(kernel.kernel.vfs().read_all(std::path::Path::new("/config/kernel/before-demote-sftp.txt")).await.unwrap(), b"before");
    });
}

/// The editor refuses edits from a caller lacking `ConfigReach` BEFORE
/// mutating the shared buffer, so a person's later save cannot flush them.
#[test]
fn the_editor_saves_config_only_for_the_persons_user_key() {
    run_local(|| async {
        let rig = Rig::new().await;
        let path = "/config/kernel/theme.toml";
        let before = rig.read(path).await.expect("seeded theme");
        let bridge = rig.session("mcp").await;
        let opened = bridge.editor_open(path).await.expect("the bridge key opens");
        let insert = bridge.editor_insert(opened.session, "# from the bridge\n").await;
        assert!(insert.is_err(), "bridge editor_insert must be refused before mutating buffer: {insert:?}");
        let keys = bridge.editor_keys(opened.session, "i# from bridge keys<Esc>").await;
        assert!(keys.is_err(), "bridge editor_keys must be refused before mutating buffer: {keys:?}");
        let saved = bridge.editor_save(opened.session).await;
        let message = format!("{saved:?}");
        assert!(message.contains("read-only for") && message.contains("config-writes.toml"), "{message}");
        assert_eq!(rig.read(path).await.as_deref(), Some(before.as_slice()), "nothing written");
        let _ = bridge.editor_quit(opened.session).await;

        let person = rig.session("user").await;
        let opened = person.editor_open(path).await.expect("the person opens");
        let current = person.editor_state(opened.session).await.expect("state");
        assert!(!current.text.contains("# from the bridge") && !current.text.contains("# from bridge keys"),
            "refused bridge edits must not sit dirty in shared buffer: {}", current.text);
        person.editor_insert(opened.session, "# from the person\n").await.expect("and types");
        let saved = person.editor_save(opened.session).await.expect("the person saves");
        assert!(!saved.dirty, "{saved:?}");
        let after = rig.read(path).await.expect("theme");
        assert!(String::from_utf8_lossy(&after).contains("# from the person"), "the person's save landed");
        let _ = person.editor_quit(opened.session).await;
    });
}

/// A custom `--auth-db` located outside the data directory is still guarded
/// by `AuthorityGuard` (S3).
#[test]
fn custom_auth_db_outside_data_dir_is_guarded_from_vfs_reads() {
    run_local(|| async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut config = SshServerConfig::ephemeral_with_root(addr.port(), "ann");
        let custom_dir = tempfile::tempdir().unwrap();
        let custom_auth = custom_dir.path().join("auth.db");
        let data_dir = config.data_dir.clone().unwrap();
        let db = kaijutsu_kernel::KernelDb::open(data_dir.join("kernel.db")).unwrap();
        let ann = db.get_character_by_name("ann").unwrap().unwrap().principal_id;
        drop(db);
        let key = Arc::new(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap());
        let auth = AuthDb::open(&custom_auth).unwrap();
        let fp = auth.add_key(ann, key.public_key(), Some("ann")).unwrap();
        auth.set_key_role(&fp, KeyRole::User).unwrap();
        drop(auth);
        config.auth_db_path = Some(custom_auth.clone());

        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_local(async move {
            SshServer::new(config).run_on_listener_with_kernel_sink(listener, tx).await.unwrap();
        });
        let _kernel = rx.await.unwrap();

        let mut ssh = SshClient::new(SshConfig {
            host: addr.ip().to_string(), port: addr.port(), username: "ann".to_string(),
            key_source: KeySource::InMemory(key),
            host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        });
        let channel = ssh.connect().await.unwrap();
        let mut client = RpcClient::new(channel.into_stream()).await.unwrap();
        client.retain_ssh_session(ssh);
        let (handle, _) = client.bind_kernel().await.unwrap();
        let path = custom_auth.canonicalize().unwrap();
        let read = handle.vfs_read_all(&path.display().to_string()).await;
        assert!(read.is_err(), "custom auth.db at {} must not be readable through Vfs", path.display());
    });
}

/// SFTP changes nothing under `/config` for an agent's key or the person's
/// bridge key; the person's `user` key writes there.
#[test]
fn sftp_writes_config_only_for_the_persons_user_key() {
    run_local(|| async {
        let rig = Rig::new().await;
        for who in ["agent", "mcp"] {
            let (_ssh, sftp) = rig.sftp(who).await;
            assert!(sftp.read("/config/kernel/theme.toml").await.is_ok(), "{who}: reads stay open");
            let created = sftp.create("/config/kernel/from-sftp.txt").await;
            assert!(created.is_err(), "{who} create: {:?}", created.map(|_| ()));
            assert!(sftp.create_dir("/config/kernel/fresh").await.is_err(), "{who} mkdir");
            assert!(sftp.remove_file("/config/kernel/theme.toml").await.is_err(), "{who} remove");
            assert!(sftp.rename("/config/kernel/theme.toml", "/config/kernel/moved-theme.toml").await.is_err(), "{who} rename");
            assert!(sftp.symlink("/tmp", "/config/kernel/link").await.is_err(), "{who} symlink");
        }
        assert_eq!(rig.read("/config/kernel/from-sftp.txt").await, None);
        assert!(rig.read("/config/kernel/theme.toml").await.is_some());
        assert_eq!(rig.read("/config/kernel/moved-theme.toml").await, None);
        let (_ssh, sftp) = rig.sftp("user").await;
        let mut file = sftp.create("/config/kernel/from-sftp.txt").await.expect("the person creates");
        file.write_all(b"mine").await.unwrap();
        file.shutdown().await.unwrap();
        assert_eq!(rig.read("/config/kernel/from-sftp.txt").await.as_deref(), Some(b"mine".as_slice()));
    });
}

/// No caller reads the kernel's own state through the read-only host root:
/// not an agent's key over the `Vfs` capability or SFTP, and not the
/// person's key either (the guard sees no caller). A `/config` tree kept
/// inside the data directory, as here, still reads through `/config`.
#[test]
fn no_caller_reads_the_kernel_state_through_the_host_root() {
    run_local(|| async {
        use kaijutsu_kernel::VfsOps;
        let rig = Rig::new().await;
        let data = rig.data_dir.canonicalize().unwrap();
        assert!(data.join("kernel.db").exists(), "the fixture keeps kernel.db at {}", data.display());
        assert!(data.join("auth.db").exists());
        let d = data.display();
        let spellings = [
            format!("{d}/kernel.db"),
            format!("{d}/auth.db"),
            format!("{d}/config/../auth.db"),
            format!("{d}/./kernel.db"),
            format!("/{d}/auth.db"),
            format!("{d}//auth.db"),
        ];
        for who in ["agent", "user"] {
            let kernel = rig.session(who).await;
            for path in &spellings {
                let read = kernel.vfs_read_all(path).await;
                assert!(read.is_err(), "{who} Vfs read {path}: served {} bytes", read.map(|b| b.len()).unwrap_or(0));
            }
            assert!(kernel.vfs_getattr(&format!("{d}/auth.db")).await.is_err(), "{who} stat");
            assert!(kernel.vfs_read_all("/config/kernel/theme.toml").await.is_ok(), "{who} reads /config");
            let (_ssh, sftp) = rig.sftp(who).await;
            for path in &spellings {
                assert!(sftp.read(path).await.is_err(), "{who} SFTP read {path}");
            }
            assert!(sftp.read_dir(d.to_string()).await.is_err(), "{who} SFTP lists the data directory");
            assert!(sftp.read("/config/kernel/theme.toml").await.is_ok(), "{who} SFTP reads /config");
        }
        let refused = rig.kernel.kernel.vfs().read_all(&data.join("kernel.db")).await;
        assert!(format!("{refused:?}").contains("kernel's own state"), "{refused:?}");
    });
}
