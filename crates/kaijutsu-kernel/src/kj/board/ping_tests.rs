use super::*;

#[test]
fn board_ping_requires_an_immediate_write_and_appears_in_help() {
    for args in [vec!["post", ".", "--title", "Notes"], vec!["reply", "./notes"]] {
        let err = BoardArgs::try_parse_from(args.iter().copied().chain(["--ping", "desk", "--vi"])).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict, "{err}");
        let help = crate::kj::effect::render_help(&["board", args[0], "--help"].map(s)).unwrap();
        println!("{help}");
        assert!(help.contains("--ping <TARGET>"));
        let argv: Vec<_> = ["board"].into_iter().chain(args).chain(["--ping", "desk", "text"]).map(s).collect();
        assert_eq!(classify(&argv).unwrap(), Effect::Write);
    }
}

async fn ping_fixture(d: &KjDispatcher) -> (KjCaller, ContextId, PrincipalId) {
    let (_, root) = seed_root(d);
    let author = create_character(d, "writer", false).await;
    let reviewer = create_character(d, "reviewer", false).await;
    let target = register_bound_context(d, "desk", reviewer, Some(root), &supervisor_binding());
    let ctx = register_bound_context(d, "lane", author, Some(target), &worker_binding());
    d.block_store().create_document(target, DocKind::Conversation, None).unwrap();
    crate::kj::test_helpers::insert_text_block(d, target, "seed");
    (caller_as(author, Some(ctx)), target, reviewer)
}

#[tokio::test]
async fn board_ping_is_explicit_and_uses_the_published_post_for_the_notice() {
    use crate::flows::TurnFlow;
    let d = Arc::new(test_dispatcher().await);
    let (caller, target, reviewer) = ping_fixture(&d).await;
    let mut requested = d.kernel().turn_flows().subscribe("turn.requested");
    let post = ["board", "post", ".", "--title", "Notes", "first"].map(s);
    let reply = ["board", "reply", "./notes", "second"].map(s);
    let literal = ["board", "reply", "./notes", "literal", "--ping", "desk"].map(s);
    let operand = ["board", "reply", "./notes", "--", "--ping", "desk", "text"].map(s);
    for args in [&post[..], &reply[..], &literal[..], &operand[..]] {
        let res = d.dispatch(args, &caller).await;
        assert!(data_of(&res).get("ping").is_none());
    }
    assert!(requested.try_recv().is_none());
    assert_eq!(d.block_store().block_snapshots(target).unwrap().len(), 1);
    let post = ["board", "post", ".supervisor", "--title", "Ready", "--ping", ".supervisor", "private body"].map(s);
    let res = d.dispatch(&post, &caller).await;
    assert!(res.message().contains("pinged 'desk'"), "{res:?}");
    assert_eq!(data_of(&res)["ping"]["status"], "acknowledged");
    assert_eq!(data_of(&res)["ping"]["context_id"], target.to_hex());
    let event = requested.try_recv().expect("one turn request for the supervisor");
    assert!(matches!(event.payload, TurnFlow::Requested { context_id, principal_id, .. }
        if context_id == target && principal_id == caller.inv.actor_id));
    let notice = d.block_store().block_snapshots(target).unwrap().pop().unwrap();
    assert_eq!((notice.role, notice.kind, notice.author()), (Role::System, BlockKind::Notification, PrincipalId::system()));
    assert!(notice.content.contains("\"Ready\" #1"), "{}", notice.content);
    assert!(!notice.content.contains("private body"));

    let hide = ["board", "hide", "./ready#1"].map(s);
    assert!(d.dispatch(&hide, &caller_as(reviewer, Some(target))).await.is_ok());
    let peer_id = create_character(&d, "reader", false).await;
    let peer = register_bound_context(&d, "peer", peer_id, Some(target), &worker_binding());
    d.block_store().create_document(peer, DocKind::Conversation, None).unwrap();
    crate::kj::test_helpers::insert_text_block(&d, peer, "seed");
    let lease = d.kernel().turns().begin(peer);
    d.kernel().turns().open_ingress(peer, lease.id(), lease.interrupt());
    let shell = board_shell(&d, &caller).await;
    let result = shell.execute_with_options(
        "kj board reply '.supervisor/ready' --ping 'peer' --json 'next body'", kaish_kernel::ExecuteOptions::default(),
    ).await.unwrap();
    assert!(result.ok(), "{result:?}");
    let json: serde_json::Value = serde_json::from_str(&result.text_out()).unwrap();
    assert_eq!(json["post_number"], 2);
    assert_eq!(json["ping"]["context_id"], peer.to_hex());
    assert_eq!(json["ping"]["status"], "acknowledged");
    let input = d.kernel().turns().close_ingress(peer, lease.id());
    assert_eq!(input.len(), 1);
    assert!(matches!(input[0].wake, crate::runtime::turn_state::Wake::Ping { principal } if principal == caller.inv.actor_id));
    assert!(requested.try_recv().is_none(), "busy target must not get a second turn");
    let notice = d.block_store().block_snapshots(peer).unwrap().pop().unwrap();
    assert!(notice.content.contains("\"Ready\" #2"), "{}", notice.content);
    assert!(!notice.content.contains("next body"));
}

