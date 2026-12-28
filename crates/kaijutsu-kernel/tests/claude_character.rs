//! Isolated verification of the `claude` character (`assets/defaults/rc/claude/`
//! and `docs/character.md`).
//!
//! Exercises:
//! 1. Seed invariants: the stance and the client-placement `rc.toml` ship;
//!    `authority.toml` does not.
//! 2. Native placement: stance and `<environment>` load; the broad loadout binds
//!    every instance and facade plus `transport`, without `exec` or
//!    administration, and loads a small set.
//! 3. Client placement (a Claude Code session, from the shipped `rc.toml`):
//!    no model slot, no native instruction blocks, the bridge reach without
//!    `house` or `operator`, and the ping/rotate guards.
//! 4. Host `authority.toml`: both placements pass `S10-binding.kai` under
//!    `set -e`; the optional `house` turns on for one context while
//!    `operator` stays above the file.

use std::path::PathBuf;
use std::sync::Arc;

use kaijutsu_kernel::authority::AuthorityService;
use kaijutsu_kernel::block_store::shared_block_store_with_db;
use kaijutsu_kernel::drift::shared_drift_router;
use kaijutsu_kernel::invocation::Invocation;
use kaijutsu_kernel::kernel_db::{ContextPlacement, KernelDb};
use kaijutsu_kernel::mcp::loaded::loaded_set;
use kaijutsu_kernel::mcp::{Capability, InstanceId};
use kaijutsu_kernel::seed_scripts::{diff_rc_tree, ensure_rc_seed_files, seed_body, shipped_characters};
use kaijutsu_kernel::vfs::{AuthorityGuard, LocalBackend};
use kaijutsu_kernel::{Kernel, KjCaller, KjDispatcher, KjResult};
use kaijutsu_types::{BlockKind, ContentType, ContextId, PrincipalId, Role, SessionId};

/// The host file ember runs (docs/character.md).
const HOST_AUTHORITY_TOML: &str = r#"version = 1

[native]
grants = [
  "*",
  "facade:*",
  "drift",
  "drive",
  "fork",
  "editor",
  "transport",
]
optional = ["exec", "house"]

[client]
grants = ["*", "facade:*", "drive", "drift", "transport", "exec", "editor", "cc"]
"#;

/// Authorities neither placement holds.
const NEVER: [Capability; 6] = [
    Capability::House,
    Capability::Operator,
    Capability::Admin,
    Capability::ConfigWrite,
    Capability::System,
    Capability::Supervise,
];

struct Harness {
    kernel: Arc<Kernel>,
    dispatcher: Arc<KjDispatcher>,
    db: Arc<parking_lot::Mutex<KernelDb>>,
    store: kaijutsu_kernel::block_store::SharedBlockStore,
    rc_dir: PathBuf,
    creator: PrincipalId,
    _tmp: tempfile::TempDir,
}

async fn harness(with_authority: bool) -> Harness {
    let tmp = tempfile::tempdir().unwrap();
    let creator = PrincipalId::system();
    let db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
    let ws_id = db.lock().get_or_create_default_workspace(creator).unwrap();
    let store = shared_block_store_with_db(db.clone(), ws_id, creator);

    let rc_dir = tmp.path().join("rc");
    std::fs::create_dir_all(&rc_dir).expect("create rc dir");
    ensure_rc_seed_files(&rc_dir).expect("seed rc files");
    kaijutsu_kernel::authority_seed::seed_shipped_authority_files(&rc_dir, None)
        .expect("seed authority templates");

    if with_authority {
        db.lock().set_authority(Arc::new(AuthorityService::with_root(&rc_dir)));
    }

    let kernel = Arc::new(Kernel::new("claude-char-test", tmp.path(), store.clone(), db.clone()).await);
    kernel.broker().set_db(db.clone()).await;

    if with_authority {
        kernel
            .mount("/config/rc", AuthorityGuard::new(LocalBackend::new(&rc_dir), &rc_dir))
            .await;
    } else {
        kernel.mount("/config/rc", LocalBackend::new(&rc_dir)).await;
    }

    let file_cache = kernel.file_cache().clone();
    kernel
        .register_builtin_mcp_servers(store.clone(), file_cache, None, db.clone())
        .await
        .expect("register_builtin_mcp_servers");

    let dispatcher = Arc::new(KjDispatcher::new(
        shared_drift_router(),
        store.clone(),
        db.clone(),
        kernel.clone(),
    ));
    dispatcher.set_self_arc();

    Harness {
        kernel,
        dispatcher,
        db,
        store,
        rc_dir,
        creator,
        _tmp: tmp,
    }
}

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|s| (*s).to_string()).collect()
}

