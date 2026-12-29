//! Creating a context over the wire goes through `kj context create`, run
//! from an existing context that becomes the parent (`docs/character.md`,
//! "Bootstrap: the person creates themself"). There is no `createContext`
//! RPC.

use crate::common;
use common::*;

use kaijutsu_client::{ParentSource, choose_parent, context_create_argv, context_id_from_create_result};
use kaijutsu_server::SshServerConfig;

#[test]
fn a_context_created_through_kj_is_parented_by_the_context_it_runs_from() {
    run_local(|| async {
        let (addr, kernel) = start_server_with_kernel_handle().await;
        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();

        let contexts = kj.list_contexts().await.unwrap();
        let parent = choose_parent(None, &contexts).expect("the ephemeral kernel has one root context");
        assert_eq!(parent.label, SshServerConfig::EPHEMERAL_ROOT);
        assert_eq!(parent.source, ParentSource::OnlyRoot);

        let parent_blocks = kernel.documents.block_snapshots(parent.context_id).unwrap().len();
        let result = kj
            .execute_kj_quiet(parent.context_id, &context_create_argv("lane", PERFORMER, None))
            .await
            .unwrap();
        let lane = context_id_from_create_result(&result).expect("kj context create succeeds");

        let root = kernel.kernel_db.lock().get_character_by_name(SshServerConfig::EPHEMERAL_ROOT).unwrap().unwrap();
        let row = kernel.kernel_db.lock().get_context(lane).unwrap().unwrap();
        assert_eq!(row.forked_from, Some(parent.context_id));
        assert_eq!(row.created_by, root.principal_id);
        assert_eq!(kernel.kernel_db.lock().supervisor_of(lane).unwrap(), Some(parent.context_id), "the context it was created from is its senpai");
        let performer = kernel.kernel_db.lock().get_character_by_name(PERFORMER).unwrap().unwrap();
        assert_eq!(row.performer, Some(performer.principal_id), "the context is performed by the named character");
        let db = kernel.kernel_db.lock();
        let character = db.context_character(lane).unwrap().expect("the new context has a context character");
        assert_eq!(character.principal_id, performer.principal_id);
        assert_eq!(character.supervisor_ctx, Some(parent.context_id), "its senpai is the context it was created from");
        drop(db);
        assert_eq!(
            kernel.documents.block_snapshots(parent.context_id).unwrap().len(),
            parent_blocks,
            "a quiet create authors no blocks in the parent"
        );
    });
}

#[test]
fn list_contexts_tracks_an_accepted_turn_without_a_running_block() {
    run_local(|| async {
        let (addr, kernel) = start_server_with_mock_llm_kernel_handle().await;
        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        let context = create_context(&kj, "active-turn").await.unwrap();
        let lease = kernel.kernel.turns().begin(context);
        let in_flight = || async {
            kj.list_contexts().await.unwrap().iter().find(|c| c.id == context).unwrap().hud.turn_in_flight
        };
        assert!(in_flight().await);
        drop(lease);
        assert!(!in_flight().await);
    });
}

#[test]
fn list_contexts_reports_effort_copied_into_each_model_slot() {
    run_local(|| async {
        let (addr, server) = start_server_with_mock_llm_kernel_handle().await;
        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        let root = choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap().context_id;
        let unset = create_context(&kj, "unset").await.unwrap();
        let defaults = ["backend", "model", "set", "mock", "mock-model", "--effort", "low"].map(String::from);
        let result = kj.execute_kj_quiet(root, &defaults).await.unwrap();
        assert_eq!(result.exit_code, 0, "{}", result.stderr);
        let inherited = create_context(&kj, "inherited").await.unwrap();
        let config = ["character", "model", "set", PERFORMER, "mock/mock-model", "--max-tokens", "4096", "--effort", "high"].map(String::from);
        let result = kj.execute_kj_quiet(root, &config).await.unwrap();
        assert_eq!(result.exit_code, 0, "{}", result.stderr);
        let explicit = create_context(&kj, "explicit").await.unwrap();
        let copy = ["character", "create", "--from", PERFORMER, "second-reader"].map(String::from);
        let result = kj.execute_kj_quiet(root, &copy).await.unwrap();
        assert_eq!(result.exit_code, 0, "{}", result.stderr);
        common::seed_character_authority(&server, "second-reader", "coder");
        let copied = create_context_as(&kj, "copied", "second-reader").await.unwrap();

        let contexts = kj.list_contexts().await.unwrap();
        let effort = |id| contexts.iter().find(|c| c.id == id).unwrap().hud.model_effort.as_deref();
        assert_eq!(effort(root), None);
        assert_eq!(effort(unset), None);
        assert_eq!(effort(inherited), Some("low"));
        assert_eq!(effort(explicit), Some("high"));
        assert_eq!(effort(copied), Some("high"));
        assert_eq!(contexts.iter().find(|c| c.id == copied).unwrap().performer.as_deref(), Some("second-reader"));
    });
}

