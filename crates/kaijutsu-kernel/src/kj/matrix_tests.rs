use super::matrix::{filter_help, verb_visible_in_help, VERB_MATRIX};
use crate::kj::test_helpers::{argv, character_row, install_rc_script_file, performer_caller, register_context, test_caller, test_dispatcher};
use crate::kj::{KjCaller, KjDispatcher, KjResult};
use crate::mcp::{Capability, ContextToolBinding};
use kaijutsu_types::PrincipalId;

const MODEL_SET: &[&str] = &["backend", "model", "set", "local", "small"];

async fn catalog() -> (KjDispatcher, KjCaller) {
    let d = test_dispatcher().await;
    let ctx = register_context(&d, Some("tuning"), None, PrincipalId::new());
    let caller = performer_caller(&d, ctx);
    let mut binding = ContextToolBinding::new();
    binding.grant(crate::kj::binding::parse_capability("catalog").unwrap());
    {
        let mut db = d.kernel_db().lock();
        db.upsert_context_binding(ctx, &binding).unwrap();
        crate::test_backends::backend(&db, "local", "openai", Some("http://localhost:11434/v1"), None, None, true);
    }
    let seed = [MODEL_SET, &["--context-window", "8192", "--temperature", "1", "--extra", "{}"]].concat();
    ok(&d, &test_caller(), &seed).await;
    (d, caller)
}

async fn ok(d: &KjDispatcher, caller: &KjCaller, cmd: &[&str]) -> String {
    let result = d.dispatch(&argv(cmd), caller).await;
    assert!(result.is_ok(), "{cmd:?}: {result:?}");
    result.message().to_string()
}

async fn denied(d: &KjDispatcher, caller: &KjCaller, cmd: &[&str], reason: &str) {
    let result = d.dispatch(&argv(cmd), caller).await;
    assert!(matches!(&result, KjResult::Err(msg) if msg.contains(reason)), "{cmd:?}: {result:?}");
}

#[test]
fn a_dropped_entry_takes_its_continuation_lines_with_it() {
    let help = "## Commands\n\n```\nledger   list\n         more\nblock    list\nrc       list\n```\n\nRun it.\n";
    let got = filter_help(help, &ContextToolBinding::default());
    assert!(!got.contains("ledger") && !got.contains("more") && !got.contains("rc "), "{got}");
    assert!(got.contains("block    list") && got.contains("Run it."), "{got}");
}

#[test]
fn text_outside_the_command_list_is_kept() {
    let help = "# kj\n\n```\nledger is outside the list\n```\n\n## Commands\n\n```\nledger x\n```\n";
    let got = filter_help(help, &ContextToolBinding::default());
    assert!(got.contains("ledger is outside the list"), "{got}");
    assert!(!got.contains("ledger x"), "{got}");
}

#[test]
fn a_group_left_with_no_entries_is_dropped_with_its_heading() {
    let help = "## Commands\n\n### Work\n\n```\nblock    list\nrc       list\n```\n\n### House\n\n```\nledger   list\n         more\n```\n\n## Next\n\nRun it.\n";
    let got = filter_help(help, &ContextToolBinding::default());
    assert!(got.contains("### Work") && got.contains("block    list"), "{got}");
    assert!(!got.contains("### House") && !got.contains("ledger") && !got.contains("rc "), "{got}");
    assert!(got.contains("## Next\n\nRun it."), "{got}");
    assert_eq!(got.matches("```").count(), 2, "one fence pair remains: {got}");
}

#[tokio::test]
async fn catalog_exposes_only_catalog_verbs_in_help_and_dispatch() {
    let (d, caller) = catalog().await;
    let help = ok(&d, &caller, &["help"]).await;
    let binding = d.kernel_db().lock().get_context_binding(caller.inv.context_id.unwrap()).unwrap().unwrap();
    let house_and_sup = [
        "actor", "alias", "attach", "audio", "backend", "binding", "cc", "character",
        "config", "council", "cp", "db", "decide", "doc", "drive", "embedding", "gate",
        "hook", "interrupt", "ledger", "mcp", "midi", "play", "policy", "preset", "price",
        "rc", "roster", "session", "swap", "system", "transport",
    ];
    for verb in house_and_sup {
        // `transport` (list/work) and `session` (list/show) have Open read leaves.
        let expected = matches!(verb, "price" | "backend" | "character" | "rc" | "config" | "gate" | "transport" | "session");
        assert_eq!(verb_visible_in_help(verb, &binding), expected, "{verb}");
        assert_eq!(help.lines().any(|line| line.split_whitespace().next() == Some(verb)), expected, "{verb}: {help}");
        if !expected {
            denied(&d, &caller, &[verb, "--help"], "not part of this context's work").await;
        }
    }
    for cmd in [
        &["hook", "add"][..], &["mcp", "list"], &["mcp", "restart", "local"], &["binding", "allow", "house"],
        &["db"], &["policy"], &["alias", "list"],
    ] {
        denied(&d, &caller, cmd, "not part of this context's work").await;
    }
    assert!(ok(&d, &test_caller(), &["binding", "allow", "--help"]).await.contains("catalog"));
    assert!(!VERB_MATRIX.is_empty());
}

fn catalog_audit_seat(d: &KjDispatcher, label: &str, cap: Option<Capability>) -> KjCaller {
    let ctx = register_context(d, Some(label), None, PrincipalId::new());
    let caller = performer_caller(d, ctx);
    let mut binding = ContextToolBinding::new();
    binding.grant(Capability::Facade("shell".into()));
    if let Some(cap) = cap {
        binding.grant(cap);
    }
    d.kernel_db().lock().upsert_context_binding(ctx, &binding).unwrap();
    caller
}

#[tokio::test]
async fn catalog_audit_stays_within_the_catalog_grant() {
    let d = test_dispatcher().await;
    let steward = catalog_audit_seat(&d, "tuning", Some(Capability::Catalog));
    let house = catalog_audit_seat(&d, "house", Some(Capability::House));
    let worker = catalog_audit_seat(&d, "worker", None);
    crate::test_backends::backend(&d.kernel_db().lock(), "alpha", "mock", None, None, None, true);
    let advertises_catalog = |help: &str| {
        help.lines().any(|line| line.split_whitespace().next() == Some("catalog"))
    };
    let ctx = steward.inv.context_id.unwrap();
    let before = d.kernel_db().lock().get_context_binding(ctx).unwrap().unwrap().capabilities();
    assert!(before.contains(&Capability::Catalog) && !before.contains(&Capability::House));

    for caller in [&steward, &house] {
        let r = d.dispatch(&argv(&["catalog", "audit"]), caller).await;
        assert!(matches!(r, KjResult::Ok { data: Some(_), .. }), "{r:?}");
        assert!(advertises_catalog(&ok(&d, caller, &["help"]).await));
        assert!(ok(&d, caller, &["catalog", "--help"]).await.contains("audit"));
    }
    assert!(!advertises_catalog(&ok(&d, &worker, &["help"]).await));
    denied(&d, &worker, &["catalog", "--help"], "not part of this context's work").await;
    denied(&d, &worker, &["catalog", "audit"], "not part of this context's work").await;

    for cmd in [
        &["backend", "show", "alpha"][..],
        &["backend", "login", "alpha"],
        &["backend", "set", "alpha", "--kind", "openai"],
        &["character", "model", "show", "ann"],
        &["character", "set", "ann", "--no-pings"],
    ] {
        denied(&d, &steward, cmd, "outside the catalog grant").await;
    }
    denied(&d, &steward, &["binding", "allow", "house"], "not part of this context's work").await;
    let after = d.kernel_db().lock().get_context_binding(ctx).unwrap().unwrap().capabilities();
    assert_eq!(before, after, "inspection does not widen the binding");
}

