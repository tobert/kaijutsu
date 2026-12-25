//! e2e: **a coder reads its project's `AGENTS.md`.** The coder create
//! lifecycle (`S36-house-rules.kai`) writes the nearest `AGENTS.md` at or
//! above the context's cwd, up to the repository root, as a cached system
//! instruction. `docs/prompts.md`, "Project house rules".

use crate::common;

use std::path::Path;

use common::{connect_client, run_local, start_server};
use kaijutsu_client::{choose_parent, context_create_argv, context_id_from_create_result};
use kaijutsu_types::{BlockKind, BlockQuery, BlockSnapshot, Role};

#[test]
fn decide_wire_checks_house_for_work_and_dispatched_help() {
    run_local(|| async {
        use kaijutsu_kernel::mcp::Capability;

        let (addr, server) = common::start_server_with_kernel_handle().await;
        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        let console = choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap().context_id;
        let worker = common::create_context_with_rc_dir(&kj, "decide-worker", "actor").await.unwrap();
        let ask = ["decide", "ask", "--dry-run", "--model", "mock/a", "--question", "Lit?",
            "--state", "Lamp lit", "--option", "on=lit", "--option", "off=dark"].map(String::from);
        let help = ["decide", "ask", "--help"].map(String::from);
        for (ctx, house) in [(console, true), (worker, false)] {
            kj.join_context(ctx, "decide-check").await.unwrap();
            let binding = server.kernel_db.lock().get_context_binding(ctx).unwrap().unwrap();
            assert_eq!(binding.allows(&Capability::House), house);
            let control = kj.execute_kj(ctx, &["context".into(), "current".into()]).await.unwrap();
            assert_eq!(control.exit_code, 0, "{}", control.stderr);
            for args in [&ask[..], &help[..]] {
                let result = kj.execute_kj(ctx, args).await.unwrap();
                if house {
                    assert_eq!(result.exit_code, 0, "{args:?}: {}", result.stderr);
                    if args == &help[..] {
                        assert!(result.stdout.contains("--cell-json") && result.stdout.contains("--dry-run"), "{}", result.stdout);
                    } else {
                        assert_eq!(result.data.unwrap()["provider_traffic"], false);
                    }
                } else {
                    assert_ne!(result.exit_code, 0, "worker ran {args:?}: {}", result.stdout);
                    assert!(result.stderr.contains("house") || result.stderr.contains("not part of this context"), "{}", result.stderr);
                    assert!(result.data.is_none());
                }
            }
            // Quiet help renders the parser without running a handler, even for a worker.
            let usage = kj.execute_kj_quiet(ctx, &help).await.unwrap();
            assert_eq!(usage.exit_code, 0, "{}", usage.stderr);
            assert!(usage.stdout.contains("--cell-json"), "{}", usage.stdout);
            assert!(usage.data.is_none() && usage.command_block_id.is_none());
            let quiet = kj.execute_kj_quiet(ctx, &ask).await.unwrap();
            assert_eq!(quiet.exit_code == 0, house, "{}{}", quiet.stdout, quiet.stderr);
        }
        assert!(server.kernel_db.lock().list_pending_asks().unwrap().is_empty());
    });
}

#[test]
fn decide_wire_scores_the_cells_returned_by_dry_ask() {
    run_local(|| async {
        use serde_json::json;

        let (addr, server) = common::start_server_with_kernel_handle().await;
        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        let ctx = choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap().context_id;
        kj.join_context(ctx, "decide-roundtrip").await.unwrap();
        let suite = json!({
            "version": 1, "models": ["mock/family/lamp"], "options": {"on": "lit", "off": "dark"},
            "variants": [{"id": "base", "question": "Lit?"}, {"id": "alt", "question": "State?"}],
            "cases": [{"id": "lamp", "state": "  Lamp's on.  ", "expected": "on"}]
        });
        let mut observations = Vec::new();
        for (index, variant, choice, p_on) in [("1", "base", "on", 0.875), ("2", "alt", "off", 0.25)] {
            let compare = ["decide", "compare", "--dry-run", "--suite-json", &suite.to_string(), "--cell", index].map(String::from);
            let selected = kj.execute_kj(ctx, &compare).await.unwrap();
            assert_eq!(selected.exit_code, 0, "{}", selected.stderr);
            let request = selected.data.expect("compare --cell returns a request");
            assert_eq!(request["variant_id"], variant);
            assert_eq!(request["case_id"], "lamp");
            assert_eq!(request["state"], suite["cases"][0]["state"]);
            assert!(request.get("expected").is_none());
            let ask = ["decide", "ask", "--dry-run", "--cell-json", &request.to_string()].map(String::from);
            let result = kj.execute_kj(ctx, &ask).await.unwrap();
            assert_eq!(result.exit_code, 0, "{}", result.stderr);
            let plan = result.data.expect("ask returns a logical plan");
            assert_eq!(plan["provider_traffic"], false);
            assert_eq!(plan["provider_model"], "family/lamp");
            let cell = &plan["cell"];
            assert_eq!(cell, &request);
            assert_eq!(cell["digest"], plan["digest"]);
            observations.push(json!({
                "model": cell["model"], "variant_id": cell["variant_id"], "case_id": cell["case_id"], "digest": cell["digest"],
                "answer": {"choice": choice, "probabilities": {"on": p_on, "off": 1.0 - p_on}, "elapsed_ms": 10}
            }));
        }
        let envelope = json!({"version": 1, "suite": suite, "observations": observations});
        let report = ["decide", "report", "--results-json", &envelope.to_string(), "--disagreements"].map(String::from);
        let scored = kj.execute_kj(ctx, &report).await.unwrap();
        assert_eq!(scored.exit_code, 0, "{}", scored.stderr);
        let data = scored.data.expect("structured report");
        assert_eq!(data["provider_traffic"], false);
        assert_eq!(data["coverage"]["answered_cells"], 2);
        assert_eq!(data["agreement"]["disagreed_cases"], 1);
        assert_eq!(data["cases"][0]["case_id"], "lamp");
        assert_eq!(data["by_model"][0]["accuracy"], 0.5);
        assert_eq!(data["by_model"][0]["confusion"]["on"]["off"], 1);
        assert_eq!(data["cost"]["unknown_cost_cells"], 2);
        assert!(data["cost"]["total_cost_usd"].is_null());
        assert!(server.kernel_db.lock().list_pending_asks().unwrap().is_empty());
    });
}

