mod guarded_commit_tests {
    use super::*;
    use approval_ledger::types::Origin;
    use kaijutsu_types::kaishd::{Hello, Profile};

    const COMMIT: &str = "git commit -m 'update note'";
    const HOOK: &str = "review-commit-fixture";
    const MODE: &str = "kj.remote:mode";

    #[derive(Clone, Copy, Debug)]
    enum RecordedMode {
        LegacyForeground,
        Missing,
        GuardedWithoutReview,
        MalformedReview,
        Duplicate,
    }

    async fn assert_commit_ask_cannot_run(origin: Origin, cases: &[RecordedMode]) {
        let name = "guarded-commit-fixture";
        let (broker, kernel, kj, _gate_dir) = wired_kaish_broker_with_gate_toml(
            name, "[global]\nallow = [\"pwd\"]\n",
        ).await;
        kernel.register_builtin_mcp_servers(kernel.blocks().clone(), kernel.file_cache().clone(), None, kernel.kernel_db().clone())
            .await.unwrap();
        let ctx = approval_call_context(&kj, name);
        let context = ctx.inv.context_id.unwrap();
        let _authority_dir = grant_shell_authority_with_exec_for_test(&kernel, &broker, &ctx, name, true).await;
        match kernel.blocks().create_document(context, DocKind::Conversation, None) {
            Ok(()) | Err(crate::block_store::BlockStoreError::DocumentAlreadyExists(_)) => {}
            Err(error) => panic!("create fixture document: {error}"),
        }
        let (info, mut jobs) = kernel.execution().register("fixture-key".into(), Hello {
            protocol_major: kaijutsu_types::PROTOCOL_MAJOR,
            provider: "fixture-key".into(),
            workspace: "project".into(),
            workspace_root: "/work/provider".into(),
            generation: "one".into(),
            boot_id: [1; 16],
            conn_seq: 1,
            profile: Profile::Exec,
            max_concurrent_ops: 4,
            confinement_backend: "fixture".into(),
            label: None,
        }).await.unwrap();
        {
            let db = kernel.kernel_db().lock();
            db.insert_execution_binding(context, &info.binding).unwrap();
            db.set_execution_rel_cwd(context, "checkout").unwrap();
        }
        if origin == Origin::Hook {
            push_shell_write_hook(&broker, HOOK, HookAction::Ask(AskSpec { description: None })).await;
        }
        kernel.start_approval_delivery().unwrap();

        let mut commit_call = kernel_shell_call(COMMIT);
        commit_call.arguments["timeout_ms"] = json!(1234);
        let commit = if origin == Origin::Hook {
            crate::kj::hook_gate::build_hook_gate_spec(HOOK, "review commit".into(), &commit_call)
        } else {
            crate::kj::shell_gate::build_shell_gate_spec(COMMIT).unwrap()
        };
        let [statement] = commit.statements.as_slice() else { panic!("expected one commit statement") };
        let digest = crate::kj::gate::statement_digest(origin, &statement.rendered);
        for (index, mode) in cases.iter().enumerate() {
            // Open an ask through the real broker for a plain workspace command.
            // Then seed the old commit row at rest: a new commit call cannot
            // create this legacy evidence once PreCall requires inspection.
            let mut call = kernel_shell_call(&format!("echo 'fixture {index}'"));
            call.arguments["timeout_ms"] = json!(1234);
            let pending = broker.call_tool(call, &ctx, CancellationToken::new()).await;
            let ask = {
                let db = kernel.kernel_db().lock();
                let conn = db.conn_for_ledger();
                let asks = approval_ledger::ask::list_pending(conn).unwrap();
                let [ask] = asks.as_slice() else { panic!("expected one pending ask: {pending:?}") };
                assert_eq!(ask.origin, origin);
                let id = &ask.request_id;
                assert_eq!(conn.execute(
                    "UPDATE approvals SET exec_source = ?1, authorized_label = ?2 WHERE request_id = ?3",
                    rusqlite::params![COMMIT, commit.authorized_label, id],
                ).unwrap(), 1);
                conn.execute(
                    "INSERT OR IGNORE INTO approval_statements (statement_digest, rendered, statement_kind, has_free_vars)
                     VALUES (?1, ?2, ?3, 0)",
                    rusqlite::params![digest, statement.rendered, statement.statement_kind],
                ).unwrap();
                assert_eq!(conn.execute(
                    "UPDATE approval_ask_statements SET statement_digest = ?1 WHERE request_id = ?2",
                    rusqlite::params![digest, id],
                ).unwrap(), 1);
                match mode {
                    RecordedMode::LegacyForeground => {
                        let stored: String = conn.query_row(
                            "SELECT value FROM approval_env WHERE request_id = ?1 AND name = ?2",
                            rusqlite::params![id, MODE], |row| row.get(0),
                        ).unwrap();
                        assert_eq!(serde_json::from_str::<serde_json::Value>(&stored).unwrap(),
                            json!({"kind": "foreground", "timeout_ms": 1234}));
                    }
                    RecordedMode::Missing => {
                        assert_eq!(conn.execute(
                            "DELETE FROM approval_env WHERE request_id = ?1 AND name = ?2",
                            rusqlite::params![id, MODE],
                        ).unwrap(), 1);
                    }
                    RecordedMode::GuardedWithoutReview | RecordedMode::MalformedReview => {
                        let value = if matches!(mode, RecordedMode::GuardedWithoutReview) {
                            r#"{"kind":"guarded_commit","timeout_ms":1234}"#
                        } else {
                            r#"{"kind":"guarded_commit","timeout_ms":1234,"review":{"fingerprint":"not a fingerprint"}}"#
                        };
                        assert_eq!(conn.execute(
                            "UPDATE approval_env SET value = ?1 WHERE request_id = ?2 AND name = ?3",
                            rusqlite::params![value, id, MODE],
                        ).unwrap(), 1);
                    }
                    RecordedMode::Duplicate => {
                        assert_eq!(conn.execute(
                            "INSERT INTO approval_env (request_id, seq, name, value)
                             SELECT request_id, (SELECT max(seq) + 1 FROM approval_env WHERE request_id = ?1), name, value
                             FROM approval_env WHERE request_id = ?1 AND name = ?2",
                            rusqlite::params![id, MODE],
                        ).unwrap(), 1);
                    }
                }
                id.clone()
            };
            assert!(kernel.held_asks().holder(&ask).is_none(), "exercise detached pickup");
            assert!(matches!(jobs.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)),
                "provider received work before the answer");
            assert_eq!(answer_pending_ask(kernel.kernel_db().clone(), true), ask);
            crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());