#[tokio::test]
async fn catalog_audit_json_keeps_exact_models_and_only_safe_metadata() {
    use crate::kernel_db::{BackendModelRow, CharacterModelRow, CharacterSlotRow, ModelTunablesRow, NewModelPrice};
    use crate::runtime::context_shell::{ShellCwd, ShellIdentity, ShellPolicy};
    use crate::runtime::embedded_kaish::EmbeddedKaish;
    use crate::runtime::synthesis::NoopBlockSource;
    use crate::vfs::VfsOps;
    use serde_json::{Value, json};
    use std::sync::Arc;

    const SHARED: &str = "family/Exact-v1";
    const FUTURE_ONLY: &str = "family/exact-v1";
    const UNPINNED: &str = "image/unpinned";
    const PRICE_ONLY: &str = "price/only";
    const GATE_PATH: &str = "/config/kernel/gate.toml";
    const GATE: &str = "[council]\ncontexts = ['review']\ndeadline_ms = 700\n\
        pool = { method = 'loglinear', weights = 'mass' }\n\
        [[council.spec]]\nname = 'shell-gate'\ncase = 'shell'\n\
        [[council.threshold]]\nspec = 'shell-gate'\nallow_at = 0.98\nmass_floor = -0.05\n\
        [rc.actor.council]\nenabled = true\njudge = 'reviewer'\n";

    let d = Arc::new(test_dispatcher().await);
    d.set_self_arc();
    let caller = catalog_audit_seat(&d, "tuning", Some(Capability::Catalog));
    let context = caller.inv.context_id.unwrap();
    let private_label = "private-fixture-context";
    register_context(&d, Some(private_label), None, PrincipalId::new());
    let price_author = PrincipalId::new();
    {
        let db = d.kernel_db().lock();
        let mut alpha = crate::test_backends::backend(
            &db, "alpha", "openai", Some("https://url-user:url-secret@alpha.example.ts.net/v1?token=query-secret"),
            Some("FIXTURE_KEY_ENV"), Some("/work/fixture-key-file"), false,
        );
        alpha.request_timeout_secs = Some(25);
        alpha.idle_timeout_secs = Some(8);
        alpha.max_concurrent = Some(3);
        db.upsert_backend(&alpha).unwrap();
        let beta = crate::test_backends::backend(&db, "beta", "deepseek", None, None, None, false);
        assert_ne!(alpha.backend_id, beta.backend_id);
        for (backend_id, model_id, context_window, max_tokens) in [
            (alpha.backend_id, SHARED, Some(81_920), Some(2048)),
            (beta.backend_id, SHARED, Some(65_536), Some(4096)),
            (alpha.backend_id, FUTURE_ONLY, None, None),
        ] {
            db.set_backend_model(&BackendModelRow {
                backend_id, model_id: model_id.into(), context_window,
                extra: Some(r#"{"credential":"model-extra-secret"}"#.into()),
                tunables: ModelTunablesRow { max_tokens, temperature: Some(0.5), ..Default::default() },
                embedding_profile: None,
            }).unwrap();
        }
        for (provider, model, effective_from, input, output, cache_read) in [
            ("alpha", SHARED, 1, 2_500_000, 7_000_000, None),
            ("beta", SHARED, 1, 0, 0, Some(0)),
            ("alpha", FUTURE_ONLY, i64::MAX, 9_000_000, 11_000_000, None),
            ("alpha", PRICE_ONLY, 1, 60_000, 100_000, None),
            ("removed", PRICE_ONLY, 1, 80_000, 200_000, None),
        ] {
            db.insert_model_price(&NewModelPrice {
                provider: provider.into(), model: model.into(), effective_from,
                input, output, cache_read, cache_write_5m: cache_read, cache_write_1h: cache_read,
                source: "price-source-secret".into(), set_by: Some(price_author),
            }).unwrap();
        }
        let sheet = |name: &str| {
            let principal = PrincipalId::new();
            db.insert_character(&character_row(principal, name)).unwrap();
            principal
        };
        let reader = sheet("reader");
        let alternate = sheet("alternate");
        let reviewer = sheet("reviewer");
        for (principal_id, backend_id, max_tokens, context_cap) in [
            (reader, alpha.backend_id, Some(1024), Some(32_768)),
            (alternate, alpha.backend_id, Some(512), None),
            (reviewer, beta.backend_id, None, None),
        ] {
            db.set_character_model(&CharacterModelRow {
                principal_id, backend_id, model: SHARED.into(), max_tokens, context_cap,
                temperature: None, top_p: None, effort: None, thinking_budget: None,
                thinking_style: None, decide: None, preview_kib: None, verbosity: None,
                reasoning_summary: None, replay_phase: None,
            }).unwrap();
        }
        for (role, model, max_tokens, temperature) in [
            ("distill", SHARED, None, Some(0.25)),
            ("image", UNPINNED, Some(256), None),
        ] {
            db.set_character_slot(&CharacterSlotRow {
                principal_id: alternate, role: role.into(), backend_id: beta.backend_id,
                model: model.into(), max_tokens, temperature, top_p: None, effort: None,
                thinking_budget: None, thinking_style: None,
            }).unwrap();
        }
    }
    install_rc_script_file(&d, GATE_PATH, GATE).await;
    let shell = EmbeddedKaish::for_context(
        &d, "catalog-audit", ShellIdentity {
            requester: caller.inv.principal_id, performer: caller.inv.actor_id,
            reviewer: None, context, session: caller.inv.session_id,
        }, ShellPolicy::ReadOnly, ShellCwd::Context, None, Arc::new(NoopBlockSource),
    ).await.unwrap();
    let db_changes = || d.kernel_db().lock().conn_for_ledger()
        .query_row("SELECT total_changes()", [], |row| row.get::<_, i64>(0)).unwrap();
    let before = db_changes();
    assert!(d.kernel_db().lock().list_pending_asks().unwrap().is_empty());

    // The audit reads stored settings, even with no providers loaded and the registry busy.
    let registry = d.kernel().llm().write().await;
    let command = "kj catalog audit --json";
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), shell.execute_with_options(
        command, kaish_kernel::ExecuteOptions::default(),
    )).await.expect("catalog audit must not wait for the LLM registry").unwrap();
    drop(registry);
    assert!(result.ok(), "{command}: {result:?}");
    let stdout = result.text_out();
    let report: Value = serde_json::from_str(&stdout).expect("catalog audit --json renders structured data");
    for secret in [
        "url-user", "url-secret", "query-secret", "alpha.example.ts.net", "FIXTURE_KEY_ENV",
        "/work/fixture-key-file", "model-extra-secret", "price-source-secret", private_label,
        &price_author.to_hex(),
    ] {
        for output in [stdout.as_ref(), result.err.as_str()] {
            assert!(!output.contains(secret), "catalog audit exposes {secret}");
        }
    }
    assert_eq!(db_changes(), before, "catalog audit must not write SQLite rows");
    assert!(d.kernel_db().lock().list_pending_asks().unwrap().is_empty());
    assert_eq!(d.kernel().vfs().read_all(std::path::Path::new(GATE_PATH)).await.unwrap(), GATE.as_bytes());
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["price_unit"], "micro_usd_per_million_tokens");
    let backend = audit_row(&report["backends"], |r| r["name"] == "alpha");
    assert_eq!(backend["kind"], "openai");
    assert_eq!(backend["request_timeout_secs"], 25);
    assert_eq!(backend["idle_timeout_secs"], 8);
    assert_eq!(backend["max_concurrent"], 3);

    let model = |backend: &str, id: &str| audit_row(&report["models"], |r| r["backend"] == backend && r["model"] == id);
    let paid = model("alpha", SHARED);
    let free = model("beta", SHARED);
    assert_eq!(paid["metadata_status"], "pinned");
    assert_eq!(paid["context_window"], 81_920);
    assert_eq!(free["context_window"], 65_536);
    assert_eq!(paid["tunables"]["max_tokens"], 2048);
    assert_eq!(free["tunables"]["max_tokens"], 4096);
    assert_eq!(paid["price"], json!({"input":2500000,"output":7000000,"cache_read":null,"cache_write_5m":null,"cache_write_1h":null}));
    assert_eq!(free["price"], json!({"input":0,"output":0,"cache_read":0,"cache_write_5m":0,"cache_write_1h":0}));
    let future = model("alpha", FUTURE_ONLY);
    assert_eq!(future["metadata_status"], "pinned");
    assert_eq!(future.get("context_window"), Some(&Value::Null));
    assert_eq!(future.get("price"), Some(&Value::Null));
    let unpinned = model("beta", UNPINNED);
    assert_eq!(unpinned["metadata_status"], "unpinned");
    assert_eq!(unpinned.get("price"), Some(&Value::Null));
    assert_eq!(model("alpha", PRICE_ONLY)["metadata_status"], "unpinned");
    assert_eq!(model("alpha", PRICE_ONLY)["price"]["input"], 60_000);
    assert_eq!(model("removed", PRICE_ONLY)["metadata_status"], "missing_backend");
    assert_eq!(model("removed", PRICE_ONLY)["price"]["input"], 80_000);
    assert_eq!(paid["protected"], false, "the other backend is not the judge");
    assert_eq!(free["protected"], true);
    assert_eq!(report["judging_references"], json!([{"character":"reviewer","role":"council_judge","status":"live"}]));

    let binding = |name: &str, role: &str| {
        let character = audit_row(&report["characters"], |r| r["name"] == name);
        audit_row(&character["bindings"], |r| r["role"] == role)
    };
    let primary = binding("reader", "model");
    assert_eq!(primary["source"], "character_model");
    assert_eq!(primary["explicit_tunables"]["max_tokens"], 1024);
    assert_eq!(primary["inherited_tunables"]["temperature"], 0.5);
    assert_eq!(primary["context_cap"], 32_768);
    assert_eq!(primary["effective_context_window"], 32_768);
    let fallback = binding("reader", "distill");
    assert_eq!(fallback["source"], "model_fallback");
    assert_eq!(fallback["backend"], "alpha");
    assert_eq!(fallback["model"], SHARED);
    assert_eq!(fallback["explicit_tunables"]["max_tokens"], 1024);
    assert_eq!(fallback.get("context_cap"), Some(&Value::Null));
    assert_eq!(fallback["effective_context_window"], 81_920);
    let explicit = binding("alternate", "distill");
    assert_eq!(explicit["source"], "character_slot");
    assert_eq!(explicit["backend"], "beta");
    assert_eq!(explicit["effective_context_window"], 65_536);
    assert_eq!(explicit["explicit_tunables"]["temperature"], 0.25);
    assert_eq!(explicit["inherited_tunables"]["max_tokens"], 4096);
    assert!(explicit["inherited_tunables"]["temperature"].is_null());

    let help = shell.execute_with_options("kj catalog audit --help", kaish_kernel::ExecuteOptions::default()).await.unwrap();
    assert!(help.ok(), "{help:?}");
    let help = help.text_out();
    assert!(help.contains("--model <BACKEND/MODEL>"), "{help}");
    assert!(help.contains("aliases are not expanded") && help.contains("--json"), "{help}");

    let command = "kj catalog audit --model 'alpha/family/Exact-v1' --json";
    let filtered = shell.execute_with_options(command, kaish_kernel::ExecuteOptions::default()).await.unwrap();
    assert!(filtered.ok(), "{command}: {filtered:?}");
    let filtered: Value = serde_json::from_str(&filtered.text_out()).expect("filtered audit renders JSON");
    assert_eq!(filtered["backends"], json!([backend]));
    assert_eq!(filtered["models"], json!([paid]));
    assert_eq!(filtered["judging_references"], json!([]));
    let characters = &filtered["characters"];
    assert_eq!(characters.as_array().unwrap().len(), 2, "only matching characters: {characters}");
    let reader = audit_row(characters, |row| row["name"] == "reader");
    let alternate = audit_row(characters, |row| row["name"] == "alternate");
    assert_eq!(reader["bindings"].as_array().unwrap().len(), 2);
    assert_eq!(audit_row(&reader["bindings"], |row| row["role"] == "model"), primary);
    assert_eq!(audit_row(&reader["bindings"], |row| row["role"] == "distill"), fallback);
    assert_eq!(alternate["bindings"], json!([binding("alternate", "model")]));

    for command in [
        "kj catalog audit --model 'alpha' --json",
        "kj catalog audit --model 'alpha/' --json",
        "kj catalog audit --model 'alpha/family/EXACT-v1' --json",
        "kj catalog audit --model 'unknown/family/Exact-v1' --json",
    ] {
        let refused = shell.execute_with_options(command, kaish_kernel::ExecuteOptions::default()).await.unwrap();
        assert!(!refused.ok(), "must refuse {command}: {refused:?}");
    }
    assert_eq!(db_changes(), before, "filtered audits must not write SQLite rows");
}

