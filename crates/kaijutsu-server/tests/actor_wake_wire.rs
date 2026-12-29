//! Suspend and wake a real actor across a supervisor rotation over the wire.

use crate::actor_delivery_wire::{command, shell_call, text};
use crate::common::*;
use kaijutsu_kernel::vfs::VfsOps;
use kaijutsu_types::ContextId;
use serde_json::Value;
const HANDOFF: &str = "resume checklist: review candidate 7";
const OLD_SENTINEL: &str = "old-conversation-sentinel-7c1f";

fn assert_hex32(value: &str, what: &str) {
    assert!(value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit()), "{what}: expected 32 hex, got {value}");
}
#[test]
fn suspend_wake_rebinds_to_the_rotated_supervisor_and_keeps_the_board() {
    run_local(|| async {
        let mut step = 0usize;
        let (base, requests) = kaijutsu_council::test_server::serve_with(move |req| {
            let body: Value = serde_json::from_str(&req.body).unwrap();
            match body["model"].as_str().unwrap() {
                "wake-model" => {
                    let current = step;
                    step += 1;
                    match current {
                        0 => shell_call("post", "kj board post '@actor/self/work' --title Handoff finding"),
                        1 => text("posted"),
                        2 => shell_call("reply", "kj board reply '@actor/self/work/handoff' resumed-reply"),
                        _ => text("resumed"),
                    }
                }
                other => kaijutsu_council::test_server::reply(500, format!(r#"{{"error":{{"message":"unexpected model {other}"}}}}"#)),
            }
        }).await;

        let (addr, server) = start_server_with_kernel_handle().await;
        server.kernel.vfs().write_all(std::path::Path::new("/config/kernel/gate.toml"),
            b"[rc.actor]\nallow = [\"kj board post\", \"kj board reply\"]\n").await.unwrap();

        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap().context_id;
        command(&kj, root, &["backend", "set", "gateway", "--kind", "openai-responses",
            "--base-url", &format!("{base}/v1"), "--key-optional"]).await;
        command(&kj, root, &["backend", "model", "set", "gateway", "wake-model", "--context-window", "128000"]).await;
        for name in ["reviewer-char", "supervisor-char"] {
            seed_character_authority(&server, name, "actor");
            command(&kj, root, &["character", "create", name, "--rc", "actor"]).await;
            command(&kj, root, &["character", "model", "set", name, "gateway/wake-model", "--max-tokens", "2048"]).await;
        }
        let reviewer = create_context_as(&kj, "reviewer", "reviewer-char").await.unwrap();
        let supervisor = create_context_as(&kj, "supervisor", "supervisor-char").await.unwrap();
        command(&kj, root, &["context", "set", "reviewer", "--supervisor", "supervisor"]).await;

        let reviewer_before = command(&kj, root, &["context", "info", "reviewer"]).await.unwrap();
        let supervisor_before = command(&kj, root, &["context", "info", "supervisor"]).await.unwrap();
        let actor_id = reviewer_before["actor_instance"]["id"].as_str().expect("reviewer actor id").to_string();
        let performer = reviewer_before["performer"].as_str().unwrap().to_string();
        assert_hex32(&actor_id, "actor id");
        assert_hex32(&performer, "performer");

        kj.join_context(reviewer, "reviewer").await.unwrap();
        kj.prompt(OLD_SENTINEL, reviewer).await.unwrap();
        command(&kj, root, &["wait", "reviewer", "--timeout", "10"]).await;
        let topic = format!("@actor/{actor_id}/work/handoff");
        let board_before = command(&kj, root, &["board", "read", topic.as_str()]).await.unwrap();
        assert_eq!(board_before["posts"][0]["text"], "finding");
        assert_eq!(board_before["posts"][0]["author_actor_id"], actor_id);

        let suspended = command(&kj, root, &["actor", "suspend", "reviewer", "--handoff", HANDOFF]).await.unwrap();
        assert_eq!(suspended["actor_id"], actor_id, "suspend returns the stable actor id");

        command(&kj, root, &["context", "rotate", "supervisor"]).await;
        let supervisor_after = command(&kj, root, &["context", "info", "supervisor"]).await.unwrap();
        assert_eq!(supervisor_after["predecessor"]["id"], supervisor.to_hex());
        assert_ne!(supervisor_after["context_id"], supervisor_before["context_id"]);
        assert_eq!(supervisor_after["actor_instance"]["id"], supervisor_before["actor_instance"]["id"]);
        let before_wake_requests = requests.lock().unwrap().len();

        let wake = command(&kj, root, &["actor", "wake", actor_id.as_str()]).await.unwrap();
        let new_context = wake["context_id"].as_str().expect("wake returns the new context").to_string();
        assert_hex32(&new_context, "woken context id");
        assert_ne!(new_context, reviewer.to_hex());
        assert_eq!(requests.lock().unwrap().len(), before_wake_requests, "wake starts no inference");

        let reviewer_after = command(&kj, root, &["context", "info", "reviewer"]).await.unwrap();
        assert_eq!(reviewer_after["context_id"], new_context);
        assert_eq!(reviewer_after["performer"], performer);
        assert_eq!(reviewer_after["actor_instance"]["id"], actor_id);
        assert_eq!(reviewer_after["actor_instance"]["generation"], 2);
        assert_eq!(reviewer_after["supervisor"]["context"], supervisor_after["context_id"]);
        assert_eq!(reviewer_after["supervisor"]["actor_instance_id"], supervisor_after["actor_instance"]["id"]);
        let old_hex = reviewer.to_hex();
        let old_info = command(&kj, root, &["context", "info", old_hex.as_str()]).await.unwrap();
        assert_eq!(old_info["context_state"], "Archived");
        assert!(old_info["actor_instance"].is_null());

        let second = kj.execute_kj_quiet(root, &["actor".into(), "wake".into(), actor_id.clone()]).await.unwrap();
        assert_ne!(second.exit_code, 0, "a second wake must be refused: {} {}", second.stderr, second.stdout);
        let active = kj.list_contexts().await.unwrap();
        assert_eq!(active.iter().filter(|c| c.label == "reviewer" && !c.archived).count(), 1, "no duplicate context on refusal");
        let board_after = command(&kj, root, &["board", "read", topic.as_str()]).await.unwrap();
        assert_eq!(board_after, board_before, "the board stays stable across suspension");

        let fresh = connect_client(addr).await;
        let (fresh_kj, _) = fresh.bind_kernel().await.unwrap();
        let new_ctx = ContextId::parse(&new_context).unwrap();
        fresh_kj.join_context(new_ctx, "reviewer").await.unwrap();
        fresh_kj.prompt("resume the review", new_ctx).await.unwrap();
        command(&kj, root, &["wait", "reviewer", "--timeout", "10"]).await;

        let seen = requests.lock().unwrap();
        let bodies: Vec<Value> = seen.iter().map(|request| serde_json::from_str(&request.body).unwrap()).collect();
        let model_requests: Vec<&Value> = bodies.iter().filter(|body| body["model"] == "wake-model").collect();
        assert_eq!(model_requests.len(), 4, "only the two explicit prompts reached the model");
        let first_after_wake = serde_json::to_string(model_requests[2]).unwrap();
        assert!(first_after_wake.contains(HANDOFF), "the refreshed model sees the handoff note");
        assert!(first_after_wake.contains(&format!("@actor/{actor_id}/work")), "the refreshed model sees its board index");
        assert!(!first_after_wake.contains(OLD_SENTINEL), "the refreshed context carries no old user content");
        assert!(model_requests[2]["tools"].as_array().unwrap().iter().any(|tool| tool["name"] == "shell"), "shell stays loaded");
        drop(seen);

        let board_resumed = command(&kj, root, &["board", "read", topic.as_str()]).await.unwrap();
        let reply = board_resumed["posts"].as_array().unwrap().iter()
            .find(|post| post["text"] == "resumed-reply").expect("the woken owner replies on its board");
        assert_eq!(reply["author_actor_id"], actor_id);
        assert_eq!(reply["author_id"], performer);
    });
}