            let settled = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(state) = kernel.shell_operations().get_by_ask(&ask, context).unwrap()
                        && state.completed_at.is_some()
                    {
                        break state;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            });
            let state = tokio::select! {
                biased;
                launch = jobs.recv() => match launch {
                    Some(crate::execution::ProviderCommand::RunKaish { request, .. }) => {
                        assert_eq!(request.program, COMMIT);
                        panic!("approved commit reached ordinary RunKaish without a valid review: {origin:?}, {mode:?}");
                    }
                    Some(_) => panic!("provider received work for an unreviewed commit: {origin:?}, {mode:?}"),
                    None => panic!("fixture provider disconnected"),
                },
                state = settled => state.expect("the unrunnable approval did not settle"),
            };
            let envelope = state.envelope.expect("not-run envelope");
            assert!(envelope.is_error());
            assert!(envelope.exit_code.is_none());
            assert!(kernel.kernel_db().lock().ask_redeemed(&ask).unwrap());
            assert!(matches!(jobs.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)));
        }
        kernel.shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn legacy_shell_gate_commit_approval_does_not_launch() {
        assert_commit_ask_cannot_run(Origin::ShellGate, &[RecordedMode::LegacyForeground]).await;
    }

    #[tokio::test]
    async fn legacy_hook_commit_approval_does_not_launch() {
        assert_commit_ask_cannot_run(Origin::Hook, &[RecordedMode::LegacyForeground]).await;
    }

    #[tokio::test]
    async fn invalid_guarded_commit_approval_modes_do_not_launch() {
        let modes = [RecordedMode::Missing, RecordedMode::GuardedWithoutReview,
            RecordedMode::MalformedReview, RecordedMode::Duplicate];
        for origin in [Origin::ShellGate, Origin::Hook] {
            assert_commit_ask_cannot_run(origin, &modes).await;
        }
    }
}