fn run_on_rc_stack(body: impl FnOnce() + Send + 'static) {
    kaijutsu_kernel::spawn_kaish_thread("claude-rc-test", body)
        .expect("spawn rc-stack thread")
        .join()
        .expect("rc-stack thread panicked");
}

async fn setup_root_and_claude(h: &Harness, with_model: bool) -> (ContextId, KjCaller) {
    let sys = KjCaller {
        privileged: true,
        ..KjCaller::new(Invocation::new(h.creator, None, SessionId::new()))
    };
    let root_res = h.dispatcher.dispatch(&argv(&["character", "create", "console", "--root"]), &sys).await;
    assert!(root_res.is_ok(), "create root failed: {}", root_res.message());
    let root_char = h.db.lock().get_character_by_name("console").unwrap().expect("console");
    let root_ctx = root_char.root_ctx.expect("root_ctx");
    let root_caller = KjCaller::new(
        Invocation::new(root_char.principal_id, Some(root_ctx), SessionId::new())
            .with_actor(root_char.principal_id, Some(root_char.principal_id)),
    );

    let res = h
        .dispatcher
        .dispatch(&argv(&["character", "create", "claude", "--rc", "claude"]), &root_caller)
        .await;
    assert!(res.is_ok(), "create claude failed: {}", res.message());

    if with_model {
        let backend_res = h
            .dispatcher
            .dispatch(&argv(&["backend", "set", "anthropic-test", "--kind", "anthropic", "--key-optional"]), &root_caller)
            .await;
        assert!(backend_res.is_ok(), "backend set failed: {}", backend_res.message());
        let model_res = h
            .dispatcher
            .dispatch(
                &argv(&["character", "model", "set", "claude", "anthropic-test/claude-opus-5-5", "--max-tokens", "32000"]),
                &root_caller,
            )
            .await;
        assert!(model_res.is_ok(), "model set failed: {}", model_res.message());
    }

    (root_ctx, root_caller)
}

/// A create under an authority file narrower than the rc loadout fails its
/// rc create lifecycle loudly while the context survives (unlike a missing or
/// unusable file, which refuses the create): the reply warns that the
/// lifecycle failed and names the refused entry, placement, and file, both
/// in its text and as structured `authority_denials`, with none of the file's text, and the ledger records the run as failed.
async fn assert_narrow_failure(h: &Harness, caller: &KjCaller, res: &KjResult, label: &str, entry: &str, placement: &str) {
    let msg = res.message().to_string();
    assert!(res.is_ok(), "the context survives a failed rc lifecycle: {msg}");
    let ctx = if label.is_empty() {
        ContextId::parse(result_data(res)["context_id"].as_str().unwrap()).unwrap()
    } else {
        h.db.lock().resolve_context(label).unwrap()
    };
    assert!(h.db.lock().get_context(ctx).unwrap().is_some(), "the context row exists");
    let (outcome, detail) = latest_rc_outcome(h, caller, ctx, "create").await;
    assert_eq!(outcome.as_deref(), Some("failed"), "{detail}");
    assert!(msg.contains("rc create lifecycle is failed"), "reply must warn of the failed create: {msg}");
    assert!(msg.contains(&format!("'{entry}'")), "reply must name '{entry}': {msg}");
    assert!(msg.contains("authority.toml"), "reply must name the authority file: {msg}");
    let line = format!("  rc/claude/authority.toml (placement {placement}) refused '{entry}'");
    assert!(msg.contains(&line), "reply must carry the refusal line `{line}`: {msg}");
    let lifecycle = &result_data(res)["create_lifecycle"];
    assert_eq!(
        lifecycle["authority_denials"],
        serde_json::json!([{ "entry": entry, "placement": placement, "file": "rc/claude/authority.toml" }]),
        "{lifecycle}"
    );
    for leaked in ["version = 1", "grants = [", "optional = [", "[native]", "[client]"] {
        assert!(!msg.contains(leaked), "reply must not quote the authority file ({leaked}): {msg}");
    }
}

