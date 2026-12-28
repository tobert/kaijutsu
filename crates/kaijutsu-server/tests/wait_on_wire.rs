use crate::actor_delivery_wire::command;
use crate::common::*;
use approval_ledger::types::{NewAsk, Origin};
use kaijutsu_kernel::kernel_db::TurnStart;
use kaijutsu_types::TurnId;
use serde_json::json;
use std::time::Duration;

#[test]
fn wait_on_actor_snapshot_over_rpc() {
    run_local(|| async {
        let (addr, server) = start_server_with_mock_llm_kernel_handle().await;
        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap().context_id;
        let worker = create_context(&kj, "worker").await.unwrap();
        let grandchild = create_context(&kj, "grandchild").await.unwrap();
        command(&kj, root, &["context", "set", "worker", "--supervisor", "."]).await;
        command(&kj, root, &["context", "set", "grandchild", "--supervisor", "worker"]).await;
        let snapshot = command(&kj, root, &["wait", "--on", "@actors", "--timeout", "0"]).await.unwrap();
        assert_eq!(snapshot["status"], "snapshot");
        assert_eq!(snapshot["matches"], json!([]));
        assert!(snapshot["cursor"].is_string());

        let (path, reviewer, performer) = {
            let db = server.kernel_db.lock();
            (db.file_path().unwrap(), db.context_holder(root).unwrap().unwrap(), db.context_holder(worker).unwrap().unwrap())
        };
        let ledger = rusqlite::Connection::open(path).unwrap();
        let ask = |context: kaijutsu_types::ContextId| approval_ledger::ask::create_ask(&ledger, &NewAsk {
            context_id: context.as_bytes().to_vec(), actor_id: performer.as_bytes().to_vec(),
            reviewer_id: reviewer.as_bytes().to_vec(), principal_id: performer.as_bytes().to_vec(),
            origin: Origin::ShellGate, instance: None, tool: None, hook_id: None,
            description: "fixture ask body".into(), statements: vec![], authorized_label: None,
            rc_run_id: None, expires_at: None, options: vec![], signals: vec![], cwd: None,
            exec_source: None, exec_stdin: None, continuation_epoch: None, env: vec![],
        }).unwrap();
        let other = ask(grandchild);
        let asks: Vec<_> = (0..21).map(|_| ask(worker)).collect();
        let at = kaijutsu_types::now_millis() as i64;
        let turn = |turn_id: TurnId, role: &str, stop, started_at| {
            let db = server.kernel_db.lock();
            db.begin_turn(&TurnStart { turn_id, context_id: worker, performer, role: role.into(),
                provider: "mock".into(), model: "mock-model".into(), started_at }).unwrap();
            db.finish_turn(turn_id, started_at + 1, stop).unwrap();
            turn_id.to_hex()
        };
        turn(TurnId::new(), "model", "end_turn", at);
        turn(TurnId::new(), "distill", "failed", at + 1);
        let response = kj.execute_kj_quiet(root, &["wait", "--on", "@actors:attention", "--since",
            snapshot["cursor"].as_str().unwrap(), "--timeout", "0"].map(String::from)).await.unwrap();
        assert_eq!(response.exit_code, 0, "{}", response.stderr);
        for id in &asks {
            assert!(response.stdout.contains(&format!("{} pending_ask {id}", worker.to_hex())), "{}", response.stdout);
        }
        assert!(!response.stdout.contains(&other) && !response.stdout.contains("fixture ask body"));
        let resumed = response.data.unwrap();
        assert_eq!(resumed["status"], "matched");
        let rows = resumed["matches"].as_array().unwrap();
        assert_eq!(rows.len(), 21);
        for id in &asks {
            assert!(rows.iter().any(|row| row["request_id"] == *id && row["reason"] == "pending_ask"
                && row["context_id"] == worker.to_hex()));
        }
        assert!(!resumed.to_string().contains(&other));
        assert!(!resumed.to_string().contains("fixture ask body"));

        approval_ledger::decide::abandon(&ledger, &asks[20], None).unwrap();
        let replacement = ask(worker);
        server.kernel_db.lock().set_context_paused(worker, true).unwrap();
        let failed = turn(TurnId::new(), "model", "failed", at + 2);
        turn(TurnId::new(), "rotation", "end_turn", at + 3);
        let delta = command(&kj, root, &["wait", "--on", "@actors", "--since",
            resumed["cursor"].as_str().unwrap(), "--timeout", "0"]).await.unwrap();
        let rows = delta["matches"].as_array().unwrap();
        assert_eq!(rows.len(), 3, "{delta}");
        assert!(rows.iter().any(|row| row["reason"] == "pending_ask" && row["request_id"] == replacement));
        assert!(rows.iter().any(|row| row["reason"] == "paused"));
        assert!(rows.iter().any(|row| row["reason"] == "abnormal_stop" && row["turn_id"] == failed));
        let cursor = delta["cursor"].as_str().unwrap();
        let quiet = command(&kj, root, &["wait", "--on", "@actors", "--since", cursor, "--timeout", "1"]).await.unwrap();
        assert_eq!(quiet["status"], "timeout");
        assert_eq!(quiet["matches"], json!([]));

        let mut ids = [TurnId::new(), TurnId::new()];
        ids.sort_unstable();
        turn(ids[1], "model", "end_turn", at + 4);
        let refused = turn(ids[0], "model", "refused", at + 4);
        assert!(server.kernel_db.lock().last_turn_was_refused(worker).unwrap());
        let held = command(&kj, root, &["wait", "--on", "@actors", "--since", cursor, "--timeout", "0"]).await.unwrap();
        assert_eq!(held["status"], "matched", "the latest refusal holds even when its turn ID sorts first");
        assert_eq!(held["matches"].as_array().unwrap().len(), 1);
        assert_eq!(held["matches"][0]["reason"], "refused");
        assert_eq!(held["matches"][0]["turn_id"], refused);
        let mut ids = [TurnId::new(), TurnId::new()];
        ids.sort_unstable();
        turn(ids[1], "model", "end_turn", at + 6);
        let not_started = turn(ids[0], "model", "not_started", at + 6);
        let failed_to_start = command(&kj, root, &["wait", "--on", "@actors", "--since",
            held["cursor"].as_str().unwrap(), "--timeout", "0"]).await.unwrap();
        assert_eq!(failed_to_start["matches"].as_array().unwrap().len(), 1, "{failed_to_start}");
        assert_eq!(failed_to_start["matches"][0]["reason"], "abnormal_stop");
        assert_eq!(failed_to_start["matches"][0]["turn_id"], not_started);

        for (context, selector, since) in [(worker, "@actors", cursor), (root, "@actors:done", cursor),
            (root, "@actors,@unsupported", cursor), (root, "@actors", "unknown-cursor")] {
            let result = kj.execute_kj_quiet(context, &["wait", "--on", selector, "--since", since, "--timeout", "0"].map(String::from)).await.unwrap();
            assert_ne!(result.exit_code, 0, "{selector} {since}");
        }
        approval_ledger::decide::abandon(&ledger, &other, None).unwrap();
        command(&kj, root, &["context", "set", "grandchild", "--supervisor", "."]).await;
        let stale = kj.execute_kj_quiet(root, &["wait", "--on", "@actors", "--since", cursor,
            "--timeout", "0"].map(String::from)).await.unwrap();
        assert_ne!(stale.exit_code, 0);
        assert!(stale.stderr.contains("different target scope"), "{}", stale.stderr);
    });
}

