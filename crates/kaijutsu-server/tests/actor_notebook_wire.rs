//! Actor-owned boards over the real client, kernel and foreground shell path.

use crate::actor_delivery_wire::{command, shell_call, text};
use crate::common::*;
use std::sync::{Arc, Mutex};
use kaijutsu_kernel::vfs::VfsOps;
use kaijutsu_types::{AskFilter, ContextId};
use serde_json::Value;

fn assert_hex32(value: &str, what: &str) {
    assert!(value.len() == 32 && value.bytes().all(|b| b.is_ascii_hexdigit()), "{what}: expected 32 hex, got {value}");
}

#[test]
fn advisory_bands_reach_the_request_once_at_the_character_cap() {
    run_local(|| async {
        let (base, requests) = kaijutsu_council::test_server::serve_with(|_| text("checked")).await;
        let (addr, server) = start_server_with_kernel_handle().await;
        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap().context_id;
        command(&kj, root, &["backend", "set", "gateway", "--kind", "openai-responses",
            "--base-url", &format!("{base}/v1"), "--key-optional"]).await;
        command(&kj, root, &["backend", "model", "set", "gateway", "fixture", "--context-window", "128000"]).await;
        seed_character_authority(&server, "bounded", "actor");
        command(&kj, root, &["character", "create", "bounded", "--rc", "actor"]).await;
        command(&kj, root, &["character", "model", "set", "bounded", "gateway/fixture",
            "--max-tokens", "1024", "--context-cap", "8192"]).await;
        let reader = create_context_as(&kj, "reader", "bounded").await.unwrap();
        kj.join_context(reader, "reader").await.unwrap();
        kj.prompt(&"x".repeat(30_000), reader).await.unwrap();
        command(&kj, root, &["wait", "reader", "--timeout", "10"]).await;
        kj.prompt("continue", reader).await.unwrap();
        command(&kj, root, &["wait", "reader", "--timeout", "10"]).await;
        let blocks = server.kernel.blocks().block_snapshots(reader).unwrap();
        assert_eq!(blocks.iter().filter(|b| b.kind == kaijutsu_types::BlockKind::Notification
            && b.content.contains("Context fill:")).count(), 1);
        let calls = requests.lock().unwrap();
        assert_eq!(calls.len(), 2, "a reminder is not a wake");
        let first = &calls[0].body;
        assert_eq!(first.matches("Context fill:").count(), 1);
        for pct in ["25%", "50%", "75%", "90%"] { assert!(first.contains(pct), "missing {pct}"); }
    });
}