#[tokio::test]
async fn catalog_audit_includes_a_model_protected_only_by_a_live_context_slot() {
    use serde_json::{Value, json};

    const LABEL: &str = "private-guardian-context";
    const OLD: &str = "family/Old";
    let d = test_dispatcher().await;
    let caller = catalog_audit_seat(&d, "tuning", Some(Capability::Catalog));
    let guard = PrincipalId::new();
    let context = register_context(&d, Some(LABEL), None, guard);
    {
        let db = d.kernel_db().lock();
        crate::test_backends::backend(&db, "local", "mock", None, None, None, true);
        db.insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("guardian".into()),
            ..character_row(guard, "watch")
        }).unwrap();
        db.seed_test_slots(guard, "local", OLD, &["model"]).unwrap();
        db.write_context_character(context, guard, None, None).unwrap();
        db.seed_test_slots(guard, "local", "family/New", &["model"]).unwrap();
        assert_eq!(db.context_slot(context, "model").unwrap().unwrap().model, OLD);
    }

    for cmd in [
        &["catalog", "audit", "--json"][..],
        &["catalog", "audit", "--model", "local/family/Old", "--json"],
    ] {
        let r = d.dispatch(&argv(cmd), &caller).await;
        let KjResult::Ok { message, data: Some(data), .. } = r else { panic!("{cmd:?}: {r:?}"); };
        for output in [&message, &data.to_string()] {
            assert!(!output.contains(LABEL) && !output.contains(&context.to_hex()) && !output.contains(&context.to_string()),
                "audit exposes the guarding context");
        }
        let old = audit_row(&data["models"], |row| row["backend"] == "local" && row["model"] == OLD);
        assert_eq!(old["protected"], true);
        assert_eq!(old["metadata_status"], "unpinned");
        assert_eq!(old.get("price"), Some(&Value::Null));
        if cmd.contains(&"--model") {
            assert_eq!(data["models"], json!([old]));
            assert_eq!(data["characters"], json!([]), "a context snapshot is not a character binding");
            assert_eq!(data["judging_references"], json!([]));
        }
    }
}

#[tokio::test]
async fn catalog_audit_uses_the_later_price_id_at_the_same_effective_time() {
    use crate::kernel_db::NewModelPrice;

    let d = test_dispatcher().await;
    let caller = catalog_audit_seat(&d, "tuning", Some(Capability::Catalog));
    {
        let db = d.kernel_db().lock();
        crate::test_backends::backend(&db, "local", "mock", None, None, None, true);
        for (effective_from, input) in [(2, 10), (2, 20), (1, 30)] {
            db.insert_model_price(&NewModelPrice {
                provider: "local".into(), model: "family/Small".into(), effective_from, input, output: 0,
                cache_read: None, cache_write_5m: None, cache_write_1h: None, source: String::new(), set_by: None,
            }).unwrap();
        }
    }
    for cmd in [
        &["catalog", "audit", "--json"][..],
        &["catalog", "audit", "--model", "local/family/Small", "--json"],
    ] {
        let r = d.dispatch(&argv(cmd), &caller).await;
        let KjResult::Ok { data: Some(data), .. } = r else { panic!("{cmd:?}: {r:?}"); };
        let model = audit_row(&data["models"], |row| row["backend"] == "local" && row["model"] == "family/Small");
        assert_eq!(model["price"]["input"], 20, "{cmd:?}");
    }
}

fn audit_row(rows: &serde_json::Value, matches: impl Fn(&serde_json::Value) -> bool) -> &serde_json::Value {
    let mut found = rows.as_array().expect("catalog rows are an array").iter().filter(|row| matches(row));
    let row = found.next().unwrap_or_else(|| panic!("missing row in {rows}"));
    assert!(found.next().is_none(), "duplicate row for {row}");
    row
}

#[tokio::test]
async fn catalog_inspects_configuration_and_appends_prices() {
    use crate::vfs::VfsOps;
    let (d, caller) = catalog().await;
    for cmd in [
        &["backend", "list"][..], &["character", "list"], &["character", "show", "ann"],
        &["rc", "list"], &["rc", "show", "/config/rc/actor/create/S00-stance.kai"], &["rc", "plan", "actor", "create", "--dir"],
        &["config", "list"], &["config", "show", "gate.toml"], &["gate", "status"], &["gate", "check"],
        &["price", "set", "local/small", "--input", "1", "--output", "2"],
        &["price", "set-tool", "local", "lookup", "--per-call", "0.01"],
        &["price", "history", "local/small"], &["price", "tool-history", "local", "lookup"],
    ] {
        ok(&d, &caller, cmd).await;
    }
    d.kernel().mount("/work", crate::vfs::MemoryBackend::new()).await;
    let csv = b"provider,model,meter,unit,per,rate,from,source\nlocal,,tool:lookup,usd,1,0.02,,example\n";
    d.kernel().vfs().write_all(std::path::Path::new("/work/prices.csv"), csv).await.unwrap();
    ok(&d, &caller, &["price", "import", "/work/prices.csv", "--dry-run"]).await;
    assert!(ok(&d, &caller, &["price", "list"]).await.contains("$0.01 per call"));
    ok(&d, &caller, &["price", "import", "/work/prices.csv"]).await;
    assert!(ok(&d, &caller, &["price", "list"]).await.contains("$0.02 per call"));
}

#[tokio::test]
async fn catalog_entry_never_lends_house_even_with_config_write() {
    let (d, mut caller) = catalog().await;
    caller.confirmed = true;
    for extra in [false, true] {
        if extra {
            let mut db = d.kernel_db().lock();
            let ctx = caller.inv.context_id.unwrap();
            let mut binding = db.get_context_binding(ctx).unwrap().unwrap();
            binding.grant(Capability::ConfigWrite);
            db.upsert_context_binding(ctx, &binding).unwrap();
        }
        for cmd in [
            &["rc", "add", "/config/rc/actor/create/S98-new.kai", "--content", "true"][..],
            &["rc", "rm", "/config/rc/actor/create/S00-stance.kai"], &["rc", "skip"],
            &["character", "create", "new"], &["character", "set", "ann", "--no-pings"], &["character", "retire", "ann"],
            &["character", "model", "show", "ann"], &["character", "slot", "list", "ann"],
            &["backend", "show", "local"], &["backend", "set", "new", "--kind", "deepseek"], &["backend", "remove", "local"],
            &["backend", "login", "local"], &["backend", "logout", "local"], &["backend", "model", "remove", "local", "small"],
            &["backend", "decide", "local", "small", "--state", "test", "--question", "yes?", "--noul"],
            &["gate", "replay"], &["config", "reset", "gate.toml"],
        ] {
            denied(&d, &caller, cmd, "catalog").await;
        }
    }
}

