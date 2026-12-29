//! Compare the static create plan with lifecycle receipts and authored blocks over RPC.

use crate::common::{connect_client, create_context_as, rc_performer, run_local, start_server_with_kernel_handle};
use kaijutsu_client::KernelHandle;
use kaijutsu_kernel::vfs::VfsOps;
use kaijutsu_types::{BlockKind, BlockQuery, ContextId, Role};
use serde_json::Value;
use std::path::Path;

const DIR: &str = "plan-parity";
const CREATE: &str = "/config/rc/plan-parity/create";
const LINK_TARGET: &str = "/config/rc/lib/create/plan-parity-link.kai";
const CLIENT_FRAGMENT: &str = "/config/rc/lib/create/plan-parity-taken.kai";
const NATIVE_FRAGMENT: &str = "/config/rc/lib/create/plan-parity-not-taken.kai";
const DYNAMIC: &str = "/config/rc/lib/create/plan-parity-dynamic.kai";

async fn install(vfs: &impl VfsOps) {
    for path in ["/config/rc/plan-parity", CREATE] {
        vfs.mkdir(Path::new(path), 0o755).await.unwrap();
    }
    for (path, body) in [
        ("/config/rc/plan-parity/rc.toml", "[sessions]\nplacement = 'client'\n"),
        ("/config/rc/plan-parity/create/S20-last.kai", "kj block create --role system --kind text --content \"placement:${KJ_PLACEMENT:-native}\"\n"),
        ("/config/rc/plan-parity/create/S20-last.kai.keep", ""),
        ("/config/rc/plan-parity/create/S07-absent.kai.keep", ""),
        ("/config/rc/plan-parity/create/S10-zeta.kai", "kj block create --role system --kind text --content parity-zeta\n"),
        ("/config/rc/plan-parity/create/S10-alpha.md", "parity-companion"),
        ("/config/rc/plan-parity/create/S10-alpha.kai", "kj block create --role system --kind text --content-type text/markdown < /config/rc/plan-parity/create/S10-alpha.md\n"),
        ("/config/rc/plan-parity/create/S100-delegate.kai", &format!("set -e\nif test \"${{KJ_PLACEMENT:-native}}\" = session; then\n  source '{CLIENT_FRAGMENT}'\nelse\n  source '{NATIVE_FRAGMENT}'\nfi\nfragment='{DYNAMIC}'\nsource \"$fragment\"\n")),
        (LINK_TARGET, "kj block create --role system --kind text --content parity-link\n"),
        (CLIENT_FRAGMENT, "kj block create --role system --kind text --content parity-client-branch\n"),
        (NATIVE_FRAGMENT, "kj block create --role system --kind text --content parity-native-branch\n"),
        (DYNAMIC, "kj block create --role system --kind text --content parity-dynamic\n"),
    ] {
        vfs.write_all(Path::new(path), body.as_bytes()).await.unwrap_or_else(|e| panic!("write {path}: {e}"));
    }
}

async fn kj(kernel: &KernelHandle, root: ContextId, args: &[&str]) -> Value {
    let argv: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    let result = kernel.execute_kj_quiet(root, &argv).await.unwrap();
    assert_eq!(result.exit_code, 0, "kj {}: {}\n{}", args.join(" "), result.stderr, result.stdout);
    result.data.unwrap_or_else(|| panic!("kj {} returned no structured data", args.join(" ")))
}

async fn observed_create(kernel: &KernelHandle, root: ContextId, ctx: ContextId) -> (Value, Vec<String>) {
    let runs = kj(kernel, root, &["ledger", "runs", "--context", &ctx.to_hex(), "--verb", "create"]).await;
    let runs = runs.as_array().expect("run ids");
    assert_eq!(runs.len(), 1, "expected one create run: {runs:?}");
    let run = kj(kernel, root, &["ledger", "runs", runs[0].as_str().expect("run id")]).await;
    let blocks = kernel.get_blocks(ctx, &BlockQuery::All).await.unwrap().into_iter()
        .filter(|block| (block.role, block.kind) == (Role::System, BlockKind::Text))
        .map(|block| block.content)
        .collect();
    (run, blocks)
}

fn script_paths(scripts: &[Value]) -> Vec<&str> {
    scripts.iter().map(|script| script["path"].as_str().expect("script path")).collect()
}

