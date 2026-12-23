//! A real client, kernel and approval hold, with just the provider scripted.

use crate::common;
use common::*;

use kaijutsu_client::KernelHandle;
use kaijutsu_council::test_server::{Reply, serve, sse};
use kaijutsu_types::{AskFilter, AskVerdict, BlockQuery, ContextId};
use serde_json::{Value, json};
use std::time::Duration;

fn response(events: &[Value]) -> Reply {
    let end = json!({"type":"response.completed","response":{"status":"completed",
        "usage":{"input_tokens":123,"output_tokens":8,"input_tokens_details":{"cached_tokens":64}}}});
    sse(events.iter().chain([&end]).map(|e| format!("data: {e}\n\n")).collect::<String>())
}

async fn command(kj: &KernelHandle, root: ContextId, args: &[&str]) -> Option<Value> {
    let argv = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let result = kj.execute_kj_quiet(root, &argv).await.unwrap();
    assert_eq!(result.exit_code, 0, "{args:?}: {} {}", result.stderr, result.stdout);
    result.data
}

#[test]
fn astra_keeps_encrypted_reasoning_across_a_drift_and_into_the_next_turn() {
    run_local(|| async {
        let (base, requests) = serve(vec![
            response(&[
                json!({"type":"response.output_item.added","item":{"type":"reasoning","id":"rs"}}),
                json!({"type":"response.output_item.done","item":{"type":"reasoning","id":"rs","encrypted_content":"opaque"}}),
                json!({"type":"response.output_item.done","item":{"type":"function_call","name":"shell",
                    "call_id":"check","arguments":r#"{"command":"echo wire-result"}"#}}),
            ]),
            response(&[
                json!({"type":"response.output_item.added","item":{"type":"message","id":"m"}}),
                json!({"type":"response.output_text.delta","delta":"answer delivered"}),
                json!({"type":"response.output_item.done","item":{"type":"message","id":"m"}}),
            ]),
            response(&[
                json!({"type":"response.output_item.added","item":{"type":"message","id":"r"}}),
                json!({"type":"response.refusal.delta","delta":"fixture refusal"}),
                json!({"type":"response.output_item.done","item":{"type":"message","id":"r"}}),
            ]),
        ]).await;
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap().context_id;
        command(&kj, root, &["backend", "set", "gateway", "--kind", "openai-responses",
            "--base-url", &format!("{base}/v1"), "--key-optional"]).await;
        command(&kj, root, &["backend", "model", "set", "gateway", "gpt-6.3-astra", "--context-window", "272000"]).await;
        let actor = rc_performer(&kj, "astra").await.unwrap();
        command(&kj, root, &["character", "model", "set", &actor, "gateway/gpt-6.3-astra",
            "--max-tokens", "2048", "--effort", "medium", "--reasoning-summary", "none"]).await;
        let ctx = create_context_as(&kj, "probe", &actor).await.unwrap();
        kj.join_context(ctx, "probe").await.unwrap();
        kj.prompt("use the shell", ctx).await.unwrap();

        // Hold the tool at the gate so the drift lands between requests.
        let ask = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(row) = kj.list_asks(&AskFilter::default()).await.unwrap().asks.into_iter()
                    .find(|r| r.context_id == Some(ctx)) {
                    break row.request_id;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("the shell call should reach review");
        command(&kj, root, &["drift", "push", "probe", "late observation"]).await;
        kj.decide_ask(&ask, AskVerdict::Allow, None).await.unwrap().expect("root releases the tool");
        command(&kj, root, &["wait", "probe", "--timeout", "10"]).await;
        kj.prompt("follow up", ctx).await.unwrap();
        command(&kj, root, &["wait", "probe", "--timeout", "10"]).await;

        let blocks = kj.get_blocks(ctx, &BlockQuery::All).await.unwrap();
        assert!(blocks.iter().any(|b| b.content == "fixture refusal"));
        let info = command(&kj, root, &["context", "info", "probe"]).await.unwrap();
        assert_eq!(info["usage"]["cache_read_tokens"], 64);
        assert_eq!(info["usage"]["context_window"], 272000);

        let seen = requests.lock().unwrap();
        assert_eq!(seen.len(), 3);
        let bodies = seen.iter().map(|request| {
            assert_eq!(request.path, "/v1/responses");
            assert!(request.header("authorization").is_none());
            serde_json::from_str::<Value>(&request.body).unwrap()
        }).collect::<Vec<_>>();
        assert_eq!(bodies[0]["reasoning"], json!({"effort":"medium","context":"all_turns"}));
        assert!(bodies[0]["tools"].as_array().unwrap().iter().any(|t| t["name"] == "shell"));
        let continued = bodies[1]["input"].as_array().unwrap();
        let reasoning = continued.iter().position(|i| i["type"] == "reasoning").unwrap();
        assert_eq!(continued.iter().filter(|i| i["type"] == "reasoning").count(), 1);
        assert_eq!(continued[reasoning]["encrypted_content"], "opaque");
        assert_eq!(continued[reasoning + 1]["type"], "function_call");
        assert_eq!(continued[reasoning + 1]["call_id"], "check");
        let result = &continued[reasoning + 2];
        assert_eq!(result["type"], "function_call_output");
        assert_eq!(result["call_id"], "check");
        assert!(result["output"].as_str().unwrap().contains("wire-result"));
        assert!(continued[reasoning + 3..].iter().any(|i| i["role"] == "user"
            && i["content"].to_string().contains("late observation")));
        assert!(bodies[2]["input"].to_string().contains("answer delivered"));
        assert!(bodies[2]["input"].to_string().contains("opaque"), "a later turn keeps the reasoning");
    });
}

/// Delegation runs through the shipped Astra gate. The child's reviewer
/// follows a rotated senpai even when the reviewer reconnects from scratch.
#[test]
fn astra_directs_banto_and_keeps_the_review_edge_through_rotation() {
    run_local(|| async {
        let mut calls = 0;
        let (base, requests) = kaijutsu_council::test_server::serve_with(move |req| {
            let body: Value = serde_json::from_str(&req.body).unwrap();
            let answer = if body["model"] == "worker" {
                "checked by banto"
            } else {
                calls += 1;
                if calls == 1 {
                    return response(&[json!({"type":"response.output_item.done","item":{"type":"function_call",
                        "name":"shell","call_id":"send","arguments":r#"{"command":"kj drive house --if-idle --prompt check-once"}"#}})]);
                }
                "sent"
            };
            response(&[json!({"type":"response.output_text.delta","delta":answer})])
        }).await;
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap().context_id;
        command(&kj, root, &["backend", "set", "gateway", "--kind", "openai-responses",
            "--base-url", &format!("{base}/v1"), "--key-optional"]).await;
        let actor = rc_performer(&kj, "astra").await.unwrap();
        for (name, model) in [(actor.as_str(), "gateway/lead"), (PERFORMER, "gateway/worker")] {
            command(&kj, root, &["character", "model", "set", name, model, "--max-tokens", "2048"]).await;
        }
        let ctx = create_context_as(&kj, "lead", &actor).await.unwrap();
        command(&kj, root, &["context", "create", PERFORMER, "--name", "house", "--senpai", "lead"]).await;
        kj.join_context(ctx, "lead").await.unwrap();
        kj.prompt("delegate the check", ctx).await.unwrap();
        for label in ["lead", "house"] {
            command(&kj, root, &["wait", label, "--timeout", "10"]).await;
        }
        assert!(kj.list_asks(&AskFilter::default()).await.unwrap().asks.is_empty());
        let child = command(&kj, root, &["context", "info", "house"]).await.unwrap();
        assert_eq!(child["reviewer_name"], actor);
        assert_eq!(child["turns"]["llm_calls"], 1);
        assert_eq!(child["last_stop_reason"], "end_turn");
        command(&kj, root, &["context", "rotate", "lead", "--migrate", "--drop", "none"]).await;

        let next = connect_client(addr).await;
        let (rejoined, _) = next.bind_kernel().await.unwrap();
        let lead = command(&rejoined, root, &["context", "info", "lead"]).await.unwrap();
        let after = command(&rejoined, root, &["context", "info", "house"]).await.unwrap();
        assert_eq!(lead["predecessor"]["id"], ctx.to_hex());
        assert_eq!(lead["reviewer_name"], kaijutsu_server::SshServerConfig::EPHEMERAL_ROOT);
        assert_eq!(lead["resolved_model"], "lead");
        assert_eq!(after["senpai"]["context"], lead["context_id"]);
        assert_eq!(after["reviewer_name"], actor);
        assert_eq!(after["context_id"], child["context_id"]);
        let house = kaijutsu_types::ContextId::parse(child["context_id"].as_str().unwrap()).unwrap();
        rejoined.join_context(house, "house").await.unwrap();
        rejoined.prompt("human follow-up", house).await.unwrap();
        command(&rejoined, root, &["wait", "house", "--timeout", "10"]).await;
        let seen = requests.lock().unwrap();
        let worker: Vec<Value> = seen.iter().map(|req| serde_json::from_str::<Value>(&req.body).unwrap())
            .filter(|body| body["model"] == "worker").collect();
        assert_eq!(worker.len(), 2);
        let origin = format!(r#"<drive from="context {}">"#, ctx.short());
        for body in &worker {
            let input = body["input"].as_array().unwrap();
            let seed = input.iter().find(|i| i["content"].to_string().contains("check-once")).unwrap();
            assert_eq!(seed["content"][0]["text"], format!("{origin}\ncheck-once\n</drive>"));
            assert_eq!(body["input"].to_string().matches("check-once").count(), 1);
        }
        let follow_up = worker[1]["input"].as_array().unwrap().iter()
            .find(|i| i["content"].to_string().contains("human follow-up")).unwrap();
        assert!(!follow_up["content"].to_string().contains("<drive"));
    });
}