#[tokio::test]
async fn catalog_updates_only_inert_metadata_on_existing_models() {
    let (d, caller) = catalog().await;
    for flags in [
        &["--extra", "{}"][..], &["--temperature", "0.1"], &["--top-p", "0.7"], &["--embedding-profile", "plain"],
        &["--clear", "extra"], &["--clear", "embedding-profile"], &["--clear", "top-p"], &["--clear", "temperature"],
        &["--effort", "low", "--clear", "temperature"],
    ] {
        denied(&d, &caller, &[MODEL_SET, flags].concat(), "catalog").await;
    }
    denied(&d, &caller, &["backend", "model", "set", "local", "new", "--max-tokens", "16"], "catalog").await;
    let flags = &["--context-window", "16384", "--max-tokens", "2048", "--effort", "high", "--thinking-style", "budget", "--thinking-budget", "512"];
    ok(&d, &caller, &[MODEL_SET, flags].concat()).await;
    assert_eq!(d.kernel().llm().read().await.context_window_for("local", "small"), Some(16384));
    {
        let db = d.kernel_db().lock();
        let rows = db.list_backend_models(db.get_backend_by_name("local").unwrap().unwrap().backend_id).unwrap();
        assert_eq!(rows.len(), 1);
        let t = &rows[0].tunables;
        assert_eq!((t.max_tokens, t.effort.as_deref(), t.thinking_budget, t.thinking_style.as_deref()), (Some(2048), Some("high"), Some(512), Some("budget")));
        assert_eq!((t.temperature, rows[0].extra.as_deref()), (Some(1.0), Some("{}")));
    }
    ok(&d, &caller, &[MODEL_SET, &["--clear", "effort"]].concat()).await;
}

#[tokio::test]
async fn catalog_refuses_guardians_by_rc_context_character_or_gate_file() {
    let (d, caller) = catalog().await;
    let ctx = caller.inv.context_id.unwrap();
    let ward = caller.inv.actor_id;
    let guard = PrincipalId::new();
    let set = [MODEL_SET, &["--context-window", "16384"]].concat();
    {
        let db = d.kernel_db().lock();
        db.insert_character(&character_row(guard, "watch")).unwrap();
        db.seed_test_slots(guard, "local", "small", &["model"]).unwrap();
    }
    for dir in ["guardian", "judge"] {
        d.kernel_db().lock().set_character_rc_dir(guard, Some(dir)).unwrap();
        denied(&d, &caller, &set, "catalog").await;
    }
    {
        let db = d.kernel_db().lock();
        db.set_character_rc_dir(guard, Some("actor")).unwrap();
        db.set_context_guardian(ctx, Some(guard)).unwrap();
    }
    denied(&d, &caller, &set, "catalog").await;
    {
        let db = d.kernel_db().lock();
        db.set_context_guardian(ctx, None).unwrap();
        db.set_character_guardian(ward, Some(guard)).unwrap();
    }
    denied(&d, &caller, &set, "catalog").await;
    d.kernel_db().lock().set_character_guardian(ward, None).unwrap();
    for section in ["guardian", "rc.actor.guardian", "character.ann.guardian", "root.guardian"] {
        install_rc_script_file(&d, "/config/kernel/gate.toml", &format!("[{section}]\ncharacter = 'watch'\n")).await;
        denied(&d, &caller, &set, "catalog").await;
    }
    install_rc_script_file(&d, "/config/kernel/gate.toml", "[").await;
    denied(&d, &caller, &set, "gate.toml").await;
    assert_eq!(d.kernel().llm().read().await.context_window_for("local", "small"), Some(8192));
    install_rc_script_file(&d, "/config/kernel/gate.toml", "").await;
    ok(&d, &caller, &set).await;
}

#[tokio::test]
async fn catalog_refuses_council_judges_even_without_a_guardian_binding() {
    let (d, caller) = catalog().await;
    let judge = PrincipalId::new();
    {
        let db = d.kernel_db().lock();
        db.insert_character(&character_row(judge, "watch")).unwrap();
        db.seed_test_slots(judge, "local", "small", &["model"]).unwrap();
        db.set_character_rc_dir(judge, None).unwrap();
    }
    let path = "/config/kernel/gate.toml";
    let council = "[council]\ncontexts = ['review']\ndeadline_ms = 700\n\
        pool = { method = 'loglinear', weights = 'mass' }\n\
        [[council.spec]]\nname = 'shell-gate'\ncase = 'shell'\n\
        [[council.threshold]]\nspec = 'shell-gate'\nallow_at = 0.98\nmass_floor = -0.05\n";
    let set = [MODEL_SET, &["--context-window", "16384"]].concat();
    install_rc_script_file(&d, path, &council.replace("[council]", "[council]\njudge = 'watch'")).await;
    denied(&d, &caller, &set, "gate.toml").await;
    for layer in ["rc.actor", "root", "character.ann"] {
        install_rc_script_file(&d, path, &format!("{council}[{layer}.council]\nenabled = true\njudge = 'watch'\n")).await;
        denied(&d, &caller, &set, "catalog").await;
    }
    assert_eq!(d.kernel().llm().read().await.context_window_for("local", "small"), Some(8192));
    install_rc_script_file(&d, path, council).await;
    ok(&d, &caller, &set).await;
}

// ---------------------------------------------------------------------------
// Negative tests for authority refusals.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn subagent_own_session_requires_same_live_client_ctx_and_performer() {
    use crate::kj::test_helpers::{register_root_context, test_reviewer_principal};

    let d = test_dispatcher().await;
    let owner = test_reviewer_principal();
    let owner_console = register_root_context(&d);
    {
        let db = d.kernel_db().lock();
        db.assign_stand_in_character(owner_console, owner).unwrap();
        db.set_character_root_ctx(owner, Some(owner_console)).unwrap();
    }

    let claude_a = PrincipalId::new();
    let other_char = PrincipalId::new();
    {
        let db = d.kernel_db().lock();
        db.insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("claude".into()),
            ..character_row(claude_a, "claude-a")
        })
        .unwrap();
        db.insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("actor".into()),
            ..character_row(other_char, "other-char")
        })
        .unwrap();
    }

    // Kernel-placed context bound to a session: MUST NOT pass SubagentOwnSession.
    let kernel_ctx = register_context(&d, Some("kern-sess"), Some(owner_console), claude_a);
    d.kernel_db().lock().upsert_context_binding(kernel_ctx, &ContextToolBinding::new()).unwrap();
    d.kernel_db()
        .lock()
        .upsert_agent_session(&crate::kernel_db::AgentSessionRow {
            agent: "claude-code".into(),
            session_id: "sess-kern".into(),
            subagent_id: "".into(),
            subagent_type: None,
            context_id: kernel_ctx,
            created_at: kaijutsu_types::now_millis() as i64,
        })
        .unwrap();
    let kernel_caller = performer_caller(&d, kernel_ctx);
    let r_kern = d
        .dispatch(
            &argv(&["session", "attach", "--agent", "claude-code", "--session", "sess-kern", "--subagent", "sub-k"]),
            &kernel_caller,
        )
        .await;
    assert!(!r_kern.is_ok(), "kernel-placed context must not use SubagentOwnSession: {r_kern:?}");

    // Client-placed context A and B both performed by `claude_a`.
    let client_a = register_context(&d, Some("cli-a"), Some(owner_console), claude_a);
    let client_b = register_context(&d, Some("cli-b"), Some(owner_console), claude_a);
    {
        let mut db = d.kernel_db().lock();
        db.write_context_character_client(client_a, claude_a, Some(owner_console)).unwrap();
        db.write_context_character_client(client_b, claude_a, Some(owner_console)).unwrap();
        db.upsert_context_binding(client_a, &ContextToolBinding::new()).unwrap();
        db.upsert_context_binding(client_b, &ContextToolBinding::new()).unwrap();
        db.upsert_agent_session(&crate::kernel_db::AgentSessionRow {
            agent: "claude-code".into(),
            session_id: "sess-a".into(),
            subagent_id: "".into(),
            subagent_type: None,
            context_id: client_a,
            created_at: kaijutsu_types::now_millis() as i64,
        })
        .unwrap();
        db.upsert_agent_session(&crate::kernel_db::AgentSessionRow {
            agent: "claude-code".into(),
            session_id: "sess-b".into(),
            subagent_id: "".into(),
            subagent_type: None,
            context_id: client_b,
            created_at: kaijutsu_types::now_millis() as i64,
        })
        .unwrap();
    }
    let caller_a = performer_caller(&d, client_a);

    // Hijacking another session (`sess-b`) from `client_a` MUST be refused.
    let r_hijack = d
        .dispatch(
            &argv(&["session", "attach", "--agent", "claude-code", "--session", "sess-b", "--subagent", "sub-hijack"]),
            &caller_a,
        )
        .await;
    assert!(!r_hijack.is_ok(), "caller in client_a must not hijack sess-b: {r_hijack:?}");

    // Cross-character escalation (`--character other-char`) MUST be refused.
    let r_char = d
        .dispatch(
            &argv(&[
                "session", "attach", "--agent", "claude-code", "--session", "sess-a",
                "--subagent", "sub-esc", "--character", "other-char",
            ]),
            &caller_a,
        )
        .await;
    assert!(!r_char.is_ok(), "cross-character --character must be refused: {r_char:?}");

    // Own live client-placed session with matching `--character` succeeds.
    ok(
        &d,
        &caller_a,
        &[
            "session", "attach", "--agent", "claude-code", "--session", "sess-a",
            "--subagent", "sub-ok", "--character", "claude-a",
        ],
    )
    .await;
}

