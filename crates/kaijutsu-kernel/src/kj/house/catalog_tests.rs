use super::*;
use crate::kj::test_helpers::{argv, character_row, install_rc_script_file, performer_caller, register_context, test_caller, test_dispatcher};
use crate::kj::{KjCaller, KjDispatcher, KjResult};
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

/// A catalog edit of a model row: held for a person, and run once allowed.
async fn ok_when_allowed(d: &KjDispatcher, caller: &KjCaller, cmd: &[&str]) {
    denied(d, caller, cmd, "a person's approval").await;
    let result = d.dispatch_allowed(&argv(cmd), caller, true).await;
    assert!(result.is_ok(), "{cmd:?}: {result:?}");
}

async fn denied(d: &KjDispatcher, caller: &KjCaller, cmd: &[&str], reason: &str) {
    let result = d.dispatch(&argv(cmd), caller).await;
    assert!(matches!(&result, KjResult::Err(msg) if msg.contains(reason)), "{cmd:?}: {result:?}");
}

#[tokio::test]
async fn catalog_exposes_exactly_six_restricted_verbs_in_help_and_dispatch() {
    let (d, caller) = catalog().await;
    let help = ok(&d, &caller, &["help"]).await;
    let binding = d.kernel_db().lock().get_context_binding(caller.inv.context_id.unwrap()).unwrap().unwrap();
    for &verb in HOUSE_VERBS.iter().chain(SUPERVISOR_VERBS) {
        let expected = matches!(verb, "price" | "backend" | "character" | "rc" | "config" | "gate");
        assert_eq!(allows(&binding, verb), expected, "{verb}");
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
        &["--clear", "embedding-profile"], &["--clear", "top-p"], &["--effort", "low", "--clear", "temperature"],
    ] {
        denied(&d, &caller, &[MODEL_SET, flags].concat(), "catalog").await;
    }
    denied(&d, &caller, &["backend", "model", "set", "local", "new", "--max-tokens", "16"], "existing").await;
    let flags = &["--context-window", "16384", "--max-tokens", "2048", "--effort", "high", "--thinking-style", "budget", "--thinking-budget", "512"];
    ok_when_allowed(&d, &caller, &[MODEL_SET, flags].concat()).await;
    assert_eq!(d.kernel().llm().read().await.context_window_for("local", "small"), Some(16384));
    {
        let db = d.kernel_db().lock();
        let rows = db.list_backend_models(db.get_backend_by_name("local").unwrap().unwrap().backend_id).unwrap();
        assert_eq!(rows.len(), 1);
        let t = &rows[0].tunables;
        assert_eq!((t.max_tokens, t.effort.as_deref(), t.thinking_budget, t.thinking_style.as_deref()), (Some(2048), Some("high"), Some(512), Some("budget")));
        assert_eq!((t.temperature, rows[0].extra.as_deref()), (Some(1.0), Some("{}")));
    }
    ok_when_allowed(&d, &caller, &[MODEL_SET, &["--clear", "effort"]].concat()).await;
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
        denied(&d, &caller, &set, "guardian").await;
    }
    {
        let db = d.kernel_db().lock();
        db.set_character_rc_dir(guard, Some("actor")).unwrap();
        db.set_context_guardian(ctx, Some(guard)).unwrap();
    }
    denied(&d, &caller, &set, "guardian").await;
    {
        let db = d.kernel_db().lock();
        db.set_context_guardian(ctx, None).unwrap();
        db.set_character_guardian(ward, Some(guard)).unwrap();
    }
    denied(&d, &caller, &set, "guardian").await;
    d.kernel_db().lock().set_character_guardian(ward, None).unwrap();
    for section in ["guardian", "rc.actor.guardian", "character.ann.guardian", "root.guardian"] {
        install_rc_script_file(&d, "/config/kernel/gate.toml", &format!("[{section}]\ncharacter = 'watch'\n")).await;
        denied(&d, &caller, &set, "guardian").await;
    }
    install_rc_script_file(&d, "/config/kernel/gate.toml", "[").await;
    denied(&d, &caller, &set, "gate.toml").await;
    assert_eq!(d.kernel().llm().read().await.context_window_for("local", "small"), Some(8192));
    install_rc_script_file(&d, "/config/kernel/gate.toml", "").await;
    ok_when_allowed(&d, &caller, &set).await;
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
    // The base table has no judge key. A misplaced key must fail closed.
    install_rc_script_file(&d, path, &council.replace("[council]", "[council]\njudge = 'watch'")).await;
    denied(&d, &caller, &set, "gate.toml").await;
    for layer in ["rc.actor", "root", "character.ann"] {
        install_rc_script_file(&d, path, &format!("{council}[{layer}.council]\nenabled = true\njudge = 'watch'\n")).await;
        denied(&d, &caller, &set, "judge 'watch'").await;
    }
    assert_eq!(d.kernel().llm().read().await.context_window_for("local", "small"), Some(8192));
    install_rc_script_file(&d, path, council).await;
    ok_when_allowed(&d, &caller, &set).await;
}
