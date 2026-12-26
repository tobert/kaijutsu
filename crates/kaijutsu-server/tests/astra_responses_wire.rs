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

fn instance(info: &Value, generation: u64) -> &str {
    let actor = &info["actor_instance"];
    let id = actor["id"].as_str().expect("actor_instance.id for a kernel worker");
    assert!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(actor["current_context"], info["context_id"]);
    assert_eq!(actor["generation"], generation);
    id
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

/// A driven prompt without the tag that names its sender.
fn undriven(text: &str) -> String {
    match text.strip_prefix("<drive from=").and_then(|rest| rest.split_once(">\n")) {
        Some((_, prompt)) => prompt.trim_end_matches("\n</drive>").into(),
        None => text.into(),
    }
}

/// `kj drive --effort` changes one turn. Its item goes before the prompt, the
/// next turn puts the context's effort back, and every request keeps the
/// items before it and its own `reasoning.effort`.
///
/// Falsified by a missing or repeated item, a changed request effort, or a
/// later turn left at the higher effort.
#[test]
fn a_driven_effort_lasts_one_turn() {
    run_local(|| async {
        let (base, requests) = kaijutsu_council::test_server::serve_with(|_| response(&[
            json!({"type":"response.output_item.added","item":{"type":"message","id":"m"}}),
            json!({"type":"response.output_text.delta","delta":"ok"}),
            json!({"type":"response.output_item.done","item":{"type":"message","id":"m"}}),
        ])).await;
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
        command(&kj, root, &["binding", "allow", "drive", "."]).await;
        for drive in [
            &["drive", "probe", "--prompt", "plain"][..],
            &["drive", "probe", "--prompt", "think hard", "--effort", "max"],
            &["drive", "probe"],
            &["drive", "probe", "--prompt", "still normal"],
        ] {
            command(&kj, root, drive).await;
            command(&kj, root, &["wait", "probe", "--timeout", "10"]).await;
        }
        let _ = ctx;

        let seen = requests.lock().unwrap();
        let bodies: Vec<Value> = seen.iter().map(|r| serde_json::from_str(&r.body).unwrap()).collect();
        assert_eq!(bodies.len(), 4);
        // Each effort change with the text of the item right before it.
        let changes = |body: &Value| -> Vec<(String, String)> {
            let input = body["input"].as_array().unwrap();
            input.iter().enumerate().filter(|(_, i)| i["type"] == "configuration_update")
                .map(|(n, i)| (i["reasoning"]["effort"].as_str().unwrap().into(),
                    undriven(input[n - 1]["content"][0]["text"].as_str().unwrap())))
                .collect()
        };
        let max = ("max".to_string(), "think hard".to_string());
        // The bare drive opens on the reply.
        let medium = ("medium".to_string(), "ok".to_string());
        assert_eq!(changes(&bodies[0]), []);
        assert_eq!(changes(&bodies[1]), [max.clone()]);
        assert_eq!(changes(&bodies[2]), [max.clone(), medium.clone()]);
        assert_eq!(changes(&bodies[3]), [max, medium]);
        for pair in bodies.windows(2) {
            let (before, after) = (pair[0]["input"].as_array().unwrap(), pair[1]["input"].as_array().unwrap());
            assert_eq!(&after[..before.len()], &before[..], "a later request keeps the earlier one's items");
            assert_eq!(pair[1]["reasoning"]["effort"], "medium");
        }
    });
}

/// `kj drive --effort persistent --for` holds over later turns and goes out as
/// `disabled`; `--reset-effort` puts the context's effort back. A longer span
/// than a day is refused.
///
/// Falsified by an item on a turn inside the span, a span that outlives the
/// reset, or its end on the wire.
#[test]
fn an_effort_span_holds_until_it_is_reset() {
    run_local(|| async {
        let (base, requests) = kaijutsu_council::test_server::serve_with(|_| response(&[
            json!({"type":"response.output_item.added","item":{"type":"message","id":"m"}}),
            json!({"type":"response.output_text.delta","delta":"ok"}),
            json!({"type":"response.output_item.done","item":{"type":"message","id":"m"}}),
        ])).await;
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
        command(&kj, root, &["binding", "allow", "drive", "."]).await;
        for drive in [
            &["drive", "probe", "--prompt", "ship it", "--effort", "persistent", "--for", "8h"][..],
            &["drive", "probe", "--prompt", "a kohai finished"],
            &["drive", "probe", "--prompt", "stop there", "--reset-effort"],
            &["drive", "probe", "--prompt", "ordinary"],
        ] {
            command(&kj, root, drive).await;
            command(&kj, root, &["wait", "probe", "--timeout", "10"]).await;
        }
        let long: Vec<String> = ["drive", "probe", "--prompt", "x", "--effort", "max", "--for", "25h"].map(String::from).into();
        let refused = kj.execute_kj_quiet(root, &long).await.unwrap();
        assert!(refused.exit_code != 0 && refused.stderr.contains("up to 24h"), "{}", refused.stderr);
        let _ = ctx;

        let seen = requests.lock().unwrap();
        let bodies: Vec<Value> = seen.iter().map(|r| serde_json::from_str(&r.body).unwrap()).collect();
        assert_eq!(bodies.len(), 4);
        // Each effort change with the text of the item right before it.
        let changes = |body: &Value| -> Vec<(String, String)> {
            let input = body["input"].as_array().unwrap();
            input.iter().enumerate().filter(|(_, i)| i["type"] == "configuration_update")
                .map(|(n, i)| (i["reasoning"]["effort"].as_str().unwrap().into(),
                    undriven(input[n - 1]["content"][0]["text"].as_str().unwrap())))
                .collect()
        };
        let run = ("disabled".to_string(), "ship it".to_string());
        let over = ("medium".to_string(), "stop there".to_string());
        assert_eq!(changes(&bodies[0]), [run.clone()]);
        assert_eq!(changes(&bodies[1]), [run.clone()]);
        assert_eq!(changes(&bodies[2]), [run.clone(), over.clone()]);
        assert_eq!(changes(&bodies[3]), [run, over]);
        let last = bodies[3]["input"].to_string();
        assert!(!last.contains("kaijutsu_effort"), "{last}");
        for pair in bodies.windows(2) {
            let (before, after) = (pair[0]["input"].as_array().unwrap(), pair[1]["input"].as_array().unwrap());
            assert_eq!(&after[..before.len()], &before[..], "a later request keeps the earlier one's items");
            assert_eq!(pair[1]["reasoning"]["effort"], "medium");
        }
    });
}

/// Delegation runs through an operator's Astra keys. The child's reviewer
/// follows a rotated supervisor even when the reviewer reconnects from scratch.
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
        let (addr, server) = start_server_with_kernel_handle().await;
        // No guardian runs here, so an operator's keys let Astra direct.
        use kaijutsu_kernel::vfs::VfsOps as _;
        server.kernel.vfs().write_all(
            std::path::Path::new("/config/kernel/gate.toml"),
            b"[rc.astra]\nallow = [\"kj context create\", \"kj context rotate\", \"kj fork\", \"kj drive\", \"kj drift push\", \"kj wait\"]\n",
        )
        .await
        .unwrap();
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
        command(&kj, root, &["context", "create", PERFORMER, "--name", "house", "--supervisor", "lead"]).await;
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
        let projection = {
            create_context_as(&kj, "peer", &actor).await.unwrap();
            let lead = command(&kj, root, &["context", "info", "lead"]).await.unwrap();
            let peer = command(&kj, root, &["context", "info", "peer"]).await.unwrap();
            assert_eq!(peer["performer"], lead["performer"]);
            assert_ne!(instance(&peer, 1), instance(&lead, 1));
            assert_ne!(instance(&child, 1), instance(&lead, 1));
            assert_eq!(child["supervisor"]["actor_instance_id"], instance(&lead, 1));
            assert_eq!(child["supervisor"]["context"], ctx.to_hex());
            // The root created the worker, but the lead reviews its work.
            let creator = command(&kj, root, &["context", "info", &root.to_hex()]).await.unwrap();
            assert_eq!(child["created_by"], creator["performer"]);
            assert_eq!(child["reviewer_id"], lead["performer"]);
            assert_ne!(child["created_by"], child["reviewer_id"]);
            assert!(creator["actor_instance"].is_null());
            (lead, peer)
        };
        command(&kj, root, &["context", "rotate", "lead", "--migrate", "--drop", "none"]).await;

        let next = connect_client(addr).await;
        let (rejoined, _) = next.bind_kernel().await.unwrap();
        let lead = command(&rejoined, root, &["context", "info", "lead"]).await.unwrap();
        let after = command(&rejoined, root, &["context", "info", "house"]).await.unwrap();
        assert_eq!(lead["predecessor"]["id"], ctx.to_hex());
        assert_eq!(lead["reviewer_name"], kaijutsu_server::SshServerConfig::EPHEMERAL_ROOT);
        assert_eq!(lead["resolved_model"], "lead");
        assert_eq!(after["supervisor"]["context"], lead["context_id"]);
        assert_eq!(after["reviewer_name"], actor);
        assert_eq!(after["context_id"], child["context_id"]);
        {
            let (lead_before, peer_before) = projection;
            assert_eq!(instance(&lead, 2), instance(&lead_before, 1));
            assert_ne!(lead["context_id"], ctx.to_hex());
            assert_eq!(after["actor_instance"], child["actor_instance"]);
            assert_eq!(after["supervisor"]["actor_instance_id"], instance(&lead, 2));
            assert_eq!(after["created_by"], child["created_by"]);
            assert_eq!(after["reviewer_id"], child["reviewer_id"]);
            let other = command(&rejoined, root, &["context", "info", "peer"]).await.unwrap();
            assert_eq!(other["actor_instance"], peer_before["actor_instance"]);
            command(&rejoined, root, &["context", "set", "house", "--supervisor", "peer"]).await;
            let moved = command(&rejoined, root, &["context", "info", "house"]).await.unwrap();
            assert_eq!(moved["supervisor"]["context"], other["context_id"]);
            assert_eq!(moved["supervisor"]["actor_instance_id"], instance(&other, 1));
            assert_eq!(moved["actor_instance"], child["actor_instance"]);
            assert_eq!(moved["reviewer_id"], child["reviewer_id"]);
        }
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
