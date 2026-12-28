//! Offline bootstrap and the human console across SSH reconnects.

use crate::common;

use common::run_local;
use kaijutsu_kernel::KernelDb;
use kaijutsu_server::bootstrap::{BackendChoice, BootstrapOptions, bootstrap};
use kaijutsu_server::{SshServer, SshServerConfig};

fn options(config: &SshServerConfig, backend: Option<BackendChoice>) -> BootstrapOptions {
    BootstrapOptions {
        root: "console".to_string(),
        root_key: config.root_key().public_key().clone(),
        key_comment: None,
        backends: backend.into_iter().collect(),
    }
}

fn kernel_db(config: &SshServerConfig) -> KernelDb {
    KernelDb::open(config.data_dir.as_ref().expect("ephemeral data dir").join("kernel.db"))
        .expect("open kernel.db")
}

#[test]
fn bootstrap_keeps_one_human_console_across_restart_and_rotation() {
    run_local(|| async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = SshServerConfig::ephemeral_with_root(addr.port(), "console");
        let opts = options(&config, Some(BackendChoice::mock("mock-model")));
        bootstrap(&config, &opts).await.unwrap();
        assert!(bootstrap(&config, &opts).await.unwrap().ran.is_empty());
        let console = {
            let db = kernel_db(&config);
            let owner = db.get_character_by_name("console").unwrap().unwrap();
            let seat = db.find_context_by_label("console").unwrap().unwrap();
            assert_eq!(owner.root_ctx, Some(seat.context_id));
            assert_eq!(owner.console_ctx, None);
            assert_eq!(seat.performer, Some(owner.principal_id));
            assert!(db.context_slot(seat.context_id, "model").unwrap().is_none());
            seat.context_id
        };
        common::register_root_key(addr, config.root_key());
        tokio::task::spawn_local(async move {
            SshServer::new(config).run_on_listener(listener).await.unwrap();
        });
        let client = common::connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let worker = common::create_context_as(&kernel, "agent", "astra").await.unwrap();
        for args in [vec!["ping", "console"], vec!["drive", "console", "--if-idle", "--prompt", "no"]] {
            let result = kernel.execute_kj_quiet(worker, &args.into_iter().map(String::from).collect::<Vec<_>>()).await.unwrap();
            assert_ne!(result.exit_code, 0, "{result:?}");
            assert!(result.stderr.contains("console"), "{result:?}");
        }
        let result = kernel.execute_kj_quiet(console, &["context".into(), "rotate".into(), "console".into()]).await.unwrap();
        assert_eq!(result.exit_code, 0, "{result:?}");
        let client = common::connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let contexts = kernel.list_contexts().await.unwrap();
        let current = kaijutsu_client::choose_parent(None, &contexts).unwrap();
        assert_eq!(current.label, "console");
        assert_ne!(current.context_id, console);
    });
}

#[test]
fn an_unknown_model_is_named_in_the_report() {
    run_local(|| async {
        let config = SshServerConfig::ephemeral_with_root(0, "console");
        let report = bootstrap(&config, &options(&config, Some(BackendChoice::mock("mystery-model"))))
            .await
            .expect("bootstrap with an unknown model");
        assert!(
            report.notes.iter().any(|note| note.contains("mystery-model") && note.contains("kj backend model set")),
            "the report names the model and the verb: {report:?}"
        );
    });
}

/// The chat characters bootstrap ships, each with the rc directory of its
/// name: every shipped character but judge.
fn shipped() -> Vec<&'static str> {
    let names: Vec<_> =
        kaijutsu_kernel::seed_scripts::shipped_characters().into_iter().filter(|name| *name != "judge").collect();
    assert!(names.contains(&"supervisor") && names.contains(&"actor") && names.contains(&"banto"), "{names:?}");
    names
}

/// A fresh bootstrap creates every shipped character with its directory and
/// the model it was given, and judge with its directory and no model. A
/// second run creates nothing and names each character it left alone.
#[test]
fn a_fresh_bootstrap_creates_the_shipped_characters() {
    run_local(|| async {
        let config = SshServerConfig::ephemeral_with_root(0, "console");
        let opts = options(&config, Some(BackendChoice::mock("mock-model")));
        let first = bootstrap(&config, &opts).await.expect("bootstrap");
        for name in shipped() {
            let line = format!("kj character create {name} --rc {name} --model mock/mock-model --max-tokens 16384");
            assert!(first.ran.contains(&line), "missing {line:?}: {first:?}");
        }
        assert!(first.ran.iter().any(|l| l == "kj character create judge --rc judge"), "{first:?}");
        {
            let db = kernel_db(&config);
            for name in shipped() {
                let sheet = db.get_character_by_name(name).unwrap().unwrap_or_else(|| panic!("{name} exists"));
                assert_eq!(sheet.rc_dir.as_deref(), Some(name));
                assert!(!sheet.root, "{name} is no root");
                assert_eq!(db.get_character_model(sheet.principal_id).unwrap().expect("a model").model, "mock-model", "{name}");
            }
            let judge = db.get_character_by_name("judge").unwrap().expect("judge exists");
            assert_eq!(judge.rc_dir.as_deref(), Some("judge"));
            assert!(db.get_character_model(judge.principal_id).unwrap().is_none(), "judge is given no model");
        }

        let again = bootstrap(&config, &opts).await.expect("bootstrap again");
        assert!(again.ran.is_empty(), "{again:?}");
        let note = again.notes.iter().find(|n| n.contains("already exist")).unwrap_or_else(|| panic!("{again:?}"));
        for name in shipped().iter().chain(&["judge"]) {
            assert!(note.contains(name), "{name} is named: {note}");
        }
    });
}