#[tokio::test]
async fn session_show_returns_uniform_error_for_hidden_and_missing_targets() {
    use crate::kj::test_helpers::{register_root_context, test_reviewer_principal};

    let d = test_dispatcher().await;
    let owner = test_reviewer_principal();
    let owner_console = register_root_context(&d);
    {
        let db = d.kernel_db().lock();
        db.assign_stand_in_character(owner_console, owner).unwrap();
        db.set_character_root_ctx(owner, Some(owner_console)).unwrap();
    }
    let agent_a = PrincipalId::new();
    let agent_b = PrincipalId::new();
    let ctx_a = register_context(&d, Some("agent-a-ctx"), Some(owner_console), agent_a);
    let priv_ctx = register_context(&d, Some("private-secret"), Some(owner_console), agent_a);
    let iso_ctx = register_context(&d, Some("isolated-vault"), Some(owner_console), agent_b);
    let other_ctx = register_context(&d, Some("other-tenant"), Some(owner_console), agent_b);
    let unbound_ctx = register_context(&d, Some("unbound-ctx"), Some(owner_console), agent_a);
    {
        let mut db = d.kernel_db().lock();
        db.upsert_context_binding(ctx_a, &ContextToolBinding::new()).unwrap();
        for (sid, ctx) in [
            ("sess-priv", priv_ctx),
            ("sess-iso", iso_ctx),
            ("sess-other", other_ctx),
        ] {
            db.upsert_agent_session(&crate::kernel_db::AgentSessionRow {
                agent: "claude-code".into(),
                session_id: sid.into(),
                subagent_id: "".into(),
                subagent_type: None,
                context_id: ctx,
                created_at: kaijutsu_types::now_millis() as i64,
            })
            .unwrap();
        }
    }
    let caller_a = performer_caller(&d, ctx_a);

    let priv_hex = priv_ctx.to_hex();
    let iso_hex = iso_ctx.to_hex();
    let other_hex = other_ctx.to_hex();
    let unbound_hex = unbound_ctx.to_hex();
    for target in [
        "nonexistent-xyz",
        "private-secret",
        priv_hex.as_str(),
        "isolated-vault",
        iso_hex.as_str(),
        "other-tenant",
        other_hex.as_str(),
        "unbound-ctx",
        unbound_hex.as_str(),
        "claude-code/sess-priv",
        "claude-code/sess-iso",
        "claude-code/sess-other",
    ] {
        let res = d.dispatch(&argv(&["session", "show", target]), &caller_a).await;
        assert_eq!(
            res.message(),
            format!("kj session show: no binding for '{target}'"),
            "non-uniform refusal for target {target:?}: {res:?}"
        );
    }
}

#[tokio::test]
async fn db_fault_fails_closed_in_session_and_context_list() {
    use crate::kj::test_helpers::{register_root_context, test_reviewer_principal};

    let d = test_dispatcher().await;
    let owner = test_reviewer_principal();
    let root = register_root_context(&d);
    {
        let db = d.kernel_db().lock();
        db.assign_stand_in_character(root, owner).unwrap();
        db.set_character_root_ctx(owner, Some(root)).unwrap();
    }
    let actor = PrincipalId::new();
    let cyc_a = register_context(&d, Some("isolated-cyc-a"), Some(root), actor);
    let cyc_b = register_context(&d, Some("cyc-b"), Some(cyc_a), actor);
    let viewer = register_context(&d, Some("viewer"), Some(root), actor);
    {
        let mut db = d.kernel_db().lock();
        db.upsert_context_binding(viewer, &ContextToolBinding::new()).unwrap();
        // Attach `viewer` under `root` so `session_own_scope` has `owner = Some(owner)`.
        db.conn_for_ledger()
            .execute(
                "UPDATE contexts SET senpai_ctx = ?1 WHERE context_id = ?2",
                rusqlite::params![root.as_bytes(), viewer.as_bytes()],
            )
            .unwrap();
        db.upsert_agent_session(&crate::kernel_db::AgentSessionRow {
            agent: "claude-code".into(),
            session_id: "sess-cyc".into(),
            subagent_id: "".into(),
            subagent_type: None,
            context_id: cyc_a,
            created_at: kaijutsu_types::now_millis() as i64,
        })
        .unwrap();
        // Inject a genuine corrupt supervisor cycle (`cyc_a <-> cyc_b`) so
        // `live_lineage_root` and `isolated_context_owner` return `Err(Corrupt)`.
        db.conn_for_ledger()
            .execute(
                "UPDATE contexts SET senpai_ctx = ?1 WHERE context_id = ?2",
                rusqlite::params![cyc_b.as_bytes(), cyc_a.as_bytes()],
            )
            .unwrap();
        db.conn_for_ledger()
            .execute(
                "UPDATE contexts SET senpai_ctx = ?1 WHERE context_id = ?2",
                rusqlite::params![cyc_a.as_bytes(), cyc_b.as_bytes()],
            )
            .unwrap();
    }
    let viewer_caller = performer_caller(&d, viewer);
    d.kernel_db()
        .lock()
        .conn_for_ledger()
        .execute(
            "UPDATE contexts SET performer = ?1 WHERE context_id = ?2",
            rusqlite::params![viewer_caller.inv.actor_id.as_bytes(), cyc_a.as_bytes()],
        )
        .unwrap();

    // `session list` must fail closed rather than silently swallowing the cycle.
    let s_list = d.dispatch(&argv(&["session", "list"]), &viewer_caller).await;
    assert!(!s_list.is_ok(), "session list must fail closed on DB cycle fault: {s_list:?}");

    // `session show` must fail closed too.
    let s_show = d.dispatch(&argv(&["session", "show", "sess-cyc"]), &viewer_caller).await;
    assert!(!s_show.is_ok(), "session show must fail closed on DB cycle fault: {s_show:?}");

    // `context list` must fail closed on `isolated_context_owner` cycle fault.
    let c_list = d.dispatch(&argv(&["context", "list"]), &viewer_caller).await;
    assert!(!c_list.is_ok(), "context list must fail closed on DB cycle fault: {c_list:?}");
}

#[tokio::test]
async fn live_root_with_non_user_key_cannot_bypass_gates_or_session_scope() {
    use crate::kj::test_helpers::{register_root_context, test_reviewer_principal};

    let d = test_dispatcher().await;
    let ann = test_reviewer_principal();
    let console = register_root_context(&d);
    let other_agent = PrincipalId::new();
    let other_ctx = register_context(&d, Some("other-seat"), Some(console), other_agent);
    {
        let mut db = d.kernel_db().lock();
        db.assign_stand_in_character(console, ann).unwrap();
        db.set_character_root_ctx(ann, Some(console)).unwrap();
        db.upsert_context_binding(console, &ContextToolBinding::new()).unwrap();
        db.upsert_agent_session(&crate::kernel_db::AgentSessionRow {
            agent: "claude-code".into(),
            session_id: "other-sess".into(),
            subagent_id: "".into(),
            subagent_type: None,
            context_id: other_ctx,
            created_at: kaijutsu_types::now_millis() as i64,
        })
        .unwrap();
    }

    // Root principal `ann`, but connection holds a non-user key (`false`).
    let session = kaijutsu_types::SessionId::new();
    d.kernel().register_session_user_key(session, std::sync::Arc::new(|| false));
    let bridge_on_console = KjCaller::new(
        crate::invocation::Invocation::new(ann, Some(console), session).with_actor(ann, Some(ann)),
    );
    let bridge_on_other = KjCaller::new(
        crate::invocation::Invocation::new(ann, Some(other_ctx), session).with_actor(ann, Some(ann)),
    );

    // 1. Ring 1 OwnContext bypass refused on another's context.
    let stage = d.dispatch(&argv(&["stage", "exclude", "deadbeef#1"]), &bridge_on_other).await;
    assert!(!stage.is_ok() && stage.message().contains("not one this caller performs or owns"), "{stage:?}");

    // 2. Ring 2 `verb_restrictions` bypass refused on console with empty binding.
    let hooks = d.dispatch(&argv(&["hook", "list"]), &bridge_on_console).await;
    assert!(!hooks.is_ok() && hooks.message().contains("not part of this context's work"), "{hooks:?}");

    // 3. `session_own_scope` bypass refused: bridge key on root principal does
    // not see another performer's session binding.
    let listed = d.dispatch(&argv(&["session", "list"]), &bridge_on_console).await;
    assert!(listed.is_ok(), "{listed:?}");
    assert_eq!(listed.message(), "no sessions", "non-user key claimed root session scope: {listed:?}");
}

