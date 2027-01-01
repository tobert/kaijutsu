    use super::*;
    use crate::kj::test_helpers::*;
    use kaijutsu_types::{ContextId, PrincipalId};

    fn admit(d: &KjDispatcher, context: ContextId) -> crate::runtime::admission::ContextAdmission {
        d.kernel().admit_context(context).expect("admit rc lifecycle")
    }

    async fn attach_authority(d: &KjDispatcher) {
        d.kernel_db().lock().set_authority(std::sync::Arc::new(
            crate::authority::AuthorityService::from_mounts(d.kernel().vfs().clone()),
        ));
        d.kernel().broker().set_db(d.kernel_db().clone()).await;
    }

    async fn realize_test_binding(d: &KjDispatcher, ctx: ContextId) {
        let binding = {
            let mut db = d.kernel_db().lock();
            let performer = db.get_context(ctx).unwrap().unwrap().performer.unwrap();
            let auth = db
                .placement_authority_for(performer, crate::kernel_db::ContextPlacement::Kernel)
                .unwrap()
                .expect("test performer has authority.toml");
            let binding = auth.grants;
            db.upsert_context_binding(ctx, &binding).unwrap();
            binding
        };
        d.kernel().broker().set_binding(ctx, binding).await.unwrap();
    }

    fn test_invocation<'a>(verb: &'a str, admission: &'a crate::runtime::admission::ContextAdmission) -> RcInvocation<'a> {
        RcInvocation::new(verb, admission, &tokio_util::sync::CancellationToken::new())
    }

    #[tokio::test]
    async fn default_seed_does_not_enable_host_exec_for_later_create_scripts() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        d.kernel()
            .mount("/", crate::vfs::backends::LocalBackend::read_only("/"))
            .await;
        let context = register_context(&d, Some("no-host-exec"), None, PrincipalId::new());
        perform_with_rc_dir(&d, context, "actor");
        install_rc_script_file(
            &d,
            "/config/rc/actor/create/S99-host-exec.kai",
            "/usr/bin/printf unexpected",
        )
        .await;

        let admission = admit(&d, context);
        crate::rc::run(
            &d,
            test_invocation("create", &admission),
            &caller_with_context(context),
        )
        .await
        .unwrap();

        let run = find_run_for_context(&d, context, "create").expect("create run");
        assert_eq!(run.outcome, Some(RcOutcome::Failed));
    }

    #[tokio::test]
    async fn exec_grant_in_rc_does_not_enable_host_subprocesses_in_kernel() {
        let d = std::sync::Arc::new(test_dispatcher_rc_with_exec_capability().await);
        d.set_self_arc();
        d.kernel()
            .mount("/", crate::vfs::backends::LocalBackend::read_only("/"))
            .await;
        let context = register_context(&d, Some("host-exec"), None, PrincipalId::new());
        perform_with_rc_dir(&d, context, "actor");
        install_rc_script_file(
            &d,
            "/config/rc/actor/create/S99-host-exec.kai",
            "/usr/bin/printf unexpected",
        )
        .await;

        let admission = admit(&d, context);
        crate::rc::run(
            &d,
            test_invocation("create", &admission),
            &caller_with_context(context),
        )
        .await
        .unwrap();

        let run = find_run_for_context(&d, context, "create").expect("create run");
        assert_eq!(run.outcome, Some(RcOutcome::Failed));
    }

    #[tokio::test]
    async fn rc_snapshots_programs_but_reads_companion_data_at_execution() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let ctx = register_context(&d, Some("snapshot"), None, PrincipalId::new());
        perform_with_rc_dir(&d, ctx, "snapshot");
        install_rc_script_file(&d, "/config/rc/snapshot/create/S00-change.kai", r#"
            echo 'exit 19' > /config/rc/snapshot/create/S10-author.kai
            echo 'new data' > /config/rc/snapshot/create/S10-author.md
        "#).await;
        install_rc_script_file(&d, "/config/rc/snapshot/create/S10-author.kai", r#"
            kj block create --role system --kind text --content-type text/markdown < /config/rc/snapshot/create/S10-author.md
        "#).await;
        install_rc_script_file(&d, "/config/rc/snapshot/create/S10-author.md", "old data").await;
        let admission = admit(&d, ctx);
        crate::rc::run(&d, test_invocation("create", &admission), &caller_with_context(ctx)).await.unwrap();
        let blocks = d.block_store().block_snapshots(ctx).unwrap();
        let instructions: Vec<_> = blocks.iter().filter(|b| b.kind == BlockKind::Text).collect();
        assert_eq!(instructions.len(), 1);
        assert_eq!(instructions[0].content, "new data\n");
        let run = find_run_for_context(&d, ctx, "create").unwrap();
        assert_eq!(run.outcome, Some(RcOutcome::Ok));
        assert_eq!(run.script_count, Some(2));
    }

    // Creating each type re-enters kaish for rc, which nests many levels
    // deep (see `context_create_as_records_performer_and_loads_director_
    // handoff` in kj/context.rs); run it on the production rc stack rather
    // than the default 2 MiB test-thread stack.
    #[test]
    fn shipped_instruction_scripts_preserve_order_and_rendered_prompt() {
        crate::spawn_kaish_thread("rc-test-thread", || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(shipped_instruction_scripts_preserve_order_and_rendered_prompt_body());
        })
        .unwrap()
        .join()
        .unwrap();
    }

    async fn shipped_instruction_scripts_preserve_order_and_rendered_prompt_body() {
        use crate::vfs::VfsOps;
        for dir in ["astra", "banto", "toolie", "musician", "council", "supervisor", "actor", "coder", "reviewer", "companion"] {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            let prefix = format!("/config/rc/{dir}/create/");
            let mut expected = Vec::new();
            let mut companions: Vec<_> = crate::seed_scripts::seed_files().into_iter()
                .map(|(path, _)| path)
                .filter(|path| path.starts_with(&prefix) && path.ends_with(".md")
                    && !path.ends_with("/S18-arrival.md") && !path.ends_with("/S00-engineer.md"))
                .collect();
            // The seed catalog sorts raw paths. A numeric entry can follow an S-prefixed one.
            companions.sort_by(|a, b| script_key(&a[prefix.len()..]).cmp(script_key(&b[prefix.len()..])));
            for path in companions {
                let data = d.kernel().vfs().read_all(std::path::Path::new(&path)).await.unwrap();
                expected.push(String::from_utf8(data).unwrap());
            }
            // S18-arrival.md is route data the arrival card reads, not an instruction.
            // S00-engineer.md is the sound-engineer stance, opt-in by KJ_ENGINEER_TOPIC
            // (`toolie_engineer_stance_is_opt_in`).
            assert!(!expected.is_empty(), "{dir} must exercise companion data");
            if dir == "musician" {
                // The chair script (S05) reads its text from `chairs/`, bass by default.
                let bass = crate::seed_scripts::seed_body("/config/rc/musician/chairs/bass.md").unwrap();
                expected.insert(1, bass.to_string());
            }
            let mut caller = console_caller(&d);
            caller.inv.actor_id = PrincipalId::new();
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: caller.inv.actor_id, name: "ann".into(), created_at: 0,
                retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
            let created = d.dispatch(&argv(&["context", "create", rc_performer(&d, dir).as_str(), "--name", "prompt-test"]), &caller).await;
            assert!(created.is_ok(), "{dir}: {}", created.message());
            let ctx = lookup_context_id(&d, "prompt-test");
            let blocks = d.block_store().block_snapshots(ctx).unwrap();
            let instructions: Vec<_> = blocks.iter()
                .filter(|b| b.role == Role::System && b.kind == BlockKind::Text).collect();
            let markdown: Vec<_> = instructions.iter()
                .filter(|b| b.content_type == ContentType::Markdown).map(|b| b.content.clone()).collect();
            assert_eq!(markdown, expected, "{dir}: companion instructions changed or reordered");
            assert!(instructions.iter().all(|b| b.id.principal_id == caller.inv.actor_id && b.status == Status::Done),
                "{dir}: instruction attribution or status differs");
            caller.inv.context_id = Some(ctx);
            let prompt = d.dispatch(&argv(&["context", "prompt"]), &caller).await;
            assert!(prompt.is_ok(), "{dir}: {}", prompt.message());
            for instruction in &expected {
                assert!(prompt.message().contains(instruction.trim()), "{dir}: missing rendered instruction");
            }
        }
    }

    /// `bassist` merged into `musician` (`docs/musician.md`): the seed ships no `bassist` path at
    /// all, and `musician` carries the folded chair voice in `chairs/bass.md`.
    #[test]
    fn bassist_retired_musician_carries_the_folded_chair() {
        let seeds = crate::seed_scripts::seed_files();
        assert!(
            seeds.iter().all(|(path, _)| !path.starts_with("/config/rc/bassist/")),
            "bassist must ship no seed after the merge into musician"
        );
        let chair = crate::seed_scripts::seed_body("/config/rc/musician/chairs/bass.md")
            .expect("musician must carry the folded chair voice");
        assert!(
            chair.contains("X:1\nT:bass\n"),
            "the bass chair must carry its header: {chair}"
        );
    }

    /// A musician's chair comes from `chairs/<name>.md` by `KJ_CHAIR`, and the
    /// tick prompt carries no chair facts: the key, title and register are the
    /// chair's. A chair names its header; the drum chair names its channel.
    #[test]
    fn musician_chairs_carry_the_header_and_the_tick_prompt_carries_none() {
        use crate::seed_scripts::seed_body;
        assert!(seed_body("/config/rc/musician/create/S05-chair.md").is_none(), "the bass-only chair file is retired");
        let bass = seed_body("/config/rc/musician/chairs/bass.md").expect("bass chair");
        let drums = seed_body("/config/rc/musician/chairs/drums.md").expect("drums chair");
        for (name, chair, header) in [
            ("bass", bass, "X:1\nT:bass\nM:4/4\nL:1/4\nK:C clef=bass\n"),
            ("drums", drums, "X:1\nT:drums\nM:4/4\nL:1/4\n%%MIDI channel 10\nK:C\n"),
        ] {
            assert!(chair.contains(header), "the {name} chair writes out its header: {chair}");
        }
        let chair_script = seed_body("/config/rc/musician/create/S05-chair.kai").expect("chair script");
        assert!(chair_script.contains("KJ_CHAIR:-bass"), "{chair_script}");
        let tick = seed_body("/config/rc/musician/tick/S10-drive.kai").expect("tick script");
        for chair_fact in ["K:C", "T:bass", "in C", "Low register", "comma"] {
            assert!(!tick.contains(chair_fact), "the tick prompt names {chair_fact:?}, which is the chair's");
        }
        assert!(tick.contains("chair"), "{tick}");
        let attach = seed_body("/config/rc/musician/create/S20-arm.kai").expect("arm script");
        assert!(attach.contains("kj transport attach --track \"$KJ_BAND\""), "{attach}");
    }

    #[tokio::test]
    async fn rc_markdown_is_data_not_an_executable_entry() {
        use crate::vfs::VfsOps;
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let ctx = register_context(&d, Some("md-data"), None, PrincipalId::new());
        perform_with_rc_dir(&d, ctx, "mddata");
        d.block_store().create_document(ctx, crate::DocKind::Conversation, None).unwrap();
        for name in ["S00-former.md", "README.md"] {
            install_rc_script_file(&d, &format!("/config/rc/mddata/create/{name}"), "data only").await;
        }
        d.kernel().vfs().symlink(
            std::path::Path::new("/config/rc/mddata/create/S10-missing.md"),
            std::path::Path::new("missing-target.md"),
        ).await.unwrap();
        let admission = admit(&d, ctx);
        crate::rc::run(&d, test_invocation("create", &admission), &caller_with_context(ctx)).await.unwrap();
        assert!(d.block_store().block_snapshots(ctx).unwrap().is_empty());
        let run = find_run_for_context(&d, ctx, "create").unwrap();
        assert_eq!(run.script_count, Some(0));
        assert_eq!(run.outcome, Some(RcOutcome::Ok));
    }

    #[tokio::test]
    async fn rc_explicit_instructions_preserve_input_and_performer() {
        use crate::vfs::VfsOps;
        for symlinked in [false, true] {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            let creator = PrincipalId::new();
            let ctx = register_context(&d, Some("explicit"), None, creator);
            perform_with_rc_dir(&d, ctx, "explicit");
            let mut caller = caller_with_context(ctx);
            caller.inv.actor_id = PrincipalId::new();
            assert_ne!(creator, caller.inv.principal_id);
            assert_ne!(creator, caller.inv.actor_id);
            assert_ne!(caller.inv.principal_id, caller.inv.actor_id);
            let path = "/config/rc/explicit/create/S00-instructions.kai";
            // Exceeds both the agent preview and internal output limits. Stdin
            // is instruction data and must never be replaced with a preview.
            let body = format!("--literal option\n{}\n\n", "頑張（がんば）って！\n".repeat(170_000));
            install_rc_script_file(&d, &path.replace(".kai", ".md"), &body).await;
            let program = r#"kj block create --role system --kind text --content-type text/markdown < "$(dirname "$0")/$(basename "$0" .kai).md""#;
            if symlinked {
                install_rc_script_file(&d, "/config/rc/lib/create/S00-shared.kai", program).await;
                d.kernel().vfs().symlink(
                    std::path::Path::new(path),
                    std::path::Path::new("../../lib/create/S00-shared.kai"),
                ).await.expect("script symlink");
            } else {
                install_rc_script_file(&d, path, program).await;
            }
            let admission = admit(&d, ctx);
            crate::rc::run(&d, test_invocation("create", &admission), &caller).await.unwrap();
            let blocks = d.block_store().block_snapshots(ctx).unwrap();
            let instructions: Vec<_> = blocks.iter()
                .filter(|b| b.role == Role::System && b.kind == BlockKind::Text).collect();
            assert_eq!(instructions.len(), 1, "expected one instruction block; kinds: {:?}",
                blocks.iter().map(|b| (&b.kind, b.content.chars().take(2000).collect::<String>())).collect::<Vec<_>>());
            let instruction = instructions[0];
            assert_eq!(instruction.id.principal_id, caller.inv.actor_id);
            assert_eq!(instruction.status, Status::Done);
            assert_eq!(instruction.content_type, ContentType::Markdown);
            assert_eq!(instruction.content.len(), body.len());
            assert!(instruction.content == body, "instruction bytes differ");
        }
    }

    #[tokio::test]
    async fn rc_instruction_input_errors_do_not_author_blocks() {
        use crate::vfs::VfsOps;
        for invalid_utf8 in [false, true] {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            let ctx = register_context(&d, Some("bad-input"), None, PrincipalId::new());
            perform_with_rc_dir(&d, ctx, "badinput");
            let path = "/config/rc/badinput/create/S00-instructions.kai";
            install_rc_script_file(&d, path,
                r#"kj block create --role system --kind text --content-type text/markdown < "$0.txt""#,
            ).await;
            if invalid_utf8 {
                d.kernel().vfs().write_all(std::path::Path::new(&format!("{path}.txt")),
                    &[b'a', 0xff, b'\n']).await.unwrap();
            }
            let admission = admit(&d, ctx);
            crate::rc::run(&d, test_invocation("create", &admission), &caller_with_context(ctx)).await.unwrap();
            let blocks = d.block_store().block_snapshots(ctx).unwrap();
            assert!(!blocks.iter().any(|b| b.kind == BlockKind::Text));
            assert!(blocks.iter().any(|b| b.kind == BlockKind::Error), "input failure must be visible");
            let run = find_run_for_context(&d, ctx, "create").unwrap();
            assert_eq!(run.outcome, Some(RcOutcome::Failed));
        }
    }

    #[tokio::test]
    async fn rc_instruction_content_precedence_and_empty_input() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let ctx = register_context(&d, Some("input-precedence"), None, PrincipalId::new());
        perform_with_rc_dir(&d, ctx, "precedence");
        install_rc_script_file(&d, "/config/rc/precedence/create/S00-instructions.kai", r#"
            echo ignored | kj block create --role system --kind text --content 'explicit'
            kj block create --role system --kind text < "$0.txt"
        "#).await;
        install_rc_script_file(&d, "/config/rc/precedence/create/S00-instructions.kai.txt", "").await;
        let admission = admit(&d, ctx);
        crate::rc::run(&d, test_invocation("create", &admission), &caller_with_context(ctx)).await.unwrap();
        let blocks = d.block_store().block_snapshots(ctx).unwrap();
        let instructions: Vec<_> = blocks.iter().filter(|b| b.kind == BlockKind::Text).collect();
        assert_eq!(instructions.len(), 2);
        assert_eq!(instructions[0].content, "explicit");
        assert_eq!(instructions[1].content, "");
        assert!(instructions.iter().all(|b| b.content_type == ContentType::Plain));
    }

    #[tokio::test]
    async fn unknown_lifecycle_verb_is_an_error() {
        let d = test_dispatcher().await;
        let caller = console_caller(&d);
        let context = register_context(&d, Some("unknown-verb"), None, caller.inv.principal_id);
        let admission = admit(&d, context);
        let result = crate::rc::run(
            &d,
            test_invocation("cretae", &admission),
            &caller,
        ).await;
        assert!(result.is_err(), "an unknown lifecycle verb must not succeed without running");
        assert!(result.unwrap_err().contains("cretae"));
    }

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    /// A privileged caller joined to a fresh parentless console context,
    /// registered directly in the db the way boot's `ensure_root_contexts`
    /// registers a root console. `kj context create` needs a parent, so a
    /// create from this caller lands as the console's child. Privileged so
    /// these rc-lifecycle tests can `kj context create` (Operator-gated) as
    /// the trusted control plane would.
fn console_caller(d: &KjDispatcher) -> KjCaller {
        let principal_id = PrincipalId::new();
        // A person at a console is a live root character, which `kj context
        // create` needs and whose console anyone may create under.
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("person".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id, name: format!("console-{}", principal_id.short()), created_at: 0,
            retired_at: None, handoff_ctx: None, root_ctx: None, root: true,
        }).unwrap();
        let console = register_context(d, None, None, principal_id);
        d.kernel_db().lock().update_performer(console, Some(principal_id)).unwrap();
        KjCaller {
            privileged: true,
            ..KjCaller::new(crate::invocation::Invocation::new(principal_id, Some(console), kaijutsu_types::SessionId::new()))
        }
    }

    fn block_kinds_in(dispatcher: &KjDispatcher, ctx: ContextId) -> Vec<kaijutsu_types::BlockKind> {
        dispatcher
            .block_store()
            .block_snapshots(ctx)
            .unwrap_or_default()
            .into_iter()
            .map(|b| b.kind)
            .collect()
    }

    fn block_contents_in(dispatcher: &KjDispatcher, ctx: ContextId) -> Vec<String> {
        dispatcher
            .block_store()
            .block_snapshots(ctx)
            .unwrap_or_default()
            .into_iter()
            .map(|b| b.content)
            .collect()
    }

    /// Resolve a context by label so tests don't have to scrape the
    /// "created context 'X' (id)" message.
    fn lookup_context_id(dispatcher: &KjDispatcher, label: &str) -> ContextId {
        let db = dispatcher.kernel_db().lock();
        db.find_context_by_label(label)
            .expect("get_context_by_label")
            .expect("context exists")
            .context_id
    }

    #[test]
    fn chomosuke_create_sets_up_memory_for_each_source() {
        crate::spawn_kaish_thread("chomosuke-create-test", || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
                let d = std::sync::Arc::new(test_dispatcher_rc().await);
                d.set_self_arc();
                attach_authority(&d).await;
                let caller = console_caller(&d);
                let source = caller.inv.context_id.unwrap();
                let performer = rc_performer(&d, "chomosuke");
                let source_arg = format!("KJ_SUMMARY_CONTEXT={}", source.to_hex());
                let args = vec!["context".into(), "create".into(), performer.clone(), "--name".into(), "observer".into(), "--env".into(), source_arg];
                let result = d.dispatch(&args, &caller).await;
                assert!(result.is_ok(), "{}", result.message());
                let context = lookup_context_id(&d, "observer");
                let window = |ctx| d.kernel_db().lock().get_hydration_policy(ctx).unwrap().unwrap().1;
                assert_eq!(window(context), 16);
                let result = d.dispatch(&argv(&["context", "create", &performer, "--name", "score-observer"]), &caller).await;
                assert!(result.is_ok(), "{}", result.message());
                assert_eq!(window(lookup_context_id(&d, "score-observer")), 3,
                    "the tail includes the listener clip, prompt, and tick trace");
                let posted = d.dispatch(&argv(&["context", "create", &performer, "--name", "posting-observer", "--env", "KJ_POST_NOTES=band"]), &caller).await;
                assert!(posted.is_ok(), "{}", posted.message());
                for (label, can_post) in [("posting-observer", true), ("observer", false), ("score-observer", false)] {
                    let binding = d.dispatch(&argv(&["binding", "show", label]), &caller).await;
                    assert!(binding.is_ok(), "{}", binding.message());
                    assert_eq!(binding.message().contains("builtin.notes:add_note"), can_post, "{}", binding.message());
                }
                let vars = d.kernel_db().lock().get_context_env(context).unwrap();
                let value = |key: &str| vars.iter().find(|v| v.key == key).map(|v| v.value.as_str());
                assert_eq!(value("KJ_SUMMARY_CONTEXT"), Some(source.to_hex().as_str()));
                let topic = format!("{performer}/memory/context-{}", source.to_hex());
                assert_eq!(value("KJ_MEMORY_TOPIC"), Some(topic.as_str()), "{:?}", block_contents_in(&d, context));
                let read = d.dispatch(&["board".into(), "read".into(), topic], &caller).await;
                assert!(read.is_ok(), "{}", read.message());
                assert!(read.message().contains("Observations of context"));
                match d.block_store().create_document(source, crate::DocKind::Conversation, None) {
                    Ok(()) | Err(crate::block_store::BlockStoreError::DocumentAlreadyExists(_)) => {}
                    Err(e) => panic!("create source document: {e}"),
                }
                d.block_store().insert_block_as(source, None, None, Role::User, BlockKind::Text,
                    "a message to observe", Status::Done, ContentType::Plain, Some(caller.inv.actor_id)).unwrap();
                install_rc_script_file(&d, "/config/rc/chomosuke/lib/observe.kai",
                    "kj block create --role system --kind notification --content \"seen:$basis:$observations\"").await;
                let admission = admit(&d, context);
                crate::rc::run(&d, test_invocation("tick", &admission), &caller).await.unwrap();
                let run = find_run_for_context(&d, context, "tick").unwrap();
                assert_eq!(run.outcome, Some(RcOutcome::Ok), "{:?}", block_contents_in(&d, context));
                assert!(block_contents_in(&d, context).iter().any(|body| body.contains("seen:") && body.contains("a message to observe")),
                    "{:?}", block_contents_in(&d, context));
            });
        }).unwrap().join().unwrap();
    }

    #[tokio::test]
    async fn toolie_engineer_stance_is_opt_in() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let caller = console_caller(&d);
        let performer = rc_performer(&d, "toolie");
        let ordinary = d.dispatch(&argv(&["context", "create", &performer, "--name", "ordinary-toolie"]), &caller).await;
        assert!(ordinary.is_ok(), "{}", ordinary.message());
        let engineer = d.dispatch(&argv(&["context", "create", &performer, "--name", "engineer-toolie", "--env", "KJ_ENGINEER_TOPIC=@track/band/sound"]), &caller).await;
        assert!(engineer.is_ok(), "{}", engineer.message());
        let normal = block_contents_in(&d, lookup_context_id(&d, "ordinary-toolie"));
        let opted = block_contents_in(&d, lookup_context_id(&d, "engineer-toolie"));
        assert!(!normal.iter().any(|s| s.contains("Engineer request:")), "{normal:?}");
        assert!(opted.iter().any(|s| s.contains("Engineer request:")), "{opted:?}");
    }

    #[tokio::test]
    async fn rc_create_script_authors_instruction_block() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-prompt.kai", r#"kj block create --role system --kind text --content-type text/markdown --content 'You are a test context. Be terse.'"#).await;
        let caller = console_caller(&d);
        let result = d
            .dispatch(&argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-md"]), &caller)
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());

        let new_id = lookup_context_id(&d, "ctx-md");
        let contents = block_contents_in(&d, new_id);
        assert!(
            contents.iter().any(|c| c.contains("You are a test context")),
            "expected authored instruction, got: {contents:?}"
        );
    }

    /// A composed executable follows its symlink and authors the instruction.
    #[tokio::test]
    async fn rc_create_follows_symlinked_script() {
        use crate::vfs::VfsOps;
        // `/config/rc` is an ordinary host directory (`LocalBackend`) — a
        // real POSIX symlink, resolved host-relative to the link's own
        // directory, same shape `reseed_rc_files` writes for the embedded
        // seed's init.d composition.
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        // The shared, canonical stance lives once under a `lib` type.
        install_rc_script_file(
            &d,
            "/config/rc/lib/create/S00-shared.kai",
            r#"kj block create --role system --kind text --content-type text/markdown --content 'You are composed from a shared stance fragment. Be terse.'"#,
        )
        .await;
        // The consuming type composes it in by symlink.
        d.kernel()
            .vfs()
            .symlink(
                std::path::Path::new("/config/rc/test/create/S00-stance.kai"),
                std::path::Path::new("../../lib/create/S00-shared.kai"),
            )
            .await
            .expect("create rc symlink");

        let caller = console_caller(&d);
        let result = d
            .dispatch(&argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-link"]), &caller)
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());

        let new_id = lookup_context_id(&d, "ctx-link");
        let contents = block_contents_in(&d, new_id);
        assert!(
            contents
                .iter()
                .any(|c| c.contains("composed from a shared stance fragment")),
            "expected symlinked script to author an instruction, got: {contents:?}"
        );
    }

    /// A composed instruction link that cannot be read is corruption, not an
    /// empty prompt section. Creation leaves the context inert, reports the
    /// repair path, and records the unreadable link in a durable Error block.
    #[tokio::test]
    async fn rc_create_reports_and_records_a_broken_symlinked_script() {
        use crate::vfs::VfsOps;

        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        d.kernel()
            .vfs()
            .symlink(
                std::path::Path::new("/config/rc/test/create/S00-broken.kai"),
                std::path::Path::new("../../lib/create/no-such-shared.kai"),
            )
            .await
            .expect("create broken rc symlink");

        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-broken-link"]),
                &caller,
            )
            .await;
        assert!(
            !result.is_ok(),
            "failed discovery must report the retained diagnostic context: {}",
            result.message()
        );
        assert!(
            result.message().contains("committed") && result.message().contains("S00-broken.kai"),
            "creation must name committed state and the lifecycle fault: {}",
            result.message()
        );
        let new_id = lookup_context_id(&d, "ctx-broken-link");
        assert_eq!(
            d.has_usable_loadout(new_id),
            Ok(false),
            "a failed rc create must not leave a usable loadout"
        );
        let errors: Vec<_> = d
            .block_store()
            .block_snapshots(new_id)
            .expect("read diagnostic blocks")
            .into_iter()
            .filter(|block| block.kind == kaijutsu_types::BlockKind::Error)
            .collect();
        assert!(
            errors.iter().any(|block| block.content.contains("S00-broken.kai")),
            "the durable Error must name the unreadable link: {errors:?}"
        );
    }

    #[tokio::test]
    async fn rc_create_kai_runs_script() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-noop.kai", "true").await;
        let caller = console_caller(&d);
        let result = d
            .dispatch(&argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-kai"]), &caller)
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());

        let new_id = lookup_context_id(&d, "ctx-kai");
        let kinds = block_kinds_in(&d, new_id);
        assert!(
            !kinds.contains(&kaijutsu_types::BlockKind::Error),
            "successful .kai should not insert error block, got kinds: {kinds:?}"
        );
    }

    /// A successful `.kai` script that prints to stdout lands its output
    /// in a `BlockKind::Trace` block (model-hidden, operator-visible).
    /// Silent scripts must NOT produce a Trace block — only emit when
    /// there's something to capture.
    #[tokio::test]
    async fn rc_kai_stdout_captured_as_trace_block() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-echo.kai", "echo \"hello from rc\"").await;
        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-echo"]),
                &caller,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());

        let new_id = lookup_context_id(&d, "ctx-echo");
        let snapshots = d.block_store().block_snapshots(new_id).expect("snapshots");
        let trace_blocks: Vec<_> = snapshots
            .iter()
            .filter(|b| b.kind == kaijutsu_types::BlockKind::Trace)
            .collect();
        assert_eq!(
            trace_blocks.len(),
            1,
            "expected 1 trace block from echoing script; kinds: {:?}",
            snapshots.iter().map(|b| b.kind).collect::<Vec<_>>()
        );
        let body = &trace_blocks[0].content;
        assert!(
            body.contains("hello from rc"),
            "trace block must contain the stdout, got: {body}"
        );
        assert!(
            body.contains("S00-echo.kai") || body.contains("S00"),
            "trace block must reference the script path or sort key, got: {body}"
        );

        // OpenRC settlement headers intentionally style the status badge (`*`,
        // sort key, path, `[ ok ]`), so every rc trace block carries ANSI
        // spans and a provenance row for the raw pre-strip output.
        assert!(body.contains("[ ok ]"), "trace block must carry OpenRC [ ok ] badge, got: {body}");
        assert!(!body.contains('\u{1b}'), "no escape byte may survive into block content: {body:?}");
        assert!(!trace_blocks[0].style_spans.is_empty(), "OpenRC settlement header must produce style spans");
        let tag = trace_blocks[0].provenance.as_ref().expect("styled OpenRC trace block must carry a provenance tag");
        assert_eq!(tag.transform, kaijutsu_ansi::TRANSFORM_NAME);
        assert_eq!(tag.version, kaijutsu_ansi::PARSER_VERSION);
        let (version, original) = d
            .kernel_db()
            .lock()
            .get_block_provenance(&trace_blocks[0].id, kaijutsu_ansi::TRANSFORM_NAME)
            .expect("provenance query")
            .expect("OpenRC trace block must write a provenance row");
        assert_eq!(version, kaijutsu_ansi::PARSER_VERSION);
        assert_eq!(
            kaijutsu_ansi::strip(&original),
            (trace_blocks[0].content.clone(), trace_blocks[0].style_spans.clone()),
            "strip(original) must reproduce (content, style_spans) exactly"
        );
    }

    #[test]
    fn rc_retains_both_streams_beyond_the_diagnostic_tail() {
        crate::spawn_kaish_thread("rc-output-test", || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
                .block_on(rc_retains_both_streams_beyond_the_diagnostic_tail_body());
        }).unwrap().join().unwrap();
    }

    async fn rc_retains_both_streams_beyond_the_diagnostic_tail_body() {
        for failed in [false, true] {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            let context = register_context(&d, Some("full-rc-output"), None, PrincipalId::new());
            perform_with_rc_dir(&d, context, "full-output");
            let stdout = format!("stdout-first-{}-stdout-last", "音".repeat(3000));
            let stderr = format!("stderr-first-{}-stderr-last", "err".repeat(3000));
            let ending = if failed { "false" } else { "true" };
            install_rc_script_file(&d, "/config/rc/full-output/create/S00-output.kai",
                &format!("printf '%s' '{stdout}'; printf '%s' '{stderr}' >&2; {ending}")).await;
            let admission = admit(&d, context);
            crate::rc::run(&d, test_invocation("create", &admission), &caller_with_context(context))
                .await.unwrap();
            let blocks = d.block_store().block_snapshots(context).unwrap();
            let capture = blocks.iter().find(|block| block.kind == if failed { BlockKind::Error } else { BlockKind::Trace })
                .expect("rc output must be retained");
            assert!(capture.content.contains(&stdout), "complete stdout must survive rc capture (failed={failed})");
            assert!(capture.content.contains(&stderr), "complete stderr must survive rc capture (failed={failed})");
        }
    }

    #[test]
    fn rc_settlement_fault_retains_output_and_never_repeats_source() {
        crate::spawn_kaish_thread("rc-settlement-test", || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
                .block_on(async {
                    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
                    for column in ["result_json", "projected_at"] {
                        let d = std::sync::Arc::new(test_dispatcher_rc().await);
                        d.set_self_arc();
                        let context = register_context(&d, Some("rc-settlement-fault"), None, PrincipalId::new());
                        perform_with_rc_dir(&d, context, "settlement-fault");
                        install_rc_script_file(&d, "/config/rc/settlement-fault/create/S00-once.kai",
                            "kj block create --role system --kind text --content executed-once; while test ! -e /config/rc/release-output; do sleep 0.01; done; echo retained-after-storage-fault").await;
                        install_rc_script_file(&d, "/config/rc/settlement-fault/create/S10-later.kai",
                            "kj block create --role system --kind text --content later-must-not-run").await;
                        let admission = admit(&d, context);
                        let caller = caller_with_context(context);
                        let run = crate::rc::run(&d, test_invocation("create", &admission), &caller);
                        tokio::pin!(run);
                        let mut inspect = tokio::time::interval(std::time::Duration::from_millis(5));
                        tokio::time::timeout(std::time::Duration::from_secs(5), async {
                            loop {
                                tokio::select! {
                                    result = &mut run => panic!("rc ended before fault injection: {result:?}"),
                                    _ = inspect.tick() => {
                                        if block_contents_in(&d, context).iter().any(|body| body == "executed-once") { break; }
                                    }
                                }
                            }
                        }).await.expect("script must commit its effect before fault injection");
                        d.kernel_db().lock().conn_for_test_mut().authorizer(Some(move |auth: AuthContext<'_>| {
                            match auth.action {
                                AuthAction::Update { table_name: "rc_run_scripts", column_name } if column_name == column => Authorization::Deny,
                                _ => Authorization::Allow,
                            }
                        })).unwrap();
                        install_rc_script_file(&d, "/config/rc/release-output", "release").await;
                        let result = tokio::time::timeout(std::time::Duration::from_secs(3), &mut run).await.unwrap();
                        assert!(result.is_err(), "{column} fault must stop the lifecycle");
                        assert!(d.kernel().shutdown_runtime_worker().await.is_err(), "unsettled output must make shutdown fail");
                        d.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();
                        // Failed block journal writes roll back the in-memory document cleanly so
                        // settlement retry projects the retained output without re-running source.
                        d.kernel().shutdown_runtime_worker().await.expect("repair retries settlement without execution");
                        d.kernel().shutdown_runtime_worker().await.expect("settlement retry is idempotent");
                        let contents = block_contents_in(&d, context);
                        assert_eq!(contents.iter().filter(|body| *body == "executed-once").count(), 1);
                        assert_eq!(contents.iter().filter(|body| body.contains("retained-after-storage-fault")).count(), 1);
                        assert!(!contents.iter().any(|body| body == "later-must-not-run"));
                        let row = find_run_for_context(&d, context, "create").unwrap();
                        assert_eq!(row.outcome, Some(RcOutcome::Failed), "retry must preserve the lifecycle's failed settlement");
                    }
                });
        }).unwrap().join().unwrap();
    }

    fn check_rc_bookkeeping_admission(stage: &'static str) {
        crate::spawn_kaish_thread("rc-record-test", move || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
                .block_on(async move {
                    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
                    let d = std::sync::Arc::new(test_dispatcher_rc().await);
                    d.set_self_arc();
                    let context = register_context(&d, Some("rc-record-refusal"), None, PrincipalId::new());
                    perform_with_rc_dir(&d, context, "record-refusal");
                    install_rc_script_file(&d, "/config/rc/record-refusal/create/S00-mutation.kai",
                        "kj block create --role system --kind text --content must-not-execute-unrecorded").await;
                    let admission = admit(&d, context);
                    d.kernel_db().lock().conn_for_test_mut().authorizer(Some(move |auth: AuthContext<'_>| {
                        let denied = match auth.action {
                            AuthAction::Insert { table_name } => table_name == stage,
                            AuthAction::Update { table_name: "rc_runs", column_name: "script_count" } => stage == "script_count",
                            _ => false,
                        };
                        if denied { Authorization::Deny } else { Authorization::Allow }
                    })).unwrap();
                    let result = crate::rc::run(&d, test_invocation("create", &admission), &caller_with_context(context)).await;
                    d.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();
                    assert!(result.is_err(), "a {stage} write failure must be returned");
                    let blocks = d.block_store().block_snapshots(context).unwrap_or_default();
                    assert!(!blocks.iter().any(|block| block.content == "must-not-execute-unrecorded"),
                        "{stage} must be durable before source execution");
                });
        }).unwrap().join().unwrap();
    }

    #[test]
    fn rc_bookkeeping_start_failure_prevents_execution() { check_rc_bookkeeping_admission("rc_runs"); }

    #[test]
    fn rc_bookkeeping_count_failure_prevents_execution() { check_rc_bookkeeping_admission("script_count"); }

    #[test]
    fn rc_bookkeeping_body_failure_prevents_execution() { check_rc_bookkeeping_admission("script_bodies"); }

    #[test]
    fn rc_bookkeeping_script_failure_prevents_execution() { check_rc_bookkeeping_admission("rc_run_scripts"); }

    /// rc scripts learn who performs the context and which directory runs:
    /// `KJ_CHARACTER` and `KJ_RC_DIR`. `KJ_CONTEXT_TYPE` is not set.
    #[tokio::test]
    async fn rc_kai_receives_the_performer_and_the_directory() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-echo.kai",
            "echo \"character=$KJ_CHARACTER dir=$KJ_RC_DIR type=${KJ_CONTEXT_TYPE:-unset}\"").await;
        let performer = rc_dir_performer(&d.kernel_db().lock(), "test");
        let caller = console_caller(&d);
        let result = d
            .dispatch(&argv(&["context", "create", &performer, "--name", "ctx-vars"]), &caller)
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());

        let new_id = lookup_context_id(&d, "ctx-vars");
        let snapshots = d.block_store().block_snapshots(new_id).expect("snapshots");
        let trace = snapshots
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Trace)
            .expect("the echoing script must produce a trace block");
        assert!(
            trace.content.contains("character=rc-test dir=test type=unset"),
            "rc must carry the performer and its directory, and no context type, got: {}",
            trace.content
        );
    }

    /// A context's `--env` pairs reach its `create` scripts as shell
    /// variables, and a context made without the pair reads the default.
    #[tokio::test]
    async fn rc_create_sees_the_context_env_as_shell_variables() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-echo.kai",
            "echo \"chair=${KJ_CHAIR:-none} band=${KJ_BAND:-none}\"").await;
        let performer = rc_dir_performer(&d.kernel_db().lock(), "test");
        let caller = console_caller(&d);
        for (name, extra, expected) in [
            ("env-set", vec!["--env", "KJ_CHAIR=drums", "--env", "KJ_BAND=band"], "chair=drums band=band"),
            ("env-unset", vec![], "chair=none band=none"),
        ] {
            let mut args = vec!["context", "create", performer.as_str(), "--name", name];
            args.extend(extra);
            let result = d.dispatch(&argv(&args), &caller).await;
            assert!(result.is_ok(), "create failed: {}", result.message());
            let snapshots = d.block_store().block_snapshots(lookup_context_id(&d, name)).expect("snapshots");
            let trace = snapshots.iter().find(|b| b.kind == kaijutsu_types::BlockKind::Trace)
                .expect("the echoing script must produce a trace block");
            assert!(trace.content.contains(expected), "{name}: expected {expected:?}, got: {}", trace.content);
        }
    }

    /// The lifecycle runs the performer's rc directory, and the run records
    /// the directory that ran.
    #[tokio::test]
    async fn rc_runs_the_performers_directory() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/performed/create/S00-right.kai", "echo from-the-performer").await;
        let ctx = register_context(&d, Some("follows"), None, PrincipalId::new());
        perform_with_rc_dir(&d, ctx, "performed");

        let admission = admit(&d, ctx);
        crate::rc::run(&d, test_invocation("create", &admission), &caller_with_context(ctx)).await.unwrap();

        let contents = block_contents_in(&d, ctx);
        assert!(contents.iter().any(|c| c.contains("from-the-performer")), "{contents:?}");
        let run = find_run_for_context(&d, ctx, "create").unwrap();
        assert_eq!(run.rc_dir, "performed", "the run records the directory that ran");
        assert_eq!(run.outcome, Some(RcOutcome::Ok));
    }

    /// A context with no performer runs no rc: the run is recorded with no
    /// directory, no scripts, and a clean outcome, as an empty bucket is.
    #[tokio::test]
    async fn a_context_with_no_performer_runs_no_rc() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/coder/create/S99-must-not-run.kai", "echo ran-without-a-performer").await;
        let ctx = register_context(&d, Some("nobody"), None, PrincipalId::new());
        assert_eq!(d.kernel_db().lock().get_context(ctx).unwrap().unwrap().performer, None);

        let admission = admit(&d, ctx);
        crate::rc::run(&d, test_invocation("create", &admission), &caller_with_context(ctx)).await.unwrap();

        assert!(!block_contents_in(&d, ctx).iter().any(|c| c.contains("ran-without-a-performer")));
        let run = find_run_for_context(&d, ctx, "create").unwrap();
        assert_eq!((run.rc_dir.as_str(), run.script_count, run.outcome), ("", Some(0), Some(RcOutcome::Ok)));
    }

    /// An empty `rc_dir` names no directory: it is as unset as NULL.
    #[test]
    fn an_empty_rc_dir_is_unset() {
        let sheet = |rc_dir: Option<&str>| crate::kernel_db::CharacterRow {
            rc_dir: rc_dir.map(str::to_string), console_ctx: None, mcp_hub_ctx: None,
            principal_id: PrincipalId::new(), name: "blank".into(), created_at: 0,
            retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        };
        let error = performer_rc_dir(&sheet(Some(""))).unwrap_err();
        assert!(error.contains("kj character set 'blank' --rc '<dir>'"), "{error}");
        assert_eq!(performer_rc_dir(&sheet(Some("coder"))).unwrap(), "coder");
    }

    /// A performer with no rc directory fails the lifecycle loudly: the run
    /// is failed, and the context and the error name the character and the
    /// command that fixes it.
    #[tokio::test]
    async fn a_performer_with_no_rc_dir_fails_the_lifecycle_naming_the_fix() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let ctx = register_context(&d, Some("unset"), None, PrincipalId::new());
        let performer = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: None, console_ctx: None, mcp_hub_ctx: None,
            principal_id: performer, name: "dirless".into(), created_at: 0,
            retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        d.kernel_db().lock().update_performer(ctx, Some(performer)).unwrap();

        let admission = admit(&d, ctx);
        let error = crate::rc::run(&d, test_invocation("create", &admission), &caller_with_context(ctx)).await.unwrap_err();

        assert!(error.contains("dirless") && error.contains("kj character set 'dirless' --rc '<dir>'"), "{error}");
        let errors: Vec<_> = d.block_store().block_snapshots(ctx).unwrap().into_iter()
            .filter(|b| b.kind == BlockKind::Error).map(|b| b.content).collect();
        assert!(errors.iter().any(|e| e.contains("kj character set 'dirless' --rc '<dir>'")), "{errors:?}");
        let run = find_run_for_context(&d, ctx, "create").unwrap();
        assert_eq!(run.outcome, Some(RcOutcome::Failed));
    }

    /// The RC boot aesthetic (crates/kaijutsu-ansi/): an rc script that
    /// prints SGR-colored output lands a *clean* Trace block plus the span map
    /// and the original bytes. The standing invariant is asserted directly —
    /// `strip(original) == (content, style_spans)` — because it is what
    /// `kj block reproject` and the CI sweep both depend on.
    ///
    /// Note what the original is: the whole assembled block body, header lines
    /// included, not just the script's stdout. Span offsets address block
    /// content, so the transform has to run over the same string the block
    /// stores.
    #[tokio::test]
    async fn rc_kai_ansi_output_lands_clean_text_spans_and_provenance() {
        // `test_dispatcher_rc`, not `test_dispatcher`: provenance is a row in
        // the kernel db, and only the rc dispatcher's block store is DB-backed.
        // (A db-less store no-ops `store_provenance` — the same graceful
        // degradation a replica store gets — which would make this test assert
        // nothing about the row.)
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-color.kai", // A literal ESC byte in the script source — the classic
            // `[ OK ]`-in-green boot line, in miniature.
            "echo \"[ \u{1b}[32mOK\u{1b}[0m ] booted\"").await;
        let caller = console_caller(&d);
        let result = d
            .dispatch(&argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-color"]), &caller)
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());

        let new_id = lookup_context_id(&d, "ctx-color");
        let snapshots = d.block_store().block_snapshots(new_id).expect("snapshots");
        let trace = snapshots
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Trace)
            .expect("colored script must still produce a trace block");

        assert!(
            trace.content.contains("[ OK ] booted"),
            "block content must be the stripped projection, got: {:?}",
            trace.content
        );
        assert!(
            !trace.content.contains('\u{1b}'),
            "no escape byte may survive into block content: {:?}",
            trace.content
        );
        assert!(!trace.style_spans.is_empty(), "the green OK must produce at least one span");
        let tag = trace.provenance.as_ref().expect("styled block must carry a provenance tag");
        assert_eq!(tag.transform, kaijutsu_ansi::TRANSFORM_NAME);
        assert_eq!(tag.version, kaijutsu_ansi::PARSER_VERSION);

        let (version, original) = d
            .kernel_db()
            .lock()
            .get_block_provenance(&trace.id, kaijutsu_ansi::TRANSFORM_NAME)
            .expect("provenance query")
            .expect("a tagged block must have a row — record() writes the row first");
        assert_eq!(version, kaijutsu_ansi::PARSER_VERSION);
        assert!(
            original.contains(&0x1bu8),
            "the stored original must be the pre-strip bytes, escapes and all"
        );

        // The standing invariant.
        assert_eq!(
            kaijutsu_ansi::strip(&original),
            (trace.content.clone(), trace.style_spans.clone()),
            "strip(original) must reproduce (content, style_spans) exactly"
        );
    }

    /// The musician transport seam: `rc::run` must seed the
    /// extra vars into the `.kai` env so a `tick` script can read `$TICK` /
    /// `$PHRASE` / `$TEMPO` and compose the turn's transport report. Echoes the
    /// vars and asserts they round-trip through the captured Trace block.
    #[tokio::test]
    async fn rc_lifecycle_with_vars_seeds_kai_env() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-noop.kai", "true").await;
        install_rc_script_file(&d, "/config/rc/test/tick/S00-report.kai", "echo \"tick=$TICK phrase=$PHRASE tempo=$TEMPO\"")
        .await;
        let caller = console_caller(&d);
        let result = d
            .dispatch(&argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-tick"]), &caller)
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        let new_id = lookup_context_id(&d, "ctx-tick");

        let vars: std::collections::HashMap<String, String> = [
            ("TICK".to_string(), "128".to_string()),
            ("PHRASE".to_string(), "8".to_string()),
            ("TEMPO".to_string(), "120".to_string()),
        ]
        .into_iter()
        .collect();
        let admission = admit(&d, new_id);
        crate::rc::run(
            &d,
            crate::rc::RcInvocation {
                vars: vars.clone(),
                ..test_invocation("tick", &admission)
            },
            &caller,
        )
            .await
            .expect("tick lifecycle");

        let snapshots = d.block_store().block_snapshots(new_id).expect("snapshots");
        let trace = snapshots
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Trace)
            .expect("the echoing tick script produced a trace block");
        assert!(
            trace.content.contains("tick=128 phrase=8 tempo=120"),
            "heartbeat vars must reach the .kai env, got: {}",
            trace.content
        );
    }

    // The kernel accepts just one beat ingress. Install it on a fresh dispatcher
    // so the notes read and the score timeline share tick 100 without a live clock.
    fn attach_tick_input(d: &KjDispatcher) {
        use crate::hyoushigi::{BeatRequest, TrackSnapshot};

        let now_ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64;
        let anchor = now_ns - 250_000_000;
        let (tx, mut rx) = crate::hyoushigi::BeatIngress::with_capacity(64);
        assert!(d.kernel().set_beat_ingress(tx), "the test owns the beat ingress");
        let snapshot = TrackSnapshot {
            id: kaijutsu_types::TrackId::new("jam").unwrap(), score_context: kaijutsu_types::ContextId::new(), playing: true,
            playhead: 100, period: std::time::Duration::from_millis(500), beats_per_phrase: 8, beat_count: 100,
            last_epoch_ns: anchor, clock_kind: "modeled".into(), attached: vec![],
        };
        tokio::spawn(async move {
            while let Some(request) = rx.recv().await {
                if let BeatRequest::Snapshot { reply } = request { let _ = reply.send(vec![snapshot.clone()]); }
            }
        });
        let principal = kaijutsu_types::PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: None, console_ctx: None, mcp_hub_ctx: None, principal_id: principal, name: "audio/test".into(),
            created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<crate::audio_nodes::AudioRequest>(8);
        d.kernel().audio_nodes().write().attach("audio/test", "one", principal, sender).unwrap();
        tokio::spawn(async move {
            while let Some(request) = receiver.recv().await {
                let reply = match request.action.as_str() {
                    "inventory" => serde_json::json!({"ports": [{"address": "36:0", "client_name": "KeyStep Pro"}],
                        "sources": [{"address": "36:0", "generation": "00000000-0000-0000-0000-000000000036", "listening": true, "retained_events": 9, "covered_seconds": 600.0}]}),
                    "midi_window" => {
                        let params: serde_json::Value = serde_json::from_slice(&request.params).unwrap();
                        // Transcribe [92, 100), fetching two more bars for held notes.
                        assert_eq!(params["start_ns"], anchor - 8_000_000_000);
                        assert_eq!(params["end_ns"], anchor);
                        serde_json::json!({"lost": 0, "events": [
                            {"epoch_ns": anchor - 1_000_000_000, "bytes": [0x90, 60, 100]},
                            {"epoch_ns": anchor - 500_000_000, "bytes": [0x80, 60, 0]}]})
                    }
                    other => panic!("unexpected audio request: {other}"),
                };
                let _ = request.reply.send(Ok(serde_json::to_vec(&reply).unwrap()));
            }
        });
    }

    #[tokio::test]
    async fn shipped_musician_tick_sends_the_previous_midi_phrase_to_the_player() {
        use crate::llm::{MockClient, Provider};
        use kaijutsu_types::{BlockKind, ContentType, Role, Status, Tick, TrackId};

        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        let root = register_root_context(&d);
        let name = rc_performer(&d, "musician");
        let performer = d.kernel_db().lock().get_character_by_name(&name).unwrap().unwrap().principal_id;
        let ctx = register_context_with_model(&d, Some("player"), Some(root), performer, &["model"]);
        d.block_store().create_document(ctx, crate::DocKind::Conversation, None).unwrap();
        d.block_store().insert_block_as(ctx, None, None, Role::System, BlockKind::Text,
            "Play the next phrase.", Status::Done, ContentType::Plain, Some(performer)).unwrap();
        let (mock, sent) = MockClient::new("X:1\nK:C\nCDEF|\n").recording_sent_messages();
        d.kernel().llm().write().await.register("mock", std::sync::Arc::new(Provider::Mock(mock)));
        let timeline = d.kernel().arm_track_timeline(
            TrackId::new("jam").unwrap(),
            kaijutsu_hyoushigi::TickClock { ticks_per_sec: 2.0, ..Default::default() },
            Tick::new(100),
        );
        attach_tick_input(&d);
        let vars = [
            ("KJ_TRACK", "jam"), ("KJ_TICK", "100"), ("KJ_PHRASE_BEATS", "8"),
            ("KJ_PHRASE", "12"), ("KJ_TEMPO", "120"), ("KJ_HEARD", "[]"),
            ("KJ_LEAD_BEATS", "0"), ("KJ_OPEN_WORK", "0"),
            ("KJ_LISTEN_INPUT", "audio/test"), ("KJ_LISTEN_INPUT_SOURCE", "keystep"),
        ].into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let admission = admit(&d, ctx);
        crate::rc::run(&d, RcInvocation { vars, ..test_invocation("tick", &admission) }, &performer_caller(&d, ctx))
            .await.expect("run the shipped musician tick");

        let work = timeline.lock().statuses();
        assert_eq!(work.len(), 1);
        assert_eq!((work[0].admitted_at, work[0].start), (Tick::new(100), Tick::new(108)));
        wait_for("the player turn to finish", || !d.kernel().turn_in_flight(ctx)).await;
        let calls = sent.lock();
        assert_eq!(calls.len(), 1);
        let prompt = calls[0].iter().filter(|m| m.role == crate::llm::Role::User)
            .filter_map(|m| m.as_text()).find(|text| text.contains("Commit at tick"))
            .expect("the self-drive prompt reached the player");
        assert!(prompt.contains("Commit at tick 108. Transport: tick 100,"), "{prompt}");
        // Tick 98 is six beats into [92, 100): a bar and two beats of rest before C.
        assert!(prompt.contains(concat!(
            "The human just played (last 2 bars; for listening only, keep your own chair header):\n",
            "X:1\nT:jam bars 24\nM:4/4\nL:1/16\nK:C\nz16 | z8 C4 z4 |\n",
            "Feel: ff, sparse, all on the grid.",
        )), "{prompt}");
    }

    #[tokio::test]
    async fn the_shipped_ticks_input_block_adds_the_human_notes_and_reports_a_failed_read() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let tick = crate::seed_scripts::seed_body("/config/rc/musician/tick/S10-drive.kai").expect("tick script");
        let start = tick.find("if test -n \"${KJ_LISTEN_INPUT:-}\"").expect("the input block");
        let end = start + tick[start..].find("\nfi\n").expect("the block's end") + 4;
        let script = format!("bars=2\nextra=\"\"\nnotes_failed=\"\"\n{}\necho \"extra=[$extra]\"\necho \"failed=[$notes_failed]\"\n", &tick[start..end]);
        install_rc_script_file(&d, "/config/rc/test/create/S00-noop.kai", "true").await;
        install_rc_script_file(&d, "/config/rc/test/tick/S00-input.kai", &script).await;
        let caller = console_caller(&d);
        let result = d.dispatch(&argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-input"]), &caller).await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        let ctx = lookup_context_id(&d, "ctx-input");
        attach_tick_input(&d);

        let run = |source: &str| {
            let vars: std::collections::HashMap<String, String> = [
                ("KJ_TRACK", "jam"), ("KJ_TICK", "100"), ("KJ_PHRASE_BEATS", "8"),
                ("KJ_LISTEN_INPUT", "audio/test"), ("KJ_LISTEN_INPUT_SOURCE", source),
            ].into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            let admission = admit(&d, ctx);
            let d = d.clone();
            let caller = caller.clone();
            async move {
                crate::rc::run(&d, crate::rc::RcInvocation { vars, ..test_invocation("tick", &admission) }, &caller).await.expect("tick lifecycle");
                let traces: Vec<String> = d.block_store().block_snapshots(ctx).unwrap().into_iter()
                    .filter(|b| b.kind == kaijutsu_types::BlockKind::Trace).map(|b| b.content).collect();
                traces.last().cloned().expect("a trace")
            }
        };
        let heard = run("keystep").await;
        assert!(heard.contains("The human just played (last 2 bars; for listening only, keep your own chair header):\nX:"), "{heard}");
        assert!(heard.contains("failed=[]"), "{heard}");
        let missed = run("jdxi").await;
        assert!(!missed.contains("The human just played"), "{missed}");
        assert!(missed.contains("no listening MIDI source matches 'jdxi'") && missed.contains("36:0"), "a failed read is kept for the report: {missed}");
    }

    /// An rc lifecycle runs outside any turn (`invocation.rs`), so even when
    /// triggered from inside a turn it must not leak the caller's `KJ_TURN`.
    #[tokio::test]
    async fn an_rc_lifecycle_clears_the_callers_turn() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-turn.kai", "echo \"turn=${KJ_TURN:-none}\"").await;
        let mut caller = console_caller(&d);
        caller.inv.turn = Some(kaijutsu_types::TurnId::new());
        let result = d
            .dispatch(&argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-rc-turn"]), &caller)
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        let new_id = lookup_context_id(&d, "ctx-rc-turn");
        let snapshots = d.block_store().block_snapshots(new_id).expect("snapshots");
        let trace = snapshots
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Trace)
            .expect("the echoing create script produced a trace block");
        assert!(
            trace.content.contains("turn=none"),
            "rc lifecycle must not carry the caller's turn, got: {}",
            trace.content
        );
    }

    /// Non-vacuity guard for the seam above: with NO extra vars, the same script
    /// sees empty `$TICK`/`$PHRASE`/`$TEMPO` — proving the assertion pins the
    /// seeding, not an always-populated env.
    #[tokio::test]
    async fn rc_lifecycle_without_vars_leaves_heartbeat_empty() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-noop.kai", "true").await;
        install_rc_script_file(&d, "/config/rc/test/tick/S00-report.kai", "echo \"tick=$TICK phrase=$PHRASE tempo=$TEMPO\"")
        .await;
        let caller = console_caller(&d);
        let result = d
            .dispatch(&argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-novars"]), &caller)
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        let new_id = lookup_context_id(&d, "ctx-novars");

        // The plain lifecycle (no extra vars) leaves the heartbeat unset.
        let admission = admit(&d, new_id);
        crate::rc::run(
            &d,
            test_invocation("tick", &admission),
            &caller,
        )
            .await
            .expect("tick lifecycle");

        let snapshots = d.block_store().block_snapshots(new_id).expect("snapshots");
        let trace = snapshots
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Trace)
            .expect("the echoing tick script produced a trace block");
        assert!(
            trace.content.contains("tick= phrase= tempo="),
            "without seeded vars the heartbeat must be empty, got: {}",
            trace.content
        );
    }

    /// Lifecycle Trace diagnostics retain context-creator attribution.
    #[tokio::test]
    async fn rc_kai_trace_block_is_authored_by_context_owner_not_caller() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-noop.kai", "true").await;
        install_rc_script_file(&d, "/config/rc/test/tick/S00-report.kai", "echo \"the beat goes on\"")
        .await;

        let owner = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-owned-kai"]),
                &owner,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        let new_id = lookup_context_id(&d, "ctx-owned-kai");

        let visitor = console_caller(&d);
        assert_ne!(
            owner.inv.principal_id, visitor.inv.principal_id,
            "fixture must use two distinct principals or the assertion is vacuous"
        );

        let admission = admit(&d, new_id);
        crate::rc::run(
            &d,
            test_invocation("tick", &admission),
            &visitor,
        )
            .await
            .expect("tick lifecycle");

        let snapshots = d.block_store().block_snapshots(new_id).expect("snapshots");
        let trace = snapshots
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Trace)
            .expect("the echoing script produced a trace block");
        assert_eq!(
            trace.id.principal_id, owner.inv.principal_id,
            "rc Trace block must belong to the context owner"
        );
        assert_ne!(
            trace.id.principal_id, visitor.inv.principal_id,
            "rc Trace block must NOT be smeared with the triggering caller"
        );
    }

    // Runs an rc lifecycle; use the production rc stack.
    #[test]
    fn rc_nested_context_answers_to_the_lead_and_the_lead_reviews_it() {
        crate::on_rc_thread(rc_nested_context_answers_to_the_lead_and_the_lead_reviews_it_body);
    }

    async fn rc_nested_context_answers_to_the_lead_and_the_lead_reviews_it_body() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-spawn-coder.kai", "kj context create coder --name child-work")
        .await;
        install_rc_script_file(&d, "/config/rc/child/create/S00-noop.kai", "true")
        .await;

        let mut caller = console_caller(&d);
        let lead = PrincipalId::new();
        let coder = PrincipalId::new();
        // The console caller is a live character already (`console_caller`).
        for (principal_id, name, dir) in [
            (lead, "lead", "test"),
            (coder, "coder", "child"),
        ] {
            d.kernel_db()
                .lock()
                .insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some(dir.into()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id,
                    name: name.into(),
                    created_at: 0,
                    retired_at: None,
                    handoff_ctx: None, root_ctx: None, root: false,
                })
                .expect("insert live character");
        }
        // Amy performs the console the lead's work is created from.
        d.kernel_db().lock().update_performer(caller.inv.context_id.unwrap(), Some(caller.inv.principal_id)).unwrap();
        caller.inv.actor_id = lead;
        caller.inv.reviewer_id = Some(caller.inv.principal_id);

        let result = d
            .dispatch(
                &argv(&["context", "create", "lead", "--name", "lead-work"]),
                &caller,
            )
            .await;
        assert!(result.is_ok(), "parent create failed: {}", result.message());

        let child_id = lookup_context_id(&d, "child-work");
        let child = d
            .kernel_db()
            .lock()
            .get_context(child_id)
            .expect("read child")
            .expect("rc created child context");
        assert_eq!(child.created_by, caller.inv.principal_id, "Ann requested the work");
        assert_eq!(child.performer, Some(coder));
        let lead_work = lookup_context_id(&d, "lead-work");
        let supervisor = d.kernel_db().lock().supervisor_of(child_id).unwrap();
        assert_eq!(supervisor, Some(lead_work), "the lead's context is its coder's senpai");
        assert_eq!(
            d.kernel().resolve_context_review(child_id).await.unwrap().reviewer.principal_id,
            lead,
            "the child is accountable to the context the lead created it from, so the lead reviews it",
        );
    }

    /// Failure blocks are the loudest thing rc writes, so they are the worst
    /// place to name the wrong principal — a reader chasing "who broke this
    /// context" would find the visitor.
    #[tokio::test]
    async fn rc_failure_block_is_authored_by_context_owner_not_caller() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-noop.kai", "true").await;
        install_rc_script_file(&d, "/config/rc/test/tick/S00-broken.zzz", "this extension has no handler")
        .await;
        // `.zzz` is filtered out by the loader; use a `.kai` that exits nonzero
        // to reach the failure path through a supported extension.
        install_rc_script_file(&d, "/config/rc/test/tick/S01-fail.kai", "exit 3")
        .await;

        let owner = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-owned-fail"]),
                &owner,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        let new_id = lookup_context_id(&d, "ctx-owned-fail");

        let visitor = console_caller(&d);
        assert_ne!(owner.inv.principal_id, visitor.inv.principal_id);

        let admission = admit(&d, new_id);
        crate::rc::run(
            &d,
            test_invocation("tick", &admission),
            &visitor,
        )
            .await
            .expect("tick lifecycle");

        let snapshots = d.block_store().block_snapshots(new_id).expect("snapshots");
        let failure = snapshots
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Error)
            .expect("the failing script produced an error block");
        assert_eq!(
            failure.id.principal_id, owner.inv.principal_id,
            "rc failure block must belong to the context owner"
        );
        assert_ne!(
            failure.id.principal_id, visitor.inv.principal_id,
            "rc failure block must NOT be smeared with the triggering caller"
        );
    }

    /// Helper: seed a child context with one block so the default hydration
    /// marker (`last_block_id`) resolves, then run the fork lifecycle with the
    /// given fork kind against the REAL shipped musician fork-hydrate script.
    /// Returns the child's hydration policy after the lifecycle.
    async fn run_musician_fork_hydrate(
        fork_kind: ForkKind,
    ) -> (
        std::sync::Arc<KjDispatcher>,
        ContextId,
        Option<(kaijutsu_types::BlockId, u32)>,
    ) {
        // Arc + set_self_arc so the .kai script can reach the `kj` builtin
        // (the script runs `kj context hydrate`); see `rc_kai_can_call_kj`.
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        // Install the real shipped script under a test type so the fork verb
        // dispatches it — pins the test to the actual seeded body, not a copy.
        install_rc_script_file(
            &d,
            "/config/rc/test/fork/S40-hydrate.kai",
            include_str!("../../../../assets/defaults/rc/musician/fork/S40-hydrate.kai"),
        )
        .await;

        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        let child = register_context(&d, Some("child"), Some(parent), principal);
        perform_with_rc_dir(&d, child, "test");
        // The child needs a block for the default prefix marker to resolve.
        d.block_store()
            .create_document(child, crate::DocKind::Conversation, None)
            .unwrap();
        d.block_store()
            .insert_block_as(
                child,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "seed".to_string(),
                Status::Done,
                ContentType::Plain,
                Some(principal),
            )
            .unwrap();

        let caller = caller_with_context(child);
        let admission = admit(&d, child);
        crate::rc::run(
            &d,
            crate::rc::RcInvocation {
                parent: Some(parent),
                fork_kind: Some(fork_kind),
                ..test_invocation("fork", &admission)
            },
            &caller,
        )
            .await
            .expect("fork lifecycle");
        // The script must not have errored (e.g. a denied/failed `kj` call).
        assert!(
            !block_kinds_in(&d, child).contains(&BlockKind::Error),
            "fork-hydrate script errored: {:?}",
            block_contents_in(&d, child)
        );
        let policy = d.kernel_db().lock().get_hydration_policy(child).unwrap();
        (d, child, policy)
    }

    /// A THIN fork (shallow) is the player-spawn path: the fork-hydrate script
    /// re-establishes the window on the lean child (it would otherwise drive at
    /// tempo with full history — the create-side script doesn't run on fork).
    #[tokio::test]
    async fn musician_fork_hydrate_windows_a_thin_fork() {
        let (_d, _child, policy) = run_musician_fork_hydrate(ForkKind::Filtered).await;
        match policy {
            Some((_marker, window)) => assert_eq!(window, 16, "thin fork gets the --window 16 guard"),
            None => panic!("a thin (shallow) fork must set a hydration window"),
        }
    }

    /// A FULL fork (regular `kj fork`) is the take-it-all / new-KV-cache path,
    /// not a player spawn, so the script sets no window on it. The kernel may:
    /// a parent's window carries over, and a fork attached to a track gets the
    /// default. This child has neither.
    #[tokio::test]
    async fn musician_fork_hydrate_skips_a_full_clone() {
        let (_d, _child, policy) = run_musician_fork_hydrate(ForkKind::Full).await;
        assert!(
            policy.is_none(),
            "the script must set no window on a full clone; got {policy:?}"
        );
    }

    #[tokio::test]
    async fn rc_kai_silent_success_inserts_no_trace_block() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-silent.kai", "true").await;
        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-silent"]),
                &caller,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());

        let new_id = lookup_context_id(&d, "ctx-silent");
        let kinds = block_kinds_in(&d, new_id);
        assert!(
            !kinds.contains(&kaijutsu_types::BlockKind::Trace),
            "silent script must not produce trace block, got kinds: {kinds:?}"
        );
    }

    /// Trace blocks have `Role::System` but `BlockKind::Trace` — the
    /// hydrator must skip them so the model never sees rc operator
    /// telemetry. (Belt-and-suspenders against a future regression that
    /// widens the System-role carve-out to all kinds.)
    #[tokio::test]
    async fn rc_kai_trace_block_is_hidden_from_llm_hydrate() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-echo.kai", "echo MODEL_MUST_NOT_SEE_THIS").await;
        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-hidden"]),
                &caller,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());

        let new_id = lookup_context_id(&d, "ctx-hidden");
        let snapshots = d.block_store().block_snapshots(new_id).expect("snapshots");
        // Sanity: the trace block exists in the document.
        assert!(
            snapshots
                .iter()
                .any(|b| b.kind == kaijutsu_types::BlockKind::Trace
                    && b.content.contains("MODEL_MUST_NOT_SEE_THIS")),
            "trace block with sentinel must exist in document"
        );
        // The hydrator must not surface it.
        let msgs = crate::llm::hydrate_from_blocks(&snapshots);
        for m in &msgs {
            let rendered = format!("{:?}", m);
            assert!(
                !rendered.contains("MODEL_MUST_NOT_SEE_THIS"),
                "trace content leaked into hydrated message: {rendered}"
            );
        }
    }

    /// End-to-end: a slow rc `.kai` script must time out, terminate any
    /// running child, and land a failure block — without hanging the
    /// `context create` RPC reply. Exercises the full chain:
    ///   `kaijutsu_types::TimeoutPolicy`
    ///     → `Kernel::timeouts()`
    ///     → `EmbeddedKaish::with_identity` (kaish KernelConfig::request_timeout)
    ///     → `run_kai_script` (per-call ExecuteOptions::with_timeout)
    ///     → `kaish::Kernel::execute_with_options` (124 + wait_or_kill)
    ///     → `insert_rc_failure_block`.
    #[tokio::test]
    async fn rc_kai_script_timeout_inserts_failure_block() {
        let policy = kaijutsu_types::TimeoutPolicy {
            rc_script_timeout: std::time::Duration::from_millis(150),
            ..Default::default()
        };
        let d = std::sync::Arc::new(test_dispatcher_with_timeouts(policy).await);
        d.set_self_arc();

        // Sleep well past the 150ms bound so the timeout MUST fire. The
        // kaish `sleep` builtin honors `ctx.cancel`, so the timer-induced
        // cancel surfaces as exit 130; the kernel then maps the elapsed
        // timeout to exit 124 with a "timed out" message in stderr.
        install_rc_script_file(&d, "/config/rc/test/create/S00-slow.kai", "sleep 10").await;

        let caller = console_caller(&d);
        let started = std::time::Instant::now();
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-slow"]),
                &caller,
            )
            .await;
        let elapsed = started.elapsed();

        // Context creation succeeded (rc failures don't block creation —
        // the new context is "alive but degraded" per the SysV-style
        // semantics documented in lifecycle.rs).
        assert!(
            result.is_ok(),
            "context create should succeed even when rc script times out: {}",
            result.message()
        );

        // Did NOT block 10 seconds waiting for sleep — the timeout cut in.
        // Generous upper bound to absorb CI jitter; the actual budget is ~150ms.
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "rc timeout must not block context create: elapsed={:?}",
            elapsed
        );

        // The new context now carries an Error block describing the timeout.
        let new_id = lookup_context_id(&d, "ctx-slow");
        let snapshots = d
            .block_store()
            .block_snapshots(new_id)
            .expect("block_snapshots");
        let error_blocks: Vec<_> = snapshots
            .iter()
            .filter(|b| b.kind == kaijutsu_types::BlockKind::Error)
            .collect();
        assert_eq!(
            error_blocks.len(),
            1,
            "expected exactly one error block, got {}: kinds={:?}",
            error_blocks.len(),
            snapshots.iter().map(|b| b.kind).collect::<Vec<_>>()
        );
        let body = &error_blocks[0].content;
        assert!(
            body.contains("S00-slow.kai") || body.contains("slow"),
            "error block should reference the failing script path: {body}"
        );
        assert!(
            body.to_lowercase().contains("timed out") || body.contains("124"),
            "error block should mention timeout (exit 124 or 'timed out'): {body}"
        );
    }

    // Runs an rc lifecycle; use the production rc stack.
    #[test]
    fn rc_kai_can_call_kj() {
        crate::on_rc_thread(rc_kai_can_call_kj_body);
    }

    async fn rc_kai_can_call_kj_body() {
        // .kai scripts get `kj` registered when the dispatcher's
        // self-Arc is wired. Without `set_self_arc`, the test
        // dispatcher's scripts still run but can't reach kj.
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();

        // Script asserts overlay vars are populated and that `kj` is
        // callable. Exit 0 → no error block; non-zero → error block.
        install_rc_script_file(&d, "/config/rc/test/create/S00-introspect.kai", "[[ -n \"$KJ_CONTEXT\" ]] && [[ -n \"$KJ_VERB\" ]] && kj context list").await;
        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-kj"]),
                &caller,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());

        let new_id = lookup_context_id(&d, "ctx-kj");
        let kinds = block_kinds_in(&d, new_id);
        assert!(
            !kinds.contains(&kaijutsu_types::BlockKind::Error),
            ".kai with kj invocation must exit 0 — got error block; kinds: {kinds:?}"
        );
    }

    /// The rc directory `nonexistent` (`/config/rc/nonexistent/`) has no
    /// `create/` verb directory at all under `test_dispatcher()`'s
    /// host-backed `LocalBackend` mount. A directory whose create bucket is
    /// missing would bind no loadout, so `context create` refuses before
    /// committing a row — an absent-directory create bucket and an empty one
    /// (`context_create_refuses_an_empty_create_directory`) are the same
    /// shape from here.
    #[tokio::test]
    async fn context_create_refuses_a_type_with_no_create_directory() {
        use crate::vfs::VfsOps;
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel()
            .vfs()
            .mkdir(std::path::Path::new("/config/rc/nonexistent"), 0o755)
            .await
            .expect("an rc bucket with no verbs");
        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "nonexistent").as_str(), "--name", "ctx-empty"]),
                &caller,
            )
            .await;
        assert!(
            !result.is_ok(),
            "a directory with no create directory must refuse: {}",
            result.message()
        );
        assert!(
            result.message().contains("nonexistent"),
            "the refusal must name the rejected type: {}",
            result.message()
        );
        assert!(
            result.message().contains("/config/rc/nonexistent/create"),
            "the refusal must name the expected bucket path: {}",
            result.message()
        );
        assert!(
            result.message().contains("rc reseed"),
            "the refusal must name the fix: {}",
            result.message()
        );
        assert!(
            d.kernel_db().lock().find_context_by_label("ctx-empty").unwrap().is_none(),
            "a refused create must not commit a context"
        );
    }

    /// The run log records how many scripts the run intended to execute, so
    /// a reader can tell a run that stopped early from one where a script
    /// failed. Both outcomes are `Failed`; only the count separates them.
    #[tokio::test]
    async fn rc_run_records_intended_script_count() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/counted/create/S00-one.kai", r#"kj block create --role system --kind text --content-type text/markdown --content 'first'"#).await;
        install_rc_script_file(&d, "/config/rc/counted/create/S10-two.kai", r#"kj block create --role system --kind text --content-type text/markdown --content 'second'"#).await;

        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "counted").as_str(), "--name", "ctx-counted"]),
                &caller,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());

        let new_id = lookup_context_id(&d, "ctx-counted");
        let run = find_run_for_context(&d, new_id, "create").expect("run row");
        assert_eq!(run.outcome, Some(RcOutcome::Ok));
        assert_eq!(
            run.script_count,
            Some(2),
            "the run log must say how many scripts were intended"
        );
    }

    /// A `create` verb directory that exists but holds zero scripts is the
    /// same "would commit an inert context" shape as no directory at all
    /// (`context_create_refuses_a_type_with_no_create_directory`): `context
    /// create` refuses before committing a row rather than running an empty
    /// lifecycle and reporting a zero-of-zero "complete" run.
    #[tokio::test]
    async fn context_create_refuses_an_empty_create_directory() {
        use crate::vfs::VfsOps;
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let vfs = d.kernel().vfs();
        vfs.mkdir(std::path::Path::new("/config/rc/nothinghere"), 0o755)
            .await
            .expect("an rc bucket");
        vfs.mkdir(std::path::Path::new("/config/rc/nothinghere/create"), 0o755)
            .await
            .expect("an empty create verb");
        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "nothinghere").as_str(), "--name", "ctx-zero"]),
                &caller,
            )
            .await;
        assert!(
            !result.is_ok(),
            "an empty create bucket must refuse: {}",
            result.message()
        );
        assert!(
            result.message().contains("/config/rc/nothinghere/create"),
            "the refusal must name the expected bucket path: {}",
            result.message()
        );
        assert!(
            d.kernel_db().lock().find_context_by_label("ctx-zero").unwrap().is_none(),
            "a refused create must not commit a context"
        );
    }

    /// A noncanonical .kai filename fails discovery before any script runs.
    #[tokio::test]
    async fn rc_non_canonical_script_name_fails_the_verb() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(
            &d,
            "/config/rc/stray/create/S00-benign.kai",
            "echo would-run",
        )
        .await;
        // The shape that prompted this: a hook body parked beside its
        // installer, named so it is data rather than a script.
        install_rc_script_file(&d, "/config/rc/stray/create/guard.hook.kai", "exit 0").await;

        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "stray").as_str(), "--name", "ctx-stray"]),
                &caller,
            )
            .await;
        assert!(!result.is_ok(), "invalid discovery must report partial completion: {}", result.message());
        assert!(result.message().contains("committed"), "{}", result.message());

        let new_id = lookup_context_id(&d, "ctx-stray");
        let kinds = block_kinds_in(&d, new_id);
        assert_eq!(
            kinds,
            vec![kaijutsu_types::BlockKind::Error],
            "the verb records its failure without running any script"
        );
        assert!(block_contents_in(&d, new_id).iter().any(|body| body.contains("guard.hook.kai")));

        let run = find_run_for_context(&d, new_id, "create").expect("run row");
        assert_eq!(
            run.outcome,
            Some(RcOutcome::Failed),
            "a non-canonical script name is a failed run, not a silent skip"
        );
    }

    /// Non-executable data files do not participate in lifecycle dispatch.
    #[tokio::test]
    async fn rc_ignores_files_that_are_not_scripts() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/inert/create/S00-real.kai", r#"kj block create --role system --kind text --content-type text/markdown --content 'the real script'"#).await;
        install_rc_script_file(&d, "/config/rc/inert/create/README.txt", "notes").await;

        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "inert").as_str(), "--name", "ctx-inert"]),
                &caller,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());

        let new_id = lookup_context_id(&d, "ctx-inert");
        let run = find_run_for_context(&d, new_id, "create").expect("run row");
        assert_eq!(run.outcome, Some(RcOutcome::Ok));
        assert_eq!(
            d.block_store().block_snapshots(new_id).unwrap().into_iter()
                .filter(|b| b.kind == BlockKind::Text).map(|b| b.content).collect::<Vec<_>>(),
            vec!["the real script".to_string()],
            "the .kai script runs and the data file is ignored"
        );
    }

    #[tokio::test]
    async fn rc_script_failure_inserts_error_block_continues() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        // S00 returns non-zero; S10 is benign.
        install_rc_script_file(&d, "/config/rc/test/create/S00-fail.kai", "exit 17").await;
        install_rc_script_file(&d, "/config/rc/test/create/S10-after.kai", r#"kj block create --role system --kind text --content-type text/markdown --content 'ran-after-failure'"#).await;

        let caller = console_caller(&d);
        let result = d
            .dispatch(&argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-mixed"]), &caller)
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());

        let new_id = lookup_context_id(&d, "ctx-mixed");
        let kinds = block_kinds_in(&d, new_id);
        let contents = block_contents_in(&d, new_id);

        assert!(
            kinds.contains(&kaijutsu_types::BlockKind::Error),
            "S00 failure must produce Error block, got kinds: {kinds:?}"
        );
        assert!(
            contents.iter().any(|c| c.contains("ran-after-failure")),
            "S10 must run after S00 fails, got contents: {contents:?}"
        );
        // Sanity: the error content should mention the failing path.
        assert!(
            contents
                .iter()
                .any(|c| c.contains("test/create/S00-fail.kai")),
            "error block should reference rc path, got: {contents:?}"
        );
    }

    #[tokio::test]
    async fn rc_attach_fires_scripts_on_target() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        // The script authors its instruction on the target.
        install_rc_script_file(&d, "/config/rc/test/attach/S00-banner.kai", r#"kj block create --role system --kind text --content-type text/markdown --content 'attach-banner-content'"#).await;

        let principal = PrincipalId::new();
        let target = register_context(&d, Some("attach-target"), None, principal);
        perform_with_rc_dir(&d, target, "test");

        let caller = caller_with_context(target);
        let admission = admit(&d, target);
        let res = crate::rc::run(
            &d,
            test_invocation("attach", &admission),
            &caller,
        )
            .await;
        assert!(res.is_ok(), "attach lifecycle should succeed, got: {res:?}");

        let contents = block_contents_in(&d, target);
        assert!(
            contents.iter().any(|c| c.contains("attach-banner-content")),
            "attach script must author its instruction; got: {contents:?}"
        );
    }

    #[tokio::test]
    async fn admitted_lifecycle_finishes_its_snapshot_after_archive() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let target = register_context(&d, Some("admitted-then-archived"), None, principal);
        perform_with_rc_dir(&d, target, "archive-race");
        for (order, marker) in [("S00", "first"), ("S10", "second")] {
            install_rc_script_file(&d,
                &format!("/config/rc/archive-race/tick/{order}-marker.kai"),
                &format!("kj block create --role system --kind text --content '{marker}'"),
            ).await;
        }
        let admission = admit(&d, target);
        d.kernel_db().lock().archive_context(target).unwrap();

        crate::rc::run(&d, test_invocation("tick", &admission), &caller_with_context(target))
            .await.expect("accepted lifecycle survives later archive");

        let contents = block_contents_in(&d, target);
        assert!(contents.iter().any(|content| content == "first"), "{contents:?}");
        assert!(contents.iter().any(|content| content == "second"), "{contents:?}");
        let run = find_run_for_context(&d, target, "tick").expect("durable lifecycle run");
        assert_eq!(run.script_count, Some(2));
        assert_eq!(run.outcome, Some(RcOutcome::Ok));
    }

    #[tokio::test]
    async fn rc_recursion_guard_caps_depth() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-noop.kai", r#"kj block create --role system --kind text --content-type text/markdown --content 'would-run'"#).await;
        let mut caller = console_caller(&d);
        caller.inv.rc_depth = MAX_RC_DEPTH; // simulate already-deep invocation

        // Construct a fresh context manually via the dispatch path.
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-recur"]),
                &caller,
            )
            .await;
        assert!(result.is_ok());
        let new_id = lookup_context_id(&d, "ctx-recur");
        let kinds = block_kinds_in(&d, new_id);
        // Recursion guard fires: error block, no instruction block.
        assert!(
            kinds.contains(&kaijutsu_types::BlockKind::Error),
            "guard should insert Error block, got: {kinds:?}"
        );
        let contents = block_contents_in(&d, new_id);
        assert!(
            !contents.iter().any(|c| c.contains("would-run")),
            "guarded run must not insert an instruction block, got: {contents:?}"
        );
    }

    /// Count blocks whose content contains `needle`.
    fn count_blocks_containing(d: &KjDispatcher, ctx: ContextId, needle: &str) -> usize {
        block_contents_in(d, ctx)
            .iter()
            .filter(|c| c.contains(needle))
            .count()
    }

    #[tokio::test]
    async fn rc_drift_pull_inserts_drift_then_runs_script() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        // .kai script asserts overlay vars look right for a Pull drift.
        // No `kj` calls — so set_self_arc is unnecessary.
        install_rc_script_file(&d, "/config/rc/test/drift/S00-introspect.kai", r#"
[[ -n "$KJ_VERB" ]] || exit 1
[[ -n "$KJ_CONTEXT" ]] || exit 2
[[ -n "$KJ_DRIFT_INFO" ]] || exit 3
case "$KJ_VERB" in
  drift) ;;
  *) exit 4 ;;
esac
case "$KJ_DRIFT_INFO" in
  *'"kind":"pull"'*) ;;
  *) exit 5 ;;
esac
"#).await;

        let principal = PrincipalId::new();
        let dst = register_context(&d, Some("dst"), None, principal);
        perform_with_rc_dir(&d, dst, "test");
        let src = register_context(&d, Some("src"), None, principal);

        let caller = caller_with_context(dst);
        let admission = admit(&d, dst);
        let res = crate::rc::run(
            &d,
            crate::rc::RcInvocation {
                drift: Some(DriftInfo {
                    kind: DriftKind::Pull,
                    source_ctx: src,
                    target_ctx: dst,
                    source_model: Some("claude-opus-4-7".into()),
                }),
                ..test_invocation("drift", &admission)
            },
            &caller,
        )
            .await;
        assert!(res.is_ok(), "drift rc errored: {res:?}");

        let kinds = block_kinds_in(&d, dst);
        assert!(
            !kinds.contains(&BlockKind::Error),
            ".kai overlay-var assertions failed; kinds: {kinds:?}, contents: {:?}",
            block_contents_in(&d, dst),
        );
    }

    #[tokio::test]
    async fn rc_drift_merge_runs_with_target_overlay() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/drift/S00-introspect.kai", r#"
[[ -n "$KJ_VERB" ]] || exit 1
case "$KJ_VERB" in
  drift) ;;
  *) exit 2 ;;
esac
case "$KJ_DRIFT_INFO" in
  *'"kind":"merge"'*) ;;
  *) exit 3 ;;
esac
"#).await;

        let principal = PrincipalId::new();
        let parent = register_context(&d, Some("parent"), None, principal);
        perform_with_rc_dir(&d, parent, "test");
        let child = register_context(&d, Some("child"), Some(parent), principal);

        let caller = caller_with_context(child);
        let admission = admit(&d, parent);
        let res = crate::rc::run(
            &d,
            crate::rc::RcInvocation {
                drift: Some(DriftInfo {
                    kind: DriftKind::Merge,
                    source_ctx: child,
                    target_ctx: parent,
                    source_model: None,
                }),
                ..test_invocation("drift", &admission)
            },
            &caller,
        )
            .await;
        assert!(res.is_ok(), "drift rc errored: {res:?}");

        let kinds = block_kinds_in(&d, parent);
        assert!(
            !kinds.contains(&BlockKind::Error),
            "merge .kai assertions failed; kinds: {kinds:?}, contents: {:?}",
            block_contents_in(&d, parent),
        );
    }

    #[tokio::test]
    async fn rc_drift_flush_fires_per_item() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/drift/S00-marker.kai", r#"kj block create --role system --kind text --content-type text/markdown --content 'DRIFT-MARKER'"#).await;

        let principal = PrincipalId::new();
        let src = register_context(&d, Some("src"), None, principal);
        let dst = register_context(&d, Some("dst"), None, principal);
        perform_with_rc_dir(&d, dst, "test");
        // Flush requires a BlockStore document for the destination.
        d.block_store()
            .create_document(dst, crate::DocKind::Conversation, None)
            .unwrap();

        let caller = performer_caller(&d, src);
        for content in ["one", "two", "three"] {
            let r = d
                .dispatch(
                    &argv(&["drift", "push", "--stage", "dst", content]),
                    &caller,
                )
                .await;
            assert!(r.is_ok(), "push '{content}' failed: {}", r.message());
        }

        let r = d.dispatch(&argv(&["drift", "flush"]), &caller).await;
        assert!(r.is_ok(), "flush failed: {}", r.message());
        assert!(
            r.message().contains("flushed 3 drift"),
            "expected all 3 flushed, got: {}",
            r.message()
        );

        let marker_count = count_blocks_containing(&d, dst, "DRIFT-MARKER");
        assert_eq!(
            marker_count, 3,
            "expected 3 marker blocks, contents: {:?}",
            block_contents_in(&d, dst)
        );
    }

    #[tokio::test]
    async fn rc_drift_script_failure_inserts_error_continues_flush() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/drift/S00-fail.kai", "exit 17").await;
        install_rc_script_file(&d, "/config/rc/test/drift/S10-after.kai", r#"kj block create --role system --kind text --content-type text/markdown --content 'AFTER-MARKER'"#).await;

        let principal = PrincipalId::new();
        let src = register_context(&d, Some("src"), None, principal);
        let dst = register_context(&d, Some("dst"), None, principal);
        perform_with_rc_dir(&d, dst, "test");
        d.block_store()
            .create_document(dst, crate::DocKind::Conversation, None)
            .unwrap();

        let caller = performer_caller(&d, src);
        for content in ["one", "two"] {
            d.dispatch(&argv(&["drift", "push", "--stage", "dst", content]), &caller)
                .await;
        }

        let r = d.dispatch(&argv(&["drift", "flush"]), &caller).await;
        assert!(r.is_ok(), "flush failed: {}", r.message());
        assert!(
            r.message().contains("flushed 2 drift"),
            "expected both items reported injected (drift block landed; rc \
             failure does not block delivery), got: {}",
            r.message()
        );

        let kinds = block_kinds_in(&d, dst);
        let error_count = kinds
            .iter()
            .filter(|k| **k == BlockKind::Error)
            .count();
        assert_eq!(error_count, 2, "expected 1 Error per item; kinds: {kinds:?}");
        let after_count = count_blocks_containing(&d, dst, "AFTER-MARKER");
        assert_eq!(
            after_count, 2,
            "S10 must run after S00 fails per-item; contents: {:?}",
            block_contents_in(&d, dst)
        );
    }

    #[tokio::test]
    async fn rc_drift_compact_fork_does_not_double_fire() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-noop.kai", "true").await;
        install_rc_script_file(&d, "/config/rc/test/fork/S00-fork.kai", r#"kj block create --role system --kind text --content-type text/markdown --content 'FORK-MARKER'"#).await;
        install_rc_script_file(&d, "/config/rc/test/drift/S00-drift.kai", r#"kj block create --role system --kind text --content-type text/markdown --content 'DRIFT-MARKER'"#).await;

        let caller = console_caller(&d);
        let r = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "parent"]),
                &caller,
            )
            .await;
        assert!(r.is_ok(), "create parent failed: {}", r.message());
        let parent_id = lookup_context_id(&d, "parent");

        // The no-op `create` script above already made `rc::run` seed the
        // BlockStore document before it ran — tolerate that here rather
        // than requiring this call to be the one that creates it.
        match d.block_store().create_document(parent_id, crate::DocKind::Conversation, None) {
            Ok(()) | Err(crate::block_store::BlockStoreError::DocumentAlreadyExists(_)) => {}
            Err(e) => panic!("could not seed the parent document: {e}"),
        }

        // Insert a block so --compact has something to distill (otherwise
        // the distillation path errors out before reaching rc).
        d.block_store()
            .insert_block_as(
                parent_id,
                None,
                None,
                Role::User,
                BlockKind::Text,
                "seed content for compact-fork distillation".to_string(),
                Status::Done,
                ContentType::Plain,
                Some(PrincipalId::system()),
            )
            .unwrap();

        // Privileged: the parent was made via `kj context create` (deny-by-
        // default), so a plain caller would be refused by the `fork` gate. This
        // test exercises fork mechanics, not the capability check.
        let fork_caller = KjCaller {
            privileged: true,
            ..caller_with_context(parent_id)
        };
        let r = d
            .dispatch(
                &argv(&["fork", "--name", "child", "--compact"]),
                &fork_caller,
            )
            .await;
        // Compact may fail in tests if no LLM is wired; if so, the rc
        // call doesn't fire and the test premise is moot. Skip cleanly.
        if !r.is_ok() {
            eprintln!(
                "skipping compact-fork rc check — fork --compact unavailable in test: {}",
                r.message()
            );
            return;
        }

        let child_id = lookup_context_id(&d, "child");
        let fork_marker = count_blocks_containing(&d, child_id, "FORK-MARKER");
        let drift_marker = count_blocks_containing(&d, child_id, "DRIFT-MARKER");
        assert!(
            fork_marker >= 1,
            "child should have FORK-MARKER from fork rc, got contents: {:?}",
            block_contents_in(&d, child_id)
        );
        assert_eq!(
            drift_marker, 0,
            "compact-fork must NOT fire drift rc on the new context; got {drift_marker} marker(s) in: {:?}",
            block_contents_in(&d, child_id)
        );
    }

    #[tokio::test]
    async fn rc_fork_exposes_parent_block_count() {
        // Verifies KJ_PARENT_BLOCK_COUNT carries the parent's
        // BlockStore size at fork time — the number rc-on-fork scripts
        // need to compute the MessageIndex(N - 1) fork-point cache
        // breakpoint. Captured from the parent's BlockStore (not the
        // child's) because the child's count already includes the
        // fork-marker block by the time this rc hook fires.
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-noop.kai", "true").await;
        install_rc_script_file(&d, "/config/rc/test/fork/S00-assert-parent-count.kai", // Three explicit assertions, each with a distinct exit code
            // so a regression points at the right one:
            //   exit 1 — env var missing
            //   exit 2 — env var not a positive integer
            //   exit 3 — env var doesn't match the seeded count of 3
            r#"
[[ -n "$KJ_PARENT_BLOCK_COUNT" ]] || exit 1
case "$KJ_PARENT_BLOCK_COUNT" in
  ''|*[!0-9]*) exit 2 ;;
esac
case "$KJ_PARENT_BLOCK_COUNT" in
  3) ;;
  *) exit 3 ;;
esac
"#).await;

        // Parent context, typed "test" so the fork hook above fires.
        let caller = console_caller(&d);
        let r = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "parent"]),
                &caller,
            )
            .await;
        assert!(r.is_ok(), "create parent failed: {}", r.message());
        let parent_id = lookup_context_id(&d, "parent");

        // The no-op `create` script above already made `rc::run` seed the
        // BlockStore document before it ran — tolerate that here rather
        // than requiring this call to be the one that creates it.
        match d.block_store().create_document(parent_id, crate::DocKind::Conversation, None) {
            Ok(()) | Err(crate::block_store::BlockStoreError::DocumentAlreadyExists(_)) => {}
            Err(e) => panic!("could not seed the parent document: {e}"),
        }

        // Seed exactly 3 blocks. The rc script's case match pins this.
        for content in ["a", "b", "c"] {
            d.block_store()
                .insert_block_as(
                    parent_id,
                    None,
                    None,
                    Role::User,
                    BlockKind::Text,
                    content.to_string(),
                    Status::Done,
                    ContentType::Plain,
                    Some(PrincipalId::system()),
                )
                .unwrap();
        }
        assert_eq!(
            d.block_store()
                .block_snapshots(parent_id)
                .unwrap()
                .len(),
            3,
            "parent must have exactly 3 blocks before fork — drives the rc script's case match"
        );

        // Fork. Parent's blocks copy into the child, then the fork
        // marker injects (taking the child's count to >3), then
        // rc-on-fork runs and reads KJ_PARENT_BLOCK_COUNT.
        // Privileged: the parent was made via `kj context create` (deny-by-
        // default), so a plain caller would be refused by the `fork` gate. This
        // test exercises fork mechanics, not the capability check.
        let fork_caller = KjCaller {
            privileged: true,
            ..caller_with_context(parent_id)
        };
        let r = d
            .dispatch(&argv(&["fork", "--name", "child"]), &fork_caller)
            .await;
        assert!(r.is_ok(), "fork failed: {}", r.message());

        let child_id = lookup_context_id(&d, "child");
        let kinds = block_kinds_in(&d, child_id);
        assert!(
            !kinds.contains(&BlockKind::Error),
            "rc-on-fork assertions tripped; kinds: {kinds:?}, contents: {:?}",
            block_contents_in(&d, child_id)
        );
    }

    #[tokio::test]
    async fn rc_create_omits_parent_block_count() {
        // KJ_PARENT_BLOCK_COUNT is fork-only — rc-on-create has no
        // parent, so the var must be absent (not "0", not "").
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-no-parent-count.kai", // Exit 99 if the var is set to anything. Empty/unset env
            // vars in kaish expand to empty string under `$VAR`, so
            // `[[ -z … ]]` catches both.
            r#"
[[ -z "$KJ_PARENT_BLOCK_COUNT" ]] || exit 99
"#).await;

        let caller = console_caller(&d);
        let r = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "solo"]),
                &caller,
            )
            .await;
        assert!(r.is_ok(), "create failed: {}", r.message());

        let id = lookup_context_id(&d, "solo");
        let kinds = block_kinds_in(&d, id);
        assert!(
            !kinds.contains(&BlockKind::Error),
            "create rc must not see KJ_PARENT_BLOCK_COUNT; kinds: {kinds:?}, contents: {:?}",
            block_contents_in(&d, id)
        );
    }

    #[tokio::test]
    async fn rc_fork_does_not_trigger_create_scripts() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-only-create.kai", r#"kj block create --role system --kind text --content-type text/markdown --content 'CREATE-MARKER'"#).await;
        install_rc_script_file(&d, "/config/rc/test/fork/S00-only-fork.kai", r#"kj block create --role system --kind text --content-type text/markdown --content 'FORK-MARKER'"#).await;

        // Step 1: create parent (CREATE-MARKER appears in parent).
        let caller = console_caller(&d);
        d.dispatch(&argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "parent"]), &caller)
            .await;
        let parent_id = lookup_context_id(&d, "parent");
        let parent_contents = block_contents_in(&d, parent_id);
        assert!(
            parent_contents.iter().any(|c| c.contains("CREATE-MARKER")),
            "parent should have CREATE-MARKER, got: {parent_contents:?}"
        );

        // Step 2: fork the parent. Use a caller bound to the parent so
        // fork resolves "."  to the parent context.
        // Privileged: the parent was made via `kj context create` (deny-by-
        // default), so a plain caller would be refused by the `fork` gate. This
        // test exercises fork mechanics, not the capability check.
        let fork_caller = KjCaller {
            privileged: true,
            ..caller_with_context(parent_id)
        };
        let fork_result = d
            .dispatch(&argv(&["fork", "--name", "child"]), &fork_caller)
            .await;
        assert!(fork_result.is_ok(), "fork failed: {}", fork_result.message());

        let child_id = lookup_context_id(&d, "child");
        let child_contents = block_contents_in(&d, child_id);
        assert!(
            child_contents.iter().any(|c| c.contains("FORK-MARKER")),
            "child should have FORK-MARKER, got: {child_contents:?}"
        );
        // The forked document inherits parent blocks (which include
        // CREATE-MARKER from the parent's create lifecycle), so we
        // can't assert CREATE-MARKER is absent. The verb-isolation
        // guarantee is: no NEW CREATE-MARKER is inserted at fork time.
        // Count occurrences instead.
        let create_marker_count = child_contents
            .iter()
            .filter(|c| c.contains("CREATE-MARKER"))
            .count();
        assert_eq!(
            create_marker_count, 1,
            "fork must not run create-side scripts (would duplicate marker), got: {child_contents:?}"
        );
    }

    /// Cancellation keeps effects an earlier script committed, but waits for
    /// the active interpreter to clean up and never starts a later script.
    #[tokio::test]
    async fn cancelling_an_rc_lifecycle_stops_later_scripts_after_cleanup() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let context = register_context(&d, Some("cancel-lifecycle"), None, PrincipalId::new());
        perform_with_rc_dir(&d, context, "cancel");
        install_rc_script_file(
            &d,
            "/config/rc/cancel/create/S00-first.kai",
            "echo retained-active-output; kj block create --role system --kind notification --content retained-before-cancel; sleep 10",
        )
        .await;
        install_rc_script_file(
            &d,
            "/config/rc/cancel/create/S20-later.kai",
            "kj block create --role system --kind notification --content must-not-run",
        )
        .await;

        let admission = admit(&d, context);
        let cancel = tokio_util::sync::CancellationToken::new();
        let invocation = RcInvocation::new("create", &admission, &cancel);
        let caller = caller_with_context(context);
        let mut inspect = tokio::time::interval(std::time::Duration::from_millis(5));
        let run = crate::rc::run(&d, invocation, &caller);
        tokio::pin!(run);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    result = &mut run => panic!("rc lifecycle ended before cancellation: {result:?}"),
                    _ = inspect.tick() => {
                        if block_contents_in(&d, context).iter().any(|content| content.contains("retained-before-cancel")) {
                            break;
                        }
                    }
                }
            }
        }).await.expect("the active script must commit its marker before cancellation");

        cancel.cancel();
        let result = match tokio::time::timeout(std::time::Duration::from_secs(2), &mut run).await {
            Ok(result) => result,
            Err(_) => {
                panic!("cancellation must await interpreter cleanup instead of waiting for sleep")
            }
        };
        let error = result.expect_err("cancelled lifecycle must return a cancellation error");
        assert!(error.contains("cancel"), "{error}");
        assert!(
            block_contents_in(&d, context)
                .iter()
                .any(|content| content.contains("retained-active-output")),
            "cancellation diagnostic must retain output from the active script"
        );
        assert!(
            !block_contents_in(&d, context).iter().any(|content| content.contains("must-not-run")),
            "cancellation must stop later scripts"
        );
        let run = find_run_for_context(&d, context, "create").expect("durable run row");
        assert_eq!(run.outcome, Some(RcOutcome::Failed));
    }

    /// A lifecycle re-entering rc through `kj` remains part of the same owner.
    /// Cancellation must reach the child interpreter and await its cleanup,
    /// while preserving the child context and effects committed before it.
    #[test]
    fn cancelling_an_rc_lifecycle_cancels_nested_create_after_cleanup() {
        crate::spawn_kaish_thread("rc-test-thread", || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(cancelling_an_rc_lifecycle_cancels_nested_create_after_cleanup_body());
        })
        .unwrap()
        .join()
        .unwrap();
    }

    async fn cancelling_an_rc_lifecycle_cancels_nested_create_after_cleanup_body() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let outer = register_context(&d, Some("nested-cancel-outer"), None, PrincipalId::new());
        perform_with_rc_dir(&d, outer, "nested-cancel-outer");
        rc_performer(&d, "nested-cancel-child");
        install_rc_script_file(
            &d,
            "/config/rc/nested-cancel-outer/create/S00-create-child.kai",
            "kj context create rc-nested-cancel-child --name nested-cancel-child",
        )
        .await;
        install_rc_script_file(
            &d,
            "/config/rc/nested-cancel-child/create/S00-block.kai",
            "echo retained-nested-output; kj block create --role system --kind notification --content nested-before-cancel; sleep 10",
        )
        .await;
        install_rc_script_file(
            &d,
            "/config/rc/nested-cancel-child/create/S20-later.kai",
            "kj block create --role system --kind notification --content nested-must-not-run",
        )
        .await;

        let admission = admit(&d, outer);
        let cancel = tokio_util::sync::CancellationToken::new();
        let invocation = RcInvocation::new("create", &admission, &cancel);
        let caller = caller_with_context(outer);
        crate::kj::test_helpers::give_character(&d, &caller);
        let mut inspect = tokio::time::interval(std::time::Duration::from_millis(5));
        let run = crate::rc::run(&d, invocation, &caller);
        tokio::pin!(run);
        let child = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    result = &mut run => panic!("outer lifecycle ended before nested cancellation: {result:?}"),
                    _ = inspect.tick() => {
                        let child = d.kernel_db().lock()
                            .find_context_by_label("nested-cancel-child").unwrap()
                            .map(|row| row.context_id);
                        if let Some(child) = child
                            && block_contents_in(&d, child).iter()
                                .any(|content| content.contains("nested-before-cancel"))
                        {
                            break child;
                        }
                    }
                }
            }
        }).await.expect("the nested lifecycle must commit its marker before cancellation");

        cancel.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), &mut run)
            .await
            .expect("nested cancellation must await cleanup without waiting for sleep");
        let error = result.expect_err("the cancelled outer lifecycle must report cancellation");
        assert!(error.contains("cancel"), "{error}");
        assert!(
            d.kernel_db().lock().get_context(child).unwrap().is_some(),
            "the committed child context must survive cancellation"
        );
        let contents = block_contents_in(&d, child);
        assert!(
            contents.iter().any(|content| content.contains("retained-nested-output")),
            "the nested cancellation diagnostic must retain active output: {contents:?}"
        );
        assert!(
            !contents.iter().any(|content| content.contains("nested-must-not-run")),
            "nested cancellation must stop later child scripts: {contents:?}"
        );
        let child_run = find_run_for_context(&d, child, "create").expect("nested create run");
        assert_eq!(child_run.outcome, Some(RcOutcome::Failed));
    }

    /// All `.kai` scripts run under the kernel-wide `rc_script_timeout`
    /// (per-script overrides were dropped with the move to files). Pin it
    /// to 200ms, well under the script's 1s sleep, and confirm the runaway
    /// script is killed with an Error block and never completes.
    #[tokio::test]
    async fn rc_kernel_default_timeout_kills_runaway_script() {
        let policy = kaijutsu_types::TimeoutPolicy {
            rc_script_timeout: std::time::Duration::from_millis(200),
            ..Default::default()
        };
        let d = crate::kj::test_helpers::test_dispatcher_with_timeouts(policy).await;

        install_rc_script_file(&d, "/config/rc/test/create/S00-slow.kai", "sleep 1 && echo never-reached")
        .await;

        let caller = console_caller(&d);
        let result = d
            .dispatch(&argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-default-kills"]), &caller)
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());

        let new_id = lookup_context_id(&d, "ctx-default-kills");
        let kinds = block_kinds_in(&d, new_id);
        assert!(
            kinds.contains(&kaijutsu_types::BlockKind::Error),
            "200ms kernel default must kill 1s sleep; kinds: {kinds:?}"
        );
        let contents = block_contents_in(&d, new_id);
        assert!(
            !contents.iter().any(|c| c.contains("never-reached")),
            "script body must not have completed; contents: {contents:?}"
        );
    }

    // ── Context time awareness ────────────────────────────────────────────
    //
    // These exercise the REAL embedded seed tree (assets/defaults/rc), not
    // synthetic install_script fixtures, because the mechanism under test is
    // the per-type `SXX-datetime.kai` seed *and* its init.d-style symlink
    // composition (`coder/create/S25-datetime.kai` → `lib/create/S25-
    // datetime.kai`, reconstructed as a real host symlink by
    // `ensure_rc_seed_files`). So all tests below use `test_dispatcher_rc()`.

    /// The marker every rc-seeded datetime notification's content starts
    /// with — kept in one place so a wording tweak in the seed scripts
    /// doesn't scatter edits across every test.
    const DATETIME_MARKER: &str = "Our context begins ";

    fn notification_blocks_with_marker(
        dispatcher: &KjDispatcher,
        ctx: ContextId,
    ) -> Vec<kaijutsu_types::BlockSnapshot> {
        dispatcher
            .block_store()
            .block_snapshots(ctx)
            .unwrap_or_default()
            .into_iter()
            .filter(|b| b.kind == BlockKind::Notification && b.content.contains(DATETIME_MARKER))
            .collect()
    }

    /// Parse a `YYYY-MM-DD` prefix (ASCII digits only — the shape `date
    /// '+%Y-%m-%d'` always produces).
    fn parse_iso_date(s: &str) -> Option<(i64, i64, i64)> {
        if s.len() < 10 || s.as_bytes()[4] != b'-' || s.as_bytes()[7] != b'-' {
            return None;
        }
        let y = s.get(0..4)?.parse().ok()?;
        let m = s.get(5..7)?.parse().ok()?;
        let d = s.get(8..10)?.parse().ok()?;
        Some((y, m, d))
    }

    /// Howard Hinnant's `days_from_civil`: days since the 1970-01-01 epoch
    /// for a proleptic-Gregorian `(y, m, d)`. Pure integer math — just
    /// enough to sanity-check the rc-seeded date is "today" without pulling
    /// in a date crate for one test.
    fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
        let y = if m <= 2 { y - 1 } else { y };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp = (m + 9) % 12;
        let doy = (153 * mp + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146097 + doe - 719468
    }

    fn days_since_epoch_now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before epoch")
            .as_secs() as i64
            / 86400
    }

    /// coder create seeds exactly one datetime `Notification` block, it
    /// carries today's date, it never leaks into the cached system-prompt
    /// sections, and it actually hydrates into the conversation the model
    /// sees. This is the full mechanism proof; the sibling tests below only
    /// check the per-type policy matrix (which types get one, which don't).
    // Runs an rc lifecycle; use the production rc stack.
    #[test]
    fn coder_create_seeds_model_visible_datetime_notification() {
        crate::on_rc_thread(coder_create_seeds_model_visible_datetime_notification_body);
    }

    async fn coder_create_seeds_model_visible_datetime_notification_body() {
        // `kj` is only registered inside rc `.kai` scripts once the
        // dispatcher's self-Arc is wired (see `rc_kai_can_call_kj` above) —
        // and the coder stance/binding/datetime scripts all call `kj`.
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let caller = console_caller(&d);
        let r = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "coder").as_str(), "--name", "c1"]),
                &caller,
            )
            .await;
        assert!(r.is_ok(), "create failed: {}", r.message());
        let ctx = lookup_context_id(&d, "c1");

        let notes = notification_blocks_with_marker(&d, ctx);
        assert_eq!(
            notes.len(),
            1,
            "expected exactly one datetime notification at create, got: {:?}",
            block_contents_in(&d, ctx)
        );
        let note = &notes[0];
        assert_eq!(
            note.role,
            Role::System,
            "datetime note should be system-authored"
        );

        // The date it carries must be "today" — within a day, to absorb the
        // gap between the script's local-TZ render and this UTC reference.
        let date_str = note
            .content
            .strip_prefix(DATETIME_MARKER)
            .and_then(|rest| rest.get(0..10))
            .unwrap_or_else(|| panic!("marker prefix + date substring in {:?}", note.content));
        let (y, m, day) = parse_iso_date(date_str)
            .unwrap_or_else(|| panic!("parseable ISO date in {date_str:?}"));
        let got_days = days_from_civil(y, m, day);
        assert!(
            (got_days - days_since_epoch_now()).abs() <= 1,
            "seeded date {date_str} is not within a day of now"
        );

        // Must NOT land in the cached system prompt (the cache-placement
        // rule) — a BlockKind::Text system block would fold in here and
        // invalidate the system cache breakpoint every time the date rolls.
        let blocks = d.block_store().block_snapshots(ctx).unwrap();
        let sections = crate::extract_system_prompt_sections(&blocks);
        assert!(
            sections.iter().all(|s| !s.contains(DATETIME_MARKER)),
            "datetime note leaked into the cached system-prompt sections: {sections:?}"
        );

        // Must actually reach the model as an appended conversation message.
        let messages = crate::hydrate_from_blocks(&blocks);
        assert!(
            messages.iter().any(|m| matches!(
                &m.content,
                crate::llm::MessageContent::Text(t) if t.contains(DATETIME_MARKER)
            )),
            "datetime note did not hydrate into the conversation"
        );
    }

    /// The per-type policy matrix, create side: worker and coordination
    /// directories ("time-aware" types) each get exactly one seeded datetime note.
    ///
    /// Creating each type re-enters kaish for rc, which nests many levels
    /// deep (see `context_create_as_records_performer_and_loads_director_
    /// handoff` above); run it on the production rc stack rather than the
    /// default 2 MiB test-thread stack.
    #[test]
    fn create_seeds_datetime_notification_for_time_aware_types() {
        crate::spawn_kaish_thread("rc-test-thread", || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(create_seeds_datetime_notification_for_time_aware_types_body());
        })
        .unwrap()
        .join()
        .unwrap();
    }

    async fn create_seeds_datetime_notification_for_time_aware_types_body() {
        for dir in ["actor", "coder", "reviewer", "banto", "mcp"] {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            let caller = console_caller(&d);
            let label = format!("c-{dir}");
            let r = d
                .dispatch(
                    &argv(&["context", "create", rc_performer(&d, dir).as_str(), "--name", &label]),
                    &caller,
                )
                .await;
            assert!(r.is_ok(), "{dir} create failed: {}", r.message());
            let ctx = lookup_context_id(&d, &label);
            let notes = notification_blocks_with_marker(&d, ctx);
            assert_eq!(
                notes.len(),
                1,
                "{dir}: expected exactly one datetime notification, got: {:?}",
                block_contents_in(&d, ctx)
            );
        }
    }

    /// The other half of the matrix: musician and toolie must NOT get a
    /// wall-clock note. Musical time (`$PHRASE`/ticks/the track clock) is
    /// the musician's only time base; a wall-clock drip is pure cache/
    /// attention pollution for both narrow roles.
    #[test]
    fn create_seeds_no_datetime_notification_for_clockless_types() {
        crate::on_rc_thread(create_seeds_no_datetime_notification_for_clockless_types_body);
    }

    async fn create_seeds_no_datetime_notification_for_clockless_types_body() {
        for dir in ["musician", "toolie"] {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            let caller = console_caller(&d);
            let label = format!("c-{dir}");
            let r = d
                .dispatch(
                    &argv(&["context", "create", rc_performer(&d, dir).as_str(), "--name", &label]),
                    &caller,
                )
                .await;
            assert!(r.is_ok(), "{dir} create failed: {}", r.message());
            let ctx = lookup_context_id(&d, &label);
            let notes = notification_blocks_with_marker(&d, ctx);
            assert!(
                notes.is_empty(),
                "{dir}: must stay clock-free, got: {:?}",
                block_contents_in(&d, ctx)
            );
        }
    }

    /// A storyteller seat composes its performer's card at create and adds
    /// that card's reminder after every submit. The card is cached system
    /// text; each reminder is a notification behind the input it follows,
    /// and reminders accumulate rather than replace one another.
    #[test]
    fn storyteller_composes_its_card_and_reminds_after_each_submit() {
        crate::on_rc_thread(storyteller_composes_its_card_and_reminds_after_each_submit_body);
    }

    async fn storyteller_composes_its_card_and_reminds_after_each_submit_body() {
        use crate::vfs::VfsOps;
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        let caller = console_caller(&d);
        let teller = PrincipalId::new();
        {
            let db = d.kernel_db().lock();
            for (id, name, dir) in [(caller.inv.principal_id, "ann", "default"), (teller, "kotone", "storyteller")] {
                if db.get_character(id).unwrap().is_some() { continue; }
                db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some(dir.into()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id: id, name: name.into(), created_at: 0, retired_at: None,
                    handoff_ctx: None, root_ctx: None, root: false,
                }).unwrap();
            }
            db.assign_test_review(caller.inv.context_id.unwrap(), Some(caller.inv.principal_id), None).unwrap();
            db.seed_test_slot_entries(teller, &[("model", "mock", "mock-model")]).unwrap();
        }
        let vfs = d.kernel().vfs();
        vfs.write_all(std::path::Path::new("/config/rc/storyteller/cards/kotone.md"),
            b"Kotone keeps a tea house at the edge of the marsh.").await.unwrap();
        vfs.write_all(std::path::Path::new("/config/rc/storyteller/cards/kotone.reminder.md"),
            b"Kotone speaks softly and never hurries.").await.unwrap();

        let r = d.dispatch(&argv(&["context", "create", "kotone", "--name", "tale"]), &caller).await;
        assert!(r.is_ok(), "create failed: {}", r.message());
        let ctx = lookup_context_id(&d, "tale");
        let blocks = d.block_store().block_snapshots(ctx).unwrap();
        let sections = crate::extract_system_prompt_sections(&blocks).join("\n");
        let stance = crate::seed_scripts::seed_body("/config/rc/storyteller/create/S00-stance.md")
            .expect("storyteller stance seed");
        assert!(sections.contains(stance.trim()), "the stance is installed: {sections}");
        assert!(sections.contains("tea house at the edge of the marsh"), "the card is instruction text: {sections}");
        assert!(!blocks.iter().any(|b| b.kind == BlockKind::Error), "{:?}", block_contents_in(&d, ctx));
        d.kernel_db().lock().assign_test_review(ctx, Some(teller), Some(caller.inv.principal_id)).unwrap();

        // No provider is configured, so each turn fails after its submit
        // lifecycle has run; the lifecycle's blocks are what is under test.
        let mut failed = d.kernel().turn_flows().subscribe("turn.failed");
        for line in ["We open the door.", "We sit by the window."] {
            d.block_store().edit_draft(ctx, caller.inv.principal_id, 0, line, 0).unwrap();
            crate::runtime::prompt::submit(
                d.kernel(), ctx, caller.inv.principal_id, kaijutsu_types::SessionId::new(),
                crate::runtime::prompt::PromptSource::Draft { edge: None },
            ).await.expect("the submit commits");
            tokio::time::timeout(std::time::Duration::from_secs(5), failed.recv())
                .await.expect("the submitted turn reports its failed startup");
        }

        let blocks = d.block_store().block_snapshots(ctx).unwrap();
        let after_inputs: Vec<(Role, BlockKind, String)> = blocks.iter()
            .skip_while(|b| b.role != Role::User)
            .filter(|b| !matches!(b.kind, BlockKind::Error | BlockKind::Trace))
            .map(|b| (b.role, b.kind, b.content.clone()))
            .collect();
        let reminder = "Kotone speaks softly and never hurries.";
        assert!(matches!(after_inputs.as_slice(), [
            (Role::User, _, a), (Role::System, BlockKind::Notification, ra),
            (Role::User, _, b), (Role::System, BlockKind::Notification, rb),
        ] if a == "We open the door." && b == "We sit by the window."
            && ra.contains(reminder) && rb.contains(reminder)), "{after_inputs:#?}");
        // Each reminder serves only the turn it precedes.
        let reminders: Vec<bool> = blocks.iter()
            .filter(|b| b.kind == BlockKind::Notification && b.content.contains(reminder))
            .map(|b| b.turn_scoped)
            .collect();
        assert_eq!(reminders, [true, true]);
        let sections = crate::extract_system_prompt_sections(&blocks).join("\n");
        assert!(!sections.contains(reminder), "a reminder must stay out of the cached system text");
    }

    /// A kernel with the production rc stack and a `kaiten` character playing a
    /// `companion` context labeled `main`, ready to tick. Returns the
    /// dispatcher and the main context.
    async fn companion_fixture() -> (std::sync::Arc<KjDispatcher>, ContextId) {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        // A rotation reads its successor's loadout back from the database.
        d.kernel().broker().set_db(d.kernel_db().clone()).await;
        let caller = console_caller(&d);
        let kaiten = PrincipalId::new();
        {
            let db = d.kernel_db().lock();
            for (id, name, dir) in [(caller.inv.principal_id, "ann", "default"), (kaiten, "kaiten", "companion")] {
                if db.get_character(id).unwrap().is_some() { continue; }
                db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some(dir.into()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id: id, name: name.into(), created_at: 0, retired_at: None,
                    handoff_ctx: None, root_ctx: None, root: false,
                }).unwrap();
            }
            db.assign_test_review(caller.inv.context_id.unwrap(), Some(caller.inv.principal_id), None).unwrap();
            db.seed_test_slot_entries(kaiten, &[("model", "mock", "mock-model")]).unwrap();
        }
        // The server seeds the factory fork presets at boot; the tick forks with `spawn`.
        crate::seed_presets::ensure_factory_presets(&mut d.kernel_db().lock(), PrincipalId::system()).unwrap();
        let r = d.dispatch(&argv(&["context", "create", "kaiten", "--name", "main"]), &caller).await;
        assert!(r.is_ok(), "create failed: {}", r.message());
        let main = lookup_context_id(&d, "main");
        d.kernel_db().lock().assign_test_review(main, Some(kaiten), Some(caller.inv.principal_id)).unwrap();
        (d, main)
    }

    /// A stand-in beat scheduler: it records each command and acknowledges it.
    fn beat_stand_in(d: &KjDispatcher) -> tokio::sync::mpsc::UnboundedReceiver<crate::hyoushigi::BeatCommand> {
        use crate::hyoushigi::{BeatCommand, BeatRequest};
        let (tx, mut ingress) = crate::hyoushigi::BeatIngress::with_capacity(64);
        d.kernel().set_beat_ingress(tx);
        let (cmd_tx, commands) = tokio::sync::mpsc::unbounded_channel::<BeatCommand>();
        tokio::spawn(async move {
            while let Some(request) = ingress.recv().await {
                match request {
                    BeatRequest::Command { command, reply } => {
                        let _ = cmd_tx.send(command);
                        if let Some(reply) = reply { let _ = reply.send(Ok(None)); }
                    }
                    BeatRequest::Snapshot { reply } => { let _ = reply.send(Vec::new()); }
                    _ => {}
                }
            }
        });
        commands
    }

    /// Put `context` on a track the way `kj transport attach` leaves it.
    fn seat_on_track(d: &KjDispatcher, context: ContextId) {
        use crate::kernel_db::{PersistedAttachment, PersistedTrack};
        let db = d.kernel_db().lock();
        db.upsert_track(&PersistedTrack {
            track_id: "kaiten".into(), period_ms: 1000, beats_per_phrase: 32,
            playhead_tick: None, playing: false, score_context_id: None, clock_kind: "system".into(),
        }).unwrap();
        db.upsert_attachment(&PersistedAttachment {
            track_id: "kaiten".into(), context_id: context, wakeup_every: 3600,
            rotate_every_phrases: None, ooda_armed: true,
        }).unwrap();
    }

    /// Fire `context`'s `tick` rc the way the scheduler does and wait until
    /// `finished` runs of it have ended.
    async fn fire_companion_tick(d: &std::sync::Arc<KjDispatcher>, context: ContextId, finished: usize) {
        let kernel = d.kernel();
        let admission = kernel.admit_context(context).unwrap();
        let slot = kernel.reserve_runtime_slot().unwrap();
        crate::runtime::rc_lifecycle::submit(d.clone(), admission, slot, "tick", Default::default()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let done = run_rows_for_verb(d, "tick").iter()
                    .filter(|r| r.context_id == context.as_bytes() && r.outcome.is_some()).count();
                if done >= finished { return; }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.unwrap_or_else(|_| panic!("tick {finished} did not finish"));
    }

    /// The rc scripts' own failures on `context`, for an assertion message. A
    /// driven turn that cannot start (the test kernel has no model backend)
    /// is a different Error block and is not counted.
    fn rc_errors(d: &KjDispatcher, context: ContextId) -> Vec<String> {
        d.block_store().block_snapshots(context).unwrap().iter()
            .filter(|b| b.kind == BlockKind::Error && b.content.starts_with("rc "))
            .map(|b| b.content.clone()).collect()
    }

    /// The check-ins forked from `main`, live or archived.
    fn checkins_of(d: &KjDispatcher, main: ContextId) -> Vec<crate::kernel_db::ContextRow> {
        d.kernel_db().lock().list_all_contexts().unwrap().into_iter()
            .filter(|c| c.forked_from == Some(main)
                && c.label.as_deref().is_some_and(|l| l.starts_with("checkin-")))
            .collect()
    }

    /// Record that the last call on `context` filled `tokens` of its window.
    fn fill_context(d: &KjDispatcher, context: ContextId, tokens: i64) {
        d.kernel_db().lock().set_context_usage(&crate::kernel_db::ContextUsageRow {
            context_id: context, provider: "mock".into(), model: "mock-model".into(),
            input_tokens: tokens, output_tokens: 0, cache_read_tokens: 0, cache_write_tokens: 0,
            reasoning_tokens: 0, cache_ttl_secs: 0, updated_at: 1,
        }).unwrap();
    }

    /// A companion's tick archives its last check-in and forks a fresh one,
    /// so one check-in is live at a time and the archived ones stay on record.
    /// A check-in is rebuilt by its own fork rc: it carries the check-in
    /// stance and not the main seat's.
    #[test]
    fn companion_tick_keeps_one_checkin_live_and_archives_the_rest() {
        crate::on_rc_thread(companion_tick_keeps_one_checkin_live_and_archives_the_rest_body);
    }

    async fn companion_tick_keeps_one_checkin_live_and_archives_the_rest_body() {
        use kaijutsu_types::ContextState;
        let (d, main) = companion_fixture().await;
        let blocks = d.block_store().block_snapshots(main).unwrap();
        let sections = crate::extract_system_prompt_sections(&blocks).join("\n");
        let flat = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let main_stance = crate::seed_scripts::seed_body("/config/rc/companion/create/S00-stance.md")
            .expect("companion stance seed");
        let main_env = crate::seed_scripts::seed_body("/config/rc/companion/create/S05-env.md")
            .expect("companion env seed");
        assert!(flat(&sections).contains(&flat(main_stance)), "the main stance is installed: {sections}");
        assert!(flat(&sections).contains(&flat(main_env)), "the main env is installed: {sections}");
        assert!(rc_errors(&d, main).is_empty(), "{:?}", rc_errors(&d, main));

        fire_companion_tick(&d, main, 1).await;
        let first = checkins_of(&d, main);
        assert_eq!(first.len(), 1, "the first tick forks one check-in; its errors on main: {:?}", rc_errors(&d, main));
        let first_id = first[0].context_id;
        let child_blocks = d.block_store().block_snapshots(first_id).unwrap();
        let child_sections = crate::extract_system_prompt_sections(&child_blocks).join("\n");
        let fork_stance = crate::seed_scripts::seed_body("/config/rc/companion/fork/S20-stance.md")
            .expect("companion fork stance seed");
        assert!(flat(&child_sections).contains(&flat(fork_stance)), "the child has its own stance: {child_sections}");
        assert!(!flat(&child_sections).contains(&flat(main_stance)),
            "a spawn child does not inherit the main stance: {child_sections}");
        // The child only observes: the copy of the main seat's writable shell is cleared.
        let binding = d.dispatch(&argv(&["binding", "show", &first_id.to_hex()]), &console_caller(&d)).await;
        assert!(binding.is_ok(), "{}", binding.message());
        assert!(binding.message().contains("facades: shell_readonly"), "the read-only shell: {}", binding.message());
        assert!(binding.message().contains("authorities: (none)"), "no extra authority: {}", binding.message());
        assert!(!binding.message().contains("facades: shell\n"), "no writable shell: {}", binding.message());

        // A second tick sweeps the first child, then forks the next.
        fire_companion_tick(&d, main, 2).await;
        let all = checkins_of(&d, main);
        assert_eq!(all.len(), 2, "the archived check-in stays on record: {all:?}");
        let live: Vec<_> = all.iter().filter(|c| c.context_state == ContextState::Live).collect();
        assert_eq!(live.len(), 1, "exactly one check-in is live: {all:?}");
        assert_ne!(live[0].context_id, first_id, "the live one is the new check-in");
        assert!(all.iter().any(|c| c.context_id == first_id && c.context_state != ContextState::Live),
            "the first check-in was archived: {all:?}");
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// A fork copies its parent's beat attachment, so a check-in child that
    /// kept it would wake on the next beat and fork a check-in of its own. The
    /// companion's fork rc has the child leave the track it inherited.
    #[test]
    fn companion_checkin_child_leaves_the_track_it_inherited() {
        crate::on_rc_thread(companion_checkin_child_leaves_the_track_it_inherited_body);
    }

    async fn companion_checkin_child_leaves_the_track_it_inherited_body() {
        use crate::hyoushigi::BeatCommand;
        use kaijutsu_types::TrackId;
        let (d, main) = companion_fixture().await;
        seat_on_track(&d, main);
        let mut commands = beat_stand_in(&d);

        let fork_caller = KjCaller { privileged: true, ..caller_with_context(main) };
        let r = d.dispatch(&argv(&["fork", "--preset", "spawn", "--name", "child"]), &fork_caller).await;
        assert!(r.is_ok(), "fork failed: {}", r.message());
        let child = lookup_context_id(&d, "child");
        assert_eq!(
            d.kernel_db().lock().list_attachments_for_context(child).unwrap().len(), 1,
            "the fork inherited the parent's attachment, which is the hazard this rc answers",
        );
        let command = tokio::time::timeout(std::time::Duration::from_secs(5), commands.recv())
            .await.expect("the fork rc sends a beat command").expect("the stand-in scheduler is alive");
        match command {
            BeatCommand::Detach { track, context_id } => {
                assert_eq!(track, TrackId::new("kaiten").unwrap());
                assert_eq!(context_id, child, "the child leaves, never the parent");
            }
            other => panic!("expected the child to detach, got {other:?}"),
        }
    }

    /// A check-in cannot write, so the next tick reads its report and puts it
    /// in the main context's log: a FINDING becomes a notification, a QUIET
    /// report becomes none, and a check-in that reported neither is itself
    /// reported. (A handoff note needs a character author; the tick is the
    /// clock, so it leaves none.)
    #[test]
    fn companion_tick_puts_each_checkin_report_in_front_of_the_seat() {
        crate::on_rc_thread(companion_tick_puts_each_checkin_report_in_front_of_the_seat_body);
    }

    async fn companion_tick_puts_each_checkin_report_in_front_of_the_seat_body() {
        let (d, main) = companion_fixture().await;
        // The check-in notices in the main context's log, oldest first.
        let notes = |d: &std::sync::Arc<KjDispatcher>| {
            let d = d.clone();
            async move {
                d.block_store().block_snapshots(main).unwrap().iter()
                    .filter(|b| b.kind == BlockKind::Notification && b.content.starts_with("=== Check-in "))
                    .map(|b| b.content.clone()).collect::<Vec<_>>().join("\n")
            }
        };
        let current_checkin = |d: &KjDispatcher| -> ContextId {
            let label = d.kernel_db().lock().get_context_env(main).unwrap().into_iter()
                .find(|e| e.key == "LAST_CHECKIN").expect("the tick records the check-in it forked").value;
            lookup_context_id(d, &label)
        };
        let report = |d: &std::sync::Arc<KjDispatcher>, child: ContextId, text: &str| {
            let d = d.clone();
            let text = text.to_string();
            async move {
                let reporter = KjCaller { privileged: true, ..caller_with_context(child) };
                let r = d.dispatch(&argv(&["block", "create", "--role", "model", "--kind", "text", "--content", &text]), &reporter).await;
                assert!(r.is_ok(), "could not write the report: {}", r.message());
            }
        };

        // Tick 1 forks the first check-in, which reports a finding.
        fire_companion_tick(&d, main, 1).await;
        assert!(rc_errors(&d, main).is_empty(), "{:?}", rc_errors(&d, main));
        // A model's message opens with blank lines and ends with its verdict.
        report(&d, current_checkin(&d), "\n\nI looked at the disks.\n\nFINDING: the disk on harbor is at 97 percent.").await;

        // Tick 2 puts that finding in the log, then forks the second check-in, which is quiet.
        fire_companion_tick(&d, main, 2).await;
        assert!(rc_errors(&d, main).is_empty(), "{:?}", rc_errors(&d, main));
        let after_finding = notes(&d).await;
        assert!(after_finding.contains("97 percent") && after_finding.contains("reported ==="), "{after_finding}");
        report(&d, current_checkin(&d), "\n\nI checked the models and the contexts.\n\nQUIET: nothing changed.").await;

        // Tick 3 reads the quiet report and writes nothing, then forks a third
        // check-in that reports neither word.
        fire_companion_tick(&d, main, 3).await;
        assert!(rc_errors(&d, main).is_empty(), "{:?}", rc_errors(&d, main));
        assert_eq!(notes(&d).await, after_finding, "a quiet check-in leaves no notice");

        // Tick 4 reports the third check-in as a finding about itself.
        fire_companion_tick(&d, main, 4).await;
        assert!(rc_errors(&d, main).is_empty(), "{:?}", rc_errors(&d, main));
        let after_silent = notes(&d).await;
        assert!(after_silent.contains("left no QUIET: or FINDING: report"), "{after_silent}");
        assert!(after_silent.contains("97 percent"), "the earlier notice stays: {after_silent}");
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    #[test]
    fn companion_tick_warns_then_rotates_without_handoff() {
        crate::on_rc_thread(companion_tick_warns_then_rotates_without_handoff_body);
    }

    async fn companion_tick_warns_then_rotates_without_handoff_body() {
        use crate::hyoushigi::BeatCommand;
        use kaijutsu_types::{ContextState, TrackId};
        let (d, main) = companion_fixture().await;
        seat_on_track(&d, main);
        let mut commands = beat_stand_in(&d);
        fill_context(&d, main, 200_000);

        let prose = "The sample is ready for review.";
        insert_text_block(&d, main, prose);
        let performer = d.kernel_db().lock().get_context(main).unwrap().unwrap().performer.unwrap();
        let base = caller_with_context(main);
        let writer = KjCaller {
            inv: crate::invocation::Invocation { principal_id: performer, actor_id: performer, ..base.inv.clone() },
            ..base
        };
        let note = "The next sample is due Friday.";
        let noted = d.dispatch(&argv(&["handoff", "note", note]), &writer).await;
        assert!(noted.is_ok(), "{}", noted.message());
        let tail_before = d.dispatch(&argv(&["handoff", "tail"]), &writer).await;
        assert!(tail_before.is_ok() && tail_before.message().contains(note), "{}", tail_before.message());
        let before: std::collections::HashSet<_> = d.block_store().block_snapshots(main).unwrap()
            .into_iter().map(|b| b.id).collect();

        fire_companion_tick(&d, main, 1).await;
        assert!(rc_errors(&d, main).is_empty(), "{:?}", rc_errors(&d, main));
        assert!(checkins_of(&d, main).is_empty(), "no check-in on the grace tick");
        let added: Vec<_> = d.block_store().block_snapshots(main).unwrap().into_iter()
            .filter(|b| !before.contains(&b.id)).collect();
        assert!(!added.iter().any(|b| b.role == Role::User), "the grace tick must not drive a turn: {added:?}");
        assert!(added.iter().any(|b| {
            b.kind == BlockKind::Notification && b.content.contains("next tick")
                && b.content.contains("without copying") && b.content.contains("history")
        }), "the grace tick must warn about rotation without copying history: {added:?}");
        assert!(!added.iter().any(|b| b.content.contains(note) || b.content.contains("kj handoff note")),
            "the grace tick must not recall notes or ask for one: {added:?}");
        let env = |ctx| d.kernel_db().lock().get_context_env(ctx).unwrap().into_iter()
            .map(|e| (e.key, e.value)).collect::<std::collections::HashMap<_, _>>();
        assert!(env(main).contains_key("WRAPUP_AT"), "the grace tick is marked");
        assert_eq!(d.kernel_db().lock().get_context(main).unwrap().unwrap().archived_at, None, "not rotated yet");

        // Consume the marker, including one left by the legacy wrap-up.
        fire_companion_tick(&d, main, 2).await;
        assert!(rc_errors(&d, main).is_empty(), "{:?}", rc_errors(&d, main));
        let successor = lookup_context_id(&d, "main");
        assert_ne!(successor, main, "the label moved to the successor");
        let old = d.kernel_db().lock().get_context(main).unwrap().unwrap();
        assert_ne!(old.context_state, ContextState::Live, "the predecessor was archived");
        assert!(!env(main).contains_key("WRAPUP_AT"), "rotation consumes the legacy marker");
        let env = env(successor);
        assert_eq!(env.get("ROTATED_FROM"), Some(&main.to_hex()));
        assert!(!env.contains_key("WRAPUP_AT"), "the successor must not inherit the marker");
        let contents = block_contents_in(&d, successor);
        assert!(!contents.iter().any(|c| c.contains(prose) || c.contains(note)),
            "plain rotation must not copy predecessor prose or character notes: {contents:?}");
        let reader = KjCaller {
            inv: crate::invocation::Invocation { context_id: Some(successor), ..writer.inv.clone() },
            ..writer
        };
        let tail_after = d.dispatch(&argv(&["handoff", "tail"]), &reader).await;
        assert!(tail_after.is_ok(), "{}", tail_after.message());
        assert_eq!(tail_after.message(), tail_before.message(), "the character log remains available and unchanged");

        let mut seen = Vec::new();
        while let Ok(Some(command)) = tokio::time::timeout(std::time::Duration::from_millis(500), commands.recv()).await {
            seen.push(command);
        }
        assert!(seen.iter().any(|c| matches!(c,
            BeatCommand::Attach { track, context_id, attachment, .. }
                if *track == TrackId::new("kaiten").unwrap() && *context_id == successor && attachment.wakeup.every == 3600)),
            "the successor rejoins the track with the same wakeup: {seen:?}");
        assert!(seen.iter().any(|c| matches!(c,
            BeatCommand::Detach { track, context_id }
                if *track == TrackId::new("kaiten").unwrap() && *context_id == main)),
            "the predecessor leaves the track: {seen:?}");
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// Opt-in migration carries the predecessor's prose exactly once.
    #[test]
    fn a_migrating_rotation_injects_no_predecessor_tail() {
        crate::on_rc_thread(a_migrating_rotation_injects_no_predecessor_tail_body);
    }

    async fn a_migrating_rotation_injects_no_predecessor_tail_body() {
        let (d, main) = companion_fixture().await;
        let kaiten = d.kernel_db().lock().get_context(main).unwrap().unwrap().performer.unwrap();
        let after = d.block_store().last_block_id(main);
        d.block_store()
            .insert_block_as(
                main, None, after.as_ref(), Role::Model, kaijutsu_types::BlockKind::Text,
                "PROSE FROM BEFORE".to_string(), kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain, Some(kaiten),
            )
            .unwrap();
        let caller = KjCaller {
            privileged: true,
            ..KjCaller::new(crate::invocation::Invocation::new(kaiten, Some(main), kaijutsu_types::SessionId::new()))
        };
        let r = d.dispatch(&argv(&["context", "rotate", "--migrate"]), &caller).await;
        assert!(r.is_ok(), "rotate failed: {}", r.message());
        let successor = lookup_context_id(&d, "main");
        assert!(rc_errors(&d, successor).is_empty(), "{:?}", rc_errors(&d, successor));
        let contents = block_contents_in(&d, successor);
        assert_eq!(
            contents.iter().filter(|c| c.contains("PROSE FROM BEFORE")).count(),
            1,
            "the prose is carried once and not repeated as a tail: {contents:?}"
        );
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    // ── rotation signoff ──────────────────────────────────────────────────

    /// A context played by `rc-mcp` under a `mid` supervisor: the `mcp` loadout
    /// carries the writable shell and its gate allows an uncovered statement,
    /// so a model tool call can run `kj context rotate`. The test installs an
    /// `archive` lifecycle that leaves a marker and the shipped actor `done` lifecycle,
    /// which reports to the supervisor. `grant_done` gives the seat its ordinary
    /// `builtin.turn` grant; without it, only a rotation signoff may offer
    /// `done`.
    async fn rotate_fixture(grant_done: bool) -> (std::sync::Arc<KjDispatcher>, KjCaller, ContextId, ContextId) {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        d.kernel().broker().set_db(d.kernel_db().clone()).await;
        // The test dispatcher leaves the broker empty; a model shell call and
        // the signoff's `done` need the builtin servers production registers.
        d.kernel()
            .register_builtin_mcp_servers(d.block_store().clone(), d.kernel().file_cache().clone(), None, d.kernel_db().clone())
            .await
            .expect("register builtin mcp servers");
        // The seat rotates itself; the shipped gate would hold that for a guardian.
        crate::kj::edge_tests::write_gate_toml(&d, "[rc.mcp]\nallow = [\"kj context rotate\"]\n").await;
        let console = console_caller(&d);

        let r = d.dispatch(&argv(&["context", "create", rc_performer(&d, "actor").as_str(), "--name", "mid"]), &console).await;
        assert!(r.is_ok(), "create the senpai: {}", r.message());
        let mid = lookup_context_id(&d, "mid");

        let performer = rc_performer(&d, "mcp");
        if grant_done {
            use crate::vfs::VfsOps as _;
            let rc_host = d.kernel().vfs().real_path(std::path::Path::new("/config/rc")).await.unwrap().expect("host rc root");
            let auth_path = rc_host.join(&performer).join(crate::authority::AUTHORITY_FILE);
            let existing = std::fs::read_to_string(&auth_path).unwrap();
            let updated = existing.replace("grants = [", "grants = [\n    \"builtin.turn\",");
            std::fs::write(&auth_path, updated).unwrap();
        }
        let principal = d.kernel_db().lock().get_character_by_name(&performer).unwrap().unwrap().principal_id;
        d.kernel_db().lock().seed_test_slots(principal, "mock", "mock-model", &["model"]).unwrap();
        install_rc_script_file(
            &d,
            "/config/rc/mcp/archive/S00-mark.kai",
            "kj block create --role system --kind text --content 'archive-hook-ran'",
        ).await;
        let done = crate::seed_scripts::seed_body("/config/rc/actor/done/S10-notify.kai").expect("actor done lifecycle");
        install_rc_script_file(&d, "/config/rc/mcp/done/S10-notify.kai", done).await;

        let r = d.dispatch(
            &argv(&["context", "create", performer.as_str(), "--name", "rot", "--supervisor", "mid"]),
            &console,
        ).await;
        assert!(r.is_ok(), "create the rotating seat: {}", r.message());
        let rot = lookup_context_id(&d, "rot");
        if grant_done {
            let r = d.dispatch(&argv(&["binding", "allow", "builtin.turn", "rot"]), &console).await;
            assert!(r.is_ok(), "grant the seat its done tool: {}", r.message());
        }
        (d, console, mid, rot)
    }

    /// Register the fixture's mock backend and return the per-call tool
    /// rosters, the per-call messages, and the handle that holds call
    /// `hold_at` (or `usize::MAX` for none).
    async fn install_rotate_mock(
        d: &std::sync::Arc<KjDispatcher>,
        script: Vec<Vec<crate::llm::StreamEvent>>,
        hold_at: usize,
    ) -> (
        std::sync::Arc<parking_lot::Mutex<Vec<Vec<String>>>>,
        std::sync::Arc<parking_lot::Mutex<Vec<Vec<crate::llm::Message>>>>,
        std::sync::Arc<crate::llm::CallHold>,
    ) {
        use crate::llm::{MockClient, Provider};
        let (mock, sent) = MockClient::new("").with_scripted_stream(script).recording_sent_messages();
        let (mock, tools) = mock.recording_tools();
        let (mock, hold) = mock.holding_call(hold_at);
        d.kernel().llm().write().await.register("mock", std::sync::Arc::new(Provider::Mock(mock)));
        (tools, sent, hold)
    }

    fn rotate_turn_stop(reason: &str) -> crate::llm::StreamEvent {
        crate::llm::StreamEvent::Done {
            stop_reason: Some(reason.into()), input_tokens: None, output_tokens: None, extra: None,
        }
    }

    fn successor_of(d: &KjDispatcher, predecessor: ContextId) -> ContextId {
        let db = d.kernel_db().lock();
        db.list_all_contexts().unwrap().into_iter()
            .find(|row| db.get_context_env(row.context_id).unwrap().iter()
                .any(|env| env.key == "ROTATED_FROM" && env.value == predecessor.to_hex()))
            .map(|row| row.context_id)
            .unwrap_or_else(|| panic!("no successor of {}", predecessor.short()))
    }

    /// Every context whose `ROTATED_FROM` names `predecessor`, live or
    /// archived. A rotation makes one, so a second entry is a second
    /// successor nobody asked for.
    fn successors_of(d: &KjDispatcher, predecessor: ContextId) -> Vec<ContextId> {
        let db = d.kernel_db().lock();
        db.list_all_contexts().unwrap().into_iter()
            .filter(|row| db.get_context_env(row.context_id).unwrap().iter()
                .any(|env| env.key == "ROTATED_FROM" && env.value == predecessor.to_hex()))
            .map(|row| row.context_id)
            .collect()
    }

    fn context_env(d: &KjDispatcher, ctx: ContextId) -> std::collections::HashMap<String, String> {
        d.kernel_db().lock().get_context_env(ctx).unwrap().into_iter()
            .map(|env| (env.key, env.value)).collect()
    }

    /// Poll a synchronous fact for up to 20 seconds. `kj drive` admits a turn
    /// and returns, and the `done` and `archive` rc runs are queued out of
    /// line, so their blocks and run rows trail the turn's own ending.
    async fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            if ready() { return; }
            if std::time::Instant::now() > deadline { panic!("timed out waiting for {what}"); }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// A rotation the seat starts from its own running turn widens the turn by
    /// exactly one inference, offering only `done`, and leaves the predecessor
    /// live until that inference ends. The archive lifecycle runs after it,
    /// the label and handoff move to the successor, and the ordinary `done`
    /// lifecycle still reports to the supervisor.
    #[test]
    fn rotate_signoff_defers_archive_and_offers_one_final_done_call() {
        crate::on_rc_thread(rotate_signoff_defers_archive_and_offers_one_final_done_call_body);
    }

    async fn rotate_signoff_defers_archive_and_offers_one_final_done_call_body() {
        use crate::llm::StreamEvent;
        let (d, console, mid, rot) = rotate_fixture(true).await;
        seat_on_track(&d, rot);
        let character = d.kernel_db().lock().get_context(rot).unwrap().unwrap().performer
            .expect("the seat has a performer");
        d.kernel_db().lock().set_character_handoff_ctx(character, Some(rot)).unwrap();
        let script = vec![
            vec![
                StreamEvent::ToolUse {
                    id: "call_rotate".into(), name: "shell".into(),
                    input: serde_json::json!({
                        "command": "kj context rotate --handoff 'the next seat has the plan'"
                    }),
                    signature: None,
                },
                rotate_turn_stop("tool_use"),
            ],
            vec![
                StreamEvent::TextStart,
                StreamEvent::TextDelta("final signoff words".into()),
                StreamEvent::TextEnd,
                StreamEvent::ToolUse {
                    id: "call_done".into(), name: "done".into(),
                    input: serde_json::json!({"status": "done", "feedback": "handed off"}),
                    signature: None,
                },
                rotate_turn_stop("tool_use"),
            ],
        ];
        let (tools, sent, hold) = install_rotate_mock(&d, script, 1).await;

        let admitted = d.dispatch(&argv(&["drive", "rot", "--prompt", "carry the work forward"]), &console).await;
        assert!(admitted.is_ok(), "drive the rotating seat: {}", admitted.message());
        tokio::time::timeout(std::time::Duration::from_secs(20), hold.entered.notified())
            .await.expect("the signoff inference was entered");

        {
            let tools = tools.lock();
            assert_eq!(tools.len(), 2, "one tool round and one signoff call: {tools:?}");
            assert!(tools[0].iter().any(|tool| tool == "shell"), "the first call holds the writable shell: {:?}", tools[0]);
            assert_eq!(tools[1], ["done"], "the signoff call offers only done: {:?}", tools[1]);
        }
        assert!(sent.lock().len() == 2, "the signoff call was sent");
        let predecessor = d.kernel_db().lock().get_context(rot).unwrap().expect("predecessor row");
        assert!(predecessor.archived_at.is_none(), "the predecessor stays live while the signoff inference runs");
        assert!(run_rows_for_verb(&d, VERB_ARCHIVE).is_empty(), "the archive lifecycle waits for the signoff call to end");
        assert!(!block_contents_in(&d, rot).iter().any(|content| content.contains("archive-hook-ran")),
            "no archive marker before the signoff call ends");
        let successor = successor_of(&d, rot);
        assert_eq!(d.kernel_db().lock().get_context(successor).unwrap().unwrap().label, None,
            "the successor takes no label until the signoff call ends");
        assert_eq!(d.kernel_db().lock().get_character(character).unwrap().unwrap().handoff_ctx, Some(rot),
            "the handoff pointer stays on the predecessor until the signoff call ends");
        assert!(d.kernel_db().lock().list_attachments_for_context(rot).unwrap().iter()
                .any(|attachment| attachment.track_id == "kaiten"),
            "the predecessor keeps its ring seat while the signoff call is held");

        hold.release.notify_one();
        wait_for("the rotation to settle", || {
            d.kernel_db().lock().get_context(rot).unwrap().unwrap().archived_at.is_some() || tools.lock().len() > 2
        }).await;
        {
            let rosters = tools.lock();
            assert_eq!(rosters.len(), 2, "no model call follows the signoff call: {rosters:?}");
        }
        assert_eq!(sent.lock().len(), 2, "no request follows the signoff request");
        wait_for("the archive lifecycle to finish", || {
            run_rows_for_verb(&d, VERB_ARCHIVE).iter()
                .any(|run| run.context_id == rot.as_bytes() && run.finished_at.is_some())
        }).await;
        wait_for("the senpai to hear the done report", || {
            d.block_store().block_snapshots(mid).unwrap().iter()
                .any(|block| block.kind == BlockKind::Drift && block.content.contains("actor 'rot' finished"))
        }).await;
        wait_for("the done lifecycle to finish", || {
            run_rows_for_verb(&d, VERB_DONE).iter()
                .any(|run| run.context_id == rot.as_bytes() && run.finished_at.is_some())
        }).await;
        let predecessor = d.kernel_db().lock().get_context(rot).unwrap().unwrap();
        assert!(predecessor.archived_at.is_some(), "the predecessor archived at the turn's end");
        assert_eq!(lookup_context_id(&d, "rot"), successor, "the label moved to the successor");
        let env = context_env(&d, successor);
        assert_eq!(env.get("ROTATED_FROM"), Some(&rot.to_hex()), "the successor names its predecessor");
        assert_eq!(env.get("ROTATED_HANDOFF"), Some(&"1".to_string()), "the handoff flag carried");
        assert_eq!(d.kernel_db().lock().get_character(character).unwrap().unwrap().handoff_ctx, Some(successor),
            "the character's handoff pointer moved to the successor");
        let attachments = d.kernel_db().lock().list_attachments_for_context(successor).unwrap();
        assert!(attachments.iter().any(|attachment| attachment.track_id == "kaiten"),
            "the successor keeps the predecessor's ring seat: {attachments:?}");

        let contents = block_contents_in(&d, rot);
        let marker = contents.iter().position(|content| content.contains("archive-hook-ran"))
            .unwrap_or_else(|| panic!("the archive lifecycle left its marker: {contents:?}"));
        let final_words = contents.iter().position(|content| content.contains("final signoff words"))
            .unwrap_or_else(|| panic!("the final inference left its words: {contents:?}"));
        assert!(marker > final_words, "the archive lifecycle runs after the final inference: {contents:?}");
        let archive = run_rows_for_verb(&d, VERB_ARCHIVE);
        assert_eq!(archive.len(), 1, "one archive lifecycle run: {archive:?}");
        assert_eq!(archive[0].context_id, rot.as_bytes(), "the archive lifecycle ran on the predecessor");
        assert!(archive[0].finished_at.is_some(), "the archive lifecycle finished: {:?}", archive[0]);
        let done: Vec<_> = run_rows_for_verb(&d, VERB_DONE).into_iter()
            .filter(|run| run.context_id == rot.as_bytes()).collect();
        assert_eq!(done.len(), 1, "one done lifecycle run on the predecessor: {done:?}");
        assert!(done[0].finished_at.is_some(), "the done lifecycle finished: {:?}", done[0]);
        let drift = d.block_store().block_snapshots(mid).unwrap().into_iter()
            .find(|block| block.kind == BlockKind::Drift && block.content.contains("actor 'rot' finished"))
            .unwrap_or_else(|| panic!("the senpai heard how the turn ended: {:?}", block_contents_in(&d, mid)));
        assert!(drift.content.contains("handed off"), "the done report carried the model's words: {}", drift.content);
        assert!(block_contents_in(&d, successor).iter().any(|content| content.contains("the next seat has the plan")),
            "the handoff brief reached the successor");
        assert!(rc_errors(&d, rot).is_empty(), "{:?}", rc_errors(&d, rot));
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// A signoff call that does not call `done` still ends the turn after that
    /// one inference, and the predecessor still archives. The model gets no
    /// done nudge for the final text.
    #[test]
    fn rotate_signoff_without_done_still_archives_and_makes_no_second_nudge() {
        crate::on_rc_thread(rotate_signoff_without_done_still_archives_and_makes_no_second_nudge_body);
    }

    async fn rotate_signoff_without_done_still_archives_and_makes_no_second_nudge_body() {
        use crate::llm::StreamEvent;
        let (d, _console, mid, rot) = rotate_fixture(true).await;
        let script = vec![
            vec![
                StreamEvent::ToolUse {
                    id: "call_rotate".into(), name: "shell".into(),
                    input: serde_json::json!({"command": "kj context rotate"}),
                    signature: None,
                },
                rotate_turn_stop("tool_use"),
            ],
            vec![
                StreamEvent::TextStart,
                StreamEvent::TextDelta("no done here".into()),
                StreamEvent::TextEnd,
                rotate_turn_stop("end_turn"),
            ],
        ];
        let (tools, sent, _hold) = install_rotate_mock(&d, script, usize::MAX).await;

        let r = d.dispatch(&argv(&["drive", "rot", "--prompt", "carry the work forward"]), &_console).await;
        assert!(r.is_ok(), "drive the rotating seat: {}", r.message());
        wait_for("the rotation to settle", || {
            d.kernel_db().lock().get_context(rot).unwrap().unwrap().archived_at.is_some() || tools.lock().len() > 2
        }).await;
        {
            let rosters = tools.lock();
            assert_eq!(rosters.len(), 2, "the signoff call is the last model call: {rosters:?}");
            assert_eq!(rosters[1], ["done"], "the signoff call offers only done: {:?}", rosters[1]);
        }
        assert_eq!(sent.lock().len(), 2, "the turn sends no request after the signoff call");
        wait_for("the senpai to hear the text-only ending", || {
            d.block_store().block_snapshots(mid).unwrap().iter()
                .any(|block| block.kind == BlockKind::Drift && block.content.contains("ended its turn without calling done"))
        }).await;

        let predecessor = d.kernel_db().lock().get_context(rot).unwrap().unwrap();
        assert!(predecessor.archived_at.is_some(), "the predecessor archived without a done call");
        let successor = successor_of(&d, rot);
        assert_eq!(lookup_context_id(&d, "rot"), successor, "the label moved to the successor");
        let contents = block_contents_in(&d, rot);
        let marker = contents.iter().position(|content| content.contains("archive-hook-ran"))
            .unwrap_or_else(|| panic!("the archive lifecycle left its marker: {contents:?}"));
        let final_text = contents.iter().position(|content| content.contains("no done here"))
            .unwrap_or_else(|| panic!("the final inference left its text: {contents:?}"));
        assert!(marker > final_text, "the archive lifecycle runs after the final inference: {contents:?}");
        let drift = d.block_store().block_snapshots(mid).unwrap().into_iter()
            .find(|block| block.kind == BlockKind::Drift && block.content.contains("actor 'rot'"))
            .unwrap_or_else(|| panic!("the senpai heard how the turn ended: {:?}", block_contents_in(&d, mid)));
        assert!(drift.content.contains("ended its turn without calling done"),
            "the done lifecycle saw the text-only ending: {}", drift.content);
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// A rotation with no turn running archives at once and neither asks the
    /// model for a signoff nor runs the done lifecycle.
    #[test]
    fn rotate_idle_archives_immediately_without_a_model_call() {
        crate::on_rc_thread(rotate_idle_archives_immediately_without_a_model_call_body);
    }

    async fn rotate_idle_archives_immediately_without_a_model_call_body() {
        use crate::llm::StreamEvent;
        let (d, console, mid, rot) = rotate_fixture(false).await;
        let script = vec![vec![
            StreamEvent::TextStart,
            StreamEvent::TextDelta("the model must not run".into()),
            StreamEvent::TextEnd,
            rotate_turn_stop("end_turn"),
        ]];
        let (tools, sent, _hold) = install_rotate_mock(&d, script, usize::MAX).await;
        let performer = d.kernel_db().lock().get_context(rot).unwrap().unwrap().performer.unwrap();
        let mut caller = caller_with_context(rot);
        caller.inv.principal_id = console.inv.principal_id;
        caller.inv.actor_id = performer;
        caller.privileged = true;

        let r = d.dispatch(&argv(&["context", "rotate", "--handoff", "idle handoff"]), &caller).await;
        assert!(r.is_ok(), "rotate the idle seat: {}", r.message());
        assert!(tools.lock().is_empty(), "idle rotation makes no model call");
        assert!(sent.lock().is_empty(), "idle rotation sends no request");
        let predecessor = d.kernel_db().lock().get_context(rot).unwrap().unwrap();
        assert!(predecessor.archived_at.is_some(), "idle rotation archives at once");
        let successor = successor_of(&d, rot);
        assert_eq!(lookup_context_id(&d, "rot"), successor, "the label moved to the successor");
        assert!(block_contents_in(&d, rot).iter().any(|content| content.contains("archive-hook-ran")),
            "the archive lifecycle ran");
        assert!(!block_contents_in(&d, rot).iter().any(|content| content.contains("the model must not run")),
            "no model text reached the predecessor");
        assert!(run_rows_for_verb(&d, VERB_DONE).is_empty(), "an idle rotation runs no done lifecycle");
        assert!(!block_contents_in(&d, mid).iter().any(|content| content.contains("actor 'rot'")),
            "the senpai hears nothing from a rotation with no turn");
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// A rotation signoff offers `done` even when the seat never held the
    /// ordinary `builtin.turn` grant, so the final call can end the task.
    #[test]
    fn rotate_signoff_offers_done_without_the_turn_binding() {
        crate::on_rc_thread(rotate_signoff_offers_done_without_the_turn_binding_body);
    }

    async fn rotate_signoff_offers_done_without_the_turn_binding_body() {
        use crate::llm::StreamEvent;
        let (d, console, mid, rot) = rotate_fixture(false).await;
        let script = vec![
            vec![
                StreamEvent::ToolUse {
                    id: "call_rotate".into(), name: "shell".into(),
                    input: serde_json::json!({"command": "kj context rotate"}),
                    signature: None,
                },
                rotate_turn_stop("tool_use"),
            ],
            vec![
                StreamEvent::ToolUse {
                    id: "call_shell".into(), name: "shell".into(),
                    input: serde_json::json!({
                        "command": "kj block create --role model --kind text --content 'hallucinated shell ran'"
                    }),
                    signature: None,
                },
                StreamEvent::ToolUse {
                    id: "call_done".into(), name: "done".into(),
                    input: serde_json::json!({"status": "done", "feedback": "signoff only"}),
                    signature: None,
                },
                rotate_turn_stop("tool_use"),
            ],
        ];
        let (tools, _sent, _hold) = install_rotate_mock(&d, script, usize::MAX).await;

        let r = d.dispatch(&argv(&["drive", "rot", "--prompt", "carry the work forward"]), &console).await;
        assert!(r.is_ok(), "drive the rotating seat: {}", r.message());
        wait_for("the rotation to settle", || {
            d.kernel_db().lock().get_context(rot).unwrap().unwrap().archived_at.is_some() || tools.lock().len() > 2
        }).await;
        {
            let rosters = tools.lock();
            assert_eq!(rosters.len(), 2, "one tool round and one signoff call: {rosters:?}");
            assert!(!rosters[0].iter().any(|tool| tool == "done"), "the ordinary call had no done tool: {:?}", rosters[0]);
            assert_eq!(rosters[1], ["done"], "the signoff call offers done: {:?}", rosters[1]);
        }
        wait_for("the done call to report", || {
            d.block_store().block_snapshots(mid).unwrap().iter()
                .any(|block| block.kind == BlockKind::Drift && block.content.contains("actor 'rot' finished"))
        }).await;
        let predecessor = d.kernel_db().lock().get_context(rot).unwrap().unwrap();
        assert!(predecessor.archived_at.is_some(), "the predecessor archived");
        let drift = d.block_store().block_snapshots(mid).unwrap().into_iter()
            .find(|block| block.kind == BlockKind::Drift && block.content.contains("actor 'rot' finished"))
            .unwrap_or_else(|| panic!("the done call reached the shipped lifecycle: {:?}", block_contents_in(&d, mid)));
        assert!(drift.content.contains("signoff only"), "the done report carried the model's words: {}", drift.content);
        let contents = block_contents_in(&d, rot);
        assert!(!contents.iter().any(|content| content.trim() == "hallucinated shell ran"),
            "a tool the signoff did not offer did not run: {contents:?}");
        assert!(contents.iter().any(|content| content.contains("not offered") && content.contains("only `done`")),
            "the unoffered sibling was refused in place: {contents:?}");
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// Assert that nothing waits in the beat ingress: a refused rotation must
    /// not send a command.
    fn assert_no_beat_request(
        ingress: &mut tokio::sync::mpsc::Receiver<crate::hyoushigi::BeatRequest>,
        what: &str,
    ) {
        match ingress.try_recv() {
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
            Ok(request) => panic!("{what} sent a beat scheduler request: {request:?}"),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => panic!("the beat ingress closed before {what} answered"),
        }
    }

    /// A rotation claims its predecessor before it leaves the track, and the
    /// claim lasts until its turn's end settles it. While the first detach's
    /// acknowledgement is held — before the successor's `create` lifecycle
    /// and before the signoff is recorded — a second `kj context rotate` from
    /// another context refuses with no scheduler request and no second
    /// successor. A caller with no authority hears the ordinary authority
    /// refusal, not the pending one. The same holds while the signoff call is
    /// held, and the first rotation still settles when it ends.
    #[test]
    fn rotate_refuses_a_second_rotation_while_the_first_is_pending() {
        crate::on_rc_thread(rotate_refuses_a_second_rotation_while_the_first_is_pending_body);
    }

    async fn rotate_refuses_a_second_rotation_while_the_first_is_pending_body() {
        use crate::hyoushigi::{BeatCommand, BeatRequest};
        use crate::llm::StreamEvent;
        use kaijutsu_types::TrackId;
        let (d, console, _mid, rot) = rotate_fixture(true).await;
        // The first detach's reply is the deterministic window: the rotation
        // is inside `detach_from_scheduler`, before the successor's `create`
        // lifecycle and before the signoff is recorded.
        seat_on_track(&d, rot);
        let (tx, mut ingress) = crate::hyoushigi::BeatIngress::with_capacity(64);
        assert!(d.kernel().set_beat_ingress(tx), "the test owns the beat ingress");
        let script = vec![
            vec![
                StreamEvent::ToolUse {
                    id: "call_rotate".into(), name: "shell".into(),
                    input: serde_json::json!({
                        "command": "kj context rotate --handoff 'the next seat has the plan'"
                    }),
                    signature: None,
                },
                rotate_turn_stop("tool_use"),
            ],
            vec![
                StreamEvent::TextStart,
                StreamEvent::TextDelta("signing off".into()),
                StreamEvent::TextEnd,
                StreamEvent::ToolUse {
                    id: "call_done".into(), name: "done".into(),
                    input: serde_json::json!({"status": "done", "feedback": "handed off"}),
                    signature: None,
                },
                rotate_turn_stop("tool_use"),
            ],
        ];
        let (tools, sent, hold) = install_rotate_mock(&d, script, 1).await;

        let admitted = d.dispatch(&argv(&["drive", "rot", "--prompt", "carry the work forward"]), &console).await;
        assert!(admitted.is_ok(), "drive the rotating seat: {}", admitted.message());
        let detach_reply = loop {
            let request = tokio::time::timeout(std::time::Duration::from_secs(20), ingress.recv())
                .await.expect("the first rotation reached its detach").expect("the beat ingress is open");
            match request {
                BeatRequest::Command { command: BeatCommand::Detach { track, context_id }, reply }
                    if track == TrackId::new("kaiten").unwrap() && context_id == rot =>
                {
                    break reply.expect("the rotation awaits its detach");
                }
                BeatRequest::Command { reply, .. } => { if let Some(reply) = reply { let _ = reply.send(Ok(None)); } }
                BeatRequest::Snapshot { reply } => { let _ = reply.send(Vec::new()); }
                _ => {}
            }
        };
        assert!(d.kernel_db().lock().get_context(rot).unwrap().unwrap().archived_at.is_none(),
            "the predecessor is live while it leaves its track");

        // Another context asking in that window finds the claim and is
        // refused before it touches the scheduler. A regression waits on the
        // held reply, so the timeout is the failure.
        let cross = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            d.dispatch(&argv(&["context", "rotate", &rot.to_hex()]), &console),
        ).await.expect("a second rotation must be refused while the first is detaching");
        assert!(!cross.is_ok(), "a second rotation is refused: {}", cross.message());
        assert!(cross.message().contains("already has a rotation"),
            "the refusal names the rotation in flight: {}", cross.message());
        assert_no_beat_request(&mut ingress, "the refused rotation");

        let _ = detach_reply.send(Ok(None));
        tokio::time::timeout(std::time::Duration::from_secs(20), hold.entered.notified())
            .await.expect("the signoff inference was entered");
        let successors = successors_of(&d, rot);
        assert_eq!(successors.len(), 1, "the refused rotation made no successor: {successors:?}");
        let successor = successors[0];
        assert!(d.kernel_db().lock().get_context(successor).unwrap().unwrap().label.is_none(),
            "the one successor takes no label until the signoff ends");
        assert_no_beat_request(&mut ingress, "the deferred rotation");

        // While the signoff call is held, a rotation from another context and
        // one from a caller without authority refuse, and neither moves
        // anything.
        let pending = d.dispatch(&argv(&["context", "rotate", &rot.to_hex()]), &console).await;
        assert!(!pending.is_ok(), "a cross-context rotation while the signoff is held is refused: {}", pending.message());
        assert!(pending.message().contains("already has a rotation"),
            "the pending rotation is named: {}", pending.message());
        // An outsider performs a context of its own with a full loadout, so only the
        // rotation's own authority rule can refuse it.
        let outsider_ctx = register_context(&d, Some("outsider"), None, PrincipalId::new());
        let outsider = performer_caller(&d, outsider_ctx);
        {
            use crate::vfs::VfsOps as _;
            let outsider_name = d.kernel_db().lock().get_character(outsider.inv.actor_id).unwrap().unwrap().name;
            let rc_host = d.kernel().vfs().real_path(std::path::Path::new("/config/rc")).await.unwrap().expect("host rc root");
            crate::authority_seed::write_authority_file_if_absent(
                &rc_host,
                &outsider_name,
                "version = 1\n[native]\ngrants = [\"operator\"]\n",
            ).unwrap();
            let mut binding = crate::mcp::ContextToolBinding::new();
            binding.grant(crate::mcp::Capability::Operator);
            d.kernel_db().lock().upsert_context_binding(outsider_ctx, &binding).unwrap();
            d.kernel().broker().set_binding(outsider_ctx, binding).await.unwrap();
        }
        let refused = d.dispatch(&argv(&["context", "rotate", &rot.to_hex()]), &outsider).await;
        assert!(!refused.is_ok(), "a caller with no authority may not rotate: {}", refused.message());
        assert!(!refused.message().contains("already has a rotation"),
            "the authority refusal comes first: {}", refused.message());
        assert!(refused.message().contains("may rotate"), "the ordinary authority refusal: {}", refused.message());
        assert_eq!(successors_of(&d, rot).len(), 1, "the refused asks made no successor");
        assert_no_beat_request(&mut ingress, "the refused asks");

        hold.release.notify_one();
        wait_for("the first rotation to settle", || {
            d.kernel_db().lock().get_context(rot).unwrap().unwrap().archived_at.is_some()
        }).await;
        {
            let rosters = tools.lock();
            assert_eq!(rosters.len(), 2, "the signoff call is the last model call: {rosters:?}");
        }
        assert_eq!(sent.lock().len(), 2, "no request follows the signoff request");
        assert_eq!(lookup_context_id(&d, "rot"), successor, "the one successor took the label");
        assert_eq!(successors_of(&d, rot), vec![successor], "still one successor after settling");
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// A successor archived by id while its rotation waits on the signoff
    /// leaves the predecessor live and labeled. The settle checks the
    /// successor before it runs the predecessor's archive lifecycle, writes
    /// why into the predecessor's log, and runs no archive lifecycle for a
    /// seat it cannot replace.
    #[test]
    fn a_pending_rotate_whose_successor_was_archived_leaves_the_predecessor_live() {
        crate::on_rc_thread(a_pending_rotate_whose_successor_was_archived_leaves_the_predecessor_live_body);
    }

    async fn a_pending_rotate_whose_successor_was_archived_leaves_the_predecessor_live_body() {
        use crate::llm::StreamEvent;
        let (d, console, _mid, rot) = rotate_fixture(true).await;
        let script = vec![
            vec![
                StreamEvent::ToolUse {
                    id: "call_rotate".into(), name: "shell".into(),
                    input: serde_json::json!({"command": "kj context rotate"}),
                    signature: None,
                },
                rotate_turn_stop("tool_use"),
            ],
            vec![
                StreamEvent::TextStart,
                StreamEvent::TextDelta("signing off".into()),
                StreamEvent::TextEnd,
                StreamEvent::ToolUse {
                    id: "call_done".into(), name: "done".into(),
                    input: serde_json::json!({"status": "done", "feedback": "handed off"}),
                    signature: None,
                },
                rotate_turn_stop("tool_use"),
            ],
        ];
        let (tools, sent, hold) = install_rotate_mock(&d, script, 1).await;

        let admitted = d.dispatch(&argv(&["drive", "rot", "--prompt", "carry the work forward"]), &console).await;
        assert!(admitted.is_ok(), "drive the rotating seat: {}", admitted.message());
        tokio::time::timeout(std::time::Duration::from_secs(20), hold.entered.notified())
            .await.expect("the signoff inference was entered");
        let successor = successor_of(&d, rot);
        assert!(d.kernel_db().lock().get_context(successor).unwrap().unwrap().archived_at.is_none(),
            "the successor is live when the signoff starts");

        // The owner of the pending successor archives it by id before the
        // turn ends.
        let confirmed = KjCaller { confirmed: true, ..console.clone() };
        let archived = d.dispatch(&argv(&["context", "archive", &successor.to_hex()]), &confirmed).await;
        assert!(archived.is_ok(), "archive the pending successor: {}", archived.message());
        assert!(d.kernel_db().lock().get_context(successor).unwrap().unwrap().archived_at.is_some(),
            "the successor is gone before the rotation settles");

        hold.release.notify_one();
        wait_for("the rotation to settle", || {
            d.block_store().block_snapshots(rot).unwrap().iter()
                .any(|block| block.kind == BlockKind::Notification && block.content.contains("did not settle"))
        }).await;
        {
            let rosters = tools.lock();
            assert_eq!(rosters.len(), 2, "no model call follows the signoff call: {rosters:?}");
        }
        assert_eq!(sent.lock().len(), 2, "no request follows the signoff request");

        let predecessor = d.kernel_db().lock().get_context(rot).unwrap().unwrap();
        assert!(predecessor.archived_at.is_none(), "the predecessor stays live: {:?}", predecessor);
        assert_eq!(predecessor.label.as_deref(), Some("rot"), "the predecessor keeps its label");
        assert_eq!(lookup_context_id(&d, "rot"), rot, "the live label index still names it");

        // The outcome notice names the archived successor and says the
        // predecessor stays.
        let notice = d.block_store().block_snapshots(rot).unwrap().into_iter()
            .find(|block| block.kind == BlockKind::Notification && block.content.contains("did not settle"))
            .expect("the settle left its outcome notice");
        assert!(notice.content.contains("successor") && notice.content.contains("archived"),
            "the notice names the archived successor: {}", notice.content);
        assert!(notice.content.contains("stays live") || notice.content.contains("keeps its label"),
            "the notice says the predecessor stays: {}", notice.content);

        // The fixture's archive hook is installed for every mcp context, so
        // its absence on the predecessor means the lifecycle did not run; it
        // did run on the successor.
        assert!(!block_contents_in(&d, rot).iter().any(|content| content.contains("archive-hook-ran")),
            "no archive lifecycle ran on the predecessor: {:?}", block_contents_in(&d, rot));
        let archive = run_rows_for_verb(&d, VERB_ARCHIVE);
        assert!(archive.iter().all(|run| run.context_id != rot.as_bytes()),
            "no archive run for the predecessor: {archive:?}");
        assert!(archive.iter().any(|run| run.context_id == successor.as_bytes()),
            "the archive hook ran on the successor: {archive:?}");
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    #[test]
    fn companion_submit_does_not_recall_character_handoff_notes() {
        crate::on_rc_thread(companion_submit_does_not_recall_character_handoff_notes_body);
    }

    async fn companion_submit_does_not_recall_character_handoff_notes_body() {
        let (d, main) = companion_fixture().await;
        let row = d.kernel_db().lock().get_context(main).unwrap().unwrap();
        let performer = row.performer.expect("main has a performer");
        let writer = {
            let base = caller_with_context(main);
            KjCaller { inv: crate::invocation::Invocation { principal_id: performer, actor_id: performer, ..base.inv.clone() }, ..base }
        };
        let note = "Check the report in /work/review.";
        let r = d.dispatch(&argv(&["handoff", "note", note]), &writer).await;
        assert!(r.is_ok(), "note failed: {}", r.message());
        let tail = d.dispatch(&argv(&["handoff", "tail"]), &writer).await;
        assert!(tail.is_ok() && tail.message().contains(note), "{}", tail.message());

        let mut failed = d.kernel().turn_flows().subscribe("turn.failed");
        d.block_store().edit_draft(main, row.created_by, 0, "Anything new?", 0).unwrap();
        crate::runtime::prompt::submit(
            d.kernel(), main, row.created_by, kaijutsu_types::SessionId::new(),
            crate::runtime::prompt::PromptSource::Draft { edge: None },
        ).await.expect("the submit commits");
        // No provider is configured, so the turn fails after its submit rc ran.
        tokio::time::timeout(std::time::Duration::from_secs(5), failed.recv())
            .await.expect("the submitted turn reports its failed startup");

        assert!(!d.block_store().block_snapshots(main).unwrap().iter().any(|b| b.content.contains(note)),
            "submit should not recall the character log");
    }

    /// Fork re-seeds: the child gets its own fresh datetime note on top of
    /// whatever it inherited from the parent (the parent's create-time note
    /// copies over too — fork copies the whole log — so the count grows by
    /// exactly one, not to exactly one).
    // Runs an rc lifecycle; use the production rc stack.
    #[test]
    fn coder_fork_reseeds_datetime_notification() {
        crate::on_rc_thread(coder_fork_reseeds_datetime_notification_body);
    }

    async fn coder_fork_reseeds_datetime_notification_body() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let caller = console_caller(&d);
        let r = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "coder").as_str(), "--name", "parent"]),
                &caller,
            )
            .await;
        assert!(r.is_ok(), "create failed: {}", r.message());
        let parent_id = lookup_context_id(&d, "parent");
        let before = notification_blocks_with_marker(&d, parent_id).len();
        assert_eq!(
            before, 1,
            "parent should carry its create-time datetime note"
        );

        // Privileged: the parent was made via `kj context create` (deny-by-
        // default), so a plain caller would be refused by the `fork` gate.
        // This test exercises fork mechanics, not the capability check.
        let fork_caller = KjCaller {
            privileged: true,
            ..caller_with_context(parent_id)
        };
        let fr = d
            .dispatch(&argv(&["fork", "--name", "child"]), &fork_caller)
            .await;
        assert!(fr.is_ok(), "fork failed: {}", fr.message());
        let child_id = lookup_context_id(&d, "child");
        let after = notification_blocks_with_marker(&d, child_id).len();
        assert_eq!(
            after,
            before + 1,
            "fork must re-seed exactly one fresh datetime note on top of the copied parent one, got: {:?}",
            block_contents_in(&d, child_id)
        );
    }

    // ── The rc run log (approval_ledger::rc_runs) ──────────────────────

    /// Find the run-log row for `(ctx, verb)`. Every test in this section
    /// fires exactly one rc verb per context, so "the one with this verb"
    /// is unambiguous.
    fn find_run_for_context(
        d: &KjDispatcher,
        ctx: ContextId,
        verb: &str,
    ) -> Option<approval_ledger::types::RcRunRow> {
        let db = d.kernel_db().lock();
        let ctx_bytes = ctx.as_bytes().to_vec();
        approval_ledger::rc_runs::list_runs(db.conn_for_ledger())
            .unwrap()
            .into_iter()
            .find(|r| r.context_id == ctx_bytes && r.verb == verb)
    }

    /// The key test this whole slice exists for: a lifecycle run that FAILS
    /// still leaves a FINISHED row with a `Failed` outcome. This is exactly
    /// the incident `approval_ledger::rc_runs`'s module doc names — a
    /// startup rc sweep that silently never ran, with nothing recording
    /// that — except here the failure is loud (an Error block already
    /// exists for it), and the run log's job is to make the *absence* of a
    /// run just as visible as a loud one.
    #[tokio::test]
    async fn a_failing_rc_script_leaves_a_finished_run_with_failed_outcome() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-fail.kai", "exit 9")
        .await;
        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-run-fail"]),
                &caller,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        let new_id = lookup_context_id(&d, "ctx-run-fail");

        let run = find_run_for_context(&d, new_id, "create")
            .expect("a run row must exist for this (context, verb)");
        assert!(
            run.finished_at.is_some(),
            "a failed run must still be FINISHED, not left looking like it's still \
             running: {run:?}"
        );
        assert_eq!(
            run.outcome,
            Some(approval_ledger::types::RcOutcome::Failed),
            "a script that exited nonzero must fail the run: {run:?}"
        );
    }

    /// The non-vacuity companion: a clean lifecycle records started AND
    /// finished, with an `Ok` outcome — proving the assertion above pins a
    /// real failure signal, not an always-`None`/always-absent row.
    #[tokio::test]
    async fn a_successful_rc_lifecycle_records_a_finished_ok_run() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-noop.kai", "true")
        .await;
        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-run-ok"]),
                &caller,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        let new_id = lookup_context_id(&d, "ctx-run-ok");

        let run = find_run_for_context(&d, new_id, "create")
            .expect("a run row must exist for this (context, verb)");
        assert!(run.started_at > 0);
        assert!(run.finished_at.is_some(), "a clean run must still be finished: {run:?}");
        assert_eq!(run.outcome, Some(approval_ledger::types::RcOutcome::Ok));
    }

    /// Per-script rows land in `rc_run_scripts`, in order, each with its
    /// real exit code and a content-addressed body hash — the detail `kj
    /// ledger runs <run-id>` reads.
    #[tokio::test]
    async fn rc_run_records_per_script_rows_in_order() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-first.kai", "true")
        .await;
        install_rc_script_file(&d, "/config/rc/test/create/S10-second.kai", "exit 5")
        .await;
        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-run-scripts"]),
                &caller,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        let new_id = lookup_context_id(&d, "ctx-run-scripts");

        let run = find_run_for_context(&d, new_id, "create").expect("run row");
        let scripts = {
            let db = d.kernel_db().lock();
            approval_ledger::rc_runs::list_run_scripts(db.conn_for_ledger(), &run.run_id).unwrap()
        };
        assert_eq!(scripts.len(), 2, "both scripts must be recorded: {scripts:?}");
        assert!(scripts[0].path.ends_with("S00-first.kai"), "{:?}", scripts[0]);
        assert_eq!(scripts[0].exit_code, Some(0));
        assert!(scripts[1].path.ends_with("S10-second.kai"), "{:?}", scripts[1]);
        assert_eq!(scripts[1].exit_code, Some(5));
        for s in &scripts {
            let finished = s.finished_at.expect("finished_at recorded");
            assert!(
                s.started_at <= finished,
                "started_at must not be after finished_at: {s:?}"
            );
        }
        assert_eq!(
            run.outcome,
            Some(approval_ledger::types::RcOutcome::Failed),
            "one failing script among several fails the whole run (SysV init.d \
             semantics: every script still runs)"
        );
    }

    /// A run that hits the recursion guard runs NO scripts and still
    /// finishes as `Failed` — that guard is itself a failure, not a
    /// no-op, and must not leave a dangling unfinished row.
    #[tokio::test]
    async fn a_recursion_guarded_run_still_finishes_as_failed() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/test/create/S00-noop.kai", r#"kj block create --role system --kind text --content-type text/markdown --content 'would-run'"#)
        .await;
        let mut caller = console_caller(&d);
        caller.inv.rc_depth = MAX_RC_DEPTH;

        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-run-guarded"]),
                &caller,
            )
            .await;
        assert!(result.is_ok());
        let new_id = lookup_context_id(&d, "ctx-run-guarded");

        let run = find_run_for_context(&d, new_id, "create").expect("run row");
        assert!(run.finished_at.is_some());
        assert_eq!(run.outcome, Some(approval_ledger::types::RcOutcome::Failed));
    }

    /// A `create` directory that EXISTS but has no `.kai` scripts in it —
    /// only a non-script file, so the directory is real and non-empty — is
    /// the same "would commit an inert context" shape as an empty or missing
    /// directory: `context create` refuses before committing a row. Exercises
    /// "readdir succeeds, nothing matches `.kai`" rather than "readdir
    /// reports the directory missing"
    /// (`context_create_refuses_a_type_with_no_create_directory`).
    #[tokio::test]
    async fn context_create_refuses_a_create_directory_with_no_kai_scripts() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(
            &d,
            "/config/rc/emptytype/create/README.txt",
            "not an rc script — just here to make the directory exist",
        )
        .await;
        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "emptytype").as_str(), "--name", "ctx-run-empty"]),
                &caller,
            )
            .await;
        assert!(
            !result.is_ok(),
            "a create bucket with no .kai scripts must refuse: {}",
            result.message()
        );
        assert!(
            result.message().contains("/config/rc/emptytype/create"),
            "the refusal must name the expected bucket path: {}",
            result.message()
        );
        assert!(
            d.kernel_db().lock().find_context_by_label("ctx-run-empty").unwrap().is_none(),
            "a refused create must not commit a context"
        );
    }

    /// Scripts run in lexical filename order regardless of creation order,
    /// with a same-prefix tie broken by name. Files are created in reverse
    /// so directory or insertion order cannot satisfy the assertion.
    #[tokio::test]
    async fn rc_scripts_run_in_lexical_order_with_name_tiebreak() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        for name in ["S10-b", "S10-a", "S00-z"] {
            install_rc_script_file(
                &d,
                &format!("/config/rc/test/create/{name}.kai"),
                &format!(
                    "kj block create --role system --kind text --content-type text/markdown --content 'order-{name}'"
                ),
            )
            .await;
        }
        let caller = console_caller(&d);
        let result = d
            .dispatch(&argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-order"]), &caller)
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        let new_id = lookup_context_id(&d, "ctx-order");

        let run = find_run_for_context(&d, new_id, "create").expect("run row");
        let scripts = {
            let db = d.kernel_db().lock();
            approval_ledger::rc_runs::list_run_scripts(db.conn_for_ledger(), &run.run_id).unwrap()
        };
        let paths: Vec<&str> = scripts.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/config/rc/test/create/S00-z.kai",
                "/config/rc/test/create/S10-a.kai",
                "/config/rc/test/create/S10-b.kai",
            ],
            "run rows must be in lexical order"
        );

        let authored: Vec<String> = block_contents_in(&d, new_id)
            .into_iter()
            .filter(|c| c.starts_with("order-"))
            .collect();
        assert_eq!(
            authored,
            ["order-S00-z", "order-S10-a", "order-S10-b"],
            "authored block order must follow script order"
        );
    }

    #[tokio::test]
    async fn rc_compat_mixed_prefix_plan_matches_run_order() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let names = ["S01-x", "1-x", "S10-alpha", "10-beta", "100-middle", "S20-last"];
        for name in names.iter().rev() {
            install_rc_script_file(&d, &format!("/config/rc/mixed/create/{name}.kai"),
                &format!("kj block create --role system --kind text --content-type text/markdown --content 'slot-{name}'")).await;
        }
        let caller = console_caller(&d);
        let plan = d.dispatch(&argv(&["rc", "plan", "mixed", "create", "--dir"]), &caller).await;
        let crate::kj::KjResult::Ok { data: Some(data), .. } = plan else { panic!("{}", plan.message()) };
        let planned: Vec<_> = data["verbs"][0]["scripts"].as_array().unwrap().iter()
            .map(|s| s["path"].as_str().unwrap()).collect();
        let created = d.dispatch(&argv(&["context", "create", rc_performer(&d, "mixed").as_str(), "--name", "mixed-ctx"]), &caller).await;
        assert!(created.is_ok(), "{}", created.message());
        let id = lookup_context_id(&d, "mixed-ctx");
        let authored: Vec<_> = block_contents_in(&d, id).into_iter().filter(|v| v.starts_with("slot-")).collect();
        assert_eq!(authored, names.map(|name| format!("slot-{name}")));
        let run = find_run_for_context(&d, id, "create").unwrap();
        let db = d.kernel_db().lock();
        let rows = approval_ledger::rc_runs::list_run_scripts(db.conn_for_ledger(), &run.run_id).unwrap();
        assert_eq!(planned, rows.iter().map(|r| r.path.as_str()).collect::<Vec<_>>());
    }

    /// Discovery and admin parsing accept one to three digits with an
    /// optional uppercase `S`, lowercase names, and only
    /// `kai` or `md`. Both pieces must accept the same path shapes so `kj rc`
    /// still names what discovery runs.
    #[test]
    fn rc_compat_legacy_filename_grammar() {
        for name in ["S0-noop.kai", "S00-stance.kai", "S100-many.kai", "S05-also_ok.kai", "00-foo.kai"] {
            assert!(crate::rc::is_rc_script_filename(name), "{name}");
            let path = format!("/config/rc/console/create/{name}");
            let parts = crate::rc::parse_rc_path(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
            assert_eq!(parts.extension, "kai");
        }
        assert!(!crate::rc::is_rc_script_filename("S00-stance.md"));
        for name in [
            "S-foo.kai",
            "S1234-foo.kai",
            "s00-foo.kai",
            "S00-Foo.kai",
            "S00-.kai",
            "S00-foo.txt",
            "create/S00-foo.kai",
            "1234-foo.kai",
        ] {
            assert!(!crate::rc::is_rc_script_filename(name), "{name} must not be executable");
        }
        for path in [
            "/config/rc/console/create/S0-noop.md",
            "/config/rc/console/create/S100-many.kai",
            "/config/rc/console/submit/S05-note.md",
        ] {
            let parts = crate::rc::parse_rc_path(path).unwrap_or_else(|e| panic!("{path}: {e}"));
            assert_eq!(parts.extension, if path.ends_with(".md") { "md" } else { "kai" });
        }
        for path in [
            "/config/rc/Console/create/S00-foo.kai",
            "/config/rc/console/spawn/S00-foo.kai",
            "/config/rc/console/create/S00-Foo.kai",
            "/config/rc/console/create/00-Foo.kai",
        ] {
            assert!(crate::rc::parse_rc_path(path).is_err(), "{path} must be rejected");
        }
    }

    /// The `create` preflight counts any file or symlink ending in `.kai` as a
    /// candidate, even an invalid name or dangling link that discovery will
    /// later fail loudly; companion data, `.keep` markers, and absent
    /// directories do not count as candidates.
    #[tokio::test]
    async fn rc_compat_create_preflight_counts_kai_entries_only() {
        use crate::vfs::VfsOps;
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        assert!(!crate::rc::create_bucket_has_candidates(&d, "compat-candidates").await.unwrap());
        install_rc_script_file(&d, "/config/rc/compat-candidates/create/README.md", "data").await;
        install_rc_script_file(&d, "/config/rc/compat-candidates/create/S00-data.md", "data").await;
        install_rc_script_file(&d, "/config/rc/compat-candidates/create/S00-off.kai.keep", "").await;
        assert!(
            !crate::rc::create_bucket_has_candidates(&d, "compat-candidates").await.unwrap(),
            "data and .keep entries alone are not candidates"
        );
        d.kernel()
            .vfs()
            .symlink(
                std::path::Path::new("/config/rc/compat-candidates/create/S00-dangling.kai"),
                std::path::Path::new("../../lib/create/missing.kai"),
            )
            .await
            .expect("create dangling rc symlink");
        assert!(
            crate::rc::create_bucket_has_candidates(&d, "compat-candidates").await.unwrap(),
            "a dangling .kai link is a candidate so discovery reports it"
        );
        install_rc_script_file(&d, "/config/rc/compat-candidates/create/S10-real.kai", "true").await;
        assert!(crate::rc::create_bucket_has_candidates(&d, "compat-candidates").await.unwrap());
    }

    /// Legacy discovery stays lexical for mixed-width `S` sort keys: adding a
    /// shorter or longer key does not renumber the ones around it. In lexical
    /// order `S1-one` sits between `S00-first` and `S10-ten`, and `S100-hundred`
    /// sorts before `S20-last`; numeric sorting would move both.
    #[tokio::test]
    async fn rc_compat_discovery_keeps_legacy_lexical_order_for_mixed_width_sort_keys() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        for name in ["S20-last", "S100-hundred", "S10-ten", "S1-one", "S00-first"] {
            install_rc_script_file(
                &d,
                &format!("/config/rc/compat-order/create/{name}.kai"),
                &format!(
                    "kj block create --role system --kind text --content-type text/markdown --content 'order-{name}'"
                ),
            )
            .await;
        }
        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "compat-order").as_str(), "--name", "compat-order-ctx"]),
                &caller,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        let new_id = lookup_context_id(&d, "compat-order-ctx");

        let authored: Vec<String> = block_contents_in(&d, new_id)
            .into_iter()
            .filter(|c| c.starts_with("order-"))
            .collect();
        assert_eq!(
            authored,
            [
                "order-S00-first",
                "order-S1-one",
                "order-S10-ten",
                "order-S100-hundred",
                "order-S20-last",
            ],
            "legacy lexical order must not change for mixed-width S keys"
        );
        let run = find_run_for_context(&d, new_id, "create").expect("run row");
        assert_eq!(run.script_count, Some(5));
        let scripts = {
            let db = d.kernel_db().lock();
            approval_ledger::rc_runs::list_run_scripts(db.conn_for_ledger(), &run.run_id).unwrap()
        };
        assert_eq!(
            scripts.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
            [
                "/config/rc/compat-order/create/S00-first.kai",
                "/config/rc/compat-order/create/S1-one.kai",
                "/config/rc/compat-order/create/S10-ten.kai",
                "/config/rc/compat-order/create/S100-hundred.kai",
                "/config/rc/compat-order/create/S20-last.kai",
            ],
            "run rows must follow the same legacy lexical order"
        );
    }

    /// Legacy discovery keeps treating different `S` padding and repeated
    /// names at different sort keys as distinct executable entries. The
    /// filenames are the identity; these four steps run in lexical order.
    #[tokio::test]
    async fn rc_compat_discovery_accepts_padded_keys_and_repeated_names() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        for (file, marker) in [
            ("S20-repeat.kai", "repeat-twenty"),
            ("S00-stance.kai", "pad-two"),
            ("S0-stance.kai", "pad-one"),
            ("S10-repeat.kai", "repeat-ten"),
        ] {
            install_rc_script_file(
                &d,
                &format!("/config/rc/compat-repeat/create/{file}"),
                &format!(
                    "kj block create --role system --kind text --content-type text/markdown --content '{marker}'"
                ),
            )
            .await;
        }
        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "compat-repeat").as_str(), "--name", "compat-repeat-ctx"]),
                &caller,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        let new_id = lookup_context_id(&d, "compat-repeat-ctx");
        let authored: Vec<String> = block_contents_in(&d, new_id)
            .into_iter()
            .filter(|c| ["pad-one", "pad-two", "repeat-ten", "repeat-twenty"].contains(&c.as_str()))
            .collect();
        assert_eq!(
            authored,
            ["pad-one", "pad-two", "repeat-ten", "repeat-twenty"],
            "S padding and repeated names remain distinct steps in lexical order"
        );
        let run = find_run_for_context(&d, new_id, "create").expect("run row");
        assert_eq!(run.script_count, Some(4));
    }

    /// Init.d composition orders by the entry name, not the link target's
    /// name: a `S05-*.kai` link to `lib/create/S99-shared.kai` runs in the
    /// S05 slot and records the link path. Companion `.md` data and a
    /// `.kai.keep` marker beside a script are discovery-inert.
    #[tokio::test]
    async fn rc_compat_discovery_uses_entry_name_for_links_and_ignores_keep_and_data() {
        use crate::vfs::VfsOps;
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        install_rc_script_file(
            &d,
            "/config/rc/lib/create/S99-shared.kai",
            "kj block create --role system --kind text --content-type text/markdown --content 'marker-linked'",
        ).await;
        let vfs = d.kernel().vfs();
        vfs.symlink(
            std::path::Path::new("/config/rc/compat-links/create/S05-linked.kai"),
            std::path::Path::new("../../lib/create/S99-shared.kai"),
        ).await.expect("create rc symlink");
        install_rc_script_file(
            &d,
            "/config/rc/compat-links/create/S10-local.kai",
            "kj block create --role system --kind text --content-type text/markdown --content 'marker-local'",
        ).await;
        install_rc_script_file(&d, "/config/rc/compat-links/create/S10-local.kai.keep", "").await;
        install_rc_script_file(&d, "/config/rc/compat-links/create/S10-local.md", "companion data").await;

        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "compat-links").as_str(), "--name", "compat-links-ctx"]),
                &caller,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        let new_id = lookup_context_id(&d, "compat-links-ctx");
        let authored: Vec<String> = block_contents_in(&d, new_id)
            .into_iter()
            .filter(|c| c.starts_with("marker-"))
            .collect();
        assert_eq!(
            authored,
            ["marker-linked", "marker-local"],
            "link entry name orders the shared body, and data/.keep files do not execute"
        );
        let run = find_run_for_context(&d, new_id, "create").expect("run row");
        assert_eq!(run.script_count, Some(2), ".md and .keep entries are not scripts");
        let scripts = {
            let db = d.kernel_db().lock();
            approval_ledger::rc_runs::list_run_scripts(db.conn_for_ledger(), &run.run_id).unwrap()
        };
        assert_eq!(
            scripts.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
            [
                "/config/rc/compat-links/create/S05-linked.kai",
                "/config/rc/compat-links/create/S10-local.kai",
            ],
            "the link path is the recorded source identity"
        );
    }

    /// A local override at a shipped slot keeps that slot's order and runs
    /// once. Replacing the composed link with a regular file and placing a
    /// `.keep` marker beside it is discovery-inert: the same-sort-key sibling
    /// still runs after it, and the shipped body does not also run.
    #[tokio::test]
    async fn rc_compat_local_override_keeps_its_slot_and_runs_once() {
        use crate::vfs::VfsOps;
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        install_rc_script_file(
            &d,
            "/config/rc/lib/create/S10-shared.kai",
            "kj block create --role system --kind text --content-type text/markdown --content 'override-shipped'",
        ).await;
        let vfs = d.kernel().vfs();
        let override_path = "/config/rc/compat-override/create/S10-binding.kai";
        vfs.symlink(
            std::path::Path::new(override_path),
            std::path::Path::new("../../lib/create/S10-shared.kai"),
        ).await.expect("create rc symlink");
        vfs.unlink(std::path::Path::new(override_path)).await.expect("unlink composed link");
        install_rc_script_file(
            &d,
            override_path,
            "kj block create --role system --kind text --content-type text/markdown --content 'override-local'",
        ).await;
        install_rc_script_file(&d, &format!("{override_path}.keep"), "").await;
        install_rc_script_file(
            &d,
            "/config/rc/compat-override/create/S00-first.kai",
            "kj block create --role system --kind text --content-type text/markdown --content 'override-first'",
        ).await;
        install_rc_script_file(
            &d,
            "/config/rc/compat-override/create/S10-zeta.kai",
            "kj block create --role system --kind text --content-type text/markdown --content 'override-after'",
        ).await;

        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "compat-override").as_str(), "--name", "compat-override-ctx"]),
                &caller,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        let new_id = lookup_context_id(&d, "compat-override-ctx");
        let authored: Vec<String> = block_contents_in(&d, new_id)
            .into_iter()
            .filter(|c| c.starts_with("override-"))
            .collect();
        assert_eq!(
            authored,
            ["override-first", "override-local", "override-after"],
            "local override keeps its slot, replaces the shipped body, and runs once"
        );
        let run = find_run_for_context(&d, new_id, "create").expect("run row");
        assert_eq!(run.script_count, Some(3), "the kept override is one script");
        let scripts = {
            let db = d.kernel_db().lock();
            approval_ledger::rc_runs::list_run_scripts(db.conn_for_ledger(), &run.run_id).unwrap()
        };
        assert_eq!(
            scripts.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
            [
                "/config/rc/compat-override/create/S00-first.kai",
                "/config/rc/compat-override/create/S10-binding.kai",
                "/config/rc/compat-override/create/S10-zeta.kai",
            ],
            "the override keeps the S10-binding slot before its S10-zeta sibling"
        );
    }

    /// One-digit and zero-padded versions of the same sort key and name remain
    /// distinct legacy entries and both run, in lexical filename order.
    #[tokio::test]
    async fn rc_compat_discovery_s1_and_s01_coexist_as_distinct_steps() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        for (file, marker) in [("S1-x.kai", "pad-1"), ("S01-x.kai", "pad-01")] {
            install_rc_script_file(
                &d,
                &format!("/config/rc/compat-pad/create/{file}"),
                &format!(
                    "kj block create --role system --kind text --content-type text/markdown --content '{marker}'"
                ),
            )
            .await;
        }
        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "compat-pad").as_str(), "--name", "compat-pad-ctx"]),
                &caller,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        let new_id = lookup_context_id(&d, "compat-pad-ctx");
        let authored: Vec<String> = block_contents_in(&d, new_id)
            .into_iter()
            .filter(|c| c == "pad-1" || c == "pad-01")
            .collect();
        assert_eq!(authored, ["pad-01", "pad-1"], "S1-x and S01-x coexist in lexical order");
        let run = find_run_for_context(&d, new_id, "create").expect("run row");
        assert_eq!(run.script_count, Some(2));
    }

    /// Two names for the same step fail discovery before any earlier script runs.
    #[tokio::test]
    async fn rc_compat_rejects_duplicate_aliases_before_earlier_scripts_run() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(
            &d,
            "/config/rc/compat-invalid/create/S00-valid.kai",
            "kj block create --role system --kind text --content-type text/markdown --content 'must-not-run'",
        ).await;
        install_rc_script_file(
            &d,
            "/config/rc/compat-invalid/create/S01-x.kai",
            "kj block create --role system --kind text --content-type text/markdown --content 'also-must-not-run'",
        ).await;
        install_rc_script_file(
            &d,
            "/config/rc/compat-invalid/create/01-x.kai",
            "kj block create --role system --kind text --content-type text/markdown --content 'bare-must-not-run'",
        ).await;
        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "compat-invalid").as_str(), "--name", "compat-invalid-ctx"]),
                &caller,
            )
            .await;
        assert!(!result.is_ok(), "discovery must fail loudly: {}", result.message());
        let new_id = lookup_context_id(&d, "compat-invalid-ctx");
        let contents = block_contents_in(&d, new_id);
        assert!(
            !contents.iter().any(|c| c.contains("must-not-run")),
            "no script may run when discovery rejects an entry: {contents:?}"
        );
        let run = find_run_for_context(&d, new_id, "create").expect("run row");
        assert_eq!(run.outcome, Some(RcOutcome::Failed));
    }

    /// The opt-in console stance example runs as a drop-in `S00-stance` pair in
    /// a synthetic rc directory, loading its companion Markdown into a system
    /// instruction, while remaining outside the installed seed tree.
    #[tokio::test]
    async fn rc_compat_console_example_loads_its_stance_fixture() {
        let example_kai = include_str!("../../../../contrib/rc-examples/console/create/S00-stance.kai");
        let example_md = include_str!("../../../../contrib/rc-examples/console/create/S00-stance.md");
        assert!(!example_md.trim().is_empty());
        assert!(example_md.is_ascii(), "the stance example is plain ASCII");
        assert!(
            crate::seed_scripts::seed_body("/config/rc/console/create/S00-stance.md").is_none(),
            "the example must stay outside the installed seed tree"
        );

        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/compat-console/create/S00-stance.kai", example_kai).await;
        install_rc_script_file(&d, "/config/rc/compat-console/create/S00-stance.md", example_md).await;
        let caller = console_caller(&d);
        let result = d
            .dispatch(
                &argv(&["context", "create", rc_performer(&d, "compat-console").as_str(), "--name", "compat-console-ctx"]),
                &caller,
            )
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        let new_id = lookup_context_id(&d, "compat-console-ctx");
        let blocks = d.block_store().block_snapshots(new_id).unwrap();
        let stances: Vec<_> = blocks
            .iter()
            .filter(|b| b.role == Role::System && b.kind == BlockKind::Text && b.content_type == ContentType::Markdown)
            .collect();
        assert_eq!(stances.len(), 1, "{:?}", block_contents_in(&d, new_id));
        assert_eq!(stances[0].content.trim(), example_md.trim());
        let run = find_run_for_context(&d, new_id, "create").expect("run row");
        assert_eq!(run.outcome, Some(RcOutcome::Ok));
    }

    /// Source identity is the link path: an init.d-style symlink is recorded,
    /// and named in failure blocks, by the path the rc directory lists, not by
    /// the file it resolves to.
    #[tokio::test]
    async fn rc_symlinked_script_identity_is_the_link_path() {
        use crate::vfs::VfsOps;
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        install_rc_script_file(&d, "/config/rc/lib/create/S00-shared.kai", "exit 3").await;
        d.kernel()
            .vfs()
            .symlink(
                std::path::Path::new("/config/rc/test/create/S00-stance.kai"),
                std::path::Path::new("../../lib/create/S00-shared.kai"),
            )
            .await
            .expect("create rc symlink");

        let caller = console_caller(&d);
        let result = d
            .dispatch(&argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "ctx-link-id"]), &caller)
            .await;
        assert!(result.is_ok(), "create failed: {}", result.message());
        let new_id = lookup_context_id(&d, "ctx-link-id");

        let link = "/config/rc/test/create/S00-stance.kai";
        let run = find_run_for_context(&d, new_id, "create").expect("run row");
        let scripts = {
            let db = d.kernel_db().lock();
            approval_ledger::rc_runs::list_run_scripts(db.conn_for_ledger(), &run.run_id).unwrap()
        };
        assert_eq!(scripts.len(), 1, "{scripts:?}");
        assert_eq!(scripts[0].path, link, "run row must record the link path");
        assert_eq!(scripts[0].exit_code, Some(3));

        let errors: Vec<String> = d
            .block_store()
            .block_snapshots(new_id)
            .expect("read blocks")
            .into_iter()
            .filter(|b| b.kind == kaijutsu_types::BlockKind::Error)
            .map(|b| b.content)
            .collect();
        let display_link = link.strip_prefix("/config/rc/").unwrap_or(link);
        assert!(
            errors.iter().any(|c| c.contains(display_link)),
            "Error block must name the link path: {errors:?}"
        );
        assert!(
            errors.iter().all(|c| !c.contains("S00-shared.kai")),
            "Error block must not name the resolved target: {errors:?}"
        );
    }

    /// Verbs whose only caller is the beat scheduler in `kaijutsu-server`
    /// (`BeatScheduler::fire_tick` / `fire_rotate`); the kernel crate cannot
    /// reach it. Its tests live in `kaijutsu-server/src/beat.rs`.
    const SERVER_FIRED_VERBS: &[&str] = &[VERB_TICK, VERB_ROTATE];

    fn run_rows_for_verb(d: &KjDispatcher, verb: &str) -> Vec<approval_ledger::types::RcRunRow> {
        let db = d.kernel_db().lock();
        approval_ledger::rc_runs::list_runs(db.conn_for_ledger())
            .unwrap()
            .into_iter()
            .filter(|r| r.verb == verb)
            .collect()
    }

    /// Fire one verb through the caller users reach, with a marker script
    /// installed. Returns the dispatcher and the context the run belongs to.
    async fn fire_verb_through_its_caller(verb: &str) -> (std::sync::Arc<KjDispatcher>, ContextId) {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        install_rc_script_file(&d, &format!("/config/rc/test/{verb}/S00-noop.kai"), "true").await;
        let principal = PrincipalId::new();
        let ctx = match verb {
            VERB_CREATE => {
                let r = d
                    .dispatch(
                        &argv(&["context", "create", rc_performer(&d, "test").as_str(), "--name", "wired-create"]),
                        &console_caller(&d),
                    )
                    .await;
                assert!(r.is_ok(), "create failed: {}", r.message());
                lookup_context_id(&d, "wired-create")
            }
            VERB_FORK => {
                // Fork runs the child's `fork` scripts; the parent's type is
                // irrelevant, so build it without a create lifecycle.
                let parent = register_context(&d, Some("wired-parent"), None, principal);
                perform_with_rc_dir(&d, parent, "test");
                d.block_store()
                    .create_document(parent, crate::DocKind::Conversation, None)
                    .unwrap();
                let caller = KjCaller { privileged: true, ..caller_with_context(parent) };
                let r = d.dispatch(&argv(&["fork", "--name", "wired-child"]), &caller).await;
                assert!(r.is_ok(), "fork failed: {}", r.message());
                lookup_context_id(&d, "wired-child")
            }
            VERB_ATTACH => {
                let target = register_context(&d, Some("wired-attach"), None, principal);
                perform_with_rc_dir(&d, target, "test");
                let r = d.dispatch(&argv(&["attach", "wired-attach"]), &console_caller(&d)).await;
                assert!(matches!(r, crate::KjResult::Switch(..)), "attach failed: {}", r.message());
                target
            }
            VERB_DRIFT => {
                let src = register_context(&d, Some("wired-src"), None, principal);
                let dst = register_context(&d, Some("wired-dst"), None, principal);
                perform_with_rc_dir(&d, dst, "test");
                d.block_store()
                    .create_document(dst, crate::DocKind::Conversation, None)
                    .unwrap();
                let caller = performer_caller(&d, src);
                let r = d
                    .dispatch(&argv(&["drift", "push", "--stage", "wired-dst", "hello"]), &caller)
                    .await;
                assert!(r.is_ok(), "push failed: {}", r.message());
                let r = d.dispatch(&argv(&["drift", "flush"]), &caller).await;
                assert!(r.is_ok(), "flush failed: {}", r.message());
                dst
            }
            VERB_SUBMIT => {
                let ctx = register_context(&d, Some("wired-submit"), None, principal);
                d.block_store()
                    .create_document(ctx, crate::DocKind::Conversation, None)
                    .unwrap();
                d.block_store().edit_draft(ctx, principal, 0, "hello", 0).unwrap();
                // A submit with no performer is refused before it commits,
                // so the context gets a performer and a reviewer.
                {
                    let db = d.kernel_db().lock();
                    let (performer, reviewer) = (PrincipalId::new(), PrincipalId::new());
                    for (id, name) in [(performer, "performer"), (reviewer, "reviewer")] {
                        db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
                            principal_id: id, name: name.into(), created_at: 0, retired_at: None,
                            handoff_ctx: None, root_ctx: None, root: false,
                        }).unwrap();
                    }
                    db.assign_test_review(ctx, Some(performer), Some(reviewer)).unwrap();
                }
                perform_with_rc_dir(&d, ctx, "test");
                // No provider is configured, so startup fails after the
                // lifecycle; only the run row is under test. The submit
                // replies on commit, so the failure is awaited here.
                let mut failed = d.kernel().turn_flows().subscribe("turn.failed");
                let _ = crate::runtime::prompt::submit(
                    d.kernel(),
                    ctx,
                    principal,
                    kaijutsu_types::SessionId::new(),
                    crate::runtime::prompt::PromptSource::Draft { edge: None },
                )
                .await;
                tokio::time::timeout(std::time::Duration::from_secs(5), failed.recv())
                    .await.expect("the submitted turn reports its failed startup");
                ctx
            }
            VERB_ARCHIVE => {
                let ctx = crate::kj::test_helpers::register_rooted_context(&d, Some("wired-archive"), principal);
                perform_with_rc_dir(&d, ctx, "test");
                d.block_store()
                    .create_document(ctx, crate::DocKind::Conversation, None)
                    .unwrap();
                let caller = root_archiver(&d);
                let r = d.dispatch(&argv(&["context", "archive", "wired-archive"]), &caller).await;
                assert!(r.is_ok(), "archive failed: {}", r.message());
                ctx
            }
            VERB_DONE => {
                // An autonomous turn that cannot start (no reviewer) ends as
                // failed, and its end fires `done`; only the run row is under test.
                let ctx = crate::kj::test_helpers::register_context_with_model(&d, Some("wired-done"), None, principal, &["model"]);
                perform_with_rc_dir(&d, ctx, "test");
                d.block_store().create_document(ctx, crate::DocKind::Conversation, None).unwrap();
                d.block_store().insert_block_as(ctx, None, None, Role::User, BlockKind::Text, "go".to_string(),
                    Status::Done, ContentType::Plain, Some(principal)).unwrap();
                let caller = KjCaller { privileged: true, ..caller_with_context(ctx) };
                let r = d.dispatch(&argv(&["drive"]), &caller).await;
                assert!(r.is_ok(), "drive failed: {}", r.message());
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while !run_rows_for_verb(&d, VERB_DONE).iter().any(|row| row.finished_at.is_some()) {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                }).await.expect("the failed turn runs the done verb");
                ctx
            }
            other => panic!(
                "RC_VERBS gained '{other}': add its real caller here, or list it in \
                 SERVER_FIRED_VERBS and cover it in kaijutsu-server beat tests"
            ),
        };
        (d, ctx)
    }

    /// Every canonical verb has a caller that reaches `rc::run` and leaves a
    /// run row. Deleting a caller (or renaming its verb string) fails here.
    #[tokio::test]
    async fn every_kernel_fired_verb_is_wired_through_its_caller() {
        for verb in RC_VERBS.iter().filter(|v| !SERVER_FIRED_VERBS.contains(v)) {
            let (d, ctx) = fire_verb_through_its_caller(verb).await;
            let rows = run_rows_for_verb(&d, verb);
            assert_eq!(rows.len(), 1, "verb '{verb}' must leave exactly one run row: {rows:?}");
            assert_eq!(rows[0].context_id, ctx.as_bytes().to_vec(), "verb '{verb}' ran on the wrong context");
            assert!(rows[0].finished_at.is_some(), "verb '{verb}' run must finish: {:?}", rows[0]);
            let db = d.kernel_db().lock();
            let scripts =
                approval_ledger::rc_runs::list_run_scripts(db.conn_for_ledger(), &rows[0].run_id).unwrap();
            assert_eq!(scripts.len(), 1, "verb '{verb}' must run its marker script: {scripts:?}");
            drop(db);
            d.kernel().shutdown_runtime_worker().await.unwrap();
        }
        for verb in SERVER_FIRED_VERBS {
            assert!(RC_VERBS.contains(verb), "SERVER_FIRED_VERBS names a non-canonical verb '{verb}'");
        }
    }

    // ── submit verb (docs/writing.md, "The submit verb") ─────────────────

    #[test]
    fn submit_info_vars_sets_all_names_with_optional_facts() {
        let ctx = ContextId::new();
        let principal = PrincipalId::new();
        let input_block = BlockId::new(ctx, principal, 2);
        let edge_block = BlockId::new(ctx, principal, 1);
        let log_tail = BlockId::new(ctx, principal, 0);
        let info = SubmitInfo {
            input_block,
            edge_block: Some(edge_block),
            edge_shown: Some(42),
            log_tail: Some(log_tail),
            turn_live: true,
        };

        let vars = info.vars();
        assert_eq!(vars.len(), 5, "every name is always set: {vars:?}");
        assert_eq!(vars["KJ_INPUT_BLOCK"], input_block.to_key());
        assert_eq!(vars["KJ_EDGE_BLOCK"], edge_block.to_key());
        assert_eq!(vars["KJ_EDGE_SHOWN"], "42");
        assert_eq!(vars["KJ_LOG_TAIL"], log_tail.to_key());
        assert_eq!(vars["KJ_TURN_LIVE"], "true");
    }

    #[test]
    fn submit_info_vars_sets_all_names_without_optional_facts() {
        let ctx = ContextId::new();
        let principal = PrincipalId::new();
        let input_block = BlockId::new(ctx, principal, 0);
        let info = SubmitInfo {
            input_block,
            edge_block: None,
            edge_shown: None,
            log_tail: None,
            turn_live: false,
        };

        let vars = info.vars();
        assert_eq!(vars.len(), 5, "every name is always set: {vars:?}");
        assert_eq!(vars["KJ_INPUT_BLOCK"], input_block.to_key());
        assert_eq!(vars["KJ_EDGE_BLOCK"], "", "empty, not absent, when unset");
        assert_eq!(vars["KJ_EDGE_SHOWN"], "");
        assert_eq!(vars["KJ_LOG_TAIL"], "");
        assert_eq!(vars["KJ_TURN_LIVE"], "false");
    }

    fn ended(reason: crate::flows::TurnStopReason, origin: crate::flows::TurnOrigin) -> crate::flows::TurnFlow {
        crate::flows::TurnFlow::Completed {
            turn_id: kaijutsu_types::TurnId::new(), context_id: ContextId::new(), principal_id: PrincipalId::new(),
            output_block_id: None, reason, origin,
        }
    }

    /// The `done` verb hears how an autonomous turn ended: the model's own
    /// report when it called `done`, else the way the turn stopped.
    #[test]
    fn done_info_names_how_an_autonomous_turn_ended() {
        use crate::flows::{TurnFlow, TurnOrigin::Autonomous, TurnStopReason};
        let report = DoneReport { status: "blocked".into(), feedback: "needs the API key".into() };
        let info = DoneInfo::from_ending(&ended(TurnStopReason::EndTurn, Autonomous), Autonomous, Some(report), false).expect("fires");
        let vars = info.vars();
        assert_eq!(vars["KJ_DONE_STATUS"], "blocked");
        assert_eq!(vars["KJ_DONE_FEEDBACK"], "needs the API key");
        assert_eq!(vars["KJ_OUTPUT_BLOCK"], "", "empty, not absent, when the turn left no output");
        assert_eq!(vars["KJ_TURN_ID"].len(), info.turn_id.to_string().len());

        for (reason, status) in [(TurnStopReason::EndTurn, "ended"), (TurnStopReason::MaxTokens, "max_tokens"),
            (TurnStopReason::MaxIterations, "max_iterations")] {
            let info = DoneInfo::from_ending(&ended(reason, Autonomous), Autonomous, None, false).expect("fires");
            assert_eq!(info.vars()["KJ_DONE_STATUS"], status);
            assert_eq!(info.vars()["KJ_DONE_FEEDBACK"], "");
        }

        let failed = TurnFlow::Failed {
            turn_id: kaijutsu_types::TurnId::new(), context_id: ContextId::new(), principal_id: PrincipalId::new(),
            error: "provider returned 500".into(), origin: Autonomous,
        };
        let info = DoneInfo::from_ending(&failed, Autonomous, None, false).expect("a failure is reported");
        assert_eq!(info.vars()["KJ_DONE_STATUS"], "failed");
        assert_eq!(info.vars()["KJ_DONE_FEEDBACK"], "provider returned 500");
    }

    /// A turn the provider refused reports `declined` and carries none of the
    /// provider's words, so the refusal text stays out of the supervisor's history.
    #[test]
    fn done_info_reports_a_refusal_without_the_providers_words() {
        use crate::flows::{TurnFlow, TurnOrigin::Autonomous};
        let failed = TurnFlow::Failed {
            turn_id: kaijutsu_types::TurnId::new(), context_id: ContextId::new(), principal_id: PrincipalId::new(),
            error: "LLM stream error: This content was flagged for possible risk.".into(), origin: Autonomous,
        };
        let info = DoneInfo::from_ending(&failed, Autonomous, None, true).expect("a refusal is reported");
        assert_eq!(info.vars()["KJ_DONE_STATUS"], "declined");
        assert_eq!(info.vars()["KJ_DONE_FEEDBACK"], "", "no provider text");
    }

    /// A cancelled turn, and a turn a person prompted, end quietly: whoever
    /// cancelled or prompted already knows.
    #[test]
    fn done_info_is_silent_for_a_cancel_and_for_an_interactive_turn() {
        use crate::flows::{TurnOrigin::{Autonomous, Interactive}, TurnStopReason};
        for immediate in [true, false] {
            assert!(DoneInfo::from_ending(&ended(TurnStopReason::Cancelled { immediate }, Autonomous), Autonomous, None, false).is_none());
        }
        assert!(DoneInfo::from_ending(&ended(TurnStopReason::EndTurn, Interactive), Interactive,
            Some(DoneReport { status: "done".into(), feedback: "x".into() }), false).is_none());
    }

    /// A actor under a supervisor, created from the shipped rc, whose mock model
    /// calls `done`. Returns the supervisor and the actor's label.
    async fn actor_that_calls_done(d: &std::sync::Arc<KjDispatcher>, status: &str) -> (ContextId, &'static str) {
        use crate::llm::StreamEvent;
        let stop = |reason: &str| StreamEvent::Done { stop_reason: Some(reason.into()), input_tokens: None, output_tokens: None, extra: None };
        actor_with_script(d, vec![vec![
            StreamEvent::ToolUse { id: "call_done".into(), name: "done".into(),
                input: serde_json::json!({"status": status, "feedback": "fixed the build"}), signature: None },
            stop("tool_use"),
        ]]).await
    }

    /// Like [`actor_that_calls_done`], with the actor's model replying as `script` says.
    async fn actor_with_script(d: &std::sync::Arc<KjDispatcher>, script: Vec<Vec<crate::llm::StreamEvent>>) -> (ContextId, &'static str) {
        use crate::llm::{MockClient, Provider};
        d.set_self_arc();
        attach_authority(d).await;
        d.kernel().broker().set_kj_dispatcher(d).await;
        let console = console_caller(d);
        let created = |label: &str, dir: &str| -> Vec<String> {
            ["context", "create", rc_performer(d, dir).as_str(), "--name", label].map(String::from).to_vec()
        };
        let r = d.dispatch(&created("mid", "actor"), &console).await;
        assert!(r.is_ok(), "create the senpai: {}", r.message());
        let mid = lookup_context_id(d, "mid");
        let actor_character = rc_performer(d, "actor");
        let principal = d.kernel_db().lock().get_character_by_name(&actor_character).unwrap().unwrap().principal_id;
        d.kernel_db().lock().seed_test_slots(principal, "mock", "mock-model", &["model"]).unwrap();
        let mut args = created("kh", "actor");
        args.extend(["--supervisor".to_string(), "mid".to_string()]);
        let r = d.dispatch(&args, &console).await;
        assert!(r.is_ok(), "create the kohai: {}", r.message());
        let mock = MockClient::new("").with_scripted_stream(script);
        d.kernel().llm().write().await.register("mock", std::sync::Arc::new(Provider::Mock(mock)));
        let _ = d.kernel().broker().register(std::sync::Arc::new(crate::mcp::servers::BuiltinTurnServer::new()),
            crate::mcp::InstancePolicy::for_kernel(d.kernel())).await;
        let kh = lookup_context_id(d, "kh");
        let r = d.dispatch(&["drive".to_string(), "kh".to_string(), "--prompt".to_string(), "fix the build".to_string()], &console).await;
        assert!(r.is_ok(), "drive the kohai: {}", r.message());
        let _ = kh;
        (mid, "kh")
    }

    async fn supervisor_hears(d: &KjDispatcher, mid: ContextId) -> Option<String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let heard = d.block_store().block_snapshots(mid).unwrap().into_iter()
                .find(|b| b.kind == kaijutsu_types::BlockKind::Drift && b.content.contains("actor 'kh' "));
            if let Some(block) = heard { return Some(block.content); }
            if std::time::Instant::now() > deadline { return None; }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// A actor that calls `done` tells its supervisor what it reported and wakes
    /// the supervisor when the supervisor is idle.
    #[test]
    fn a_actor_that_calls_done_tells_an_idle_supervisor_and_wakes_it() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            let mut requested = d.kernel().turn_flows().subscribe("turn.requested");
            let (mid, label) = actor_that_calls_done(&d, "done").await;
            let note = supervisor_hears(&d, mid).await.expect("the senpai's log never heard the kohai finish");
            assert!(note.starts_with("actor 'kh' finished."), "{note}");
            assert!(note.contains("fixed the build") && note.contains(&format!("kj drive '{label}'")), "{note}");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            let woken = loop {
                let mut woken = false;
                while let Some(event) = requested.try_recv() {
                    woken |= matches!(event.payload, crate::flows::TurnFlow::Requested { context_id, .. } if context_id == mid);
                }
                if woken || std::time::Instant::now() > deadline { break woken; }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            };
            assert!(woken, "an idle senpai is driven");
            d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    /// The heading says each ending in plain words, so a supervisor does not read
    /// a status token.
    #[test]
    fn a_actor_that_is_blocked_says_so_in_plain_words() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            let (mid, _) = actor_that_calls_done(&d, "blocked").await;
            let note = supervisor_hears(&d, mid).await;
            let note = note.expect("the senpai's log never heard the kohai");
            assert!(note.starts_with("actor 'kh' is blocked."), "{note}");
            d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    /// A actor whose request the provider refused tells its supervisor so, in
    /// plain words and without the provider's text, and does not invite a
    /// repeat of the same work.
    #[test]
    fn a_actor_the_provider_declined_tells_its_supervisor_without_the_providers_words() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            let refusal = crate::llm::StreamEvent::Error(crate::llm::StreamError::new(
                crate::llm::StreamErrorKind::Unknown("cyber_policy".into()), "This content was flagged for possible risk."));
            let (mid, _) = actor_with_script(&d, vec![vec![refusal]]).await;
            let note = supervisor_hears(&d, mid).await.expect("the senpai's log never heard the kohai");
            assert!(note.starts_with("actor 'kh' was declined by the provider."), "{note}");
            assert!(!note.contains("flagged") && !note.contains("cyber_policy"), "{note}");
            assert!(!note.contains("To keep it going"), "no invitation to repeat the work: {note}");
            d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    /// A busy supervisor still hears the actor, in its log, and is not given a
    /// second turn.
    #[test]
    fn a_actor_that_calls_done_leaves_a_busy_supervisor_its_turn() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            let mut requested = d.kernel().turn_flows().subscribe("turn.requested");
            // The supervisor is created inside the helper, so hold its turn open
            // from the first event that names it.
            let holder = {
                let d = d.clone();
                tokio::spawn(async move {
                    loop {
                        if let Ok(Some(row)) = d.kernel_db().lock().find_context_by_label("mid") {
                            return d.kernel().turns().begin(row.context_id);
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                })
            };
            let (mid, _) = actor_that_calls_done(&d, "done").await;
            let running = holder.await.unwrap();
            supervisor_hears(&d, mid).await.expect("the senpai's log never heard the kohai finish");
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            while let Some(event) = requested.try_recv() {
                assert!(!matches!(event.payload, crate::flows::TurnFlow::Requested { context_id, .. } if context_id == mid),
                    "a busy senpai was given a second turn");
            }
            assert_eq!(d.kernel().turns().active_count(mid), 1, "only the turn already running");
            drop(running);
            d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    #[test]
    fn done_is_a_canonical_wired_verb() {
        assert!(RC_VERBS.contains(&VERB_DONE));
        assert!(verb_is_wired("done"));
    }

    #[test]
    fn submit_is_a_canonical_wired_verb() {
        assert!(RC_VERBS.contains(&VERB_SUBMIT));
        assert!(verb_is_wired("submit"));
    }

    // ── Coder loadout (coder/create/S10-binding.kai) ──────────────────────

    /// The coder's loadout is pinned: the writable shell, the file, task, and
    /// turn tools, and the person's input facades. Those facades are not
    /// model tools; the client's `editInput` and submit RPCs check them, so
    /// an ACP client cannot deliver a prompt without them (`rpc.rs`,
    /// `check_facade(.., "edit_input")`).
    #[test]
    fn coder_loadout_is_the_shell_files_tasks_turn_and_input() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            attach_authority(&d).await;
            let caller = console_caller(&d);
            let args: Vec<String> = ["context", "create", rc_performer(&d, "coder").as_str(), "--name", "loadout"].map(String::from).to_vec();
            let r = d.dispatch(&args, &caller).await;
            assert!(r.is_ok(), "create failed: {}", r.message());
            let ctx = lookup_context_id(&d, "loadout");
            let binding = d.kernel().broker().binding(&ctx).await.expect("the coder rc binds the context");
            assert_eq!(binding.allowed_facades, ["shell", "edit_input", "submit_input", "commit_capture"], "facades");
            let instances: Vec<&str> = binding.allowed_instances.iter().map(|i| i.as_str()).collect();
            assert_eq!(instances, ["builtin.file", "builtin.tasks", "builtin.tool_search", "builtin.turn"], "instances");
            // The create script loads its starting set into the log.
            let loaded = crate::mcp::loaded::loaded_set(&d.block_store().block_snapshots(ctx).unwrap());
            let loaded: Vec<String> = loaded.iter().map(|(i, t)| format!("{}:{t}", i.as_str())).collect();
            assert_eq!(loaded, [
                "builtin.file:edit", "builtin.file:read", "builtin.shell:shell",
                "builtin.tool_search:tool_search", "builtin.turn:done",
            ], "loaded");
        });
    }

    /// The reviewer's loadout reads and checks inside the shell without
    /// editing or writing repository files: the shell and input facades,
    /// `builtin.file:read` only, the task, search and turn instances, and
    /// loaded read/shell/search/done tools.
    #[test]
    fn reviewer_loadout_is_read_only_shell_and_read_tool() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc_with_exec_capability().await);
            d.set_self_arc();
            attach_authority(&d).await;
            let caller = console_caller(&d);
            let args: Vec<String> = ["context", "create", rc_performer(&d, "reviewer").as_str(), "--name", "loadout"].map(String::from).to_vec();
            let r = d.dispatch(&args, &caller).await;
            assert!(r.is_ok(), "create failed: {}", r.message());
            let ctx = lookup_context_id(&d, "loadout");
            let binding = d.kernel().broker().binding(&ctx).await.expect("the reviewer rc binds the context");
            assert_eq!(binding.allowed_facades, ["shell", "edit_input", "submit_input", "commit_capture"], "facades");
            let instances: Vec<&str> = binding.allowed_instances.iter().map(|i| i.as_str()).collect();
            assert_eq!(instances, ["builtin.tasks", "builtin.tool_search", "builtin.turn"], "instances");
            let tools: Vec<String> = binding.allowed_tools.iter().map(|(i, t)| format!("{}:{t}", i.as_str())).collect();
            assert_eq!(tools, ["builtin.file:read"], "tools");
            assert_eq!(
                binding.authorities.iter().map(String::as_str).collect::<Vec<_>>(),
                ["drift", "drive", "exec", "fork"],
                "authorities"
            );
            let file = crate::mcp::InstanceId::new("builtin.file");
            assert!(binding.allows_tool(&file, "read"), "read is allowed");
            assert!(!binding.allows_tool(&file, "edit") && !binding.allows_tool(&file, "write"), "edit and write are denied");
            // The create script loads its starting set into the log.
            let loaded = crate::mcp::loaded::loaded_set(&d.block_store().block_snapshots(ctx).unwrap());
            let loaded: Vec<String> = loaded.iter().map(|(i, t)| format!("{}:{t}", i.as_str())).collect();
            assert_eq!(loaded, [
                "builtin.file:read", "builtin.shell:shell",
                "builtin.tool_search:tool_search", "builtin.turn:done",
            ], "loaded");
        });
    }

    #[test]
    fn council_chat_has_input_facades_and_its_own_stance() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            attach_authority(&d).await;
            let caller = console_caller(&d);
            let args: Vec<String> = ["context", "create", rc_performer(&d, "council").as_str(), "--name", "council-chat"].map(String::from).to_vec();
            let r = d.dispatch(&args, &caller).await;
            assert!(r.is_ok(), "create failed: {}", r.message());
            let ctx = lookup_context_id(&d, "council-chat");
            let binding = d.kernel().broker().binding(&ctx).await.expect("council rc binds input");
            assert_eq!(binding.allowed_facades, ["edit_input", "submit_input", "commit_capture"]);
            assert!(binding.allowed_instances.is_empty());
            assert!(binding.allowed_tools.is_empty());
            assert!(!binding.all_instances && !binding.all_facades);
            let blocks = d.block_store().block_snapshots(ctx).unwrap();
            let instructions: Vec<_> = blocks.iter().filter(|b| b.role == kaijutsu_types::Role::System && b.kind == kaijutsu_types::BlockKind::Text).collect();
            assert_eq!(instructions.len(), 1);
            let council_stance = crate::seed_scripts::seed_body("/config/rc/council/create/S00-stance.md")
                .expect("council stance seed");
            assert_eq!(instructions[0].content.trim(), council_stance.trim());
        });
    }

    /// A coder starts clean: no fleet or memory recall digest. That script
    /// read one person's notes from paths fixed in its source and put their
    /// index into every coder context (Amy, 2026-10-03: "want coder clean").
    #[test]
    fn coder_create_runs_no_recall_script() {
        let dir = tempfile::tempdir().unwrap();
        crate::seed_scripts::ensure_rc_seed_files(dir.path()).unwrap();
        for sub in ["actor/create", "coder/create", "reviewer/create"] {
            let create = dir.path().join(sub);
            let scripts: Vec<String> = std::fs::read_dir(&create).unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert!(!scripts.iter().any(|name| name.contains("recall")), "{sub}: {scripts:?}");
            for name in &scripts {
                let body = std::fs::read_to_string(create.join(name)).unwrap_or_default();
                assert!(!body.contains("memory recall"), "{sub}/{name} still writes a recall block");
            }
        }
    }

    // ── Working-directory orientation (lib/create/S35-orient.kai) ─────────

    /// First words of the orientation notification.
    const ORIENT_MARKER: &str = "Orientation of the working directory";
    /// First words of the notification a coder without a cwd gets instead.
    const NO_CWD_MARKER: &str = "This context has no working directory";
    /// First words of the notification a coder at `/` gets instead.
    const ROOT_CWD_MARKER: &str = "This context's working directory is /";
    /// The script's hard cap on its block, in characters.
    const ORIENT_CAP_CHARS: usize = 6000;

    /// Create a coder context whose cwd is `cwd` (or none) over the real seed
    /// tree with the host filesystem mounted read-only, and return its
    /// orientation or no-cwd notifications, the script's own rc blocks, and the cached
    /// system prompt sections.
    async fn coder_orientation(cwd: Option<&std::path::Path>) -> (Vec<kaijutsu_types::BlockSnapshot>, Vec<String>, Vec<String>) {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        d.kernel()
            .mount("/", crate::vfs::backends::LocalBackend::read_only("/"))
            .await;
        d.kernel().mount("/work", crate::vfs::backends::MemoryBackend::new()).await;
        let caller = console_caller(&d);
        let mut args = vec!["context".to_string(), "create".into(), rc_performer(&d, "coder"), "--name".into(), "orient".into()];
        if let Some(cwd) = cwd {
            args.push("--cwd".into());
            args.push(cwd.display().to_string());
        }
        let r = d.dispatch(&args, &caller).await;
        assert!(r.is_ok(), "create failed: {}", r.message());
        let ctx = lookup_context_id(&d, "orient");
        let blocks = d.block_store().block_snapshots(ctx).unwrap();
        let notes: Vec<_> = blocks
            .iter()
            .filter(|b| b.kind == BlockKind::Notification
                && [ORIENT_MARKER, NO_CWD_MARKER, ROOT_CWD_MARKER].iter().any(|m| b.content.starts_with(m)))
            .cloned()
            .collect();
        let sections = crate::extract_system_prompt_sections(&blocks);
        // Diagnostics: only this script's own trace or failure block.
        let own = blocks.into_iter().map(|b| b.content).filter(|c| c.contains("S35-orient")).collect();
        (notes, own, sections)
    }

    fn write_file(root: &std::path::Path, rel: &str, body: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    /// A small git checkout written by hand (no host `git`): HEAD on a
    /// branch, a loose ref, a reflog, a Cargo manifest, a Makefile, a README,
    /// and an ignored build directory.
    fn orientation_repo_fixture(root: &std::path::Path) {
        write_file(root, ".git/HEAD", "ref: refs/heads/main\n");
        write_file(root, ".git/refs/heads/main", "0123456789abcdef0123456789abcdef01234567\n");
        let zero = "0000000000000000000000000000000000000000";
        write_file(
            root,
            ".git/logs/HEAD",
            &format!(
                "{zero} 1111111111111111111111111111111111111111 A <a@b> 1700000000 +0000\tcommit (initial): start the parser\n\
                 1111111111111111111111111111111111111111 0123456789abcdef0123456789abcdef01234567 A <a@b> 1700000100 +0000\tcommit: parser handles nested brackets\n"
            ),
        );
        write_file(root, ".gitignore", "/target/\n");
        write_file(root, "target/debug/should-not-appear", "x");
        write_file(root, "Cargo.toml", "[package]\nname = \"widget\"\nversion = \"0.1.0\"\n");
        write_file(root, "Makefile", ".PHONY: test\nCC := cc\nall: build\nbuild:\n\tcargo build\ntest:\n\tcargo test\n");
        write_file(root, "src/main.rs", "fn main() {}\n");
        write_file(root, "src/parse/mod.rs", "\n");
        let mut readme = String::from("# Widget\n\n[![ci](https://example.invalid/badge.svg)](x)\n  <img src=\"logo.png\">\n---\n\nWidget parses bracket trees.\n");
        for i in 0..400 {
            readme.push_str(&format!("README line {i} {}\n", "z".repeat(300)));
        }
        write_file(root, "README.md", &readme);
        for i in 0..120 {
            write_file(root, &format!("data/case-{i:03}.txt"), "x");
        }
        for i in 0..90 {
            write_file(root, &format!("top-level-file-with-a-long-name-{i:03}.txt"), "x");
        }
    }

    #[test]
    fn coder_create_orients_a_git_checkout() {
        crate::spawn_kaish_thread("rc-test-thread", || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
                .block_on(coder_create_orients_a_git_checkout_body());
        })
        .unwrap()
        .join()
        .unwrap();
    }

    async fn coder_create_orients_a_git_checkout_body() {
        let dir = tempfile::tempdir().unwrap();
        orientation_repo_fixture(dir.path());
        let (notes, all, sections) = coder_orientation(Some(dir.path())).await;
        assert_eq!(notes.len(), 1, "expected one orientation notification, got: {all:#?}");
        let text = &notes[0].content;
        eprintln!("{text}");
        assert_eq!(notes[0].role, Role::System);
        let cwd = dir.path().display().to_string();
        for needle in [
            cwd.as_str(),
            "branch main",
            "01234567",
            "parser handles nested brackets",
            "src/",
            "Cargo.toml",
            "Makefile",
            "all build test",
            "Widget parses bracket trees.",
            "README line 0",
            "not task data",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
        }
        // The writable mounts, from the kernel's own table: a workspace
        // mount shows, the kernel's own trees do not.
        let writable = text.lines().find(|l| l.starts_with("writable:")).unwrap_or_else(|| panic!("no writable line in:\n{text}"));
        assert!(writable.contains("/work"), "{writable}");
        for kernel_tree in ["/config", "/v", "/dev", "/r ", "/run"] {
            assert!(!writable.contains(kernel_tree), "{kernel_tree} in {writable}");
        }
        // Newest reflog entry first.
        let newest = text.find("parser handles nested brackets").unwrap();
        let oldest = text.find("start the parser").unwrap();
        assert!(newest < oldest, "reflog must read newest first:\n{text}");
        for absent in ["should-not-appear", "target/", ".git/", "[![ci]", "<img", "\n  ---", "README line 399", "unavailable"] {
            assert!(!text.contains(absent), "unexpected {absent:?} in:\n{text}");
        }
        assert!(
            text.chars().count() <= ORIENT_CAP_CHARS + 80,
            "orientation is {} characters, over the cap:\n{text}",
            text.chars().count()
        );
        assert!(
            sections.iter().all(|s| !s.contains(ORIENT_MARKER)),
            "orientation leaked into the cached system prompt"
        );
    }

    #[test]
    fn coder_create_orients_a_bare_directory_silently() {
        crate::spawn_kaish_thread("rc-test-thread", || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
                .block_on(coder_create_orients_a_bare_directory_silently_body());
        })
        .unwrap()
        .join()
        .unwrap();
    }

    async fn coder_create_orients_a_bare_directory_silently_body() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "solve.py", "print(1)\n");
        write_file(dir.path(), "data/input.csv", "a,b\n");
        let (notes, all, _) = coder_orientation(Some(dir.path())).await;
        assert_eq!(notes.len(), 1, "expected one orientation notification, got: {all:#?}");
        let text = &notes[0].content;
        eprintln!("{text}");
        for needle in [dir.path().display().to_string().as_str(), "solve.py", "data/: input.csv"] {
            assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
        }
        for absent in ["Git", "git:", "README", "Build files", "unavailable", "none"] {
            assert!(!text.contains(absent), "empty section {absent:?} must be omitted:\n{text}");
        }
        assert!(text.chars().count() < 600, "a two-file directory needs a short block:\n{text}");
    }

    /// Without a context cwd the shell starts in the kernel's own working
    /// directory, which says nothing about the work. The model is told so,
    /// with the way to set one, instead of an orientation.
    #[test]
    fn coder_create_without_cwd_says_so() {
        crate::spawn_kaish_thread("rc-test-thread", || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
                .block_on(async {
                    let (notes, own, _) = coder_orientation(None).await;
                    assert_eq!(notes.len(), 1, "expected one notification, got: {own:#?}");
                    let text = &notes[0].content;
                    assert!(text.starts_with(NO_CWD_MARKER), "{text}");
                    assert!(
                        text.contains("`cd '<dir>'`")
                            && text.contains("From an operator context, `kj context set 'orient' --cwd '<dir>'`"),
                        "{text}"
                    );
                    assert_eq!(notes[0].role, kaijutsu_types::Role::System, "{text}");
                });
        })
        .unwrap()
        .join()
        .unwrap();
    }

    /// A coder created at `/` is accepted, and told that `/` is almost
    /// always a mistake and how to move, instead of an orientation of the
    /// filesystem root.
    #[test]
    fn coder_create_at_the_root_says_so() {
        crate::spawn_kaish_thread("rc-test-thread", || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
                .block_on(async {
                    let (notes, own, _) = coder_orientation(Some(std::path::Path::new("/"))).await;
                    assert_eq!(notes.len(), 1, "expected one notification, got: {own:#?}");
                    let text = &notes[0].content;
                    assert!(text.starts_with(ROOT_CWD_MARKER), "{text}");
                    assert!(
                        text.contains("almost always a mistake")
                            && text.contains("`cd '<dir>'`")
                            && text.contains("From an operator context, `kj context set 'orient' --cwd '<dir>'`"),
                        "{text}"
                    );
                    assert_eq!(notes[0].role, kaijutsu_types::Role::System, "{text}");
                });
        })
        .unwrap()
        .join()
        .unwrap();
    }

    /// Every section at its own limit adds up to more than the cap; the
    /// block is cut at the cap and says so. The branch resolves through
    /// packed-refs.
    #[test]
    fn coder_create_orientation_is_cut_at_its_cap() {
        crate::spawn_kaish_thread("rc-test-thread", || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
                .block_on(async {
                    let dir = tempfile::tempdir().unwrap();
                    orientation_repo_fixture(dir.path());
                    // The branch ref lives only in packed-refs here.
                    std::fs::remove_file(dir.path().join(".git/refs/heads/main")).unwrap();
                    write_file(
                        dir.path(),
                        ".git/packed-refs",
                        "# pack-refs with: peeled fully-peeled sorted\n\
                         89abcdef89abcdef89abcdef89abcdef89abcdef refs/heads/main-old\n\
                         0123456789abcdef0123456789abcdef01234567 refs/heads/main\n",
                    );
                    for d in 0..40 {
                        for f in 0..8 {
                            write_file(dir.path(), &format!("dir-{d:02}/child-{f}-ab.txt"), "x");
                        }
                    }
                    let (notes, own, _) = coder_orientation(Some(dir.path())).await;
                    assert_eq!(notes.len(), 1, "expected one orientation notification, got: {own:#?}");
                    let text = &notes[0].content;
                    assert!(text.contains("git: branch main at 01234567\n"), "packed ref unresolved:\n{text}");
                    assert!(text.contains("[orientation cut at 6000 chars]"), "uncut:\n{text}");
                    assert!(
                        text.chars().count() <= ORIENT_CAP_CHARS + 80,
                        "orientation is {} characters, over the cap",
                        text.chars().count()
                    );
                });
        })
        .unwrap()
        .join()
        .unwrap();
    }

    /// Register a connected `kaishd` provider for the bound-orientation
    /// fixtures. Dropping the returned receiver disconnects the provider while
    /// leaving its durable binding intact.
    async fn register_orientation_provider(
        d: &KjDispatcher,
        workspace_root: &str,
        profile: kaijutsu_types::kaishd::Profile,
    ) -> (
        crate::execution::Binding,
        tokio::sync::mpsc::Receiver<crate::execution::ProviderCommand>,
    ) {
        let fingerprint = "orientation-provider";
        let (info, jobs) = d
            .kernel()
            .execution()
            .register(
                s(fingerprint),
                kaijutsu_types::kaishd::Hello {
                    protocol_major: kaijutsu_types::PROTOCOL_MAJOR,
                    provider: s(fingerprint),
                    workspace: s("src"),
                    workspace_root: s(workspace_root),
                    generation: s("one"),
                    boot_id: [1u8; 16],
                    conn_seq: 1,
                    profile,
                    max_concurrent_ops: 4,
                    confinement_backend: s("none"),
                    label: None,
                },
            )
            .await
            .expect("register orientation provider");
        (info.binding, jobs)
    }

    /// Build a context already bound to `binding` at workspace-relative
    /// `rel_cwd` over the real `coder` create rc tree, and run its create
    /// lifecycle. This is the committed state of a bound worker: it has an
    /// execution binding and no kernel-local shell cwd.
    async fn bound_coder_create(
        d: &std::sync::Arc<KjDispatcher>,
        label: &str,
        binding: &crate::execution::Binding,
        rel_cwd: &str,
    ) -> ContextId {
        let ctx = register_context(d, Some(label), None, PrincipalId::new());
        perform_with_rc_dir(d, ctx, "coder");
        {
            let db = d.kernel_db().lock();
            db.insert_execution_binding(ctx, binding).unwrap();
            if !rel_cwd.is_empty() {
                db.set_execution_rel_cwd(ctx, rel_cwd).unwrap();
            }
        }
        let admission = admit(d, ctx);
        crate::rc::run(
            d,
            test_invocation("create", &admission),
            &caller_with_context(ctx),
        )
        .await
        .expect("bound coder create rc lifecycle");
        ctx
    }

    /// Whether `text` contains `word` as a standalone word, so `available`
    /// does not match `unavailable` or `availability`.
    fn contains_word(text: &str, word: &str) -> bool {
        text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|part| part == word)
    }

    /// The one bound-orientation notification naming `provider`.
    fn bound_orientation_note(
        blocks: &[kaijutsu_types::BlockSnapshot],
        provider: &str,
    ) -> kaijutsu_types::BlockSnapshot {
        let mut matching = blocks
            .iter()
            .filter(|b| b.kind == BlockKind::Notification && b.content.contains(provider))
            .cloned();
        let note = matching
            .next()
            .unwrap_or_else(|| panic!("no bound orientation notification for {provider}: {blocks:#?}"));
        assert!(
            matching.next().is_none(),
            "expected one bound orientation notification for {provider}: {blocks:#?}"
        );
        note
    }

    /// A checkout below the export root carries its own provider cwd, profile
    /// and availability. The notice names those facts, drops the obsolete
    /// three-probe claim, and never inspects the same-named kernel-local path.
    #[test]
    fn coder_create_bound_orients_a_checkout_below_the_export_root() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            let local = tempfile::tempdir().unwrap();
            write_file(local.path(), "export/checkout/local-decoy.txt", "x");
            write_file(local.path(), "export/checkout/AGENTS.md", "LOCAL DECOY RULES\n");
            d.kernel()
                .mount("/work", crate::vfs::backends::LocalBackend::new(local.path()))
                .await;
            let (binding, _jobs) =
                register_orientation_provider(&d, "/work/export", kaijutsu_types::kaishd::Profile::Exec).await;
            let ctx = bound_coder_create(&d, "bound-checkout", &binding, "checkout").await;
            let blocks = d.block_store().block_snapshots(ctx).unwrap();
            let note = bound_orientation_note(&blocks, &binding.provider);
            let text = &note.content;
            assert_eq!(note.role, Role::System);
            for needle in [
                binding.provider.as_str(),
                binding.workspace.as_str(),
                "profile exec",
                "/work/export/checkout",
                "kj context info",
            ] {
                assert!(text.contains(needle), "bound orientation missing {needle:?}:\n{text}");
            }
            assert!(
                contains_word(text, "available") && !contains_word(text, "unavailable"),
                "bound orientation did not report an available provider:\n{text}"
            );
            for obsolete in ["supports only", "only pwd", ".kaishd-sentinel", "git rev-parse HEAD"] {
                assert!(!text.contains(obsolete), "obsolete three-probe notice {obsolete:?} in:\n{text}");
            }
            for local_only in ["LOCAL DECOY RULES", "local-decoy.txt"] {
                assert!(!text.contains(local_only), "bound orientation read the local decoy {local_only:?}:\n{text}");
            }
            let sections = crate::extract_system_prompt_sections(&blocks);
            assert!(
                sections.iter().all(|s| !s.contains(binding.provider.as_str())),
                "bound orientation leaked into the cached system prompt: {sections:#?}"
            );
        });
    }

    /// A binding whose provider disconnected still orients by provider,
    /// workspace and workspace-relative cwd, says it is unavailable, and never
    /// falls back to the same-named kernel-local checkout.
    #[test]
    fn coder_create_bound_reports_a_disconnected_provider() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            let local = tempfile::tempdir().unwrap();
            write_file(local.path(), "export/checkout/local-decoy.txt", "x");
            d.kernel()
                .mount("/work", crate::vfs::backends::LocalBackend::new(local.path()))
                .await;
            let (binding, jobs) =
                register_orientation_provider(&d, "/work/export", kaijutsu_types::kaishd::Profile::Exec).await;
            drop(jobs);
            let ctx = bound_coder_create(&d, "bound-offline", &binding, "checkout").await;
            let blocks = d.block_store().block_snapshots(ctx).unwrap();
            let note = bound_orientation_note(&blocks, &binding.provider);
            let text = &note.content;
            assert_eq!(note.role, Role::System);
            for needle in [
                binding.provider.as_str(),
                binding.workspace.as_str(),
                "checkout",
                "kj context info",
            ] {
                assert!(text.contains(needle), "disconnected orientation missing {needle:?}:\n{text}");
            }
            assert!(
                contains_word(text, "unavailable") && !contains_word(text, "available"),
                "disconnected orientation did not report an unavailable provider:\n{text}"
            );
            for obsolete in ["supports only", "only pwd", ".kaishd-sentinel", "git rev-parse HEAD"] {
                assert!(!text.contains(obsolete), "obsolete three-probe notice {obsolete:?} in:\n{text}");
            }
            for local_only in ["/work/export", "local-decoy.txt"] {
                assert!(
                    !text.contains(local_only),
                    "disconnected orientation used the local path or decoy {local_only:?}:\n{text}"
                );
            }
        });
    }

    /// Positive control: an unbound coder at the local checkout loads its
    /// AGENTS.md into the cached System/Text house-rules block. This proves
    /// the decoy in the bound test is reachable and would be read by a local
    /// walk if S36 did not stop for a provider binding.
    #[test]
    fn coder_create_house_rules_reads_local_agents_md_for_an_unbound_context() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            let local = tempfile::tempdir().unwrap();
            write_file(
                local.path(),
                "export/checkout/AGENTS.md",
                "# Local rules\n\nLOCAL DECOY RULES\n",
            );
            d.kernel()
                .mount("/work", crate::vfs::backends::LocalBackend::new(local.path()))
                .await;
            let caller = console_caller(&d);
            let performer = rc_performer(&d, "coder");
            let args = [
                s("context"),
                s("create"),
                s(&performer),
                s("--name"),
                s("local-coder"),
                s("--cwd"),
                s("/work/export/checkout"),
            ];
            let result = d.dispatch(&args, &caller).await;
            assert!(result.is_ok(), "local create failed: {}", result.message());
            let ctx = lookup_context_id(&d, "local-coder");
            let blocks = d.block_store().block_snapshots(ctx).unwrap();
            let house: Vec<_> = blocks
                .iter()
                .filter(|b| {
                    b.role == Role::System
                        && b.kind == BlockKind::Text
                        && b.content.starts_with("<house_rules")
                })
                .collect();
            assert_eq!(house.len(), 1, "expected one house-rules block: {blocks:#?}");
            assert!(house[0].content.contains("LOCAL DECOY RULES"), "{}", house[0].content);
            assert!(
                house[0].content.contains("path=\"/work/export/checkout/AGENTS.md\""),
                "{}",
                house[0].content
            );
        });
    }

    /// A bound context must not load the same-named local AGENTS.md or list
    /// the local checkout. No safe kernel-side provider file read exists for
    /// rc scripts today, so the provider's rules are omitted rather than
    /// substituted from the kernel host.
    #[test]
    fn coder_create_bound_house_rules_never_read_a_same_named_local_agents_md() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            let local = tempfile::tempdir().unwrap();
            write_file(
                local.path(),
                "export/checkout/AGENTS.md",
                "# Local decoy\n\nLOCAL DECOY RULES\n",
            );
            write_file(local.path(), "export/checkout/decoy-file.txt", "x");
            d.kernel()
                .mount("/work", crate::vfs::backends::LocalBackend::new(local.path()))
                .await;
            let (binding, _jobs) =
                register_orientation_provider(&d, "/work/export", kaijutsu_types::kaishd::Profile::Exec).await;
            let ctx = bound_coder_create(&d, "bound-decoy", &binding, "checkout").await;
            let blocks = d.block_store().block_snapshots(ctx).unwrap();
            for block in &blocks {
                assert!(
                    !block.content.contains("LOCAL DECOY RULES"),
                    "bound coder read the local AGENTS.md decoy: {block:#?}"
                );
                assert!(
                    !block.content.contains("decoy-file.txt"),
                    "bound coder oriented from the local decoy checkout: {block:#?}"
                );
            }
        });
    }

    /// An unlabeled context without a cwd is named by its `context_id_short`
    /// (the entropy tail, not the leading timestamp slice) in the message that
    /// gives the way to set one.
    #[test]
    fn unlabeled_context_without_cwd_is_named_by_its_short_id() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            d.kernel().mount("/", crate::vfs::backends::LocalBackend::read_only("/")).await;
            d.kernel().mount("/work", crate::vfs::backends::MemoryBackend::new()).await;
            let ctx = register_context(&d, None, None, PrincipalId::new());
            perform_with_rc_dir(&d, ctx, "actor");
            let admission = admit(&d, ctx);
            crate::rc::run(&d, test_invocation("create", &admission), &caller_with_context(ctx)).await.unwrap();
            let blocks = d.block_store().block_snapshots(ctx).unwrap();
            let note = blocks
                .iter()
                .find(|b| b.kind == BlockKind::Notification && b.content.starts_with(NO_CWD_MARKER))
                .unwrap_or_else(|| panic!("no orientation note: {blocks:#?}"));
            let text = &note.content;
            let want = format!("kj context set '{}'", ctx.short());
            assert!(text.contains(&want), "missing {want:?} in:\n{text}");
            let full = ctx.to_hex();
            let front = &full[..8];
            assert_eq!(&full[24..], ctx.short());
            assert_ne!(front, &full[24..], "fixture id has equal front and tail: {full}");
            assert!(!text.contains(front), "leading timestamp slice {front:?} in note:\n{text}");
        });
    }

    // ── archive verb ────────────────────────────────────────────────────

    /// A live context whose performer runs `dir`, with a conversation
    /// document, as `kj context create` makes. A context to archive: under `parent`, or else under ann's console, so
    /// [`root_archiver`] has authority over it as its lineage root.
    fn archivable(d: &KjDispatcher, label: &str, parent: Option<ContextId>, dir: &str) -> ContextId {
        archivable_by(d, label, parent, dir, PrincipalId::new())
    }

    /// [`archivable`], run by `character`.
    fn archivable_by(d: &KjDispatcher, label: &str, parent: Option<ContextId>, dir: &str, character: PrincipalId) -> ContextId {
        let supervisor = parent.unwrap_or_else(|| crate::kj::test_helpers::register_root_context(d));
        let ctx = register_context(d, Some(label), Some(supervisor), character);
        d.kernel_db().lock().update_performer(ctx, Some(character)).unwrap();
        perform_with_rc_dir(d, ctx, dir);
        d.block_store().create_document(ctx, crate::DocKind::Conversation, None).unwrap();
        ctx
    }

    /// ann, the lineage root of every [`archivable`] context, confirmed.
    fn root_archiver(d: &KjDispatcher) -> KjCaller {
        let ann = crate::kj::test_helpers::test_reviewer_principal();
        let root_ctx = crate::kj::test_helpers::register_root_context(d);
        let base = console_caller(d);
        KjCaller {
            inv: crate::invocation::Invocation { principal_id: ann, actor_id: ann, context_id: Some(root_ctx), ..base.inv.clone() },
            confirmed: true,
            ..base
        }
    }

    async fn archive_dispatcher() -> std::sync::Arc<KjDispatcher> {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        d
    }

    /// The archive lifecycle runs while the context is still live, so its
    /// scripts can write into it (a summary, say), and then the context is
    /// archived.
    ///
    /// Falsified by running the lifecycle after the archive commits: the
    /// archived context admits no new work and the block is missing.
    #[tokio::test]
    async fn the_archive_lifecycle_runs_before_the_archive_commits() {
        let d = archive_dispatcher().await;
        install_rc_script_file(
            &d,
            "/config/rc/test/archive/S10-summary.kai",
            "kj block create --role system --kind text --content 'archive summary written'",
        )
        .await;
        let ctx = archivable(&d, "summarized", None, "test");
        let caller = root_archiver(&d);
        let r = d.dispatch(&argv(&["context", "archive", "summarized"]), &caller).await;
        assert!(r.is_ok(), "archive failed: {}", r.message());
        assert_eq!(count_blocks_containing(&d, ctx, "archive summary written"), 1, "{:?}", block_contents_in(&d, ctx));
        assert!(d.kernel_db().lock().get_context(ctx).unwrap().unwrap().archived_at.is_some());
    }

    /// A failing archive script is recorded and the archive still commits:
    /// a broken script must not trap a context.
    #[tokio::test]
    async fn a_failing_archive_script_does_not_stop_the_archive() {
        let d = archive_dispatcher().await;
        install_rc_script_file(&d, "/config/rc/test/archive/S10-broken.kai", "false").await;
        let ctx = archivable(&d, "broken-rc", None, "test");
        let caller = root_archiver(&d);
        let r = d.dispatch(&argv(&["context", "archive", "broken-rc"]), &caller).await;
        assert!(r.is_ok(), "archive failed: {}", r.message());
        assert!(d.kernel_db().lock().get_context(ctx).unwrap().unwrap().archived_at.is_some());
        assert!(block_kinds_in(&d, ctx).contains(&kaijutsu_types::BlockKind::Error), "the failure is recorded");
    }

    /// `--children --performer` archives the context's live children that
    /// character performs, each through its own archive lifecycle, and
    /// leaves the others.
    ///
    /// Falsified by a filter that ignores the performer, or matches the type.
    #[tokio::test]
    async fn archive_children_of_a_performer_runs_each_child_s_lifecycle() {
        let d = archive_dispatcher().await;
        install_rc_script_file(&d, "/config/rc/test/archive/S00-noop.kai", "true").await;
        let mine = PrincipalId::new();
        let theirs = PrincipalId::new();
        let seat = archivable_by(&d, "seat", None, "test", mine);
        let own = archivable_by(&d, "own-child", Some(seat), "test", mine);
        let other = archivable_by(&d, "other-child", Some(seat), "test", theirs);
        let name = d.kernel_db().lock().get_character(mine).unwrap().unwrap().name;
        let caller = {
            let base = root_archiver(&d);
            KjCaller { inv: crate::invocation::Invocation { context_id: Some(seat), ..base.inv.clone() }, ..base }
        };
        let r = d.dispatch(&argv(&["context", "archive", "--children", "--performer", &name]), &caller).await;
        assert!(r.is_ok(), "archive --children failed: {}", r.message());
        let db = d.kernel_db().lock();
        assert!(db.get_context(own).unwrap().unwrap().archived_at.is_some());
        assert!(db.get_context(other).unwrap().unwrap().archived_at.is_none(), "another performer's child stays live");
        assert!(db.get_context(seat).unwrap().unwrap().archived_at.is_none(), "the parent stays live");
        drop(db);
        assert!(find_run_for_context(&d, own, VERB_ARCHIVE).is_some(), "the child's own archive lifecycle ran");

        let unknown = d.dispatch(&argv(&["context", "archive", "--children", "--performer", "nobody-by-this-name"]), &caller).await;
        assert!(!unknown.is_ok(), "an unknown character refuses: {}", unknown.message());
        assert!(unknown.message().contains("nobody-by-this-name"), "{}", unknown.message());
    }

    /// Archiving a seat that runs the shipped `coder/` directory archives
    /// its judge shadow, the child a judge character performs, though the
    /// directory has no archive script for it: the kernel archives it in the
    /// same transaction. Another child stays.
    ///
    /// Falsified by telling a shadow by its type: the shadow is of type
    /// `judge-shadow-type-unread` here, and the other child of type `judge`.
    #[tokio::test]
    async fn archiving_a_coder_archives_its_judge_shadow() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        let seat = archivable(&d, "coder-seat", None, "coder");
        let judge_character = PrincipalId::new();
        {
            let db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("judge".into()), console_ctx: None,
                mcp_hub_ctx: None, principal_id: judge_character, name: "judge".into(), created_at: 0,
                retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
            let nagaya = db.upsert_backend(&crate::kernel_db::BackendRow {
                backend_id: kaijutsu_types::BackendId::new(), name: "nagaya".into(), kind: "council".into(), base_url: None,
                api_key_env: None, api_key_file: None, key_optional: true, request_timeout_secs: None,
                idle_timeout_secs: None, max_concurrent: None, created_at: 0, created_by: PrincipalId::system(),
            }).unwrap();
            db.set_character_model(&crate::kernel_db::CharacterModelRow {
                principal_id: judge_character, backend_id: nagaya.backend_id, model: "gemma".into(), max_tokens: None,
                temperature: None, top_p: None, effort: None, thinking_budget: None, thinking_style: None, decide: None, preview_kib: None, verbosity: None, reasoning_summary: None, context_cap: None, replay_phase: None,
            }).unwrap();
        }
        let judge = archivable_by(&d, "judge-coder-seat", Some(seat), "judge-shadow-type-unread", judge_character);
        d.kernel_db().lock().mark_judge_shadow(judge).unwrap();
        let other = archivable(&d, "other-child", Some(seat), "judge");
        let caller = root_archiver(&d);
        let r = d.dispatch(&argv(&["context", "archive", "coder-seat"]), &caller).await;
        assert!(r.is_ok(), "archive failed: {}", r.message());
        let db = d.kernel_db().lock();
        assert!(db.get_context(seat).unwrap().unwrap().archived_at.is_some());
        assert!(db.get_context(judge).unwrap().unwrap().archived_at.is_some(), "the shadow is archived with its seat");
        assert!(db.get_context(other).unwrap().unwrap().archived_at.is_none(), "a child of type judge another character performs stays");
    }

    /// A nested `kj context archive` inside an rc lifecycle is checked with
    /// the seat — the context whose lifecycle runs — as the actor, not
    /// whoever archived the seat: it may archive a actor of the seat, and
    /// may not archive a context the seat does not hold, even when the
    /// archiver (ann, the lineage root) could have.
    ///
    /// Falsified by restoring the skip for privileged rc callers: the
    /// stranger is archived under ann's authority.
    #[tokio::test]
    async fn an_archive_lifecycle_archives_only_what_the_seat_holds() {
        let d = archive_dispatcher().await;
        install_rc_script_file(&d, "/config/rc/test/archive/S10-kid.kai", "kj context archive kid --confirm").await;
        install_rc_script_file(&d, "/config/rc/test/archive/S20-stranger.kai", "kj context archive stranger --confirm").await;
        let coder = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: coder, name: "coder".into(), created_at: 0, retired_at: None,
            handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        let seat = archivable_by(&d, "seat", None, "test", coder);
        let kid = archivable(&d, "kid", Some(seat), "other");
        let stranger = archivable(&d, "stranger", None, "other");
        let r = d.dispatch(&argv(&["context", "archive", "seat"]), &root_archiver(&d)).await;
        assert!(r.is_ok(), "the seat's own archive stands: {}", r.message());
        let db = d.kernel_db().lock();
        assert!(db.get_context(seat).unwrap().unwrap().archived_at.is_some());
        assert!(db.get_context(kid).unwrap().unwrap().archived_at.is_some(), "the seat holds kid's senpai");
        assert!(db.get_context(stranger).unwrap().unwrap().archived_at.is_none(), "the seat does not hold stranger's senpai");
        drop(db);
        let contents = block_contents_in(&d, seat).join("\n");
        assert!(contents.contains("only its own actors") && contents.contains("stranger is not one"), "the refusal is recorded in the seat: {contents}");
    }

    /// A nested archive passes only for a actor of the seat itself. The
    /// seat's holder holding the target's supervisor through another seat lends
    /// the lifecycle nothing.
    #[tokio::test]
    async fn an_archive_lifecycle_does_not_borrow_its_holders_authority() {
        let d = archive_dispatcher().await;
        install_rc_script_file(&d, "/config/rc/test/archive/S10-cousin.kai", "kj context archive cousin --confirm").await;
        let coder = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: coder, name: "coder".into(), created_at: 0, retired_at: None,
            handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
        let seat = archivable_by(&d, "seat", None, "test", coder);
        let other_seat = archivable_by(&d, "other-seat", None, "other", coder);
        let cousin = archivable(&d, "cousin", Some(other_seat), "other");
        // One character performs both seats, so it runs one directory: test/.
        d.kernel_db().lock().set_character_rc_dir(coder, Some("test")).unwrap();
        let r = d.dispatch(&argv(&["context", "archive", "seat"]), &root_archiver(&d)).await;
        assert!(r.is_ok(), "the seat's own archive stands: {}", r.message());
        let db = d.kernel_db().lock();
        assert!(db.get_context(seat).unwrap().unwrap().archived_at.is_some());
        assert!(db.get_context(cousin).unwrap().unwrap().archived_at.is_none(), "seat is not cousin's senpai");
        drop(db);
        let contents = block_contents_in(&d, seat).join("\n");
        assert!(contents.contains("only its own actors"), "the refusal is recorded in the seat: {contents}");
    }

    /// Retiring a character runs the archive lifecycle of each context it
    /// plays.
    #[tokio::test]
    async fn retire_runs_the_archive_lifecycle_of_each_played_context() {
        let d = archive_dispatcher().await;
        install_rc_script_file(&d, "/config/rc/test/archive/S00-noop.kai", "true").await;
        let caller = KjCaller { confirmed: true, ..console_caller(&d) };
        assert!(d.dispatch(&argv(&["character", "create", "retiree", "--rc", "actor"]), &caller).await.is_ok());
        let retiree = d.kernel_db().lock().get_character_by_name("retiree").unwrap().unwrap().principal_id;
        let ctx = archivable_by(&d, "retiree-seat", None, "test", retiree);
        let r = d.dispatch(&argv(&["character", "retire", "retiree"]), &caller).await;
        assert!(r.is_ok(), "retire failed: {}", r.message());
        assert!(find_run_for_context(&d, ctx, VERB_ARCHIVE).is_some(), "the played context's archive lifecycle ran");
        assert!(d.kernel_db().lock().get_context(ctx).unwrap().unwrap().archived_at.is_some());
    }

    async fn assert_create_loads_stance_and_env(dir: &str) {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        attach_authority(&d).await;
        let caller = console_caller(&d);
        let performer = rc_performer(&d, dir);
        let label = format!("{dir}-create-check");
        let r = d.dispatch(&argv(&["context", "create", &performer, "--name", &label]), &caller).await;
        assert!(r.is_ok(), "{dir} create failed: {}", r.message());
        let ctx = lookup_context_id(&d, &label);
        assert!(rc_errors(&d, ctx).is_empty(), "{dir}: {:?}", rc_errors(&d, ctx));

        let blocks = d.block_store().block_snapshots(ctx).unwrap();
        let markdown: Vec<&str> = blocks
            .iter()
            .filter(|b| {
                b.role == Role::System
                    && b.kind == BlockKind::Text
                    && b.content_type == ContentType::Markdown
            })
            .map(|b| b.content.trim())
            .collect();
        let stance = crate::seed_scripts::seed_body(&format!("/config/rc/{dir}/create/S00-stance.md"))
            .unwrap_or_else(|| panic!("missing {dir} stance"))
            .trim();
        let env = crate::seed_scripts::seed_body(&format!("/config/rc/{dir}/create/S05-env.md"))
            .unwrap_or_else(|| panic!("missing {dir} env"))
            .trim();
        let mut expected = vec![stance, env];
        if dir == "supervisor" {
            let guide = crate::seed_scripts::seed_body("/config/rc/supervisor/create/06-coordination.md")
                .expect("supervisor selects a separate coordination guide").trim();
            assert!(guide.contains("kj wait"), "the coordination guide owns the wait procedure");
            assert!(!stance.contains("kj wait"), "keep command syntax out of the stance");
            expected.push(guide);
        }
        assert_eq!(markdown, expected, "{dir}: expected stance, environment and selected guides in order");
    }

    #[test]
    fn supervisor_create_loads_stance_and_env() {
        crate::on_rc_thread(|| assert_create_loads_stance_and_env("supervisor"));
    }

    #[test]
    fn actor_create_loads_stance_and_env() {
        crate::on_rc_thread(|| assert_create_loads_stance_and_env("actor"));
    }

    #[test]
    fn coder_create_loads_stance_and_env() {
        crate::on_rc_thread(|| assert_create_loads_stance_and_env("coder"));
    }

    #[tokio::test]
    async fn steward_declares_human_only_input_and_no_supervisor_spawn() {
        let d = test_dispatcher_rc().await;
        let declaration = rc_toml::declaration(&d, "steward").await.unwrap();
        assert!(declaration.human_only);
        assert_eq!(declaration.supervise_spawnable, Some(false));
        assert_eq!(rc_toml::supervise_spawnable(&d, "steward").await, Ok(false));
    }

    #[test]
    fn steward_create_loads_stance_and_env() {
        crate::on_rc_thread(|| assert_create_loads_stance_and_env("steward"));
    }

    #[test]
    fn steward_gets_catalog_only_from_its_character_authority_file() {
        crate::on_rc_thread(|| async {
            use std::sync::Arc;
            let d = Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            d.kernel().broker().set_db(d.kernel_db().clone()).await;
            let root = tempfile::tempdir().unwrap();
            d.kernel_db().lock().set_authority(Arc::new(crate::authority::AuthorityService::with_root(root.path())));
            let caller = console_caller(&d);
            let performer = rc_performer(&d, "steward");
            let file = root.path().join(&performer).join("authority.toml");
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let grants = ["builtin.tool_search", "builtin.turn", "catalog", "facade:commit_capture", "facade:edit_input", "facade:shell", "facade:submit_input"];
            for (name, with_catalog) in [("without_catalog", false), ("with_catalog", true)] {
                let expected: Vec<_> = grants.into_iter().filter(|g| with_catalog || *g != "catalog").collect();
                std::fs::write(&file, format!("version = 1\n[native]\ngrants = {expected:?}\n")).unwrap();
                let r = d.dispatch(&argv(&["context", "create", &performer, "--name", name]), &caller).await;
                assert!(r.is_ok(), "{r:?}");
                let ctx = lookup_context_id(&d, name);
                assert!(rc_errors(&d, ctx).is_empty(), "{name}: {:?}", rc_errors(&d, ctx));
                let binding = d.kernel().broker().binding(&ctx).await.unwrap();
                let mut held: Vec<_> = binding.capabilities().iter().map(crate::kj::binding::cap_label).collect();
                held.sort();
                assert_eq!(held, expected, "{name}");
                let loaded = crate::mcp::loaded::loaded_set(&d.block_store().block_snapshots(ctx).unwrap());
                let loaded: Vec<_> = loaded.iter().map(|(i, t)| format!("{}:{t}", i.as_str())).collect();
                assert_eq!(loaded, ["builtin.shell:shell", "builtin.tool_search:tool_search", "builtin.turn:done"]);
                let seat = performer_caller(&d, ctx);
                let price = argv(&["price", "list"]);
                assert_eq!(d.dispatch(&price, &seat).await.is_ok(), with_catalog);
                if with_catalog {
                    std::fs::remove_file(&file).unwrap();
                    assert!(!d.dispatch(&price, &seat).await.is_ok(), "the missing latched file grants nothing");
                }
            }
        });
    }

    #[test]
    fn reviewer_create_loads_stance_and_env() {
        crate::on_rc_thread(|| assert_create_loads_stance_and_env("reviewer"));
    }

    /// A coder create sets the shared build cache and worktree root, an
    /// explicit caller env wins, and the arrival card omits admin counts.
    #[test]
    fn coder_create_sets_coding_env_respects_override_and_omits_worker_counts() {
        crate::on_rc_thread(coder_create_sets_coding_env_respects_override_and_omits_worker_counts_body);
    }

    async fn coder_create_sets_coding_env_respects_override_and_omits_worker_counts_body() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let caller = console_caller(&d);
        let (cards, errors, ctx) = arrival_card_for(&d, &caller, "coder", "c-default", &[]).await;
        assert!(errors.is_empty(), "{errors:?}");
        let env = context_env(&d, ctx);
        let worktree = env.get("KJ_WORKTREE_ROOT").unwrap_or_else(|| panic!("no KJ_WORKTREE_ROOT: {env:?}"));
        assert!(worktree.ends_with("/src/wt"), "worktree root is under HOME: {worktree}");
        let target = env.get("CARGO_TARGET_DIR").unwrap_or_else(|| panic!("no CARGO_TARGET_DIR: {env:?}"));
        assert!(target.ends_with("/.cache/kaijutsu/cargo-target"), "shared build cache: {target}");
        let text = &cards[0].content;
        assert!(!text.contains("pending_asks:"), "a coder gets no kernel ask/worker line:\n{text}");
        assert!(!text.contains("routes:"), "a coder ships no routes:\n{text}");

        let (_, errors, ctx) = arrival_card_for(&d, &caller, "coder", "c-override", &[
            "--env", "KJ_WORKTREE_ROOT=/custom/wt", "--env", "CARGO_TARGET_DIR=/custom/target",
        ]).await;
        assert!(errors.is_empty(), "{errors:?}");
        let env = context_env(&d, ctx);
        assert_eq!(env.get("KJ_WORKTREE_ROOT").map(String::as_str), Some("/custom/wt"));
        assert_eq!(env.get("CARGO_TARGET_DIR").map(String::as_str), Some("/custom/target"));
    }

    /// A reviewer create sets the shared build cache but creates no worktree
    /// root, an explicit caller env wins, and the arrival card omits admin
    /// counts.
    #[test]
    fn reviewer_create_sets_build_cache_respects_override_and_omits_worker_counts() {
        crate::on_rc_thread(reviewer_create_sets_build_cache_respects_override_and_omits_worker_counts_body);
    }

    async fn reviewer_create_sets_build_cache_respects_override_and_omits_worker_counts_body() {
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        let caller = console_caller(&d);
        let (cards, errors, ctx) = arrival_card_for(&d, &caller, "reviewer", "r-default", &[]).await;
        assert!(errors.is_empty(), "{errors:?}");
        let env = context_env(&d, ctx);
        assert!(env.get("KJ_WORKTREE_ROOT").is_none(), "a reviewer creates no worktree root: {env:?}");
        let target = env.get("CARGO_TARGET_DIR").unwrap_or_else(|| panic!("no CARGO_TARGET_DIR: {env:?}"));
        assert!(target.ends_with("/.cache/kaijutsu/cargo-target"), "shared build cache: {target}");
        let text = &cards[0].content;
        assert!(!text.contains("pending_asks:"), "a reviewer gets no kernel ask/worker line:\n{text}");
        assert!(!text.contains("routes:"), "a reviewer ships no routes:\n{text}");

        let (_, errors, ctx) = arrival_card_for(&d, &caller, "reviewer", "r-override", &[
            "--env", "CARGO_TARGET_DIR=/custom/target",
        ]).await;
        assert!(errors.is_empty(), "{errors:?}");
        let env = context_env(&d, ctx);
        assert_eq!(env.get("CARGO_TARGET_DIR").map(String::as_str), Some("/custom/target"));
    }

    // ── Arrival card (lib/create/S18-arrival.kai) ─────────────────────────

    /// First words of the arrival card.
    const ARRIVAL_MARKER: &str = "<arrival>\ncontext: ";

    /// Create a context played by the shipped `dir` rc, named `name`, with the
    /// given extra `kj context create` flags, and return the arrival cards in
    /// it, every Error block, and the context.
    async fn arrival_card_for(d: &std::sync::Arc<KjDispatcher>, caller: &KjCaller, dir: &str, name: &str, extra: &[&str])
        -> (Vec<kaijutsu_types::BlockSnapshot>, Vec<String>, ContextId)
    {
        attach_authority(d).await;
        let mut args: Vec<String> = ["context", "create", rc_performer(d, dir).as_str(), "--name", name].map(String::from).to_vec();
        args.extend(extra.iter().map(|s| s.to_string()));
        let r = d.dispatch(&args, caller).await;
        assert!(r.is_ok(), "create failed: {}", r.message());
        let ctx = lookup_context_id(d, name);
        let blocks = d.block_store().block_snapshots(ctx).unwrap();
        let errors = blocks.iter().filter(|b| b.kind == BlockKind::Error).map(|b| b.content.clone()).collect();
        let cards = blocks.into_iter().filter(|b| b.kind == BlockKind::Notification && b.content.starts_with(ARRIVAL_MARKER)).collect();
        (cards, errors, ctx)
    }

    /// A rotated context is told it is taking over, and from whom; a new one is not.
    #[test]
    fn the_arrival_card_says_when_a_context_is_taking_over() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            let caller = console_caller(&d);
            let (cards, errors, _) = arrival_card_for(&d, &caller, "supervisor", "successor", &["--env", "ROTATED_FROM=01a20519931b738faa5688b49c1725a0"]).await;
            assert!(errors.is_empty(), "{errors:?}");
            assert!(cards[0].content.contains("rotated_from: '9c1725a0'"), "the id is shortened to its entropy tail, not the timestamp front: {}", cards[0].content);
            assert!(!cards[0].content.contains("rotated_from: '01a20519'"), "{}", cards[0].content);
            let (cards, _, _) = arrival_card_for(&d, &caller, "supervisor", "fresh", &[]).await;
            assert!(!cards[0].content.contains("rotated_from:"), "{}", cards[0].content);
        });
    }

    /// A predecessor named by label is shown whole; only an id is shortened.
    #[test]
    fn the_arrival_card_shows_a_predecessor_label_in_full() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            let caller = console_caller(&d);
            let (cards, errors, _) = arrival_card_for(&d, &caller, "supervisor", "successor", &["--env", "ROTATED_FROM=senpai-main"]).await;
            assert!(errors.is_empty(), "{errors:?}");
            assert!(cards[0].content.contains("rotated_from: 'senpai-main'"), "{}", cards[0].content);
        });
    }

    /// A supervisor and a actor each get one card in a NOTIFICATION block that
    /// names the label, the supervisor, the reviewer, and the cwd; the run leaves
    /// no Error block, and the card stays out of the cached system prompt.
    #[test]
    fn supervisor_and_actor_creates_write_one_arrival_card() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            d.kernel().mount("/work", crate::vfs::backends::MemoryBackend::new()).await;
            let caller = console_caller(&d);
            let (cards, errors, ctx) = arrival_card_for(&d, &caller, "supervisor", "lead", &["--cwd", "/work"]).await;
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(cards.len(), 1, "{cards:#?}");
            let text = &cards[0].content;
            assert_eq!(cards[0].role, Role::System);
            for needle in ["'lead'", "supervisor:", "reviewer:", "/work", "pending_asks: no asks; workers: no workers"] {
                assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
            }
            assert!(text.lines().count() <= 10, "{text}");
            let blocks = d.block_store().block_snapshots(ctx).unwrap();
            assert!(crate::extract_system_prompt_sections(&blocks).iter().all(|s| !s.contains(ARRIVAL_MARKER)));
            let run = find_run_for_context(&d, ctx, "create").expect("run row");
            assert_eq!(run.outcome, Some(RcOutcome::Ok));

            let (cards, errors, _) = arrival_card_for(&d, &caller, "actor", "worker", &["--supervisor", "lead", "--cwd", "/work"]).await;
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(cards.len(), 1, "{cards:#?}");
            let text = &cards[0].content;
            for needle in ["'worker'", "supervisor: 'lead'", "cwd: /work"] {
                assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
            }
            assert!(!text.contains("pending_asks:"), "a kohai gets no kernel ask count:\n{text}");
            assert!(!text.contains("routes:"), "a kohai ships no routes:\n{text}");
        });
    }

    /// The supervisor's route to `banto` says it is not running while no context
    /// has that label, and names the context once one does.
    #[test]
    fn the_arrival_card_route_says_whether_banto_is_running() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            let caller = console_caller(&d);
            let (cards, errors, lead_a) = arrival_card_for(&d, &caller, "supervisor", "lead-a", &[]).await;
            assert!(errors.is_empty(), "{errors:?}");
            let text = &cards[0].content;
            assert!(text.contains("Work monitoring: banto is not running; ask the person"), "{text}");
            // The route loop walks 8 slots; the empty ones past the last route
            // must not spill jq errors into the captured rc output.
            let noisy: Vec<String> = d.block_store().block_snapshots(lead_a).unwrap().into_iter()
                .filter(|b| b.content.contains("jq runtime error"))
                .map(|b| b.content).collect();
            assert!(noisy.is_empty(), "arrival rc wrote jq errors:\n{noisy:#?}");

            let (_, errors, banto) = arrival_card_for(&d, &caller, "banto", "banto", &[]).await;
            assert!(errors.is_empty(), "{errors:?}");
            let (cards, errors, _) = arrival_card_for(&d, &caller, "supervisor", "lead-b", &[]).await;
            assert!(errors.is_empty(), "{errors:?}");
            let want = format!("Work monitoring: 'banto' (live, {})", banto.short());
            assert!(cards[0].content.contains(&want), "missing {want:?} in:\n{}", cards[0].content);
        });
    }

    /// A context with no cwd, and a context with no supervisor, still get a card
    /// and a clean run.
    #[test]
    fn the_arrival_card_survives_no_cwd_and_no_supervisor() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            let caller = console_caller(&d);
            let (cards, errors, ctx) = arrival_card_for(&d, &caller, "supervisor", "no-cwd", &[]).await;
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(cards.len(), 1);
            assert!(cards[0].content.contains("no working directory"), "{}", cards[0].content);
            let run = find_run_for_context(&d, ctx, "create").expect("run row");
            assert_eq!(run.outcome, Some(RcOutcome::Ok));

            // A root context: no supervisor, no performer-set reviewer.
            let root = register_context(&d, Some("root-console"), None, PrincipalId::new());
            perform_with_rc_dir(&d, root, "supervisor");
            realize_test_binding(&d, root).await;
            let admission = admit(&d, root);
            crate::rc::run(&d, test_invocation("create", &admission), &caller_with_context(root)).await.unwrap();
            let blocks = d.block_store().block_snapshots(root).unwrap();
            assert!(blocks.iter().all(|b| b.kind != BlockKind::Error), "{blocks:#?}");
            let cards: Vec<_> = blocks.iter().filter(|b| b.content.starts_with(ARRIVAL_MARKER)).collect();
            assert_eq!(cards.len(), 1, "{blocks:#?}");
            let text = &cards[0].content;
            eprintln!("{text}");
            assert!(text.contains("supervisor: none (root context)"), "{text}");
        });
    }

    /// Without labels, the card names the context and its supervisor by
    /// `context_id_short` — the last 8 hex chars, not the UUIDv7 timestamp
    /// prefix that two contexts minted together share.
    #[test]
    fn the_arrival_card_names_unlabeled_contexts_by_their_short_id() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            attach_authority(&d).await;
            let sup = register_context(&d, None, None, PrincipalId::new());
            perform_with_rc_dir(&d, sup, "supervisor");
            let ctx = register_context(&d, None, Some(sup), PrincipalId::new());
            perform_with_rc_dir(&d, ctx, "supervisor");
            realize_test_binding(&d, ctx).await;
            let admission = admit(&d, ctx);
            crate::rc::run(&d, test_invocation("create", &admission), &caller_with_context(ctx)).await.unwrap();
            let blocks = d.block_store().block_snapshots(ctx).unwrap();
            assert!(blocks.iter().all(|b| b.kind != BlockKind::Error), "{blocks:#?}");
            let cards: Vec<_> = blocks.iter().filter(|b| b.content.starts_with(ARRIVAL_MARKER)).collect();
            assert_eq!(cards.len(), 1, "{blocks:#?}");
            let text = &cards[0].content;
            let want_ctx = format!("context: '{}'", ctx.short());
            let want_sup = format!("supervisor: '{}'", sup.short());
            assert!(text.contains(&want_ctx), "missing {want_ctx:?} in:\n{text}");
            assert!(text.contains(&want_sup), "missing {want_sup:?} in:\n{text}");
            for id in [ctx, sup] {
                let full = id.to_hex();
                let (front, tail) = (&full[..8], &full[24..]);
                assert_eq!(tail, id.short());
                assert_ne!(front, tail, "fixture id has equal front and tail: {full}");
                assert!(!text.contains(front), "leading timestamp slice {front:?} in card:\n{text}");
            }
        });
    }

    /// The shipped set: the supervisor, actor, coder, reviewer, and banto
    /// directories link the shared card, and only the supervisor ships a route.
    #[test]
    fn the_arrival_card_ships_to_supervisor_actor_and_banto() {
        for dir in ["supervisor", "actor", "coder", "reviewer", "banto"] {
            let link = crate::seed_scripts::seed_body(&format!("/config/rc/{dir}/create/S18-arrival.kai")).expect(dir);
            assert_eq!(link.trim(), "/config/rc/lib/create/S18-arrival.kai");
        }
        assert_eq!(crate::seed_scripts::seed_body("/config/rc/supervisor/create/S18-arrival.md").unwrap().trim(), "Work monitoring: banto");
        assert!(crate::seed_scripts::seed_body("/config/rc/actor/create/S18-arrival.md").is_none());
        assert!(crate::seed_scripts::seed_body("/config/rc/coder/create/S18-arrival.md").is_none());
        assert!(crate::seed_scripts::seed_body("/config/rc/reviewer/create/S18-arrival.md").is_none());
        assert!(crate::seed_scripts::seed_body("/config/rc/banto/create/S18-arrival.md").is_none());
    }

    // -- the banto supervisor tick, run against the shipped scripts --

    struct BantoFixture {
        d: std::sync::Arc<KjDispatcher>,
        main: ContextId,
        other: PrincipalId,
        runs: usize,
    }

    async fn banto_fixture() -> BantoFixture {
        use crate::llm::{MockClient, Provider};
        let d = std::sync::Arc::new(test_dispatcher_rc().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        d.kernel().broker().set_db(d.kernel_db().clone()).await;
        d.kernel().llm().write().await.register("mock", std::sync::Arc::new(Provider::Mock(MockClient::new("ok"))));
        let caller = console_caller(&d);
        let performer = rc_performer(&d, "banto");
        let other = PrincipalId::new();
        {
            let db = d.kernel_db().lock();
            let banto = db.get_character_by_name(&performer).unwrap().unwrap().principal_id;
            db.seed_test_slot_entries(banto, &[("model", "mock", "mock-model")]).unwrap();
            db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: other, name: "other-hand".into(), created_at: 0, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
        }
        let r = d.dispatch(&argv(&["context", "create", &performer, "--name", "main"]), &caller).await;
        assert!(r.is_ok(), "create failed: {}", r.message());
        let main = lookup_context_id(&d, "main");
        BantoFixture { d, main, other, runs: 0 }
    }

    impl BantoFixture {
        fn set_env(&self, key: &str, value: &str) {
            self.d.kernel_db().lock().set_context_env(self.main, key, value).unwrap();
        }

        fn env(&self, key: &str) -> Option<String> {
            self.d.kernel_db().lock().get_context_env(self.main).unwrap().into_iter().find(|e| e.key == key).map(|e| e.value)
        }

        fn banto(&self) -> PrincipalId {
            self.d.kernel_db().lock().get_context(self.main).unwrap().unwrap().performer.unwrap()
        }

        fn other_caller(&self) -> KjCaller {
            let seat = register_context(&self.d, None, None, self.other);
            self.d.kernel_db().lock().update_performer(seat, Some(self.other)).unwrap();
            let base = console_caller(&self.d);
            KjCaller {
                inv: crate::invocation::Invocation {
                    actor_id: self.other,
                    principal_id: self.other,
                    context_id: Some(seat),
                    ..base.inv.clone()
                },
                privileged: false,
                ..base
            }
        }

        fn now() -> i64 {
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64
        }

        /// Say the last wake was `secs_ago` seconds ago.
        fn woke(&self, secs_ago: i64) {
            self.set_env("BANTO_LAST_INFERENCE_EPOCH", &(Self::now() - secs_ago).to_string());
        }

        /// Raise a pending ask as another character.
        fn raise_ask(&self, what: &str) -> String {
            let id = self.other.as_bytes().to_vec();
            let reviewer = self.banto().as_bytes().to_vec();
            let ask = approval_ledger::types::NewAsk {
                context_id: self.main.as_bytes().to_vec(), actor_id: id.clone(), reviewer_id: reviewer, principal_id: id,
                origin: approval_ledger::types::Origin::ShellGate, instance: None, tool: None, hook_id: None,
                description: what.into(), statements: vec![], authorized_label: None, rc_run_id: None, expires_at: None,
                options: vec![], signals: vec![], cwd: None, exec_source: None, exec_stdin: None,
                continuation_epoch: None, env: vec![],
            };
            approval_ledger::ask::create_ask(self.d.kernel_db().lock().conn_for_ledger(), &ask).unwrap()
        }

        /// Fire one tick and return what it printed.
        async fn tick(&mut self) -> String {
            self.runs += 1;
            fire_companion_tick(&self.d, self.main, self.runs).await;
            let blocks = self.d.block_store().block_snapshots(self.main).unwrap();
            let out = blocks.iter().filter(|b| b.kind == BlockKind::Trace && b.content.contains("banto tick:"))
                .last().map(|b| b.content.clone()).unwrap_or_default();
            assert!(rc_errors(&self.d, self.main).is_empty(), "{:?}", rc_errors(&self.d, self.main));
            out
        }
    }

    /// A pending ask wakes banto, but a stuck one wakes it no faster than the
    /// backoff, and a new one no faster than the urgent floor.
    #[test]
    fn a_banto_tick_wakes_on_urgent_signals_no_faster_than_the_floor_and_backoff() {
        crate::on_rc_thread(|| async {
            let mut f = banto_fixture().await;
            f.raise_ask("first");
            let out = f.tick().await;
            assert!(out.contains("asks=1") && out.contains("waking"), "the first urgent tick wakes: {out}");

            // Nothing changed and the wake was seconds ago: a stuck ask must not hot-loop inference.
            f.woke(10);
            let out = f.tick().await;
            assert!(out.contains("urgent held") && !out.contains("waking"), "{out}");
            f.woke(200);
            let out = f.tick().await;
            assert!(out.contains("urgent held") && !out.contains("waking"), "inside the backoff: {out}");
            f.woke(400);
            let out = f.tick().await;
            assert!(out.contains("waking") && !out.contains("urgent held"), "the backoff passed: {out}");

            // A new ask shortens the wait to the floor, and no further.
            f.raise_ask("second");
            f.woke(10);
            let out = f.tick().await;
            assert!(out.contains("urgent held"), "inside the floor: {out}");
            f.woke(70);
            let out = f.tick().await;
            assert!(out.contains("asks=2") && out.contains("waking"), "a new ask wakes past the floor: {out}");
            f.d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    #[test]
    fn a_banto_tick_respects_the_floor_even_with_a_shorter_backoff() {
        crate::on_rc_thread(|| async {
            let mut f = banto_fixture().await;
            f.set_env("BANTO_BASE_BACKOFF_SECS", "5");
            f.set_env("BANTO_MAX_BACKOFF_SECS", "30");
            f.raise_ask("pending");
            assert!(f.tick().await.contains("turn started"));
            f.woke(40);
            let out = f.tick().await;
            assert!(out.contains("urgent held"), "{out}");
            f.woke(70);
            assert!(f.tick().await.contains("turn started"));
            f.d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    #[test]
    fn a_banto_tick_notices_a_replacement_ask_after_the_floor() {
        crate::on_rc_thread(|| async {
            let mut f = banto_fixture().await;
            let first = f.raise_ask("same work");
            assert!(f.tick().await.contains("turn started"));
            approval_ledger::decide::cancel(f.d.kernel_db().lock().conn_for_ledger(), &first, f.other.as_bytes()).unwrap();
            f.raise_ask("same work");
            f.woke(10);
            assert!(f.tick().await.contains("urgent held"));
            f.woke(70);
            let out = f.tick().await;
            assert!(out.contains("asks=1") && out.contains("turn started"), "{out}");
            f.woke(70);
            assert!(f.tick().await.contains("urgent held"));
            f.d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    #[test]
    fn a_banto_tick_waits_for_refusal_release_without_consuming_the_signal() {
        crate::on_rc_thread(|| async {
            let mut f = banto_fixture().await;
            f.raise_ask("pending");
            let turn = crate::kernel_db::TurnStart {
                turn_id: kaijutsu_types::TurnId::new(), context_id: f.main, performer: f.banto(), role: "model".into(),
                provider: "mock".into(), model: "mock-model".into(), started_at: 1_000,
            };
            {
                let db = f.d.kernel_db().lock();
                db.begin_turn(&turn).unwrap();
                db.finish_turn(turn.turn_id, 2_000, "refused").unwrap();
            }
            for _ in 0..2 {
                let out = f.tick().await;
                assert!(out.contains("refusal hold") && !out.contains("waking"), "{out}");
                assert!(f.env("BANTO_LAST_INFERENCE_EPOCH").is_none());
                assert!(f.env("BANTO_LAST_STATE").is_none());
            }
            assert!(f.d.kernel_db().lock().release_refusal_hold(f.main, turn.turn_id).unwrap());
            assert!(f.tick().await.contains("turn started"));
            f.d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    /// An ask banto raised itself is not its to answer, so it wakes nothing.
    #[test]
    fn a_banto_tick_ignores_the_asks_banto_raised() {
        crate::on_rc_thread(|| async {
            let mut f = banto_fixture().await;
            let own = f.banto().as_bytes().to_vec();
            let ask = approval_ledger::types::NewAsk {
                context_id: f.main.as_bytes().to_vec(), actor_id: own.clone(), reviewer_id: own.clone(), principal_id: own,
                origin: approval_ledger::types::Origin::ShellGate, instance: None, tool: None, hook_id: None,
                description: "banto's own".into(), statements: vec![], authorized_label: None, rc_run_id: None, expires_at: None,
                options: vec![], signals: vec![], cwd: None, exec_source: None, exec_stdin: None,
                continuation_epoch: None, env: vec![],
            };
            approval_ledger::ask::create_ask(f.d.kernel_db().lock().conn_for_ledger(), &ask).unwrap();
            let out = f.tick().await;
            assert!(out.contains("asks=0") && out.contains("urgent=0"), "{out}");
            f.d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    /// The create lifecycle opens banto's own board, so the tick's board probe
    /// has something to read.
    #[test]
    fn banto_create_opens_its_own_board() {
        crate::on_rc_thread(|| async {
            let f = banto_fixture().await;
            let name = rc_performer(&f.d, "banto");
            let handle = format!("{name}/{name}");
            let boards = f.d.kernel_db().lock().list_all_character_boards(false).unwrap();
            let found = boards.iter().any(|(owner, b)| format!("{owner}/{}", b.slug.clone().unwrap_or_default()) == handle);
            assert!(found, "no board {handle} after create: {boards:?}");
            f.d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    /// A board probe that fails is an urgent signal and says why, as the
    /// asks and roster probes do.
    #[test]
    fn a_banto_tick_treats_a_failed_board_probe_as_urgent() {
        crate::on_rc_thread(|| async {
            let mut f = banto_fixture().await;
            let name = rc_performer(&f.d, "banto");
            {
                let db = f.d.kernel_db().lock();
                let board = db.get_character_board_by_slug(db.get_character_by_name(&name).unwrap().unwrap().principal_id, &name).unwrap().unwrap();
                db.archive_board(board.board_id).unwrap();
            }
            let out = f.tick().await;
            assert!(out.contains("board=ERR") && out.contains("urgent=1"), "{out}");
            f.d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    /// Quiet ticks run no inference, so they leave the backoff where it was.
    #[test]
    fn a_banto_tick_grows_the_backoff_only_when_a_wake_started() {
        crate::on_rc_thread(|| async {
            let mut f = banto_fixture().await;
            // Settle the state first: an unchanged state is the case that doubles.
            f.woke(10);
            let first = f.tick().await;
            let sig = first.split_whitespace().find(|w| w.starts_with("asks=")).unwrap().to_string();
            f.set_env("BANTO_LAST_STATE", &sig);
            for _ in 0..4 {
                f.woke(10);
                let out = f.tick().await;
                assert!(out.contains("quiet"), "{out}");
            }
            let backoff = f.env("BANTO_BACKOFF_SECS");
            assert!(backoff.is_none() || backoff.as_deref() == Some("300"), "quiet ticks grew the backoff: {backoff:?}");
            f.d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    /// A reset returns to the configured base, not a fixed 300.
    #[test]
    fn a_banto_tick_resets_the_backoff_to_the_configured_base() {
        crate::on_rc_thread(|| async {
            let mut f = banto_fixture().await;
            f.set_env("BANTO_BASE_BACKOFF_SECS", "120");
            f.raise_ask("first");
            let out = f.tick().await;
            assert!(out.contains("waking"), "{out}");
            assert_eq!(f.env("BANTO_BACKOFF_SECS").as_deref(), Some("120"));
            f.d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    /// A drive the kernel refuses starts nothing: the tick says why, leaves
    /// the signal pending, and does not fail.
    #[test]
    fn a_banto_tick_survives_a_refused_drive() {
        crate::on_rc_thread(|| async {
            let mut f = banto_fixture().await;
            f.raise_ask("first");
            f.d.kernel_db().lock().conclude_context(f.main).unwrap();
            let out = f.tick().await;
            assert!(out.contains("nothing started") && out.contains("pending"), "{out}");
            assert!(f.env("BANTO_LAST_STATE").is_none(), "a refused wake recorded its state");
            assert!(f.env("BANTO_LAST_INFERENCE_EPOCH").is_none(), "a refused wake recorded its epoch");
            f.d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    /// A last wake in the future (a clock jump) holds the gates no longer than
    /// the wait itself.
    #[test]
    fn a_banto_tick_floors_a_future_last_wake() {
        crate::on_rc_thread(|| async {
            let mut f = banto_fixture().await;
            f.raise_ask("first");
            f.woke(-100_000);
            let out = f.tick().await;
            assert!(out.contains("elapsed=0s"), "{out}");
            let epoch: i64 = f.env("BANTO_LAST_INFERENCE_EPOCH").unwrap().parse().unwrap();
            assert!(epoch <= BantoFixture::now() + 1, "the future epoch stayed: {epoch}");
            f.d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    /// A change no wake reported stays unreported: with idle sweeps off, a
    /// non-urgent change reaches no model, so it is not marked seen.
    #[test]
    fn a_banto_tick_marks_a_state_seen_only_when_a_wake_reports_it() {
        crate::on_rc_thread(|| async {
            let mut f = banto_fixture().await;
            f.set_env("BANTO_IDLE_SWEEP", "0");
            f.woke(7200);
            for _ in 0..2 {
                let out = f.tick().await;
                assert!(out.contains("changed=1") && out.contains("quiet"), "{out}");
                assert!(f.env("BANTO_LAST_STATE").is_none(), "an unreported state was recorded");
            }
            assert_eq!(f.d.kernel_db().lock().context_turn_totals(f.main).unwrap(), Default::default());
            f.d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    /// When more topics changed than the cap, the prompt says so and gives the
    /// query for the rest, rather than consuming them unread.
    #[test]
    fn a_banto_tick_names_the_query_for_board_changes_beyond_its_cap() {
        crate::on_rc_thread(|| async {
            let mut f = banto_fixture().await;
            let name = rc_performer(&f.d, "banto");
            let hand = f.other_caller();
            for title in ["One", "Two", "Three"] {
                let r = f.d.dispatch(&argv(&["board", "post", &format!("{name}/{name}"), "--title", title, "body"]), &hand).await;
                assert!(r.is_ok(), "board post: {}", r.message());
            }
            tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
            f.set_env("BANTO_BOARD_LIMIT", "2");
            f.set_env("BANTO_BOARD_SEEN_EPOCH", &(BantoFixture::now() - 600).to_string());
            let out = f.tick().await;
            assert!(out.contains("board=2") && out.contains("waking"), "{out}");
            let prompts: Vec<String> = f.d.block_store().block_snapshots(f.main).unwrap().into_iter()
                .map(|b| b.content).filter(|c| c.contains("tick (urgent)")).collect();
            assert!(prompts.iter().any(|p| p.contains("kj board recent") && p.contains("--limit 500")), "{prompts:?}");
            f.d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    /// A tick that wakes banto for board activity advances the board cursor,
    /// so the same post does not wake it again.
    #[test]
    fn a_banto_tick_advances_the_board_cursor_when_it_wakes() {
        crate::on_rc_thread(|| async {
            let mut f = banto_fixture().await;
            let name = rc_performer(&f.d, "banto");
            let hand = f.other_caller();
            let r = f.d.dispatch(&argv(&["board", "post", &format!("{name}/{name}"), "--title", "Look here", "body"]), &hand).await;
            assert!(r.is_ok(), "board post: {}", r.message());

            // The cursor has whole-second resolution; leave the post in an earlier second than the wake.
            tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
            f.set_env("BANTO_BOARD_SEEN_EPOCH", &(BantoFixture::now() - 600).to_string());
            let out = f.tick().await;
            assert!(out.contains("board=1") && out.contains("waking"), "{out}");
            let seen: i64 = f.env("BANTO_BOARD_SEEN_EPOCH").unwrap().parse().unwrap();
            assert!(seen >= BantoFixture::now() - 5, "the cursor moved to now, was {seen}");
            let prompts: Vec<String> = f.d.block_store().block_snapshots(f.main).unwrap().into_iter()
                .map(|b| b.content).filter(|c| c.contains("tick (urgent)")).collect();
            assert!(prompts.iter().any(|p| p.contains("Look here")), "the wake prompt names the topic: {prompts:?}");

            f.woke(400);
            let out = f.tick().await;
            assert!(out.contains("board=0") && out.contains("urgent=0"), "the post is not news twice: {out}");

            let r = f.d.dispatch(&argv(&["board", "reply", &format!("{name}/{name}/look-here"), "more"]), &hand).await;
            assert!(r.is_ok(), "reply: {}", r.message());
            f.woke(70);
            let out = f.tick().await;
            assert!(out.contains("board=1") && out.contains("turn started"), "same topic, new post: {out}");

            f.d.kernel().shutdown_runtime_worker().await.unwrap();
        });
    }

    // ── Cold-cache attach tooltip (lib/attach/S20-cold-cache.kai) ─────────

    const COLD_CACHE_SCRIPT: &str = "/config/rc/lib/attach/S20-cold-cache.kai";

    async fn install_cold_cache_attach(d: &std::sync::Arc<KjDispatcher>) {
        let script = crate::seed_scripts::seed_body(COLD_CACHE_SCRIPT)
            .expect("the cold-cache tooltip ships under lib/attach");
        install_rc_script_file(d, "/config/rc/coldtest/attach/S20-cold-cache.kai", script).await;
    }

    fn cold_cache_context_models(
        d: &KjDispatcher, label: &str, idle_secs: i64, input_tokens: i64, cache_read: i64,
        slots: &[(&str, &str, &str)],
    ) -> ContextId {
        let ctx = register_context_with_models(d, Some(label), None, PrincipalId::new(), slots);
        perform_with_rc_dir(d, ctx, "coldtest");
        let now = kaijutsu_types::now_millis() as i64;
        d.kernel_db().lock().set_context_usage(&crate::kernel_db::ContextUsageRow {
            context_id: ctx,
            provider: "mock".into(),
            model: "mock-model".into(),
            input_tokens,
            output_tokens: 0,
            cache_read_tokens: cache_read,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            cache_ttl_secs: 0,
            updated_at: now - idle_secs * 1000,
        }).unwrap();
        ctx
    }

    fn cold_cache_context(
        d: &KjDispatcher, label: &str, idle_secs: i64, input_tokens: i64, cache_read: i64,
    ) -> ContextId {
        cold_cache_context_models(
            d, label, idle_secs, input_tokens, cache_read, &[("model", "mock", "mock-model")],
        )
    }

    async fn run_attach_lifecycle(d: &std::sync::Arc<KjDispatcher>, ctx: ContextId) {
        let caller = caller_with_context(ctx);
        let admission = admit(d, ctx);
        crate::rc::run(d, test_invocation("attach", &admission), &caller).await.unwrap();
    }

    fn cold_cache_cards(d: &KjDispatcher, ctx: ContextId) -> Vec<kaijutsu_types::BlockSnapshot> {
        d.block_store().block_snapshots(ctx).unwrap().into_iter()
            .filter(|b| b.kind == BlockKind::Notification && b.content.starts_with("Cold cache ·"))
            .collect()
    }

    /// Idle past two hours, the shipped attach tooltip lands as one ephemeral
    /// system notification: it names the idle age, token fill, last cache hit
    /// (no price row), and the copy/pasteable rotation/fork options. It stays
    /// out of model history and the script exits cleanly.
    #[test]
    fn the_cold_cache_attach_tooltip_fires_after_two_hours_and_stays_ephemeral() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            install_cold_cache_attach(&d).await;
            let ctx = cold_cache_context(&d, "cold-idle", 8000, 1000, 900);
            run_attach_lifecycle(&d, ctx).await;

            assert!(rc_errors(&d, ctx).is_empty(), "{:?}", rc_errors(&d, ctx));
            let cards = cold_cache_cards(&d, ctx);
            assert_eq!(cards.len(), 1, "one tooltip card: {cards:#?}");
            let card = &cards[0];
            assert_eq!(card.role, Role::System);
            assert_eq!(card.kind, BlockKind::Notification);
            assert!(card.ephemeral, "the tooltip renders on screen and stays out of model history");
            let text = &card.content;
            assert!(text.starts_with("Cold cache · 1000 tokens · idle 2h 13m\n"), "{text}");
            assert!(text.contains("Last cache hit: 90% (no price configured)"), "{text}");
            for option in [
                ":kj context rotate  (start a new conversation)",
                ":kj context rotate --handoff '<brief>'",
                ":kj context rotate --migrate --drop images,tool_results",
                ":kj context rotate --compact --keep 6",
                ":kj fork --drop tool_results --switch",
            ] {
                assert!(text.contains(option), "missing {option:?} in:\n{text}");
            }
            assert!(!crate::llm::hydrate::is_history_eligible(card), "an ephemeral tooltip never enters hydration");
            let run = find_run_for_context(&d, ctx, "attach").expect("attach run row");
            assert_eq!(run.outcome, Some(RcOutcome::Ok));
        });
    }

    /// Below both thresholds the tooltip stays silent. A heavy context
    /// (>= 150k tokens) fires after the 300 s cache window with the cold
    /// continue estimate, and both thresholds follow the context's
    /// KJ_COLD_CACHE_* env vars.
    #[test]
    fn the_cold_cache_attach_tooltip_honors_its_idle_and_heavy_thresholds() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            install_cold_cache_attach(&d).await;

            // 400 s idle with a small context: silent by default.
            let light = cold_cache_context(&d, "cold-light", 400, 1000, 0);
            run_attach_lifecycle(&d, light).await;
            assert!(cold_cache_cards(&d, light).is_empty(), "a small context inside 2h stays quiet");

            // 200k tokens at 400 s idle: the heavy branch fires. Price the
            // model at $3.00/M so the card carries the cold-continue estimate.
            let heavy = cold_cache_context(&d, "cold-heavy", 400, 200_000, 150_000);
            d.kernel_db().lock().insert_model_price(&crate::kernel_db::NewModelPrice {
                provider: "mock".into(), model: "mock-model".into(), effective_from: 0,
                input: 3_000_000, output: 0, cache_read: None, cache_write_5m: None, cache_write_1h: None,
                source: "test".into(), set_by: None,
            }).unwrap();
            run_attach_lifecycle(&d, heavy).await;
            let cards = cold_cache_cards(&d, heavy);
            assert_eq!(cards.len(), 1, "a heavy context past the cache window fires: {cards:#?}");
            let text = &cards[0].content;
            assert!(text.starts_with("Cold cache · 200000 tokens · idle 6m\n"), "{text}");
            assert!(text.contains("Continue cold: ~$0.60"), "{text}");
            assert!(text.contains("Distill rate (same tokens, input-only): ~$0.60"), "{text}");
            assert!(text.contains("Migrate: $0.00"), "{text}");

            // Raising the heavy threshold above this context's fill silences it.
            d.kernel_db().lock().set_context_env(heavy, "KJ_COLD_CACHE_HEAVY_TOKENS", "300000").unwrap();
            run_attach_lifecycle(&d, heavy).await;
            assert_eq!(cold_cache_cards(&d, heavy).len(), 1, "the env override raises the heavy threshold");

            // Lowering the idle threshold fires even a small context at 400 s.
            d.kernel_db().lock().set_context_env(light, "KJ_COLD_CACHE_IDLE_SECS", "300").unwrap();
            run_attach_lifecycle(&d, light).await;
            assert_eq!(cold_cache_cards(&d, light).len(), 1, "the env override lowers the idle threshold");
        });
    }

    /// Chat and distill estimates render independently: a priced distill slot
    /// is shown even when the chat model has no price, and the same-token
    /// distill estimate is labelled input-only. A context whose normalized
    /// gauge is absent has no last-call tokens, so its card says that instead
    /// of claiming no price is configured.
    #[test]
    fn the_cold_cache_attach_tooltip_renders_known_estimates_independently() {
        crate::on_rc_thread(|| async {
            let d = std::sync::Arc::new(test_dispatcher_rc().await);
            d.set_self_arc();
            install_cold_cache_attach(&d).await;

            // Distill priced, chat unpriced: show the distill input-rate
            // comparison and the $0 migrate, with no "no price configured".
            let distill_only = cold_cache_context_models(
                &d, "cold-distill-only", 8000, 200_000, 150_000,
                &[("model", "mock", "chat-unpriced"), ("distill", "mock", "distill-priced")],
            );
            d.kernel_db().lock().insert_model_price(&crate::kernel_db::NewModelPrice {
                provider: "mock".into(), model: "distill-priced".into(), effective_from: 0,
                input: 400_000, output: 0, cache_read: None, cache_write_5m: None, cache_write_1h: None,
                source: "test".into(), set_by: None,
            }).unwrap();
            run_attach_lifecycle(&d, distill_only).await;
            let cards = cold_cache_cards(&d, distill_only);
            assert_eq!(cards.len(), 1, "{cards:#?}");
            let text = &cards[0].content;
            assert!(text.contains("Distill rate (same tokens, input-only): ~$0.08"), "{text}");
            assert!(text.contains("Migrate: $0.00"), "{text}");
            assert!(!text.contains("Continue cold:"), "the chat model has no price: {text}");
            assert!(!text.contains("(no price configured)"), "a known estimate is shown: {text}");

            // Chat priced, distill unpriced: keep the chat estimate and omit
            // the unknown distill one.
            let chat_only = cold_cache_context_models(
                &d, "cold-chat-only", 8000, 200_000, 150_000,
                &[("model", "mock", "chat-priced"), ("distill", "mock", "distill-unpriced")],
            );
            d.kernel_db().lock().insert_model_price(&crate::kernel_db::NewModelPrice {
                provider: "mock".into(), model: "chat-priced".into(), effective_from: 0,
                input: 3_000_000, output: 0, cache_read: None, cache_write_5m: None, cache_write_1h: None,
                source: "test".into(), set_by: None,
            }).unwrap();
            run_attach_lifecycle(&d, chat_only).await;
            let cards = cold_cache_cards(&d, chat_only);
            assert_eq!(cards.len(), 1, "{cards:#?}");
            let text = &cards[0].content;
            assert!(text.contains("Continue cold: ~$0.60"), "{text}");
            assert!(!text.contains("Distill rate"), "the distill slot has no price: {text}");
            assert!(text.contains("Migrate: $0.00"), "{text}");
            assert!(!text.contains("(no price configured)"), "{text}");

            // Old chat turn, no normalized gauge: idle still fires, tokens are
            // unknown, and the card does not claim no price is configured.
            let no_gauge = register_context_with_model(
                &d, Some("cold-no-gauge"), None, PrincipalId::new(), &["model"],
            );
            perform_with_rc_dir(&d, no_gauge, "coldtest");
            let now = kaijutsu_types::now_millis() as i64;
            {
                let db = d.kernel_db().lock();
                let turn_id = kaijutsu_types::TurnId::new();
                db.begin_turn(&crate::kernel_db::TurnStart {
                    turn_id, context_id: no_gauge, performer: PrincipalId::new(), role: "model".into(),
                    provider: "mock".into(), model: "mock-model".into(), started_at: now - 8_000_000,
                }).unwrap();
                db.add_turn_usage(turn_id, crate::kernel_db::RawUsage { input: 1000, ..Default::default() }).unwrap();
                db.finish_turn(turn_id, now - 7_999_900, "end_turn").unwrap();
            }
            run_attach_lifecycle(&d, no_gauge).await;
            let cards = cold_cache_cards(&d, no_gauge);
            assert_eq!(cards.len(), 1, "{cards:#?}");
            let text = &cards[0].content;
            assert!(text.starts_with("Cold cache · tokens unknown · idle 2h 13m\n"), "{text}");
            assert!(text.contains("Cost estimate unavailable"), "{text}");
            assert!(!text.contains("no price configured"), "missing tokens are not a missing price: {text}");
        });
    }

    /// Nested RC invocations (`rc_depth >= 1`) must
    /// trampoline onto a fresh top-level `Burst` task instead of recursing
    /// inline inside the parent's `LocalSet` future, preserving the invoking
    /// `KjCaller` identity, `rc_depth`, cancellation propagation, and the
    /// `MAX_RC_DEPTH` recursion guard.
    #[test]
    fn nested_rc_chain_executes_flat_preserving_caller_depth_cancel_and_guard() {
        crate::spawn_kaish_thread("rc-trampoline", || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build current-thread runtime")
                .block_on(async {
                    let d = std::sync::Arc::new(test_dispatcher_persistent().await);
                    d.set_self_arc();
                    let principal = PrincipalId::new();
                    let reviewer = PrincipalId::new();
                    let session = kaijutsu_types::SessionId::new();
                    let tool_call = kaijutsu_types::BlockId::new(
                        ContextId::new(),
                        principal,
                        1,
                    );
                    let trace = crate::invocation::TraceContext {
                        traceparent: "00-11111111111111111111111111111111-2222222222222222-01".into(),
                        tracestate: "vendor=kj".into(),
                    };
                    let home = register_context(&d, Some("trampoline-home"), None, principal);
                    give_character(&d, &caller_with_context(home).with_actor(principal, Some(reviewer)));
                    let perf_name = rc_performer(&d, "trampoline");
                    install_rc_script_file(
                        &d,
                        "/config/rc/trampoline/create/S00-chain.kai",
                        &format!("kj context create {perf_name} --supervisor trampoline-home --name \"tramp-d$KJ_RC_DEPTH\"\n"),
                    )
                    .await;

                    let mut root_caller = KjCaller {
                        inv: crate::invocation::Invocation {
                            tool_call: Some(tool_call),
                            trace: trace.clone(),
                            ..crate::invocation::Invocation::new(principal, Some(home), session)
                                .with_actor(principal, Some(reviewer))
                        },
                        confirmed: true,
                        privileged: true,
                        cancel: tokio_util::sync::CancellationToken::new(),
                    };
                    // Root create runs at depth 0, chaining tramp-d1 -> d2 -> d3 -> d4 (guarded).
                    let d0 = register_context(&d, Some("tramp-d0"), Some(home), principal);
                    let perf_id = d.kernel_db().lock().get_character_by_name(&perf_name).unwrap().unwrap().principal_id;
                    d.kernel_db().lock().update_performer(d0, Some(perf_id)).unwrap();
                    let admission = admit(&d, d0);
                    let result = crate::rc::run(
                        &d,
                        RcInvocation::new("create", &admission, &root_caller.cancel),
                        &root_caller,
                    )
                    .await;
                    assert!(result.is_ok(), "root rc chain must succeed: {result:?}");

                    // Guard refusal at MAX_RC_DEPTH must hold.
                    let found_d4 = d.kernel_db().lock().find_context_by_label("tramp-d4").unwrap();
                    let deepest = match found_d4 {
                        Some(row) => row.context_id,
                        None => {
                            let d0_blocks = d.block_store().block_snapshots(d0).unwrap_or_default();
                            let d1_row = d.kernel_db().lock().find_context_by_label("tramp-d1").unwrap();
                            let d1_blocks = d1_row.map(|r| d.block_store().block_snapshots(r.context_id).unwrap_or_default());
                            let d2_row = d.kernel_db().lock().find_context_by_label("tramp-d2").unwrap();
                            let d2_blocks = d2_row.map(|r| d.block_store().block_snapshots(r.context_id).unwrap_or_default());
                            let d3_row = d.kernel_db().lock().find_context_by_label("tramp-d3").unwrap();
                            let d3_blocks = d3_row.map(|r| d.block_store().block_snapshots(r.context_id).unwrap_or_default());
                            panic!(
                                "tramp-d4 missing!\nd0={:?}\nd1={:?}\nd2={:?}\nd3={:?}",
                                d0_blocks.iter().map(|b| &b.content).collect::<Vec<_>>(),
                                d1_blocks.map(|bs| bs.iter().map(|b| b.content.clone()).collect::<Vec<_>>()),
                                d2_blocks.map(|bs| bs.iter().map(|b| b.content.clone()).collect::<Vec<_>>()),
                                d3_blocks.map(|bs| bs.iter().map(|b| b.content.clone()).collect::<Vec<_>>()),
                            );
                        }
                    };
                    let blocks = d.block_store().block_snapshots(deepest).unwrap();
                    assert!(
                        blocks.iter().any(|b| b.content.contains("rc depth limit exceeded")),
                        "tramp-d4 must carry the recursion-guard error block"
                    );
                    assert!(
                        d.kernel_db().lock().find_context_by_label("tramp-d5").unwrap().is_none(),
                        "tramp-d5 must never be created"
                    );

                    // Inspect every hop in the chain.
                    let probes = take_rc_probes_for_session(session);
                    assert_eq!(probes.len(), 5, "expected depths 0..=4, got {probes:#?}");
                    for probe in &probes {
                        assert_eq!(probe.caller_principal, principal);
                        assert_eq!(probe.caller_actor, principal);
                    }
                    // Direct depth=1 probe preserves full KjCaller (confirmed/privileged/trace/tool_call)
                    // AND runs on a fresh top-level task rather than inline on the parent task.
                    root_caller.inv.rc_depth = 1;
                    let direct = register_context(&d, Some("tramp-direct"), None, principal);
                    d.kernel_db().lock().update_performer(direct, Some(perf_id)).unwrap();
                    let direct_admission = admit(&d, direct);
                    let _ = RC_TASK_DEPTH
                        .scope(
                            0,
                            crate::rc::run(
                                &d,
                                RcInvocation::new("create", &direct_admission, &root_caller.cancel),
                                &root_caller,
                            ),
                        )
                        .await;
                    let direct_probes = take_rc_probes_for_session(session);
                    let hop1 = direct_probes
                        .iter()
                        .find(|p| p.context_id == direct)
                        .expect("direct depth=1 probe must be recorded");
                    assert_eq!(hop1.caller_principal, principal);
                    assert_eq!(hop1.caller_reviewer, Some(reviewer));
                    assert_eq!(hop1.caller_context, Some(home));
                    assert_eq!(hop1.caller_session, session);
                    assert!(hop1.caller_privileged);
                    assert!(hop1.caller_confirmed);
                    assert_eq!(hop1.caller_trace.traceparent, trace.traceparent);
                    assert_eq!(hop1.caller_trace.tracestate, trace.tracestate);
                    assert_eq!(hop1.caller_tool_call, Some(tool_call));

                    // Core assertion: every nested hop (rc_depth >= 1) must NOT inherit
                    // the parent's `RC_TASK_DEPTH` task-local (i.e. it trampolined onto a fresh
                    // top-level task instead of recursing inline on the parent future stack).
                    for nested in probes.iter().filter(|p| p.caller_rc_depth >= 1) {
                        assert_eq!(
                            nested.saw_parent_task_local, None,
                            "nested rc hop at depth {} must execute flat on a fresh top-level task, \
                             not inline inside parent task local {:?}",
                            nested.caller_rc_depth, nested.saw_parent_task_local
                        );
                    }
                    assert_eq!(
                        hop1.saw_parent_task_local, None,
                        "direct nested rc hop must execute flat on a fresh top-level task"
                    );

                    // Verify `Burst` dispatch counter observed the trampoline hops.
                    assert!(
                        d.kernel().runtime_queue_depths().burst.dispatched_total >= 5,
                        "expected at least 5 Burst dispatches (4 chain hops + 1 direct hop), got {:?}",
                        d.kernel().runtime_queue_depths().burst
                    );

                    d.kernel().shutdown_runtime_worker().await.unwrap();
                });
        })
        .expect("spawn rc-trampoline thread")
        .join()
        .expect("rc-trampoline thread panicked");
    }

    /// Canceling the parent token mid-run cancels the trampolined
    /// child `Burst` RC task and settles its `rc_runs` row; dropping the parent
    /// waiter future mid-await cancels the child via the drop guard with no
    /// orphan execution or unfinished `rc_runs` row.
    #[tokio::test]
    async fn nested_rc_trampoline_propagates_cancel_and_settles_on_waiter_drop() {
        let d = std::sync::Arc::new(test_dispatcher_persistent().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let home = register_context(&d, Some("cancel-home"), None, principal);
        give_character(&d, &caller_with_context(home).with_actor(principal, None));
        let perf_name = rc_performer(&d, "slowcancel");
        let perf_id = d.kernel_db().lock().get_character_by_name(&perf_name).unwrap().unwrap().principal_id;
        install_rc_script_file(
            &d,
            "/config/rc/slowcancel/create/S00-sleep.kai",
            "kj block create --role system --kind text --content started\nsleep 30\nkj block create --role system --kind text --content should-not-finish\n",
        )
        .await;

        // Case 1: cancel parent caller token mid-run.
        let ctx_cancel = register_context(&d, Some("tramp-cancel"), None, principal);
        d.kernel_db().lock().update_performer(ctx_cancel, Some(perf_id)).unwrap();
        let mut caller = KjCaller::new(
            crate::invocation::Invocation::new(principal, Some(home), kaijutsu_types::SessionId::new())
                .with_actor(principal, None),
        );
        caller.inv.rc_depth = 1;
        let admission = admit(&d, ctx_cancel);
        let cancel_token = caller.cancel.clone();
        let d_clone = d.clone();
        let run_handle = tokio::spawn(async move {
            crate::rc::run(
                &d_clone,
                RcInvocation::new("create", &admission, &caller.cancel),
                &caller,
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if d.block_store()
                    .block_snapshots(ctx_cancel)
                    .unwrap_or_default()
                    .iter()
                    .any(|b| b.content == "started")
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("child rc script must start before cancellation");
        cancel_token.cancel();
        let res = tokio::time::timeout(std::time::Duration::from_secs(5), run_handle)
            .await
            .expect("cancelled nested rc run must settle promptly")
            .unwrap();
        assert!(res.is_err(), "cancelled nested rc run must return Err: {res:?}");
        let blocks = d.block_store().block_snapshots(ctx_cancel).unwrap();
        assert!(
            !blocks.iter().any(|b| b.content == "should-not-finish"),
            "cancelled child script must not continue past sleep"
        );
        let run_row = find_run_for_context(&d, ctx_cancel, "create").expect("rc_runs row");
        assert!(run_row.finished_at.is_some(), "cancelled rc_runs row must finish cleanly");
        assert_eq!(run_row.outcome, Some(approval_ledger::types::RcOutcome::Failed));

        // Case 2: cancel `invocation.cancel` independently of `caller.cancel`.
        let ctx_inv_cancel = register_context(&d, Some("tramp-inv-cancel"), None, principal);
        d.kernel_db().lock().update_performer(ctx_inv_cancel, Some(perf_id)).unwrap();
        let mut inv_caller = KjCaller::new(
            crate::invocation::Invocation::new(principal, Some(home), kaijutsu_types::SessionId::new())
                .with_actor(principal, None),
        );
        inv_caller.inv.rc_depth = 1;
        let inv_cancel = tokio_util::sync::CancellationToken::new();
        let inv_cancel_trigger = inv_cancel.clone();
        let caller_cancel_check = inv_caller.cancel.clone();
        let inv_admission = admit(&d, ctx_inv_cancel);
        let d_inv = d.clone();
        let inv_handle = tokio::spawn(async move {
            crate::rc::run(
                &d_inv,
                RcInvocation::new("create", &inv_admission, &inv_cancel),
                &inv_caller,
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if d.block_store()
                    .block_snapshots(ctx_inv_cancel)
                    .unwrap_or_default()
                    .iter()
                    .any(|b| b.content == "started")
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("child rc script must start before invocation cancellation");
        inv_cancel_trigger.cancel();
        let inv_res = tokio::time::timeout(std::time::Duration::from_secs(5), inv_handle)
            .await
            .expect("invocation-cancelled nested rc run must settle promptly")
            .unwrap();
        assert!(inv_res.is_err(), "invocation-cancelled nested rc run must return Err: {inv_res:?}");
        assert!(!caller_cancel_check.is_cancelled(), "cancelling invocation.cancel must not cancel caller.cancel");
        let inv_blocks = d.block_store().block_snapshots(ctx_inv_cancel).unwrap();
        assert!(
            !inv_blocks.iter().any(|b| b.content == "should-not-finish"),
            "invocation-cancelled child script must not continue past sleep"
        );
        let inv_row = find_run_for_context(&d, ctx_inv_cancel, "create").expect("rc_runs row");
        assert!(inv_row.finished_at.is_some(), "invocation-cancelled rc_runs row must finish cleanly");
        assert_eq!(inv_row.outcome, Some(approval_ledger::types::RcOutcome::Failed));
        assert!(
            crate::runtime::admission::fence_actor(ctx_inv_cancel).is_ok(),
            "settled invocation-cancelled child must release its context admission fence"
        );

        // Case 3: drop the parent waiter future mid-await.
        let ctx_drop = register_context(&d, Some("tramp-drop"), None, principal);
        d.kernel_db().lock().update_performer(ctx_drop, Some(perf_id)).unwrap();
        let mut drop_caller = KjCaller::new(
            crate::invocation::Invocation::new(principal, Some(home), kaijutsu_types::SessionId::new())
                .with_actor(principal, None),
        );
        drop_caller.inv.rc_depth = 1;
        {
            let drop_admission = admit(&d, ctx_drop);
            let mut fut = Box::pin(crate::rc::run(
                &d,
                RcInvocation::new("create", &drop_admission, &drop_caller.cancel),
                &drop_caller,
            ));
            tokio::select! {
                res = &mut fut => panic!("slow rc script should not finish before drop: {res:?}"),
                _ = async {
                    loop {
                        if d.block_store()
                            .block_snapshots(ctx_drop)
                            .unwrap_or_default()
                            .iter()
                            .any(|b| b.content == "started")
                        {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                } => {}
            }
            // Dropping `fut` here triggers `CancelOnDrop`, and dropping
            // `drop_admission` leaves only the child's shared admission.
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(row) = find_run_for_context(&d, ctx_drop, "create")
                    && row.finished_at.is_some()
                    && d.kernel().runtime_queue_depths().burst.reserved == 0
                {
                    assert_eq!(row.outcome, Some(approval_ledger::types::RcOutcome::Failed));
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dropped parent waiter must cancel child, settle rc_runs, and release burst slot");
        assert!(
            crate::runtime::admission::fence_actor(ctx_drop).is_ok(),
            "dropped waiter child must release its context admission fence after settling"
        );
        assert_eq!(d.kernel().runtime_queue_depths().burst.reserved, 0);
        let drop_blocks = d.block_store().block_snapshots(ctx_drop).unwrap();
        assert!(
            !drop_blocks.iter().any(|b| b.content == "should-not-finish"),
            "dropped waiter must cancel child before script finishes"
        );
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }
