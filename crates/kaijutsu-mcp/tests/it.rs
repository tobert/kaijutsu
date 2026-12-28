//! The merged integration test binary: one link instead of one per file. Each `mod` below
//! is a file in `tests/` kept in place (fixture and `include_str!` paths resolve as before).
//! Run one file with `cargo test -p kaijutsu-mcp -- <file>::`. `autotests` is off, so a new
//! file in `tests/` must be added here or it never runs.

mod common;

mod adapter_mapping;
mod cold_reads_e2e;
mod e2e_shell;
mod hook_client_deadline;
mod mcp_handshake;
mod mcp_startup;
mod mrtr_tasks;
mod pane;
mod session_bind_gate_e2e;
mod session_mirror_e2e;
mod subscriptions;
mod telemetry_setup;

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
    assert!(checked > 8, "read only {checked} files from tests/");
    assert!(
        wrong.is_empty(),
        "each of these tests/ files must be a `mod` in tests/it.rs or a `[[test]]` in \
         Cargo.toml, not neither and not both: {wrong:?}"
    );
}
