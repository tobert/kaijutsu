//! e2e: the compose draft is a block, over a real SSH + Cap'n Proto round trip.
//!
//! The claim this file exists to pin is **zero-copy submit**. The old
//! `submit_input` read the draft, cleared it, and only *then* tried to author a
//! block — so a failure in between destroyed what someone had typed. When the
//! block you type into *is* the message you send, that interval cannot exist.
//! The assertion is therefore an identity one: the id that comes back from
//! submit is the id that held the draft. No injected fault is needed to prove a
//! window is gone if there is nothing to copy between.
//!
//! Nothing here decodes an operation. The draft is observed the same way any
//! other block is — through `getBlocks` and through the change feed — because
//! that is the point of making it a block.

use crate::common;
use common::{create_context};

use std::time::Duration;

use common::{
    connect_client, run_local, seed_turn_identity, start_server,
    start_server_with_mock_llm_kernel_handle,
};
use kaijutsu_client::{
    ContextMirror, FeedEvent, KernelHandle, RpcClient, context_feed_channel,
};
use kaijutsu_types::{BlockId, ContextId};
use kaijutsu_types::{BlockKind, BlockQuery, BlockSnapshot, ContentType, InputEdge, Role, Status};

/// Every block in the context, in document order.
async fn blocks(kernel: &KernelHandle, context_id: ContextId) -> Vec<BlockSnapshot> {
    kernel
        .get_blocks(context_id, &BlockQuery::All)
        .await
        .expect("block query")
}

/// The caller's draft block, if the kernel is holding one.
///
/// Looked up by status rather than by a remembered id on purpose: a test that
/// tracked the id itself could not catch a submit that authored a *second*
/// block and left the draft behind.
async fn draft(kernel: &KernelHandle, context_id: ContextId) -> Option<BlockSnapshot> {
    blocks(kernel, context_id)
        .await
        .into_iter()
        .find(|b| b.status == Status::Draft)
}

/// Every block once `done` holds of them. A submit replies when its input
/// commits; its `submit` scripts and its turn run after the reply.
async fn blocks_once(
    kernel: &KernelHandle,
    context_id: ContextId,
    done: impl Fn(&[BlockSnapshot]) -> bool,
) -> Vec<BlockSnapshot> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let all = blocks(kernel, context_id).await;
            if done(&all) {
                return all;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the blocks never settled")
}

/// Every block once the submitted turn has ended, so its `submit` scripts
/// have run.
async fn blocks_after_turn(
    live_kernel: &kaijutsu_server::SharedKernel,
    kernel: &KernelHandle,
    context_id: ContextId,
) -> Vec<BlockSnapshot> {
    tokio::time::timeout(Duration::from_secs(10), async {
        while live_kernel.kernel.turn_in_flight(context_id) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the submitted turn never ended");
    blocks(kernel, context_id).await
}

async fn open_context(kernel: &KernelHandle, label: &str) -> ContextId {
    let context_id = create_context(&kernel, label).await.unwrap();
    kernel.join_context(context_id, "draft-test").await.unwrap();
    context_id
}

async fn bind(client: &RpcClient) -> KernelHandle {
    client.bind_kernel().await.unwrap().0
}

/// Typing creates a draft block; it is `Draft`, `ephemeral`, and last.
#[test]
fn typing_creates_an_ephemeral_draft_block_at_the_end() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context_id = open_context(&kernel, "draft-create").await;

        kernel.edit_input(context_id, 0, "hello", 0).await.unwrap();

        let all = blocks(&kernel, context_id).await;
        let d = all.last().expect("a draft block exists");
        assert_eq!(d.status, Status::Draft, "the draft carries Status::Draft");
        assert!(d.ephemeral, "the draft is ephemeral");
        assert_eq!(d.kind, BlockKind::Text);
        assert_eq!(d.content, "hello");

        // And the read verb agrees with the block.
        let state = kernel.get_input_state(context_id).await.unwrap();
        assert_eq!(state.content, "hello");
    });
}

/// A `pos`/`delete` pair whose sum overflows is an RPC error, not a kernel
/// panic: the draft is unchanged and the next edit on the same connection works.
#[test]
fn overflowing_edit_range_is_an_error_and_leaves_the_draft_usable() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context_id = open_context(&kernel, "draft-overflow").await;

        kernel.edit_input(context_id, 0, "héllo ✨", 0).await.unwrap();

        for (pos, delete) in [(1, u64::MAX), (u64::MAX, 1), (u64::MAX, u64::MAX)] {
            let err = kernel
                .edit_input(context_id, pos, "x", delete)
                .await
                .expect_err("an overflowing range must be refused");
            assert!(
                err.to_string().to_lowercase().contains("out of bounds"),
                "pos={pos} delete={delete}: unexpected error {err}"
            );
            assert_eq!(draft(&kernel, context_id).await.unwrap().content, "héllo ✨");
        }

        kernel.edit_input(context_id, 1, "E", 1).await.unwrap();
        assert_eq!(draft(&kernel, context_id).await.unwrap().content, "hEllo ✨");
    });
}

/// **The zero-copy claim.** Submit returns the id the draft already had.
#[test]
fn chat_submit_promotes_the_draft_rather_than_copying_it() {
    run_local(|| async {
        // Submit starts a model turn, which needs a performer and a distinct
        // reviewer; client creation leaves the performer unset.
        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context_id = open_context(&kernel, "draft-submit").await;
        seed_turn_identity(&live_kernel, context_id);

        kernel
            .edit_input(context_id, 0, "what did we ship?", 0)
            .await
            .unwrap();
        let before = draft(&kernel, context_id)
            .await
            .expect("draft exists before submit");

        let result = kernel.submit_input(context_id, false).await.unwrap();

        assert_eq!(
            result.block_id, before.id,
            "submit must promote the draft in place, not author a copy"
        );

        let all = blocks(&kernel, context_id).await;
        let submitted = all
            .iter()
            .find(|b| b.id == before.id)
            .expect("the draft's block survives submit");
        assert_eq!(submitted.status, Status::Done);
        assert!(
            !submitted.ephemeral,
            "a submitted message is no longer ephemeral"
        );
        assert_eq!(submitted.content, "what did we ship?");
        assert!(
            draft(&kernel, context_id).await.is_none(),
            "no draft remains after submit"
        );
    });
}

/// **The player's edge.** `submitInput` can carry the newest block a client
/// had shown and how much of it, and the kernel stores both on the promoted
/// user block (docs/writing.md, "The submit verb").
#[test]
fn chat_submit_stores_the_players_edge_on_the_promoted_block() {
    run_local(|| async {
        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context_id = open_context(&kernel, "draft-edge").await;
        seed_turn_identity(&live_kernel, context_id);

        // An earlier block in the conversation — the edge the client claims
        // it had shown when the player hit Enter.
        kernel
            .edit_input(context_id, 0, "what did we ship?", 0)
            .await
            .unwrap();
        let earlier = kernel.submit_input(context_id, false).await.unwrap();

        kernel
            .edit_input(context_id, 0, "and what's next?", 0)
            .await
            .unwrap();
        let edge = kaijutsu_types::InputEdge {
            block: earlier.block_id,
            shown: Some(12),
        };
        let result = kernel
            .submit_input_with_edge(context_id, false, Some(edge))
            .await
            .unwrap();

        let all = blocks(&kernel, context_id).await;
        let submitted = all
            .iter()
            .find(|b| b.id == result.block_id)
            .expect("the second submit's block exists");
        assert_eq!(
            submitted.edge_block,
            Some(earlier.block_id),
            "the edge names the block the client had shown"
        );
        assert_eq!(
            submitted.edge_shown,
            Some(12),
            "the edge carries how much of that block was shown"
        );
    });
}