fn result_data(res: &KjResult) -> &serde_json::Value {
    match res {
        KjResult::Ok { data: Some(d), .. } => d,
        other => panic!("expected KjResult::Ok with data, got: {other:?}"),
    }
}

async fn latest_rc_outcome(h: &Harness, caller: &KjCaller, ctx: ContextId, verb: &str) -> (Option<String>, String) {
    let hex = ctx.to_hex();
    let list = h
        .dispatcher
        .dispatch(&argv(&["ledger", "runs", "--context", &hex, "--verb", verb]), caller)
        .await;
    assert!(list.is_ok(), "ledger runs failed: {}", list.message());
    let Some(run_id) = result_data(&list).as_array().and_then(|a| a.first()).and_then(|v| v.as_str()) else {
        return (None, list.message().to_string());
    };
    let show = h.dispatcher.dispatch(&argv(&["ledger", "runs", run_id]), caller).await;
    assert!(show.is_ok(), "ledger runs {run_id} failed: {}", show.message());
    let outcome = result_data(&show).get("outcome").and_then(|v| v.as_str()).map(str::to_string);
    (outcome, show.message().to_string())
}

async fn attach_session(h: &Harness, caller: &KjCaller, session: &str) -> KjResult {
    h.dispatcher
        .dispatch(
            &argv(&["session", "attach", "--agent", "claude-code", "--session", session, "--character", "claude"]),
            caller,
        )
        .await
}

#[test]
fn claude_seed_invariants_and_no_shipped_authority_file() {
    assert!(shipped_characters().contains(&"claude"), "claude must ship as a character");
    assert!(seed_body("/config/rc/claude/authority.toml").is_none(), "authority.toml must not ship active");
    let rc_toml = seed_body("/config/rc/claude/rc.toml").expect("claude declares client sessions");
    assert!(rc_toml.contains("[sessions]") && rc_toml.contains("placement = \"client\""), "{rc_toml}");

    let stance = seed_body("/config/rc/claude/create/S00-stance.md").expect("claude stance");
    assert!(stance.is_ascii(), "S00-stance.md must be plain ASCII");
    assert!(stance.starts_with("You are Claude"), "direct second-person stance");
    assert!(!stance.contains("--"), "S00-stance.md must contain zero CLI flags");
    let words = stance.split_whitespace().count();
    assert!((80..=180).contains(&words), "stance is {words} words (docs/writing.md asks ~80-160)");

    let tmp = tempfile::tempdir().unwrap();
    ensure_rc_seed_files(tmp.path()).expect("seed");
    let diff = diff_rc_tree(tmp.path()).expect("diff");
    assert!(diff.missing.is_empty() && diff.differs.is_empty() && diff.type_changes.is_empty());
    assert!(diff.protected.is_empty(), "no protected authority.toml shipped: {:?}", diff.protected);
    for link in ["create/S16-handoff.kai", "create/S45-shell-guard.kai", "create/S46-commit-guard.kai", "fork/S50-council-seats.kai"] {
        assert!(tmp.path().join("claude").join(link).is_symlink(), "{link} links into lib");
    }
    assert!(seed_body("/config/rc/claude/done/S10-notify.kai").is_none(), "claude is interactive: no done hook");
    let env = seed_body("/config/rc/claude/create/S05-env.md").expect("claude env");
    assert!(!env.contains("call `done`"), "claude env must not instruct a done call: {env}");
    let binding = seed_body("/config/rc/claude/create/S10-binding.kai").expect("claude binding");
    assert!(!binding.contains("builtin.turn"), "claude binding must not grant done: {binding}");
}

