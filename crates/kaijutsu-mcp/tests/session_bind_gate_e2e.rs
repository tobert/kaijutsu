//! What the gate says to `kj session attach` run for a non-root character
//! from a root console: does the first event of a session bind, or is the
//! attach held for approval?

use crate::common;
use common::*;

use kaijutsu_client::KeySource;
use kaijutsu_kernel::kernel_db::CharacterRow;
use kaijutsu_server::{AuthDb, SshServer, SshServerConfig};
use kaijutsu_types::PrincipalId;

const SID: &str = "5e55a11c-0000-4000-8000-00000000c003";

/// A server whose root is `ann` and which also knows the non-root
/// character `claude`, with its own key. `gate` is the kernel's `gate.toml`,
/// when it has one.
async fn server_with_character(gate: Option<&str>) -> (std::net::SocketAddr, KeySource, kaijutsu_server::SharedKernel) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = SshServerConfig::ephemeral_with_root(addr.port(), "ann");
    if let Some(gate) = gate {
        let path = config.config_mounts.host_dir(kaijutsu_types::paths::CONFIG_ROOT).join("gate.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, gate).expect("write gate.toml");
    }
    // Any fresh Ed25519 key will do; an ephemeral config mints one.
    let key = SshServerConfig::ephemeral(0).root_key();
    let principal = PrincipalId::new();
    let fingerprint = AuthDb::open(config.auth_db_path.as_ref().unwrap()).unwrap().add_key(principal, key.public_key(), Some("claude")).unwrap();
    let kernel_db = kaijutsu_kernel::kernel_db::KernelDb::open(config.data_dir.as_ref().unwrap().join("kernel.db")).unwrap();
    // The operator enrolls the agent's key to the person it works for.
    let ann = kernel_db.get_character_by_name("ann").unwrap().expect("ann is root").principal_id;
    AuthDb::open(config.auth_db_path.as_ref().unwrap()).unwrap().enroll_agent_key(&fingerprint, ann).unwrap();
    kernel_db
        .insert_character(&CharacterRow {
            rc_dir: Some("mcp".into()),
            console_ctx: None,
            mcp_hub_ctx: None,
            principal_id: principal,
            name: "claude".into(),
            created_at: 0,
            retired_at: None,
            handoff_ctx: None,
            root_ctx: None,
            root: false,
        })
        .unwrap();
    let (kernel_tx, kernel_rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_local(async move {
        SshServer::new(config).run_on_listener_with_kernel_sink(listener, kernel_tx).await.unwrap();
    });
    let kernel = kernel_rx.await.unwrap();
    (addr, KeySource::InMemory(key), kernel)
}

/// The first prompt of a session as `claude`: the hook reply's note, whether
/// the session bound, and the ids of the asks left pending.
async fn first_prompt_as_claude(gate: Option<&str>) -> (String, bool, Vec<String>) {
    let (_, _, outcome) = drive_first_prompt(gate).await;
    outcome
}

type Outcome = (String, bool, Vec<String>);

async fn drive_first_prompt(gate: Option<&str>) -> (std::net::SocketAddr, kaijutsu_mcp::KaijutsuMcp, Outcome) {
    let (addr, key, kernel) = server_with_character(gate).await;
    // No `--character`: the connection's own character performs the session.
    let mcp = connect_with(addr, key, None, None);
    let listener = listener_for(&mcp);
    wait_connected(&mcp).await;
    let response = listener.handle_event(prompt(SID, "hello from claude")).await;
    let bound = remote(&mcp).bound("claude-code", SID).await.is_some();
    let asks = kernel.kernel_db.lock().list_pending_asks().unwrap().iter().map(|ask| ask.request_id.clone()).collect();
    (addr, mcp, (note(&response), bound, asks))
}

const SHIPPED_GATE: &str = include_str!("../../../assets/defaults/gate.toml");

/// A held attach (here a `[root]` ask key on the verb) fails loudly: the reply's note names the ask, nothing is
/// bound, and the next event runs the attach again rather than caching the
/// refusal. Falsified by dropping the ask id from the note or by caching a
/// failed bind.
#[test]
fn a_held_attach_names_its_ask_and_is_retried_on_the_next_event() {
    run_local(async {
        let (_, mcp, (first, bound, asks)) = drive_first_prompt(Some("[root]\nask = [\"kj session attach\"]\n")).await;
        assert!(!bound, "a held attach binds nothing");
        assert_eq!(asks.len(), 1, "one ask: {asks:?}");
        assert!(first.contains("mirror error") && first.contains("held for approval"), "{first}");
        assert!(first.contains(&asks[0]), "the note names the ask {}: {first}", asks[0]);

        let listener = listener_for(&mcp);
        let again = listener.handle_event(prompt(SID, "second try")).await;
        assert!(note(&again).contains("held for approval"), "the next event tries again: {}", note(&again));
        assert!(remote(&mcp).bound("claude-code", SID).await.is_none());
    });
}

/// A non-root character's first event binds its session with no ask: the
/// gate's builtin rule allows a top-level `kj session attach` from the
/// lineage root's console. Falsified by dropping that rule.
#[test]
fn a_non_root_character_binds_with_no_ask() {
    run_local(async {
        for (name, gate) in [("shipped", Some(SHIPPED_GATE)), ("default", None)] {
            let (note, bound, asks) = first_prompt_as_claude(gate).await;
            assert!(bound, "{name} gate: the attach was held or refused: {note} / {asks:?}");
            assert!(asks.is_empty(), "{name} gate: the attach raised an ask: {asks:?}");
        }
    });
}