/// **The submit rc verb.** After the draft is promoted, the kernel fires
/// `submit` for the context's type with the submit facts as `KJ_*`
/// variables, awaited inline: whatever the script writes is durable in the
/// log, after the user block, before `submitInput` returns.
#[test]
fn chat_submit_fires_the_submit_verb_with_the_edge_facts() {
    run_local(|| async {
        use kaijutsu_kernel::VfsOps;

        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        // The script is planted before the context exists; the lifecycle
        // reads the directory when it fires, not when the context is made.
        live_kernel
            .kernel
            .vfs()
            .write_all(
                std::path::Path::new("/config/rc/banto/submit/S10-facts.kai"),
                b"set -e\nkj block create --role system --kind notification --content \"input=$KJ_INPUT_BLOCK edge=$KJ_EDGE_BLOCK shown=$KJ_EDGE_SHOWN tail=$KJ_LOG_TAIL live=$KJ_TURN_LIVE\"\n",
            )
            .await
            .expect("plant the submit script");
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context_id = open_context(&kernel, "draft-submit-verb").await;
        seed_turn_identity(&live_kernel, context_id);

        // Two settled blocks, inserted directly so no mock turn runs and
        // moves the tail: the player's edge is the older one, the log tail
        // is the newer one.
        let settled = |content: &str| {
            live_kernel
                .documents
                .insert_block(
                    context_id,
                    None,
                    None,
                    Role::Model,
                    BlockKind::Text,
                    content,
                    Status::Done,
                    ContentType::Plain,
                )
                .expect("insert a settled block")
        };
        let first = settled("first");
        let second = settled("second");

        kernel.edit_input(context_id, 0, "third", 0).await.unwrap();
        let edge = InputEdge { block: first, shown: Some(3) };
        let third = kernel
            .submit_input_with_edge(context_id, false, Some(edge))
            .await
            .unwrap()
            .block_id;

        // The script's block sits after the user block.
        let all = blocks_after_turn(&live_kernel, &kernel, context_id).await;
        let expected = format!(
            "input={} edge={} shown=3 tail={} live=",
            third.to_key(),
            first.to_key(),
            second.to_key(),
        );
        let facts = all
            .iter()
            .position(|b| b.kind == BlockKind::Notification && b.content.starts_with(&expected))
            .unwrap_or_else(|| {
                panic!(
                    "no notification starting with {expected:?}; notifications: {:?}",
                    all.iter()
                        .filter(|b| b.kind == BlockKind::Notification)
                        .map(|b| b.content.clone())
                        .collect::<Vec<_>>()
                )
            });
        let user = all
            .iter()
            .position(|b| b.id == third)
            .expect("the submitted block is in the log");
        assert!(facts > user, "the script's block lands after the user block");
        let live = all[facts].content.rsplit("live=").next().unwrap();
        assert_eq!(live, "false", "no turn was running when the submit arrived");
    });
}

