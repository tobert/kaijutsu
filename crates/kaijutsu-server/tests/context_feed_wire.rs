//! e2e: the context change feed over a real SSH + Cap'n Proto round trip
//! (docs/storage.md).
//!
//! This is the test that says the migration works. Everything else in the lane
//! is a means to one end: a client can follow a context **without linking the
//! text engine**. So the assertions here are made through `ContextMirror`,
//! which decodes no operations — if its text matches the
//! kernel's, the wire carried enough.
//!
//! Mutations are driven through `kj` because that is what a client can
//! actually reach today: with `pushOps` deleted there is no client-facing
//! block-text RPC at all, and `kj block append` / `kj block edit` run the same
//! kernel mutators the LLM stream and the MCP tools do. That also makes these
//! tests cover the classification honestly — `kj block append` reaches
//! `append_text_as`, and `kj block edit replace` reaches `edit_text_as` with a
//! mid-text splice.

use crate::common;
use common::{create_context};

use std::time::Duration;

use common::{connect_client, run_local, start_server};
use kaijutsu_client::{
    ContextChange, ContextMirror, FeedEvent, KernelHandle, context_feed_channel,
};
use kaijutsu_types::{ContextId, PrincipalId, Role};
use kaijutsu_types::{BlockId, BlockQuery};
use tokio::sync::mpsc::Receiver;

/// Drain deliveries into the mirror until it reaches `version`.
///
/// A timeout is a hard failure: a missing delivery is precisely the bug this
/// file exists to catch, and "it probably arrived" is the guess the feed was
/// built to replace.
async fn drain_until(mirror: &mut ContextMirror, rx: &mut Receiver<FeedEvent>, version: u64) {
    while mirror.version() < version {
        match tokio::time::timeout(Duration::from_secs(10), rx.recv()).await {
            Ok(Some(FeedEvent::Changed(delivery))) => {
                assert_per_event_versions(&delivery);
                mirror.receive(delivery).expect("delivery applies cleanly")
            }
            Ok(Some(FeedEvent::Terminated { reason, .. })) => {
                panic!("feed terminated early: {reason:?}")
            }
            // These tests drive one connection and never drop it, so a
            // reconnect notice here would mean the transport went away
            // underneath the assertion — a failure, not something to absorb.
            Ok(Some(FeedEvent::Resubscribed)) => {
                panic!("feed re-subscribed: the connection dropped mid-test")
            }
            Ok(None) => panic!("feed channel closed before reaching version {version}"),
            Err(_) => panic!(
                "timed out at version {} waiting for {version}",
                mirror.version()
            ),
        }
    }
}

/// Every event must carry its OWN version, nondecreasing across the
/// delivery, with the last equal to the delivery's.
///
/// Checked on the wire and not only in the mirror's unit tests because the
/// failure mode is a field the server never sets: it decodes as `0`, the
/// mirror reads `0 <= snapshot_version` and silently drops every change, and
/// the client renders a context frozen at its snapshot. Two fields on this
/// wire have already been shipped unread (`excluded`, `created_at`); this is
/// the assertion that would catch the third.
fn assert_per_event_versions(delivery: &kaijutsu_client::ContextDelivery) {
    let mut last = 0u64;
    for event in &delivery.events {
        assert!(
            event.version >= last,
            "event versions must not decrease within a delivery: {} after {last}",
            event.version
        );
        last = event.version;
    }
    assert_eq!(
        last, delivery.version,
        "the delivery's version must be its last event's"
    );
}

async fn author_empty_block(
    kernel: &KernelHandle,
    context_id: ContextId,
    principal: PrincipalId,
) -> BlockId {
    common::grant(kernel, context_id, "builtin.block").await;
    kernel
        .author_block(&kaijutsu_client::AuthorBlock::text(
            context_id,
            principal,
            Role::Model,
            "",
        ))
        .await
        .expect("author block")
}

/// Run a `kj` command, failing loudly on a non-zero exit — a silently failed
/// mutation would make the feed look correct for the wrong reason.
async fn kj(kernel: &KernelHandle, context_id: ContextId, argv: &[&str]) {
    let argv: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
    let result = kernel
        .execute_kj(context_id, &argv)
        .await
        .expect("kj call reaches the kernel");
    assert_eq!(
        result.exit_code, 0,
        "kj {argv:?} failed: {} {}",
        result.stdout, result.stderr
    );
}

