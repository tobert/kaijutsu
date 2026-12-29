//! Main-path rehearsal: borrow one dormant reviewer for two senders, start a
//! tracked check, rotate the supervisor, race two wakes, answer both.

use crate::actor_delivery_wire::{assert_hex32, blocks_with, command, response, shell_call, text};
use crate::common::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use kaijutsu_council::test_server::{reply, Reply};
use kaijutsu_kernel::vfs::VfsOps;
use kaijutsu_server::SharedKernel;
use kaijutsu_types::shell_envelope::{ShellEnvelope, ShellStatus};
use kaijutsu_types::{AskFilter, BlockQuery, ContextId};
use serde_json::{json, Value};

const GOAL_A: &str = "review goal a";
const GOAL_B: &str = "review goal b";
const RESULT_A: &str = "answer for a";
const RESULT_B: &str = "answer for b";
const HANDOFF: &str = "resume checklist: review candidate 7";
const OLD_SENTINEL: &str = "old-rehearsal-sentinel-3b7e";

fn background_shell_call(call_id: &str, command: &str) -> Reply {
    let arguments = serde_json::to_string(&json!({
        "command": command, "run_in_background": true, "wake_on_completion": false,
    })).unwrap();
    response(&[json!({"type":"response.output_item.done","item":{"type":"function_call",
        "name":"shell","call_id":call_id,"arguments":arguments}})])
}

fn find_output<'a>(bodies: &'a [Value], call_id: &str) -> &'a str {
    bodies.iter().flat_map(|body| body["input"].as_array().into_iter().flatten())
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == call_id)
        .and_then(|item| item["output"].as_str())
        .unwrap_or_else(|| panic!("no tool output for {call_id}"))
}

fn operation_id_from(output: &str) -> String {
    let (_, tail) = output.split_once("[running in the background: operation ")
        .unwrap_or_else(|| panic!("no background receipt in {output}"));
    tail.split_once(']').expect("operation id end").0.to_owned()
}