/// A client following the feed through a chat submit ends with every block
/// the kernel holds: the submitted input, a submit script's turn-scoped
/// notification, and the turn's reply. A storyteller's reminder script is
/// this shape.
#[test]
fn a_submit_script_and_its_turn_reach_a_feed_follower() {
    run_local(|| async {
        use kaijutsu_kernel::VfsOps;

        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        live_kernel
            .kernel
            .vfs()
            .write_all(
                std::path::Path::new("/config/rc/banto/submit/S10-reminder.kai"),
                b"set -e\nkj block create --role system --kind notification --turn-scoped --content \"stay in the lane\"\n",
            )
            .await
            .expect("plant the submit script");
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context_id = open_context(&kernel, "draft-submit-feed").await;
        seed_turn_identity(&live_kernel, context_id);

        kernel.edit_input(context_id, 0, "a lantern swings", 0).await.unwrap();
        let (observer, mut rx) = context_feed_channel(256);
        kernel.subscribe_context(context_id, observer).await.unwrap();
        let (snapshot, version) = kernel
            .get_blocks_versioned(context_id, &BlockQuery::All)
            .await
            .unwrap();
        let mut mirror = ContextMirror::new(context_id);
        mirror.apply_snapshot(snapshot, version).unwrap();

        let input = kernel.submit_input(context_id, false).await.unwrap().block_id;
        let all = blocks_after_turn(&live_kernel, &kernel, context_id).await;
        assert!(
            all.iter().any(|b| b.kind == BlockKind::Notification && b.content.starts_with("stay in the lane")),
            "the submit script ran"
        );
        assert!(all.iter().any(|b| b.role == Role::Model), "the turn replied");
        let target = live_kernel.documents.get(context_id).unwrap().version();

        tokio::time::timeout(Duration::from_secs(10), async {
            while mirror.version() < target {
                match rx.recv().await {
                    Some(FeedEvent::Changed(delivery)) => {
                        mirror.receive(delivery).expect("delivery applies cleanly")
                    }
                    other => panic!("feed ended at version {}: {other:?}", mirror.version()),
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the feed stalled at version {} of {target}", mirror.version()));

        let mirrored: Vec<BlockId> = mirror.blocks().iter().map(|b| b.id).collect();
        let kernel_ids: Vec<BlockId> = all.iter().map(|b| b.id).collect();
        let describe = |ids: &[BlockId]| -> Vec<String> {
            ids.iter()
                .map(|id| {
                    let b = all.iter().find(|b| b.id == *id).unwrap();
                    format!("{:?}/{:?}/{:?}", b.role, b.kind, b.status)
                })
                .collect()
        };
        assert_eq!(describe(&mirrored), describe(&kernel_ids), "the mirror holds what the kernel holds");
        assert!(mirrored.contains(&input));
    });
}

/// The facts script, planted into the default type. Returns nothing; the
/// caller reads the notification it writes.
async fn plant_facts_script(live_kernel: &kaijutsu_server::SharedKernel) {
    use kaijutsu_kernel::VfsOps;
    live_kernel
        .kernel
        .vfs()
        .write_all(
            std::path::Path::new("/config/rc/banto/submit/S10-facts.kai"),
            b"set -e\nkj block create --role system --kind notification --content \"input=$KJ_INPUT_BLOCK edge=$KJ_EDGE_BLOCK shown=$KJ_EDGE_SHOWN tail=$KJ_LOG_TAIL live=$KJ_TURN_LIVE\"\n",
        )
        .await
        .expect("plant the submit script");
}

/// The facts notification for `input`, or a panic listing what is there.
fn facts_for(all: &[BlockSnapshot], input: BlockId) -> String {
    let prefix = format!("input={} ", input.to_key());
    all.iter()
        .find(|b| b.kind == BlockKind::Notification && b.content.starts_with(&prefix))
        .map(|b| b.content.clone())
        .unwrap_or_else(|| {
            panic!(
                "no facts for {prefix:?}; notifications: {:?}",
                all.iter()
                    .filter(|b| b.kind == BlockKind::Notification)
                    .map(|b| b.content.clone())
                    .collect::<Vec<_>>()
            )
        })
}

/// `KJ_TURN_LIVE` reports the turn that was running when the submit
/// arrived, read before this submit's own turn is marked.
#[test]
fn chat_submit_reports_a_live_turn() {
    run_local(|| async {
        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        plant_facts_script(&live_kernel).await;
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context_id = open_context(&kernel, "draft-submit-live").await;
        seed_turn_identity(&live_kernel, context_id);

        // The flag the server reads, set the way a running turn sets it.
        let _turn_lease = live_kernel.kernel.turns().begin(context_id);
        kernel.edit_input(context_id, 0, "while you work", 0).await.unwrap();
        let input = kernel.submit_input(context_id, false).await.unwrap().block_id;

        let prefix = format!("input={} ", input.to_key());
        let all = blocks_once(&kernel, context_id, |all| {
            all.iter().any(|b| b.kind == BlockKind::Notification && b.content.starts_with(&prefix))
        })
        .await;
        let facts = facts_for(&all, input);
        assert!(facts.ends_with("live=true"), "facts: {facts}");
    });
}

/// The log tail is the newest block the player could have seen, whatever
/// its ephemeral flag: an interrupt marker or a staging notice is shown to
/// the player, and a script comparing the edge to the tail must see the
/// same block on both sides. Only another player's draft is excluded.
#[test]
fn chat_submit_log_tail_counts_ephemeral_blocks_but_not_drafts() {
    run_local(|| async {
        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        plant_facts_script(&live_kernel).await;
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context_id = open_context(&kernel, "draft-submit-ephemeral").await;
        seed_turn_identity(&live_kernel, context_id);

        let older = live_kernel
            .documents
            .insert_block(
                context_id,
                None,
                None,
                Role::Model,
                BlockKind::Text,
                "older",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        let marker = live_kernel
            .documents
            .insert_block(
                context_id,
                None,
                None,
                Role::System,
                BlockKind::Text,
                "Interrupted",
                Status::Done,
                ContentType::Plain,
            )
            .unwrap();
        live_kernel
            .documents
            .set_ephemeral(context_id, &marker, true)
            .unwrap();
        // Another player's unsent draft is never the tail.
        let other = kaijutsu_types::PrincipalId::new();
        live_kernel
            .documents
            .get_or_create_draft(context_id, other)
            .expect("another player's draft");

        kernel.edit_input(context_id, 0, "after the marker", 0).await.unwrap();
        let input = kernel
            .submit_input_with_edge(context_id, false, Some(InputEdge { block: marker, shown: None }))
            .await
            .unwrap()
            .block_id;

        let all = blocks_after_turn(&live_kernel, &kernel, context_id).await;
        let facts = facts_for(&all, input);
        assert!(
            facts.contains(&format!(" tail={} ", marker.to_key())),
            "the ephemeral marker is the tail, not {}: {facts}",
            older.to_key()
        );
    });
}

/// A failing submit script leaves an Error block and the submit succeeds:
/// the message is durable and the turn starts. Rendering is advisory.
#[test]
fn chat_submit_survives_a_failing_submit_script() {
    run_local(|| async {
        use kaijutsu_kernel::VfsOps;

        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        live_kernel
            .kernel
            .vfs()
            .write_all(
                std::path::Path::new("/config/rc/banto/submit/S10-broken.kai"),
                b"set -e\nexit 3\n",
            )
            .await
            .expect("plant the broken script");
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context_id = open_context(&kernel, "draft-submit-broken").await;
        seed_turn_identity(&live_kernel, context_id);

        kernel.edit_input(context_id, 0, "still sent", 0).await.unwrap();
        let input = kernel
            .submit_input(context_id, false)
            .await
            .expect("a script failure never refuses the submit")
            .block_id;

        let all = blocks_after_turn(&live_kernel, &kernel, context_id).await;
        let sent = all.iter().find(|b| b.id == input).expect("the message is durable");
        assert_eq!(sent.status, Status::Done);
        assert!(
            all.iter().any(|b| b.kind == BlockKind::Error && b.content.contains("S10-broken")),
            "the failure is an Error block naming the script: {:?}",
            all.iter().filter(|b| b.kind == BlockKind::Error).map(|b| b.content.clone()).collect::<Vec<_>>()
        );
    });
}

/// **The shipped example renders the edge.** `lib/submit/S10-edge.kai`,
/// linked into a type the way an operator opts in, turns the facts into one
/// notification naming the edge block's role, kind, first line, key, and
/// characters shown. Run against the real kernel, not a stub `kj`: it is the
/// kaish that reads `kj block read` and `jq` output that this pins.
#[test]
fn chat_submit_example_script_renders_the_edge_excerpt() {
    run_local(|| async {
        use kaijutsu_kernel::VfsOps;

        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        let vfs = live_kernel.kernel.vfs();
        let body = vfs
            .read_all(std::path::Path::new("/config/rc/lib/submit/S10-edge.kai"))
            .await
            .expect("the shipped example is seeded");
        vfs.write_all(std::path::Path::new("/config/rc/banto/submit/S10-edge.kai"), &body)
            .await
            .expect("link the example into the default type");
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context_id = open_context(&kernel, "draft-submit-example").await;
        seed_turn_identity(&live_kernel, context_id);

        let settled = |content: &str| {
            live_kernel
                .documents
                .insert_block(
                    context_id,
                    None,
                    None,
                    Role::Model,
                    BlockKind::Text,
                    content,
                    Status::Done,
                    ContentType::Plain,
                )
                .expect("insert a settled block")
        };
        let first = settled("The plan has three steps.\nSecond line never shows.");
        let _second = settled("second");

        kernel.edit_input(context_id, 0, "wait, which plan?", 0).await.unwrap();
        let edge = InputEdge { block: first, shown: Some(12) };
        kernel
            .submit_input_with_edge(context_id, false, Some(edge))
            .await
            .unwrap();

        let all = blocks_after_turn(&live_kernel, &kernel, context_id).await;
        let rendered = all
            .iter()
            .filter(|b| b.kind == BlockKind::Notification)
            .find(|b| b.content.starts_with("The person wrote the message above"))
            .unwrap_or_else(|| {
                panic!(
                    "no rendered edge; blocks: {:?}",
                    all.iter().map(|b| (b.kind, b.content.clone())).collect::<Vec<_>>()
                )
            });
        let expected = format!(
            "The person wrote the message above while looking at an earlier point in this context: model text \"The plan has three steps.\" (block {}, 12 chars shown). Blocks after it had not been read.",
            first.to_key()
        );
        assert_eq!(rendered.content, expected);
    });
}

/// The example stays silent when the player was looking at the log tail.
#[test]
fn chat_submit_example_script_is_silent_at_the_tail() {
    run_local(|| async {
        use kaijutsu_kernel::VfsOps;

        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        let vfs = live_kernel.kernel.vfs();
        let body = vfs
            .read_all(std::path::Path::new("/config/rc/lib/submit/S10-edge.kai"))
            .await
            .expect("the shipped example is seeded");
        vfs.write_all(std::path::Path::new("/config/rc/banto/submit/S10-edge.kai"), &body)
            .await
            .expect("link the example into the default type");
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context_id = open_context(&kernel, "draft-submit-tail").await;
        seed_turn_identity(&live_kernel, context_id);

        let tail = live_kernel
            .documents
            .insert_block(
                context_id,
                None,
                None,
                Role::Model,
                BlockKind::Text,
                "tail",
                Status::Done,
                ContentType::Plain,
            )
            .expect("insert a settled block");

        kernel.edit_input(context_id, 0, "ok", 0).await.unwrap();
        kernel
            .submit_input_with_edge(context_id, false, Some(InputEdge { block: tail, shown: None }))
            .await
            .unwrap();

        let all = blocks_after_turn(&live_kernel, &kernel, context_id).await;
        assert!(
            !all.iter().any(|b| b.content.starts_with("The person wrote the message above")),
            "an edge at the tail renders nothing"
        );
        assert!(
            !all.iter().any(|b| b.kind == BlockKind::Error),
            "the script exits cleanly: {:?}",
            all.iter().filter(|b| b.kind == BlockKind::Error).map(|b| b.content.clone()).collect::<Vec<_>>()
        );
    });
}

/// A whitespace-only draft is refused **without being cleared** — a stray Enter
/// neither sends nothing nor destroys what is there.
#[test]
fn an_empty_draft_is_refused_and_survives() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context_id = open_context(&kernel, "draft-empty").await;

        kernel.edit_input(context_id, 0, "   ", 0).await.unwrap();
        kernel
            .submit_input(context_id, false)
            .await
            .expect_err("an empty draft is refused");

        let d = draft(&kernel, context_id)
            .await
            .expect("the refused draft is still there");
        assert_eq!(d.content, "   ", "a refused submit destroys nothing");
    });
}

/// The block a shell submit answers with takes the draft it ran: it carries
/// the submitter's principal and a seq above the draft's.
/// `kaijutsu_client::draft_ledger::draft_of` skips every draft of the
/// submitter numbered at or below the answered block, so both compose clients
/// rely on this to keep a late echo of the submitted draft off the compose
/// line.
fn assert_answer_takes_the_draft(answer: BlockId, draft: BlockId, submitter: kaijutsu_types::PrincipalId) {
    const DEPENDS: &str = "kaijutsu_client::draft_ledger::draft_of relies on this to never read a \
        submitted draft back onto the compose line (the tui and the app); change it with draft_of";
    assert_eq!(draft.principal_id, submitter, "the draft belongs to the connection that typed it");
    assert_eq!(answer.context_id, draft.context_id, "the answered block is in the draft's context; {DEPENDS}");
    assert_eq!(
        answer.principal_id, submitter,
        "the command block must be minted under the submitter's principal; {DEPENDS}"
    );
    assert!(
        answer.seq > draft.seq,
        "the command block (seq {}) must be numbered after the draft it ran (seq {}); {DEPENDS}",
        answer.seq,
        draft.seq
    );
}

/// Shell mode cannot promote — a shell command is a `ToolCall` block, not the
/// user's `Text`. So the draft is *consumed*, and the order is the assertion:
/// the command block must exist before the draft is cleared, under the
/// submitter's principal and numbered after the draft.
#[test]
fn shell_submit_authors_the_command_before_clearing_the_draft() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let me = client.whoami().await.unwrap().principal_id;
        let context_id = open_context(&kernel, "draft-shell").await;

        kernel
            .edit_input(context_id, 0, "echo hi", 0)
            .await
            .unwrap();
        let before = draft(&kernel, context_id).await.expect("the draft exists before submit");
        let result = kernel.submit_input(context_id, true).await.unwrap();

        let all = blocks(&kernel, context_id).await;
        let command = all
            .iter()
            .find(|b| b.id == result.block_id)
            .expect("the command block exists");
        assert_eq!(
            command.kind,
            BlockKind::ToolCall,
            "shell submit authors a ToolCall, not the draft"
        );
        assert_answer_takes_the_draft(result.block_id, before.id, me);
        assert!(
            draft(&kernel, context_id).await.is_none(),
            "the draft is consumed once the command block exists"
        );
    });
}