#[test]
fn only_backends_that_send_an_output_limit_require_max_tokens() {
    use kaijutsu_kernel::kernel_db::BackendRow;
    use kaijutsu_types::{BackendId, PrincipalId};

    run_local(|| async {
        let (addr, kernel) = start_server_with_kernel_handle().await;
        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        let parent = choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap().context_id;

        for binding in ["model", "slot"] {
            let argv = ["character", binding, "set", "--help"].map(String::from);
            let help = kj.execute_kj_quiet(parent, &argv).await.unwrap();
            assert_eq!(help.exit_code, 0, "{}", help.stderr);
            assert!(help.stdout.contains("ChatGPT ignores this setting"), "{}", help.stdout);
        }

        for kind in ["openai", "chatgpt"] {
            let model = "plan-model";
            let backend_model = format!("test-{kind}/{model}");
            kernel.kernel_db.lock().upsert_backend(&BackendRow {
                backend_id: BackendId::new(),
                name: format!("test-{kind}"),
                kind: kind.into(),
                base_url: None,
                api_key_env: None,
                api_key_file: None,
                key_optional: false,
                request_timeout_secs: None,
                idle_timeout_secs: None,
                max_concurrent: None,
                created_at: 0,
                created_by: PrincipalId::system(),
            }).unwrap();
            for binding in [vec!["model", "set", PERFORMER], vec!["slot", "set", PERFORMER, "image"]] {
                let argv = ["character"].into_iter().chain(binding).chain([backend_model.as_str()]).map(String::from).collect::<Vec<_>>();
                let set = kj.execute_kj_quiet(parent, &argv).await.unwrap();
                assert_eq!(set.exit_code, 0, "{}", set.stderr);
                assert_eq!(set.stdout.contains("WARN: no max_tokens"), kind == "openai", "{}", set.stdout);
            }

            let label = format!("no-limit-{kind}");
            let result = kj.execute_kj_quiet(parent, &context_create_argv(&label, PERFORMER, None)).await.unwrap();
            let created = context_id_from_create_result(&result);
            if kind == "openai" {
                let error = created.expect_err("OpenAI API requests need an output limit");
                assert!(error.contains("no max_tokens"), "{error}");
                assert!(!kj.list_contexts().await.unwrap().iter().any(|ctx| ctx.label == label));
                continue;
            }

            let lane = created.unwrap_or_else(|error| panic!("ChatGPT plan creation failed: {error}"));
            let info = kj.execute_kj_quiet(lane, &["context".into(), "info".into()]).await.unwrap();
            assert_eq!(info.exit_code, 0, "{}", info.stderr);
            assert!(info.stdout.contains("test-chatgpt/plan-model"), "{}", info.stdout);
            let db = kernel.kernel_db.lock();
            for role in ["model", "distill", "image"] {
                let slot = db.context_slot(lane, role).unwrap().unwrap();
                assert_eq!(slot.model, model);
                assert_eq!(slot.max_tokens, None);
            }
        }
    });
}