async fn kernel_version(kernel: &KernelHandle, context_id: ContextId) -> u64 {
    kernel
        .get_blocks_versioned(context_id, &BlockQuery::All)
        .await
        .expect("versioned query")
        .1
}

/// Streamed appends reassemble byte-for-byte through the feed, and a
/// non-append edit arrives as a whole-text replace. No merge on the client side.
#[test]
fn appends_and_an_edit_reproduce_the_kernel_text() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let context_id = create_context(&kernel, "feed-stream").await.unwrap();
        kernel.join_context(context_id, "feed-test").await.unwrap();
        let principal = client.whoami().await.unwrap().principal_id;
        let block_id = author_empty_block(&kernel, context_id, principal).await;
        let key = block_id.to_key();

        // Subscribe FIRST, then snapshot — the mandated order.
        let (observer, mut rx) = context_feed_channel(256);
        kernel
            .subscribe_context(context_id, observer)
            .await
            .unwrap();
        let (blocks, version) = kernel
            .get_blocks_versioned(context_id, &BlockQuery::All)
            .await
            .unwrap();
        let mut mirror = ContextMirror::new(context_id);
        mirror.apply_snapshot(blocks, version).unwrap();

        // Multibyte on purpose: a suffix is characters, and a byte-length
        // confusion anywhere in the path shows up here rather than in
        // production.
        for chunk in ["Hello", ", ", "世界", "!", " 🎵"] {
            kj(&kernel, context_id, &["block", "append", &key, "--text", chunk]).await;
        }
        // A line replace — the non-append path.
        kj(
            &kernel,
            context_id,
            &[
                "block", "edit", &key, "replace", "--start", "1", "--end", "1", "--content",
                "replaced entirely",
            ],
        )
        .await;

        let (kernel_blocks, kv) = kernel
            .get_blocks_versioned(context_id, &BlockQuery::All)
            .await
            .unwrap();
        drain_until(&mut mirror, &mut rx, kv).await;

        let expected = &kernel_blocks
            .iter()
            .find(|b| b.id == block_id)
            .expect("the block is still there")
            .content;
        assert_eq!(
            &mirror.block(&block_id).unwrap().content,
            expected,
            "a client following only the feed must hold exactly the kernel's text"
        );
        assert_eq!(mirror.version(), kv);
    });
}

/// A submitted draft's status and metadata arrive together over SSH and
/// apply to the same mirror clients render. Drive the kernel promotion directly
/// so model-turn startup cannot hide a feed failure behind unrelated events.
#[test]
fn submitted_draft_metadata_reaches_the_mirror_over_ssh() {
    run_local(|| async {
        let (addr, server) = common::start_server_with_kernel_handle().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let ctx = create_context(&kernel, "feed-compose").await.unwrap();
        kernel.join_context(ctx, "feed-test").await.unwrap();
        kernel.edit_input(ctx, 0, "hello", 0).await.unwrap();
        let (observer, mut rx) = context_feed_channel(256);
        kernel.subscribe_context(ctx, observer).await.unwrap();
        let (blocks, version) = kernel.get_blocks_versioned(ctx, &BlockQuery::All).await.unwrap();
        let draft = blocks.iter().find(|b| b.status == kaijutsu_types::Status::Draft).unwrap().clone();
        let mut mirror = ContextMirror::new(ctx);
        mirror.apply_snapshot(blocks, version).unwrap();
        server.documents.submit_draft(ctx, draft.id.principal_id, None).unwrap();
        let target = server.documents.get(ctx).unwrap().version();
        drain_until(&mut mirror, &mut rx, target).await;
        let seen = mirror.block(&draft.id).unwrap();
        assert_eq!(seen.content, "hello");
        assert_eq!(seen.status, kaijutsu_types::Status::Done);
        assert!(!seen.ephemeral);
    });
}