/// A context a person performs is a REPL: a chat-mode submit runs the draft
/// as a shell command, the way a shell-mode submit does, and starts no model
/// turn. Falsified by deciding from anything but the performer.
#[test]
fn a_persons_context_chat_submit_runs_the_draft_as_shell() {
    run_local(|| async {
        let (addr, _server) = start_server_with_mock_llm_kernel_handle().await;
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let person = kaijutsu_server::SshServerConfig::EPHEMERAL_ROOT;
        let context_id = common::create_context_as(&kernel, "draft-shell-repl", person).await.unwrap();
        kernel.join_context(context_id, "draft-test").await.unwrap();

        kernel.edit_input(context_id, 0, "echo hi", 0).await.unwrap();
        let before = draft(&kernel, context_id).await.expect("the draft exists before submit");
        let result = kernel.submit_input(context_id, false).await.unwrap();

        let all = blocks(&kernel, context_id).await;
        let command = all
            .iter()
            .find(|b| b.id == result.block_id)
            .expect("the command block exists");
        assert_eq!(
            command.kind,
            BlockKind::ToolCall,
            "a shell context's submit authors the shell command, not a chat message"
        );
        let me = client.whoami().await.unwrap().principal_id;
        assert_answer_takes_the_draft(result.block_id, before.id, me);
        assert!(
            !all.iter().any(|b| b.role == Role::Model),
            "a shell context's submit starts no model turn"
        );
        assert!(
            draft(&kernel, context_id).await.is_none(),
            "the draft is consumed once the command block exists"
        );
    });
}

#[derive(Default)]
struct PauseShellSubmit {
    entered: tokio::sync::Notify,
    resume: tokio::sync::Notify,
    session: std::sync::Mutex<Option<kaijutsu_types::SessionId>>,
}

#[async_trait::async_trait]
impl kaijutsu_kernel::mcp::Hook for PauseShellSubmit {
    async fn invoke(
        &self,
        _params: &kaijutsu_kernel::mcp::KernelCallParams,
        ctx: &kaijutsu_kernel::mcp::CallContext,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> kaijutsu_kernel::mcp::McpResult<()> {
        *self.session.lock().unwrap() = Some(ctx.inv.session_id);
        self.entered.notify_one();
        tokio::select! {
            _ = self.resume.notified() => Ok(()),
            _ = cancel.cancelled() => Err(kaijutsu_kernel::mcp::McpError::Cancelled),
        }
    }
}

async fn edit_during_shell_submit(replace: bool, restore_text: bool) {
    use kaijutsu_kernel::mcp::{GlobPattern, HookAction, HookBody, HookEntry, HookId};
    use std::sync::Arc;

    let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
    let client = connect_client(addr).await;
    let kernel = bind(&client).await;
    let context_id = open_context(&kernel, "draft-shell-race").await;
    let pause = Arc::new(PauseShellSubmit::default());
    live_kernel.kernel.broker().hooks().write().await.pre_call.entries.push(HookEntry {
        id: HookId("pause-shell-submit".into()),
        match_instance: None, match_tool: Some(GlobPattern("shell".into())),
        match_context: Some(context_id), match_principal: None,
        action: HookAction::Invoke(HookBody::Builtin { name: "pause".into(), hook: pause.clone() }),
        priority: 0, kaish_script_id: None,
    });
    kernel.edit_input(context_id, 0, "echo hi", 0).await.unwrap();
    let before = draft(&kernel, context_id).await.unwrap();
    let submit_kernel = kernel.clone();
    let submit = tokio::task::spawn_local(async move {
        submit_kernel.submit_input(context_id, true).await
    });
    tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()).await
        .expect("submission reaches the hook after reading its draft");
    if replace {
        live_kernel.documents.delete_block(context_id, &before.id).unwrap();
        kernel.edit_input(context_id, 0, "echo hi", 0).await.unwrap();
    } else {
        kernel.edit_input(context_id, 7, " later", 0).await.unwrap();
        if restore_text {
            kernel.edit_input(context_id, 7, "", 6).await.unwrap();
        }
    }
    let edited = draft(&kernel, context_id).await.unwrap();
    assert_eq!(edited.id == before.id, !replace);
    pause.resume.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(5), submit).await.unwrap().unwrap().unwrap();
    let after = draft(&kernel, context_id).await.expect("newer typing must survive submission");
    assert_eq!(after.id, edited.id);
    assert_eq!(after.content, edited.content);
    let all = blocks(&kernel, context_id).await;
    let command = all.iter().find(|b| b.id == result.block_id).unwrap();
    let args: serde_json::Value = serde_json::from_str(command.tool_input.as_deref().unwrap()).unwrap();
    assert_eq!(args["code"], "echo hi", "the command uses the draft read before the await");
}

#[test]
fn shell_submit_preserves_edits_during_submission() {
    run_local(|| edit_during_shell_submit(false, false));
}

#[test]
fn shell_submit_preserves_a_replacement_draft_with_identical_text() {
    run_local(|| edit_during_shell_submit(true, false));
}

#[test]
fn shell_submit_preserves_edits_that_restore_the_original_text() {
    run_local(|| edit_during_shell_submit(false, true));
}

#[test]
fn refused_shell_submit_keeps_its_draft() {
    run_local(|| async {
        use kaijutsu_kernel::mcp::{GlobPattern, HookAction, HookEntry, HookId};

        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context_id = open_context(&kernel, "draft-shell-refused").await;
        live_kernel.kernel.broker().hooks().write().await.pre_call.entries.push(HookEntry {
            id: HookId("refuse-shell-submit".into()),
            match_instance: None, match_tool: Some(GlobPattern("shell".into())),
            match_context: Some(context_id), match_principal: None,
            action: HookAction::Deny("test refusal".into()), priority: 0, kaish_script_id: None,
        });
        kernel.edit_input(context_id, 0, "echo hi", 0).await.unwrap();
        let before = draft(&kernel, context_id).await.unwrap();
        let error = kernel.submit_input(context_id, true).await.unwrap_err();
        assert!(matches!(error, kaijutsu_client::RpcError::Refused(_)), "{error:?}");
        let after = draft(&kernel, context_id).await.expect("refusal preserves the draft");
        assert_eq!(after.id, before.id);
        assert_eq!(after.content, before.content);
    });
}