#[test]
fn a_duplicate_label_is_refused_with_a_label_conflict() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        let parent = choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap();

        let first = kj.execute_kj_quiet(parent.context_id, &context_create_argv("dup", PERFORMER, None)).await.unwrap();
        context_id_from_create_result(&first).expect("first create succeeds");
        let second = kj.execute_kj_quiet(parent.context_id, &context_create_argv("dup", PERFORMER, None)).await.unwrap();
        let error = context_id_from_create_result(&second).expect_err("a live label cannot be reused");
        assert!(error.contains("label conflict"), "clients retry on this text: {error}");
    });
}

#[test]
fn contexts_archive_and_restore_without_a_deletion_command() {
    run_local(|| async {
        let (addr, kernel) = start_server_with_kernel_handle().await;
        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        let parent = choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap().context_id;
        let target = create_context(&kj, "retained-history").await.unwrap();
        let before = kj.get_blocks(target, &kaijutsu_types::BlockQuery::All).await.unwrap();
        assert!(!before.is_empty(), "created contexts must have instructions to retain");
        for verb in ["remove", "rm"] {
            let result = kj.execute_kj_quiet(parent, &["context".into(), verb.into(), target.to_hex(), "--confirm".into()]).await.unwrap();
            assert_ne!(result.exit_code, 0, "{verb} must not delete history");
            assert!(result.stderr.contains("unrecognized subcommand"), "{}", result.stderr);
        }
        let help = kj.execute_kj_quiet(parent, &["context".into(), "--help".into()]).await.unwrap();
        assert_eq!(help.exit_code, 0, "{}", help.stderr);
        println!("{}", help.stdout);
        assert!(!help.stdout.lines().any(|line| line.trim_start().starts_with("remove ")));
        for args in [vec!["context", "archive", "--help"], vec!["doc", "delete", "--help"]] {
            let help = kj.execute_kj_quiet(parent, &args.into_iter().map(String::from).collect::<Vec<_>>()).await.unwrap();
            assert_eq!(help.exit_code, 0, "{}", help.stderr);
            println!("{}", help.stdout);
        }
        let archive = kj.execute_kj_quiet(parent, &["context".into(), "archive".into(), target.to_hex(), "--confirm".into()]).await.unwrap();
        assert_eq!(archive.exit_code, 0, "{}", archive.stderr);
        assert!(kernel.kernel_db.lock().get_context(target).unwrap().unwrap().is_archived());
        let delete = kj.execute_kj_quiet(parent, &["doc".into(), "delete".into(), target.to_hex(), "--confirm".into()]).await.unwrap();
        assert_ne!(delete.exit_code, 0);
        assert!(delete.stderr.contains("archive"), "{}", delete.stderr);
        let retained = kj.get_blocks(target, &kaijutsu_types::BlockQuery::All).await.unwrap();
        assert_eq!(retained.iter().map(|b| (&b.id, &b.content)).collect::<Vec<_>>(), before.iter().map(|b| (&b.id, &b.content)).collect::<Vec<_>>());
        let restore = kj.execute_kj_quiet(parent, &["context".into(), "promote".into(), target.to_hex()]).await.unwrap();
        assert_eq!(restore.exit_code, 0, "{}", restore.stderr);
        assert!(!kernel.kernel_db.lock().get_context(target).unwrap().unwrap().is_archived());
        let file = kj.execute_kj_quiet(parent, &["doc".into(), "create".into(), "--kind".into(), "file".into()]).await.unwrap();
        assert_eq!(file.exit_code, 0, "{}", file.stderr);
        let file = kaijutsu_types::ContextId::parse(file.data.as_ref().unwrap()[0].as_str().unwrap()).unwrap();
        let deleted = kj.execute_kj_quiet(parent, &["doc".into(), "delete".into(), file.to_hex(), "--confirm".into()]).await.unwrap();
        assert_eq!(deleted.exit_code, 0, "{}", deleted.stderr);
        assert!(kernel.kernel_db.lock().get_document(file).unwrap().is_none());
        assert!(!kernel.documents.contains(file));
        kernel.kernel.shutdown_runtime_worker().await.unwrap();
    });
}
