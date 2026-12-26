use super::*;
use crate::mcp::{CallContext, InstanceId, KernelCallParams, McpServerLike, servers::BlockToolsServer};
use kaijutsu_types::TurnId;
use tokio_util::sync::CancellationToken;
use crate::kj::test_helpers::s;

async fn siblings() -> (KjDispatcher, KjCaller, KjCaller, String) {
    let d = test_dispatcher().await;
    let (_, root) = seed_root(&d);
    let performer = create_character(&d, "coder", false).await;
    let mut binding = worker_binding();
    binding.grant(Capability::Instance(InstanceId::new(BlockToolsServer::INSTANCE)));
    let start = |label: &str| {
        let context = register_bound_context(&d, label, performer, Some(root), &binding);
        let db = d.kernel_db().lock();
        db.in_transaction(|tx| tx.start_actor_instance(context)).unwrap();
        let epoch = db.begin_continuation(context, 1).unwrap().epoch;
        let turn = TurnId::new();
        db.begin_turn(&crate::TurnStart {
            turn_id: turn, context_id: context, performer, role: crate::model_resolution::MODEL.into(),
            provider: "mock".into(), model: "fixture".into(), started_at: 1,
        }).unwrap();
        let mut caller = caller_as(performer, Some(context));
        caller.inv.bind_turn(turn, Some(epoch));
        (caller, db.actor_instance(context).unwrap().unwrap().id.to_hex())
    };
    let (owner, address) = start("reviewer");
    let (sibling, other) = start("sibling");
    assert_ne!(address, other);
    (d, owner, sibling, format!("@actor/{address}/work"))
}

async fn run(d: &KjDispatcher, caller: &KjCaller, args: &[&str]) -> KjResult {
    d.dispatch(&args.iter().map(|word| s(word)).collect::<Vec<_>>(), caller).await
}

async fn read_post(d: &KjDispatcher, caller: &KjCaller, topic: &str) -> serde_json::Value {
    let read = run(d, caller, &["board", "read", topic]).await;
    match read {
        KjResult::Ok { data: Some(v), .. } => v["posts"][0].clone(),
        _ => panic!("{}", read.message()),
    }
}

const POST: &[&str] = &["board", "post", "@actor/self/work", "--title", "Handoff", "finding"];

#[tokio::test]
async fn shared_reads_keep_character_and_actor_attribution_separate() {
    let (d, owner, sibling, board) = siblings().await;
    let help = run(&d, &owner, &["board", "--help"]).await;
    assert!(help.message().contains("@actor/self/work"), "{}", help.message());
    assert!(run(&d, &owner, &["board", "topics", "@actor/self/work"]).await.is_ok());
    assert!(d.kernel_db().lock().actor_boards(None).unwrap().is_empty());
    let posted = run(&d, &owner, POST).await;
    assert!(posted.is_ok(), "{}", posted.message());
    let topic = format!("{board}/handoff");
    let post = read_post(&d, &sibling, &topic).await;
    assert_eq!(post, read_post(&d, &owner, "@actor/self/work/handoff").await);
    assert_eq!(post["author"], "coder");
    assert_eq!(post["author_id"], owner.inv.actor_id.to_hex());
    assert_eq!(post["author_actor_id"], board.split('/').nth(1).unwrap());
    for (reader, reference) in [(&owner, "@actor/self/work"), (&sibling, board.as_str())] {
        let search = run(&d, reader, &["board", "search", "finding", "--board", reference]).await;
        assert!(search.is_ok() && search.message().contains("finding"), "{}", search.message());
    }
    let named = run(&d, &owner, &["board", "create", "@actor/self/fixtures"]).await;
    assert!(named.is_ok(), "{}", named.message());
    let reply = run(&d, &owner, &["board", "reply", &topic, "--to", "1", "fixed"]).await;
    assert!(reply.is_ok(), "{}", reply.message());
    let edited = run(&d, &owner, &["board", "edit", &format!("{topic}#1"), "reviewed"]).await;
    assert!(edited.is_ok(), "{}", edited.message());
    assert_eq!(read_post(&d, &sibling, &topic).await["text"], "reviewed");
    let read = run(&d, &sibling, &["board", "read", "@actor/reviewer/work/handoff"]).await;
    let KjResult::Ok { data: Some(data), .. } = read else { panic!("{}", read.message()) };
    assert_eq!(data["posts"][1]["author_actor_id"], post["author_actor_id"]);
    assert_eq!(data["posts"][1]["parent_number"], 1);
    let post_ref = format!("{topic}#1");
    for verb in ["hide", "unhide"] {
        let result = run(&d, &owner, &["board", verb, &post_ref]).await;
        assert!(result.is_ok(), "{}", result.message());
    }
    assert!(!run(&d, &owner, &["board", "set", &board, "--policy", "open"]).await.is_ok());
    assert!(run(&d, &sibling, &["board", "list", "--all"]).await.message().contains(&board));
}