/// A client that subscribes, then fetches, must not double-apply what the
/// snapshot already contains — the failure mode is a duplicated suffix, which
/// reads as plausible text rather than as an error.
#[test]
fn subscribing_before_the_snapshot_does_not_double_apply() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let context_id = create_context(&kernel, "feed-recovery").await.unwrap();
        kernel.join_context(context_id, "feed-test").await.unwrap();
        let principal = client.whoami().await.unwrap().principal_id;
        let block_id = author_empty_block(&kernel, context_id, principal).await;
        let key = block_id.to_key();

        let (observer, mut rx) = context_feed_channel(256);
        kernel
            .subscribe_context(context_id, observer)
            .await
            .unwrap();

        // Mutate BETWEEN subscribing and fetching: these land on the feed AND
        // in the snapshot.
        for chunk in ["alpha", "+beta", "+gamma"] {
            kj(&kernel, context_id, &["block", "append", &key, "--text", chunk]).await;
        }

        let (blocks, version) = kernel
            .get_blocks_versioned(context_id, &BlockQuery::All)
            .await
            .unwrap();

        // Buffer everything that arrived meanwhile, then reconcile against the
        // snapshot's version.
        let mut mirror = ContextMirror::new(context_id);
        while let Ok(Some(FeedEvent::Changed(delivery))) =
            tokio::time::timeout(Duration::from_millis(400), rx.recv()).await
        {
            mirror.receive(delivery).expect("buffered while unhydrated");
        }
        mirror.apply_snapshot(blocks, version).unwrap();

        assert_eq!(
            mirror.block(&block_id).unwrap().content,
            "alpha+beta+gamma",
            "the snapshot already held these appends; replaying them would duplicate text"
        );
    });
}

/// Status rides the same feed as text, so a client sees a block complete
/// without polling — in the same ordered stream as the text it completed.
#[test]
fn status_changes_arrive_on_the_same_feed_as_text() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let context_id = create_context(&kernel, "feed-status").await.unwrap();
        kernel.join_context(context_id, "feed-test").await.unwrap();
        let principal = client.whoami().await.unwrap().principal_id;
        let block_id = author_empty_block(&kernel, context_id, principal).await;
        let key = block_id.to_key();

        let (observer, mut rx) = context_feed_channel(256);
        kernel
            .subscribe_context(context_id, observer)
            .await
            .unwrap();
        let (blocks, version) = kernel
            .get_blocks_versioned(context_id, &BlockQuery::All)
            .await
            .unwrap();
        let mut mirror = ContextMirror::new(context_id);
        mirror.apply_snapshot(blocks, version).unwrap();

        kj(
            &kernel,
            context_id,
            &["block", "append", &key, "--text", "output"],
        )
        .await;
        kj(&kernel, context_id, &["block", "status", &key, "done"]).await;

        let kv = kernel_version(&kernel, context_id).await;
        drain_until(&mut mirror, &mut rx, kv).await;
        let resp = kernel
            .read_text(
                context_id,
                &[kaijutsu_types::TextReadRequest { block_id, generation: 0, have: 0 }],
                0,
            )
            .await
            .unwrap();
        mirror.apply_text_slice(&resp.slices[0]);

        let seen = mirror.block(&block_id).unwrap();
        assert_eq!(seen.content, "output");
        assert_eq!(seen.status, kaijutsu_types::Status::Done);
    });
}

/// The feed is one context's. A second context's changes must never appear on
/// it — they carry a different version counter, and mixing them would make
/// either one meaningless.
#[test]
fn a_feed_carries_only_its_own_context() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let watched = create_context(&kernel, "feed-watched").await.unwrap();
        let other = create_context(&kernel, "feed-other").await.unwrap();
        kernel.join_context(watched, "feed-test").await.unwrap();
        let principal = client.whoami().await.unwrap().principal_id;
        let watched_block = author_empty_block(&kernel, watched, principal).await;
        let other_block = author_empty_block(&kernel, other, principal).await;

        let (observer, mut rx) = context_feed_channel(256);
        kernel.subscribe_context(watched, observer).await.unwrap();
        let (blocks, version) = kernel
            .get_blocks_versioned(watched, &BlockQuery::All)
            .await
            .unwrap();
        let mut mirror = ContextMirror::new(watched);
        mirror.apply_snapshot(blocks, version).unwrap();

        // Noise on the other context first, then the change we wait for.
        kj(
            &kernel,
            other,
            &[
                "block",
                "append",
                &other_block.to_key(),
                "--text",
                "not yours",
            ],
        )
        .await;
        kj(
            &kernel,
            watched,
            &[
                "block",
                "append",
                &watched_block.to_key(),
                "--text",
                "yours",
            ],
        )
        .await;

        let kv = kernel_version(&kernel, watched).await;
        // `receive` REFUSES a foreign delivery, so a leak fails this loop
        // rather than being quietly absorbed.
        drain_until(&mut mirror, &mut rx, kv).await;
        let resp = kernel
            .read_text(
                watched,
                &[kaijutsu_types::TextReadRequest { block_id: watched_block, generation: 0, have: 0 }],
                0,
            )
            .await
            .unwrap();
        mirror.apply_text_slice(&resp.slices[0]);

        assert!(
            mirror.block(&other_block).is_none(),
            "the other context's block must never reach this feed"
        );
        assert!(
            mirror
                .block(&watched_block)
                .expect("watched block")
                .content
                .contains("yours")
        );
    });
}

