//! The merged integration test binary: one link instead of one per file, so a change in a
//! dependency relinks this and the few standalone targets, not every test. Each `mod` below
//! is a file in `tests/` kept in place (fixtures, `include_str!` and `CARGO_MANIFEST_DIR`
//! paths resolve as before). Run one file with `cargo test -p kaijutsu-server -- <file>::`.
//!
//! `autotests` is off, so a new file in `tests/` must be added here or as its own
//! `[[test]]` (see Cargo.toml); an unlisted file never runs. A file belongs standalone if
//! it sets env vars, changes the cwd, counts process-wide resources, or installs a
//! process-global provider; otherwise it belongs here.

mod common;
mod support;

#[cfg(feature = "actor-delivery")]
mod actor_delivery_wire;
#[cfg(feature = "actor-delivery")]
mod actor_notebook_wire;
#[cfg(feature = "actor-delivery")]
mod actor_wake_wire;
#[cfg(feature = "actor-delivery")]
mod actor_rehearsal_wire;
#[cfg(feature = "actor-projection")]
mod actor_projection_wire;
mod agent_session_wire;
mod always_asks_wire;
mod approval_identity_wire;
mod approval_publication_wire;
mod astra_responses_wire;
mod audio_inventory_wire;
mod audio_node_reconnect_wire;
mod auth_db_premelt_guard;
mod bootstrap;
mod broker_discovery_wire;
mod chomosuke_conversation_wire;
mod chomosuke_note_wire;
mod chomosuke_score_wire;
mod cli_bootstrap;
mod cli_init;
mod cli_keyring;
mod cli_rc_reseed;
mod command_settlement_wire;
mod compose_draft_wire;
mod config_mount_boot;
mod config_writes_wire;
mod console_assist_wire;
mod context_archive_wire;
mod context_cost_wire;
mod context_create_cwd_wire;
mod context_create_wire;
mod context_feed_wire;
mod context_label_resolve;
mod context_performer;
mod context_router_sync_wire;
mod context_sync;
mod e2e_dispatch;
mod e2e_kj_workflow;
mod editor_wire;
mod embedding_boot;
mod file_identity_wire;
mod gate_executes_wire;
mod gate_scenarios_wire;
mod genesis_bootstrap;
mod handoff_advert_wire;
mod host_exec_policy_wire;
mod house_rules_wire;
mod kaishd;
mod ledger_rpc_wire;
mod live_eval;
mod mcp_boot;
mod mcp_session_hub_wire;
mod monty_experiment_flag;
mod midi_exchange_wire;
mod mock_fixture_shape;
mod offline_kj;
mod pair_recipe_wire;
mod peer_authority_wire;
mod peer_detach_on_disconnect;
mod prompt_preparation_wire;
mod rc_lifecycle_wire;
mod rc_plan_parity_wire;
mod rc_reader_example_wire;
mod rc_reseed_diff;
mod reconnect_fsm;
mod repair_order;
mod roster_refresh_boot;
mod rpc_integration;
mod server_start_lock_order;
mod sftp_adapter;
mod sftp_transport;
mod share_adapter;
mod shell_interruption_wire;
mod skills_seed;
mod timeline_commitment_wire;
mod toolie_engineer_wire;
mod toolie_shell_wire;
mod turn_events_wire;
mod turn_holds_ask_wire;
mod unlisted_host_boot;
mod user_input_identity;
mod vfs_activity_wire;
mod skills_wire;

/// Every `tests/*.rs` file is either a `mod` above or a `[[test]]` path in `Cargo.toml`.
/// With `autotests` off, a file in neither place compiles into nothing and its tests
/// never run, with no warning.
#[test]
fn every_test_file_is_built() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let it = std::fs::read_to_string(root.join("tests/it.rs")).unwrap();
    let cargo = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let mut checked = 0;
    let mut wrong = Vec::new();
    for entry in std::fs::read_dir(root.join("tests")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let stem = path.file_stem().unwrap().to_str().unwrap().to_string();
        checked += 1;
        if stem == "it" {
            continue;
        }
        let merged = it.lines().any(|l| l.trim() == format!("mod {stem};"));
        let standalone = cargo.contains(&format!("path = \"tests/{stem}.rs\""));
        if merged == standalone {
            wrong.push(stem);
        }
    }
    assert!(checked > 50, "read only {checked} files from tests/");
    assert!(
        wrong.is_empty(),
        "each of these tests/ files must be a `mod` in tests/it.rs or a `[[test]]` in \
         Cargo.toml, not neither and not both: {wrong:?}"
    );
}
