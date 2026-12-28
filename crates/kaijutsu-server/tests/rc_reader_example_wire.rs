//! Verify the opt-in reader base and local overlay over RPC and offline without a writable `$HOME`.

use crate::common::{connect_client, run_local, start_server_with_kernel_handle};
use kaijutsu_client::rpc::KjExecutionResult;
use kaijutsu_client::{KernelHandle, RpcError, context_create_argv, context_id_from_create_result};
use kaijutsu_kernel::kernel_db::ContextPlacement;
use kaijutsu_kernel::mcp::McpError;
use kaijutsu_kernel::seed_scripts;
use kaijutsu_kernel::vfs::{VfsError, VfsOps};
use kaijutsu_types::{BlockKind, BlockQuery, BlockSnapshot, ContextId, NotificationKind, Role};
use russh::keys::{Algorithm, PrivateKey};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const CREATE: &str = "/config/rc/reader/create";
const BASE: &[&str] = &["00-stance.kai", "00-stance.md", "10-binding.kai"];
const OVERLAY: &[&str] = &["08-local.md", "08-local.kai"];

fn example(dir: &str, name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contrib/rc-examples").join(dir).join("create").join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read example {}: {e}", path.display()))
}

async fn kj(kernel: &KernelHandle, root: ContextId, args: &[&str]) -> KjExecutionResult {
    kernel.execute_kj_quiet(root, &args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>()).await.unwrap()
}

fn succeeded(result: &KjExecutionResult) {
    assert_eq!(result.exit_code, 0, "{}\n{}", result.stderr, result.stdout);
}

async fn data(kernel: &KernelHandle, root: ContextId, args: &[&str]) -> Value {
    let result = kj(kernel, root, args).await;
    succeeded(&result);
    result.data.unwrap_or_else(|| panic!("kj {} returned no data", args.join(" ")))
}

async fn install_fixture(vfs: &impl VfsOps, dir: &str, names: &[&str]) {
    for name in names {
        let body = example(dir, name);
        let path = format!("{CREATE}/{name}");
        vfs.write_all(Path::new(&path), body.as_bytes()).await.unwrap_or_else(|e| panic!("write {path}: {e}"));
    }
}

async fn create(kernel: &KernelHandle, root: ContextId, label: &str) -> ContextId {
    let result = kernel.execute_kj_quiet(root, &context_create_argv(label, "reader", None)).await.unwrap();
    let context = context_id_from_create_result(&result).unwrap();
    assert!(result.data.unwrap()["create_lifecycle"].is_null(), "reader create failed: {}", result.stdout);
    context
}

async fn create_receipt(kernel: &KernelHandle, root: ContextId, context: ContextId) -> Value {
    let runs = data(kernel, root, &["ledger", "runs", "--context", &context.to_hex(), "--verb", "create"]).await;
    let ids = runs.as_array().expect("create run ids");
    assert_eq!(ids.len(), 1, "{runs}");
    data(kernel, root, &["ledger", "runs", ids[0].as_str().expect("run id")]).await
}

fn script_paths(scripts: &Value) -> Vec<&str> {
    scripts.as_array().expect("script list").iter().map(|script| script["path"].as_str().expect("script path")).collect()
}

fn instructions(blocks: &[BlockSnapshot]) -> Vec<&str> {
    blocks.iter().filter(|block| (block.role, block.kind) == (Role::System, BlockKind::Text))
        .map(|block| block.content.as_str()).collect()
}

async fn minimal_binding(
    kernel: &KernelHandle,
    server: &kaijutsu_server::SharedKernel,
    root: ContextId,
    context: ContextId,
    blocks: &[BlockSnapshot],
) -> Value {
    let target = context.to_hex();
    let binding = data(kernel, root, &["binding", "show", &target]).await;
    assert_eq!(binding["bound"], true, "{binding}");
    assert_eq!(binding["tools"], json!(["builtin.turn:done"]), "{binding}");
    for key in ["instances", "facades", "authorities"] {
        assert_eq!(binding[key], json!([]), "{binding}");
    }
    for key in ["all_instances", "all_facades", "admin"] {
        assert_eq!(binding[key], false, "{binding}");
    }
    assert_eq!(binding["cut_by_authority_file"], json!([]), "{binding}");
    let bound = data(kernel, root, &["tool", "list", "-c", &target]).await;
    let loaded = data(kernel, root, &["tool", "list", "-c", &target, "--loaded"]).await;
    assert_eq!(bound, json!(["done"]));
    assert_eq!(loaded, json!(["done"]));
    assert!(blocks.iter().any(|block| {
        block.notification.as_ref().is_some_and(|payload| {
            payload.kind == NotificationKind::ToolLoaded
                && payload.instance == "builtin.turn"
                && payload.tools == ["done"]
        })
    }), "missing ToolLoaded notification for builtin.turn:done");
    assert!(matches!(
        server.kernel.broker().check_shell_facade(&context).await,
        Err(McpError::FacadeDenied { .. })
    ), "reader must not hold a shell facade");
    binding
}