/// Create a coder in `cwd` and return its house-rules block, if the create
/// lifecycle wrote one.
async fn house_rules_block(label: &str, cwd: &Path) -> Option<BlockSnapshot> {
    let addr = start_server().await;
    let client = connect_client(addr).await;
    let (kj, _) = client.bind_kernel().await.unwrap();
    let parent = choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap();
    let performer = common::rc_performer(&kj, "actor").await.unwrap();
    let argv = context_create_argv(label, &performer, Some(cwd.to_str().unwrap()));
    let result = kj.execute_kj_quiet(parent.context_id, &argv).await.unwrap();
    let kohai = context_id_from_create_result(&result).expect("kj context create succeeds");
    kj.get_blocks(kohai, &BlockQuery::All).await.unwrap()
        .into_iter().find(|b| b.content.starts_with("<house_rules "))
}

/// A coder created in a project with an `AGENTS.md` gets the file as a cached
/// system instruction, the way other coding harnesses read it.
#[test]
fn a_coder_reads_the_agents_md_in_its_cwd() {
    run_local(|| async {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("AGENTS.md"), "# Rules\n\nhouse-rule-marker-7f3a: commit small steps.\n").unwrap();
        let block = house_rules_block("house-rules-cwd", cwd.path()).await
            .unwrap_or_else(|| panic!("no house-rules block for a cwd with AGENTS.md"));
        assert_eq!(block.role, Role::System, "house rules are a system block");
        assert_eq!(block.kind, BlockKind::Text, "house rules are an instruction, not a notification");
        assert!(
            block.content.contains("house-rule-marker-7f3a")
                && block.content.contains(&cwd.path().join("AGENTS.md").display().to_string()),
            "the block names the file and holds its text:\n{}", block.content
        );
    });
}

/// From a subdirectory, the nearest `AGENTS.md` up to the repository root
/// applies; one above the repository belongs to another project.
#[test]
fn a_coder_reads_agents_md_up_to_the_repository_root_and_no_further() {
    run_local(|| async {
        let outer = tempfile::tempdir().unwrap();
        std::fs::write(outer.path().join("AGENTS.md"), "outer-marker-c41d\n").unwrap();
        let repo = outer.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let sub = repo.join("crates").join("one");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(
            house_rules_block("house-rules-none-in-repo", &sub).await.is_none(),
            "an AGENTS.md above the repository root must not apply"
        );

        std::fs::write(repo.join("AGENTS.md"), "repo-marker-9be2\n").unwrap();
        let block = house_rules_block("house-rules-repo-root", &sub).await
            .unwrap_or_else(|| panic!("no house-rules block from a subdirectory of a repo with AGENTS.md"));
        assert!(
            block.content.contains("repo-marker-9be2") && !block.content.contains("outer-marker-c41d"),
            "the repository's AGENTS.md applies, not the outer one:\n{}", block.content
        );
    });
}

/// A long `AGENTS.md` is cut at the cap, and the block says so.
#[test]
fn a_long_agents_md_is_cut_and_says_so() {
    run_local(|| async {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("AGENTS.md"), "x".repeat(40_000)).unwrap();
        let block = house_rules_block("house-rules-long", cwd.path()).await
            .unwrap_or_else(|| panic!("no house-rules block for a long AGENTS.md"));
        assert!(block.content.len() < 33_000, "the block is bounded: {} bytes", block.content.len());
        assert!(block.content.contains("[house rules cut at 32000 chars]"), "the cut is visible");
    });
}