/// A person's root console is a context the person performs, so a chat
/// submit there runs the draft as shell and starts no model turn.
#[test]
fn a_chat_submit_in_the_root_console_runs_the_draft_as_shell() {
    run_local(|| async {
        let (addr, _live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let root = kernel.list_contexts().await.unwrap().into_iter()
            .find(|c| c.is_root_console)
            .expect("the kernel has a root console")
            .id;
        kernel.join_context(root, "draft-test").await.unwrap();
        kernel.edit_input(root, 0, "echo hello root", 0).await.unwrap();

        let result = kernel.submit_input(root, false).await.unwrap();
        let all = blocks(&kernel, root).await;
        let command = all.iter().find(|b| b.id == result.block_id).expect("the command block exists");
        assert_eq!(command.kind, BlockKind::ToolCall, "the root console's submit authors the shell command");
        assert!(!all.iter().any(|b| b.role == Role::Model), "the root console's submit starts no model turn");
    });
}

async fn settled_draft_result(kernel: &KernelHandle, command: BlockId) -> (BlockSnapshot, Vec<BlockSnapshot>) {
    let is_result = |b: &BlockSnapshot| {
        b.kind == BlockKind::ToolResult && b.tool_call_id == Some(command) && b.status.is_terminal()
    };
    let all = blocks_once(kernel, command.context_id, |all| all.iter().any(&is_result)).await;
    let result = all.iter().find(|b| is_result(b)).expect("the command settled").clone();
    (result, all)
}

#[test]
fn the_root_console_compose_outbox_runs_console_commands() {
    use kaijutsu_client::{CallError, ContextChange, SshConfig, draft_outbox, spawn_actor};
    use draft_outbox::DraftEdit;
    use kaijutsu_kernel::{VfsOps, config_seed::DEFAULT_MCP_CONFIG};

    run_local(|| async {
        // The fixture seeds only the embedded default. Check before startup:
        // even an absent restart target would reconcile every configured server.
        let default: toml::Table = toml::from_str(DEFAULT_MCP_CONFIG).unwrap();
        assert!(default.is_empty(), "the embedded MCP default must be empty for this fixture");
        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        let config = live_kernel.kernel.vfs().read_all(std::path::Path::new("/config/kernel/mcp.toml")).await.unwrap();
        assert_eq!(config, DEFAULT_MCP_CONFIG.as_bytes(), "the fixture must have no MCP override");
        assert!(!live_kernel.kernel.broker().list_instances().await.iter().any(|id| id.as_str().starts_with("external.")));
        let actor = spawn_actor(SshConfig {
            host: addr.ip().to_string(), port: addr.port(), username: "draft-test".into(),
            key_source: common::root_key_source(addr), host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        }, None, "console-draft".into(), false);
        let me = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match actor.whoami().await {
                    Ok(identity) => break identity.principal_id,
                    Err(CallError::NotReady(_)) => tokio::time::sleep(Duration::from_millis(20)).await,
                    Err(error) => panic!("client connection failed: {error}"),
                }
            }
        }).await.expect("client connects");
        let root = live_kernel.kernel_db.lock().root_console(me).unwrap().expect("the key owns a root console");
        assert!(actor.list_contexts().await.unwrap().iter().any(|c|
            c.id == root && c.is_root_console && c.performed_by_person && !c.archived));
        actor.join_context(root).await.unwrap();

        let reader = connect_client(addr).await;
        let ui = bind(&reader).await;
        ui.join_context(root, "console-draft-reader").await.unwrap();
        let source = "kj hook list";

        // The same read-only verb is already allowed on the structured Console path.
        let control = actor.execute_kj(root, vec!["hook".into(), "list".into()]).await.unwrap();
        assert_eq!(control.exit_code, 0, "structured console control: {}", control.stderr);
        assert!(!control.stdout.trim().is_empty());

        let restart = "kj mcp restart 'fixture-absent'";
        let absent = "no server named 'fixture-absent' in mcp.toml";
        let structured = actor.execute_kj(root, vec!["mcp".into(), "restart".into(), "fixture-absent".into()]).await.unwrap();
        assert_eq!(structured.exit_code, 1);
        assert!(structured.stderr.contains(absent), "structured {restart}: {}", structured.stderr);

        // A root user key does not make the legacy UI draft RPC a Console call.
        for code in [source, restart] {
            ui.edit_input(root, 0, code, 0).await.unwrap();
            let ui_command = ui.submit_input(root, false).await.unwrap().block_id;
            let (ui_result, _) = settled_draft_result(&ui, ui_command).await;
            assert_eq!(ui_result.status, Status::Error, "UI {code}: {ui_result:?}");
            assert!(ui_result.stderr.as_deref().is_some_and(|s| s.contains("kaijutsu-console")),
                "UI {code} must refuse at the subsystem boundary: {ui_result:?}");
            assert!(draft(&ui, root).await.is_none());
        }

        let (observer, mut feed) = context_feed_channel(256);
        ui.subscribe_context(root, observer).await.unwrap();
        let (outbox, mut landed) = draft_outbox::spawn_local(actor);
        // Queue submit before waiting for the edit acknowledgement, as compose can.
        for (source, exit, stdout, stderr) in [
            ("echo 'two words' | cat", 0, "two words", ""),
            (source, 0, control.stdout.trim_end(), ""),
            ("phase=pre_call; kj hook list --phase \"$phase\"", 0, control.stdout.trim_end(), ""),
            (restart, 1, "", absent),
        ] {
            outbox.edit(root, 1, DraftEdit { offset: 0, insert: source.into(), delete: 0 }).unwrap();
            let command = outbox.submit_shell_draft(root, source.into()).await
                .unwrap_or_else(|error| panic!("submit {source}: {error}"));
            landed.recv().await.expect("the edit landed").result.unwrap();
            let (result, all) = settled_draft_result(&ui, command).await;
            let call = all.iter().find(|b| b.id == command).expect("the command is visible on UI");
            assert_eq!(call.kind, BlockKind::ToolCall);
            assert_eq!(call.role, Role::User);
            assert_eq!(call.id.principal_id, me);
            assert!(call.excluded && result.excluded, "interactive shell stays out of hydration");
            assert!(!all.iter().any(|b| b.role == Role::Model), "console submit starts no turn");
            assert!(!all.iter().any(|b| b.status == Status::Draft), "the accepted draft is consumed");
            let operation = live_kernel.kernel.shell_operations().list_for_context(root).unwrap()
                .into_iter().find(|row| row.receipt.command_block_id == command).expect("durable shell operation");
            assert_eq!(operation.source, source);
            assert_eq!(operation.receipt.output_block_id, result.id);
            assert_eq!(result.exit_code, Some(exit), "{source}: settled stdout={:?}, stderr={:?}",
                result.content, result.stderr);
            let status = if exit == 0 { Status::Done } else { Status::Error };
            assert_eq!(result.status, status, "{source}");
            assert_eq!(result.content.trim_end(), stdout, "{source}");
            let actual_stderr = result.stderr.as_deref().unwrap_or_default();
            assert!(if stderr.is_empty() { actual_stderr.is_empty() } else { actual_stderr.contains(stderr) },
                "{source}: stderr={actual_stderr:?}");
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let FeedEvent::Changed(delivery) = feed.recv().await.expect("UI feed stays open") else {
                        panic!("unexpected UI feed event");
                    };
                    if delivery.changes().any(|change| matches!(change,
                        ContextChange::StatusChanged { block_id, status: actual } if *block_id == result.id && *actual == status))
                    {
                        break;
                    }
                }
            }).await.expect("the UI feed sees the settled Console result");
        }

        let other = create_context(&ui, "console-switch-target").await.unwrap();
        let switched = format!("name=fixture-absent; kj context switch '{other}' && echo switched && kj mcp restart \"$name\"");
        outbox.edit(root, 1, DraftEdit { offset: 0, insert: switched.clone(), delete: 0 }).unwrap();
        let command = outbox.submit_shell_draft(root, switched.clone()).await
            .unwrap_or_else(|error| panic!("submit {switched}: {error}"));
        let (result, _) = settled_draft_result(&ui, command).await;
        assert!(result.content.contains("switched"), "{switched}: the switch did not complete: {result:?}");
        assert_eq!(result.exit_code, Some(1), "{switched}: {result:?}");
        assert!(result.stderr.as_deref().is_some_and(|s| s.contains("original live root console") && !s.contains(absent)),
            "{switched}: the literal `kj` verb with an expanded operand is out of scope: {result:?}");

        let dynamic_head = "verb=hook; kj $verb list";
        ui.edit_input(root, 0, dynamic_head, 0).await.unwrap();
        let error = ui.submit_shell_draft(root, dynamic_head).await.unwrap_err();
        let kaijutsu_client::RpcError::Refused(refusal) = error else { panic!("{dynamic_head}: expected refusal, got {error:?}") };
        assert_eq!(refusal.kind, kaijutsu_types::RefusalKind::GateUnavailable, "{dynamic_head}: {refusal:?}");
        assert!(refusal.ask.is_none() && refusal.reason.contains("No ask was opened"), "{dynamic_head}: {refusal:?}");
        assert_eq!(draft(&ui, root).await.unwrap().content, dynamic_head);
    });
}

#[test]
fn console_draft_rejects_a_siblings_edit_before_creating_a_receipt() {
    run_local(|| async {
        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        let client = connect_client(addr).await;
        let sibling = connect_client(addr).await;
        let console = bind(&client).await;
        let editor = bind(&sibling).await;
        let me = client.whoami().await.unwrap().principal_id;
        let root = live_kernel.kernel_db.lock().root_console(me).unwrap().unwrap();
        console.join_context(root, "console-submit").await.unwrap();
        editor.join_context(root, "sibling-editor").await.unwrap();
        let source = "echo original";
        console.edit_input(root, 0, source, 0).await.unwrap();
        editor.edit_input(root, source.len() as u64, " ", 0).await.unwrap();
        let before = draft(&editor, root).await.unwrap();
        let receipts = live_kernel.kernel.shell_operations().list_for_context(root).unwrap().len();
        let error = console.submit_shell_draft(root, source).await.unwrap_err();
        let kaijutsu_client::RpcError::Refused(refusal) = error else { panic!("expected refusal, got {error:?}") };
        assert_eq!(refusal.kind, kaijutsu_types::RefusalKind::Denied);
        assert!(refusal.reason.contains("does not match"), "{refusal:?}");
        assert!(!refusal.to_string().contains(source), "the refusal must not reflect draft text");
        assert_eq!(draft(&editor, root).await.unwrap(), before);
        assert_eq!(live_kernel.kernel.shell_operations().list_for_context(root).unwrap().len(), receipts);
        let id = console.submit_shell_draft(root, &before.content).await.unwrap().block_id;
        let (result, _) = settled_draft_result(&editor, id).await;
        assert_eq!(result.exit_code, Some(0), "{result:?}");
        assert_eq!(result.content.trim_end(), "original");
    });
}