#[tokio::test]
async fn supervise_and_house_session_scopes_exclude_private_and_isolated() {
    use crate::kj::test_helpers::{register_root_context, test_reviewer_principal};

    let d = test_dispatcher().await;
    let owner = test_reviewer_principal();
    let root = register_root_context(&d);
    let other_root_p = PrincipalId::new();
    let other_root = register_context(&d, Some("other-root"), None, other_root_p);
    let sup_actor = PrincipalId::new();
    let house_actor = PrincipalId::new();
    let child_actor = PrincipalId::new();
    {
        let db = d.kernel_db().lock();
        db.assign_stand_in_character(root, owner).unwrap();
        db.set_character_root_ctx(owner, Some(root)).unwrap();
        db.insert_character(&crate::kernel_db::CharacterRow {
            root: true,
            ..character_row(other_root_p, "other-owner")
        })
        .unwrap();
        db.conn_for_ledger()
            .execute(
                "UPDATE contexts SET performer = ?1, senpai_ctx = NULL WHERE context_id = ?2",
                rusqlite::params![other_root_p.as_bytes(), other_root.as_bytes()],
            )
            .unwrap();
        db.set_character_root_ctx(other_root_p, Some(other_root)).unwrap();
        for (p, name) in [(sup_actor, "h5-sup"), (house_actor, "h5-house"), (child_actor, "h5-child")] {
            db.insert_character(&character_row(p, name)).unwrap();
        }
    }

    let make_ctx = |label: &str, sup: kaijutsu_types::ContextId, perf: PrincipalId| {
        let id = register_context(&d, Some(label), Some(sup), perf);
        d.kernel_db()
            .lock()
            .conn_for_ledger()
            .execute(
                "UPDATE contexts SET senpai_ctx = ?1, performer = ?2 WHERE context_id = ?3",
                rusqlite::params![sup.as_bytes(), perf.as_bytes(), id.as_bytes()],
            )
            .unwrap();
        id
    };

    let sup_ctx = make_ctx("sup-seat", root, sup_actor);
    let house_ctx = make_ctx("house-seat", root, house_actor);
    let child_pub = make_ctx("child-pub", sup_ctx, child_actor);
    let child_priv = make_ctx("private-child", sup_ctx, child_actor);
    let child_iso = make_ctx("isolated-child", sup_ctx, child_actor);
    let sibling_pub = make_ctx("sibling-pub", root, child_actor);
    let foreign_pub = make_ctx("foreign-pub", other_root, child_actor);
    {
        let mut db = d.kernel_db().lock();
        let mut sup_b = ContextToolBinding::new();
        sup_b.grant(Capability::Supervise);
        db.upsert_context_binding(sup_ctx, &sup_b).unwrap();

        let mut house_b = ContextToolBinding::new();
        house_b.grant(Capability::House);
        db.upsert_context_binding(house_ctx, &house_b).unwrap();

        for (sid, ctx) in [
            ("s-child-pub", child_pub),
            ("s-child-priv", child_priv),
            ("s-child-iso", child_iso),
            ("s-sibling-pub", sibling_pub),
            ("s-foreign-pub", foreign_pub),
        ] {
            db.upsert_agent_session(&crate::kernel_db::AgentSessionRow {
                agent: "claude-code".into(),
                session_id: sid.into(),
                subagent_id: "".into(),
                subagent_type: None,
                context_id: ctx,
                created_at: kaijutsu_types::now_millis() as i64,
            })
            .unwrap();
        }
    }

    // Supervise sees governed non-isolated/non-private `child-pub` only.
    let sup_caller = performer_caller(&d, sup_ctx);
    let sup_list = ok(&d, &sup_caller, &["session", "list"]).await;
    assert!(sup_list.contains("s-child-pub"), "Supervise should see governed child: {sup_list}");
    for hidden in ["s-child-priv", "s-child-iso", "s-sibling-pub", "s-foreign-pub"] {
        assert!(!sup_list.contains(hidden), "Supervise must not see {hidden}: {sup_list}");
    }

    // House sees non-isolated/non-private within `live_lineage_root` (`child-pub` + `sibling-pub`),
    // NOT `private-*`, NOT `isolated-*`, and NOT `foreign-pub` under another root.
    let house_caller = performer_caller(&d, house_ctx);
    let house_list = ok(&d, &house_caller, &["session", "list"]).await;
    assert!(house_list.contains("s-child-pub") && house_list.contains("s-sibling-pub"), "{house_list}");
    for hidden in ["s-child-priv", "s-child-iso", "s-foreign-pub"] {
        assert!(!house_list.contains(hidden), "House must not see {hidden}: {house_list}");
    }
}

#[tokio::test]
async fn workspace_reads_are_open_and_writes_require_operator_not_house() {
    let d = test_dispatcher().await;
    let plain_ctx = register_context(&d, Some("plain-ws"), None, PrincipalId::new());
    let house_ctx = register_context(&d, Some("house-ws"), None, PrincipalId::new());
    let op_ctx = register_context(&d, Some("op-ws"), None, PrincipalId::new());
    {
        let mut db = d.kernel_db().lock();
        db.upsert_context_binding(plain_ctx, &ContextToolBinding::new()).unwrap();
        let mut hb = ContextToolBinding::new();
        hb.grant(Capability::House);
        db.upsert_context_binding(house_ctx, &hb).unwrap();
        let mut ob = ContextToolBinding::new();
        ob.grant(Capability::Operator);
        db.upsert_context_binding(op_ctx, &ob).unwrap();
    }
    let plain = performer_caller(&d, plain_ctx);
    let house = performer_caller(&d, house_ctx);
    let mut op = performer_caller(&d, op_ctx);
    op.confirmed = true;

    // Operator alone (without House) creates/adds/binds/removes workspaces.
    ok(&d, &op, &["workspace", "create", "w-open"]).await;
    ok(&d, &op, &["workspace", "add", "w-open", "/work/src"]).await;
    ok(&d, &op, &["workspace", "bind", "w-open"]).await;

    // Empty binding reads list/show openly.
    assert!(ok(&d, &plain, &["workspace", "list"]).await.contains("w-open"));
    assert!(ok(&d, &plain, &["workspace", "show", "w-open"]).await.contains("/work/src"));

    // House without Operator is refused every workspace mutation.
    for cmd in [
        &["workspace", "create", "w-nope"][..],
        &["workspace", "add", "w-open", "/work/more"],
        &["workspace", "bind", "w-open"],
        &["workspace", "remove", "w-open"],
    ] {
        denied(&d, &house, cmd, "'operator' capability").await;
    }

    ok(&d, &op, &["workspace", "remove", "w-open"]).await;
}

#[tokio::test]
async fn cas_put_context_set_drive_and_interrupt_match_matrix_and_handlers() {
    use crate::kj::test_helpers::register_root_context;

    let d = test_dispatcher().await;
    let root = register_root_context(&d);
    let house_p = PrincipalId::new();
    let sup_p = PrincipalId::new();
    let child_p = PrincipalId::new();
    let other_p = PrincipalId::new();
    {
        let db = d.kernel_db().lock();
        for (p, name) in [(house_p, "h7-house-p"), (sup_p, "h7-sup-p"), (child_p, "h7-child-p"), (other_p, "h7-other-p")] {
            db.insert_character(&character_row(p, name)).unwrap();
        }
    }
    let make_ctx = |label: &str, sup: kaijutsu_types::ContextId, perf: PrincipalId| {
        let id = register_context(&d, Some(label), Some(sup), perf);
        d.kernel_db()
            .lock()
            .conn_for_ledger()
            .execute(
                "UPDATE contexts SET senpai_ctx = ?1, performer = ?2 WHERE context_id = ?3",
                rusqlite::params![sup.as_bytes(), perf.as_bytes(), id.as_bytes()],
            )
            .unwrap();
        id
    };
    let house_ctx = make_ctx("h7-house", root, house_p);
    let sup_ctx = make_ctx("h7-sup", root, sup_p);
    let child_ctx = make_ctx("h7-child", sup_ctx, child_p);
    let unrelated_ctx = make_ctx("h7-other", root, other_p);
    {
        let mut db = d.kernel_db().lock();
        let mut hb = ContextToolBinding::new();
        hb.grant(Capability::House);
        db.upsert_context_binding(house_ctx, &hb).unwrap();

        let mut sb = ContextToolBinding::new();
        sb.grant(Capability::Supervise);
        db.upsert_context_binding(sup_ctx, &sb).unwrap();
    }
    let house = performer_caller(&d, house_ctx);
    let sup = performer_caller(&d, sup_ctx);

    // 1. `cas put` requires Operator (refused for House alone).
    denied(&d, &house, &["cas", "put", "/work/missing.bin"], "'operator' capability").await;

    // 2. `context set`: House admitted; Supervise admitted on governed child, refused on self & unrelated.
    ok(&d, &house, &["context", "set", "h7-house", "--env", "K=1"]).await;
    ok(&d, &sup, &["context", "set", "h7-child", "--env", "K=2"]).await;
    let sup_self_set = d.dispatch(&argv(&["context", "set", ".", "--env", "K=3"]), &sup).await;
    assert!(!sup_self_set.is_ok(), "Supervise without House/Operator must not `context set` itself: {sup_self_set:?}");
    let sup_other_set = d.dispatch(&argv(&["context", "set", "h7-other", "--env", "K=4"]), &sup).await;
    assert!(!sup_other_set.is_ok(), "Supervise must not `context set` unrelated context: {sup_other_set:?}");

    // 3. `interrupt` & `drive`: Supervise alone reaches direct governed actor, NOT self or unrelated; House reaches neither.
    let _lease_child = d.kernel().turns().begin(child_ctx);
    let _lease_other = d.kernel().turns().begin(unrelated_ctx);
    let _lease_sup = d.kernel().turns().begin(sup_ctx);

    ok(&d, &sup, &["interrupt", "h7-child"]).await;
    assert!(!d.dispatch(&argv(&["interrupt", "h7-sup"]), &sup).await.is_ok(), "Supervise alone must not interrupt self");
    assert!(!d.dispatch(&argv(&["interrupt", "h7-other"]), &sup).await.is_ok(), "Supervise alone must not interrupt unrelated");
    assert!(!d.dispatch(&argv(&["interrupt", "h7-child"]), &house).await.is_ok(), "House alone must not interrupt");

    // `drive` with Supervise alone: self & unrelated refused for missing drive; direct actor passes cap/scope gate.
    let sup_drive_self = d.dispatch(&argv(&["drive", "."]), &sup).await;
    assert!(!sup_drive_self.is_ok() && sup_drive_self.message().contains("drive"), "{sup_drive_self:?}");
    let sup_drive_other = d.dispatch(&argv(&["drive", "h7-other"]), &sup).await;
    assert!(!sup_drive_other.is_ok() && sup_drive_other.message().contains("drive"), "{sup_drive_other:?}");
    let sup_drive_child = d.dispatch(&argv(&["drive", "h7-child"]), &sup).await;
    // Direct actor passes both Ring 2 and `require_direct_actor_for_supervise`, reaching block-anchor check.
    assert!(
        !sup_drive_child.message().contains("lacks the 'drive'") && !sup_drive_child.message().contains("missing required capability"),
        "Supervise alone should pass drive cap/scope on direct actor: {sup_drive_child:?}"
    );
}

