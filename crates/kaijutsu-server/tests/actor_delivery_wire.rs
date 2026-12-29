//! Addressed actor assignments and replies over the real client, kernel and
//! foreground shell path.

use crate::common::*;
use std::sync::{Arc, Mutex};
use kaijutsu_client::KernelHandle;
use kaijutsu_council::test_server::{reply, serve_with, sse, Reply};
use kaijutsu_kernel::vfs::VfsOps;
use kaijutsu_types::{AskFilter, BlockQuery, ContextId};
use serde_json::{json, Value};

pub(super) fn response(events: &[Value]) -> Reply {
    let end = json!({"type":"response.completed","response":{"status":"completed",
        "usage":{"input_tokens":123,"output_tokens":8,"input_tokens_details":{"cached_tokens":64}}}});
    sse(events.iter().chain([&end]).map(|e| format!("data: {e}\n\n")).collect::<String>())
}

pub(super) fn text(delta: &str) -> Reply {
    response(&[json!({"type":"response.output_text.delta","delta":delta})])
}

pub(super) fn shell_call(call_id: &str, command: &str) -> Reply {
    let arguments = serde_json::to_string(&json!({"command": command})).unwrap();
    response(&[json!({"type":"response.output_item.done","item":{"type":"function_call",
        "name":"shell","call_id":call_id,"arguments":arguments}})])
}

pub(super) async fn command(kj: &KernelHandle, root: ContextId, args: &[&str]) -> Option<Value> {
    let argv = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let result = kj.execute_kj_quiet(root, &argv).await.unwrap();
    assert_eq!(result.exit_code, 0, "{args:?}: {} {}", result.stderr, result.stdout);
    result.data
}

pub(super) fn assert_hex32(value: &str, what: &str) {
    assert!(value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit()), "{what}: expected 32 hex, got {value}");
}

/// Parse `[<kind> <assignment> message <message>]\n<body>`.
fn drift_block(content: &str, kind: &str) -> Option<(String, String, String)> {
    let (header, body) = content.split_once('\n')?;
    let inside = header.strip_prefix(&format!("[{kind} "))?.strip_suffix(']')?;
    let (assignment, message) = inside.split_once(" message ")?;
    Some((assignment.to_string(), message.to_string(), body.to_string()))
}

pub(super) fn blocks_with(blocks: &[kaijutsu_types::BlockSnapshot], kind: &str) -> Vec<(String, String, String, String)> {
    blocks
        .iter()
        .filter_map(|block| {
            drift_block(&block.content, kind)
                .map(|(assignment, message, body)| (assignment, message, body, block.content.clone()))
        })
        .collect()
}