async fn pause_console_shell(live_kernel: &kaijutsu_server::SharedKernel, root: ContextId) -> std::sync::Arc<PauseShellSubmit> {
    use kaijutsu_kernel::mcp::{GlobPattern, HookAction, HookBody, HookEntry, HookId};
    let pause = std::sync::Arc::new(PauseShellSubmit::default());
    live_kernel.kernel.broker().hooks().write().await.pre_call.entries.push(HookEntry {
        id: HookId("pause-console-submit".into()),
        match_instance: None, match_tool: Some(GlobPattern("shell".into())),
        match_context: Some(root), match_principal: None,
        action: HookAction::Invoke(HookBody::Builtin { name: "pause".into(), hook: pause.clone() }),
        priority: 0, kaish_script_id: None,
    });
    pause
}

#[test]
fn console_draft_does_not_run_if_its_revision_changes_in_pre_call() {
    run_local(|| async {
        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        let client = connect_client(addr).await;
        let sibling = connect_client(addr).await;
        let console = bind(&client).await;
        let editor = bind(&sibling).await;
        let me = client.whoami().await.unwrap().principal_id;
        let root = live_kernel.kernel_db.lock().root_console(me).unwrap().unwrap();
        console.join_context(root, "console-submit").await.unwrap();
        editor.join_context(root, "sibling-editor").await.unwrap();
        let pause = pause_console_shell(&live_kernel, root).await;
        let source = "echo must-not-run";
        editor.edit_input(root, 0, source, 0).await.unwrap();
        let submit = tokio::task::spawn_local(async move { console.submit_shell_draft(root, source).await });
        tokio::time::timeout(Duration::from_secs(10), pause.entered.notified()).await.unwrap();
        editor.edit_input(root, source.len() as u64, " later", 0).await.unwrap();
        let revised = draft(&editor, root).await.unwrap();
        pause.resume.notify_one();
        let error = tokio::time::timeout(Duration::from_secs(10), submit).await.unwrap().unwrap().unwrap_err();
        let kaijutsu_client::RpcError::Refused(refusal) = error else { panic!("expected refusal, got {error:?}") };
        assert_eq!(refusal.kind, kaijutsu_types::RefusalKind::Denied);
        assert!(refusal.reason.contains("changed before execution"), "{refusal:?}");
        assert_eq!(draft(&editor, root).await.unwrap(), revised);
        let operation = live_kernel.kernel.shell_operations().list_for_context(root).unwrap()
            .into_iter().find(|row| row.source == source).expect("the admitted receipt exists");
        let (result, _) = settled_draft_result(&editor, operation.receipt.command_block_id).await;
        assert_eq!(result.status, Status::Error);
        assert_eq!(result.exit_code, None, "no process exited: {result:?}");
        assert!(result.content.is_empty(), "source did not run: {result:?}");
    });
}

#[test]
fn a_console_draft_cannot_run_if_its_ssh_session_disconnects_during_pre_call() {
    use kaijutsu_client::{SshConfig, console_capnp::console_world, ssh::SshClient};
    use kaijutsu_kernel::runtime::command_outcome::CommandExecution;

    run_local(|| async {
        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        let reader = connect_client(addr).await;
        let ui = bind(&reader).await;
        let me = reader.whoami().await.unwrap().principal_id;
        let root = live_kernel.kernel_db.lock().root_console(me).unwrap().unwrap();
        ui.join_context(root, "console-reader").await.unwrap();
        let mut ssh = SshClient::new(SshConfig {
            host: addr.ip().to_string(), port: addr.port(), username: "draft-test".into(),
            key_source: common::root_key_source(addr), host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny,
        });
        let channel = ssh.connect_subsystem(kaijutsu_types::SSH_CONSOLE_SUBSYSTEM).await.unwrap();
        let compat = tokio_util::compat::TokioAsyncReadCompatExt::compat(channel.into_stream());
        let (read, write) = futures::AsyncReadExt::split(compat);
        let network = Box::new(capnp_rpc::twoparty::VatNetwork::new(
            futures::io::BufReader::new(read), futures::io::BufWriter::new(write),
            capnp_rpc::rpc_twoparty_capnp::Side::Client, kaijutsu_wire::console_reader_options(),
        ));
        let mut rpc = capnp_rpc::RpcSystem::new(network, None);
        let world: console_world::Client = rpc.bootstrap(capnp_rpc::rpc_twoparty_capnp::Side::Server);
        let _rpc_task = tokio::task::spawn_local(rpc);
        let mut bind = world.bind_console_request();
        bind.get().set_protocol_major(kaijutsu_types::PROTOCOL_MAJOR);
        let console = bind.send().promise.await.unwrap().get().unwrap().get_console().unwrap();

        let pause = pause_console_shell(&live_kernel, root).await;
        let source = "echo must-not-run-after-disconnect";
        ui.edit_input(root, 0, source, 0).await.unwrap();
        let before = draft(&ui, root).await.unwrap();
        let mut submit = console.submit_shell_draft_request();
        submit.get().set_context_id(root.as_bytes());
        submit.get().set_expected_text(source);
        let _reply = submit.send().promise;
        tokio::time::timeout(Duration::from_secs(10), pause.entered.notified()).await.unwrap();
        let session = pause.session.lock().unwrap().expect("the hook saw an admitted Console session");
        assert!(live_kernel.kernel.session_holds_user_key(session));
        ssh.disconnect().await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while live_kernel.kernel.session_holds_user_key(session) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("server released the Console session");
        pause.resume.notify_one();

        let operation = live_kernel.kernel.shell_operations().list_for_context(root).unwrap()
            .into_iter().find(|row| row.source == source).expect("the admitted receipt survives disconnect");
        let (result, _) = settled_draft_result(&ui, operation.receipt.command_block_id).await;
        assert_eq!(result.exit_code, None, "{source}: no command ran after the session ended: {result:?}");
        assert_eq!(result.status, Status::Error, "{source}: {result:?}");
        assert!(result.content.is_empty(), "{source}: {result:?}");
        assert_eq!(draft(&ui, root).await.unwrap(), before, "{source}: the draft must remain unclaimed");
        let outcome = live_kernel.kernel.shell_operations().outcome(&operation.receipt.operation_id, root).unwrap().unwrap();
        assert!(matches!(outcome.execution, CommandExecution::NotRun), "{source}: {outcome:?}");
    });
}

#[test]
fn console_draft_does_not_suspend_for_unscoped_pre_call_replay() {
    use kaijutsu_kernel::mcp::{AskSpec, GlobPattern, HookAction, HookEntry, HookId};

    run_local(|| async {
        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let me = client.whoami().await.unwrap().principal_id;
        let root = live_kernel.kernel_db.lock().root_console(me).unwrap().unwrap();
        kernel.join_context(root, "console-gated-draft").await.unwrap();
        live_kernel.kernel.broker().hooks().write().await.pre_call.entries.push(HookEntry {
            id: HookId("review-console-source".into()),
            match_instance: None, match_tool: Some(GlobPattern("shell".into())),
            match_context: Some(root), match_principal: None,
            action: HookAction::Ask(AskSpec { description: Some("Review the shell source".into()) }),
            priority: 0, kaish_script_id: None,
        });
        let source = "echo must-not-run";
        kernel.edit_input(root, 0, source, 0).await.unwrap();
        let before = draft(&kernel, root).await.unwrap();
        let error = kernel.submit_shell_draft(root, source).await.unwrap_err();
        let kaijutsu_client::RpcError::Refused(refusal) = error else { panic!("expected refusal, got {error:?}") };
        assert_eq!(refusal.kind, kaijutsu_types::RefusalKind::GateUnavailable);
        assert!(refusal.ask.is_none() && refusal.reason.contains("No ask was opened"), "{refusal:?}");
        assert_eq!(draft(&kernel, root).await.unwrap(), before);
        assert!(live_kernel.kernel_db.lock().list_pending_asks().unwrap().is_empty());
        let operation = live_kernel.kernel.shell_operations().list_for_context(root).unwrap()
            .into_iter().find(|row| row.source == source).expect("the admitted receipt exists");
        let (result, _) = settled_draft_result(&kernel, operation.receipt.command_block_id).await;
        assert_eq!(result.status, Status::Error);
        assert_eq!(result.exit_code, None, "no command exited: {result:?}");
        assert!(result.content.is_empty(), "source did not run: {result:?}");

        // The same pre-call hook on a legacy shell draft still opens a normal ask.
        let error = kernel.submit_input(root, false).await.unwrap_err();
        let kaijutsu_client::RpcError::Refused(refusal) = error else { panic!("expected refusal, got {error:?}") };
        assert!(refusal.is_pending(), "{refusal:?}");
        let ask = live_kernel.kernel_db.lock().get_approval(refusal.ask_id().unwrap()).unwrap().unwrap();
        assert_eq!(ask.exec_source.as_deref(), Some(source));
        assert_eq!(ask.actor_id.as_deref(), Some(me.as_bytes().as_slice()));
        assert!(ask.command_block_id.is_some() && ask.output_block_id.is_some());
    });
}