#[tokio::test]
async fn catalog_context_slots_person_direct_system_and_errors() {
    let (d, caller) = catalog().await;

    // Medium 8: `--clear context-window` rejected under CatalogInertOnly.
    denied(&d, &caller, &[MODEL_SET, &["--clear", "context-window"]].concat(), "catalog").await;

    // Low 13: model-row detail suffix appears ONLY on `backend model set`, not other catalog refusals.
    let other_refusal = d.dispatch(&argv(&["backend", "show", "local"]), &caller).await;
    assert!(!other_refusal.is_ok() && !other_refusal.message().contains("inert flags only"), "{other_refusal:?}");
    let model_refusal = d.dispatch(&argv(&[MODEL_SET, &["--temperature", "0.5"]].concat()), &caller).await;
    assert!(!model_refusal.is_ok() && model_refusal.message().contains("inert flags only"), "{model_refusal:?}");

    // Medium 10: a live guardian context holding `(local, small)` in `context_slots`
    // blocks `CatalogInertOnly` even when the guardian character's current
    // `character_models` row points elsewhere.
    let guard = PrincipalId::new();
    let guard_ctx = register_context(&d, Some("live-guard-ctx"), None, guard);
    {
        let db = d.kernel_db().lock();
        db.insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("guardian".into()),
            ..character_row(guard, "slot-guard")
        })
        .unwrap();
        db.seed_test_slots(guard, "local", "small", &["model"]).unwrap();
        // Copy slot into live `context_slots`, then repoint `character_models` away.
        db.write_context_character(guard_ctx, guard, None, None).unwrap();
        db.seed_test_slots(guard, "local", "other-model", &["model"]).unwrap();
    }
    denied(&d, &caller, &[MODEL_SET, &["--max-tokens", "1024"]].concat(), "catalog").await;

    // Medium 11: `PersonDirect` fails closed when `caller.privileged == true`
    // without live `OwnerUserKey`.
    let priv_non_owner = test_caller();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("nope.db");
    let backup_refused = d
        .dispatch(&argv(&["db", "backup", out.to_str().unwrap()]), &priv_non_owner)
        .await;
    assert!(!backup_refused.is_ok() && backup_refused.message().contains("live person"), "{backup_refused:?}");
    assert!(!out.exists());
    let refresh_refused = d.dispatch(&argv(&["binding", "refresh"]), &priv_non_owner).await;
    assert!(!refresh_refused.is_ok() && refresh_refused.message().contains("live person"), "{refresh_refused:?}");

    // Low 14: `system quiesce` and `system resume` require `House + System`,
    // whereas `system status` and `system ps` need only `System`.
    let sys_ctx = register_context(&d, Some("sys-only"), None, PrincipalId::new());
    {
        let mut b = ContextToolBinding::new();
        b.grant(Capability::System);
        d.kernel_db().lock().upsert_context_binding(sys_ctx, &b).unwrap();
    }
    let sys_caller = performer_caller(&d, sys_ctx);
    ok(&d, &sys_caller, &["system", "status"]).await;
    ok(&d, &sys_caller, &["system", "ps"]).await;
    denied(&d, &sys_caller, &["system", "quiesce"], "'house' capability").await;
    denied(&d, &sys_caller, &["system", "resume"], "'house' capability").await;
}

#[tokio::test]
async fn enrolled_or_own_preserves_db_fault_message() {
    let d = test_dispatcher().await;
    let ctx = register_context(&d, Some("fault-ctx"), None, PrincipalId::new());
    let caller = performer_caller(&d, ctx);
    {
        let db = d.kernel_db().lock();
        db.conn_for_ledger()
            .execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE characters;")
            .unwrap();
    }
    let res = d.dispatch(&argv(&["session", "list"]), &caller).await;
    assert!(!res.is_ok(), "{res:?}");
    assert!(
        res.message().contains("authorization unavailable"),
        "EnrolledOrOwn masked DB fault as ordinary denial: {}",
        res.message()
    );
}

// ---------------------------------------------------------------------------
// Lineage scope, person-direct and target-check regression tests.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn context_set_env_and_cwd_refuse_foreign_lineage_for_house_and_operator() {
    use crate::kj::test_helpers::{register_root_context, test_reviewer_principal};

    let d = test_dispatcher().await;
    let owner_a = test_reviewer_principal();
    let root_a = register_root_context(&d);
    let owner_b = PrincipalId::new();
    let root_b = register_context(&d, Some("g3-root-b"), None, owner_b);
    let house_op_p = PrincipalId::new();
    let foreign_p = PrincipalId::new();
    {
        let db = d.kernel_db().lock();
        db.assign_stand_in_character(root_a, owner_a).unwrap();
        db.set_character_root_ctx(owner_a, Some(root_a)).unwrap();
        db.insert_character(&crate::kernel_db::CharacterRow {
            root: true,
            ..character_row(owner_b, "g3-owner-b")
        })
        .unwrap();
        db.conn_for_ledger()
            .execute(
                "UPDATE contexts SET performer = ?1, senpai_ctx = NULL WHERE context_id = ?2",
                rusqlite::params![owner_b.as_bytes(), root_b.as_bytes()],
            )
            .unwrap();
        db.set_character_root_ctx(owner_b, Some(root_b)).unwrap();
        for (p, name) in [(house_op_p, "g3-house-op"), (foreign_p, "g3-foreign")] {
            db.insert_character(&character_row(p, name)).unwrap();
        }
    }

    let seat_a = register_context(&d, Some("g3-seat-a"), Some(root_a), house_op_p);
    let foreign_b = register_context(&d, Some("g3-foreign-b"), Some(root_b), foreign_p);
    {
        let mut db = d.kernel_db().lock();
        db.conn_for_ledger()
            .execute(
                "UPDATE contexts SET senpai_ctx = ?1, performer = ?2 WHERE context_id = ?3",
                rusqlite::params![root_a.as_bytes(), house_op_p.as_bytes(), seat_a.as_bytes()],
            )
            .unwrap();
        db.conn_for_ledger()
            .execute(
                "UPDATE contexts SET senpai_ctx = ?1, performer = ?2 WHERE context_id = ?3",
                rusqlite::params![root_b.as_bytes(), foreign_p.as_bytes(), foreign_b.as_bytes()],
            )
            .unwrap();
        let mut b = ContextToolBinding::new();
        b.grant(Capability::House);
        b.grant(Capability::Operator);
        db.upsert_context_binding(seat_a, &b).unwrap();
    }
    let caller_a = performer_caller(&d, seat_a);

    // Can set own context's env.
    ok(&d, &caller_a, &["context", "set", ".", "--env", "OWN=1"]).await;
    // CANNOT set foreign lineage's `--env` or `--cwd` even with House + Operator.
    let env_refused = d
        .dispatch(&argv(&["context", "set", "g3-foreign-b", "--env", "LEAK=1"]), &caller_a)
        .await;
    assert!(!env_refused.is_ok(), "House+Operator modified foreign lineage --env: {env_refused:?}");
    let cwd_refused = d
        .dispatch(&argv(&["context", "set", "g3-foreign-b", "--cwd", "/work"]), &caller_a)
        .await;
    assert!(!cwd_refused.is_ok(), "House+Operator modified foreign lineage --cwd: {cwd_refused:?}");
}