/// With no model, the shipped chat characters are created without one, and
/// the report names the verb that gives each its model.
#[test]
fn without_a_model_the_report_names_each_model_set() {
    run_local(|| async {
        let config = SshServerConfig::ephemeral_with_root(0, "console");
        let report = bootstrap(&config, &options(&config, None)).await.expect("bootstrap");
        assert!(report.ran.iter().any(|l| l == "kj character create actor --rc actor"), "{report:?}");
        for name in shipped() {
            let verb = format!("kj character model set {name} <backend>/<model>");
            assert!(report.notes.iter().any(|n| n.contains(&verb)), "missing {verb:?}: {report:?}");
        }
        assert!(!report.notes.iter().any(|n| n.contains("kj character model set judge <backend>")), "{report:?}");
        let db = kernel_db(&config);
        let actor = db.get_character_by_name("actor").unwrap().unwrap();
        assert!(db.get_character_model(actor.principal_id).unwrap().is_none());
    });
}

/// On a kernel that already has some of the characters, bootstrap creates
/// only the missing ones; an existing character keeps its directory and its
/// model and is named in the report.
#[test]
fn an_existing_kernel_gets_only_the_missing_characters() {
    run_local(|| async {
        let config = SshServerConfig::ephemeral_with_root(0, "console");
        {
            let db = kernel_db(&config);
            for (name, dir) in [("actor", "toolie"), ("toolie", "toolie")] {
                db.insert_character(&kaijutsu_kernel::kernel_db::CharacterRow {
                    principal_id: kaijutsu_types::PrincipalId::new(), name: name.into(), created_at: 0, retired_at: None,
                    handoff_ctx: None, root: false, root_ctx: None, rc_dir: Some(dir.into()),
                    console_ctx: None, mcp_hub_ctx: None,
                }).unwrap();
            }
        }
        let report = bootstrap(&config, &options(&config, Some(BackendChoice::mock("mock-model")))).await.expect("bootstrap");
        assert!(!report.ran.iter().any(|l| l.starts_with("kj character create actor") || l.starts_with("kj character create toolie")), "{report:?}");
        assert!(report.ran.iter().any(|l| l.starts_with("kj character create companion --rc companion")), "{report:?}");
        let note = report.notes.iter().find(|n| n.contains("already exist")).unwrap_or_else(|| panic!("{report:?}"));
        assert!(note.contains("actor") && note.contains("toolie") && !note.contains("companion"), "{note}");
        let db = kernel_db(&config);
        let actor = db.get_character_by_name("actor").unwrap().unwrap();
        assert_eq!(actor.rc_dir.as_deref(), Some("toolie"), "an existing character keeps its directory");
        assert!(db.get_character_model(actor.principal_id).unwrap().is_none(), "and gets no model it did not have");
    });
}

/// Re-running bootstrap against an existing DB where an already-latched
/// character's `authority.toml` was deleted must never silently restore the
/// shipped template.
#[test]
fn bootstrap_never_reseeds_a_missing_latched_character() {
    run_local(|| async {
        let config = SshServerConfig::ephemeral_with_root(0, "console");
        let rc_root = config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
        let coder_file = rc_root.join("coder").join(kaijutsu_kernel::authority::AUTHORITY_FILE);
        {
            let db = kernel_db(&config);
            let pid = kaijutsu_types::PrincipalId::new();
            db.insert_character(&kaijutsu_kernel::kernel_db::CharacterRow {
                principal_id: pid, name: "coder".into(), created_at: 0, retired_at: None,
                handoff_ctx: None, root: false, root_ctx: None, rc_dir: Some("coder".into()),
                console_ctx: None, mcp_hub_ctx: None,
            }).unwrap();
            db.latch_character_authority(pid).unwrap();
        }
        std::fs::remove_file(&coder_file).unwrap();
        let report = bootstrap(&config, &options(&config, Some(BackendChoice::mock("mock-model")))).await.expect("bootstrap");
        assert!(!coder_file.exists(), "bootstrap must never seed over a missing already-latched character");
        assert!(
            report.notes.iter().any(|n| n.contains("coder") && n.contains("latched")),
            "bootstrap must note refused latched character: {:?}",
            report.notes
        );
    });
}