/// Outside the human root, a performer whose supervisor chain ends at a context
/// it holds itself has no one to review it, and the submit is refused as a
/// refusal, not a fault.
#[test]
fn a_chat_submit_with_nobody_above_the_performer_is_refused() {
    run_local(|| async {
        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context_id = open_context(&kernel, "draft-self-review").await;
        let performer = seed_turn_identity(&live_kernel, context_id);
        kernel.edit_input(context_id, 0, "review yourself", 0).await.unwrap();
        {
            let db = live_kernel.kernel_db.lock();
            db.assign_test_review_recasting(context_id, Some(performer), None).unwrap();
            db.note_supervisor_intent(context_id, None).unwrap();
        }

        // A context with no supervisor has no live root above it, so it has no
        // owner either: the owner gate refuses before the review does, in the
        // words of a context that is not there.
        let error = kernel.submit_input(context_id, false).await.unwrap_err();
        let kaijutsu_client::RpcError::Refused(refusal) = error else {
            panic!("expected a refusal, not a fault: {error:?}");
        };
        assert!(refusal.reason.contains("context not found"), "{refusal:?}");
        assert!(draft(&kernel, context_id).await.is_some(), "refusal preserves the draft");
    });
}

/// Edits are **character**-indexed, not byte-indexed.
///
/// This is the coordinate doctrine the old input document never proved: callers
/// counted characters while its `InputDocEntry` type (deleted 2026-08-16)
/// bounds-checked Rust byte lengths. Editing after an emoji is where those two
/// disagree.
#[test]
fn draft_edits_are_character_indexed_through_multibyte_text() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context_id = open_context(&kernel, "draft-utf8").await;

        // 5 characters, 13 bytes.
        kernel.edit_input(context_id, 0, "日本語 🎵", 0).await.unwrap();
        // Append at character 5 — a byte-indexed kernel would panic or misplace.
        kernel.edit_input(context_id, 5, " ok", 0).await.unwrap();
        // Delete the two characters "語 " starting at character 2.
        kernel.edit_input(context_id, 2, "", 2).await.unwrap();

        let state = kernel.get_input_state(context_id).await.unwrap();
        assert_eq!(state.content, "日本🎵 ok");
    });
}

/// A co-player sees you typing: the draft rides the change feed like any other
/// block. A single shared input document could never do this.
#[test]
fn the_draft_rides_the_change_feed() {
    run_local(|| async {
        let addr = start_server().await;
        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context_id = open_context(&kernel, "draft-feed").await;

        // Subscribe FIRST, then snapshot — the mandated order.
        let (observer, mut rx) = context_feed_channel(256);
        kernel
            .subscribe_context(context_id, observer)
            .await
            .unwrap();
        let (snapshot, version) = kernel
            .get_blocks_versioned(context_id, &BlockQuery::All)
            .await
            .unwrap();
        let mut mirror = ContextMirror::new(context_id);
        mirror.apply_snapshot(snapshot, version).unwrap();

        kernel.edit_input(context_id, 0, "typing", 0).await.unwrap();
        kernel.edit_input(context_id, 6, " more", 0).await.unwrap();

        let target = kernel
            .get_blocks_versioned(context_id, &BlockQuery::All)
            .await
            .unwrap()
            .1;
        while mirror.version() < target {
            match tokio::time::timeout(Duration::from_secs(10), rx.recv()).await {
                Ok(Some(FeedEvent::Changed(delivery))) => {
                    mirror.receive(delivery).expect("delivery applies cleanly")
                }
                Ok(Some(other)) => panic!("unexpected feed event: {other:?}"),
                Ok(None) => panic!("feed closed before version {target}"),
                Err(_) => panic!("timed out at {} waiting for {target}", mirror.version()),
            }
        }

        let seen = mirror
            .blocks()
            .iter()
            .find(|b| b.status == Status::Draft)
            .expect("the draft reached the mirror");
        assert_eq!(
            seen.content, "typing more",
            "a co-player follows the draft through the ordinary feed"
        );
    });
}