#[tokio::test]
async fn live_root_session_scope_is_lineage_wide_not_kernel_wide() {
    use crate::kj::test_helpers::{register_root_context, test_reviewer_principal};

    let d = test_dispatcher().await;
    let owner_a = test_reviewer_principal();
    let root_a = register_root_context(&d);
    let owner_b = PrincipalId::new();
    let root_b = register_context(&d, Some("g3-s-root-b"), None, owner_b);
    let agent = PrincipalId::new();
    {
        let db = d.kernel_db().lock();
        db.assign_stand_in_character(root_a, owner_a).unwrap();
        db.set_character_root_ctx(owner_a, Some(root_a)).unwrap();
        db.insert_character(&crate::kernel_db::CharacterRow {
            root: true,
            ..character_row(owner_b, "g3-s-owner-b")
        })
        .unwrap();
        db.conn_for_ledger()
            .execute(
                "UPDATE contexts SET performer = ?1, senpai_ctx = NULL WHERE context_id = ?2",
                rusqlite::params![owner_b.as_bytes(), root_b.as_bytes()],
            )
            .unwrap();
        db.set_character_root_ctx(owner_b, Some(root_b)).unwrap();
        db.insert_character(&character_row(agent, "g3-s-agent")).unwrap();
    }

    let own_a = register_context(&d, Some("g3-own-a"), Some(root_a), agent);
    let foreign_b = register_context(&d, Some("g3-foreign-b-sess"), Some(root_b), agent);
    let foreign_priv = register_context(&d, Some("private-foreign-b"), Some(root_b), agent);
    {
        let db = d.kernel_db().lock();
        for (ctx, sup) in [(own_a, root_a), (foreign_b, root_b), (foreign_priv, root_b)] {
            db.conn_for_ledger()
                .execute(
                    "UPDATE contexts SET senpai_ctx = ?1, performer = ?2 WHERE context_id = ?3",
                    rusqlite::params![sup.as_bytes(), agent.as_bytes(), ctx.as_bytes()],
                )
                .unwrap();
        }
        for (sid, ctx) in [("s-own-a", own_a), ("s-foreign-b", foreign_b), ("s-foreign-priv", foreign_priv)] {
            db.upsert_agent_session(&crate::kernel_db::AgentSessionRow {
                agent: "claude-code".into(),
                session_id: sid.into(),
                subagent_id: "".into(),
                subagent_type: None,
                context_id: ctx,
                created_at: kaijutsu_types::now_millis() as i64,
            })
            .unwrap();
        }
    }

    let sess_a = kaijutsu_types::SessionId::new();
    d.kernel().register_session_user_key(sess_a, std::sync::Arc::new(|| true));
    let caller_a = KjCaller::new(
        crate::invocation::Invocation::new(owner_a, Some(root_a), sess_a).with_actor(owner_a, Some(owner_a)),
    );

    let listed = ok(&d, &caller_a, &["session", "list", "--all"]).await;
    assert!(listed.contains("s-own-a"), "root A should see own lineage session: {listed}");
    assert!(!listed.contains("s-foreign-b"), "root A must not see root B's session: {listed}");
    assert!(!listed.contains("s-foreign-priv"), "root A must not see root B's private session: {listed}");

    // Root A cannot show or reattach/replace root B's session.
    let show_b = d.dispatch(&argv(&["session", "show", "s-foreign-b"]), &caller_a).await;
    assert_eq!(show_b.message(), "kj session show: no binding for 's-foreign-b'");
    let attach_b = d
        .dispatch(
            &argv(&["session", "attach", "--agent", "claude-code", "--session", "s-foreign-b", "--character", "g3-s-agent"]),
            &caller_a,
        )
        .await;
    assert!(!attach_b.is_ok(), "root A must not attach to root B's session: {attach_b:?}");
}

#[tokio::test]
async fn house_config_write_not_blocked_by_unreadable_gate_toml() {
    let (d, _) = catalog().await;
    // Corrupt `/config/kernel/gate.toml`.
    install_rc_script_file(&d, "/config/kernel/gate.toml", "[").await;

    let admin_ctx = register_context(&d, Some("admin-hcw"), None, PrincipalId::new());
    {
        let mut b = ContextToolBinding::new();
        b.grant(Capability::House);
        b.grant(Capability::ConfigWrite);
        b.grant(Capability::Catalog);
        d.kernel_db().lock().upsert_context_binding(admin_ctx, &b).unwrap();
    }
    let admin = performer_caller(&d, admin_ctx);

    // Even with unreadable gate.toml, Ring 2 MUST NOT eagerly fail `House + ConfigWrite`.
    // (Non-person reaches Ring 0 person ask rather than failing on `gate.toml`!)
    let res = d
        .dispatch(&argv(&[MODEL_SET, &["--temperature", "0.5"]].concat()), &admin)
        .await;
    assert!(
        !res.message().contains("gate.toml"),
        "House+ConfigWrite caller was eagerly blocked by unreadable gate.toml: {res:?}"
    );
}

#[tokio::test]
async fn person_direct_rejects_delegated_turn_and_rc_invocations() {
    use crate::kj::test_helpers::{register_root_context, test_reviewer_principal};

    let d = test_dispatcher().await;
    let ann = test_reviewer_principal();
    let console = register_root_context(&d);
    {
        let mut db = d.kernel_db().lock();
        db.assign_stand_in_character(console, ann).unwrap();
        db.set_character_root_ctx(ann, Some(console)).unwrap();
        let mut b = ContextToolBinding::new();
        b.grant(Capability::House);
        b.grant(Capability::Operator);
        db.upsert_context_binding(console, &b).unwrap();
    }
    let session = kaijutsu_types::SessionId::new();
    d.kernel().register_session_user_key(session, std::sync::Arc::new(|| true));
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("nope-direct.db");

    // 1. Delegated (`principal_id != actor_id`).
    let delegated = KjCaller::new(
        crate::invocation::Invocation::new(PrincipalId::new(), Some(console), session).with_actor(ann, Some(ann)),
    );
    // 2. Turn-originated (`turn.is_some()`).
    let mut turn_inv = crate::invocation::Invocation::new(ann, Some(console), session).with_actor(ann, Some(ann));
    turn_inv.turn = Some(kaijutsu_types::TurnId::new());
    let from_turn = KjCaller::new(turn_inv);
    // 3. RC-originated (`rc_depth > 0`).
    let mut rc_inv = crate::invocation::Invocation::new(ann, Some(console), session).with_actor(ann, Some(ann));
    rc_inv.rc_depth = 1;
    let from_rc = KjCaller::new(rc_inv);

    for (label, caller) in [("delegated", delegated), ("turn", from_turn), ("rc", from_rc)] {
        let r = d.dispatch(&argv(&["db", "backup", out.to_str().unwrap()]), &caller).await;
        assert!(!r.is_ok() && r.message().contains("live person"), "{label} bypassed PersonDirect: {r:?}");
        assert!(!out.exists(), "{label} wrote backup");
    }
}

#[tokio::test]
async fn context_switch_no_stranding_and_pause_rebind_check_target() {
    use crate::kj::test_helpers::register_root_context;

    let d = test_dispatcher().await;
    let root = register_root_context(&d);
    let actor_a = PrincipalId::new();
    let actor_b = PrincipalId::new();
    {
        let db = d.kernel_db().lock();
        db.insert_character(&character_row(actor_a, "g3-sw-a")).unwrap();
        db.insert_character(&character_row(actor_b, "g3-sw-b")).unwrap();
    }
    let ctx_a = register_context(&d, Some("g3-ctx-a"), Some(root), actor_a);
    let ctx_b = register_context(&d, Some("g3-ctx-b"), Some(root), actor_b);
    {
        let db = d.kernel_db().lock();
        db.conn_for_ledger()
            .execute(
                "UPDATE contexts SET senpai_ctx = ?1, performer = ?2 WHERE context_id = ?3",
                rusqlite::params![root.as_bytes(), actor_a.as_bytes(), ctx_a.as_bytes()],
            )
            .unwrap();
        db.conn_for_ledger()
            .execute(
                "UPDATE contexts SET senpai_ctx = ?1, performer = ?2 WHERE context_id = ?3",
                rusqlite::params![root.as_bytes(), actor_b.as_bytes(), ctx_b.as_bytes()],
            )
            .unwrap();
    }

    // Actor A sitting on B's readable context can still `context info` and
    // `context switch` back to A without getting stranded!
    let a_on_b = KjCaller::new(
        crate::invocation::Invocation::new(actor_a, Some(ctx_b), kaijutsu_types::SessionId::new())
            .with_actor(actor_a, None),
    );
    let info = d.dispatch(&argv(&["context", "info", "g3-ctx-b"]), &a_on_b).await;
    assert!(info.is_ok(), "context info should work from readable context: {info:?}");
    let sw = d.dispatch(&argv(&["context", "switch", "g3-ctx-a"]), &a_on_b).await;
    assert!(matches!(sw, KjResult::Switch(id, _) if id == ctx_a), "context switch stranded performer: {sw:?}");

    // Actor A on its OWN context CANNOT pause or rebind B's unrelated context.
    let a_on_a = performer_caller(&d, ctx_a);
    let pause_b = d.dispatch(&argv(&["context", "pause", "g3-ctx-b"]), &a_on_a).await;
    assert!(!pause_b.is_ok(), "actor A paused unrelated context B: {pause_b:?}");
    let rebind_b = d.dispatch(&argv(&["context", "rebind", "g3-ctx-b"]), &a_on_a).await;
    assert!(!rebind_b.is_ok(), "actor A rebound unrelated context B: {rebind_b:?}");
}