async fn operation_completed(server: &SharedKernel, id: &str, context: ContextId) -> ShellEnvelope {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(state) = server.kernel.shell_operations().get(id, context).unwrap()
            && state.completed_at.is_some()
        {
            return state.envelope.expect("a completed operation has an envelope");
        }
        assert!(std::time::Instant::now() < deadline, "the tracked check never completed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[test]
fn main_path_rehearsal_borrows_reviewer_across_sleep_and_wake() {
    rehearse(false);
}

#[test]
fn a_new_hook_cannot_act_on_a_suspended_check_or_release_its_output() {
    rehearse(true);
}

fn rehearse(change_hooks: bool) {
    run_local(move || async move {
        let (addr, server) = start_server_with_kernel_handle().await;
        server.kernel.vfs().write_all(std::path::Path::new("/config/kernel/gate.toml"),
            b"[rc.actor]\nallow = [\"kj board post\", \"kj drift push\", \"kj wait\"]\n").await.unwrap();

        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap().context_id;
        let control = command(&kj, root, &["board", "post", ".", "--title", "Control", "open"]).await.unwrap();
        let control_id = control["document_id"].as_str().expect("control topic id").to_string();

        let check = format!("kj wait --topic '{control_id}' --after 1 --timeout 25");
        let target_actor = Arc::new(Mutex::new(String::new()));
        let server_target = target_actor.clone();
        let reviewer_commands = Arc::new(Mutex::new(Vec::<String>::new()));
        let server_commands = reviewer_commands.clone();
        let mut reviewer_step = 0usize;
        let mut sender_step = 0usize;
        let (base, requests) = kaijutsu_council::test_server::serve_with(move |req| {
            let body: Value = serde_json::from_str(&req.body).unwrap();
            match body["model"].as_str().unwrap() {
                "rehearsal-model" => {
                    let step = reviewer_step;
                    reviewer_step += 1;
                    match step {
                        0 => shell_call("post", "kj board post '@actor/self/work' --title Handoff finding"),
                        1 => background_shell_call("check", &check),
                        2 => text("started"),
                        3..=5 => {
                            let commands = server_commands.lock().unwrap();
                            shell_call(["receipt", "reply-a", "reply-b"][step - 3], &commands[step - 3])
                        }
                        _ => text("resumed and answered"),
                    }
                }
                "sender-model" => {
                    let step = sender_step;
                    sender_step += 1;
                    match step {
                        0 | 2 => {
                            let target = server_target.lock().unwrap().clone();
                            let (call, goal) = if step == 0 { ("send-a", GOAL_A) } else { ("send-b", GOAL_B) };
                            shell_call(call, &format!("kj drift push '{target}' --assign --reply-to . '{goal}'"))
                        }
                        1 => text("sent a"),
                        _ => text("sent b"),
                    }
                }
                other => reply(500, format!(r#"{{"error":{{"message":"unexpected model {other}"}}}}"#)),
            }
        }).await;

        command(&kj, root, &["backend", "set", "gateway", "--kind", "openai-responses",
            "--base-url", &format!("{base}/v1"), "--key-optional"]).await;
        for model in ["rehearsal-model", "sender-model"] {
            command(&kj, root, &["backend", "model", "set", "gateway", model, "--context-window", "128000"]).await;
        }
        for (name, model) in [
            ("reviewer-char", "gateway/rehearsal-model"),
            ("supervisor-char", "gateway/rehearsal-model"),
            ("sender-a-char", "gateway/sender-model"),
            ("sender-b-char", "gateway/sender-model"),
        ] {
            seed_character_authority(&server, name, "actor");
            command(&kj, root, &["character", "create", name, "--rc", "actor"]).await;
            command(&kj, root, &["character", "model", "set", name, model, "--max-tokens", "2048"]).await;
        }
        let reviewer = create_context_as(&kj, "reviewer", "reviewer-char").await.unwrap();
        let supervisor = create_context_as(&kj, "supervisor", "supervisor-char").await.unwrap();
        let sender_a = create_context_as(&kj, "sender-a", "sender-a-char").await.unwrap();
        let sender_b = create_context_as(&kj, "sender-b", "sender-b-char").await.unwrap();
        command(&kj, root, &["context", "set", "reviewer", "--supervisor", "supervisor"]).await;

        let reviewer_before = command(&kj, root, &["context", "info", "reviewer"]).await.unwrap();
        let supervisor_before = command(&kj, root, &["context", "info", "supervisor"]).await.unwrap();
        let sender_a_info = command(&kj, root, &["context", "info", "sender-a"]).await.unwrap();
        let sender_b_info = command(&kj, root, &["context", "info", "sender-b"]).await.unwrap();
        let actor_id = reviewer_before["actor_instance"]["id"].as_str().expect("reviewer actor id").to_string();
        let performer = reviewer_before["performer"].as_str().unwrap().to_string();
        assert_hex32(&actor_id, "actor id");
        assert_hex32(&performer, "reviewer performer");
        assert_ne!(sender_a_info["performer"], sender_b_info["performer"], "two different senders");
        assert_ne!(sender_a_info["actor_instance"]["id"], sender_b_info["actor_instance"]["id"]);
        *target_actor.lock().unwrap() = actor_id.clone();

        kj.join_context(reviewer, "reviewer").await.unwrap();
        kj.prompt(OLD_SENTINEL, reviewer).await.unwrap();
        command(&kj, root, &["wait", "reviewer", "--timeout", "10"]).await;
        let operation_id = {
            let seen = requests.lock().unwrap();
            let bodies: Vec<Value> = seen.iter().map(|request| serde_json::from_str(&request.body).unwrap()).collect();
            operation_id_from(find_output(&bodies, "check"))
        };
        let board_handle = format!("@actor/{actor_id}/work");
        let topic = format!("{board_handle}/handoff");
        let board_before = command(&kj, root, &["board", "read", topic.as_str()]).await.unwrap();
        assert_eq!(board_before["posts"][0]["text"], "finding");
        assert_eq!(board_before["posts"][0]["author_actor_id"], actor_id);
        let running = server.kernel.shell_operations().get(&operation_id, reviewer).unwrap().expect("check registered");
        assert!(running.completed_at.is_none(), "the barrier holds the check open before suspension");

        let suspended = command(&kj, root, &["actor", "suspend", "reviewer", "--handoff", HANDOFF]).await.unwrap();
        assert_eq!(suspended["actor_id"], actor_id, "suspend returns the stable actor id");

        if change_hooks {
            use kaijutsu_kernel::mcp::{HookAction, HookEntry, HookId, KernelToolResult};
            let entry = HookEntry {
                id: HookId("late-check".into()), match_instance: None, match_tool: None,
                match_context: Some(reviewer), match_principal: None, priority: 0, kaish_script_id: None,
                action: HookAction::ShortCircuit(KernelToolResult::text("late-hook-ran")),
            };
            server.kernel.broker().hooks().write().await.post_call.entries.push(entry);
            command(&kj, root, &["board", "reply", control_id.as_str(), "source-output"]).await;
            let envelope = operation_completed(&server, &operation_id, reviewer).await;
            assert!(envelope.is_error() && envelope.error.as_deref().is_some_and(|e| e.contains("result policy changed")), "{envelope:?}");
            assert!(!envelope.stdout.contains("source-output") && !envelope.stdout.contains("late-hook-ran"));
            assert!(kj.list_asks(&AskFilter::default()).await.unwrap().asks.is_empty());
            return;
        }

        for (label, ctx) in [("sender-a", sender_a), ("sender-b", sender_b)] {
            kj.join_context(ctx, label).await.unwrap();
            kj.prompt("send the assignment", ctx).await.unwrap();
            command(&kj, root, &["wait", label, "--timeout", "10"]).await;
        }
        {
            let seen = requests.lock().unwrap();
            let bodies: Vec<Value> = seen.iter().map(|request| serde_json::from_str(&request.body).unwrap()).collect();
            for (call, which) in [("send-a", "sender-a"), ("send-b", "sender-b")] {
                let output = find_output(&bodies, call);
                assert!(output.to_lowercase().contains("queued"), "{which} assignment is queued: {output}");
            }
            let reviewer_calls = bodies.iter().filter(|body| body["model"] == "rehearsal-model").count();
            assert_eq!(reviewer_calls, 3, "assignments to a dormant actor start no reviewer turn");
        }
        let active = kj.list_contexts().await.unwrap();
        assert_eq!(active.iter().filter(|c| c.label == "reviewer" && !c.archived).count(), 0, "no sender starts the dormant reviewer");

        command(&kj, root, &["context", "rotate", "supervisor"]).await;
        let supervisor_after = command(&kj, root, &["context", "info", "supervisor"]).await.unwrap();
        assert_eq!(supervisor_after["predecessor"]["id"], supervisor.to_hex());
        assert_ne!(supervisor_after["context_id"], supervisor_before["context_id"]);
        assert_eq!(supervisor_after["actor_instance"]["id"], supervisor_before["actor_instance"]["id"]);

        command(&kj, root, &["board", "reply", control_id.as_str(), "checked-once"]).await;
        let envelope = operation_completed(&server, &operation_id, reviewer).await;
        assert_eq!(envelope.status, ShellStatus::Done, "check completed: {envelope:?}");
        assert_eq!(envelope.exit_code, Some(0));
        assert!(envelope.stdout.contains("checked-once"), "{envelope:?}");
        {
            let seen = requests.lock().unwrap();
            let reviewer_calls = seen.iter()
                .filter(|request| serde_json::from_str::<Value>(&request.body).unwrap()["model"] == "rehearsal-model")
                .count();
            assert_eq!(reviewer_calls, 3, "completion with wake_on_completion=false starts no turn");
        }
        assert_eq!(kj.list_contexts().await.unwrap().iter().filter(|c| c.label == "reviewer" && !c.archived).count(), 0);

        let wake_args = vec!["actor".to_string(), "wake".to_string(), actor_id.clone()];
        let client_a = connect_client(addr).await;
        let (kj_a, _) = client_a.bind_kernel().await.unwrap();
        let client_b = connect_client(addr).await;
        let (kj_b, _) = client_b.bind_kernel().await.unwrap();
        let (ra, rb) = tokio::join!(
            kj_a.execute_kj_quiet(root, &wake_args),
            kj_b.execute_kj_quiet(root, &wake_args),
        );
        let (ra, rb) = (ra.unwrap(), rb.unwrap());
        let wins = [ra.exit_code == 0, rb.exit_code == 0].iter().filter(|won| **won).count();
        assert_eq!(wins, 1, "exactly one wake wins: a={} {} b={} {}", ra.exit_code, ra.stderr, rb.exit_code, rb.stderr);
        let (winner, loser) = if ra.exit_code == 0 { (&ra, &rb) } else { (&rb, &ra) };
        assert_ne!(loser.exit_code, 0, "the losing wake is refused");
        let new_context = winner.data.as_ref().and_then(|data| data["context_id"].as_str())
            .expect("wake returns the new context").to_string();
        assert_hex32(&new_context, "woken context id");
        let new_ctx = ContextId::parse(&new_context).unwrap();
        let active = kj.list_contexts().await.unwrap();
        let reviewers: Vec<_> = active.iter().filter(|c| c.label == "reviewer" && !c.archived).collect();
        assert_eq!(reviewers.len(), 1, "one active reviewer context after the race");
        assert_eq!(reviewers[0].id, new_ctx);

        let reviewer_after = command(&kj, root, &["context", "info", "reviewer"]).await.unwrap();
        assert_eq!(reviewer_after["context_id"], new_context);
        assert_eq!(reviewer_after["performer"], performer);
        assert_eq!(reviewer_after["actor_instance"]["id"], actor_id);
        assert_eq!(reviewer_after["actor_instance"]["generation"], 2);
        assert_eq!(reviewer_after["supervisor"]["context"], supervisor_after["context_id"], "supervisor link follows rotation");
        assert_eq!(reviewer_after["supervisor"]["actor_instance_id"], supervisor_after["actor_instance"]["id"]);
        let old_hex = reviewer.to_hex();
        let old_info = command(&kj, root, &["context", "info", old_hex.as_str()]).await.unwrap();
        assert_eq!(old_info["context_state"], "Archived");
        assert!(old_info["actor_instance"].is_null());
        let board_after_wake = command(&kj, root, &["board", "read", topic.as_str()]).await.unwrap();
        assert_eq!(board_after_wake, board_before, "the actor board persists across sleep and wake");
        {
            let seen = requests.lock().unwrap();
            let reviewer_calls = seen.iter()
                .filter(|request| serde_json::from_str::<Value>(&request.body).unwrap()["model"] == "rehearsal-model")
                .count();
            assert_eq!(reviewer_calls, 3, "wake alone starts no inference");
        }

        let wake_blocks = kj.get_blocks(new_ctx, &BlockQuery::All).await.unwrap();
        let assignments = blocks_with(&wake_blocks, "assignment");
        assert_eq!(assignments.len(), 2, "both queued assignments arrive once: {assignments:?}");
        let assignment_a = assignments.iter().find(|(_, _, body, _)| body == GOAL_A).expect("goal a assignment");
        let assignment_b = assignments.iter().find(|(_, _, body, _)| body == GOAL_B).expect("goal b assignment");
        for (assignment, body) in [(assignment_a, GOAL_A), (assignment_b, GOAL_B)] {
            assert_hex32(&assignment.0, "assignment id");
            assert_hex32(&assignment.1, "assignment message id");
            assert_eq!(assignment.3, format!("[assignment {} message {}]\n{body}", assignment.0, assignment.1));
        }
        assert_ne!(assignment_a.0, assignment_b.0);

        *reviewer_commands.lock().unwrap() = vec![
            format!("kj wait --operation '{operation_id}' --timeout 1"),
            format!("kj drift push .reply-to --assignment '{}' '{RESULT_A}'", assignment_a.0),
            format!("kj drift push .reply-to --assignment '{}' '{RESULT_B}'", assignment_b.0),
        ];
        let fresh = connect_client(addr).await;
        let (fresh_kj, _) = fresh.bind_kernel().await.unwrap();
        fresh_kj.join_context(new_ctx, "reviewer").await.unwrap();
        fresh_kj.prompt("resume rehearsal", new_ctx).await.unwrap();
        command(&kj, root, &["wait", "reviewer", "--timeout", "10"]).await;

        let seen = requests.lock().unwrap();
        let bodies: Vec<Value> = seen.iter().map(|request| serde_json::from_str(&request.body).unwrap()).collect();
        let model_requests: Vec<&Value> = bodies.iter().filter(|body| body["model"] == "rehearsal-model").collect();
        assert_eq!(model_requests.len(), 7, "one explicit resume turn, one receipt read and two replies");
        let receipt = find_output(&bodies, "receipt");
        assert!(receipt.contains("checked-once"), "new lease cannot see its check: {receipt}");
        let post_wake = serde_json::to_string(model_requests[3]).unwrap();
        assert!(post_wake.contains(HANDOFF), "the resumed context sees the handoff note");
        assert!(post_wake.contains(&board_handle), "the resumed context sees its persistent board link");
        assert!(post_wake.contains(&operation_id), "the resumed context sees the durable operation id");
        assert_eq!(post_wake.matches(GOAL_A).count(), 1, "goal a appears once");
        assert_eq!(post_wake.matches(GOAL_B).count(), 1, "goal b appears once");
        assert_eq!(post_wake.matches(&assignment_a.0).count(), 1, "assignment a appears once");
        assert_eq!(post_wake.matches(&assignment_b.0).count(), 1, "assignment b appears once");
        assert!(!post_wake.contains(OLD_SENTINEL), "old conversation content is not carried into the woken context");
        assert!(model_requests[3]["tools"].as_array().unwrap().iter().any(|tool| tool["name"] == "shell"));
        drop(seen);

        let sender_a_blocks = kj.get_blocks(sender_a, &BlockQuery::All).await.unwrap();
        let sender_b_blocks = kj.get_blocks(sender_b, &BlockQuery::All).await.unwrap();
        let results_a = blocks_with(&sender_a_blocks, "result");
        let results_b = blocks_with(&sender_b_blocks, "result");
        assert_eq!(results_a.len(), 1, "sender-a gets one result: {results_a:?}");
        assert_eq!(results_a[0].0, assignment_a.0);
        assert_eq!(results_a[0].2, RESULT_A);
        assert_eq!(results_a[0].3, format!("[result {} message {}]\n{RESULT_A}", assignment_a.0, results_a[0].1));
        assert_eq!(results_b.len(), 1, "sender-b gets one result: {results_b:?}");
        assert_eq!(results_b[0].0, assignment_b.0);
        assert_eq!(results_b[0].2, RESULT_B);
        assert_eq!(results_b[0].3, format!("[result {} message {}]\n{RESULT_B}", assignment_b.0, results_b[0].1));
        let reviewer_blocks = kj.get_blocks(new_ctx, &BlockQuery::All).await.unwrap();
        assert_eq!(blocks_with(&reviewer_blocks, "assignment").len(), 2, "assignments are not delivered twice");
        assert!(blocks_with(&reviewer_blocks, "result").is_empty());
        let supervisor_ctx = ContextId::parse(supervisor_after["context_id"].as_str().unwrap()).unwrap();
        let supervisor_blocks = kj.get_blocks(supervisor_ctx, &BlockQuery::All).await.unwrap();
        assert!(blocks_with(&supervisor_blocks, "result").is_empty(), "no reply falls back to the supervisor");
        let old_ops = server.kernel.shell_operations().list_for_context(reviewer).unwrap();
        let new_ops = server.kernel.shell_operations().list_for_context(new_ctx).unwrap();
        assert_eq!(old_ops.len() + new_ops.len(), 1, "the tracked check ran once");
        assert!(kj.list_asks(&AskFilter::default()).await.unwrap().asks.is_empty(), "no pending ask");
    });
}