#[test]
fn claude_native_context_is_broad_and_loads_a_small_set() {
    run_on_rc_stack(|| {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let h = harness(false).await;
            let (_root, root_caller) = setup_root_and_claude(&h, true).await;

            let res = h
                .dispatcher
                .dispatch(&argv(&["context", "create", "claude", "--name", "claude-native"]), &root_caller)
                .await;
            assert!(res.is_ok(), "create native claude failed: {}", res.message());
            let ctx = h.db.lock().resolve_context("claude-native").unwrap();
            let (outcome, detail) = latest_rc_outcome(&h, &root_caller, ctx, "create").await;
            assert_eq!(outcome.as_deref(), Some("ok"), "{detail}");
            assert_eq!(h.db.lock().context_placement(ctx).unwrap(), ContextPlacement::Kernel);
            let slots = h.db.lock().list_context_slots(ctx).unwrap();
            assert!(slots.iter().any(|s| s.role == "model"), "native context must have model slot: {slots:?}");

            let blocks = h.store.block_snapshots(ctx).unwrap();
            let instructions: Vec<&str> = blocks
                .iter()
                .filter(|b| b.role == Role::System && b.kind == BlockKind::Text && b.content_type == ContentType::Markdown)
                .map(|b| b.content.as_str())
                .collect();
            assert!(instructions.contains(&seed_body("/config/rc/claude/create/S00-stance.md").unwrap()));
            assert!(instructions.contains(&seed_body("/config/rc/claude/create/S05-env.md").unwrap()));

            let binding = h.kernel.broker().binding(&ctx).await.expect("claude native binding");
            for cap in [
                Capability::AllInstances,
                Capability::AllFacades,
                Capability::Instance(InstanceId::new("builtin.block")),
                Capability::Facade("submit_input".into()),
                Capability::Drift,
                Capability::Drive,
                Capability::Fork,
                Capability::Editor,
                Capability::Transport,
            ] {
                assert!(binding.allows(&cap), "native claude should allow {cap:?}");
            }
            for cap in NEVER.into_iter().chain([
                Capability::Exec,
                Capability::Cc,
                Capability::Instance(InstanceId::new("builtin.turn")),
            ]) {
                assert!(!binding.allows(&cap), "native claude must not allow {cap:?}");
            }
            assert!(!binding.is_admin());

            let loaded: Vec<String> = loaded_set(&blocks)
                .iter()
                .map(|(instance, tool)| format!("{}:{tool}", instance.as_str()))
                .collect();
            let mut got = loaded.clone();
            got.sort();
            let mut want = vec![
                "builtin.file:edit".to_string(),
                "builtin.file:read".to_string(),
                "builtin.shell:shell".to_string(),
                "builtin.tool_search:tool_search".to_string(),
            ];
            want.sort();
            assert_eq!(got, want, "native claude loaded tools");
            assert!(!got.iter().any(|tool| tool == "builtin.turn:done"), "native claude must not load done: {got:?}");
        });
    });
}

#[test]
fn claude_code_session_is_client_driven_without_house_or_operator() {
    run_on_rc_stack(|| {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let h = harness(false).await;
            let (_root, root_caller) = setup_root_and_claude(&h, true).await;

            let attach = attach_session(&h, &root_caller, "cc-test-001").await;
            assert!(attach.is_ok(), "session attach failed: {}", attach.message());
            let ctx = ContextId::parse(result_data(&attach)["context_id"].as_str().unwrap()).unwrap();
            let (outcome, detail) = latest_rc_outcome(&h, &root_caller, ctx, "create").await;
            assert_eq!(outcome.as_deref(), Some("ok"), "{detail}");
            assert_eq!(h.db.lock().context_placement(ctx).unwrap(), ContextPlacement::Client);

            // The character has Opus; the Claude Code session runs no kernel turn.
            let slots = h.db.lock().list_context_slots(ctx).unwrap();
            assert!(!slots.iter().any(|s| s.role == "model" || s.role == "distill"), "{slots:?}");
            let sys_text = h
                .store
                .block_snapshots(ctx)
                .unwrap()
                .into_iter()
                .filter(|b| b.role == Role::System && b.kind == BlockKind::Text)
                .count();
            assert_eq!(sys_text, 0, "Claude Code carries its own system prompt");

            let binding = h.kernel.broker().binding(&ctx).await.expect("claude client binding");
            for cap in [
                Capability::AllInstances,
                Capability::AllFacades,
                Capability::Drift,
                Capability::Drive,
                Capability::Editor,
                Capability::Transport,
                Capability::Exec,
                Capability::Cc,
            ] {
                assert!(binding.allows(&cap), "client claude should allow {cap:?}");
            }
            for cap in NEVER.into_iter().chain([Capability::Fork, Capability::Instance(InstanceId::new("builtin.turn"))]) {
                assert!(!binding.allows(&cap), "client claude must not allow {cap:?}");
            }

            let hex = ctx.to_hex();
            let ping = h.dispatcher.dispatch(&argv(&["ping", &hex]), &root_caller).await;
            assert!(ping.is_ok(), "ping failed: {}", ping.message());
            assert_eq!(result_data(&ping)["client_driven"].as_bool(), Some(true));
            assert_eq!(result_data(&ping)["turn"].as_str(), Some("none"));
            let rotate = h.dispatcher.dispatch(&argv(&["context", "rotate", &hex]), &root_caller).await;
            assert!(!rotate.is_ok(), "rotate must refuse a client-placed context");
        });
    });
}