/// A draft submitted while a model turn runs joins that turn, with its edge
/// notification, at the turn's next tool round; it does not queue a turn of
/// its own. The draft is typed before the turn hydrates, so the turn's
/// mailbox folds it while it is still a draft, and submitting promotes that
/// same block id (`docs/contexts.md`, "Input during a turn").
#[test]
fn a_draft_submitted_during_a_turn_reaches_its_next_request_with_its_edge() {
    run_local(|| async {
        use kaijutsu_kernel::VfsOps;
        use kaijutsu_kernel::llm::{MessageContent, MockClient, Provider, Role as WireRole, stream::StreamEvent};

        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        let vfs = live_kernel.kernel.vfs();
        let body = vfs.read_all(std::path::Path::new("/config/rc/lib/submit/S10-edge.kai")).await
            .expect("the shipped example is seeded");
        vfs.write_all(std::path::Path::new("/config/rc/banto/submit/S10-edge.kai"), &body).await
            .expect("link the example into the default type");
        let done = |stop: &str| StreamEvent::Done { stop_reason: Some(stop.into()), input_tokens: None, output_tokens: None, extra: None };
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
            vec![StreamEvent::ToolUse { id: "round".into(), name: "missing_tool".into(), input: serde_json::json!({}), signature: None }, done("tool_use")],
            vec![StreamEvent::TextStart, StreamEvent::TextDelta("ack".into()), StreamEvent::TextEnd, done("end_turn")],
        ]).recording_sent_messages();
        let (mock, hold) = mock.holding_call(0);
        live_kernel.kernel.llm().write().await.register("mock", std::sync::Arc::new(Provider::Mock(mock)));

        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context_id = open_context(&kernel, "draft-joins-turn").await;
        seed_turn_identity(&live_kernel, context_id);
        let earlier = live_kernel.documents.insert_block(context_id, None, None, Role::Model, BlockKind::Text,
            "An earlier reply.", Status::Done, ContentType::Plain).unwrap();

        let session = live_kernel.kernel.turns().conversations().get_or_create(context_id);
        let held = session.lock().await;
        kernel.edit_input(context_id, 0, "go", 0).await.unwrap();
        kernel.submit_input_with_edge(context_id, false, None).await.unwrap();
        kernel.edit_input(context_id, 0, "a note", 0).await.unwrap();
        drop(held);
        tokio::time::timeout(Duration::from_secs(5), hold.entered.notified()).await
            .expect("the turn reaches its first inference");

        kernel.submit_input_with_edge(context_id, false, Some(InputEdge { block: earlier, shown: None }))
            .await.unwrap();
        // The submit replies before its scripts run and the running turn
        // takes the input; the note's own lease ends once the turn has it.
        tokio::time::timeout(Duration::from_secs(5), async {
            while live_kernel.kernel.turns().active_count(context_id) > 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("the running turn takes the note");
        hold.release.notify_one();

        tokio::time::timeout(Duration::from_secs(10), async {
            while !blocks(&kernel, context_id).await.iter().any(|b| b.content == "ack" && b.status == Status::Done) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("the turn finishes");
        tokio::time::sleep(Duration::from_millis(300)).await;

        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2, "the note rides the running turn; no turn of its own");
        let texts: Vec<&str> = sent[1].iter().filter(|m| m.role == WireRole::User).filter_map(|m| match &m.content {
            MessageContent::Text(text) => Some(text.as_str()),
            _ => None,
        }).collect();
        let note = texts.iter().position(|t| *t == "a note")
            .unwrap_or_else(|| panic!("the note reaches the next request: {:#?}", sent[1]));
        assert!(texts[note + 1..].iter().any(|t| t.contains("The person wrote the message above")),
            "its edge notification follows it: {texts:#?}");
        assert!(live_kernel.kernel.turns().active_count(context_id) == 0);
    });
}

#[test]
fn a_chat_submit_wakes_a_model_context_wait_in_the_same_turn() {
    run_local(|| async {
        use kaijutsu_kernel::flows::{TurnFlow, TurnStopReason};
        use kaijutsu_kernel::llm::{ContentBlock, MessageContent, MockClient, Provider, Role as WireRole, stream::StreamEvent};

        const NOTE: &str = "Please check the draft instead.";
        const WAIT_CALL: &str = "wait-for-context";
        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        let done = |stop: &str| StreamEvent::Done { stop_reason: Some(stop.into()), input_tokens: None, output_tokens: None, extra: None };
        let (mock, sent) = MockClient::new("").with_scripted_stream(vec![
            vec![StreamEvent::ToolUse { id: WAIT_CALL.into(), name: "shell".into(),
                input: serde_json::json!({"command": "kj wait --timeout 60 --json"}), signature: None }, done("tool_use")],
            vec![StreamEvent::TextStart, StreamEvent::TextDelta("ack".into()), StreamEvent::TextEnd, done("end_turn")],
        ]).recording_sent_messages();
        live_kernel.kernel.llm().write().await.register("mock", std::sync::Arc::new(Provider::Mock(mock)));

        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let context = open_context(&kernel, "prompt-wakes-wait").await;
        seed_turn_identity(&live_kernel, context);
        let other_client = connect_client(addr).await;
        let other_kernel = bind(&other_client).await;
        other_kernel.join_context(context, "second-draft-client").await.unwrap();

        let mut turns = live_kernel.kernel.turn_flows().subscribe("turn.*");
        let ledger = live_kernel.kernel.ledger_flows();
        let subscribers_before = ledger.topic_subscribers("ledger.changed");
        kernel.edit_input(context, 0, "Start waiting.", 0).await.unwrap();
        let first = kernel.submit_input(context, false).await.unwrap().block_id;
        let started = tokio::time::timeout(Duration::from_secs(10), turns.recv()).await
            .expect("the first submit should start a turn").expect("turn feed closed").payload;
        let TurnFlow::Requested { turn_id, after_block_id, .. } = started else {
            panic!("expected the turn request, got {started:?}");
        };
        assert_eq!(after_block_id, first);

        // The context wait subscribes before its initial state read. Unlike the
        // model's running result block, this proves the builtin reached the wait.
        tokio::time::timeout(Duration::from_secs(10), async {
            while ledger.topic_subscribers("ledger.changed") <= subscribers_before {
                tokio::task::yield_now().await;
            }
        }).await.expect("the model shell should enter kj wait");
        other_kernel.edit_input(context, 0, NOTE, 0).await.unwrap();
        assert_eq!(sent.lock().len(), 1, "editing the draft must not wake the wait");
        other_kernel.submit_input(context, false).await.unwrap();

        let ended = tokio::time::timeout(Duration::from_secs(10), turns.recv()).await;
        if ended.is_err() {
            live_kernel.kernel.stop_runtime_worker();
        }
        let ended = ended.expect("the chat submit should wake kj wait before its deadline")
            .expect("turn feed closed").payload;
        assert!(matches!(ended, TurnFlow::Completed { turn_id: id, reason: TurnStopReason::EndTurn, .. } if id == turn_id),
            "the original turn should finish normally without requesting another turn: {ended:?}");

        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2, "the note should ride the normal next tool round");
        let (wait_index, wait_text, wait_error) = sent[1].iter().enumerate().find_map(|(index, message)| match &message.content {
            MessageContent::Blocks(blocks) => blocks.iter().find_map(|block| match block {
                ContentBlock::ToolResult { tool_use_id, content, is_error } if tool_use_id == WAIT_CALL =>
                    Some((index, content, *is_error)),
                _ => None,
            }),
            _ => None,
        }).expect("the next request should carry the settled wait result");
        assert!(!wait_error, "waking the wait is not a shell error: {wait_text}");
        let report: serde_json::Value = serde_json::from_str(wait_text).expect("the wait returns a JSON report");
        assert_eq!(report["status"], "running");
        assert_eq!(report["resolved_by"], "input");
        assert!(!wait_text.contains(NOTE), "the wait result must not carry the note: {wait_text}");
        let note_positions = |request: &[kaijutsu_kernel::llm::Message]| request.iter().enumerate()
            .filter_map(|(index, message)| (message.role == WireRole::User
                && matches!(&message.content, MessageContent::Text(text) if text == NOTE)).then_some(index))
            .collect::<Vec<_>>();
        assert!(note_positions(&sent[0]).is_empty());
        let positions = note_positions(&sent[1]);
        assert_eq!(positions.len(), 1, "the note must arrive exactly once as user input: {:#?}", sent[1]);
        assert!(positions[0] > wait_index, "the settled result precedes the note in the next request");
        live_kernel.kernel.shutdown_runtime_worker().await.unwrap();
    });
}

/// A fork leaves the player's unsent draft with its parent. The child must
/// hold no draft, its submit has nothing to send, and no request a model sees
/// carries the parent's half-typed text. The parent keeps the draft.
#[test]
fn a_fork_never_carries_the_parents_unsent_draft() {
    run_local(|| async {
        use kaijutsu_kernel::llm::{MessageContent, MockClient, Provider, stream::StreamEvent};

        const SECRET: &str = "half-typed-secret-do-not-send";
        let (addr, live_kernel) = start_server_with_mock_llm_kernel_handle().await;
        let done = StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: None, output_tokens: None, extra: None };
        let (mock, sent) = MockClient::new("")
            .with_scripted_stream(vec![vec![
                StreamEvent::TextStart, StreamEvent::TextDelta("ok".into()), StreamEvent::TextEnd, done,
            ]])
            .recording_sent_messages();
        live_kernel.kernel.llm().write().await.register("mock", std::sync::Arc::new(Provider::Mock(mock)));

        let client = connect_client(addr).await;
        let kernel = bind(&client).await;
        let parent = open_context(&kernel, "draft-fork-parent").await;
        common::grant(&kernel, parent, "fork").await;
        live_kernel.documents.insert_block(parent, None, None, Role::User, BlockKind::Text,
            "an earlier sent message", Status::Done, ContentType::Plain).unwrap();
        kernel.edit_input(parent, 0, SECRET, 0).await.unwrap();

        let forked = kernel.execute_kj(parent, &["fork".into(), "--name".into(), "draft-fork-child".into()])
            .await.unwrap();
        assert_eq!(forked.exit_code, 0, "fork failed: {}", forked.stderr);
        let child = kernel.list_contexts().await.unwrap().into_iter()
            .find(|row| row.label == "draft-fork-child").expect("forked child").id;

        let child_blocks = blocks(&kernel, child).await;
        assert!(child_blocks.iter().all(|b| b.status != Status::Draft), "child holds no draft: {child_blocks:#?}");
        assert!(child_blocks.iter().all(|b| !b.content.contains(SECRET)), "child holds no draft text");
        assert!(child_blocks.iter().any(|b| b.content == "an earlier sent message"), "history still forks");

        let kept = draft(&kernel, parent).await.expect("the parent keeps its draft");
        assert_eq!(kept.content, SECRET);

        // The child's own submit has nothing of the parent's to send.
        seed_turn_identity(&live_kernel, child);
        kernel.join_context(child, "draft-test").await.unwrap();
        assert!(kernel.submit_input(child, false).await.is_err(), "child has no draft to submit");
        kernel.edit_input(child, 0, "fresh child prompt", 0).await.unwrap();
        kernel.submit_input(child, false).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !blocks(&kernel, child).await.iter().any(|b| b.content == "ok" && b.status == Status::Done) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("the child's turn finishes");

        let sent = sent.lock().clone();
        assert!(!sent.is_empty(), "the child turn reached the model");
        for request in &sent {
            for message in request {
                if let MessageContent::Text(text) = &message.content {
                    assert!(!text.contains(SECRET), "the parent's draft reached a model: {text}");
                }
            }
        }
        assert!(draft(&kernel, parent).await.is_some_and(|d| d.content == SECRET), "parent draft untouched");
    });
}