async fn verify_phase(
    kernel: &KernelHandle,
    server: &kaijutsu_server::SharedKernel,
    root: ContextId,
    label: &str,
    names: &[&str],
    expected: &[&str],
) -> (ContextId, Vec<BlockSnapshot>, Value) {
    let plan = data(kernel, root, &["rc", "plan", "reader", "create"]).await;
    assert_eq!(plan["character"], "reader");
    assert_eq!(plan["rc_dir"], "reader");
    assert_eq!(plan["session_placement"], "kernel");
    let verbs = plan["verbs"].as_array().expect("planned verbs");
    assert_eq!(verbs.len(), 1, "{plan}");
    assert_eq!(verbs[0]["verb"], "create");
    let scripts = script_paths(&verbs[0]["scripts"]);
    assert_eq!(scripts, names.iter().map(|name| format!("{CREATE}/{name}")).collect::<Vec<_>>());
    let context = create(kernel, root, label).await;
    let run = create_receipt(kernel, root, context).await;
    assert_eq!(run["outcome"], "ok", "{run}");
    assert_eq!(run["script_count"], names.len(), "{run}");
    assert_eq!(script_paths(&run["scripts"]), scripts);
    assert!(run["scripts"].as_array().unwrap().iter().all(|script| script["exit_code"] == 0), "{run}");
    let blocks = kernel.get_blocks(context, &BlockQuery::All).await.unwrap();
    assert_eq!(instructions(&blocks).as_slice(), expected);
    let binding = minimal_binding(kernel, server, root, context, &blocks).await;
    (context, blocks, binding)
}

