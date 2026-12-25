//! Isolated verification of the `gemini` character (`assets/defaults/rc/gemini/`
//! and `docs/gemini-character.md`).
//!
//! Exercises:
//! 1. Seed invariants: client placement ships in `rc.toml`; `authority.toml` does not ship.
//! 2. Native placement: stance and `<environment>` loading, prompt rendering,
//!    minimal native loadout (no `exec` or inherited administration), loaded tools.
//! 3. Client placement (`rc.toml` `[sessions] placement = "client"`): distinct
//!    persisted placement, no `model`/`distill` slots, zero native instruction
//!    blocks, minimal client loadout, and `ping`/`rotate`/`fork` guards.
//! 4. Host `authority.toml` enforcement with `AuthorityService` + `AuthorityGuard`:
//!    both placements pass `S10-binding.kai` under `set -e`, widening above the
//!    file is refused, operator-enabled optional `exec` succeeds, and VFS read of
//!    `authority.toml` is refused.

use std::path::PathBuf;
use std::sync::Arc;

use kaijutsu_kernel::authority::AuthorityService;
use kaijutsu_kernel::block_store::shared_block_store_with_db;
use kaijutsu_kernel::drift::shared_drift_router;
use kaijutsu_kernel::invocation::Invocation;
use kaijutsu_kernel::kernel_db::{ContextPlacement, KernelDb};
use kaijutsu_kernel::mcp::{Capability, InstanceId};
use kaijutsu_kernel::seed_scripts::{diff_rc_tree, ensure_rc_seed_files, seed_body, shipped_characters};
use kaijutsu_kernel::vfs::{AuthorityGuard, LocalBackend, VfsOps};
use kaijutsu_kernel::{Kernel, KjCaller, KjDispatcher, KjResult};
use kaijutsu_types::{BlockKind, ContentType, ContextId, PrincipalId, Role, SessionId};

const HOST_RC_TOML: &str = "[sessions]\nplacement = \"client\"\n";

const HOST_AUTHORITY_TOML: &str = r#"version = 1

[native]
grants = [
  "facade:shell",
  "facade:edit_input",
  "facade:submit_input",
  "facade:commit_capture",
  "builtin.file",
  "builtin.tasks",
  "builtin.tool_search",
  "builtin.turn",
  "drift",
  "drive",
  "fork",
  "editor",
]
optional = ["exec"]

[client]
grants = [
  "facade:shell",
  "builtin.file",
  "builtin.tool_search",
  "drift",
  "drive",
  "editor",
]
optional = ["exec", "supervise"]
"#;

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

    if with_authority {
        db.lock().set_authority(Arc::new(AuthorityService::with_root(&rc_dir)));
    }

    let kernel = Arc::new(Kernel::new("gemini-char-test", tmp.path(), store.clone(), db.clone()).await);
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
    kaijutsu_kernel::spawn_kaish_thread("gemini-rc-test", body)
        .expect("spawn rc-stack thread")
        .join()
        .expect("rc-stack thread panicked");
}

