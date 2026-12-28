//! e2e: the kernel Skills wire surface — `listSkills` / `readSkill` over
//! SSH + Cap'n Proto, through the typed client API.
//!
//! The kernel's catalog scan is covered headless (`kaijutsu_kernel::skills`).
//! These tests pin the wire join: only an authenticated principal holding
//! authority over its joined active context can list or read; arbitrary paths
//! and unknown names stay closed; metadata and content cross the wire typed.

use crate::common;
use common::{PERFORMER, run_local};

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kaijutsu_client::{
    ActorHandle, CallError, KeySource, SkillMetadata, SshConfig, spawn_actor,
};
use kaijutsu_kernel::kernel_db::{CharacterRow, KernelDb};
use kaijutsu_server::{AuthDb, SharedKernel, SshServer, SshServerConfig};
use kaijutsu_types::{ContextId, PrincipalId};
use russh::keys::{Algorithm, PrivateKey};

const INSPECT_DOC: &str = "---\nname: inspect\ndescription: Check the result.\n---\n# Inspect\n\nRead carefully.\n";
const REVIEW_DOC: &str = "---\nname: review\ndescription: Review a change.\n---\n# Review\n";

fn write_skill(config: &SshServerConfig, slug: &str, body: &str) {
    let dir = config.config_mounts.root().join("skills").join(slug);
    std::fs::create_dir_all(&dir).expect("create skill directory");
    std::fs::write(dir.join("SKILL.md"), body).expect("write SKILL.md");
}

struct TestServer {
    addr: SocketAddr,
    kernel: SharedKernel,
    auth_path: std::path::PathBuf,
    keys: HashMap<&'static str, Arc<PrivateKey>>,
}

/// Boot an offline server whose `/config/skills` host tree holds `skills`
/// before the first boot, so seeding leaves the synthetic catalog untouched.
async fn start(skills: &[(&str, &str)]) -> TestServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = SshServerConfig::ephemeral_with_root(addr.port(), "owner");
    for (slug, body) in skills {
        write_skill(&config, slug, body);
    }

    let data_dir = config.data_dir.as_ref().expect("an ephemeral data dir");
    let db = KernelDb::open(data_dir.join("kernel.db")).unwrap();
    let performer = db
        .get_character_by_name(PERFORMER)
        .unwrap()
        .expect("the ephemeral performer")
        .principal_id;
    let outsider = PrincipalId::new();
    db.insert_character(&CharacterRow {
        rc_dir: Some("actor".into()),
        console_ctx: None,
        mcp_hub_ctx: None,
        principal_id: outsider,
        name: "outsider".into(),
        created_at: 0,
        retired_at: None,
        handoff_ctx: None,
        root_ctx: None,
        root: false,
    })
    .unwrap();
    drop(db);

    let root_key = config.root_key();
    let keys = [
        ("owner", root_key),
        ("performer", Arc::new(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap())),
        ("outsider", Arc::new(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap())),
        ("system", Arc::new(PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap())),
    ];
    {
        let auth = AuthDb::open(config.auth_db_path.as_ref().expect("an ephemeral auth db")).unwrap();
        let key_for = |name: &str| {
            keys.iter().find(|(n, _)| *n == name).map(|(_, k)| k.clone()).expect("test key")
        };
        auth.add_key(performer, key_for("performer").public_key(), Some(PERFORMER)).unwrap();
        auth.add_key(outsider, key_for("outsider").public_key(), Some("outsider")).unwrap();
        auth.add_key(PrincipalId::system(), key_for("system").public_key(), Some("system")).unwrap();
    }

    let auth_path = config.auth_db_path.clone().unwrap();
    let (kernel_tx, kernel_rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_local(async move {
        SshServer::new(config)
            .run_on_listener_with_kernel_sink(listener, kernel_tx)
            .await
            .unwrap();
    });
    let kernel = kernel_rx.await.expect("the server hands over its kernel");
    tokio::task::yield_now().await;
    TestServer {
        addr,
        kernel,
        auth_path,
        keys: keys.into_iter().collect(),
    }
}