#[test]
fn opt_in_reader_and_overlay_match_create_and_reject_a_duplicate_alias() {
    run_local(|| async {
        let (addr, server) = start_server_with_kernel_handle().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kernel.list_contexts().await.unwrap()).unwrap().context_id;
        let vfs = server.kernel.vfs();
        let shipped_chars = seed_scripts::shipped_characters();
        let shipped_seeds = seed_scripts::seed_files();
        for dir in ["reader", "reader-local"] {
            assert!(!shipped_chars.contains(&dir), "unexpected shipped character {dir}");
            let prefix = format!("/config/rc/{dir}/");
            assert!(!shipped_seeds.iter().any(|(path, _)| path.starts_with(&prefix)), "unexpected seed under {prefix}");
            let path = format!("/config/rc/{dir}");
            assert!(matches!(vfs.getattr(Path::new(&path)).await, Err(VfsError::NotFound(_))), "unexpected default {path}");
            assert!(server.kernel_db.lock().get_character_by_name(dir).unwrap().is_none(), "unexpected default character {dir}");
        }

        // An operator's `ask` key holds `kj rc add` even for a root caller;
        // execute_kj_quiet returns Refused(Pending) without writing anything.
        server.kernel.vfs().write_all(Path::new("/config/kernel/gate.toml"), b"[global]\nask = [\"kj rc add\"]\n").await.unwrap();
        let stance = example("reader", "00-stance.md");
        let gated = kernel.execute_kj_quiet(
            root,
            &["rc", "add", "/config/rc/reader/create/00-stance.md", "--content", &stance].map(String::from),
        ).await;
        let refusal = match gated {
            Err(RpcError::Refused(refusal)) => refusal,
            other => panic!("expected Refused(Pending) for gated rc add, got {other:?}"),
        };
        assert!(refusal.is_pending(), "{refusal:?}");
        assert!(matches!(vfs.getattr(Path::new("/config/rc/reader")).await, Err(VfsError::NotFound(_))));
        let ask_id = refusal.ask_id().expect("pending ask id");
        succeeded(&kj(&kernel, root, &["ledger", "deny", ask_id]).await);

        // Install into the ephemeral server's isolated temporary /config/rc mount.
        vfs.mkdir(Path::new("/config/rc/reader"), 0o755).await.unwrap();
        vfs.mkdir(Path::new(CREATE), 0o755).await.unwrap();
        install_fixture(vfs.as_ref(), "reader", BASE).await;
        if let Some(rc_root) = vfs.resolve_real_path_sync(Path::new(kaijutsu_types::paths::RC_ROOT)) {
            kaijutsu_kernel::authority_seed::write_authority_file_if_absent(
                &rc_root,
                "reader",
                "version = 1\n[native]\ngrants = [\"builtin.turn:done\"]\n",
            ).unwrap();
        }
        succeeded(&kj(&kernel, root, &["character", "create", "reader", "--rc", "reader"]).await);
        let local = example("reader-local", "08-local.md");
        let (existing, existing_blocks, existing_binding) = verify_phase(
            &kernel, &server, root, "reader-before-overlay", &["00-stance.kai", "10-binding.kai"], &[&stance],
        ).await;

        // Installing the loader before its companion fails only that script;
        // the plan still discovers it and 10-binding.kai still runs.
        install_fixture(vfs.as_ref(), "reader-local", &["08-local.kai"]).await;
        let missing_plan = data(&kernel, root, &["rc", "plan", "reader", "create"]).await;
        assert_eq!(script_paths(&missing_plan["verbs"][0]["scripts"]), [
            format!("{CREATE}/00-stance.kai"),
            format!("{CREATE}/08-local.kai"),
            format!("{CREATE}/10-binding.kai"),
        ]);
        let missing_create = kernel.execute_kj_quiet(
            root,
            &context_create_argv("reader-missing-companion", "reader", None),
        ).await.unwrap();
        succeeded(&missing_create);
        let missing_data = missing_create.data.as_ref().expect("create data");
        assert_eq!(missing_data["create_lifecycle"]["outcome"], "failed", "{missing_data}");
        assert_eq!(missing_data["create_lifecycle"]["failed_scripts"], json!([format!("{CREATE}/08-local.kai")]));
        let missing_ctx = context_id_from_create_result(&missing_create).unwrap();
        let missing_run = create_receipt(&kernel, root, missing_ctx).await;
        assert_eq!(missing_run["outcome"], "failed", "{missing_run}");
        assert_eq!(missing_run["script_count"], 3, "{missing_run}");
        let missing_scripts = missing_run["scripts"].as_array().expect("scripts");
        assert_eq!(missing_scripts[0]["exit_code"], 0, "{missing_run}");
        assert_ne!(missing_scripts[1]["exit_code"], 0, "{missing_run}");
        assert_eq!(missing_scripts[2]["exit_code"], 0, "{missing_run}");
        let missing_blocks = kernel.get_blocks(missing_ctx, &BlockQuery::All).await.unwrap();
        assert_eq!(instructions(&missing_blocks).as_slice(), &[stance.as_str()]);
        assert!(missing_blocks.iter().any(|block| {
            block.kind == BlockKind::Error && block.content.contains("08-local")
        }), "expected an Error block naming 08-local");
        minimal_binding(&kernel, &server, root, missing_ctx, &missing_blocks).await;

        install_fixture(vfs.as_ref(), "reader-local", &["08-local.md"]).await;
        let listed = kj(&kernel, root, &["rc", "list", "--dir", "reader"]).await;
        succeeded(&listed);
        let listed_paths = listed.data.expect("rc list data");
        assert_eq!(listed_paths, json!([
            format!("{CREATE}/00-stance.kai"),
            format!("{CREATE}/00-stance.md"),
            format!("{CREATE}/08-local.kai"),
            format!("{CREATE}/08-local.md"),
            format!("{CREATE}/10-binding.kai"),
        ]));
        for md in ["00-stance.md", "08-local.md"] {
            assert!(listed.stdout.contains(&format!("{CREATE}/{md} [no seed] [data]")), "{}", listed.stdout);
        }

        let (new, _, _) = verify_phase(&kernel, &server, root, "reader-after-overlay", &[
            "00-stance.kai", "08-local.kai", "10-binding.kai",
        ], &[&stance, &local]).await;
        for context in [existing, new] {
            assert_eq!(server.kernel_db.lock().context_placement(context).unwrap(), ContextPlacement::Kernel);
        }
        assert_eq!(kernel.get_blocks(existing, &BlockQuery::All).await.unwrap(), existing_blocks);
        assert_eq!(minimal_binding(&kernel, &server, root, existing, &existing_blocks).await, existing_binding);
        let existing_runs = data(&kernel, root, &["ledger", "runs", "--context", &existing.to_hex(), "--verb", "create"]).await;
        assert_eq!(existing_runs.as_array().expect("existing create runs").len(), 1);
        for name in BASE {
            assert_eq!(vfs.read_all(Path::new(&format!("{CREATE}/{name}"))).await.unwrap(), example("reader", name).into_bytes());
        }
        for name in OVERLAY {
            assert_eq!(vfs.read_all(Path::new(&format!("{CREATE}/{name}"))).await.unwrap(), example("reader-local", name).into_bytes());
        }

        // Write the mixed alias directly to model an on-disk collision and verify failure before any script runs.
        let alias = format!("{CREATE}/S08-local.kai");
        let body = example("reader-local", "08-local.kai");
        vfs.write_all(Path::new(&alias), body.as_bytes()).await.unwrap();
        let plan = kj(&kernel, root, &["rc", "plan", "reader", "create"]).await;
        assert_ne!(plan.exit_code, 0);
        assert!(plan.stderr.contains("duplicate script aliases"), "{plan:?}");
        let result = kernel.execute_kj_quiet(root, &context_create_argv("reader-duplicate", "reader", None)).await.unwrap();
        assert_ne!(result.exit_code, 0);
        assert!(result.stderr.contains("duplicate script aliases"), "{result:?}");
        let contexts = kernel.list_contexts().await.unwrap();
        let context = contexts.iter().find(|c| c.label == "reader-duplicate").expect("create committed a context for the diagnostic").id;
        let run = create_receipt(&kernel, root, context).await;
        assert_eq!(run["outcome"], "failed", "{run}");
        assert!(script_paths(&run["scripts"]).is_empty(), "{run}");
        let blocks = kernel.get_blocks(context, &BlockQuery::All).await.unwrap();
        assert!(instructions(&blocks).is_empty());
        assert!(blocks.iter().any(|block| {
            block.kind == BlockKind::Error && block.content.contains("duplicate script aliases")
        }), "expected an Error block naming duplicate script aliases");
        let binding = data(&kernel, root, &["binding", "show", &context.to_hex()]).await;
        // Under universal authority.toml, the binding is realized from
        // rc/reader/authority.toml before rc scripts run; duplicate aliases
        // fail the lifecycle so nothing is loaded.
        assert_eq!(binding["bound"], true, "{binding}");
        assert_eq!(binding["tools"], json!(["builtin.turn:done"]), "{binding}");
        assert_eq!(data(&kernel, root, &["tool", "list", "-c", &context.to_hex(), "--loaded"]).await, json!([]));
        server.kernel.shutdown_runtime_worker().await.unwrap();
    });
}