async fn setup_root_and_gemini(h: &Harness, with_model: bool) -> (ContextId, KjCaller) {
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

    let gem_res = h
        .dispatcher
        .dispatch(&argv(&["character", "create", "gemini", "--rc", "gemini"]), &root_caller)
        .await;
    assert!(gem_res.is_ok(), "create gemini failed: {}", gem_res.message());

    if with_model {
        let backend_res = h
            .dispatcher
            .dispatch(&argv(&["backend", "set", "gemini-test", "--kind", "gemini", "--key-optional"]), &root_caller)
            .await;
        assert!(backend_res.is_ok(), "backend set failed: {}", backend_res.message());
        let model_res = h
            .dispatcher
            .dispatch(
                &argv(&["character", "model", "set", "gemini", "gemini-test/gemini-2.5-flash", "--max-tokens", "16384"]),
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
    let line = format!("  rc/gemini/authority.toml (placement {placement}) refused '{entry}'");
    assert!(msg.contains(&line), "reply must carry the refusal line `{line}`: {msg}");
    let lifecycle = &result_data(res)["create_lifecycle"];
    assert_eq!(
        lifecycle["authority_denials"],
        serde_json::json!([{ "entry": entry, "placement": placement, "file": "rc/gemini/authority.toml" }]),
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

#[test]
fn gemini_seed_invariants_and_no_shipped_authority_file() {
    assert!(shipped_characters().contains(&"gemini"), "gemini must ship as a character");
    assert!(seed_body("/config/rc/gemini/authority.toml").is_none(), "authority.toml must not ship active");
    let rc_toml = seed_body("/config/rc/gemini/rc.toml").expect("gemini declares client sessions");
    let manifest: toml::Value = toml::from_str(rc_toml).expect("valid gemini rc.toml");
    assert_eq!(manifest["sessions"]["placement"].as_str(), Some("client"));

    let stance = seed_body("/config/rc/gemini/create/S00-stance.md").expect("gemini stance");
    assert!(!stance.trim().is_empty());
    assert!(stance.is_ascii(), "S00-stance.md must be plain ASCII");
    assert!(stance.contains("You are Gemini"), "direct second-person stance");
    assert!(!stance.contains("--"), "S00-stance.md must contain zero CLI flags");

    let tmp = tempfile::tempdir().unwrap();
    ensure_rc_seed_files(tmp.path()).expect("seed");
    let diff = diff_rc_tree(tmp.path()).expect("diff");
    assert!(diff.missing.is_empty() && diff.differs.is_empty() && diff.type_changes.is_empty());
    assert!(diff.protected.is_empty(), "no protected authority.toml shipped: {:?}", diff.protected);
    assert!(tmp.path().join("gemini/create/S16-handoff.kai").is_symlink());
    assert!(tmp.path().join("gemini/create/S45-shell-guard.kai").is_symlink());
    assert!(tmp.path().join("gemini/create/S46-commit-guard.kai").is_symlink());
    assert!(tmp.path().join("gemini/create/S50-council-seats.kai").is_symlink());
    assert!(tmp.path().join("gemini/fork/S50-council-seats.kai").is_symlink());
}

#[test]
fn gemini_native_context_loads_stance_env_and_minimal_loadout() {
    run_on_rc_stack(|| {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let h = harness(false).await;
            let (_root, root_caller) = setup_root_and_gemini(&h, true).await;

            let res = h
                .dispatcher
                .dispatch(&argv(&["context", "create", "gemini", "--name", "gemini-native"]), &root_caller)
                .await;
            assert!(res.is_ok(), "create native gemini failed: {}", res.message());
            let ctx = h.db.lock().resolve_context("gemini-native").unwrap();
            let (outcome, detail) = latest_rc_outcome(&h, &root_caller, ctx, "create").await;
            assert_eq!(outcome.as_deref(), Some("ok"), "{detail}");
            assert_eq!(h.db.lock().context_placement(ctx).unwrap(), ContextPlacement::Kernel);

            // Native context inherits the character's model slot.
            let slots = h.db.lock().list_context_slots(ctx).unwrap();
            assert!(slots.iter().any(|s| s.role == "model"), "native context must have model slot: {slots:?}");

            // Stance and <environment> load as System/Text markdown blocks and render in prompt.
            let blocks = h.store.block_snapshots(ctx).unwrap();
            let instructions: Vec<&str> = blocks
                .iter()
                .filter(|b| b.role == Role::System && b.kind == BlockKind::Text && b.content_type == ContentType::Markdown)
                .map(|b| b.content.as_str())
                .collect();
            let stance = seed_body("/config/rc/gemini/create/S00-stance.md").unwrap();
            let env = seed_body("/config/rc/gemini/create/S05-env.md").unwrap();
            assert!(instructions.contains(&stance), "missing stance block: {instructions:?}");
            assert!(instructions.contains(&env), "missing env block: {instructions:?}");
            for omitted in ["exec", "operator", "house", "admin", "config-write", "system", "transport", "cc"] {
                assert!(
                    env.contains(&format!("`{omitted}`")),
                    "native env must name the omitted `{omitted}` grant: {env}"
                );
            }

            let ctx_caller = KjCaller::new(
                Invocation::new(root_caller.inv.principal_id, Some(ctx), SessionId::new())
                    .with_actor(root_caller.inv.actor_id, Some(root_caller.inv.actor_id)),
            );
            let prompt = h.dispatcher.dispatch(&argv(&["context", "prompt"]), &ctx_caller).await;
            assert!(prompt.is_ok(), "prompt failed: {}", prompt.message());
            assert!(prompt.message().contains("You are Gemini"));
            assert!(prompt.message().contains("<environment>"));

            // Minimal native loadout: no exec, no inherited administration.
            let binding = h.kernel.broker().binding(&ctx).await.expect("gemini native binding");
            for cap in [
                Capability::Facade("shell".into()),
                Capability::Facade("edit_input".into()),
                Capability::Facade("submit_input".into()),
                Capability::Facade("commit_capture".into()),
                Capability::Instance(InstanceId::new("builtin.file")),
                Capability::Instance(InstanceId::new("builtin.tasks")),
                Capability::Instance(InstanceId::new("builtin.tool_search")),
                Capability::Instance(InstanceId::new("builtin.turn")),
                Capability::Drift,
                Capability::Drive,
                Capability::Fork,
                Capability::Editor,
            ] {
                assert!(binding.allows(&cap), "native gemini should allow {cap:?}");
            }
            for cap in [
                Capability::Exec,
                Capability::Operator,
                Capability::House,
                Capability::Admin,
                Capability::ConfigWrite,
                Capability::System,
                Capability::Transport,
                Capability::Supervise,
                Capability::Cc,
                Capability::Instance(InstanceId::new("builtin.block")),
                Capability::Instance(InstanceId::new("builtin.bindings")),
            ] {
                assert!(!binding.allows(&cap), "native gemini must not allow {cap:?}");
            }
            assert!(!binding.is_admin());

            // Loaded tools are recorded as ToolLoaded notifications.
            let loaded_text: String = blocks
                .iter()
                .filter(|b| b.kind == BlockKind::Notification)
                .map(|b| b.content.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            for tool in ["shell", "tool_search", "done", "read", "edit"] {
                assert!(loaded_text.contains(tool), "native gemini should load '{tool}': {loaded_text}");
            }
        });
    });
}

#[test]
fn gemini_client_placement_is_distinct_from_native_and_skips_native_instructions() {
    run_on_rc_stack(|| {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let h = harness(false).await;
            std::fs::write(h.rc_dir.join("gemini/rc.toml"), HOST_RC_TOML).unwrap();
            let (_root, root_caller) = setup_root_and_gemini(&h, true).await;

            // Attach a bridged client session for `gemini`.
            let attach = h
                .dispatcher
                .dispatch(
                    &argv(&[
                        "session",
                        "attach",
                        "--agent",
                        "antigravity",
                        "--session",
                        "agy-test-001",
                        "--character",
                        "gemini",
                    ]),
                    &root_caller,
                )
                .await;
            assert!(attach.is_ok(), "session attach failed: {}", attach.message());
            let data = result_data(&attach);
            let client_ctx = ContextId::parse(data["context_id"].as_str().unwrap()).unwrap();
            let (outcome, detail) = latest_rc_outcome(&h, &root_caller, client_ctx, "create").await;
            assert_eq!(outcome.as_deref(), Some("ok"), "{detail}");
            assert_eq!(h.db.lock().context_placement(client_ctx).unwrap(), ContextPlacement::Client);

            // Client-placed context gets no model/distill slot even when `gemini` has a model.
            let slots = h.db.lock().list_context_slots(client_ctx).unwrap();
            assert!(
                !slots.iter().any(|s| s.role == "model" || s.role == "distill"),
                "client context must have no model/distill slots: {slots:?}"
            );

            // Bridged client session skips native System/Text instruction blocks.
            let blocks = h.store.block_snapshots(client_ctx).unwrap();
            let sys_text: Vec<&str> = blocks
                .iter()
                .filter(|b| b.role == Role::System && b.kind == BlockKind::Text)
                .map(|b| b.content.as_str())
                .collect();
            assert!(sys_text.is_empty(), "client context must author no native System/Text blocks: {sys_text:?}");

            // Minimal client loadout.
            let binding = h.kernel.broker().binding(&client_ctx).await.expect("gemini client binding");
            for cap in [
                Capability::Facade("shell".into()),
                Capability::Instance(InstanceId::new("builtin.file")),
                Capability::Instance(InstanceId::new("builtin.tool_search")),
                Capability::Drift,
                Capability::Drive,
                Capability::Editor,
            ] {
                assert!(binding.allows(&cap), "client gemini should allow {cap:?}");
            }
            for cap in [
                Capability::Fork,
                Capability::Instance(InstanceId::new("builtin.turn")),
                Capability::Facade("submit_input".into()),
                Capability::Facade("edit_input".into()),
                Capability::Facade("commit_capture".into()),
                Capability::Exec,
                Capability::Operator,
                Capability::House,
                Capability::Admin,
                Capability::ConfigWrite,
                Capability::System,
                Capability::Transport,
                Capability::Supervise,
                Capability::Cc,
            ] {
                assert!(!binding.allows(&cap), "client gemini must not allow {cap:?}");
            }

            // Behavioral guards: ping reports no turn; rotate and fork refuse.
            let hex = client_ctx.to_hex();
            let ping = h.dispatcher.dispatch(&argv(&["ping", &hex]), &root_caller).await;
            assert!(ping.is_ok(), "ping failed: {}", ping.message());
            let ping_data = result_data(&ping);
            assert_eq!(ping_data["client_driven"].as_bool(), Some(true));
            assert_eq!(ping_data["turn"].as_str(), Some("none"));

            let rotate = h.dispatcher.dispatch(&argv(&["context", "rotate", &hex]), &root_caller).await;
            assert!(!rotate.is_ok(), "rotate must refuse client-placed context");

            let client_caller = KjCaller::new(
                Invocation::new(
                    h.db.lock().get_character_by_name("gemini").unwrap().unwrap().principal_id,
                    Some(client_ctx),
                    SessionId::new(),
                ),
            );
            let fork = h
                .dispatcher
                .dispatch(&argv(&["fork", "--name", "bad-fork"]), &client_caller)
                .await;
            assert!(!fork.is_ok(), "fork must refuse client-placed context");
        });
    });
}

#[test]
fn gemini_host_authority_file_enforces_distinct_ceilings_and_optional_exec() {
    run_on_rc_stack(|| {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let h = harness(true).await;
            std::fs::write(h.rc_dir.join("gemini/rc.toml"), HOST_RC_TOML).unwrap();
            std::fs::write(h.rc_dir.join("gemini/authority.toml"), HOST_AUTHORITY_TOML).unwrap();
            let (_root, root_caller) = setup_root_and_gemini(&h, true).await;

            // VFS must refuse reading authority.toml through /config/rc.
            let read_err = h
                .kernel
                .vfs()
                .read_all(std::path::Path::new("/config/rc/gemini/authority.toml"))
                .await;
            assert!(read_err.is_err(), "AuthorityGuard must refuse VFS read of gemini/authority.toml");

            // Create both native and client contexts under the converted host authority.toml.
            let native_res = h
                .dispatcher
                .dispatch(&argv(&["context", "create", "gemini", "--name", "gemini-auth-native"]), &root_caller)
                .await;
            assert!(native_res.is_ok(), "native create under authority.toml failed: {}", native_res.message());
            let native_ctx = h.db.lock().resolve_context("gemini-auth-native").unwrap();
            let (outcome, detail) = latest_rc_outcome(&h, &root_caller, native_ctx, "create").await;
            assert_eq!(outcome.as_deref(), Some("ok"), "{detail}");

            let client_res = h
                .dispatcher
                .dispatch(
                    &argv(&[
                        "session",
                        "attach",
                        "--agent",
                        "antigravity",
                        "--session",
                        "agy-auth-001",
                        "--character",
                        "gemini",
                    ]),
                    &root_caller,
                )
                .await;
            assert!(client_res.is_ok(), "client attach under authority.toml failed: {}", client_res.message());
            let client_ctx = ContextId::parse(result_data(&client_res)["context_id"].as_str().unwrap()).unwrap();
            let (outcome, detail) = latest_rc_outcome(&h, &root_caller, client_ctx, "create").await;
            assert_eq!(outcome.as_deref(), Some("ok"), "{detail}");

            // Ceilings stay distinct and minimal; optional grants start off.
            let native_b = h.kernel.broker().binding(&native_ctx).await.unwrap();
            let client_b = h.kernel.broker().binding(&client_ctx).await.unwrap();
            assert!(native_b.allows(&Capability::Fork) && !client_b.allows(&Capability::Fork));
            assert!(native_b.allows(&Capability::Instance(InstanceId::new("builtin.turn"))));
            assert!(!client_b.allows(&Capability::Instance(InstanceId::new("builtin.turn"))));
            assert!(!native_b.allows(&Capability::Exec) && !client_b.allows(&Capability::Exec));
            assert!(!native_b.allows(&Capability::Operator) && !client_b.allows(&Capability::Operator));

            // Console person can enable optional `exec` on native context, but cannot grant `operator`.
            let native_hex = native_ctx.to_hex();
            let allow_exec = h
                .dispatcher
                .dispatch(&argv(&["binding", "allow", "exec", &native_hex]), &root_caller)
                .await;
            assert!(allow_exec.is_ok(), "optional exec should succeed: {}", allow_exec.message());
            assert!(h.kernel.broker().binding(&native_ctx).await.unwrap().allows(&Capability::Exec));

            let allow_op = h
                .dispatcher
                .dispatch(&argv(&["binding", "allow", "operator", &native_hex]), &root_caller)
                .await;
            assert!(!allow_op.is_ok(), "widening above authority.toml must be refused");
            assert!(!h.kernel.broker().binding(&native_ctx).await.unwrap().allows(&Capability::Operator));

            // Mismatched profile requests refuse on both placements.
            let client_hex = client_ctx.to_hex();
            let wrong_client = h
                .dispatcher
                .dispatch(&argv(&["binding", "profile", "native", &client_hex]), &root_caller)
                .await;
            assert!(!wrong_client.is_ok(), "client context must refuse native profile");
            let wrong_native = h
                .dispatcher
                .dispatch(&argv(&["binding", "profile", "session", &native_hex]), &root_caller)
                .await;
            assert!(!wrong_native.is_ok(), "native context must refuse session profile");

            // Narrowing host authority.toml below what S10 asks for fails the
            // create loudly, naming the entry and the file, for both placements.
            let narrow_native = HOST_AUTHORITY_TOML.replacen("  \"fork\",\n", "", 1);
            std::fs::write(h.rc_dir.join("gemini/authority.toml"), narrow_native).unwrap();
            let narrow_res = h
                .dispatcher
                .dispatch(&argv(&["context", "create", "gemini", "--name", "gemini-narrow"]), &root_caller)
                .await;
            assert_narrow_failure(&h, &root_caller, &narrow_res, "gemini-narrow", "fork", "native").await;

            let narrow_client = HOST_AUTHORITY_TOML.replace(
                "  \"drive\",\n  \"editor\",\n]\noptional = [\"exec\", \"supervise\"]",
                "  \"drive\",\n]\noptional = [\"exec\", \"supervise\"]",
            );
            assert_ne!(narrow_client, HOST_AUTHORITY_TOML, "fixture edit must drop client editor");
            std::fs::write(h.rc_dir.join("gemini/authority.toml"), narrow_client).unwrap();
            let narrow_attach = h
                .dispatcher
                .dispatch(
                    &argv(&["session", "attach", "--agent", "antigravity", "--session", "agy-narrow-001", "--character", "gemini"]),
                    &root_caller,
                )
                .await;
            assert_narrow_failure(&h, &root_caller, &narrow_attach, "", "editor", "client").await;

            // A refusal after the failed create finished belongs to no create
            // run: re-attaching reports the create's refusal only.
            let narrow_client_ctx = result_data(&narrow_attach)["context_id"].as_str().unwrap().to_string();
            std::thread::sleep(std::time::Duration::from_millis(5));
            let sys = KjCaller {
                privileged: true,
                ..KjCaller::new(Invocation::new(h.creator, None, SessionId::new()))
            };
            let later = h.dispatcher.dispatch(&argv(&["binding", "allow", "house", &narrow_client_ctx]), &sys).await;
            assert!(!later.is_ok(), "house is above the file: {}", later.message());
            let again = h
                .dispatcher
                .dispatch(
                    &argv(&["session", "attach", "--agent", "antigravity", "--session", "agy-narrow-001", "--character", "gemini"]),
                    &root_caller,
                )
                .await;
            assert!(again.is_ok(), "{}", again.message());
            assert_eq!(
                result_data(&again)["create_lifecycle"]["authority_denials"],
                serde_json::json!([{ "entry": "editor", "placement": "client", "file": "rc/gemini/authority.toml" }]),
                "a later refusal is not the failed create's: {}",
                again.message()
            );

            // A file without the placement's table refuses the create outright:
            // no context, unlike the failed lifecycle above.
            let native_only = &HOST_AUTHORITY_TOML[..HOST_AUTHORITY_TOML.find("[client]").unwrap()];
            std::fs::write(h.rc_dir.join("gemini/authority.toml"), native_only).unwrap();
            let before = h.db.lock().list_all_contexts().unwrap().len();
            let refused = h
                .dispatcher
                .dispatch(
                    &argv(&["session", "attach", "--agent", "antigravity", "--session", "agy-notable-001", "--character", "gemini"]),
                    &root_caller,
                )
                .await;
            assert!(!refused.is_ok(), "a file without [client] must refuse the attach: {}", refused.message());
            assert!(refused.message().contains("[client]"), "{}", refused.message());
            assert_eq!(h.db.lock().list_all_contexts().unwrap().len(), before, "a refused create leaves no context");
        });
    });
}

