//! An MCP client's session binds under its root's MCP hub with no ask,
//! and ends by archiving itself (`docs/contexts.md`, "Agent sessions").

use crate::common;

use std::sync::Arc;
use std::time::Duration;

use common::{run_local};
use kaijutsu_client::{ActorHandle, CallError, KeySource, SshConfig, context_archive_argv, spawn_actor};
use kaijutsu_kernel::kernel_db::CharacterRow;
use kaijutsu_types::PrincipalId;
use russh::keys::{Algorithm, PrivateKey};

async fn connect(addr: std::net::SocketAddr, name: &str, key: Arc<PrivateKey>) -> ActorHandle {
    let actor = spawn_actor(SshConfig {
        host: addr.ip().to_string(), port: addr.port(), username: name.into(),
        key_source: KeySource::InMemory(key), host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
    }, None, "mcp-session-hub-wire".into(), false);
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match actor.whoami().await {
                Ok(_) => break,
                Err(CallError::NotReady(_)) => tokio::time::sleep(Duration::from_millis(20)).await,
                Err(error) => panic!("client connection failed: {error}"),
            }
        }
    }).await.expect("client connects");
    actor
}

/// Bind `session` the way kaijutsu-mcp does: `kj session attach` from the
/// kernel's only root console. Returns the bound context's id.
async fn register(actor: &ActorHandle, session: &str) -> kaijutsu_types::ContextId {
    let contexts = actor.list_contexts().await.unwrap();
    let parent = kaijutsu_client::choose_parent(None, &contexts).unwrap();
    let argv = ["session", "attach", "--agent", "claude-code", "--session", session].map(String::from).to_vec();
    let result = actor
        .execute_kj_quiet(parent.context_id, argv)
        .await
        .unwrap_or_else(|error| panic!("an mcp session attach raises no ask and is not refused: {error}"));
    assert_eq!(result.exit_code, 0, "{}", result.stderr);
    let id = result.data.as_ref().and_then(|data| data["context_id"].as_str()).expect("attach names its context");
    kaijutsu_types::ContextId::parse(id).unwrap()
}

/// Two non-root characters, `claude` and `bob`, bind sessions under ann's hub with
/// no ask; each ends its own session with no ask, and neither archives the
/// other's.
#[test]
fn a_non_root_registration_lands_under_the_hub_and_archives_itself_with_no_ask() {
    run_local(|| async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = kaijutsu_server::SshServerConfig::ephemeral_with_root(addr.port(), "ann");
        common::allow_in_shipped_gate(&config, &["kj context archive"]);
        let auth_path = config.auth_db_path.clone().unwrap();
        let auth = kaijutsu_server::AuthDb::open(&auth_path).unwrap();
        let mut keys = Vec::new();
        for name in ["claude", "bob"] {
            let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
            let principal = PrincipalId::new();
            auth.add_key(principal, key.public_key(), Some(name)).unwrap();
            keys.push((name, principal, Arc::new(key)));
        }
        drop(auth);
        let rc_root = config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
        for name in ["claude", "bob"] {
            let dir = rc_root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("authority.toml"),
                kaijutsu_kernel::authority_seed::authority_template("mcp").unwrap(),
            ).unwrap();
        }
        let (kernel_tx, kernel_rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_local(async move {
            kaijutsu_server::SshServer::new(config).run_on_listener_with_kernel_sink(listener, kernel_tx).await.unwrap();
        });
        let kernel = kernel_rx.await.unwrap();
        // An MCP connection's character runs the `mcp` directory, so its
        // sessions read `[rc.mcp]`, which allows a session's own archive.
        for (name, principal_id, _) in &keys {
            kernel.kernel_db.lock().insert_character(&CharacterRow { rc_dir: Some("mcp".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: *principal_id, name: (*name).into(), created_at: 0, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        // The operator enrolls each agent's key to the person it works for, which is
        // what lets it bind and end its own session from her root console.
        let ann = kernel.kernel_db.lock().get_character_by_name("ann").unwrap().expect("ann is root").principal_id;
        let auth = kaijutsu_server::AuthDb::open(&auth_path).unwrap();
        for (_, _, key) in &keys {
            let fingerprint = key.public_key().fingerprint(russh::keys::ssh_key::HashAlg::Sha256).to_string();
            auth.enroll_agent_key(&fingerprint, ann).expect("enroll the agent's key");
        }
        drop(auth);
        let claude = connect(addr, "claude", keys[0].2.clone()).await;
        let bob = connect(addr, "bob", keys[1].2.clone()).await;

        let claude_session = register(&claude, "claude-session").await;
        let bob_session = register(&bob, "bob-session").await;

        {
            let db = kernel.kernel_db.lock();
            let hub = db.find_context_by_label("mcp/ann").unwrap().expect("ann has a hub");
            assert_eq!(hub.performer, None, "a hub has no performer");
            let _console = db.find_context_by_label("ann").unwrap().expect("ann has a console");
            for (session, name) in [(claude_session, "claude"), (bob_session, "bob")] {
                let row = db.get_context(session).unwrap().unwrap();
                assert_eq!(row.forked_from, Some(hub.context_id), "{name}'s session is forked from the hub");
                assert_eq!(row.created_by, db.get_character_by_name(name).unwrap().unwrap().principal_id);
                let character = db.context_character(session).unwrap().expect("a session has a context character");
                assert_eq!(character.supervisor_ctx, Some(hub.context_id), "the MCP hub is both parent and supervisor");
                assert_eq!(db.get_character(character.principal_id).unwrap().unwrap().name, name);
            }
            assert!(db.list_pending_asks().unwrap().is_empty(), "registration raised no ask: {:?}", db.list_pending_asks().unwrap());
        }

        // A character cannot archive another character's session.
        let refused = bob
            .execute_kj_quiet(bob_session, context_archive_argv(claude_session))
            .await
            .expect("the gate does not hold an archive from an mcp session");
        assert_ne!(refused.exit_code, 0, "bob archived claude's session: {} {}", refused.stdout, refused.stderr);
        assert!(refused.stderr.contains("may archive it"), "{}", refused.stderr);
        assert!(!kernel.kernel_db.lock().get_context(claude_session).unwrap().unwrap().is_archived());

        // The session ends by archiving itself, with no ask.
        claude.archive_context_from_parent(claude_session).await.expect("a session archives itself");
        bob.archive_context_from_parent(bob_session).await.expect("a session archives itself");
        let db = kernel.kernel_db.lock();
        assert!(db.get_context(claude_session).unwrap().unwrap().is_archived());
        assert!(db.get_context(bob_session).unwrap().unwrap().is_archived());
        assert!(db.list_pending_asks().unwrap().is_empty(), "ending a session raised no ask: {:?}", db.list_pending_asks().unwrap());
    });
}