struct Rehearsal {
    dir: tempfile::TempDir,
    ro_home: PathBuf,
    xdg_data: PathBuf,
    xdg_config: PathBuf,
    xdg_state: PathBuf,
    xdg_cache: PathBuf,
    xdg_runtime: PathBuf,
}

impl Rehearsal {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ro_home = dir.path().join("ro-home");
        let xdg_data = dir.path().join("xdg-data");
        let xdg_config = dir.path().join("xdg-config");
        let xdg_state = dir.path().join("xdg-state");
        let xdg_cache = dir.path().join("xdg-cache");
        let xdg_runtime = dir.path().join("xdg-runtime");
        for path in [&ro_home, &xdg_data, &xdg_config, &xdg_state, &xdg_cache, &xdg_runtime] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::set_permissions(&xdg_runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&ro_home, std::fs::Permissions::from_mode(0o555)).unwrap();
        Self { dir, ro_home, xdg_data, xdg_config, xdg_state, xdg_cache, xdg_runtime }
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kaijutsu-server"));
        cmd.env_clear()
            .current_dir(self.dir.path())
            .args(args)
            .env("HOME", &self.ro_home)
            .env("XDG_DATA_HOME", &self.xdg_data)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("XDG_STATE_HOME", &self.xdg_state)
            .env("XDG_CACHE_HOME", &self.xdg_cache)
            .env("XDG_RUNTIME_DIR", &self.xdg_runtime);
        if let Some(path) = std::env::var_os("PATH") {
            cmd.env("PATH", path);
        }
        cmd.output().expect("run kaijutsu-server")
    }

    fn run_ok(&self, args: &[&str]) -> Output {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr));
        out
    }

    fn run_json(&self, args: &[&str]) -> Value {
        let mut full = vec!["kj", "--json", "--"];
        full.extend_from_slice(args);
        let out = self.run_ok(&full);
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!("invalid JSON from {full:?}: {e}: {}", String::from_utf8_lossy(&out.stdout))
        })
    }
}