#[test]
fn create_plan_matches_native_and_session_create() {
    run_local(|| async {
        let (addr, server) = start_server_with_kernel_handle().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        install(server.kernel.vfs().as_ref()).await;
        let rc_root = server
            .kernel
            .vfs()
            .resolve_real_path_sync(Path::new(kaijutsu_types::paths::RC_ROOT))
            .expect("ephemeral rc host root");
        std::os::unix::fs::symlink(
            "../../lib/create/plan-parity-link.kai",
            rc_root.join("plan-parity/create/S00-link.kai"),
        )
        .unwrap();
        let character = rc_performer(&kernel, DIR).await.unwrap();
        if let Some(rc_root) = server
            .kernel
            .vfs()
            .resolve_real_path_sync(Path::new(kaijutsu_types::paths::RC_ROOT))
        {
            let auth = "version = 1\n[native]\ngrants = [\"builtin.block\", \"facade:shell\"]\n[client]\ngrants = [\"builtin.block\", \"facade:shell\"]\n";
            kaijutsu_kernel::authority_seed::write_authority_file_if_absent(&rc_root, &character, auth).unwrap();
        }
        let contexts = kernel.list_contexts().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &contexts).unwrap().context_id;

        let plan = kj(&kernel, root, &["rc", "plan", &character, "create"]).await;
        assert_eq!(plan["character"], character);
        assert_eq!(plan["rc_dir"], DIR);
        assert_eq!(plan["session_placement"], "client");
        let verbs = plan["verbs"].as_array().expect("planned verbs");
        assert_eq!(verbs.len(), 1);
        assert_eq!(verbs[0]["verb"], "create");
        let scripts = verbs[0]["scripts"].as_array().expect("planned scripts");
        let planned_paths = script_paths(scripts);
        // Lexical, not numeric: S100 sorts before S20. Companion data,
        // keep markers, and sourced fragments are not lifecycle entries.
        assert_eq!(planned_paths, ["S00-link.kai", "S10-alpha.kai", "S10-zeta.kai", "S100-delegate.kai", "S20-last.kai"]
            .map(|name| format!("{CREATE}/{name}")));
        for (index, script) in scripts.iter().enumerate() {
            assert_eq!(script["order"], index + 1);
            assert_eq!(script["parse_failed"], false, "{script}");
        }
        assert_eq!(scripts[0]["resolved_path"], LINK_TARGET);
        let link = &scripts[0]["delegations"][0];
        assert_eq!(link["kind"], "symlink");
        assert_eq!(link["path"], LINK_TARGET);
        assert_eq!(link["shared"], true);
        assert_eq!(link["status"], "ok");

        let delegate = &scripts[3];
        let sources = delegate["delegations"].as_array().expect("delegations");
        assert_eq!(sources.len(), 2, "{delegate}");
        for path in [CLIENT_FRAGMENT, NATIVE_FRAGMENT] {
            let source = sources.iter().find(|source| source["path"] == path).expect("static branch source");
            assert_eq!(source["kind"], "source");
            assert_eq!(source["conditional"], true);
            assert_eq!(source["shared"], true);
            assert_eq!(source["status"], "ok");
        }
        assert_eq!(delegate["dynamic_sources"], 1);
        assert!(!plan.to_string().contains(DYNAMIC), "the plan must not resolve the variable source path");

        let native = create_context_as(&kernel, "parity-native", &character).await.unwrap();
        let attach = kj(&kernel, root, &["session", "attach", "--agent", "claude-code", "--session", "parity-client", "--character", &character]).await;
        assert_eq!(attach["created"], true, "{attach}");
        let session = ContextId::parse(attach["context_id"].as_str().expect("attached context id")).unwrap();
        for (context, placement, branch) in [
            (native, "placement:native", "parity-native-branch"),
            (session, "placement:session", "parity-client-branch"),
        ] {
            let (run, blocks) = observed_create(&kernel, root, context).await;
            assert_eq!(run["performer"], character);
            assert_eq!(run["rc_dir"], DIR);
            assert_eq!(run["outcome"], "ok", "{placement}: {run}");
            let receipts = run["scripts"].as_array().expect("recorded scripts");
            assert_eq!(script_paths(receipts), planned_paths, "{placement}");
            assert!(receipts.iter().all(|script| script["exit_code"] == 0), "{placement}: {receipts:?}");
            // Both runs selected the same programs. The companion data, taken
            // branch, and variable source are visible only in runtime output.
            assert_eq!(blocks, ["parity-link", "parity-companion", "parity-zeta", branch, "parity-dynamic", placement]);
        }
    });
}