impl TestServer {
    async fn actor(&self, who: &'static str) -> ActorHandle {
        let key = self.keys[who].clone();
        let actor = spawn_actor(
            SshConfig {
                host: self.addr.ip().to_string(),
                port: self.addr.port(),
                username: who.into(),
                key_source: KeySource::InMemory(key),
                host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
            },
            None,
            format!("skills-wire-{who}"),
            false,
        );
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match actor.whoami().await {
                    Ok(_) => break,
                    Err(CallError::NotReady(_)) => tokio::time::sleep(Duration::from_millis(20)).await,
                    Err(error) => panic!("client connection failed: {error}"),
                }
            }
        })
        .await
        .expect("client connects");
        actor
    }

    async fn root_console(&self, actor: &ActorHandle) -> ContextId {
        kaijutsu_client::choose_parent(None, &actor.list_contexts().await.unwrap())
            .expect("the kernel has a root console")
            .context_id
    }
}

#[test]
fn authorized_context_lists_and_reads_skills_over_the_wire() {
    run_local(|| async {
        let server = start(&[("inspect", INSPECT_DOC), ("review", REVIEW_DOC)]).await;
        let owner = server.actor("owner").await;
        let root = server.root_console(&owner).await;
        owner.join_context(root).await.unwrap();

        let skills = owner.list_skills().await.expect("listSkills from the owner of the active context");
        assert_eq!(
            skills,
            vec![
                SkillMetadata {
                    name: "inspect".into(),
                    description: "Check the result.".into(),
                    uri: "kj://skills/inspect/SKILL.md".into(),
                },
                SkillMetadata {
                    name: "review".into(),
                    description: "Review a change.".into(),
                    uri: "kj://skills/review/SKILL.md".into(),
                },
            ],
        );

        assert_eq!(owner.read_skill("inspect").await.expect("read by slug"), INSPECT_DOC);
        assert_eq!(
            owner.read_skill("kj://skills/inspect/SKILL.md").await.expect("read by canonical URI"),
            INSPECT_DOC,
        );

        let work = owner
            .create_context_under(root, "agent-work", PERFORMER, None)
            .await
            .expect("create an agent context under the root console");
        let performer = server.actor("performer").await;
        performer.join_context(work).await.unwrap();
        assert_eq!(
            performer.read_skill("review").await.expect("the performer reads its own context"),
            REVIEW_DOC,
        );

        owner.join_context(work).await.unwrap();
        assert_eq!(owner.list_skills().await.unwrap().len(), 2, "the lineage owner can read an agent context");

        // The same connection loses lineage authority immediately on demotion.
        let fingerprint = server.keys["owner"].public_key().fingerprint(russh::keys::HashAlg::Sha256).to_string();
        let auth = AuthDb::open(&server.auth_path).unwrap();
        assert!(auth.set_key_role(&fingerprint, kaijutsu_server::KeyRole::Unknown).unwrap());
        drop(auth);
        assert!(owner.list_skills().await.is_err());
        assert!(owner.read_skill("inspect").await.is_err());
        assert_eq!(performer.read_skill("inspect").await.unwrap(), INSPECT_DOC);
    });
}

#[test]
fn skills_catalog_rejects_agent_writes_but_accepts_the_persons_user_key() {
    use kaijutsu_client::{RpcClient, SshClient};
    run_local(|| async {
        let server = start(&[("inspect", INSPECT_DOC)]).await;
        let owner = server.actor("owner").await;
        owner.join_context(server.root_console(&owner).await).await.unwrap();
        let edited = INSPECT_DOC.replace("carefully", "attentive");
        for who in ["performer", "owner"] {
            let mut ssh = SshClient::new(SshConfig {
                host: server.addr.ip().to_string(), port: server.addr.port(), username: who.into(),
                key_source: KeySource::InMemory(server.keys[who].clone()),
                host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
            });
            let channel = ssh.connect().await.unwrap();
            let mut client = RpcClient::new(channel.into_stream()).await.unwrap();
            client.retain_ssh_session(ssh);
            let (kernel, _) = client.bind_kernel().await.unwrap();
            let result = kernel.vfs_write("/config/skills/inspect/SKILL.md", 0, edited.as_bytes()).await;
            if who == "performer" {
                let error = result.expect_err("an agent must not overwrite curated guidance");
                assert!(error.to_string().contains("config-writes.toml"), "{error}");
                assert_eq!(owner.read_skill("inspect").await.unwrap(), INSPECT_DOC);
            } else {
                result.expect("the person can update curated guidance");
                assert_eq!(owner.read_skill("inspect").await.unwrap(), edited);
            }
        }
    });
}