impl Drop for Rehearsal {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.ro_home, std::fs::Permissions::from_mode(0o755));
    }
}

#[test]
fn rehearsal_succeeds_without_a_writable_home() {
    let r = Rehearsal::new();
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let pubkey_path = r.dir.path().join("console.pub");
    std::fs::write(&pubkey_path, key.public_key().to_openssh().unwrap()).unwrap();
    r.run_ok(&["init", "--as", "console", "--key", pubkey_path.to_str().unwrap()]);

    let stance = example("reader", "00-stance.md");
    let local = example("reader-local", "08-local.md");
    for name in ["00-stance.md", "00-stance.kai", "10-binding.kai"] {
        let path = format!("{CREATE}/{name}");
        let body = example("reader", name);
        r.run_ok(&["kj", "--", "rc", "add", &path, "--content", &body]);
    }
    r.run_ok(&["kj", "--", "character", "create", "reader", "--rc", "reader"]);
    kaijutsu_kernel::authority_seed::write_authority_file_if_absent(
        &r.xdg_config.join("kaijutsu/config/rc"),
        "reader",
        "version = 1\n[native]\ngrants = [\"builtin.turn:done\"]\n",
    ).unwrap();
    r.run_ok(&["kj", "--", "context", "create", "reader", "--name", "reader-base"]);

    for name in OVERLAY {
        let path = format!("{CREATE}/{name}");
        let body = example("reader-local", name);
        r.run_ok(&["kj", "--", "rc", "add", &path, "--content", &body]);
    }
    let alias_path = format!("{CREATE}/S08-local.kai");
    let alias_body = example("reader-local", "08-local.kai");
    let alias_out = r.run(&["kj", "--", "rc", "add", &alias_path, "--content", &alias_body]);
    assert!(!alias_out.status.success(), "duplicate alias must be refused");
    assert!(
        String::from_utf8_lossy(&alias_out.stderr).contains("08-local.kai' already names this script"),
        "{}",
        String::from_utf8_lossy(&alias_out.stderr)
    );
    assert!(!r.xdg_config.join("kaijutsu/config/rc/reader/create/S08-local.kai").exists());

    r.run_ok(&["kj", "--", "context", "create", "reader", "--name", "reader-custom"]);
    let base_prompt = r.run_json(&["context", "prompt", "reader-base"]);
    assert_eq!(base_prompt["rc_sections"], json!([stance]));
    let custom_prompt = r.run_json(&["context", "prompt", "reader-custom"]);
    assert_eq!(custom_prompt["rc_sections"], json!([stance, local]));
    assert_eq!(r.run_json(&["tool", "list", "-c", "reader-custom", "--loaded"]), json!(["done"]));

    for name in ["08-local.kai", "08-local.md"] {
        let path = format!("{CREATE}/{name}");
        r.run_ok(&["kj", "--", "rc", "rm", &path]);
    }
    let plan = r.run_json(&["rc", "plan", "reader", "create"]);
    assert_eq!(script_paths(&plan["verbs"][0]["scripts"]), [
        format!("{CREATE}/00-stance.kai"),
        format!("{CREATE}/10-binding.kai"),
    ]);
    assert!(std::fs::read_dir(&r.ro_home).unwrap().next().is_none(), "HOME must remain untouched");
}
