//! A client creates its context in its own directory when the kernel can see
//! that directory, and says so when it cannot.

use crate::common;

use std::time::Duration;

use common::{root_key_source, run_local, start_server};
use kaijutsu_client::{ActorHandle, CallError, SshConfig, spawn_actor};

/// The live, non-root character the contexts below are made as.
const PERFORMER: &str = kaijutsu_server::SshServerConfig::EPHEMERAL_PERFORMER;

async fn connected_actor(addr: std::net::SocketAddr) -> ActorHandle {
    let actor = spawn_actor(SshConfig {
        host: addr.ip().to_string(), port: addr.port(), username: "ann".into(),
        key_source: root_key_source(addr), host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
    }, None, "context-create-cwd-wire".into(), false);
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

#[test]
fn a_client_directory_the_kernel_sees_becomes_the_cwd_and_one_it_cannot_is_reported() {
    run_local(|| async {
        let addr = start_server().await;
        let actor = connected_actor(addr).await;
        let contexts = actor.list_contexts().await.unwrap();
        let parent = kaijutsu_client::choose_parent(None, &contexts).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let here = dir.path().to_str().unwrap();

        let created = actor
            .create_context_in_client_cwd(parent.context_id, "in-client-cwd", PERFORMER, Some(here))
            .await
            .unwrap();
        assert_eq!(created.cwd_refused, None);
        assert_eq!(actor.get_context_cwd(created.id).await.unwrap().as_deref(), Some(here));

        // A directory the kernel host does not have, as when the client runs
        // on another machine: the context is still created, without that
        // cwd, and the refusal comes back for the client to show.
        let elsewhere = dir.path().join("only-on-the-client");
        let elsewhere = elsewhere.to_str().unwrap();
        let created = actor
            .create_context_in_client_cwd(parent.context_id, "elsewhere", PERFORMER, Some(elsewhere))
            .await
            .unwrap();
        let refused = created.cwd_refused.expect("the refusal is reported");
        assert!(refused.contains(elsewhere), "the refusal names the directory: {refused}");
        assert_eq!(actor.get_context_cwd(created.id).await.unwrap(), None, "the parent has no cwd to inherit");

        // Any other refusal is still an error.
        let error = actor
            .create_context_in_client_cwd(parent.context_id, "elsewhere", PERFORMER, Some(here))
            .await
            .expect_err("a label conflict is not a cwd refusal");
        assert!(error.is_label_conflict(), "{error}");
    });
}

/// A model's key, enrolled to Amy, whose create in her root context is held for
/// her approval: the server, the two connections and the held ask.
struct Held {
    kernel: kaijutsu_server::SharedKernel,
    auth_path: std::path::PathBuf,
    fingerprint: String,
    public_key: russh::keys::PublicKey,
    claude: kaijutsu_types::PrincipalId,
    claude_actor: ActorHandle,
    amy_actor: ActorHandle,
    parent: kaijutsu_types::ContextId,
    ask_id: String,
    _dir: tempfile::TempDir,
}

impl Held {
    async fn raise() -> Self {
        use kaijutsu_client::{CreateContextError, KeySource};
        use russh::keys::{Algorithm, PrivateKey};
        use std::sync::Arc;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = kaijutsu_server::SshServerConfig::ephemeral_with_root(addr.port(), "ann");
        common::allow_in_shipped_gate(&config, &[]);
        let rc_root = config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
        common::seed_authority_in(&rc_root, "claude", "actor");
        let amy_key = config.root_key();
        let auth_path = config.auth_db_path.clone().unwrap();
        let claude = kaijutsu_types::PrincipalId::new();
        let claude_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let public_key = claude_key.public_key().clone();
        let fingerprint = kaijutsu_server::AuthDb::open(config.auth_db_path.as_ref().unwrap())
            .unwrap()
            .add_key(claude, &public_key, Some("claude"))
            .unwrap();
        let (kernel_tx, kernel_rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_local(async move {
            kaijutsu_server::SshServer::new(config).run_on_listener_with_kernel_sink(listener, kernel_tx).await.unwrap();
        });
        let kernel = kernel_rx.await.unwrap();
        kernel.kernel_db.lock().insert_character(&kaijutsu_kernel::kernel_db::CharacterRow { rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: claude, name: "claude".into(), created_at: 0, retired_at: None,
            handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();

        // The operator enrolls the model's key to the person it works for, which
        // is what lets it create its own seat from her root console.
        let amy_principal = kernel.kernel_db.lock().get_character_by_name("ann").unwrap().expect("ann is root").principal_id;
        kaijutsu_server::AuthDb::open(&auth_path).unwrap().enroll_agent_key(&fingerprint, amy_principal).expect("enroll the model's key");

        let connect = |name: &str, key: KeySource| {
            let actor = spawn_actor(SshConfig {
                host: addr.ip().to_string(), port: addr.port(), username: name.into(),
                key_source: key, host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
            }, None, "context-create-cwd-wire".into(), false);
            async move {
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
        };
        let claude_actor = connect("claude", KeySource::InMemory(Arc::new(claude_key))).await;
        let parent = kaijutsu_client::choose_parent(None, &claude_actor.list_contexts().await.unwrap()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = dir.path().join("only-on-the-client");
        let elsewhere = elsewhere.to_str().unwrap();

        let held = claude_actor
            .create_context_in_client_cwd(parent.context_id, "held", "claude", Some(elsewhere))
            .await
            .expect_err("Ann's root context holds a model's create for her");
        let ask_id = match &held {
            CreateContextError::Held { refusal } => refusal.ask_id().expect("a held create names its ask").to_owned(),
            other => panic!("expected a held create, got {other:?}"),
        };
        let ask = kernel.kernel_db.lock().get_approval(&ask_id).unwrap().unwrap();
        let source = ask.exec_source.clone().unwrap_or_default();
        assert!(source.contains("--cwd-optional"), "the kernel decides when the held create runs: {source}");

        let amy_actor = connect("ann", KeySource::InMemory(amy_key)).await;
        Self { kernel, auth_path, fingerprint, public_key, claude, claude_actor, amy_actor, parent: parent.context_id, ask_id, _dir: dir }
    }

    fn keyring(&self) -> kaijutsu_server::AuthDb {
        kaijutsu_server::AuthDb::open(&self.auth_path).unwrap()
    }

    /// Amy allows the held ask, as many times as asked; each is the answer to it.
    async fn allow(&self) -> kaijutsu_client::rpc::KjExecutionResult {
        self.amy_actor
            .execute_kj(self.parent, vec!["ledger".into(), "allow".into(), self.ask_id.clone()])
            .await
            .unwrap()
    }

    /// Wait until the approved run has settled, and return what it said on stderr.
    async fn settled_run(&self) -> String {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let ops = self.kernel.kernel.shell_operations().list_for_context(self.parent).unwrap();
                if let Some(run) = ops.iter().find(|op| op.receipt.ask_id.as_deref() == Some(self.ask_id.as_str())).filter(|op| op.completed_at.is_some()) {
                    return run.envelope.as_ref().map(|e| e.stderr.clone()).unwrap_or_default();
                }
                if ops.iter().all(|op| op.receipt.ask_id.as_deref() != Some(self.ask_id.as_str())) {
                    let notice: Option<String> = {
                        let conn = rusqlite::Connection::open(self.auth_path.with_file_name("kernel.db")).unwrap();
                        let mut stmt = conn
                            .prepare("SELECT message FROM execution_notifications WHERE kind = 'approval' AND source_id = ?1 AND message IS NOT NULL")
                            .unwrap();
                        stmt.query_map([&self.ask_id], |row| row.get(0))
                            .unwrap()
                            .next()
                            .transpose()
                            .unwrap()
                    };
                    if let Some(message) = notice {
                        return message;
                    }
                    if self.kernel.kernel_db.lock().undelivered_answers().unwrap().iter().all(|a| a.request_id != self.ask_id)
                        && let Some(notice) = self.kernel.documents.block_snapshots(self.parent).unwrap().into_iter()
                            .find(|b| b.content.contains(&self.ask_id) && b.content.contains("nothing was run"))
                    {
                        return notice.content;
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("the approved run settles")
    }

    /// The live contexts the model performs, by label.
    fn made(&self) -> Vec<String> {
        let db = self.kernel.kernel_db.lock();
        db.list_all_contexts().unwrap().into_iter()
            .filter(|row| row.performer == Some(self.claude))
            .filter_map(|row| row.label)
            .collect()
    }
}

/// A model's create in Amy's root context is held for her approval. The held
/// command carries `--cwd-optional`, so when Amy allows it the kernel drops
/// the directory it cannot see and creates the context without it.
#[test]
fn a_held_create_drops_a_directory_the_kernel_cannot_see_when_it_runs() {
    run_local(|| async {
        let held = Held::raise().await;
        let allowed = held.allow().await;
        assert_eq!(allowed.exit_code, 0, "kj ledger allow: {} {}", allowed.stdout, allowed.stderr);

        let created = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(context) = held.claude_actor.resolve_context_label("held").await.unwrap() {
                    break context;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("the approved create lands");
        assert_eq!(held.claude_actor.get_context_cwd(created.id).await.unwrap(), None, "the parent has no cwd to inherit");
    });
}

/// The resumed run is no longer on the asker's connection, so it asks the
/// keyring about the key's enrollment itself, as of the approval: a key that was
/// revoked, moved to another character, or changed to another role after the ask
/// creates nothing, and says why.
#[test]
fn a_held_create_whose_enrollment_ended_before_approval_creates_nothing() {
    use kaijutsu_server::auth_db::KeyRole;
    let endings: [(&str, fn(&Held)); 3] = [
        ("revoked", |held| assert!(held.keyring().revoke_agent_key(&held.fingerprint).unwrap())),
        ("role changed", |held| assert!(held.keyring().set_key_role(&held.fingerprint, KeyRole::Agent).unwrap())),
        // The same key, bound to another character: an enrollment is not inherited.
        ("rebound", |held| {
            held.keyring().rebind_key(kaijutsu_types::PrincipalId::new(), &held.public_key, Some("moved")).unwrap();
        }),
    ];
    for (ending, end) in endings {
        run_local(move || async move {
            let held = Held::raise().await;
            end(&held);
            let allowed = held.allow().await;
            assert_eq!(allowed.exit_code, 0, "{ending}: the person's answer is recorded: {} {}", allowed.stdout, allowed.stderr);
            let said = held.settled_run().await;
            assert!(
                said.contains("denied") || said.contains("revoked or changed; nothing was run"),
                "{ending}: the run says it was refused: {said}"
            );
            assert!(held.made().is_empty(), "{ending}: the approved create made {:?}", held.made());
            assert_eq!(held.claude_actor.resolve_context_label("held").await.unwrap().map(|c| c.id), None, "{ending}");
        });
    }
}

/// An approval runs the create once: answering the same ask again neither runs it
/// again nor makes a second context.
#[test]
fn an_approved_create_runs_once() {
    run_local(|| async {
        let held = Held::raise().await;
        assert_eq!(held.allow().await.exit_code, 0);
        let said = held.settled_run().await;
        assert!(said.is_empty(), "the create ran: {said}");
        assert_eq!(held.made(), vec!["held".to_string()]);
        let again = held.allow().await;
        assert_ne!(again.exit_code, 0, "a second answer to an answered ask: {} {}", again.stdout, again.stderr);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(held.made(), vec!["held".to_string()], "the second answer ran the create again");
    });
}