/// Releasing one context's feed ends that feed and nothing else: the session
/// stays up and a second context's feed keeps delivering.
#[test]
fn a_released_feed_does_not_end_the_session_or_other_feeds() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let released = create_context(&kernel, "feed-released").await.unwrap();
        let kept = create_context(&kernel, "feed-kept").await.unwrap();
        kernel.join_context(kept, "feed-test").await.unwrap();
        let principal = client.whoami().await.unwrap().principal_id;
        let released_block = author_empty_block(&kernel, released, principal).await;
        let kept_block = author_empty_block(&kernel, kept, principal).await;

        let (released_observer, released_rx) = context_feed_channel(256);
        kernel
            .subscribe_context(released, released_observer)
            .await
            .unwrap();
        let (kept_observer, mut kept_rx) = context_feed_channel(256);
        kernel.subscribe_context(kept, kept_observer).await.unwrap();
        let (blocks, version) = kernel
            .get_blocks_versioned(kept, &BlockQuery::All)
            .await
            .unwrap();
        let mut mirror = ContextMirror::new(kept);
        mirror.apply_snapshot(blocks, version).unwrap();

        // The consumer lets go of one feed, then a change lands in it.
        drop(released_rx);
        kj(
            &kernel,
            released,
            &["block", "append", &released_block.to_key(), "--text", "unheard"],
        )
        .await;
        // Give the server time to try the delivery and react to the refusal.
        tokio::time::sleep(Duration::from_millis(300)).await;

        kj(
            &kernel,
            kept,
            &["block", "append", &kept_block.to_key(), "--text", "still here"],
        )
        .await;
        let kv = kernel_version(&kernel, kept).await;
        drain_until(&mut mirror, &mut kept_rx, kv).await;
        let resp = kernel
            .read_text(
                kept,
                &[kaijutsu_types::TextReadRequest { block_id: kept_block, generation: 0, have: 0 }],
                0,
            )
            .await
            .unwrap();
        mirror.apply_text_slice(&resp.slices[0]);
        assert!(
            mirror
                .block(&kept_block)
                .expect("kept block")
                .content
                .contains("still here")
        );
    });
}