/// Two sibling contexts share one performer and have separate actor IDs. The
/// owner writes its work board from its model turn; the sibling's edit of an
/// explicit post is refused as a board-owner violation and changes nothing.
#[test]
fn actor_boards_keep_owner_writes_and_shared_read_attribution() {
    run_local(|| async {
        let owner_actor = Arc::new(Mutex::new(String::new()));
        let server_owner = owner_actor.clone();
        let mut step = 0usize;
        let (base, requests) = kaijutsu_council::test_server::serve_with(move |req| {
            let body: Value = serde_json::from_str(&req.body).unwrap();
            let answer = match body["model"].as_str().unwrap() {
                "notebook-model" => {
                    let current = step;
                    step += 1;
                    match current {
                        0 => shell_call("post", "kj board post '@actor/self/work' --title Handoff finding"),
                        1 => shell_call("reply", "kj board reply '@actor/self/work/handoff' reply-note"),
                        2 => text("owner wrote"),
                        3 => {
                            let owner = server_owner.lock().unwrap().clone();
                            shell_call("edit", &format!("kj board edit '@actor/{owner}/work/handoff#1' changed"))
                        }
                        _ => text("sibling refused"),
                    }
                }
                other => kaijutsu_council::test_server::reply(
                    500,
                    format!(r#"{{"error":{{"message":"unexpected model {other}"}}}}"#),
                ),
            };
            answer
        }).await;

        let (addr, server) = start_server_with_kernel_handle().await;
        server.kernel.vfs().write_all(
            std::path::Path::new("/config/kernel/gate.toml"),
            b"[rc.actor]\nallow = [\"kj board post\", \"kj board reply\", \"kj board edit\"]\n",
        ).await.unwrap();

        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        let root = kaijutsu_client::choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap().context_id;
        command(&kj, root, &["backend", "set", "gateway", "--kind", "openai-responses",
            "--base-url", &format!("{base}/v1"), "--key-optional"]).await;
        command(&kj, root, &["backend", "model", "set", "gateway", "notebook-model", "--context-window", "128000"]).await;
        seed_character_authority(&server, "actor-char", "actor");
        command(&kj, root, &["character", "create", "actor-char", "--rc", "actor"]).await;
        command(&kj, root, &["character", "model", "set", "actor-char", "gateway/notebook-model", "--max-tokens", "2048"]).await;

        let owner = create_context_as(&kj, "owner", "actor-char").await.unwrap();
        let sibling = create_context_as(&kj, "sibling", "actor-char").await.unwrap();
        let owner_info = command(&kj, root, &["context", "info", "owner"]).await.unwrap();
        let sibling_info = command(&kj, root, &["context", "info", "sibling"]).await.unwrap();
        assert_eq!(owner_info["context_id"], owner.to_hex());
        assert_eq!(sibling_info["context_id"], sibling.to_hex());
        assert_eq!(owner_info["performer"], sibling_info["performer"], "the siblings share one performer");
        let owner_actor_id = owner_info["actor_instance"]["id"].as_str().expect("owner actor id").to_string();
        let sibling_actor_id = sibling_info["actor_instance"]["id"].as_str().expect("sibling actor id").to_string();
        assert_hex32(&owner_actor_id, "owner actor id");
        assert_hex32(&sibling_actor_id, "sibling actor id");
        assert_ne!(owner_actor_id, sibling_actor_id, "siblings have separate actors");
        *owner_actor.lock().unwrap() = owner_actor_id.clone();
        let performer = owner_info["performer"].as_str().unwrap().to_string();
        assert_hex32(&performer, "performer");

        kj.join_context(owner, "owner").await.unwrap();
        kj.prompt("write the notebook", owner).await.unwrap();
        command(&kj, root, &["wait", "owner", "--timeout", "10"]).await;

        let topic = format!("@actor/{owner_actor_id}/work/handoff");
        let before_edit = command(&kj, root, &["board", "read", topic.as_str()]).await.unwrap();
        let posts = before_edit["posts"].as_array().expect("board posts");
        let post = posts.iter().find(|post| post["text"] == "finding").expect("the owner's post");
        assert_eq!(post["author"], "actor-char");
        assert_eq!(post["author_id"], performer);
        assert_eq!(post["author_actor_id"], owner_actor_id);
        let reply = posts.iter().find(|post| post["text"] == "reply-note").expect("the owner's reply");
        assert_eq!(reply["author_id"], performer);
        assert_eq!(reply["author_actor_id"], owner_actor_id);
        let topic_doc = ContextId::parse(before_edit["document_id"].as_str().unwrap()).unwrap();
        let before_blocks = server.kernel.blocks().block_snapshots(topic_doc).unwrap();

        kj.join_context(sibling, "sibling").await.unwrap();
        kj.prompt("try to edit the owner's post", sibling).await.unwrap();
        command(&kj, root, &["wait", "sibling", "--timeout", "10"]).await;

        let after_edit = command(&kj, root, &["board", "read", topic.as_str()]).await.unwrap();
        assert_eq!(after_edit, before_edit, "the refused edit changed no visible post");
        let after_blocks = server.kernel.blocks().block_snapshots(topic_doc).unwrap();
        assert_eq!(after_blocks.len(), before_blocks.len(), "the refused edit made no hidden block write");
        assert_eq!(
            after_blocks.iter().map(|block| block.content.clone()).collect::<Vec<_>>(),
            before_blocks.iter().map(|block| block.content.clone()).collect::<Vec<_>>(),
        );

        let bodies: Vec<Value> = requests.lock().unwrap().iter()
            .map(|request| serde_json::from_str(&request.body).unwrap()).collect();
        let notebook_requests: Vec<&Value> = bodies.iter().filter(|body| body["model"] == "notebook-model").collect();
        assert_eq!(notebook_requests.len(), 5, "owner post/reply and sibling edit turns each reached the model");
        let edit_result = notebook_requests[4]["input"].as_array().unwrap().iter()
            .find(|item| item["type"] == "function_call_output" && item["call_id"] == "edit")
            .expect("the sibling edit's tool result reached the model");
        let output = edit_result["output"].as_str().unwrap();
        assert!(
            output.contains(&format!("only actor {owner_actor_id} can write on this board")),
            "the sibling edit got the explicit board owner refusal: {output}",
        );
        assert!(kj.list_asks(&AskFilter::default()).await.unwrap().asks.is_empty(), "the standing allow leaves no open ask");
    });
}