#[test]
fn fresh_wait_on_actors_observes_a_reparented_worker() {
    run_local(|| async {
        let (addr, server) = start_server_with_mock_llm_kernel_handle().await;
        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap().context_id;
        let _lead = create_context(&kj, "lead").await.unwrap();
        let worker = create_context(&kj, "worker").await.unwrap();
        command(&kj, root, &["context", "set", "worker", "--supervisor", "lead"]).await;
        server.kernel_db.lock().set_context_paused(worker, true).unwrap();
        let flows = server.kernel.ledger_flows();
        let subscribers = flows.topic_subscribers("ledger.changed");
        let waiter = tokio::task::spawn_local({
            let kj = kj.clone();
            async move { command(&kj, root, &["wait", "--on", "@actors", "--timeout", "12"]).await.unwrap() }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while flows.topic_subscribers("ledger.changed") == subscribers {
                tokio::task::yield_now().await;
            }
        }).await.expect("the wait begins before the worker changes supervisor");
        command(&kj, root, &["context", "set", "worker", "--supervisor", "."]).await;
        let waited = waiter.await.unwrap();
        assert_eq!(waited["status"], "matched");
        assert_eq!(waited["matches"].as_array().unwrap().len(), 1);
        assert_eq!(waited["matches"][0]["reason"], "paused");
        assert_eq!(waited["matches"][0]["context_id"], worker.to_hex());
        let snapshot = command(&kj, root, &["wait", "--on", "@actors", "--since",
            waited["cursor"].as_str().unwrap(), "--timeout", "0"]).await.unwrap();
        assert_eq!(snapshot["status"], "unchanged", "cursor binds to the returned roster");
    });
}