#[test]
fn claude_host_authority_file_admits_both_placements_and_optional_house() {
    run_on_rc_stack(|| {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let h = harness(true).await;
            std::fs::write(h.rc_dir.join("claude/authority.toml"), HOST_AUTHORITY_TOML).unwrap();
            let (_root, root_caller) = setup_root_and_claude(&h, true).await;

            let native = h
                .dispatcher
                .dispatch(&argv(&["context", "create", "claude", "--name", "claude-auth-native"]), &root_caller)
                .await;
            assert!(native.is_ok(), "native create under authority.toml failed: {}", native.message());
            let native_ctx = h.db.lock().resolve_context("claude-auth-native").unwrap();
            let (outcome, detail) = latest_rc_outcome(&h, &root_caller, native_ctx, "create").await;
            assert_eq!(outcome.as_deref(), Some("ok"), "{detail}");

            let client = attach_session(&h, &root_caller, "cc-auth-001").await;
            assert!(client.is_ok(), "client attach under authority.toml failed: {}", client.message());
            let client_ctx = ContextId::parse(result_data(&client)["context_id"].as_str().unwrap()).unwrap();
            let (outcome, detail) = latest_rc_outcome(&h, &root_caller, client_ctx, "create").await;
            assert_eq!(outcome.as_deref(), Some("ok"), "{detail}");

            let native_b = h.kernel.broker().binding(&native_ctx).await.unwrap();
            let client_b = h.kernel.broker().binding(&client_ctx).await.unwrap();
            assert!(native_b.allows(&Capability::Transport) && client_b.allows(&Capability::Transport));
            assert!(!native_b.allows(&Capability::House) && !client_b.allows(&Capability::House));
            assert!(!native_b.allows(&Capability::Instance(InstanceId::new("builtin.turn"))));
            assert!(!client_b.allows(&Capability::Instance(InstanceId::new("builtin.turn"))));

            // Music time: the console turns on house for one native context.
            let native_hex = native_ctx.to_hex();
            let house = h.dispatcher.dispatch(&argv(&["binding", "allow", "house", &native_hex]), &root_caller).await;
            assert!(house.is_ok(), "optional house should turn on: {}", house.message());
            assert!(h.kernel.broker().binding(&native_ctx).await.unwrap().allows(&Capability::House));
            assert!(!h.kernel.broker().binding(&client_ctx).await.unwrap().allows(&Capability::House));

            let operator = h.dispatcher.dispatch(&argv(&["binding", "allow", "operator", &native_hex]), &root_caller).await;
            assert!(!operator.is_ok(), "operator is above the file");

            // A file narrower than an rc script fails the create loudly, naming the entry.
            std::fs::write(
                h.rc_dir.join("claude/create/S10-binding.kai"),
                "set -e\nkj binding allow \"transport\"\n",
            ).unwrap();
            std::fs::write(h.rc_dir.join("claude/authority.toml"), HOST_AUTHORITY_TOML.replacen("  \"transport\",\n", "", 1)).unwrap();
            let narrow = h
                .dispatcher
                .dispatch(&argv(&["context", "create", "claude", "--name", "claude-narrow"]), &root_caller)
                .await;
            assert_narrow_failure(&h, &root_caller, &narrow, "claude-narrow", "transport", "native").await;
        });
    });
}