#[test]
fn skill_calls_require_a_joined_active_authorized_context() {
    run_local(|| async {
        let server = start(&[("inspect", INSPECT_DOC)]).await;
        let owner = server.actor("owner").await;
        let root = server.root_console(&owner).await;

        let unjoined = owner.list_skills().await.expect_err("no joined context must refuse listSkills");
        assert!(unjoined.to_string().contains("no context joined"), "{unjoined}");
        let unjoined = owner.read_skill("inspect").await.expect_err("no joined context must refuse readSkill");
        assert!(unjoined.to_string().contains("no context joined"), "{unjoined}");

        let work = owner
            .create_context_under(root, "agent-work", PERFORMER, None)
            .await
            .expect("create an agent context");

        let outsider = server.actor("outsider").await;
        outsider.join_context(work).await.unwrap();
        let denied = outsider.list_skills().await.expect_err("an unrelated principal must be refused");
        assert!(denied.to_string().contains("context not found"), "{denied}");
        let denied = outsider
            .read_skill("kj://skills/inspect/SKILL.md")
            .await
            .expect_err("an unrelated principal must not read");
        assert!(denied.to_string().contains("context not found"), "{denied}");

        // A live user key alone does not grant ownership of another lineage.
        let fingerprint = server.keys["outsider"].public_key().fingerprint(russh::keys::HashAlg::Sha256).to_string();
        let auth = AuthDb::open(&server.auth_path).unwrap();
        assert!(auth.set_key_role(&fingerprint, kaijutsu_server::KeyRole::User).unwrap());
        drop(auth);
        let denied = outsider.list_skills().await.expect_err("unrelated user key cannot list skills");
        assert!(denied.to_string().contains("context not found"), "{denied}");
        let denied = outsider.read_skill("inspect").await.expect_err("unrelated user key cannot read skills");
        assert!(denied.to_string().contains("context not found"), "{denied}");

        let system = server.actor("system").await;
        system.join_context(work).await.unwrap();
        let denied = system.list_skills().await.expect_err("the system principal must be refused");
        assert!(denied.to_string().contains("context not found"), "{denied}");

        owner.join_context(work).await.unwrap();
        assert!(server.kernel.kernel_db.lock().archive_context(work).unwrap());
        let archived = owner.list_skills().await.expect_err("an archived context must be refused");
        assert!(
            archived.to_string().contains("context not found") || archived.to_string().contains("archived"),
            "{archived}"
        );
        let archived = owner.read_skill("inspect").await.expect_err("an archived context must refuse reads");
        assert!(
            archived.to_string().contains("context not found") || archived.to_string().contains("archived"),
            "{archived}"
        );
    });
}

#[test]
fn skill_read_rejects_arbitrary_paths_and_unknown_names() {
    run_local(|| async {
        let server = start(&[("inspect", INSPECT_DOC)]).await;
        let owner = server.actor("owner").await;
        let root = server.root_console(&owner).await;
        owner.join_context(root).await.unwrap();

        let too_long = "a".repeat(2048);
        let rejected = [
            "../inspect",
            "inspect/SKILL.md",
            "/etc/passwd",
            "/config/skills/inspect/SKILL.md",
            "kj://skills/../inspect/SKILL.md",
            "kj://skills/inspect/SKILL.md?x",
            "kj://skills/%69nspect/SKILL.md",
            "Inspect",
            "ins",
            "missing",
            too_long.as_str(),
        ];
        for key in rejected {
            let err = owner.read_skill(key).await.expect_err("must refuse an arbitrary or unknown key");
            let message = err.to_string();
            assert!(!message.contains("Read carefully"), "{key}: leaked skill content: {message}");
        }
    });
}

#[test]
fn invalid_or_oversize_skill_fails_closed() {
    run_local(|| async {
        let huge = format!(
            "---\nname: huge\ndescription: Too large.\n---\n{}\n",
            "x".repeat(64 * 1024)
        );
        let server = start(&[("huge", &huge)]).await;
        let owner = server.actor("owner").await;
        let root = server.root_console(&owner).await;
        owner.join_context(root).await.unwrap();

        let listing = owner.list_skills().await.expect_err("an oversize catalog entry must fail closed");
        assert!(listing.to_string().contains("64 KiB"), "{listing}");
        let reading = owner.read_skill("huge").await.expect_err("an oversize skill must not be served");
        assert!(reading.to_string().contains("64 KiB"), "{reading}");
    });
}