#[test]
fn gemini_done_script_notifies_console_supervisor_without_error() {
    run_on_rc_stack(|| {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let h = harness(false).await;
            let (root_ctx, root_caller) = setup_root_and_gemini(&h, true).await;

            let res = h
                .dispatcher
                .dispatch(&argv(&["context", "create", "gemini", "--name", "gemini-done"]), &root_caller)
                .await;
            assert!(res.is_ok(), "create gemini failed: {}", res.message());
            let ctx = h.db.lock().resolve_context("gemini-done").unwrap();

            let before_drifts = h
                .store
                .block_snapshots(root_ctx)
                .unwrap()
                .into_iter()
                .filter(|b| b.kind == BlockKind::Drift)
                .count();

            let admission = h.kernel.admit_context(ctx).expect("admit done rc");
            let cancel = tokio_util::sync::CancellationToken::new();
            let mut inv = kaijutsu_kernel::rc::RcInvocation::new("done", &admission, &cancel);
            inv.vars.insert("KJ_DONE_STATUS".into(), "done".into());
            inv.vars.insert("KJ_DONE_FEEDBACK".into(), "isolated done check passed".into());
            let outcome = kaijutsu_kernel::rc::run(&h.dispatcher, inv, &root_caller).await;
            assert!(outcome.is_ok(), "done rc verb failed: {outcome:?}");
            let (rc_outcome, detail) = latest_rc_outcome(&h, &root_caller, ctx, "done").await;
            assert_eq!(rc_outcome.as_deref(), Some("ok"), "{detail}");

            let drifts: Vec<String> = h
                .store
                .block_snapshots(root_ctx)
                .unwrap()
                .into_iter()
                .filter(|b| b.kind == BlockKind::Drift)
                .map(|b| b.content)
                .collect();
            assert_eq!(drifts.len(), before_drifts + 1, "done must push drift to .senpai: {drifts:?}");
            assert!(drifts.last().unwrap().contains("gemini 'gemini-done' finished"));
            assert!(drifts.last().unwrap().contains("isolated done check passed"));
        });
    });
}
