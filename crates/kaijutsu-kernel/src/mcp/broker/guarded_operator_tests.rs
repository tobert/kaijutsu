mod guarded_operator_tests {
    use super::*;
    use crate::execution::ProviderCommand;
    use approval_ledger::types::Origin;
    use kaijutsu_types::kaishd::{
        CommitEvidence, CommitFingerprint, CommitRequest, Hello, InspectCommitReply, RunKaishReply,
        RunOutcome, Termination, commit_message,
    };
    use tokio::time::timeout;

    // The gate trims its label, not the inspected source it must replay.
    const COMMIT: &str = "git -C 'repo' -C 'notes' commit -m 'Update notes' -m 'Record the staged changes.'\n";
    const HOOK: &str = "operator-commit-review";
    const MODE: &str = "kj.remote:mode";
    const ENV: &str = "FIXTURE_MODE";
    const FINGERPRINT: CommitFingerprint = CommitFingerprint { version: 1, digest: [0x61; 32] };
    const OUTPUT: &str = "Committed fixture notes\n";
    const EVIDENCE: &str = "fixture staged line only for inspection";
    const WAIT: Duration = Duration::from_secs(5);

    #[derive(Clone, Copy, Debug)]
    enum Change {
        None,
        Timeout,
        Environment,
        Directory,
        Policy,
        Boot,
        CrossOriginRetry,
        Readmission,
        RestartBeforeReceipt,
    }

    fn check_request(request: &CommitRequest, source: &str) {
        let run = &request.run;
        assert_eq!((run.workspace.as_str(), run.generation.as_str(), run.cwd.as_str()),
            ("project", "one", "checkout"));
        assert_eq!(run.program, source);
        assert_eq!(run.timeout_ms, 1234);
        assert!(!run.read_only && !run.background && run.stdin.is_none());
        assert!(run.env.iter().any(|var| var.name == ENV && var.value == "original"));
        assert_eq!(request.dirs.as_slice(), ["repo", "notes"]);
        assert_eq!(request.messages.as_slice(), ["Update notes", "Record the staged changes."]);
    }

    async fn submit_inspected(
        broker: &Broker, ctx: &CallContext, jobs: &mut tokio::sync::mpsc::Receiver<ProviderCommand>, source: &str,
    ) -> (McpResult<KernelToolResult>, String) {
        let mut call = kernel_shell_call(source);
        call.arguments["timeout_ms"] = json!(1234);
        let submit = broker.call_tool(call, ctx, CancellationToken::new());
        tokio::pin!(submit);
        let launch = tokio::select! {
            answered = &mut submit => panic!("commit was answered before inspection: {answered:?}"),
            job = timeout(WAIT, jobs.recv()) => job.expect("commit inspection did not arrive"),
        };
        let Some(ProviderCommand::InspectCommit { request, reply }) = launch else {
            panic!("expected typed inspection, not an execution request: {launch:?}");
        };
        check_request(&request, source);
        let message = commit_message(&request.messages).unwrap();
        let inspection_id = request.run.op_id;
        reply.send(Ok(InspectCommitReply::Inspected(CommitEvidence {
            fingerprint: FINGERPRINT,
            added: EVIDENCE.into(),
            message,
            remotes: String::new(),
            author_email: "author@example.com".into(),
            committer_email: "committer@example.com".into(),
        }))).unwrap();
        let result = timeout(WAIT, &mut submit).await.expect("detached commit call did not return");
        (result, inspection_id)
    }

    async fn assert_fresh_hook_ask(
        broker: &Broker, kernel: &crate::Kernel, ctx: &CallContext,
        jobs: &mut tokio::sync::mpsc::Receiver<ProviderCommand>, spent: &str,
    ) {
        let (result, _) = submit_inspected(broker, ctx, jobs, COMMIT).await;
        let error = result.expect_err("a fresh commit must wait for its own ask");
        assert!(error.is_refusal(RefusalKind::Pending), "a settled claim still holds a new submission: {error:?}");
        let db = kernel.kernel_db().lock();
        let asks = db.list_pending_asks().unwrap();
        let [ask] = asks.as_slice() else { panic!("expected exactly one fresh ask") };
        assert_eq!(ask.origin, Origin::Hook);
        assert_eq!(ask.exec_source.as_deref(), Some(COMMIT));
        assert_ne!(ask.request_id, spent);
        assert!(db.ask_redeemed(spent).unwrap());
        assert!(!db.ask_redeemed(&ask.request_id).unwrap());
        assert!(matches!(jobs.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)));
    }

    async fn operator_commit(change: Change) {
        use crate::runtime::completion_notice::{self, Source};
        let (broker, kernel, _kj, ctx, context, config, _authority, info, mut jobs) =
            setup_remote_shell_test("operator-commit", "[global]\nallow = [\"pwd\"]\n").await;
        {
            let db = kernel.kernel_db().lock();
            assert!(db.project_access(context).unwrap().is_none(), "exercise an explicit operator binding");
            assert_eq!(db.context_holder(context).unwrap(), Some(ctx.inv.actor_id));
            let binding = db.get_context_binding(context).unwrap().unwrap();
            assert!(binding.allows_tool(&InstanceId::new(Broker::SHELL_INSTANCE), Broker::SHELL_TOOL));
            assert!(binding.allows(&Capability::Exec));
            db.set_context_env(context, ENV, "original").unwrap();
        }
        push_shell_write_hook(&broker, HOOK, HookAction::Ask(AskSpec { description: None })).await;
        let (pending, inspection_id) = submit_inspected(&broker, &ctx, &mut jobs, COMMIT).await;
        let pending = pending.expect_err("commit must wait for its Hook ask");
        assert!(pending.is_refusal(RefusalKind::Pending), "{pending:?}");
        assert!(!pending.to_string().contains(EVIDENCE));
        let ask = {
            let db = kernel.kernel_db().lock();
            let asks = db.list_pending_asks().unwrap();
            let [ask] = asks.as_slice() else { panic!("expected exactly one Hook ask") };
            assert_eq!(ask.origin, Origin::Hook);
            assert_eq!(ask.exec_source.as_deref(), Some(COMMIT));
            let rows = db.ask_env(&ask.request_id).unwrap();
            assert!(rows.iter().all(|row| row.value.as_deref().is_none_or(|v| !v.contains(EVIDENCE))));
            let mode = rows.iter().find(|row| row.name == MODE).unwrap().value.as_deref().unwrap();
            let mode: serde_json::Value = serde_json::from_str(mode).unwrap();
            assert_eq!(mode["kind"], "guarded_commit");
            assert_eq!(mode["review"]["fingerprint"], json!(FINGERPRINT));
            ask.request_id.clone()
        };
        assert!(kernel.held_asks().holder(&ask).is_none());
        assert!(kernel.shell_operations().get_by_ask(&ask, context).unwrap().is_none(),
            "detached pickup must allocate a fresh receipt");
        assert!(jobs.try_recv().is_err(), "commit launched before approval");

        match change {
            Change::None | Change::CrossOriginRetry => {}
            Change::Readmission => {
                let db = kernel.kernel_db().lock();
                assert_eq!(db.conn_for_ledger().execute(
                    "UPDATE context_execution SET generation = 'two' WHERE context_id = ?1",
                    [context.as_bytes().as_slice()],
                ).unwrap(), 1);
            }
            Change::RestartBeforeReceipt => {
                let key = Source::Approval(ask.clone());
                {
                    let db = kernel.kernel_db().lock();
                    assert_eq!(answer_pending_ask_in(&db, true), ask);
                    // Seed the same durable cut as the worker's claim transaction,
                    // without publishing the answer for live pickup.
                    db.in_transaction(|db| {
                        assert!(db.redeem_ask(&ask)?);
                        completion_notice::reserve(db, &key, None)
                    }).unwrap();
                }
                let (retry, _) = submit_inspected(&broker, &ctx, &mut jobs, COMMIT).await;
                let error = retry.expect_err("a live reservation still owns the submission");
                assert!(error.is_refusal(RefusalKind::GateUnavailable) && error.to_string().contains(&ask), "{error:?}");
                assert!(kernel.kernel_db().lock().list_pending_asks().unwrap().is_empty());
                assert!(kernel.shell_operations().get_by_ask(&ask, context).unwrap().is_none());
                assert!(completion_notice::read(&kernel.kernel_db().lock(), &key).unwrap().unwrap().message.is_none());

                completion_notice::recover(&kernel).unwrap();
                let notice = completion_notice::read(&kernel.kernel_db().lock(), &key).unwrap().unwrap();
                assert!(!notice.resume_allowed);
                assert!(notice.message.unwrap().contains("Source was not run again"));
                assert_fresh_hook_ask(&broker, &kernel, &ctx, &mut jobs, &ask).await;
                timeout(WAIT, kernel.shutdown_runtime_worker()).await.expect("runtime worker did not stop").unwrap();
                return;
            }
            Change::Timeout => {
                let db = kernel.kernel_db().lock();
                let original = db.ask_env(&ask).unwrap().into_iter().find(|row| row.name == MODE).unwrap();
                let mut mode: serde_json::Value = serde_json::from_str(original.value.as_deref().unwrap()).unwrap();
                mode["timeout_ms"] = json!(2345);
                assert_eq!(db.conn_for_ledger().execute(
                    "UPDATE approval_env SET value = ?1 WHERE request_id = ?2 AND name = ?3",
                    rusqlite::params![mode.to_string(), ask, MODE],
                ).unwrap(), 1);
            }
            Change::Environment => kernel.kernel_db().lock().set_context_env(context, ENV, "changed").unwrap(),
            Change::Directory => kernel.kernel_db().lock().set_execution_rel_cwd(context, "other").unwrap(),
            Change::Policy => std::fs::write(config.path().join("commit-guard.kai"),
                "KJ_COMMIT_PRIVATE_PATTERNS=\"unlisted-fixture-marker\"\n").unwrap(),
            Change::Boot => {
                assert!(kernel.execution().detach(&info.binding.provider, info.attach_id, false));
                let (replacement, receiver) = timeout(WAIT, kernel.execution().register(info.binding.fingerprint.clone(), Hello {
                    protocol_major: kaijutsu_types::PROTOCOL_MAJOR,
                    provider: info.binding.provider.clone(), workspace: info.binding.workspace.clone(),
                    workspace_root: info.workspace_root.clone(), generation: info.binding.generation.clone(),
                    boot_id: [2; 16], conn_seq: 1, profile: info.profile,
                    max_concurrent_ops: info.max_concurrent_ops, confinement_backend: info.confinement_backend.clone(),
                    label: info.label.clone(),
                })).await.expect("replacement provider registration stalled").unwrap();
                assert_eq!(replacement.binding, info.binding);
                assert_ne!(replacement.boot_id, info.boot_id);
                jobs = receiver;
            }
        }

        assert_eq!(answer_pending_ask(kernel.kernel_db().clone(), true), ask);
        crate::kj::gate::announce_ledger_change(kernel.kernel_db(), kernel.ledger_flows());
        if matches!(change, Change::Readmission) {
            let key = Source::Approval(ask.clone());
            let no_run = timeout(WAIT, async {
                loop {
                    if let Some(message) = completion_notice::read(&kernel.kernel_db().lock(), &key).unwrap()
                        .and_then(|notice| notice.message)
                    {
                        return message;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            });
            let message = tokio::select! {
                biased;
                job = jobs.recv() => panic!("a changed admission launched provider work: {job:?}"),
                result = no_run => result.expect("changed admission did not record its refusal"),
            };
            assert!(message.contains("provider binding changed since admission"), "{message}");
            assert!(kernel.shell_operations().get_by_ask(&ask, context).unwrap().is_none());
            {
                let db = kernel.kernel_db().lock();
                assert!(db.ask_redeemed(&ask).unwrap());
                assert_eq!(db.conn_for_ledger().execute(
                    "UPDATE context_execution SET generation = ?1 WHERE context_id = ?2",
                    rusqlite::params![info.binding.generation, context.as_bytes().as_slice()],
                ).unwrap(), 1);
            }
            assert_fresh_hook_ask(&broker, &kernel, &ctx, &mut jobs, &ask).await;
            timeout(WAIT, kernel.shutdown_runtime_worker()).await.expect("runtime worker did not stop").unwrap();
            return;
        }

        let settled = wait_for_settled_ask(&kernel, &ask, context);
        if matches!(change, Change::None | Change::CrossOriginRetry) {
            let launch = timeout(WAIT, jobs.recv()).await.expect("no approved guarded launch");
            let Some(ProviderCommand::RunGuardedCommit { request, expected_fingerprint, reply }) = launch else {
                panic!("approved commit must use typed guarded execution, not {launch:?}");
            };
            check_request(&request, COMMIT);
            assert_eq!(expected_fingerprint, FINGERPRINT);
            assert_ne!(request.run.op_id, inspection_id, "the guarded run owns a new operation");

            let cross_origin = if matches!(change, Change::CrossOriginRetry) {
                assert!(kernel.kernel_db().lock().ask_redeemed(&ask).unwrap());
                assert!(kernel.shell_operations().get_by_ask(&ask, context).unwrap().unwrap().completed_at.is_none());
                broker.hooks().write().await.pre_call.entries.retain(|entry| entry.id != hook_id(HOOK));
                let (retry, _) = submit_inspected(&broker, &ctx, &mut jobs, COMMIT.trim()).await;
                let pending = kernel.kernel_db().lock().list_pending_asks().unwrap();
                let no_launch = matches!(jobs.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty));
                Some((retry, pending, no_launch))
            } else {
                None
            };
            reply.send(Ok(RunKaishReply::Completed(RunOutcome {
                exit_code: 0, termination: Termination::Normal, stdout: OUTPUT.as_bytes().into(), stderr: Vec::new(),
                data_json: None, content_type: None, cwd: request.run.cwd.clone(), truncated: false,
                duration_us: 10, source_head: None,
            }))).unwrap();
            let state = settled.await;
            assert_eq!(state.receipt.operation_id, request.run.op_id);
            assert_eq!(state.receipt.ask_id.as_deref(), Some(ask.as_str()));
            let envelope = state.envelope.unwrap();
            assert_eq!(envelope.exit_code, Some(0));
            assert_eq!(envelope.stdout, OUTPUT);
            if let Some((retry, pending, no_launch)) = cross_origin {
                let error = retry.expect_err("the trimmed retry must not run alongside the first commit");
                assert!(no_launch, "the trimmed retry launched a second operation");
                assert!(pending.is_empty(), "the trimmed ShellGate retry opened another ask while the Hook claim owned the run");
                assert!(error.is_refusal(RefusalKind::GateUnavailable) && error.to_string().contains(&ask), "{error:?}");
            }

            let (result, plain) = tokio::join!(
                timeout(WAIT, broker.call_tool(kernel_shell_call("pwd"), &ctx, CancellationToken::new())),
                respond_to_remote_shell(&mut jobs),
            );
            assert!(!result.expect("plain command stalled").unwrap().is_error);
            assert_eq!(plain.program, "pwd", "reusing the caller must not carry a commit review");
        } else {
            let state = tokio::select! {
                biased;
                launch = jobs.recv() => panic!("provider received work after {change:?}: {launch:?}"),
                state = settled => state,
            };
            let envelope = state.envelope.unwrap();
            assert!(envelope.is_error() && envelope.exit_code.is_none(), "{change:?}: {envelope:?}");
            assert!(!format!("{envelope:?}").contains(EVIDENCE));
        }
        {
            let db = kernel.kernel_db().lock();
            assert!(db.ask_redeemed(&ask).unwrap());
            assert!(db.list_pending_asks().unwrap().is_empty());
        }
        assert!(matches!(jobs.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)),
            "no duplicate launch or raw fallback");
        timeout(WAIT, kernel.shutdown_runtime_worker()).await.expect("runtime worker did not stop").unwrap();
    }

    #[tokio::test]
    async fn operator_hook_commit_runs_reviewed_once_after_detached_pickup() {
        operator_commit(Change::None).await;
    }

    #[tokio::test]
    async fn active_hook_commit_blocks_trimmed_shell_gate_retry() {
        operator_commit(Change::CrossOriginRetry).await;
    }

    #[tokio::test]
    async fn stale_unlinked_commit_claim_does_not_hold_new_ask() {
        operator_commit(Change::Readmission).await;
    }

    #[tokio::test]
    async fn recovered_commit_claim_without_receipt_does_not_hold_new_ask() {
        operator_commit(Change::RestartBeforeReceipt).await;
    }

    #[tokio::test]
    async fn operator_hook_commit_refuses_changed_pending_inputs() {
        for change in [Change::Timeout, Change::Environment, Change::Directory, Change::Policy, Change::Boot] {
            operator_commit(change).await;
        }
    }
}