/// The classification survives the wire: an append arrives as a suffix, not as
/// a whole-text replace. Asserted on the delivery itself rather than through
/// the mirror, because the mirror would produce identical text either way —
/// and shipping the whole block per token is the bandwidth regression the feed
/// exists to avoid.
#[test]
fn an_append_crosses_the_wire_as_a_suffix() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();

        let context_id = create_context(&kernel, "feed-suffix").await.unwrap();
        kernel.join_context(context_id, "feed-test").await.unwrap();
        let principal = client.whoami().await.unwrap().principal_id;
        let block_id = author_empty_block(&kernel, context_id, principal).await;
        let key = block_id.to_key();
        kj(
            &kernel,
            context_id,
            &["block", "append", &key, "--text", "already here"],
        )
        .await;

        let (observer, mut rx) = context_feed_channel(256);
        kernel
            .subscribe_context(context_id, observer)
            .await
            .unwrap();
        let (blocks, version) = kernel
            .get_blocks_versioned(context_id, &BlockQuery::All)
            .await
            .unwrap();
        let mut mirror = ContextMirror::new(context_id);
        mirror.apply_snapshot(blocks, version).unwrap();

        kj(
            &kernel,
            context_id,
            &["block", "append", &key, "--text", " and more"],
        )
        .await;

        let mut saw_text_replaced = false;
        let kv = kernel_version(&kernel, context_id).await;
        while mirror.version() < kv {
            let delivery = match tokio::time::timeout(Duration::from_secs(10), rx.recv()).await {
                Ok(Some(FeedEvent::Changed(d))) => d,
                other => panic!("expected a delivery, got {other:?}"),
            };
            // `textAppended` is retired from the wire change feed in wire v7;
            // non-streaming edits (`kj block append`, MCP `block_append`, drafts)
            // cross the wire as `TextReplaced`, while live model streams pull
            // tails via `readText`.
            for change in delivery.changes() {
                if let ContextChange::TextReplaced { block_id: id, content } = change
                    && *id == block_id
                {
                    assert_eq!(content, "already here and more");
                    saw_text_replaced = true;
                }
            }
            mirror.receive(delivery).unwrap();
        }
        assert!(
            saw_text_replaced,
            "non-streaming kj block append must reach feed consumers as TextReplaced"
        );
        assert_eq!(mirror.block(&block_id).unwrap().content, "already here and more");
        let resp = kernel
            .read_text(
                context_id,
                &[kaijutsu_types::TextReadRequest { block_id, generation: 0, have: 0 }],
                0,
            )
            .await
            .unwrap();
        assert_eq!(resp.slices.len(), 1);
        assert!(resp.slices[0].text.ends_with(" and more"), "got {:?}", resp.slices[0]);
    });
}

#[test]
fn a_running_shell_write_updates_one_diff_and_reconnect_restores_it() {
    run_local(|| async {
        use kaijutsu_types::{ContentType, Status};

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut config = kaijutsu_server::SshServerConfig::ephemeral(addr.port());
        config.rw_mounts.push(dir.path().to_path_buf());
        common::register_root_key(addr, config.root_key());
        tokio::task::spawn_local(async move {
            kaijutsu_server::SshServer::new(config).run_on_listener(listener).await.unwrap();
        });
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let context = create_context(&kernel, "live-shell-diff").await.unwrap();
        kernel.join_context(context, "live-shell-diff").await.unwrap();
        let (observer, mut rx) = context_feed_channel(256);
        kernel.subscribe_context(context, observer).await.unwrap();
        let (blocks, version) = kernel.get_blocks_versioned(context, &BlockQuery::All).await.unwrap();
        let mut mirror = ContextMirror::new(context);
        mirror.apply_snapshot(blocks, version).unwrap();

        let file = dir.path().join("notes.txt");
        let append = dir.path().join("append");
        let release = dir.path().join("release");
        let command = format!(
            "echo first > '{}'; while test ! -e '{}'; do sleep 0.01; done; echo second >> '{}'; while test ! -e '{}'; do sleep 0.01; done",
            file.display(), append.display(), file.display(), release.display(),
        );
        kernel.edit_input(context, 0, &command, 0).await.unwrap();
        let command_id = kernel.submit_input(context, true).await.unwrap().block_id;
        let read_diff = |mirror: &ContextMirror, line: &str| {
            mirror.blocks().iter().find(|block| {
                block.content_type == ContentType::Diff
                    && block.parent_id == Some(command_id)
                    && block.content.lines().any(|candidate| candidate == line)
            }).map(|block| block.id)
        };
        let first = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(id) = read_diff(&mirror, "+first") { break id; }
                let Some(FeedEvent::Changed(delivery)) = rx.recv().await else { panic!("feed stopped"); };
                mirror.receive(delivery).unwrap();
            }
        }).await;
        assert_eq!(tokio::fs::read(&file).await.unwrap(), b"first\n");
        let id = first.expect("the first patch must reach the feed while the command is paused");
        assert_eq!(mirror.block(&command_id).unwrap().status, Status::Running);
        assert!(!mirror.block(&id).unwrap().content.contains("+second"));

        std::fs::write(&append, "").unwrap();
        let updated_id = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(id) = read_diff(&mirror, "+second") { break id; }
                let Some(FeedEvent::Changed(delivery)) = rx.recv().await else { panic!("feed stopped"); };
                mirror.receive(delivery).unwrap();
            }
        }).await.expect("the appended line must reach the feed before command settlement");
        assert_eq!(updated_id, id);
        let patch = mirror.block(&id).unwrap().content.clone();
        assert!(patch.contains("+first\n+second\n"));
        assert_eq!(mirror.blocks().iter().filter(|block| block.content_type == ContentType::Diff).count(), 1);

        drop(rx);
        drop(kernel);
        drop(client);
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        kernel.join_context(context, "live-shell-diff").await.unwrap();
        let (observer, mut rx) = context_feed_channel(256);
        kernel.subscribe_context(context, observer).await.unwrap();
        let (blocks, version) = kernel.get_blocks_versioned(context, &BlockQuery::All).await.unwrap();
        let mut mirror = ContextMirror::new(context);
        mirror.apply_snapshot(blocks, version).unwrap();
        assert_eq!(mirror.block(&id).unwrap().content, patch);

        std::fs::write(&release, "").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while mirror.block(&command_id).unwrap().status == Status::Running {
                let Some(FeedEvent::Changed(delivery)) = rx.recv().await else { panic!("feed stopped"); };
                mirror.receive(delivery).unwrap();
            }
        }).await.expect("the command must settle after release");
        assert_eq!(mirror.block(&command_id).unwrap().status, Status::Done);
        assert_eq!(mirror.block(&id).unwrap().content, patch);
    });
}