#[tokio::test]
async fn attribution_failure_rolls_back_the_topic_and_its_document() {
    let (d, owner, _, _) = siblings().await;
    let before = d.block_store().list_ids_by_kind(DocKind::Topic);
    d.kernel_db().lock().conn_for_test_mut().execute_batch(
        "CREATE TRIGGER fail_attribution BEFORE INSERT ON actor_post_authors
         BEGIN SELECT RAISE(ABORT, 'failed attribution'); END;",
    ).unwrap();
    let result = run(&d, &owner, POST).await;
    assert!(!result.is_ok() && result.message().contains("failed attribution"), "{}", result.message());
    assert_eq!(d.block_store().list_ids_by_kind(DocKind::Topic), before);
    let db = d.kernel_db().lock();
    let actor = db.notebook_actor(&owner.inv, "self").unwrap();
    let board = db.actor_board(actor, "work").unwrap().unwrap();
    assert!(db.list_topics(board.board_id, None, None, None).unwrap().is_empty());
}

#[tokio::test]
async fn only_the_current_owner_can_write_despite_shared_performer() {
    let (d, owner, sibling, board) = siblings().await;
    let unbound = caller_as(owner.inv.actor_id, owner.inv.context_id);
    let mut switched = KjCaller::new(sibling.inv.clone());
    switched.inv.context_id = owner.inv.context_id;
    for caller in [&unbound, &switched] {
        assert!(!run(&d, caller, POST).await.is_ok());
    }
    let posted = run(&d, &owner, POST).await;
    assert!(posted.is_ok(), "{}", posted.message());
    let topic = format!("{board}/handoff");
    let post = format!("{topic}#1");
    let attempts: &[&[&str]] = &[
        &["board", "edit", &post, "changed"], &["board", "hide", &post], &["board", "pin", &topic],
        &["board", "set", &board, "--policy", "open"], &["board", "lock", &topic], &["board", "resolve", &topic],
        &["board", "reply", &topic, "changed"], &["board", "post", &board, "--title", "New", "changed"],
    ];
    let (root, console) = seed_root(&d);
    let person = caller_as(root, Some(console));
    let description = run(&d, &owner, &["board", "set", &board, "--desc", "progress"]).await;
    assert!(description.is_ok() && description.message().contains("owner-only"), "{}", description.message());
    d.kernel_db().lock().finish_turn(owner.inv.turn.unwrap(), 2_000, "end_turn").unwrap();
    for caller in [&sibling, &switched, &unbound, &person, &owner] {
        for args in attempts {
            let res = run(&d, caller, args).await;
            assert!(!res.is_ok(), "{args:?}: {}", res.message());
        }
    }
    assert_eq!(read_post(&d, &owner, &topic).await["text"], "finding");
}

#[tokio::test]
async fn raw_block_commands_and_mcp_cannot_change_actor_posts() {
    let (d, owner, sibling, board) = siblings().await;
    let posted = run(&d, &owner, POST).await;
    assert!(posted.is_ok(), "{}", posted.message());
    let topic = format!("{board}/handoff");
    let post = read_post(&d, &sibling, &topic).await;
    let key = post["block_id"].as_str().unwrap();
    let attempts: &[&[&str]] = &[
        &["block", "edit", key, "replace", "--start", "1", "--end", "1", "--content", "changed"],
        &["block", "append", key, "--text", "changed"], &["block", "status", key, "pending"],
    ];
    for args in attempts {
        let result = run(&d, &sibling, args).await;
        assert!(!result.is_ok() && result.message().contains("board"), "{args:?}: {}", result.message());
    }
    let server = BlockToolsServer::new(d.block_store().clone(), d.kernel().cas().clone(), d.kernel().vfs().clone());
    let call = CallContext::of(sibling.inv.clone(), d.kernel_id());
    for (name, arguments) in [
        ("block_splice", serde_json::json!({"block_id": key, "offset": 0, "delete_count": 1, "insert": "x"})),
        ("block_edit", serde_json::json!({"block_id": key, "operations": [
            {"op": "replace", "start_line": 1, "end_line": 1, "content": "changed"}]})),
    ] {
        let params = KernelCallParams { instance: server.instance_id().clone(), tool: name.into(), arguments };
        let result = server.call_tool(params, &call, CancellationToken::new()).await;
        assert!(result.as_ref().is_err_and(|e| e.to_string().contains("board")), "{name}: {result:?}");
    }
    // Append and stage use the caller's document, not the key's document.
    // Even a caller bound directly to the topic must hit the store fence.
    let id = BlockId::from_key(key).unwrap();
    let bound = caller_as(sibling.inv.actor_id, Some(id.context_id));
    let append = KernelCallParams { instance: server.instance_id().clone(), tool: "block_append".into(),
        arguments: serde_json::json!({"block_id": key, "content": "changed"}) };
    let result = server.call_tool(append, &CallContext::of(bound.inv.clone(), d.kernel_id()), CancellationToken::new()).await;
    assert!(result.as_ref().is_err_and(|e| e.to_string().contains("board")), "append: {result:?}");
    assert!(!run(&d, &bound, &["stage", "exclude", key]).await.is_ok());
    assert!(d.block_store().set_excluded(id.context_id, &id, true).is_err());
    assert!(d.block_store().delete_block(id.context_id, &id).is_err());
    assert!(d.block_store().get_or_create_draft(id.context_id, sibling.inv.actor_id).is_err());
    assert!(d.block_store().delete_document(id.context_id).is_err());
    assert_eq!(read_post(&d, &owner, &topic).await, post);
}