#[tokio::test]
async fn board_ping_refuses_bad_targets_before_writing() {
    let d = test_dispatcher().await;
    let (caller, target, reviewer) = ping_fixture(&d).await;
    let mut requested = d.kernel().turn_flows().subscribe("turn.requested");
    d.kernel_db().lock().set_character_accepts_pings(reviewer, false).unwrap();
    for (dest, reason) in [
        ("missing-lane", "missing-lane"), (".", "own context"),
        (".supervisor.supervisor", "console"), ("desk", "does not accept pings"),
    ] {
        let args = ["board", "post", ".", "--title", "Notes", "--ping", dest, "first"].map(s);
        let res = d.dispatch(&args, &caller).await;
        assert!(!res.is_ok() && res.message().contains(reason), "{res:?}");
    }
    let ctx = caller.require_context().unwrap();
    assert!(d.kernel_db().lock().get_context(ctx).unwrap().unwrap().board_id.is_none());
    let post = d.dispatch(&["board", "post", ".", "--title", "Notes", "first"].map(s), &caller).await;
    let id = data_str(&post, "short_id");
    let reply = ["board", "reply", &id, "--ping", &target.to_hex(), "next"].map(s);
    let res = d.dispatch(&reply, &caller).await;
    assert!(!res.is_ok() && res.message().contains("does not accept pings"), "{res:?}");
    let res = d.dispatch(&reply, &caller_as(caller.inv.actor_id, None)).await;
    assert!(!res.is_ok() && res.message().contains("no active context"), "{res:?}");
    assert_eq!(topic_row(&d, &id).post_count, 1);
    assert!(requested.try_recv().is_none());
}

#[tokio::test]
async fn board_ping_skips_held_posts_and_failed_writes() {
    let d = test_dispatcher().await;
    let (caller, target, reviewer) = ping_fixture(&d).await;
    let owner = caller_as(reviewer, Some(target));
    let create = ["board", "create", "notes", "--policy", "curated"].map(s);
    assert!(d.dispatch(&create, &owner).await.is_ok());
    let mut requested = d.kernel().turn_flows().subscribe("turn.requested");
    let post = ["board", "post", "reviewer/notes", "--title", "Ready", "--ping", "desk", "first"].map(s);
    let res = d.dispatch(&post, &caller).await;
    assert_eq!(data_of(&res)["held"], true);
    assert_eq!(data_of(&res)["ping"]["status"], "skipped");
    let release = d.dispatch(&[s("ledger"), s("allow"), data_str(&res, "ask_id")], &owner).await;
    assert!(release.is_ok(), "{release:?}");
    let held = ["board", "reply", "reviewer/notes/ready", "--ping", "desk", "next"].map(s);
    let res = d.dispatch(&held, &caller).await;
    assert_eq!(data_of(&res)["held"], true);
    assert_eq!(data_of(&res)["ping"]["status"], "skipped");
    let reply = ["board", "reply", "reviewer/notes/ready", "--ping", "desk", "--to", "99", "next"].map(s);
    assert!(!d.dispatch(&reply, &caller).await.is_ok());
    assert_eq!(d.block_store().block_snapshots(target).unwrap().len(), 1);
    assert!(requested.try_recv().is_none());
}

#[tokio::test]
async fn board_ping_to_a_client_is_a_no_op_even_when_the_performer_opts_out() {
    let d = test_dispatcher().await;
    let (caller, supervisor, performer) = ping_fixture(&d).await;
    let client = crate::kj::test_helpers::register_context(&d, Some("external"), Some(supervisor), caller.inv.actor_id);
    d.kernel_db().lock().write_context_character_client(client, performer, Some(supervisor)).unwrap();
    d.kernel_db().lock().set_character_accepts_pings(performer, false).unwrap();
    d.block_store().create_document(client, DocKind::Conversation, None).unwrap();
    crate::kj::test_helpers::insert_text_block(&d, client, "seed");
    let mut requested = d.kernel().turn_flows().subscribe("turn.requested");
    let post = ["board", "post", ".", "--title", "Ready", "--ping", "external", "first"].map(s);
    let res = d.dispatch(&post, &caller).await;
    assert!(res.message().contains("external client"), "{res:?}");
    assert_eq!(data_of(&res)["ping"]["status"], "client_driven");
    assert_eq!(data_of(&res)["ping"]["client_driven"], true);
    assert_eq!(data_of(&res)["ping"]["turn"], "none");
    assert_eq!(d.block_store().block_snapshots(client).unwrap().len(), 1);
    assert!(requested.try_recv().is_none());
}

#[tokio::test]
async fn board_ping_respects_refusal_holds_and_reports_rate_failure_after_publish() {
    let d = test_dispatcher().await;
    let (caller, target, performer) = ping_fixture(&d).await;
    let turn_id = kaijutsu_types::TurnId::new();
    {
        let db = d.kernel_db().lock();
        db.begin_turn(&crate::TurnStart {
            turn_id, context_id: target, performer, role: "model".into(), provider: "mock".into(),
            model: "mock-model".into(), started_at: 1_000,
        }).unwrap();
        db.finish_turn(turn_id, 2_000, "refused").unwrap();
    }
    let mut requested = d.kernel().turn_flows().subscribe("turn.requested");
    d.ping_rate_limiter().configure(2, 60_000);
    let post = ["board", "post", ".", "--title", "Ready", "--ping", "desk", "first"].map(s);
    let res = d.dispatch(&post, &caller).await;
    assert_eq!(data_of(&res)["ping"]["status"], "acknowledged");
    assert_eq!(d.block_store().block_snapshots(target).unwrap().len(), 1);
    assert!(requested.try_recv().is_none());
    d.kernel_db().lock().release_refusal_hold(target, turn_id).unwrap();
    assert!(d.dispatch(&["ping", "desk"].map(s), &caller).await.is_ok());
    let reply = ["board", "reply", "./ready", "--ping", "desk", "second"].map(s);
    let res = d.dispatch(&reply, &caller).await;
    assert!(res.message().contains("rate limit exceeded"), "{res:?}");
    assert_eq!(data_of(&res)["post_number"], 2);
    assert_eq!(data_of(&res)["ping"]["status"], "failed");
    assert_eq!(topic_row(&d, &data_str(&res, "short_id")).post_count, 2);
}