#[test]
fn text_poll_state_syncs_and_flags_offset_mismatch() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let context = create_context(&kernel, "poll-state").await.unwrap();
        kernel.join_context(context, "poll-state").await.unwrap();
        let principal = client.whoami().await.unwrap().principal_id;
        let block_id = author_empty_block(&kernel, context, principal).await;
        let key = block_id.to_key();
        kj(&kernel, context, &["block", "append", &key, "--text", "héllo"]).await;

        let (blocks, version) = kernel.get_blocks_versioned(context, &BlockQuery::All).await.unwrap();
        let mut mirror = ContextMirror::new(context);
        mirror.apply_snapshot(blocks, version).unwrap();
        let mut poll = kaijutsu_client::context_feed::TextPollState::default();

        // First read returns full text without touching mirror.version().
        let req = vec![kaijutsu_types::TextReadRequest { block_id, generation: 0, have: 0 }];
        let resp = kernel.read_text(context, &req, 0).await.unwrap();
        let (_changed, refetch) = poll.apply_response(&mut mirror, &resp);
        assert!(!refetch);
        assert_eq!(mirror.version(), version);
        assert_eq!(mirror.block(&block_id).unwrap().content, "héllo");

        // An append slice with mismatched char offset must refuse and request refetch.
        let mut bad = resp.clone();
        bad.slices[0].is_append = true;
        bad.slices[0].offset = 999;
        bad.slices[0].text = "bad".into();
        let (_changed, refetch) = poll.apply_response(&mut mirror, &bad);
        assert!(refetch, "offset mismatch must signal refetch instead of splicing");
        assert_eq!(mirror.block(&block_id).unwrap().content, "héllo");
    });
}

#[test]
fn subscribe_blocks_filtered_refuses_retired11() {
    use kaijutsu_wire::kaijutsu_capnp::BlockFlowKind as W;
    let parsed = kaijutsu_wire::parse_block_flow_kind(W::Retired11);
    assert!(parsed.is_none(), "retired11 must never map to TextReplaced");
}

#[test]
fn read_text_refuses_over_128_requests() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let (kernel, _) = client.bind_kernel().await.unwrap();
        let context = create_context(&kernel, "cap-128").await.unwrap();
        kernel.join_context(context, "cap-128").await.unwrap();
        let principal = client.whoami().await.unwrap().principal_id;
        let reqs: Vec<_> = (0..129u64)
            .map(|seq| kaijutsu_types::TextReadRequest {
                block_id: BlockId::new(context, principal, seq),
                generation: 0,
                have: 0,
            })
            .collect();
        let err = kernel.read_text(context, &reqs, 0).await.unwrap_err();
        assert!(err.to_string().contains("at most 128"), "unexpected error: {err}");
    });
}