/// Two actors with one shared performer send two assignments to one reviewer
/// whose supervisor is separate. The reviewer must fail to answer `.reply-to`
/// while two assignments are open, then use the explicit assignment ID; the
/// result reaches only the assigning sender, never the supervisor.
#[test]
fn assignments_reply_to_the_assigning_sender_not_the_supervisor() {
    run_local(|| async {
        let mut sender_step = 0usize;
        let mut reviewer_step = 0usize;
        let reviewer_commands = Arc::new(Mutex::new(Vec::<String>::new()));
        let server_commands = reviewer_commands.clone();
        let (base, requests) = serve_with(move |req| {
            let body: Value = serde_json::from_str(&req.body).unwrap();
            match body["model"].as_str().unwrap() {
                "sender-model" => {
                    let step = sender_step;
                    sender_step += 1;
                    match step {
                        0 => shell_call("send-a", "kj drift push reviewer --assign --reply-to . goal-a"),
                        1 => text("sent a"),
                        2 => shell_call("send-b", "kj drift push reviewer --assign --reply-to . goal-b"),
                        _ => text("sent b"),
                    }
                }
                "reviewer-model" => {
                    let step = reviewer_step;
                    reviewer_step += 1;
                    match step {
                        0..=2 => {
                            let commands = server_commands.lock().unwrap();
                            let command = commands.get(step).expect("the test prepared the reviewer commands").clone();
                            drop(commands);
                            shell_call(["ambiguous", "explicit-a", "explicit-b"][step], &command)
                        }
                        _ => text("handled"),
                    }
                }
                other => reply(500, format!(r#"{{"error":{{"message":"unexpected model {other}"}}}}"#)),
            }
        }).await;

        let (addr, server) = start_server_with_kernel_handle().await;
        // Test-only standing allow for the disposable actor actors' real
        // foreground shell calls. No other context or running kernel sees it.
        server.kernel.vfs().write_all(
            std::path::Path::new("/config/kernel/gate.toml"),
            b"[rc.actor]\nallow = [\"kj drift push\"]\n",
        ).await.unwrap();

        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap().context_id;

        command(&kj, root, &["backend", "set", "gateway", "--kind", "openai-responses",
            "--base-url", &format!("{base}/v1"), "--key-optional"]).await;
        for model in ["sender-model", "reviewer-model"] {
            command(&kj, root, &["backend", "model", "set", "gateway", model, "--context-window", "128000"]).await;
        }
        for (name, model) in [
            ("sender-char", "gateway/sender-model"),
            ("reviewer-char", "gateway/reviewer-model"),
            ("supervisor-char", "gateway/sender-model"),
        ] {
            seed_character_authority(&server, name, "actor");
            command(&kj, root, &["character", "create", name, "--rc", "actor"]).await;
            command(&kj, root, &["character", "model", "set", name, model, "--max-tokens", "2048"]).await;
        }
        let sender_a = create_context_as(&kj, "sender-a", "sender-char").await.unwrap();
        let sender_b = create_context_as(&kj, "sender-b", "sender-char").await.unwrap();
        let reviewer = create_context_as(&kj, "reviewer", "reviewer-char").await.unwrap();
        let supervisor = create_context_as(&kj, "supervisor", "supervisor-char").await.unwrap();
        command(&kj, root, &["context", "set", "reviewer", "--supervisor", "supervisor"]).await;

        let sender_a_info = command(&kj, root, &["context", "info", "sender-a"]).await.unwrap();
        let sender_b_info = command(&kj, root, &["context", "info", "sender-b"]).await.unwrap();
        let reviewer_info = command(&kj, root, &["context", "info", "reviewer"]).await.unwrap();
        let supervisor_info = command(&kj, root, &["context", "info", "supervisor"]).await.unwrap();
        assert_eq!(sender_a_info["context_id"], sender_a.to_hex());
        assert_eq!(sender_b_info["context_id"], sender_b.to_hex());
        assert_eq!(reviewer_info["context_id"], reviewer.to_hex());
        assert_eq!(supervisor_info["context_id"], supervisor.to_hex());
        assert_eq!(sender_a_info["performer"], sender_b_info["performer"], "two sender contexts share one performer");
        let sender_a_actor = sender_a_info["actor_instance"]["id"].as_str().expect("sender-a actor instance");
        let sender_b_actor = sender_b_info["actor_instance"]["id"].as_str().expect("sender-b actor instance");
        assert_hex32(sender_a_actor, "sender-a actor");
        assert_hex32(sender_b_actor, "sender-b actor");
        assert_ne!(sender_a_actor, sender_b_actor, "same performer, separate sender actors");
        assert_eq!(reviewer_info["supervisor"]["context"], supervisor_info["context_id"], "the reviewer's supervisor is separate");
        assert_ne!(reviewer_info["supervisor"]["context"], sender_a_info["context_id"]);
        assert_ne!(reviewer_info["supervisor"]["context"], sender_b_info["context_id"]);

        let worker = create_context_as(&kj, "local-worker", "reviewer-char").await.unwrap();
        command(&kj, root, &["context", "set", "local-worker", "--supervisor", "sender-a"]).await;
        let a_start = command(&kj, sender_a, &["wait", "--on", "@actors,@replies", "--timeout", "0"]).await.unwrap();
        let b_start = command(&kj, sender_b, &["wait", "--on", "@replies", "--timeout", "0"]).await.unwrap();
        let supervisor_start = command(&kj, supervisor, &["wait", "--on", "@replies", "--timeout", "0"]).await.unwrap();
        assert_eq!(a_start["matches"], json!([]));
        assert_eq!(b_start["matches"], json!([]));
        let a_cursor = a_start["cursor"].as_str().unwrap();

        for (label, ctx) in [("sender-a", sender_a), ("sender-b", sender_b)] {
            kj.join_context(ctx, label).await.unwrap();
            kj.prompt("send the assignment", ctx).await.unwrap();
            command(&kj, root, &["wait", label, "--timeout", "10"]).await;
        }

        let reviewer_blocks = kj.get_blocks(reviewer, &BlockQuery::All).await.unwrap();
        let assignments = blocks_with(&reviewer_blocks, "assignment");
        assert_eq!(assignments.len(), 2, "two assignments reached the reviewer: {assignments:?}");
        let assignment_a = assignments.iter().find(|(_, _, body, _)| body == "goal-a").expect("goal-a assignment");
        let assignment_b = assignments.iter().find(|(_, _, body, _)| body == "goal-b").expect("goal-b assignment");
        assert_hex32(&assignment_a.0, "assignment-a id");
        assert_hex32(&assignment_b.0, "assignment-b id");
        assert_hex32(&assignment_a.1, "assignment-a message id");
        assert_hex32(&assignment_b.1, "assignment-b message id");
        assert_ne!(assignment_a.0, assignment_b.0, "each assignment has its own id");
        assert_eq!(
            assignment_a.3,
            format!("[assignment {} message {}]\ngoal-a", assignment_a.0, assignment_a.1),
        );
        assert_eq!(
            assignment_b.3,
            format!("[assignment {} message {}]\ngoal-b", assignment_b.0, assignment_b.1),
        );

        // An ordinary drift can quote a result header, but has no assignment receipt.
        let reviewer_performer = server.kernel_db.lock().context_holder(reviewer).unwrap().unwrap();
        let held = server.documents.insert_held_drift_block_as(sender_a, None,
            format!("Ordinary drift quoting [result {} message {}]\nquoted text", assignment_a.0, assignment_a.1),
            reviewer, None, kaijutsu_types::DriftKind::Push, reviewer_performer).unwrap();
        let quiet = |cursor: &str| ["wait".into(), "--on".into(), "@replies,@actors:attention".into(),
            "--since".into(), cursor.to_owned(), "--timeout".into(), "0".into()];
        let before_release = kj.execute_kj_quiet(sender_a, &quiet(a_cursor)).await.unwrap();
        assert_eq!(before_release.exit_code, 0, "{}", before_release.stderr);
        assert_eq!(before_release.data.unwrap()["matches"], json!([]));
        server.documents.settle_held_drift(sender_a, &held, true).unwrap();
        let after_release = kj.execute_kj_quiet(sender_a, &quiet(a_cursor)).await.unwrap();
        assert_eq!(after_release.exit_code, 0, "{}", after_release.stderr);
        assert_eq!(after_release.data.unwrap()["matches"], json!([]));

        *reviewer_commands.lock().unwrap() = vec![
            "kj drift push .reply-to ambiguous-result".to_string(),
            format!("kj drift push .reply-to --assignment '{}' 'result-a-body'", assignment_a.0),
            format!("kj drift push .reply-to --assignment '{}' 'result-b-body'", assignment_b.0),
        ];
        let subscribers = server.kernel.block_flows().topic_subscribers("block.inserted");
        let waiter = tokio::task::spawn_local({
            let kj = kj.clone();
            let args = ["wait", "--on", "@actors,@replies", "--timeout", "20"].map(String::from);
            async move { kj.execute_kj_quiet(sender_b, &args).await.unwrap() }
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while server.kernel.block_flows().topic_subscribers("block.inserted") == subscribers {
                tokio::task::yield_now().await;
            }
        }).await.expect("the reply wait subscribes before delivery");
        create_context_as(&kj, "late-worker", "reviewer-char").await.unwrap();
        command(&kj, root, &["context", "set", "late-worker", "--supervisor", "sender-b"]).await;
        kj.join_context(reviewer, "reviewer").await.unwrap();
        kj.prompt("answer the assignments", reviewer).await.unwrap();
        command(&kj, root, &["wait", "reviewer", "--timeout", "10"]).await;
        let waited_b = waiter.await.unwrap();
        assert_eq!(waited_b.exit_code, 0, "{}", waited_b.stderr);
        let waited_b = waited_b.data.unwrap();
        assert_eq!(waited_b["status"], "matched");
        assert_eq!(waited_b["matches"].as_array().unwrap().len(), 1);
        assert_eq!(waited_b["matches"][0]["assignment_id"], assignment_b.0);

        let sender_a_blocks = kj.get_blocks(sender_a, &BlockQuery::All).await.unwrap();
        let sender_b_blocks = kj.get_blocks(sender_b, &BlockQuery::All).await.unwrap();
        let reviewer_blocks = kj.get_blocks(reviewer, &BlockQuery::All).await.unwrap();
        let supervisor_blocks = kj.get_blocks(supervisor, &BlockQuery::All).await.unwrap();

        let results_a = blocks_with(&sender_a_blocks, "result");
        assert_eq!(results_a.len(), 1, "sender-a gets one result: {results_a:?}");
        let result = &results_a[0];
        assert_eq!(result.0, assignment_a.0, "the result answers sender-a's assignment");
        assert_hex32(&result.1, "result message id");
        assert_ne!(result.1, assignment_a.1);
        assert_eq!(result.2, "result-a-body");
        assert_eq!(
            result.3,
            format!("[result {} message {}]\nresult-a-body", assignment_a.0, result.1),
        );

        let results_b = blocks_with(&sender_b_blocks, "result");
        assert_eq!(results_b.len(), 1, "sender-b must receive exactly its own result: {results_b:?}");
        assert_eq!(results_b[0].0, assignment_b.0);
        assert_eq!(results_b[0].2, "result-b-body");
        assert_ne!(results_b[0].1, result.1);
        assert!(blocks_with(&supervisor_blocks, "result").is_empty(), "the supervisor must not receive a reply fallback");
        assert!(blocks_with(&supervisor_blocks, "assignment").is_empty(), "the supervisor must not receive the assignment");
        assert!(blocks_with(&reviewer_blocks, "result").is_empty(), "the reviewer does not receive its own result");

        server.kernel_db.lock().set_context_paused(worker, true).unwrap();
        let waited = kj.execute_kj_quiet(sender_a, &quiet(a_cursor)).await.unwrap();
        assert_eq!(waited.exit_code, 0, "{}", waited.stderr);
        assert!(waited.stdout.contains(&format!("{} paused", worker.to_hex())), "{}", waited.stdout);
        assert!(waited.stdout.contains(&format!("{} assignment_reply {}", reviewer.to_hex(), assignment_a.0)), "{}", waited.stdout);
        assert!(waited.stdout.contains(&result.1) && !waited.stdout.contains("result-a-body"), "{}", waited.stdout);
        let a_seen = waited.data.unwrap();
        let reply = a_seen["matches"].as_array().unwrap().iter().find(|m| m["reason"] == "assignment_reply").unwrap();
        assert!(waited.stdout.contains(reply["block_id"].as_str().unwrap()), "{}", waited.stdout);
        assert_eq!(a_seen["status"], "matched");
        let matches = a_seen["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 2, "{a_seen}");
        assert!(matches.iter().any(|m| m["reason"] == "paused" && m["context_id"] == worker.to_hex()));
        assert!(matches.iter().any(|m| m["reason"] == "assignment_reply" && m["assignment_id"] == assignment_a.0
            && m["message_id"] == result.1 && m["context_id"] == reviewer.to_hex()));
        assert!(!a_seen.to_string().contains("result-a-body"));
        let b_seen = command(&kj, sender_b, &["wait", "--on", "@replies", "--timeout", "0", "--since",
            b_start["cursor"].as_str().unwrap()]).await.unwrap();
        assert_eq!(b_seen["matches"].as_array().unwrap().len(), 1);
        assert_eq!(b_seen["matches"][0]["assignment_id"], assignment_b.0);
        assert_eq!(b_seen["matches"][0]["message_id"], results_b[0].1);
        let supervisor_seen = command(&kj, supervisor, &["wait", "--on", "@replies", "--timeout", "0", "--since",
            supervisor_start["cursor"].as_str().unwrap()]).await.unwrap();
        assert_eq!(supervisor_seen["matches"], json!([]));
        let already_seen = kj.execute_kj_quiet(sender_a, &quiet(a_seen["cursor"].as_str().unwrap())).await.unwrap();
        assert_eq!(already_seen.exit_code, 0, "{}", already_seen.stderr);
        assert_eq!(already_seen.data.unwrap()["matches"], json!([]));
        let fresh = command(&kj, sender_b, &["wait", "--on", "@replies", "--timeout", "0"]).await.unwrap();
        assert_eq!(fresh["matches"], json!([]));
        let wrong_scope = kj.execute_kj_quiet(sender_a, &["wait", "--on", "@actors", "--since", a_cursor,
            "--timeout", "0"].map(String::from)).await.unwrap();
        assert_ne!(wrong_scope.exit_code, 0, "a union cursor cannot resume a subset");

        let bodies: Vec<Value> = requests.lock().unwrap().iter().map(|request| serde_json::from_str(&request.body).unwrap()).collect();
        let sender_requests: Vec<&Value> = bodies.iter().filter(|body| body["model"] == "sender-model").collect();
        let reviewer_requests: Vec<&Value> = bodies.iter().filter(|body| body["model"] == "reviewer-model").collect();
        assert_eq!(sender_requests.len(), 4, "two sender turns, each with a tool call and a final reply");
        assert_eq!(reviewer_requests.len(), 4, "the reviewer saw the refusal, returned both results, then finished");
        let ambiguous = reviewer_requests[1]["input"].as_array().unwrap().iter()
            .find(|item| item["type"] == "function_call_output" && item["call_id"] == "ambiguous")
            .expect("the ambiguous reply tool result reached the reviewer model");
        let output = ambiguous["output"].as_str().unwrap();
        assert!(output.contains("more than one open assignment"), "ambiguous reply must fail: {output}");
        let filter = AskFilter { status: Some(kaijutsu_types::AskStatus::Pending), ..Default::default() };
        assert!(kj.list_asks(&filter).await.unwrap().asks.is_empty(), "standing allow leaves no open ask");
    });
}
