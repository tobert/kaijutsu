use std::sync::Arc;

#[path = "actor_tests.rs"]
mod actor_tests;
#[path = "ping_tests.rs"]
mod ping_tests;

use async_trait::async_trait;
use clap::CommandFactory;
use kaijutsu_index::{Embedder, EmbeddingPurpose, IndexConfig, IndexError, SemanticIndex};
use kaijutsu_types::{ContextId, PrincipalId, SessionId};

use super::super::effect::{Effect, classify};
use super::super::test_helpers::test_dispatcher;
use super::super::{KjCaller, KjDispatcher, KjResult};
use super::*;
use crate::kernel_db::ContextRow;
use crate::mcp::{Capability, ContextToolBinding};
use crate::kj::test_helpers::s;
use crate::kj::test_helpers::{character_row, context_row};

fn caller_as(principal_id: PrincipalId, context_id: Option<ContextId>) -> KjCaller {
    KjCaller::new(crate::invocation::Invocation::new(principal_id, context_id, SessionId::new()))
}

fn worker_binding() -> ContextToolBinding {
    let mut b = ContextToolBinding::new();
    b.grant(Capability::Facade("shell_write".into()));
    b.grant(Capability::Drift);
    b.grant(Capability::Fork);
    b
}

fn supervisor_binding() -> ContextToolBinding {
    let mut b = worker_binding();
    b.grant(Capability::Supervise);
    b
}

fn seed_root(d: &KjDispatcher) -> (PrincipalId, ContextId) {
    let db = d.kernel_db().lock();
    if let Ok(Some(ch)) = db.get_character_by_name("ann")
        && let Some(root_ctx) = ch.root_ctx
    {
        return (ch.principal_id, root_ctx);
    }
    db.seed_test_root_console().expect("seed root console")
}

async fn create_character(d: &KjDispatcher, name: &str, root: bool) -> PrincipalId {
    if let Ok(Some(existing)) = d.kernel_db().lock().get_character_by_name(name) {
        return existing.principal_id;
    }
    let principal_id = PrincipalId::new();
    d.kernel_db()
        .lock()
        .insert_character(&crate::kernel_db::CharacterRow {
            created_at: now_millis() as i64,
            root,
            rc_dir: Some(if root { "person" } else { "coder" }.into()),
            ..character_row(principal_id, name.to_string())
        })
        .expect("insert character");
    principal_id
}

fn register_bound_context(
    d: &KjDispatcher,
    label: &str,
    performer: PrincipalId,
    supervisor_ctx: Option<ContextId>,
    binding: &ContextToolBinding,
) -> ContextId {
    let ctx = ContextId::new();
    {
        let mut db = d.kernel_db().lock();
        let ws = db.get_or_create_default_workspace(performer).unwrap();
        let row = ContextRow {
            label: Some(label.to_string()),
            created_at: now_millis() as i64,
            performer: Some(performer),
            supervisor_ctx,
            ..context_row(ctx, performer)
        };
        db.insert_placed_context(&row, ws).unwrap();
        db.upsert_context_binding(ctx, binding).unwrap();
    }
    ctx
}

/// Deterministic keyword-based mock embedder for `--semantic` search tests.
struct MockBoardEmbedder;

#[async_trait]
impl Embedder for MockBoardEmbedder {
    async fn embed(&self, text: &str, _purpose: EmbeddingPurpose) -> Result<Vec<f32>, IndexError> {
        let lower = text.to_ascii_lowercase();
        let v = vec![
            if lower.contains("audio") || lower.contains("midi") || lower.contains("synth") {
                1.0
            } else {
                0.01
            },
            if lower.contains("sqlite") || lower.contains("database") || lower.contains("migration")
            {
                1.0
            } else {
                0.01
            },
            if lower.contains("council") || lower.contains("ledger") || lower.contains("gate") {
                1.0
            } else {
                0.01
            },
            0.05,
        ];
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        Ok(v.into_iter().map(|x| x / norm).collect())
    }

    async fn embed_batch(
        &self,
        texts: &[&str],
        purpose: EmbeddingPurpose,
    ) -> Result<Vec<Vec<f32>>, IndexError> {
        let mut out = Vec::with_capacity(texts.len());
        for t in texts {
            out.push(self.embed(t, purpose).await?);
        }
        Ok(out)
    }

    fn dimensions(&self) -> usize {
        4
    }

    fn model_name(&self) -> &str {
        "mock-board-embedder"
    }

    fn revision(&self) -> &str {
        "v1"
    }
}

#[test]
fn board_verbs_classify_read_and_write() {
    for read_argv in [
        vec![s("board"), s("list")],
        vec![s("board"), s("topics"), s(".")],
        vec![s("board"), s("read"), s("./t")],
        vec![s("board"), s("recent")],
        vec![s("board"), s("search"), s("needle")],
        vec![s("board"), s("search"), s("needle"), s("--semantic")],
    ] {
        assert_eq!(
            classify(&read_argv).unwrap(),
            Effect::Read,
            "expected Read for {read_argv:?}"
        );
    }

    for write_argv in [
        vec![s("board"), s("create"), s("notes")],
        vec![s("board"), s("set"), s("notes"), s("--policy"), s("curated")],
        vec![s("board"), s("post"), s("."), s("--title"), s("hi"), s("body")],
        vec![s("board"), s("reply"), s("./hi"), s("more")],
        vec![s("board"), s("edit"), s("./hi#1"), s("updated")],
        vec![s("board"), s("resolve"), s("./hi")],
        vec![s("board"), s("reopen"), s("./hi")],
        vec![s("board"), s("archive"), s("./hi")],
        vec![s("board"), s("pin"), s("./hi")],
        vec![s("board"), s("unpin"), s("./hi")],
        vec![s("board"), s("lock"), s("./hi")],
        vec![s("board"), s("unlock"), s("./hi")],
        vec![s("board"), s("hide"), s("./hi#1")],
        vec![s("board"), s("unhide"), s("./hi#1")],
        vec![s("board"), s("promote"), s("./hi"), s("--to"), s("notes")],
    ] {
        assert_eq!(
            classify(&write_argv).unwrap(),
            Effect::Write,
            "expected Write for {write_argv:?}"
        );
    }
}

#[test]
fn board_help_uses_topic_never_thread() {
    let mut root = BoardArgs::command();
    let root_help = root.render_long_help().to_string();
    assert!(
        !root_help.to_ascii_lowercase().contains("thread"),
        "board --help must use 'topic', never 'thread':\n{root_help}"
    );
    for sub in root.get_subcommands_mut() {
        let sub_help = sub.render_long_help().to_string();
        assert!(
            !sub_help.to_ascii_lowercase().contains("thread"),
            "board {} --help must use 'topic', never 'thread':\n{sub_help}",
            sub.get_name()
        );
    }
}

#[tokio::test]
async fn create_list_post_reply_read_and_backref() {
    let d = test_dispatcher().await;
    let (_root_id, root_console) = seed_root(&d);
    let alice_id = create_character(&d, "alice", false).await;
    let sol_id = create_character(&d, "sol", false).await;
    let alice_ctx = register_bound_context(&d, "alice-work", alice_id, Some(root_console), &worker_binding());
    let sol_ctx = register_bound_context(&d, "sol-work", sol_id, Some(alice_ctx), &worker_binding());
    let alice = caller_as(alice_id, Some(alice_ctx));
    let sol = caller_as(sol_id, Some(sol_ctx));

    // Create a character board for alice.
    let created = d
        .dispatch(
            &[
                s("board"),
                s("create"),
                s("kb"),
                s("--desc"),
                s("shared notes"),
            ],
            &alice,
        )
        .await;
    assert!(created.is_ok(), "create failed: {}", created.message());

    // List boards for alice.
    let listed = d.dispatch(&[s("board"), s("list"), s("alice")], &sol).await;
    assert!(listed.is_ok(), "list failed: {}", listed.message());
    assert!(listed.message().contains("alice/kb"), "{}", listed.message());
    assert!(listed.message().contains("shared notes"), "{}", listed.message());

    // Post a topic on `self/kb` as alice.
    let posted = d
        .dispatch(
            &[
                s("board"),
                s("post"),
                s("self/kb"),
                s("--title"),
                s("Council v2"),
                s("--tag"),
                s("design"),
                s("First"),
                s("opening"),
                s("post"),
            ],
            &alice,
        )
        .await;
    assert!(posted.is_ok(), "post failed: {}", posted.message());
    let short_id = match &posted {
        KjResult::Ok { data: Some(v), .. } => v["short_id"].as_str().unwrap().to_string(),
        other => panic!("expected Ok with data, got {other:?}"),
    };

    // Reply as sol using `<char>/<board>/<topic>` and `--to 1`.
    let replied = d
        .dispatch(
            &[
                s("board"),
                s("reply"),
                s("alice/kb/council-v2"),
                s("--to"),
                s("1"),
                s("Looks"),
                s("solid"),
            ],
            &sol,
        )
        .await;
    assert!(replied.is_ok(), "reply failed: {}", replied.message());

    // Read by hex prefix and verify numbering + backref header + structured JSON.
    let read = d.dispatch(&[s("board"), s("read"), short_id.clone()], &sol).await;
    assert!(read.is_ok(), "read failed: {}", read.message());
    let msg = read.message();
    assert!(msg.contains("#1 @alice"), "{msg}");
    assert!(msg.contains("#2 @sol"), "{msg}");
    assert!(
        msg.contains("[re #1 @alice: \"First opening post\"]"),
        "expected backref header:\n{msg}"
    );
    let KjResult::Ok { data: Some(data), .. } = read else {
        panic!("expected structured data");
    };
    assert_eq!(data["posts"].as_array().unwrap().len(), 2);
    assert_eq!(data["posts"][1]["parent_number"], 1);

    // `--after 1` returns only post #2 (its backref header still cites #1).
    let after = d
        .dispatch(&[s("board"), s("read"), short_id, s("--after"), s("1")], &sol)
        .await;
    assert!(after.is_ok(), "{}", after.message());
    assert!(!after.message().contains("\n#1 @alice"), "{}", after.message());
    assert!(after.message().contains("\n#2 @sol"), "{}", after.message());
    if let KjResult::Ok { data: Some(after_data), .. } = after {
        let posts = after_data["posts"].as_array().unwrap();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0]["number"], 2);
    } else {
        panic!("expected structured data for --after");
    }

    // Topics listing with `--tag`.
    let topics = d
        .dispatch(&[s("board"), s("topics"), s("alice/kb"), s("--tag"), s("design")], &sol)
        .await;
    assert!(topics.is_ok(), "{}", topics.message());
    assert!(topics.message().contains("council-v2"), "{}", topics.message());

    // Recent topics with duration parsing.
    let recent = d
        .dispatch(&[s("board"), s("recent"), s("--board"), s("alice/kb"), s("--since"), s("24h")], &sol)
        .await;
    assert!(recent.is_ok(), "{}", recent.message());
    assert!(recent.message().contains("council-v2"), "{}", recent.message());
}

async fn board_shell(d: &Arc<KjDispatcher>, caller: &KjCaller) -> crate::runtime::embedded_kaish::EmbeddedKaish {
    use crate::runtime::context_shell::{ShellCwd, ShellIdentity, ShellPolicy};
    d.set_self_arc();
    let identity = ShellIdentity {
        requester: caller.inv.principal_id, performer: caller.inv.actor_id, reviewer: None,
        context: caller.inv.context_id.unwrap(), session: caller.inv.session_id,
    };
    crate::runtime::embedded_kaish::EmbeddedKaish::for_context(
        d, "board", identity, ShellPolicy::Agent, ShellCwd::Context, None,
        Arc::new(crate::runtime::synthesis::NoopBlockSource),
    ).await.unwrap()
}

#[tokio::test]
async fn board_read_filters_use_stable_post_numbers_and_preserve_the_topic() {
    let d = Arc::new(test_dispatcher().await);
    d.board_rate_limiter().configure(22, 60_000);
    let (_, root) = seed_root(&d);
    let author = create_character(&d, "writer", false).await;
    let ctx = register_bound_context(&d, "desk", author, Some(root), &worker_binding());
    let caller = caller_as(author, Some(ctx));
    let posted = d.dispatch(&["board", "post", ".", "--title", "Notes", "first"].map(s), &caller).await;
    assert!(posted.is_ok(), "{posted:?}");
    for n in 2..=8 {
        let reply = d.dispatch(&["board", "reply", "./notes", "--to", "1", &format!("body {n}")].map(s), &caller).await;
        assert!(reply.is_ok(), "{reply:?}");
    }
    assert!(d.dispatch(&["board", "hide", "./notes#3"].map(s), &caller).await.is_ok());
    let read = async |flags: &[&str]| {
        let mut args = vec![s("board"), s("read"), s("./notes")];
        args.extend(flags.iter().map(|v| s(v)));
        let result = d.dispatch(&args, &caller).await;
        assert!(result.is_ok(), "{args:?}: {result:?}");
        result
    };
    let all = data_of(&read(&[]).await);
    assert_eq!(all["post_count"], 7);
    let check = |data: serde_json::Value, numbers: &[usize]| {
        let mut expected = all.clone();
        expected["posts"].as_array_mut().unwrap().retain(|p| numbers.contains(&(p["number"].as_u64().unwrap() as usize)));
        assert_eq!(data, expected);
    };
    let since = read(&["--since", "5"]).await;
    assert!(since.message().starts_with("# Notes [open]"));
    assert!(since.message().contains("7 visible posts"), "{}", since.message());
    assert!(!since.message().contains("body 5"));
    assert!(since.message().contains("#6 @writer"));
    assert!(since.message().contains("[re #1 @writer"));
    check(data_of(&since), &[6, 7, 8]);
    for n in ["8", "99"] {
        let empty = read(&["--since", n]).await;
        assert!(empty.message().contains(&format!("no posts after #{n}")), "{}", empty.message());
        check(data_of(&empty), &[]);
    }
    let selected = read(&["--seqs", "8,3,4,1,4,99"]).await;
    assert!(selected.message().contains("7 visible posts"));
    assert!(!selected.message().contains("body 3"));
    check(data_of(&selected), &[1, 4, 8]);
    check(data_of(&read(&["--seqs", "99"]).await), &[]);
    let hidden = data_of(&read(&["--seqs", "3", "--include-hidden"]).await);
    assert_eq!(hidden["posts"][0]["number"], 3);
    assert_eq!(hidden["posts"][0]["excluded"], true);
    check(data_of(&read(&["--tail", "2"]).await), &[7, 8]);
    check(data_of(&read(&["--after", "5", "--tail", "1"]).await), &[6, 7, 8]);
    assert!(read(&["--after", "8"]).await.message().ends_with("(no matching posts)"));

    let shell = board_shell(&d, &caller).await;
    for (flags, numbers) in [("--since 5", vec![6, 7, 8]), ("--since 8", vec![]), ("--seqs 1,4,8", vec![1, 4, 8])] {
        let code = format!("kj board read './notes' {flags} --json");
        let result = shell.execute_with_options(&code, kaish_kernel::ExecuteOptions::default()).await.unwrap();
        assert!(result.ok(), "{code}: {result:?}");
        check(serde_json::from_str(&result.text_out()).unwrap(), &numbers);
    }

    for _ in 9..=22 {
        let res = d.dispatch(&["board", "reply", "./notes", "later"].map(s), &caller).await;
        assert!(res.is_ok(), "{res:?}");
    }
    assert_eq!(data_of(&read(&[]).await)["posts"][0]["number"], 2);
    assert_eq!(data_of(&read(&["--since", "0"]).await)["posts"].as_array().unwrap().len(), 21);
    assert_eq!(data_of(&read(&["--seqs", "1"]).await)["posts"][0]["number"], 1);
}

#[test]
fn board_read_filters_validate_lists_and_conflicts_in_clap() {
    for list in ["", "0", "1,0", "1,,3", "2,", "1,x", "1,-2", "18446744073709551616"] {
        let err = BoardArgs::try_parse_from(["read", "./notes", "--seqs", list]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation, "{err}");
    }
    for other in ["--since", "--after", "--tail"] {
        let err = BoardArgs::try_parse_from(["read", "./notes", "--seqs", "1,4", other, "3"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict, "{err}");
    }
    for flag in ["--since", "--seqs"] {
        assert_eq!(classify(&["board", "read", "./notes", flag, "1", "--json"].map(s)).unwrap(), Effect::Read);
    }
    for flag in ["--after", "--tail"] {
        let err = BoardArgs::try_parse_from(["read", "./notes", "--since", "5", flag, "2"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict, "{err}");
    }
    let help = crate::kj::effect::render_help(&["board", "read", "--help"].map(s)).unwrap();
    println!("{help}");
    assert!(help.contains("--since <POST_NUMBER>") && help.contains("--seqs <LIST>"));
}

#[tokio::test]
async fn context_board_lazy_creation_and_supervisor_coordination_across_rotate() {
    let d = test_dispatcher().await;
    let (_root_id, root_console) = seed_root(&d);
    let banto_id = create_character(&d, "banto", false).await;
    let terra_a_id = create_character(&d, "terra-a", false).await;
    let terra_b_id = create_character(&d, "terra-b", false).await;

    let banto_ctx = register_bound_context(&d, "banto", banto_id, Some(root_console), &worker_binding());
    let actor_a_ctx = register_bound_context(&d, "kohai-a", terra_a_id, Some(banto_ctx), &worker_binding());
    let actor_b_ctx = register_bound_context(&d, "kohai-b", terra_b_id, Some(banto_ctx), &worker_binding());

    let banto = caller_as(banto_id, Some(banto_ctx));
    let actor_a = caller_as(terra_a_id, Some(actor_a_ctx));
    let actor_b = caller_as(terra_b_id, Some(actor_b_ctx));

    // Reading `.` or `.supervisor` before any write returns clean empty result and creates no board.
    let empty_dot = d.dispatch(&[s("board"), s("topics"), s(".")], &banto).await;
    assert!(empty_dot.is_ok(), "{}", empty_dot.message());
    assert!(empty_dot.message().contains("no topics"), "{}", empty_dot.message());
    assert_eq!(d.kernel_db().lock().get_context(banto_ctx).unwrap().unwrap().board_id, None);

    let empty_supervisor = d.dispatch(&[s("board"), s("topics"), s(".supervisor")], &actor_a).await;
    assert!(empty_supervisor.is_ok(), "{}", empty_supervisor.message());
    assert_eq!(d.kernel_db().lock().get_context(banto_ctx).unwrap().unwrap().board_id, None);

    // Actor A writes to `.supervisor` -> lazily creates banto's working board.
    let post_a = d
        .dispatch(
            &[
                s("board"),
                s("post"),
                s(".supervisor"),
                s("--title"),
                s("CI Failures"),
                s("flaky test in block_store"),
            ],
            &actor_a,
        )
        .await;
    assert!(post_a.is_ok(), "kohai_a post failed: {}", post_a.message());
    let board_id = d
        .kernel_db()
        .lock()
        .get_context(banto_ctx)
        .unwrap()
        .unwrap()
        .board_id
        .expect("banto context board must be lazily created");

    // Actor B replies via `.supervisor/ci-failures` and banto reads via `./ci-failures`.
    let reply_b = d
        .dispatch(
            &[s("board"), s("reply"), s(".supervisor/ci-failures"), s("reproduced locally")],
            &actor_b,
        )
        .await;
    assert!(reply_b.is_ok(), "kohai_b reply failed: {}", reply_b.message());

    let banto_read = d.dispatch(&[s("board"), s("read"), s("./ci-failures")], &banto).await;
    assert!(banto_read.is_ok(), "{}", banto_read.message());
    assert!(banto_read.message().contains("flaky test in block_store"), "{}", banto_read.message());
    assert!(banto_read.message().contains("reproduced locally"), "{}", banto_read.message());

    // Simulate rotation: successor carries `board_id`, predecessor archives keeping `board_id`.
    let banto_v2_ctx = register_bound_context(&d, "banto-v2", banto_id, Some(root_console), &worker_binding());
    {
        let db = d.kernel_db().lock();
        db.commit_rotation(banto_ctx, banto_v2_ctx).unwrap();
    }
    let banto_v2 = caller_as(banto_id, Some(banto_v2_ctx));

    // Successor sees the same board via `.` and un-reparented actor still reaches it via `.supervisor`!
    assert_eq!(
        d.kernel_db().lock().get_context(banto_v2_ctx).unwrap().unwrap().board_id,
        Some(board_id)
    );
    let reply_after_rotate = d
        .dispatch(
            &[s("board"), s("reply"), s(".supervisor/ci-failures"), s("patch ready")],
            &actor_a,
        )
        .await;
    assert!(
        reply_after_rotate.is_ok(),
        "kohai_a reply after senpai rotate failed: {}",
        reply_after_rotate.message()
    );
    let v2_read = d.dispatch(&[s("board"), s("read"), s("./ci-failures")], &banto_v2).await;
    assert!(v2_read.is_ok(), "{}", v2_read.message());
    assert!(v2_read.message().contains("patch ready"), "{}", v2_read.message());
}

#[tokio::test]
async fn moderation_hide_lock_resolve_reopen_pin_archive_and_authority() {
    let d = test_dispatcher().await;
    let (root_id, root_ctx) = seed_root(&d);
    let owner_id = create_character(&d, "librarian", false).await;
    let supervisor_id = create_character(&d, "senpai", false).await;
    let outsider_id = create_character(&d, "stranger", false).await;

    let supervisor_ctx = register_bound_context(&d, "senpai-ctx", supervisor_id, Some(root_ctx), &worker_binding());
    let owner_ctx = register_bound_context(&d, "lib-ctx", owner_id, Some(supervisor_ctx), &worker_binding());
    let outsider_ctx = register_bound_context(&d, "out-ctx", outsider_id, Some(root_ctx), &worker_binding());

    let owner = caller_as(owner_id, Some(owner_ctx));
    let supervisor = caller_as(supervisor_id, Some(supervisor_ctx));
    let outsider = caller_as(outsider_id, Some(outsider_ctx));
    let root = caller_as(root_id, Some(root_ctx));

    // Outsider cannot create a board for librarian.
    let denied_create = d
        .dispatch(&[s("board"), s("create"), s("notes"), s("--for"), s("librarian")], &outsider)
        .await;
    assert!(!denied_create.is_ok(), "outsider must not create board for another character");

    // Supervisor CAN create a board for librarian.
    let supervisor_create = d
        .dispatch(&[s("board"), s("create"), s("notes"), s("--for"), s("librarian")], &supervisor)
        .await;
    assert!(supervisor_create.is_ok(), "senpai create failed: {}", supervisor_create.message());

    // Post + reply on open board.
    assert!(
        d.dispatch(
            &[s("board"), s("post"), s("librarian/notes"), s("--title"), s("Topic One"), s("alpha secret")],
            &outsider,
        )
        .await
        .is_ok()
    );
    assert!(
        d.dispatch(
            &[s("board"), s("reply"), s("librarian/notes/topic-one"), s("beta noisy")],
            &outsider,
        )
        .await
        .is_ok()
    );

    // Outsider cannot hide post #2.
    assert!(
        !d.dispatch(&[s("board"), s("hide"), s("librarian/notes/topic-one#2")], &outsider)
            .await
            .is_ok()
    );

    // Owner hides post #2 -> hidden from default read & regex search, visible with --include-hidden.
    let hid = d
        .dispatch(&[s("board"), s("hide"), s("librarian/notes/topic-one#2")], &owner)
        .await;
    assert!(hid.is_ok(), "{}", hid.message());

    let read_default = d
        .dispatch(&[s("board"), s("read"), s("librarian/notes/topic-one")], &outsider)
        .await;
    assert!(!read_default.message().contains("beta noisy"), "{}", read_default.message());

    let read_hidden = d
        .dispatch(
            &[s("board"), s("read"), s("librarian/notes/topic-one"), s("--include-hidden")],
            &outsider,
        )
        .await;
    assert!(read_hidden.message().contains("beta noisy"), "{}", read_hidden.message());
    assert!(read_hidden.message().contains("[hidden]"), "{}", read_hidden.message());

    let search_hidden = d
        .dispatch(&[s("board"), s("search"), s("beta noisy")], &outsider)
        .await;
    assert!(search_hidden.message().contains("no matches"), "{}", search_hidden.message());

    // Unhide restores visibility and regex search hit.
    assert!(
        d.dispatch(&[s("board"), s("unhide"), s("librarian/notes/topic-one#2")], &owner)
            .await
            .is_ok()
    );
    let search_restored = d
        .dispatch(&[s("board"), s("search"), s("beta noisy")], &outsider)
        .await;
    assert!(search_restored.message().contains("beta noisy"), "{}", search_restored.message());

    // Lock / unlock topic.
    assert!(
        d.dispatch(&[s("board"), s("lock"), s("librarian/notes/topic-one")], &owner)
            .await
            .is_ok()
    );
    let locked_reply = d
        .dispatch(&[s("board"), s("reply"), s("librarian/notes/topic-one"), s("blocked")], &owner)
        .await;
    assert!(!locked_reply.is_ok(), "reply to locked topic must fail");
    assert!(
        d.dispatch(&[s("board"), s("unlock"), s("librarian/notes/topic-one")], &owner)
            .await
            .is_ok()
    );
    assert!(
        d.dispatch(&[s("board"), s("reply"), s("librarian/notes/topic-one"), s("unblocked")], &outsider)
            .await
            .is_ok()
    );

    // Pin / unpin / resolve / reopen / archive.
    assert!(d.dispatch(&[s("board"), s("pin"), s("librarian/notes/topic-one")], &owner).await.is_ok());
    assert!(d.dispatch(&[s("board"), s("unpin"), s("librarian/notes/topic-one")], &owner).await.is_ok());
    assert!(d.dispatch(&[s("board"), s("resolve"), s("librarian/notes/topic-one")], &outsider).await.is_ok());
    assert!(d.dispatch(&[s("board"), s("reopen"), s("librarian/notes/topic-one")], &outsider).await.is_ok());
    assert!(!d.dispatch(&[s("board"), s("archive"), s("librarian/notes/topic-one")], &outsider).await.is_ok());
    assert!(d.dispatch(&[s("board"), s("archive"), s("librarian/notes/topic-one")], &owner).await.is_ok());
    // Reopen archived topic by slug (not only hex ID), then archive again for the rest of the test.
    let reopen_by_slug = d
        .dispatch(&[s("board"), s("reopen"), s("librarian/notes/topic-one")], &owner)
        .await;
    assert!(reopen_by_slug.is_ok(), "reopen archived topic by slug failed: {}", reopen_by_slug.message());
    assert!(d.dispatch(&[s("board"), s("archive"), s("librarian/notes/topic-one")], &owner).await.is_ok());

    // Curated board: owner & supervisor publish directly, outsider is held with an ask.
    assert!(
        d.dispatch(&[s("board"), s("set"), s("librarian/notes"), s("--policy"), s("curated")], &owner)
            .await
            .is_ok()
    );
    let outsider_curated = d
        .dispatch(
            &[s("board"), s("post"), s("librarian/notes"), s("--title"), s("Held Topic"), s("body")],
            &outsider,
        )
        .await;
    assert!(outsider_curated.is_ok(), "outsider post to curated board should hold: {}", outsider_curated.message());
    if let KjResult::Ok { data: Some(ref v), .. } = outsider_curated {
        assert_eq!(v["held"], true);
        assert!(v["ask_id"].as_str().is_some());
    } else {
        panic!("expected structured data with held=true, got {outsider_curated:?}");
    }
    let supervisor_curated = d
        .dispatch(
            &[s("board"), s("post"), s("librarian/notes"), s("--title"), s("Senpai Ok"), s("body")],
            &supervisor,
        )
        .await;
    assert!(supervisor_curated.is_ok(), "{}", supervisor_curated.message());
    if let KjResult::Ok { data: Some(ref v), .. } = supervisor_curated {
        assert_eq!(v["held"], false);
    }

    // Locked board: owner refused, root allowed.
    assert!(
        d.dispatch(&[s("board"), s("set"), s("librarian/notes"), s("--policy"), s("locked")], &owner)
            .await
            .is_ok()
    );
    assert!(
        !d.dispatch(
            &[s("board"), s("post"), s("librarian/notes"), s("--title"), s("Locked Out"), s("body")],
            &owner,
        )
        .await
        .is_ok()
    );
    assert!(
        d.dispatch(
            &[s("board"), s("post"), s("librarian/notes"), s("--title"), s("Root Ok"), s("body")],
            &root,
        )
        .await
        .is_ok()
    );
}

#[tokio::test]
async fn post_and_reply_enforce_32kib_limit() {
    let d = test_dispatcher().await;
    let amy_id = create_character(&d, "ann", true).await;
    let ann = caller_as(amy_id, None);
    assert!(d.dispatch(&[s("board"), s("create"), s("notes")], &ann).await.is_ok());

    let too_big = "a".repeat(MAX_POST_BYTES + 1);
    let post_err = d
        .dispatch(&[s("board"), s("post"), s("notes"), s("--title"), s("Big"), too_big.clone()], &ann)
        .await;
    assert!(!post_err.is_ok(), "oversize post must fail");
    assert!(post_err.message().contains("32 KiB"), "{}", post_err.message());

    let ok_post = d
        .dispatch(&[s("board"), s("post"), s("notes"), s("--title"), s("Small"), s("ok")], &ann)
        .await;
    assert!(ok_post.is_ok(), "{}", ok_post.message());

    let reply_err = d
        .dispatch(&[s("board"), s("reply"), s("notes/small"), too_big], &ann)
        .await;
    assert!(!reply_err.is_ok(), "oversize reply must fail");
    assert!(reply_err.message().contains("32 KiB"), "{}", reply_err.message());
}

#[tokio::test]
async fn semantic_search_fails_when_unconfigured_and_ranks_topics_when_configured() {
    let d = test_dispatcher().await;
    let amy_id = create_character(&d, "ann", true).await;
    let ann = caller_as(amy_id, None);
    assert!(d.dispatch(&[s("board"), s("create"), s("kb")], &ann).await.is_ok());
    assert!(d.dispatch(&[s("board"), s("create"), s("other")], &ann).await.is_ok());

    // Without semantic index configured -> clear failure.
    let unconfigured = d
        .dispatch(&[s("board"), s("search"), s("audio synthesis"), s("--semantic")], &ann)
        .await;
    assert!(!unconfigured.is_ok(), "expected error when semantic index is unconfigured");
    assert!(
        unconfigured.message().contains("not configured"),
        "{}",
        unconfigured.message()
    );

    // Post three topics across two boards.
    let p_audio = d
        .dispatch(
            &[s("board"), s("post"), s("kb"), s("--title"), s("Audio Graph"), s("midi synth audio routing")],
            &ann,
        )
        .await;
    let p_db = d
        .dispatch(
            &[s("board"), s("post"), s("kb"), s("--title"), s("SQLite WAL"), s("sqlite database migration")],
            &ann,
        )
        .await;
    let p_other = d
        .dispatch(
            &[s("board"), s("post"), s("other"), s("--title"), s("Other Audio"), s("audio synth midi")],
            &ann,
        )
        .await;
    assert!(p_audio.is_ok() && p_db.is_ok() && p_other.is_ok());

    let doc_id_of = |res: &KjResult| match res {
        KjResult::Ok { data: Some(v), .. } => {
            ContextId::parse(v["document_id"].as_str().unwrap()).unwrap()
        }
        other => panic!("expected Ok with data, got {other:?}"),
    };
    let audio_id = doc_id_of(&p_audio);
    let db_id = doc_id_of(&p_db);
    let other_id = doc_id_of(&p_other);

    // Install a mock SemanticIndex and index all three topics.
    let tmp = tempfile::tempdir().unwrap();
    let cfg = IndexConfig::new(4, 16 * 1024, tmp.path());
    let index = Arc::new(SemanticIndex::new(cfg, Box::new(MockBoardEmbedder)).unwrap());
    for id in [audio_id, db_id, other_id] {
        let snaps = d.block_store().non_draft_snapshots(id).unwrap();
        index.index_context(id, &snaps).await.unwrap();
    }
    d.set_semantic_index(Some(index));

    // Scoped to `ann/kb`, audio query ranks `audio-graph` first and excludes `other/other-audio`.
    let res = d
        .dispatch(
            &[
                s("board"),
                s("search"),
                s("midi synth"),
                s("--board"),
                s("ann/kb"),
                s("--semantic"),
            ],
            &ann,
        )
        .await;
    assert!(res.is_ok(), "semantic search failed: {}", res.message());
    let first_line = res.message().lines().next().unwrap();
    assert!(first_line.contains("audio-graph"), "expected audio-graph first:\n{}", res.message());
    assert!(!res.message().contains("other-audio"), "must stay scoped to ann/kb:\n{}", res.message());

    // Unscoped semantic search sees both boards.
    let all_res = d
        .dispatch(&[s("board"), s("search"), s("sqlite migration"), s("--semantic")], &ann)
        .await;
    assert!(all_res.is_ok(), "{}", all_res.message());
    assert!(
        all_res.message().lines().next().unwrap().contains("sqlite-wal"),
        "expected sqlite-wal first:\n{}",
        all_res.message()
    );
}

#[tokio::test]
async fn semantic_search_skips_topics_without_visible_posts() {
    let d = test_dispatcher().await;
    let amy_id = create_character(&d, "ann", true).await;
    let ann = caller_as(amy_id, None);
    assert!(d.dispatch(&[s("board"), s("create"), s("kb")], &ann).await.is_ok());
    let posted = d
        .dispatch(
            &[s("board"), s("post"), s("kb"), s("--title"), s("Audio Graph"), s("midi synth audio routing")],
            &ann,
        )
        .await;
    let KjResult::Ok { data: Some(v), .. } = &posted else {
        panic!("post failed: {posted:?}");
    };
    let audio_id = ContextId::parse(v["document_id"].as_str().unwrap()).unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let cfg = IndexConfig::new(4, 16 * 1024, tmp.path());
    let index = Arc::new(SemanticIndex::new(cfg, Box::new(MockBoardEmbedder)).unwrap());
    let snaps = d.block_store().non_draft_snapshots(audio_id).unwrap();
    index.index_context(audio_id, &snaps).await.unwrap();
    d.set_semantic_index(Some(index));

    let query = [s("board"), s("search"), s("midi synth"), s("--semantic")];
    let before = d.dispatch(&query, &ann).await;
    assert!(before.message().contains("audio-graph"), "{}", before.message());

    let hid = d
        .dispatch(&[s("board"), s("hide"), s("ann/kb/audio-graph#1")], &ann)
        .await;
    assert!(hid.is_ok(), "{}", hid.message());
    let after = d.dispatch(&query, &ann).await;
    assert!(after.is_ok(), "{}", after.message());
    assert!(!after.message().contains("audio-graph"), "hidden-only topic leaked:\n{}", after.message());

    // A topic document not yet in memory loads lazily, which takes the db
    // lock: the search must not hold it then.
    d.block_store().evict_for_test(audio_id);
    let unloaded = d.dispatch(&query, &ann).await;
    assert!(unloaded.is_ok(), "{}", unloaded.message());
    assert!(!unloaded.message().contains("audio-graph"), "{}", unloaded.message());
}

#[test]
fn duration_and_post_ref_parsers_validate_inputs() {
    assert_eq!(parse_duration_ms("60s").unwrap(), 60_000);
    assert_eq!(parse_duration_ms("30m").unwrap(), 1_800_000);
    assert_eq!(parse_duration_ms("24h").unwrap(), 86_400_000);
    assert_eq!(parse_duration_ms("7d").unwrap(), 604_800_000);
    assert_eq!(parse_duration_ms("1w").unwrap(), 604_800_000);
    assert!(parse_duration_ms("0h").is_err());
    assert!(parse_duration_ms("24x").is_err());
    assert!(parse_duration_ms("abc").is_err());
    assert!(parse_duration_ms("24é").is_err());
    assert!(parse_duration_ms("é").is_err());

    assert_eq!(parse_post_ref("a1b2c3d4#3").unwrap(), ("a1b2c3d4", 3));
    assert_eq!(parse_post_ref("librarian/kb/topic#1").unwrap(), ("librarian/kb/topic", 1));
    assert!(parse_post_ref("a1b2c3d4#0").is_err());
    assert!(parse_post_ref("a1b2c3d4").is_err());
    assert!(parse_post_ref("#2").is_err());
}

#[tokio::test]
async fn curated_board_held_post_ledger_allow_and_deny_lifecycle() {
    let d = test_dispatcher().await;
    let (root_id, root_ctx) = seed_root(&d);
    let lib_id = create_character(&d, "librarian", false).await;
    let supervisor_id = create_character(&d, "senpai", false).await;
    let writer_id = create_character(&d, "writer", false).await;

    let supervisor_ctx = register_bound_context(&d, "senpai-ctx", supervisor_id, Some(root_ctx), &supervisor_binding());
    let lib_ctx = register_bound_context(&d, "lib-ctx", lib_id, Some(supervisor_ctx), &supervisor_binding());
    let writer_ctx = register_bound_context(&d, "writer-ctx", writer_id, Some(root_ctx), &worker_binding());

    let lib = caller_as(lib_id, Some(lib_ctx));
    let supervisor = caller_as(supervisor_id, Some(supervisor_ctx));
    let writer = caller_as(writer_id, Some(writer_ctx));
    let root = caller_as(root_id, Some(root_ctx));

    assert!(
        d.dispatch(
            &[s("board"), s("create"), s("kb"), s("--policy"), s("curated")],
            &lib,
        )
        .await
        .is_ok()
    );

    // Owner, supervisor, and root publish directly without opening a ledger ask.
    for (who, title) in [(&lib, "Owner Direct"), (&supervisor, "Senpai Direct"), (&root, "Root Direct")] {
        let res = d
            .dispatch(
                &[s("board"), s("post"), s("librarian/kb"), s("--title"), s(title), s("direct body")],
                who,
            )
            .await;
        assert!(res.is_ok(), "{title} failed: {}", res.message());
        let KjResult::Ok { data: Some(data), .. } = res else {
            panic!("expected data for {title}");
        };
        assert_eq!(data["held"], false, "{title} must publish directly");
    }
    let pending_before = d.kernel_db().lock().list_pending_asks().unwrap();
    assert!(pending_before.is_empty(), "direct publishes must open no asks");

    // Non-owner posts to curated board -> held (Status::Pending + excluded=true) + ledger ask.
    let held_post = d
        .dispatch(
            &[
                s("board"),
                s("post"),
                s("librarian/kb"),
                s("--title"),
                s("Proposed Entry"),
                s("unique_curated_needle"),
            ],
            &writer,
        )
        .await;
    assert!(held_post.is_ok(), "held post failed: {}", held_post.message());
    let held_msg = held_post.message().to_string();
    let KjResult::Ok { data: Some(held_data), .. } = held_post else {
        panic!("expected structured data");
    };
    assert_eq!(held_data["held"], true);
    let ask_id = held_data["ask_id"].as_str().unwrap().to_string();
    let doc_id = ContextId::parse(held_data["document_id"].as_str().unwrap()).unwrap();
    let block_key = held_data["block_id"].as_str().unwrap().to_string();
    assert!(held_msg.contains(&ask_id), "message must name ask_id:\n{held_msg}");
    assert!(
        held_msg.contains(&format!("kj ledger allow '{ask_id}'")),
        "message must give allow hint:\n{held_msg}"
    );

    // Underlying block is Status::Pending + excluded=true.
    let snaps = d.block_store().non_draft_snapshots(doc_id).unwrap();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].status, Status::Pending);
    assert!(snaps[0].excluded);

    // Held-only topic is hidden from default topics, recent, read, and search.
    let topics_default = d.dispatch(&[s("board"), s("topics"), s("librarian/kb")], &writer).await;
    assert!(!topics_default.message().contains("proposed-entry"), "{}", topics_default.message());
    let topics_hidden = d
        .dispatch(&[s("board"), s("topics"), s("librarian/kb"), s("--include-hidden")], &writer)
        .await;
    assert!(topics_hidden.message().contains("proposed-entry"), "{}", topics_hidden.message());

    let recent_default = d
        .dispatch(&[s("board"), s("recent"), s("--board"), s("librarian/kb")], &writer)
        .await;
    assert!(!recent_default.message().contains("proposed-entry"), "{}", recent_default.message());
    let recent_hidden = d
        .dispatch(
            &[s("board"), s("recent"), s("--board"), s("librarian/kb"), s("--include-hidden")],
            &writer,
        )
        .await;
    assert!(recent_hidden.message().contains("proposed-entry"), "{}", recent_hidden.message());

    let read_before = d
        .dispatch(&[s("board"), s("read"), s("librarian/kb/proposed-entry")], &writer)
        .await;
    assert!(!read_before.message().contains("unique_curated_needle"), "{}", read_before.message());

    let search_before = d
        .dispatch(&[s("board"), s("search"), s("unique_curated_needle")], &writer)
        .await;
    assert!(search_before.message().contains("no matches"), "{}", search_before.message());

    // `kj ledger show` reports `board_post` block id and `held` state.
    let show_held = d.dispatch(&[s("ledger"), s("show"), ask_id.clone()], &lib).await;
    assert!(show_held.is_ok(), "{}", show_held.message());
    assert!(show_held.message().contains(&block_key), "{}", show_held.message());
    assert!(show_held.message().contains("board:      held"), "{}", show_held.message());
    if let KjResult::Ok { data: Some(ref v), .. } = show_held {
        assert_eq!(v["board"]["state"], "held");
        assert_eq!(v["board"]["block_id"], block_key);
    }

    // `kj board unhide` refuses to bypass review on a pending held post.
    let unhide_err = d
        .dispatch(&[s("board"), s("unhide"), s("librarian/kb/proposed-entry#1")], &lib)
        .await;
    assert!(!unhide_err.is_ok(), "unhide must refuse pending held post");
    assert!(
        unhide_err.message().contains("kj ledger allow"),
        "unhide refusal should point to kj ledger allow: {}",
        unhide_err.message()
    );
    // BlockStore's defense-in-depth guard also refuses direct un-exclusion while pending.
    let direct_unexclude = d.block_store().set_excluded(doc_id, &snaps[0].id, false);
    assert!(
        direct_unexclude
            .as_ref()
            .is_err_and(|e| e.to_string().contains("held pending review")),
        "direct set_excluded(false) on pending board post must fail: {direct_unexclude:?}"
    );

    // `--remember` is refused on a board ask, leaving it open.
    let remember_err = d
        .dispatch(
            &[s("ledger"), s("allow"), ask_id.clone(), s("--remember"), s("always")],
            &lib,
        )
        .await;
    assert!(!remember_err.is_ok(), "--remember must be refused on board ask");

    // Board owner allows the ask -> block flips to Done + excluded=false, now visible everywhere.
    let allowed = d.dispatch(&[s("ledger"), s("allow"), ask_id.clone()], &lib).await;
    assert!(allowed.is_ok(), "ledger allow failed: {}", allowed.message());

    let snaps_after = d.block_store().non_draft_snapshots(doc_id).unwrap();
    assert_eq!(snaps_after[0].status, Status::Done);
    assert!(!snaps_after[0].excluded);

    let read_after = d
        .dispatch(&[s("board"), s("read"), s("librarian/kb/proposed-entry")], &writer)
        .await;
    assert!(read_after.message().contains("unique_curated_needle"), "{}", read_after.message());

    let topics_after = d.dispatch(&[s("board"), s("topics"), s("librarian/kb")], &writer).await;
    assert!(topics_after.message().contains("proposed-entry"), "{}", topics_after.message());

    let search_after = d
        .dispatch(&[s("board"), s("search"), s("unique_curated_needle")], &writer)
        .await;
    assert!(search_after.message().contains("unique_curated_needle"), "{}", search_after.message());

    let show_released = d.dispatch(&[s("ledger"), s("show"), ask_id.clone()], &lib).await;
    assert!(show_released.message().contains("board:      released"), "{}", show_released.message());

    // Non-owner reply on curated board -> held -> denied -> dismissed & stays hidden.
    let held_reply = d
        .dispatch(
            &[s("board"), s("reply"), s("librarian/kb/proposed-entry"), s("dismissed_reply_token")],
            &writer,
        )
        .await;
    assert!(held_reply.is_ok(), "{}", held_reply.message());
    let KjResult::Ok { data: Some(reply_data), .. } = held_reply else {
        panic!("expected data for held reply");
    };
    assert_eq!(reply_data["held"], true);
    let reply_ask = reply_data["ask_id"].as_str().unwrap().to_string();

    let denied = d
        .dispatch(
            &[s("ledger"), s("deny"), reply_ask.clone(), s("--reason"), s("off topic")],
            &lib,
        )
        .await;
    assert!(denied.is_ok(), "ledger deny failed: {}", denied.message());

    let snaps_denied = d.block_store().non_draft_snapshots(doc_id).unwrap();
    assert_eq!(snaps_denied.len(), 2);
    assert_eq!(snaps_denied[1].status, Status::Done);
    assert!(snaps_denied[1].excluded);

    let read_denied = d
        .dispatch(&[s("board"), s("read"), s("librarian/kb/proposed-entry")], &writer)
        .await;
    assert!(!read_denied.message().contains("dismissed_reply_token"), "{}", read_denied.message());

    let show_dismissed = d.dispatch(&[s("ledger"), s("show"), reply_ask.clone()], &lib).await;
    assert!(show_dismissed.message().contains("board:      dismissed"), "{}", show_dismissed.message());
    assert!(show_dismissed.message().contains("off topic"), "{}", show_dismissed.message());

    // `kj board unhide` must refuse to republish a denied post.
    let unhide_denied = d
        .dispatch(&[s("board"), s("unhide"), s("librarian/kb/proposed-entry#2")], &lib)
        .await;
    assert!(
        !unhide_denied.is_ok(),
        "unhide must refuse to reverse a denied board post"
    );
    assert!(
        unhide_denied.message().contains(&reply_ask)
            && unhide_denied.message().contains("denied"),
        "unhide refusal must name the ask id and status: {}",
        unhide_denied.message()
    );
    let snaps_still_denied = d.block_store().non_draft_snapshots(doc_id).unwrap();
    assert!(snaps_still_denied[1].excluded, "denied post must remain excluded");
}

#[tokio::test]
async fn promote_copies_visible_posts_sets_promoted_from_and_respects_curated_policy() {
    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let lib_id = create_character(&d, "librarian", false).await;
    let dev_id = create_character(&d, "dev", false).await;

    let lib_ctx = register_bound_context(&d, "lib-ctx", lib_id, Some(root_ctx), &supervisor_binding());
    let dev_ctx = register_bound_context(&d, "dev-ctx", dev_id, Some(root_ctx), &worker_binding());
    let lib = caller_as(lib_id, Some(lib_ctx));
    let dev = caller_as(dev_id, Some(dev_ctx));

    assert!(
        d.dispatch(&[s("board"), s("create"), s("kb"), s("--policy"), s("curated")], &lib)
            .await
            .is_ok()
    );

    // Create a scratch topic on dev's context board with 3 posts, hiding post #2.
    let src_post = d
        .dispatch(
            &[
                s("board"),
                s("post"),
                s("."),
                s("--title"),
                s("WAL Checkpoints"),
                s("--tag"),
                s("sqlite"),
                s("Opening finding about WAL."),
            ],
            &dev,
        )
        .await;
    assert!(src_post.is_ok(), "{}", src_post.message());
    let KjResult::Ok { data: Some(src_data), .. } = src_post else {
        panic!("expected source data");
    };
    let src_doc_id = ContextId::parse(src_data["document_id"].as_str().unwrap()).unwrap();

    assert!(
        d.dispatch(&[s("board"), s("reply"), s("./wal-checkpoints"), s("secret noise to hide")], &dev)
            .await
            .is_ok()
    );
    assert!(
        d.dispatch(&[s("board"), s("reply"), s("./wal-checkpoints"), s("Confirmed fix in pragma.")], &dev)
            .await
            .is_ok()
    );
    assert!(
        d.dispatch(&[s("board"), s("hide"), s("./wal-checkpoints#2")], &dev)
            .await
            .is_ok()
    );

    // Dev promotes to curated `librarian/kb` -> held + ask + `promoted_from` recorded.
    let promoted = d
        .dispatch(
            &[
                s("board"),
                s("promote"),
                s("./wal-checkpoints"),
                s("--to"),
                s("librarian/kb"),
                s("--title"),
                s("SQLite WAL Guide"),
            ],
            &dev,
        )
        .await;
    assert!(promoted.is_ok(), "promote failed: {}", promoted.message());
    let KjResult::Ok { data: Some(p_data), .. } = promoted else {
        panic!("expected promote data");
    };
    assert_eq!(p_data["held"], true);
    assert_eq!(p_data["promoted_from"], src_doc_id.to_hex());
    let promoted_doc_id = ContextId::parse(p_data["document_id"].as_str().unwrap()).unwrap();
    let ask_id = p_data["ask_id"].as_str().unwrap().to_string();

    let topic_row = d.kernel_db().lock().get_topic(promoted_doc_id).unwrap().unwrap();
    assert_eq!(topic_row.promoted_from, Some(src_doc_id));
    assert_eq!(topic_row.tags, vec!["sqlite".to_string()]);

    // Librarian allows the promoted entry -> visible digest includes #1 and #3, excludes hidden #2.
    assert!(d.dispatch(&[s("ledger"), s("allow"), ask_id], &lib).await.is_ok());
    let read = d
        .dispatch(&[s("board"), s("read"), s("librarian/kb/sqlite-wal-guide")], &dev)
        .await;
    assert!(read.is_ok(), "{}", read.message());
    let body = read.message();
    assert!(body.contains("Opening finding about WAL."), "{body}");
    assert!(body.contains("Confirmed fix in pragma."), "{body}");
    assert!(!body.contains("secret noise to hide"), "hidden post must not be promoted:\n{body}");

    // `--summarize` without a configured `distill` slot fails loudly.
    let no_distill = d
        .dispatch(
            &[
                s("board"),
                s("promote"),
                s("./wal-checkpoints"),
                s("--to"),
                s("librarian/kb"),
                s("--summarize"),
            ],
            &dev,
        )
        .await;
    assert!(!no_distill.is_ok(), "--summarize must fail when no distill slot is configured");
    assert!(
        no_distill.message().contains("distill"),
        "error should name the missing distill slot: {}",
        no_distill.message()
    );
}

#[tokio::test]
async fn promote_summarize_uses_caller_distill_slot() {
    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let dev_id = create_character(&d, "dev", false).await;

    // Register a mock backend and bind it to dev's `distill` slot before creating dev_ctx.
    let admin = super::super::test_helpers::test_caller();
    {
        let db = d.kernel_db().lock();
        crate::test_backends::example_backends(&db);
    }
    let set_slot = d
        .dispatch(
            &[
                s("character"),
                s("slot"),
                s("set"),
                s("dev"),
                s("distill"),
                s("anthropic/claude-haiku-4-5"),
                s("--max-tokens"),
                s("512"),
            ],
            &admin,
        )
        .await;
    assert!(set_slot.is_ok(), "character slot set failed: {}", set_slot.message());

    let dev_ctx = ContextId::new();
    {
        let mut db = d.kernel_db().lock();
        let ws = db.get_or_create_default_workspace(dev_id).unwrap();
        let row = ContextRow {
            label: Some("dev-ctx".to_string()),
            created_at: now_millis() as i64,
            supervisor_ctx: Some(root_ctx),
            ..context_row(dev_ctx, dev_id)
        };
        db.insert_placed_context(&row, ws).unwrap();
        db.upsert_context_binding(dev_ctx, &worker_binding()).unwrap();
        db.write_context_character(dev_ctx, dev_id, Some(root_ctx), None).unwrap();
    }
    let dev = caller_as(dev_id, Some(dev_ctx));
    {
        let mut llm = d.kernel().llm().write().await;
        llm.register(
            "anthropic",
            Arc::new(crate::llm::Provider::Mock(crate::llm::MockClient::new(
                "## Distilled Summary\n- Key finding preserved.",
            ))),
        );
    }

    assert!(d.dispatch(&[s("board"), s("create"), s("memory")], &dev).await.is_ok());
    assert!(
        d.dispatch(
            &[s("board"), s("post"), s("."), s("--title"), s("Raw Notes"), s("Long raw discussion.")],
            &dev,
        )
        .await
        .is_ok()
    );

    let promoted = d
        .dispatch(
            &[
                s("board"),
                s("promote"),
                s("./raw-notes"),
                s("--to"),
                s("memory"),
                s("--summarize"),
            ],
            &dev,
        )
        .await;
    assert!(promoted.is_ok(), "promote --summarize failed: {}", promoted.message());

    let read = d.dispatch(&[s("board"), s("read"), s("memory/raw-notes")], &dev).await;
    assert!(read.is_ok(), "{}", read.message());
    assert!(
        read.message().contains("Key finding preserved."),
        "expected distilled summary:\n{}",
        read.message()
    );
}

#[tokio::test]
async fn open_board_rate_nudge_refuses_flood_per_character() {
    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let alice_id = create_character(&d, "alice", false).await;
    let bob_id = create_character(&d, "bob", false).await;
    let alice_ctx = register_bound_context(&d, "alice-ctx", alice_id, Some(root_ctx), &worker_binding());
    let bob_ctx = register_bound_context(&d, "bob-ctx", bob_id, Some(root_ctx), &worker_binding());
    let alice = caller_as(alice_id, Some(alice_ctx));
    let bob = caller_as(bob_id, Some(bob_ctx));

    d.board_rate_limiter().configure(3, 60_000);
    assert!(d.dispatch(&[s("board"), s("create"), s("chat")], &alice).await.is_ok());

    for i in 1..=3 {
        let res = d
            .dispatch(
                &[s("board"), s("post"), s("alice/chat"), s("--title"), format!("Post {i}"), s("hi")],
                &alice,
            )
            .await;
        assert!(res.is_ok(), "post {i} should succeed: {}", res.message());
    }

    // 4th post by alice hits the rate limit loudly.
    let flood = d
        .dispatch(
            &[s("board"), s("post"), s("alice/chat"), s("--title"), s("Post 4"), s("flood")],
            &alice,
        )
        .await;
    assert!(!flood.is_ok(), "4th post must be refused by rate limiter");
    assert!(
        flood.message().contains("3 posts per 60s"),
        "rate limit error must name the limit: {}",
        flood.message()
    );

    // Bob has his own window on the same board and succeeds.
    let bob_post = d
        .dispatch(
            &[s("board"), s("post"), s("alice/chat"), s("--title"), s("Bob Post"), s("ok")],
            &bob,
        )
        .await;
    assert!(bob_post.is_ok(), "bob should not be rate-limited by alice: {}", bob_post.message());
}

#[tokio::test]
async fn gate_toml_overrides_curated_and_open_board_policies() {
    use crate::vfs::VfsOps;

    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let lib_id = create_character(&d, "librarian", false).await;
    let trusted_id = create_character(&d, "trusted", false).await;
    let noisy_id = create_character(&d, "noisy", false).await;

    let lib_ctx = register_bound_context(&d, "lib-ctx", lib_id, Some(root_ctx), &supervisor_binding());
    let trusted_ctx = register_bound_context(&d, "trusted-ctx", trusted_id, Some(root_ctx), &worker_binding());
    let noisy_ctx = register_bound_context(&d, "noisy-ctx", noisy_id, Some(root_ctx), &worker_binding());

    let lib = caller_as(lib_id, Some(lib_ctx));
    let trusted = caller_as(trusted_id, Some(trusted_ctx));
    let noisy = caller_as(noisy_id, Some(noisy_ctx));

    assert!(
        d.dispatch(&[s("board"), s("create"), s("kb"), s("--policy"), s("curated")], &lib)
            .await
            .is_ok()
    );
    assert!(
        d.dispatch(&[s("board"), s("create"), s("open-room"), s("--policy"), s("open")], &lib)
            .await
            .is_ok()
    );

    // Write gate.toml: allow `trusted` direct publish to curated boards, deny `noisy` on open boards (puts into held-ask path).
    let gate_toml = r#"
[character.trusted]
allow = ["kj board post", "kj board reply"]

[character.noisy]
deny = ["kj board post"]
"#;
    let gate_path = kaijutsu_types::paths::config_path(crate::kj::gate_policy::GATE_CONFIG_FILE);
    d.kernel()
        .vfs()
        .write_all(std::path::Path::new(&gate_path), gate_toml.as_bytes())
        .await
        .expect("write gate.toml");

    // `trusted` publishes directly to curated `librarian/kb` without an ask.
    let trusted_post = d
        .dispatch(
            &[s("board"), s("post"), s("librarian/kb"), s("--title"), s("Trusted Note"), s("direct")],
            &trusted,
        )
        .await;
    assert!(trusted_post.is_ok(), "{}", trusted_post.message());
    if let KjResult::Ok { data: Some(ref v), .. } = trusted_post {
        assert_eq!(v["held"], false, "gate.toml allow must publish directly to curated board");
    } else {
        panic!("expected data");
    }

    // `noisy` posting to open `librarian/open-room` is held with a ledger ask.
    let noisy_post = d
        .dispatch(
            &[s("board"), s("post"), s("librarian/open-room"), s("--title"), s("Noisy Post"), s("held on open")],
            &noisy,
        )
        .await;
    assert!(noisy_post.is_ok(), "{}", noisy_post.message());
    let KjResult::Ok { data: Some(noisy_data), .. } = noisy_post else {
        panic!("expected data");
    };
    assert_eq!(noisy_data["held"], true, "gate.toml deny on open board must hold post");
    let ask_id = noisy_data["ask_id"].as_str().unwrap().to_string();

    // Board owner can release it via `kj ledger allow`.
    assert!(d.dispatch(&[s("ledger"), s("allow"), ask_id], &lib).await.is_ok());
    let read = d
        .dispatch(&[s("board"), s("read"), s("librarian/open-room/noisy-post")], &lib)
        .await;
    assert!(read.message().contains("held on open"), "{}", read.message());
}

#[tokio::test]
async fn curated_board_held_posts_are_rate_limited() {
    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let lib_id = create_character(&d, "librarian", false).await;
    let writer_id = create_character(&d, "writer", false).await;
    let lib_ctx = register_bound_context(&d, "lib-ctx", lib_id, Some(root_ctx), &supervisor_binding());
    let writer_ctx = register_bound_context(&d, "writer-ctx", writer_id, Some(root_ctx), &worker_binding());
    let lib = caller_as(lib_id, Some(lib_ctx));
    let writer = caller_as(writer_id, Some(writer_ctx));

    d.board_rate_limiter().configure(2, 60_000);
    assert!(
        d.dispatch(&[s("board"), s("create"), s("kb"), s("--policy"), s("curated")], &lib)
            .await
            .is_ok()
    );

    for i in 1..=2 {
        let res = d
            .dispatch(
                &[s("board"), s("post"), s("librarian/kb"), s("--title"), format!("Proposal {i}"), s("body")],
                &writer,
            )
            .await;
        assert!(res.is_ok(), "proposal {i} should be held: {}", res.message());
    }
    assert_eq!(d.kernel_db().lock().list_pending_asks().unwrap().len(), 2);

    // 3rd held post hits rate limit and opens no 3rd ask.
    let flood = d
        .dispatch(
            &[s("board"), s("post"), s("librarian/kb"), s("--title"), s("Proposal 3"), s("flood")],
            &writer,
        )
        .await;
    assert!(!flood.is_ok(), "curated board flood must be throttled by rate limiter");
    assert!(flood.message().contains("rate limit"), "{}", flood.message());
    assert_eq!(d.kernel_db().lock().list_pending_asks().unwrap().len(), 2);
}

#[tokio::test]
async fn unprivileged_no_context_caller_is_not_treated_as_root() {
    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let lib_id = create_character(&d, "librarian", false).await;
    let stranger_id = create_character(&d, "stranger", false).await;
    let lib_ctx = register_bound_context(&d, "lib-ctx", lib_id, Some(root_ctx), &worker_binding());
    let lib = caller_as(lib_id, Some(lib_ctx));
    let stranger_no_ctx = caller_as(stranger_id, None);

    assert!(
        d.dispatch(&[s("board"), s("create"), s("locked-room"), s("--policy"), s("locked")], &lib)
            .await
            .is_ok()
    );

    let locked_post = d
        .dispatch(
            &[s("board"), s("post"), s("librarian/locked-room"), s("--title"), s("Sneak"), s("body")],
            &stranger_no_ctx,
        )
        .await;
    assert!(
        !locked_post.is_ok(),
        "unprivileged non-root caller with context_id: None must not write to locked board"
    );

    let foreign_create = d
        .dispatch(
            &[s("board"), s("create"), s("hijack"), s("--for"), s("librarian")],
            &stranger_no_ctx,
        )
        .await;
    assert!(
        !foreign_create.is_ok(),
        "unprivileged non-root caller with context_id: None must not create board for another character"
    );
}

#[tokio::test]
async fn board_edit_updates_post_with_policy_and_lock_checks() {
    let d = test_dispatcher().await;
    let (root_id, root_ctx) = seed_root(&d);
    let owner_id = create_character(&d, "alice", false).await;
    let writer_id = create_character(&d, "bob", false).await;
    let outsider_id = create_character(&d, "carol", false).await;
    let owner_ctx = register_bound_context(&d, "alice-ctx", owner_id, Some(root_ctx), &worker_binding());
    let writer_ctx = register_bound_context(&d, "bob-ctx", writer_id, Some(root_ctx), &worker_binding());
    let outsider_ctx = register_bound_context(&d, "carol-ctx", outsider_id, Some(root_ctx), &worker_binding());

    let root = caller_as(root_id, Some(root_ctx));
    let owner = caller_as(owner_id, Some(owner_ctx));
    let writer = caller_as(writer_id, Some(writer_ctx));
    let outsider = caller_as(outsider_id, Some(outsider_ctx));

    assert!(d.dispatch(&[s("board"), s("create"), s("notes")], &owner).await.is_ok());
    assert!(
        d.dispatch(
            &[s("board"), s("post"), s("alice/notes"), s("--title"), s("Guide"), s("v1 text")],
            &writer,
        )
        .await
        .is_ok()
    );

    // Author can edit their own post on an open board.
    let edited = d
        .dispatch(&[s("board"), s("edit"), s("alice/notes/guide#1"), s("v2 text")], &writer)
        .await;
    assert!(edited.is_ok(), "author edit should succeed: {edited:?}");
    let read = d.dispatch(&[s("board"), s("read"), s("alice/notes/guide")], &owner).await;
    assert!(read.message().contains("v2 text"), "{}", read.message());
    assert!(!read.message().contains("v1 text"), "{}", read.message());

    // Outsider cannot edit someone else's post.
    let denied = d
        .dispatch(&[s("board"), s("edit"), s("alice/notes/guide#1"), s("hijack")], &outsider)
        .await;
    assert!(!denied.is_ok(), "outsider edit must be refused");

    // Board owner (moderator) can edit another author's post.
    let mod_edit = d
        .dispatch(&[s("board"), s("edit"), s("alice/notes/guide#1"), s("v3 curated")], &owner)
        .await;
    assert!(mod_edit.is_ok(), "board owner edit should succeed: {mod_edit:?}");

    // Empty body and missing post number fail cleanly.
    let empty = d
        .dispatch(&[s("board"), s("edit"), s("alice/notes/guide#1"), s("   ")], &owner)
        .await;
    assert!(!empty.is_ok(), "empty edit must fail");
    let missing = d
        .dispatch(&[s("board"), s("edit"), s("alice/notes/guide#99"), s("nope")], &owner)
        .await;
    assert!(!missing.is_ok(), "missing post edit must fail");

    // Locked topic refuses edits until unlocked.
    assert!(d.dispatch(&[s("board"), s("lock"), s("alice/notes/guide")], &owner).await.is_ok());
    let locked_edit = d
        .dispatch(&[s("board"), s("edit"), s("alice/notes/guide#1"), s("while locked")], &owner)
        .await;
    assert!(!locked_edit.is_ok(), "locked topic edit must be refused");
    assert!(d.dispatch(&[s("board"), s("unlock"), s("alice/notes/guide")], &owner).await.is_ok());

    // Curated board: non-moderator author cannot silently edit after publish; owner can.
    assert!(
        d.dispatch(&[s("board"), s("set"), s("alice/notes"), s("--policy"), s("curated")], &owner)
            .await
            .is_ok()
    );
    let curated_author_edit = d
        .dispatch(&[s("board"), s("edit"), s("alice/notes/guide#1"), s("sneak")], &writer)
        .await;
    assert!(!curated_author_edit.is_ok(), "non-moderator cannot directly edit curated board post");
    let curated_owner_edit = d
        .dispatch(&[s("board"), s("edit"), s("alice/notes/guide#1"), s("v4 owner")], &owner)
        .await;
    assert!(curated_owner_edit.is_ok(), "curated board owner edit should succeed: {curated_owner_edit:?}");

    // Locked board: only root can edit.
    assert!(
        d.dispatch(&[s("board"), s("set"), s("alice/notes"), s("--policy"), s("locked")], &owner)
            .await
            .is_ok()
    );
    let locked_board_owner = d
        .dispatch(&[s("board"), s("edit"), s("alice/notes/guide#1"), s("owner locked")], &owner)
        .await;
    assert!(!locked_board_owner.is_ok(), "locked board refuses non-root owner");
    let locked_board_root = d
        .dispatch(&[s("board"), s("edit"), s("alice/notes/guide#1"), s("v5 root")], &root)
        .await;
    assert!(locked_board_root.is_ok(), "root can edit on locked board: {locked_board_root:?}");
}

#[tokio::test]
async fn board_vi_sessions_edit_reply_post_and_cancel_cleanly() {
    let d = std::sync::Arc::new(test_dispatcher().await);
    d.kernel().broker().set_kj_dispatcher(&d).await;
    let (_root_id, root_ctx) = seed_root(&d);
    let alice_id = create_character(&d, "alice", false).await;
    let mut binding = worker_binding();
    binding.grant(Capability::Editor);
    let alice_ctx = register_bound_context(&d, "alice-ctx", alice_id, Some(root_ctx), &binding);
    let alice = caller_as(alice_id, Some(alice_ctx));

    assert!(d.dispatch(&[s("board"), s("create"), s("notes")], &alice).await.is_ok());
    assert!(
        d.dispatch(
            &[s("board"), s("post"), s("alice/notes"), s("--title"), s("Guide"), s("original line")],
            &alice,
        )
        .await
        .is_ok()
    );

    // 1. Edit existing post via --vi: typing does not mutate board before :w, :w commits, ZQ discards unsaved tail.
    let opened = d
        .dispatch(&[s("board"), s("edit"), s("alice/notes/guide#1"), s("--vi")], &alice)
        .await;
    let KjResult::Ok { data: Some(open_data), .. } = &opened else {
        panic!("expected ok-with-data from board edit --vi, got {opened:?}");
    };
    let sid = open_data["session"].as_u64().expect("session id");
    assert_eq!(open_data["text"].as_str(), Some("original line"));
    assert_eq!(open_data["path"].as_str(), Some("board://alice/notes/guide#1"));

    // Type without saving: live board post must stay unchanged.
    assert!(
        d.dispatch(&[s("vi"), s("keys"), sid.to_string(), s("iUPDATED <Esc>")], &alice)
            .await
            .is_ok()
    );
    let mid_read = d.dispatch(&[s("board"), s("read"), s("alice/notes/guide")], &alice).await;
    assert!(mid_read.message().contains("original line"), "{}", mid_read.message());
    assert!(!mid_read.message().contains("UPDATED"), "unsaved edit must not leak to board");

    // :w commits the edit.
    assert!(
        d.dispatch(&[s("vi"), s("keys"), sid.to_string(), s(":w<CR>")], &alice)
            .await
            .is_ok()
    );
    let saved_read = d.dispatch(&[s("board"), s("read"), s("alice/notes/guide")], &alice).await;
    assert!(saved_read.message().contains("UPDATED original line"), "{}", saved_read.message());

    // Further unsaved edit + ZQ discards and leaves saved text intact.
    assert!(
        d.dispatch(&[s("vi"), s("keys"), sid.to_string(), s("iNOPE <Esc>ZQ")], &alice)
            .await
            .is_ok()
    );
    let after_zq = d.dispatch(&[s("board"), s("read"), s("alice/notes/guide")], &alice).await;
    assert!(after_zq.message().contains("UPDATED original line"), "{}", after_zq.message());
    assert!(!after_zq.message().contains("NOPE"), "{}", after_zq.message());

    // 2. Reply via --vi: :w creates #2, editing more + :wq updates #2 without duplicating #3.
    let reply_open = d
        .dispatch(&[s("board"), s("reply"), s("alice/notes/guide"), s("--vi")], &alice)
        .await;
    let KjResult::Ok { data: Some(reply_data), .. } = &reply_open else {
        panic!("expected ok-with-data from board reply --vi, got {reply_open:?}");
    };
    let rsid = reply_data["session"].as_u64().expect("reply session id");
    assert!(
        d.dispatch(&[s("vi"), s("keys"), rsid.to_string(), s("ifirst draft<Esc>:w<CR>")], &alice)
            .await
            .is_ok()
    );
    assert!(
        d.dispatch(&[s("vi"), s("keys"), rsid.to_string(), s("A plus more<Esc>:wq<CR>")], &alice)
            .await
            .is_ok()
    );
    let after_reply = d.dispatch(&[s("board"), s("read"), s("alice/notes/guide")], &alice).await;
    let KjResult::Ok { data: Some(topic_data), message: reply_msg, .. } = &after_reply else {
        panic!("read failed: {after_reply:?}");
    };
    assert_eq!(topic_data["posts"].as_array().unwrap().len(), 2, "second :w must update #2, not create #3");
    assert!(reply_msg.contains("first draft plus more"), "{reply_msg}");

    // 3. Cancel reply via :q! posts nothing.
    let cancel_open = d
        .dispatch(&[s("board"), s("reply"), s("alice/notes/guide"), s("--vi")], &alice)
        .await;
    let KjResult::Ok { data: Some(cancel_data), .. } = &cancel_open else {
        panic!("expected ok-with-data, got {cancel_open:?}");
    };
    let csid = cancel_data["session"].as_u64().expect("cancel session id");
    assert!(
        d.dispatch(&[s("vi"), s("keys"), csid.to_string(), s("inever mind<Esc>:q!<CR>")], &alice)
            .await
            .is_ok()
    );
    let after_cancel = d.dispatch(&[s("board"), s("read"), s("alice/notes/guide")], &alice).await;
    let KjResult::Ok { data: Some(topic_data2), .. } = &after_cancel else {
        panic!("read failed: {after_cancel:?}");
    };
    assert_eq!(topic_data2["posts"].as_array().unwrap().len(), 2, "cancelled reply must not post");

    // 4. New topic via --vi: ZZ creates topic with #1.
    let post_open = d
        .dispatch(
            &[s("board"), s("post"), s("alice/notes"), s("--title"), s("Drafted in Vi"), s("--vi")],
            &alice,
        )
        .await;
    let KjResult::Ok { data: Some(post_data), .. } = &post_open else {
        panic!("expected ok-with-data from board post --vi, got {post_open:?}");
    };
    let psid = post_data["session"].as_u64().expect("post session id");
    assert!(
        d.dispatch(&[s("vi"), s("keys"), psid.to_string(), s("ihello from vi<Esc>ZZ")], &alice)
            .await
            .is_ok()
    );
    let new_topic = d
        .dispatch(&[s("board"), s("read"), s("alice/notes/drafted-in-vi")], &alice)
        .await;
    assert!(new_topic.is_ok(), "new topic should exist: {new_topic:?}");
    assert!(new_topic.message().contains("hello from vi"), "{}", new_topic.message());
}

#[tokio::test]
async fn board_list_all_and_empty_hint_and_compact_read_data() {
    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let alice_id = create_character(&d, "alice", false).await;
    let bob_id = create_character(&d, "bob", false).await;
    let alice_ctx = register_bound_context(&d, "alice-ctx", alice_id, Some(root_ctx), &worker_binding());
    let bob_ctx = register_bound_context(&d, "bob-ctx", bob_id, Some(root_ctx), &worker_binding());
    let alice = caller_as(alice_id, Some(alice_ctx));
    let bob = caller_as(bob_id, Some(bob_ctx));

    assert!(d.dispatch(&[s("board"), s("create"), s("notes")], &alice).await.is_ok());
    assert!(
        d.dispatch(&[s("board"), s("post"), s("alice/notes"), s("--title"), s("Hello"), s("body text")], &alice)
            .await
            .is_ok()
    );

    // Bob owns no boards: bare `kj board list` gives a helpful hint pointing to --all / recent.
    let bob_empty = d.dispatch(&[s("board"), s("list")], &bob).await;
    assert!(bob_empty.is_ok());
    assert!(bob_empty.message().contains("kj board list --all"), "{}", bob_empty.message());

    // `kj board list --all` discovers alice/notes from bob's context.
    let all = d.dispatch(&[s("board"), s("list"), s("--all")], &bob).await;
    assert!(all.is_ok());
    assert!(all.message().contains("alice/notes"), "{}", all.message());

    // `kj board read` keeps structured post metadata without duplicating full body text in `data`.
    let read = d.dispatch(&[s("board"), s("read"), s("alice/notes/hello")], &bob).await;
    let KjResult::Ok { message, data: Some(data), .. } = read else {
        panic!("expected ok-with-data");
    };
    assert!(message.contains("body text"), "{message}");
    let post0 = &data["posts"].as_array().unwrap()[0];
    assert_eq!(post0["number"].as_u64(), Some(1));
    assert!(post0.get("content").is_none(), "post content should not be duplicated in data: {post0}");

    // `kj board recent --others` excludes topics whose latest post is by the caller.
    let alice_others = d
        .dispatch(&[s("board"), s("recent"), s("--board"), s("alice/notes"), s("--others")], &alice)
        .await;
    assert!(alice_others.is_ok());
    assert!(alice_others.message().contains("(no recent topics)"), "{}", alice_others.message());
    let bob_others = d
        .dispatch(&[s("board"), s("recent"), s("--board"), s("alice/notes"), s("--others")], &bob)
        .await;
    assert!(bob_others.is_ok());
    assert!(bob_others.message().contains("Hello"), "{}", bob_others.message());
}

/// An rc tick shell runs as the privileged system principal for the context it
/// serves; `--others` judges "mine" by that context's performer.
#[tokio::test]
async fn recent_others_in_a_tick_shell_follows_the_served_contexts_performer() {
    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let alice_id = create_character(&d, "alice", false).await;
    let bob_id = create_character(&d, "bob", false).await;
    let alice_ctx = register_bound_context(&d, "alice-ctx", alice_id, Some(root_ctx), &worker_binding());
    let bob_ctx = register_bound_context(&d, "bob-ctx", bob_id, Some(root_ctx), &worker_binding());
    let alice = caller_as(alice_id, Some(alice_ctx));
    assert!(d.dispatch(&[s("board"), s("create"), s("notes")], &alice).await.is_ok());
    assert!(
        d.dispatch(&[s("board"), s("post"), s("alice/notes"), s("--title"), s("Hello"), s("body text")], &alice)
            .await
            .is_ok()
    );
    let tick = |ctx| {
        let mut c = caller_as(alice_id, Some(ctx));
        c.inv.principal_id = kaijutsu_types::PrincipalId::system();
        c.inv.actor_id = kaijutsu_types::PrincipalId::system();
        c.privileged = true;
        c
    };
    let recent = [s("board"), s("recent"), s("--board"), s("alice/notes"), s("--others")];
    let own = d.dispatch(&recent, &tick(alice_ctx)).await;
    assert!(own.message().contains("(no recent topics)"), "alice's own post is not news to alice: {}", own.message());
    let other = d.dispatch(&recent, &tick(bob_ctx)).await;
    assert!(other.message().contains("Hello"), "bob's tick sees alice's post: {}", other.message());
}

#[test]
fn notes_commands_accept_track_and_pagination() {
    let args = ["notes", "--track", "bass", "--performer", "alice", "--before", "7", "--limit", "4", "--json"];
    assert!(BoardArgs::try_parse_from(args).is_ok());
    assert!(BoardArgs::try_parse_from(["notes", "--topic", "alice/memory/vibe", "--before", "3"]).is_ok());
    assert!(BoardArgs::try_parse_from(["notes", "--topic", "alice/memory/vibe", "--track", "bass"]).is_err());
    assert!(BoardArgs::try_parse_from(["notes", "--topic", "alice/memory/vibe", "--performer", "alice"]).is_err());
    assert!(BoardArgs::try_parse_from(["notes", "--after", "1", "--before", "3"]).is_err());
    let args = ["add-note", "--track", "bass", "--at", "3", "--phrase-start", "0", "--score", "abc", "hello"];
    assert!(BoardArgs::try_parse_from(args).is_ok());
    for name in ["notes", "add-note"] {
        let mut command = BoardArgs::command();
        let help = command.find_subcommand_mut(name).unwrap().render_long_help().to_string();
        println!("{help}");
        assert!(help.contains("--track"));
    }
}

#[tokio::test]
async fn track_notes_share_posts_and_preserve_pagination_and_authors() {
    let d = test_dispatcher().await;
    let (_, root_ctx) = seed_root(&d);
    let musician = create_character(&d, "note-musician", false).await;
    let ctx = register_bound_context(&d, "notes-work", musician, Some(root_ctx), &worker_binding());
    let c = caller_as(musician, Some(ctx));
    d.kernel().arm_track_timeline(
        kaijutsu_types::TrackId::new("bass_1").unwrap(),
        kaijutsu_hyoushigi::TickClock::default(),
        kaijutsu_types::Tick::new(10),
    );
    for text in ["first", "second", "third"] {
        let result = d.dispatch(&[s("board"), s("add-note"), s("--track"), s("bass_1"), s("--at"), s("8"), s(text)], &c).await;
        assert!(result.is_ok(), "{}", result.message());
    }
    d.kernel().arm_track_timeline(
        kaijutsu_types::TrackId::new("bass-1").unwrap(),
        kaijutsu_hyoushigi::TickClock::default(),
        kaijutsu_types::Tick::new(10),
    );
    let other = d.dispatch(&[s("board"), s("add-note"), s("--track"), s("bass-1"), s("other track")], &c).await;
    assert!(other.is_ok(), "{}", other.message());
    let ordinary_read = d.dispatch(&[s("board"), s("read"), s("note-musician/music-notes/bass_1")], &c).await;
    assert!(ordinary_read.is_ok(), "{}", ordinary_read.message());
    assert!(!ordinary_read.message().contains("other track"));
    let root = caller_as(seed_root(&d).0, Some(root_ctx));
    let explicit = d.dispatch(&[s("board"), s("notes"), s("--track"), s("bass_1"), s("--performer"), musician.to_hex()], &root).await;
    let KjResult::Ok { data: Some(explicit_data), .. } = explicit else { panic!("notes failed: {explicit:?}") };
    assert_eq!(explicit_data["posts"].as_array().unwrap().len(), 3);
    let result = d.dispatch(&[s("board"), s("notes"), s("--track"), s("bass_1"), s("--before"), s("3"), s("--limit"), s("1"), s("--json")], &c).await;
    let KjResult::Ok { data: Some(data), .. } = result else { panic!("notes failed: {result:?}") };
    assert_eq!(data["posts"][0]["number"], 2);
    assert!(data["posts"][0]["body"].as_str().unwrap().contains("second"));
    assert_eq!(data["posts"][0]["author_id"], musician.to_hex());
    let result = d.dispatch(&[s("board"), s("notes"), s("--track"), s("bass_1"), s("--after"), s("1"), s("--limit"), s("1")], &c).await;
    let KjResult::Ok { data: Some(data), .. } = result else { panic!("notes failed: {result:?}") };
    assert_eq!(data["posts"].as_array().unwrap().len(), 1);
    assert_eq!(data["posts"][0]["number"], 2);
    let topic = d.dispatch(&[s("board"), s("notes"), s("--topic"), s("note-musician/music-notes/bass_1"), s("--after"), s("1"), s("--limit"), s("1")], &c).await;
    let KjResult::Ok { data: Some(topic_data), .. } = topic else { panic!("topic notes failed: {topic:?}") };
    assert_eq!(topic_data, data);
}

#[tokio::test]
async fn concurrent_first_track_notes_share_one_topic() {
    let d = test_dispatcher().await;
    let (_, root_ctx) = seed_root(&d);
    let musician = create_character(&d, "notes-race", false).await;
    let ctx = register_bound_context(&d, "notes-race-work", musician, Some(root_ctx), &worker_binding());
    let c = caller_as(musician, Some(ctx));
    d.kernel().arm_track_timeline(
        kaijutsu_types::TrackId::new("race").unwrap(),
        kaijutsu_hyoushigi::TickClock::default(),
        kaijutsu_types::Tick::new(3),
    );
    let first = [s("board"), s("add-note"), s("--track"), s("race"), s("first")];
    let second = [s("board"), s("add-note"), s("--track"), s("race"), s("second")];
    let (a, b) = tokio::join!(d.dispatch(&first, &c), d.dispatch(&second, &c));
    assert!(a.is_ok(), "{}", a.message());
    assert!(b.is_ok(), "{}", b.message());
    let result = d.dispatch(&[s("board"), s("notes"), s("--track"), s("race")], &c).await;
    let KjResult::Ok { data: Some(data), .. } = result else { panic!("notes failed: {result:?}") };
    assert_eq!(data["posts"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn track_notes_vi_save_updates_one_post_and_cancel_discards() {
    let d = Arc::new(test_dispatcher().await);
    d.kernel().broker().set_kj_dispatcher(&d).await;
    let (_, root_ctx) = seed_root(&d);
    let musician = create_character(&d, "notes-editor", false).await;
    let mut binding = worker_binding();
    binding.grant(Capability::Editor);
    let ctx = register_bound_context(&d, "notes-editor-work", musician, Some(root_ctx), &binding);
    let c = caller_as(musician, Some(ctx));
    d.kernel().arm_track_timeline(kaijutsu_types::TrackId::new("vi").unwrap(), kaijutsu_hyoushigi::TickClock::default(), kaijutsu_types::Tick::new(10));
    let opened = d.dispatch(&[s("board"), s("add-note"), s("--track"), s("vi"), s("--vi")], &c).await;
    let KjResult::Ok { data: Some(data), .. } = opened else { panic!("open failed: {opened:?}") };
    let sid = data["session"].as_u64().unwrap().to_string();
    assert!(d.dispatch(&[s("vi"), s("keys"), sid.clone(), s("ifirst<Esc>:w<CR>")], &c).await.is_ok());
    assert!(d.dispatch(&[s("vi"), s("keys"), sid, s("A more<Esc>:wq<CR>")], &c).await.is_ok());
    let opened = d.dispatch(&[s("board"), s("add-note"), s("--track"), s("vi"), s("--vi")], &c).await;
    let KjResult::Ok { data: Some(data), .. } = opened else { panic!("open failed: {opened:?}") };
    let sid = data["session"].as_u64().unwrap().to_string();
    assert!(d.dispatch(&[s("vi"), s("keys"), sid, s("idiscard<Esc>:q!<CR>")], &c).await.is_ok());
    let result = d.dispatch(&[s("board"), s("notes"), s("--track"), s("vi")], &c).await;
    let KjResult::Ok { data: Some(data), .. } = result else { panic!("notes failed: {result:?}") };
    assert_eq!(data["posts"].as_array().unwrap().len(), 1);
    let body = data["posts"][0]["body"].as_str().unwrap();
    assert!(body.contains("Opened at tick 10; sent at tick 10."), "{body}");
    assert!(body.contains("first more"), "{body}");
    assert!(!body.contains("discard"), "{body}");
}

#[tokio::test]
async fn track_board_ref_shares_score_context_board_and_keeps_character_refs() {
    let d = test_dispatcher().await;
    let (root, root_ctx) = seed_root(&d);
    let a = create_character(&d, "track-a", false).await;
    let b = create_character(&d, "track-b", false).await;
    let track_character = create_character(&d, "track", false).await;
    let score_ctx = register_bound_context(&d, "track-score", root, Some(root_ctx), &worker_binding());
    let a_ctx = register_bound_context(&d, "track-a-work", a, Some(root_ctx), &worker_binding());
    let b_ctx = register_bound_context(&d, "track-b-work", b, Some(root_ctx), &worker_binding());
    let track_ctx = register_bound_context(&d, "track-char-work", track_character, Some(root_ctx), &worker_binding());
    let a = caller_as(a, Some(a_ctx));
    let b = caller_as(b, Some(b_ctx));
    let track_caller = caller_as(track_character, Some(track_ctx));
    let root_caller = caller_as(root, Some(root_ctx));
    d.kernel_db().lock().upsert_track(&crate::kernel_db::PersistedTrack {
        track_id: "band".into(), period_ms: 500, beats_per_phrase: 4, playhead_tick: None,
        playing: false, score_context_id: Some(score_ctx), clock_kind: "system".into(),
    }).unwrap();
    let missing = d.dispatch(&[s("board"), s("topics"), s("@track/missing")], &a).await;
    assert!(!missing.is_ok(), "unknown tracks must fail");
    let posted = d.dispatch(&[s("board"), s("post"), s("@track/band"), s("--title"), s("handoff"), s("from a")], &a).await;
    assert!(posted.is_ok(), "{}", posted.message());
    let reply = d.dispatch(&[s("board"), s("reply"), s("@track/band/handoff"), s("from b")], &b).await;
    assert!(reply.is_ok(), "{}", reply.message());
    let read = d.dispatch(&[s("board"), s("read"), s("@track/band/handoff")], &a).await;
    assert!(read.message().contains("from a") && read.message().contains("from b"), "{}", read.message());
    let lock = d.dispatch(&[s("board"), s("lock"), s("@track/band/handoff")], &root_caller).await;
    assert!(lock.is_ok(), "{}", lock.message());
    assert!(!d.dispatch(&[s("board"), s("reply"), s("@track/band/handoff"), s("blocked")], &b).await.is_ok());
    assert!(d.dispatch(&[s("board"), s("create"), s("band")], &track_caller).await.is_ok());
    assert!(d.dispatch(&[s("board"), s("post"), s("track/band"), s("--title"), s("separate"), s("character")], &track_caller).await.is_ok());
    let separate = d.dispatch(&[s("board"), s("read"), s("track/band/separate")], &a).await;
    assert!(separate.is_ok(), "{}", separate.message());
}

fn data_str(res: &KjResult, key: &str) -> String {
    let KjResult::Ok { data: Some(v), .. } = res else {
        panic!("expected structured data with '{key}', got {res:?}");
    };
    v[key].as_str().unwrap_or_else(|| panic!("no '{key}' in {v}")).to_string()
}

fn topic_row(d: &KjDispatcher, short: &str) -> BoardTopicRow {
    d.kernel_db().lock().resolve_topic_prefix(short).expect("topic by prefix")
}

/// Every write verb on a locked board, for each role: only root (or house)
/// gets through, except that the board's moderators may `unlock`; every
/// refusal names the lock.
#[tokio::test]
async fn locked_board_refuses_every_write_verb_except_root_or_house() {
    let d = test_dispatcher().await;
    let (root_id, root_ctx) = seed_root(&d);
    let owner_id = create_character(&d, "librarian", false).await;
    let supervisor_id = create_character(&d, "senpai", false).await;
    let creator_id = create_character(&d, "author", false).await;
    let unrelated_id = create_character(&d, "stranger", false).await;

    let supervisor_ctx = register_bound_context(&d, "senpai-ctx", supervisor_id, Some(root_ctx), &worker_binding());
    let owner_ctx = register_bound_context(&d, "lib-ctx", owner_id, Some(supervisor_ctx), &worker_binding());
    let creator_ctx = register_bound_context(&d, "author-ctx", creator_id, Some(root_ctx), &worker_binding());
    let unrelated_ctx = register_bound_context(&d, "out-ctx", unrelated_id, Some(root_ctx), &worker_binding());

    let owner = caller_as(owner_id, Some(owner_ctx));
    let supervisor = caller_as(supervisor_id, Some(supervisor_ctx));
    let creator = caller_as(creator_id, Some(creator_ctx));
    let unrelated = caller_as(unrelated_id, Some(unrelated_ctx));
    let root = caller_as(root_id, Some(root_ctx));

    let ok = |res: KjResult, what: &str| assert!(res.is_ok(), "{what}: {}", res.message());
    ok(d.dispatch(&[s("board"), s("create"), s("vault")], &owner).await, "create vault");
    ok(d.dispatch(&[s("board"), s("create"), s("scratch")], &owner).await, "create scratch");
    ok(d.dispatch(&[s("board"), s("post"), s("librarian/vault"), s("--title"), s("Shared"), s("one")], &creator).await, "post shared");
    ok(d.dispatch(&[s("board"), s("reply"), s("librarian/vault/shared"), s("two")], &creator).await, "reply two");
    ok(d.dispatch(&[s("board"), s("reply"), s("librarian/vault/shared"), s("three")], &creator).await, "reply three");
    ok(d.dispatch(&[s("board"), s("hide"), s("librarian/vault/shared#3")], &owner).await, "hide three");
    ok(d.dispatch(&[s("board"), s("post"), s("librarian/vault"), s("--title"), s("Pinned"), s("pin me")], &creator).await, "post pinned");
    ok(d.dispatch(&[s("board"), s("pin"), s("librarian/vault/pinned")], &owner).await, "pin pinned");
    ok(d.dispatch(&[s("board"), s("post"), s("librarian/scratch"), s("--title"), s("Source"), s("src")], &creator).await, "post source");
    ok(d.dispatch(&[s("board"), s("set"), s("librarian/vault"), s("--policy"), s("locked")], &owner).await, "lock vault");

    // In this order every verb is valid on its own terms, so root's row
    // shows that only the lock refuses the others.
    let verbs: Vec<(&str, Vec<String>)> = vec![
        ("post", vec![s("post"), s("librarian/vault"), s("--title"), s("Fresh"), s("body")]),
        ("promote", vec![s("promote"), s("librarian/scratch/source"), s("--to"), s("librarian/vault")]),
        ("reply", vec![s("reply"), s("librarian/vault/shared"), s("four")]),
        ("edit", vec![s("edit"), s("librarian/vault/shared#1"), s("one edited")]),
        ("hide", vec![s("hide"), s("librarian/vault/shared#2")]),
        ("unhide", vec![s("unhide"), s("librarian/vault/shared#3")]),
        ("lock", vec![s("lock"), s("librarian/vault/shared")]),
        ("unlock", vec![s("unlock"), s("librarian/vault/shared")]),
        ("resolve", vec![s("resolve"), s("librarian/vault/shared")]),
        ("reopen", vec![s("reopen"), s("librarian/vault/shared")]),
        ("pin", vec![s("pin"), s("librarian/vault/shared")]),
        ("unpin", vec![s("unpin"), s("librarian/vault/pinned")]),
        ("archive", vec![s("archive"), s("librarian/vault/pinned")]),
        ("set", vec![s("set"), s("librarian/vault"), s("--policy"), s("open")]),
    ];

    for (role, who) in [("owner", &owner), ("senpai", &supervisor), ("creator", &creator), ("unrelated", &unrelated)] {
        for (verb, args) in &verbs {
            let mut argv = vec![s("board")];
            argv.extend(args.iter().cloned());
            let res = d.dispatch(&argv, who).await;
            if *verb == "unlock" && matches!(role, "owner" | "senpai") {
                assert!(res.is_ok(), "{role} may unlock on a locked board: {}", res.message());
                continue;
            }
            assert!(!res.is_ok(), "{role} must not {verb} on a locked board: {}", res.message());
            assert!(
                res.message().contains("locked"),
                "{role} {verb} refusal must name the board lock: {}",
                res.message()
            );
        }
    }

    {
        let db = d.kernel_db().lock();
        let board = db.get_character_board_by_slug(owner_id, "vault").unwrap().unwrap();
        assert_eq!(board.write_policy, BoardWritePolicy::Locked, "refused set must leave the board locked");
        let shared = db.get_topic_by_slug(board.board_id, "shared").unwrap().unwrap();
        assert_eq!(shared.status, TopicStatus::Open);
        assert!(!shared.locked);
        let pinned = db.get_topic_by_slug(board.board_id, "pinned").unwrap().unwrap();
        assert_eq!(pinned.status, TopicStatus::Pinned);
    }

    for (verb, args) in &verbs {
        let mut argv = vec![s("board")];
        argv.extend(args.iter().cloned());
        let res = d.dispatch(&argv, &root).await;
        assert!(res.is_ok(), "root must {verb} on a locked board: {}", res.message());
    }
}

/// Archived is terminal except a moderator's explicit `reopen`, through
/// every ref form; `resolve` and `reopen` never drop a pin.
#[tokio::test]
async fn archived_topics_stay_archived_and_pins_survive_resolve() {
    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let owner_id = create_character(&d, "librarian", false).await;
    let creator_id = create_character(&d, "author", false).await;
    let unrelated_id = create_character(&d, "stranger", false).await;
    let owner_ctx = register_bound_context(&d, "lib-ctx", owner_id, Some(root_ctx), &worker_binding());
    let creator_ctx = register_bound_context(&d, "author-ctx", creator_id, Some(root_ctx), &worker_binding());
    let unrelated_ctx = register_bound_context(&d, "out-ctx", unrelated_id, Some(root_ctx), &worker_binding());
    let owner = caller_as(owner_id, Some(owner_ctx));
    let creator = caller_as(creator_id, Some(creator_ctx));
    let unrelated = caller_as(unrelated_id, Some(unrelated_ctx));

    assert!(d.dispatch(&[s("board"), s("create"), s("notes")], &owner).await.is_ok());
    let posted = d
        .dispatch(&[s("board"), s("post"), s("librarian/notes"), s("--title"), s("Noise"), s("loud")], &creator)
        .await;
    assert!(posted.is_ok(), "{}", posted.message());
    let hex = data_str(&posted, "short_id");
    let archived = d.dispatch(&[s("board"), s("archive"), s("librarian/notes/noise")], &owner).await;
    assert!(archived.is_ok(), "{}", archived.message());

    for (who_name, who, verb, target) in [
        ("creator", &creator, "reopen", hex.clone()),
        ("creator", &creator, "resolve", hex.clone()),
        ("unrelated", &unrelated, "reopen", hex.clone()),
        ("owner", &owner, "resolve", hex.clone()),
        ("owner", &owner, "pin", hex.clone()),
        ("owner", &owner, "lock", hex.clone()),
        ("owner", &owner, "archive", hex.clone()),
        ("owner", &owner, "hide", format!("{hex}#1")),
        ("creator", &creator, "reply", hex.clone()),
    ] {
        let mut argv = vec![s("board"), s(verb), target];
        if verb == "reply" {
            argv.push(s("still here"));
        }
        let res = d.dispatch(&argv, who).await;
        assert!(!res.is_ok(), "{who_name} {verb} on an archived topic must be refused: {}", res.message());
        assert!(res.message().contains("archived"), "{who_name} {verb}: {}", res.message());
        let row = topic_row(&d, &hex);
        assert_eq!(row.status, TopicStatus::Archived, "{who_name} {verb} changed an archived topic");
        assert!(!row.locked, "{who_name} {verb} locked an archived topic");
    }

    // A moderator restores it explicitly.
    let restored = d.dispatch(&[s("board"), s("reopen"), s(&hex)], &owner).await;
    assert!(restored.is_ok(), "{}", restored.message());
    assert_eq!(topic_row(&d, &hex).status, TopicStatus::Open);

    // A pin survives resolve and reopen, from the creator and the owner alike.
    assert!(d.dispatch(&[s("board"), s("pin"), s(&hex)], &owner).await.is_ok());
    for (who_name, who, verb) in [
        ("creator", &creator, "resolve"),
        ("owner", &owner, "resolve"),
        ("creator", &creator, "reopen"),
    ] {
        let res = d.dispatch(&[s("board"), s(verb), s(&hex)], who).await;
        assert!(!res.is_ok(), "{who_name} {verb} must not drop a pin: {}", res.message());
        assert!(res.message().contains("pinned"), "{who_name} {verb}: {}", res.message());
        assert_eq!(topic_row(&d, &hex).status, TopicStatus::Pinned);
    }

    // Unpinned, the creator resolves and reopens their own topic.
    assert!(d.dispatch(&[s("board"), s("unpin"), s(&hex)], &owner).await.is_ok());
    let resolved = d.dispatch(&[s("board"), s("resolve"), s(&hex)], &creator).await;
    assert!(resolved.is_ok(), "{}", resolved.message());
    assert_eq!(topic_row(&d, &hex).status, TopicStatus::Resolved);
    let reopened = d.dispatch(&[s("board"), s("reopen"), s(&hex)], &creator).await;
    assert!(reopened.is_ok(), "{}", reopened.message());
    assert_eq!(topic_row(&d, &hex).status, TopicStatus::Open);
}

/// An edit meets the same `gate.toml` hold decision as the post it edits;
/// an edit that would be held is refused rather than landing unreviewed.
#[tokio::test]
async fn open_board_edit_meets_the_gate_hold_decision() {
    use crate::vfs::VfsOps;

    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let lib_id = create_character(&d, "librarian", false).await;
    let noisy_id = create_character(&d, "noisy", false).await;
    let lib_ctx = register_bound_context(&d, "lib-ctx", lib_id, Some(root_ctx), &supervisor_binding());
    let noisy_ctx = register_bound_context(&d, "noisy-ctx", noisy_id, Some(root_ctx), &worker_binding());
    let lib = caller_as(lib_id, Some(lib_ctx));
    let noisy = caller_as(noisy_id, Some(noisy_ctx));

    assert!(d.dispatch(&[s("board"), s("create"), s("open-room")], &lib).await.is_ok());
    let gate_toml = "[character.noisy]\ndeny = [\"kj board post\"]\n";
    let gate_path = kaijutsu_types::paths::config_path(crate::kj::gate_policy::GATE_CONFIG_FILE);
    d.kernel()
        .vfs()
        .write_all(std::path::Path::new(&gate_path), gate_toml.as_bytes())
        .await
        .expect("write gate.toml");

    let held = d
        .dispatch(&[s("board"), s("post"), s("librarian/open-room"), s("--title"), s("Noisy"), s("reviewed text")], &noisy)
        .await;
    assert!(held.is_ok(), "{}", held.message());
    let ask_id = data_str(&held, "ask_id");
    assert!(d.dispatch(&[s("ledger"), s("allow"), ask_id], &lib).await.is_ok());

    let sneak = d
        .dispatch(&[s("board"), s("edit"), s("librarian/open-room/noisy#1"), s("unreviewed text")], &noisy)
        .await;
    assert!(!sneak.is_ok(), "a held author's edit must not publish unreviewed: {}", sneak.message());
    assert!(sneak.message().contains("held for review"), "{}", sneak.message());
    let read = d.dispatch(&[s("board"), s("read"), s("librarian/open-room/noisy")], &lib).await;
    assert!(read.message().contains("reviewed text"), "{}", read.message());
    assert!(!read.message().contains("unreviewed text"), "{}", read.message());

    // A reply is not held for `noisy`, so editing that reply follows the reply's decision.
    let reply = d
        .dispatch(&[s("board"), s("reply"), s("librarian/open-room/noisy"), s("reply text")], &noisy)
        .await;
    assert!(reply.is_ok(), "{}", reply.message());
    let reply_edit = d
        .dispatch(&[s("board"), s("edit"), s("librarian/open-room/noisy#2"), s("reply edited")], &noisy)
        .await;
    assert!(reply_edit.is_ok(), "{}", reply_edit.message());

    // The owner is not held and still edits the post.
    let owner_edit = d
        .dispatch(&[s("board"), s("edit"), s("librarian/open-room/noisy#1"), s("owner text")], &lib)
        .await;
    assert!(owner_edit.is_ok(), "{}", owner_edit.message());
}

/// A held post whose ask could not be recorded stays held: nothing can
/// publish it without a review record.
#[tokio::test]
async fn held_post_without_an_ask_cannot_be_published_by_unhide() {
    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let lib_id = create_character(&d, "librarian", false).await;
    let writer_id = create_character(&d, "writer", false).await;
    let lib_ctx = register_bound_context(&d, "lib-ctx", lib_id, Some(root_ctx), &supervisor_binding());
    let writer_ctx = register_bound_context(&d, "writer-ctx", writer_id, Some(root_ctx), &worker_binding());
    let lib = caller_as(lib_id, Some(lib_ctx));
    let writer = caller_as(writer_id, Some(writer_ctx));

    assert!(d.dispatch(&[s("board"), s("create"), s("kb"), s("--policy"), s("curated")], &lib).await.is_ok());
    assert!(
        d.dispatch(&[s("board"), s("post"), s("librarian/kb"), s("--title"), s("Base"), s("base body")], &lib)
            .await
            .is_ok()
    );

    let set_fault = |on: bool| {
        let mut db = d.kernel_db().lock();
        let sql = if on {
            "CREATE TRIGGER fail_board_ask BEFORE INSERT ON approval_board_posts BEGIN SELECT RAISE(ABORT, 'injected ask failure'); END;"
        } else {
            "DROP TRIGGER fail_board_ask;"
        };
        db.conn_for_test_mut().execute_batch(sql).unwrap();
    };

    set_fault(true);
    let post = d
        .dispatch(&[s("board"), s("post"), s("librarian/kb"), s("--title"), s("Orphan"), s("orphan_post_token")], &writer)
        .await;
    let reply = d
        .dispatch(&[s("board"), s("reply"), s("librarian/kb/base"), s("orphan_reply_token")], &writer)
        .await;
    set_fault(false);
    assert!(!post.is_ok(), "a post with no ask must fail: {}", post.message());
    assert!(!reply.is_ok(), "a reply with no ask must fail: {}", reply.message());

    for post_ref in ["librarian/kb/orphan#1", "librarian/kb/base#2"] {
        let res = d.dispatch(&[s("board"), s("unhide"), s(post_ref)], &lib).await;
        assert!(!res.is_ok(), "unhide must not publish {post_ref} without review: {}", res.message());
        assert!(res.message().contains("no review ask"), "{post_ref}: {}", res.message());
    }
    for topic in ["librarian/kb/orphan", "librarian/kb/base"] {
        let read = d.dispatch(&[s("board"), s("read"), s(topic)], &lib).await;
        assert!(!read.message().contains("orphan_post_token"), "{}", read.message());
        assert!(!read.message().contains("orphan_reply_token"), "{}", read.message());
    }
}

/// Authority comes from who the caller is, not from how its shell was built:
/// an rc-lifecycle caller (`privileged`) with no relation to a board gets
/// the same answer as any other stranger.
#[tokio::test]
async fn privileged_shell_flag_grants_no_board_authority() {
    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let owner_id = create_character(&d, "librarian", false).await;
    let stranger_id = create_character(&d, "stranger", false).await;
    let owner_ctx = register_bound_context(&d, "lib-ctx", owner_id, Some(root_ctx), &worker_binding());
    let stranger_ctx = register_bound_context(&d, "out-ctx", stranger_id, Some(root_ctx), &worker_binding());
    let owner = caller_as(owner_id, Some(owner_ctx));
    let rc = KjCaller { privileged: true, ..caller_as(stranger_id, Some(stranger_ctx)) };

    assert!(d.dispatch(&[s("board"), s("create"), s("vault")], &owner).await.is_ok());
    let posted = d
        .dispatch(&[s("board"), s("post"), s("librarian/vault"), s("--title"), s("Seed"), s("one")], &owner)
        .await;
    assert!(posted.is_ok(), "{}", posted.message());
    assert!(
        d.dispatch(&[s("board"), s("set"), s("librarian/vault"), s("--policy"), s("locked")], &owner)
            .await
            .is_ok()
    );

    let locked_post = d
        .dispatch(&[s("board"), s("post"), s("librarian/vault"), s("--title"), s("Sneak"), s("body")], &rc)
        .await;
    assert!(!locked_post.is_ok(), "a privileged shell must not post to a foreign locked board");
    assert!(locked_post.message().contains("locked"), "{}", locked_post.message());

    let moderate = d
        .dispatch(&[s("board"), s("set"), s("librarian/vault"), s("--policy"), s("open")], &rc)
        .await;
    assert!(!moderate.is_ok(), "a privileged shell must not moderate a foreign board");
    assert!(
        d.kernel_db().lock().get_character_board_by_slug(owner_id, "vault").unwrap().unwrap().write_policy
            == BoardWritePolicy::Locked
    );
}

/// A pinned topic is unpinned before it is archived, like `resolve`.
#[tokio::test]
async fn archive_refuses_a_pinned_topic() {
    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let owner_id = create_character(&d, "librarian", false).await;
    let owner_ctx = register_bound_context(&d, "lib-ctx", owner_id, Some(root_ctx), &worker_binding());
    let owner = caller_as(owner_id, Some(owner_ctx));
    assert!(d.dispatch(&[s("board"), s("create"), s("notes")], &owner).await.is_ok());
    let posted = d
        .dispatch(&[s("board"), s("post"), s("librarian/notes"), s("--title"), s("Keep"), s("body")], &owner)
        .await;
    let hex = data_str(&posted, "short_id");
    assert!(d.dispatch(&[s("board"), s("pin"), s(&hex)], &owner).await.is_ok());

    let res = d.dispatch(&[s("board"), s("archive"), s(&hex)], &owner).await;
    assert!(!res.is_ok(), "a pinned topic must not archive: {}", res.message());
    assert!(res.message().contains("unpin"), "{}", res.message());
    assert_eq!(topic_row(&d, &hex).status, TopicStatus::Pinned);

    assert!(d.dispatch(&[s("board"), s("unpin"), s(&hex)], &owner).await.is_ok());
    let res = d.dispatch(&[s("board"), s("archive"), s(&hex)], &owner).await;
    assert!(res.is_ok(), "{}", res.message());
}

/// A topic document is retained like a context: `kj doc delete` refuses it
/// and leaves the topic row and blocks in place.
#[tokio::test]
async fn doc_delete_refuses_a_board_topic() {
    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let owner_id = create_character(&d, "librarian", false).await;
    let owner_ctx = register_bound_context(&d, "lib-ctx", owner_id, Some(root_ctx), &worker_binding());
    let owner = caller_as(owner_id, Some(owner_ctx));
    // `kj doc` is outside the worker loadout; the rc shell's flag skips that gate only.
    let doc_caller = KjCaller { confirmed: true, privileged: true, ..owner.clone() };
    assert!(d.dispatch(&[s("board"), s("create"), s("notes")], &owner).await.is_ok());
    let posted = d
        .dispatch(&[s("board"), s("post"), s("librarian/notes"), s("--title"), s("Keep"), s("body")], &owner)
        .await;
    let hex = data_str(&posted, "short_id");
    let doc_id = ContextId::parse(&data_str(&posted, "document_id")).unwrap();

    let res = d.dispatch(&[s("doc"), s("delete"), doc_id.to_hex()], &doc_caller).await;
    assert!(!res.is_ok(), "a topic document must not delete: {}", res.message());
    assert!(res.message().contains("kj board archive"), "{}", res.message());
    assert!(d.block_store().get(doc_id).is_some(), "the topic document must survive");
    assert_eq!(topic_row(&d, &hex).status, TopicStatus::Open);
}

/// `set` on a context board that does not exist yet creates nothing for a
/// caller that may not moderate it.
#[tokio::test]
async fn refused_set_does_not_create_a_context_board() {
    let d = test_dispatcher().await;
    let (root, root_ctx) = seed_root(&d);
    let a = create_character(&d, "track-a", false).await;
    let score_ctx = register_bound_context(&d, "track-score", root, Some(root_ctx), &worker_binding());
    let a_ctx = register_bound_context(&d, "track-a-work", a, Some(root_ctx), &worker_binding());
    d.kernel_db().lock().upsert_track(&crate::kernel_db::PersistedTrack {
        track_id: "band".into(), period_ms: 500, beats_per_phrase: 4, playhead_tick: None,
        playing: false, score_context_id: Some(score_ctx), clock_kind: "system".into(),
    }).unwrap();
    let a = caller_as(a, Some(a_ctx));

    let res = d.dispatch(&[s("board"), s("set"), s("@track/band"), s("--desc"), s("mine")], &a).await;
    assert!(!res.is_ok(), "a stranger must not moderate a track board: {}", res.message());
    assert!(
        d.kernel_db().lock().get_context(score_ctx).unwrap().unwrap().board_id.is_none(),
        "a refused set must not create the board row"
    );
}

/// Replies from many threads each get their own post number.
#[tokio::test]
async fn concurrent_replies_report_distinct_post_numbers() {
    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let owner_id = create_character(&d, "librarian", false).await;
    let owner_ctx = register_bound_context(&d, "lib-ctx", owner_id, Some(root_ctx), &worker_binding());
    let owner = caller_as(owner_id, Some(owner_ctx));
    d.board_rate_limiter().configure(10_000, 60_000);
    assert!(d.dispatch(&[s("board"), s("create"), s("notes")], &owner).await.is_ok());
    let posted = d
        .dispatch(&[s("board"), s("post"), s("librarian/notes"), s("--title"), s("Busy"), s("one")], &owner)
        .await;
    let hex = data_str(&posted, "short_id");

    let numbers: Vec<u64> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..16)
            .map(|worker| {
                let (d, owner, hex) = (&d, &owner, &hex);
                scope.spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
                    (0..40)
                        .map(|i| {
                            let res = rt.block_on(d.dispatch(
                                &[s("board"), s("reply"), s(hex), format!("w{worker} r{i}")],
                                owner,
                            ));
                            let KjResult::Ok { data: Some(v), .. } = res else { panic!("reply failed: {res:?}") };
                            v["post_number"].as_u64().unwrap()
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers.into_iter().flat_map(|w| w.join().unwrap()).collect()
    });
    let mut sorted = numbers.clone();
    sorted.sort_unstable();
    let duplicates: Vec<u64> = sorted.windows(2).filter(|w| w[0] == w[1]).map(|w| w[0]).collect();
    assert!(duplicates.is_empty(), "replies reported the same post number: {duplicates:?}");
    assert_eq!(sorted, (2..=641).collect::<Vec<u64>>(), "every reply must report its own post number");
}

/// An edit replaces the text it read: a post that grew since the read
/// refuses the edit and keeps the new text.
#[tokio::test]
async fn edit_refuses_a_post_that_changed_since_it_was_read() {
    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let owner_id = create_character(&d, "librarian", false).await;
    let owner_ctx = register_bound_context(&d, "lib-ctx", owner_id, Some(root_ctx), &worker_binding());
    let owner = caller_as(owner_id, Some(owner_ctx));
    assert!(d.dispatch(&[s("board"), s("create"), s("notes")], &owner).await.is_ok());
    let posted = d
        .dispatch(&[s("board"), s("post"), s("librarian/notes"), s("--title"), s("Grow"), s("short")], &owner)
        .await;
    let hex = data_str(&posted, "short_id");
    let topic = topic_row(&d, &hex);
    let snapshot = d.block_store().non_draft_snapshots(topic.document_id).unwrap().remove(0);

    d.block_store().append_text(topic.document_id, &snapshot.id, " and longer").unwrap();

    let err = d
        .replace_post_text(&topic, &snapshot, "rewritten", &owner)
        .expect_err("a changed post must refuse the edit");
    assert!(err.contains("changed"), "{err}");
    let now = d.block_store().get_block_snapshot(topic.document_id, &snapshot.id).unwrap().unwrap();
    assert_eq!(now.content, "short and longer");
}

/// A content write and a board state change are serialized: a write
/// that authorized under one board state lands under that state.
#[tokio::test]
async fn board_writes_and_state_changes_exclude_each_other() {
    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let owner_id = create_character(&d, "librarian", false).await;
    let owner_ctx = register_bound_context(&d, "lib-ctx", owner_id, Some(root_ctx), &worker_binding());
    let owner = caller_as(owner_id, Some(owner_ctx));
    assert!(d.dispatch(&[s("board"), s("create"), s("notes")], &owner).await.is_ok());
    let posted = d
        .dispatch(&[s("board"), s("post"), s("librarian/notes"), s("--title"), s("Busy"), s("one")], &owner)
        .await;
    let hex = data_str(&posted, "short_id");
    let finished = std::sync::atomic::AtomicBool::new(false);
    let run = |argv: Vec<String>, flag: &std::sync::atomic::AtomicBool| {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let res = rt.block_on(d.dispatch(&argv, &owner));
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        res
    };
    let pause = || std::thread::sleep(std::time::Duration::from_millis(250));

    // A state change waits for a write that is mid-flight.
    let write_in_flight = d.board_fence().read();
    std::thread::scope(|scope| {
        let lock = scope.spawn(|| run(vec![s("board"), s("lock"), s(&hex)], &finished));
        // A writer waiting on the fence turns new readers away.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while d.board_fence().try_read().is_some() {
            assert!(std::time::Instant::now() < deadline, "lock never waited on the fence");
            std::thread::yield_now();
        }
        assert!(!finished.load(std::sync::atomic::Ordering::SeqCst), "lock ran while a write was in flight");
        drop(write_in_flight);
        assert!(lock.join().unwrap().is_ok());
    });

    // A write waits for a state change that is mid-flight, then sees its result.
    finished.store(false, std::sync::atomic::Ordering::SeqCst);
    let change_in_flight = d.board_fence().write();
    std::thread::scope(|scope| {
        let reply = scope.spawn(|| run(vec![s("board"), s("reply"), s(&hex), s("late")], &finished));
        pause();
        assert!(!finished.load(std::sync::atomic::Ordering::SeqCst), "reply ran during a state change");
        drop(change_in_flight);
        let res = reply.join().unwrap();
        assert!(!res.is_ok() && res.message().contains("locked"), "{}", res.message());
    });
}

fn post_count_of(d: &KjDispatcher, doc: ContextId) -> i64 {
    d.kernel_db().lock().get_topic(doc).unwrap().unwrap().post_count
}

/// `post_count` is the number of visible posts, whichever verb changed it.
#[tokio::test]
async fn post_count_is_the_visible_post_count_after_every_verb() {
    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let lib_id = create_character(&d, "librarian", false).await;
    let writer_id = create_character(&d, "writer", false).await;
    let lib_ctx = register_bound_context(&d, "lib-ctx", lib_id, Some(root_ctx), &supervisor_binding());
    let writer_ctx = register_bound_context(&d, "writer-ctx", writer_id, Some(root_ctx), &worker_binding());
    let lib = caller_as(lib_id, Some(lib_ctx));
    let writer = caller_as(writer_id, Some(writer_ctx));

    assert!(
        d.dispatch(&[s("board"), s("create"), s("kb"), s("--policy"), s("curated")], &lib)
            .await
            .is_ok()
    );

    // A topic whose only post is held has no visible posts.
    let held = d
        .dispatch(
            &[s("board"), s("post"), s("librarian/kb"), s("--title"), s("Held First"), s("body")],
            &writer,
        )
        .await;
    let doc = ContextId::parse(&data_str(&held, "document_id")).unwrap();
    let ask = data_str(&held, "ask_id");
    assert_eq!(post_count_of(&d, doc), 0, "a held-only topic has no visible posts");

    assert!(d.dispatch(&[s("ledger"), s("allow"), ask], &lib).await.is_ok());
    assert_eq!(post_count_of(&d, doc), 1, "release publishes the first post");

    let reply = d
        .dispatch(&[s("board"), s("reply"), s("librarian/kb/held-first"), s("second")], &lib)
        .await;
    assert!(reply.is_ok(), "{}", reply.message());
    assert_eq!(post_count_of(&d, doc), 2);

    let hide = d.dispatch(&[s("board"), s("hide"), s("librarian/kb/held-first#2")], &lib).await;
    assert!(hide.is_ok(), "{}", hide.message());
    assert_eq!(post_count_of(&d, doc), 1, "hiding a post removes it from the count");
    let unhide = d.dispatch(&[s("board"), s("unhide"), s("librarian/kb/held-first#2")], &lib).await;
    assert!(unhide.is_ok(), "{}", unhide.message());
    assert_eq!(post_count_of(&d, doc), 2, "unhide restores it");

    // A held reply is invisible until released; a released one counts once.
    let held_reply = d
        .dispatch(&[s("board"), s("reply"), s("librarian/kb/held-first"), s("third")], &writer)
        .await;
    let reply_ask = data_str(&held_reply, "ask_id");
    assert_eq!(post_count_of(&d, doc), 2, "a held reply is not counted");
    assert!(d.dispatch(&[s("ledger"), s("allow"), reply_ask], &lib).await.is_ok());
    assert_eq!(post_count_of(&d, doc), 3, "release counts the reply exactly once");
}

/// A topic row that cannot be inserted must not leave its document behind.
#[tokio::test]
async fn failed_topic_insert_discards_the_new_document() {
    let d = test_dispatcher().await;
    let (root_id, root_ctx) = seed_root(&d);
    let root = caller_as(root_id, Some(root_ctx));
    let first = d
        .dispatch(&[s("board"), s("post"), s("."), s("--title"), s("Dup"), s("one")], &root)
        .await;
    assert!(first.is_ok(), "{}", first.message());
    let existing = topic_row(&d, &data_str(&first, "short_id"));

    let doc = ContextId::new();
    d.block_store()
        .create_document_with_block(
            doc,
            root_id,
            DocKind::Topic,
            None,
            Role::User,
            BlockKind::Text,
            "two".to_string(),
            Status::Done,
            ContentType::Markdown,
        )
        .unwrap();
    let row = BoardTopicRow { document_id: doc, ..existing };
    let err = d.insert_topic_or_discard_document(&row).unwrap_err();
    assert!(err.contains("UNIQUE") || err.to_lowercase().contains("unique") || err.contains("exists"), "{err}");
    assert!(!d.block_store().contains(doc), "the orphan document must be removed");
    assert!(d.kernel_db().lock().get_document(doc).unwrap().is_none());
}

/// A refused `:wq` keeps the draft: the error names a reopened session that
/// still holds the text, and a later `:wq` publishes it.
#[tokio::test]
async fn failed_board_wq_keeps_the_draft_in_a_reopened_session() {
    let d = std::sync::Arc::new(test_dispatcher().await);
    d.kernel().broker().set_kj_dispatcher(&d).await;
    let (_root_id, root_ctx) = seed_root(&d);
    let alice_id = create_character(&d, "alice", false).await;
    let mut binding = worker_binding();
    binding.grant(Capability::Editor);
    let alice_ctx = register_bound_context(&d, "alice-ctx", alice_id, Some(root_ctx), &binding);
    let alice = caller_as(alice_id, Some(alice_ctx));

    assert!(d.dispatch(&[s("board"), s("create"), s("notes")], &alice).await.is_ok());
    assert!(
        d.dispatch(
            &[s("board"), s("post"), s("alice/notes"), s("--title"), s("Guide"), s("first")],
            &alice,
        )
        .await
        .is_ok()
    );
    let opened = d
        .dispatch(&[s("board"), s("reply"), s("alice/notes/guide"), s("--vi")], &alice)
        .await;
    let KjResult::Ok { data: Some(open_data), .. } = &opened else {
        panic!("expected a session, got {opened:?}");
    };
    let sid = open_data["session"].as_u64().expect("session id");
    // The topic locks after the session opened, so the commit is refused.
    let lock = d.dispatch(&[s("board"), s("lock"), s("alice/notes/guide")], &alice).await;
    assert!(lock.is_ok(), "{}", lock.message());

    let refused = d
        .dispatch(&[s("vi"), s("keys"), sid.to_string(), s("iprecious draft<Esc>:wq<CR>")], &alice)
        .await;
    let message = refused.message().to_string();
    assert!(!refused.is_ok(), "the refused commit must be reported: {message}");
    let (_, tail) = message
        .split_once("kept open as vi session ")
        .unwrap_or_else(|| panic!("the error must name the session holding the draft: {message}"));
    let new_sid: u64 = tail
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap_or_else(|_| panic!("no session id in: {message}"));

    let unlock = d.dispatch(&[s("board"), s("unlock"), s("alice/notes/guide")], &alice).await;
    assert!(unlock.is_ok(), "{}", unlock.message());
    let saved = d
        .dispatch(&[s("vi"), s("keys"), new_sid.to_string(), s(":wq<CR>")], &alice)
        .await;
    assert!(saved.is_ok(), "{}", saved.message());
    let read = d.dispatch(&[s("board"), s("read"), s("alice/notes/guide")], &alice).await;
    assert!(read.message().contains("precious draft"), "{}", read.message());
}

fn data_of(res: &KjResult) -> serde_json::Value {
    let KjResult::Ok { data: Some(v), .. } = res else {
        panic!("expected structured data, got {res:?}");
    };
    v.clone()
}

fn sorted_keys(v: &serde_json::Value) -> Vec<String> {
    let mut keys: Vec<String> = v.as_object().expect("an object").keys().cloned().collect();
    keys.sort();
    keys
}

#[tokio::test]
async fn topic_wait_returns_posts_and_cursor_without_consuming() {
    let d = test_dispatcher().await;
    let (_root, root_ctx) = seed_root(&d);
    let id = create_character(&d, "alice", false).await;
    let ctx = register_bound_context(&d, "alice-ctx", id, Some(root_ctx), &worker_binding());
    let caller = caller_as(id, Some(ctx));
    assert!(d.dispatch(&[s("board"), s("create"), s("notes")], &caller).await.is_ok());
    assert!(d.dispatch(&[s("board"), s("post"), s("alice/notes"), s("--title"), s("Guide"), s("first")], &caller).await.is_ok());
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
    for _ in 0..2 {
        let result = d.wait_for_topic("alice/notes/guide", Some(0), deadline, &caller).await;
        let data = data_of(&result);
        assert_eq!(data["posts"][0]["text"], "first");
        assert_eq!(data["cursor"], 1);
        assert_eq!(data["reason"], "posts");
    }
    let result = d.wait_for_topic("alice/notes/guide", Some(1), tokio::time::Instant::now(), &caller).await;
    let data = data_of(&result);
    assert_eq!(data["cursor"], 1);
    assert_eq!(data["reason"], "timeout");
    assert!(data["posts"].as_array().unwrap().is_empty());
    assert!(d.dispatch(&[s("board"), s("reply"), s("alice/notes/guide"), s("second")], &caller).await.is_ok());
    assert!(d.dispatch(&[s("board"), s("hide"), s("alice/notes/guide#2")], &caller).await.is_ok());
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    let waiter = d.wait_for_topic("alice/notes/guide", Some(1), deadline, &caller);
    let release = async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(d.dispatch(&[s("board"), s("unhide"), s("alice/notes/guide#2")], &caller).await.is_ok());
    };
    let (result, ()) = tokio::join!(waiter, release);
    let data = data_of(&result);
    assert_eq!(data["reason"], "posts");
    assert_eq!(data["cursor"], 2);
    assert_eq!(data["posts"][0]["text"], "second");
}

/// The `.data` of `list`, `topics`, `recent` and `read` is what clients decode
/// (`kaijutsu_present::board`): the exact keys are the contract.
#[tokio::test]
async fn board_read_verbs_emit_the_structured_data_clients_decode() {
    let d = test_dispatcher().await;
    let (_root_id, root_ctx) = seed_root(&d);
    let alice_id = create_character(&d, "alice", false).await;
    let alice_ctx = register_bound_context(&d, "alice-ctx", alice_id, Some(root_ctx), &worker_binding());
    let alice = caller_as(alice_id, Some(alice_ctx));
    assert!(
        d.dispatch(&[s("board"), s("create"), s("notes"), s("--desc"), s("scratch")], &alice)
            .await
            .is_ok()
    );
    let posted = d
        .dispatch(
            &[s("board"), s("post"), s("alice/notes"), s("--title"), s("Guide [x]"), s("#2 first body\nline two")],
            &alice,
        )
        .await;
    assert!(posted.is_ok(), "{}", posted.message());
    let doc = data_str(&posted, "document_id");
    let reply = d
        .dispatch(&[s("board"), s("reply"), s("alice/notes/guide-x"), s("--to"), s("1"), s("second")], &alice)
        .await;
    assert!(reply.is_ok(), "{}", reply.message());

    let list = data_of(&d.dispatch(&[s("board"), s("list")], &alice).await);
    let boards = list.as_array().expect("list is an array of objects");
    let row = boards.iter().find(|b| b["handle"] == "alice/notes").expect("alice/notes listed");
    assert_eq!(
        sorted_keys(row),
        ["board_id", "description", "handle", "owner", "policy"].map(String::from)
    );
    assert_eq!(row["owner"], "alice");
    assert_eq!(row["policy"], "open");
    assert_eq!(row["description"], "scratch");

    let topic_keys = [
        "age", "board", "board_id", "document_id", "id", "last_post_at", "locked", "path",
        "post_count", "slug", "status", "tags", "title",
    ]
    .map(String::from);
    for argv in [
        vec![s("board"), s("topics"), s("alice/notes")],
        vec![s("board"), s("recent"), s("--board"), s("alice/notes")],
    ] {
        let data = data_of(&d.dispatch(&argv, &alice).await);
        let rows = data.as_array().expect("an array of objects");
        assert_eq!(rows.len(), 1, "{argv:?}");
        assert_eq!(sorted_keys(&rows[0]), topic_keys, "{argv:?}");
        assert_eq!(rows[0]["document_id"], doc);
        assert_eq!(rows[0]["path"], "alice/notes/guide-x");
        assert_eq!(rows[0]["title"], "Guide [x]");
        assert_eq!(rows[0]["post_count"], 2);
        assert_eq!(rows[0]["status"], "open");
        assert_eq!(rows[0]["id"].as_str().unwrap().len(), 8);
    }

    let read = data_of(&d.dispatch(&[s("board"), s("read"), s("alice/notes/guide-x")], &alice).await);
    assert_eq!(
        sorted_keys(&read),
        [
            "board_id", "document_id", "locked", "post_count", "posts", "short_id", "slug",
            "status", "tags", "title"
        ]
        .map(String::from)
    );
    let posts = read["posts"].as_array().unwrap();
    assert_eq!(posts.len(), 2);
    assert_eq!(
        sorted_keys(&posts[0]),
        [
            "author", "author_id", "block_id", "created_at", "excluded", "number",
            "parent_number", "status", "text"
        ]
        .map(String::from)
    );
    assert_eq!(posts[0]["text"], "#2 first body\nline two");
    assert_eq!(posts[0]["author"], "alice");
    assert_eq!(posts[0]["status"], "done");
    assert_eq!(posts[1]["number"], 2);
    assert_eq!(posts[1]["parent_number"], 1);
}

/// The reopened draft belongs to the failed session's requester and
/// performer, not to anyone else.
#[tokio::test]
async fn a_kept_board_draft_is_typable_by_requester_and_performer_only() {
    let d = std::sync::Arc::new(test_dispatcher().await);
    d.kernel().broker().set_kj_dispatcher(&d).await;
    let (_root_id, root_ctx) = seed_root(&d);
    let alice_id = create_character(&d, "alice", false).await;
    let mut binding = worker_binding();
    binding.grant(Capability::Editor);
    let alice_ctx = register_bound_context(&d, "alice-ctx", alice_id, Some(root_ctx), &binding);
    let requester = caller_as(alice_id, Some(alice_ctx));
    // The performer plays its own context, from which it spends its own loadout.
    let performer_id = create_character(&d, "alice-performer", false).await;
    let performer_ctx = register_bound_context(&d, "performer-ctx", performer_id, Some(root_ctx), &binding);
    let performer = caller_as(alice_id, Some(performer_ctx)).with_actor(performer_id, None);
    let outsider = PrincipalId::new();
    let stranger = KjCaller::new(crate::invocation::Invocation::new(outsider, Some(alice_ctx), SessionId::new()));

    assert!(d.dispatch(&[s("board"), s("create"), s("notes")], &requester).await.is_ok());
    assert!(d.dispatch(&[s("board"), s("post"), s("alice/notes"), s("--title"), s("Guide"), s("first")], &requester).await.is_ok());
    let opened = d
        .dispatch(&[s("board"), s("reply"), s("alice/notes/guide"), s("--vi")], &performer)
        .await;
    let KjResult::Ok { data: Some(open_data), .. } = &opened else { panic!("expected a session, got {opened:?}") };
    let sid = open_data["session"].as_u64().expect("session id");
    assert!(d.dispatch(&[s("board"), s("lock"), s("alice/notes/guide")], &requester).await.is_ok());
    let mut open_flow = d.kernel().editor_flows().subscribe("editor.open_requested");
    let refused = d
        .dispatch(&[s("vi"), s("keys"), sid.to_string(), s("iprecious draft<Esc>:wq<CR>")], &performer)
        .await;
    // Keeping the draft pops it for its requester, and no one else.
    let mut popped = Vec::new();
    while let Ok(Some(msg)) = tokio::time::timeout(std::time::Duration::from_millis(100), open_flow.recv()).await {
        if let crate::flows::EditorFlow::OpenRequested { principal, .. } = msg.payload {
            popped.push(principal);
        }
    }
    assert_eq!(popped, vec![alice_id], "the kept draft is signalled to its requester only");
    let message = refused.message().to_string();
    let (_, tail) = message
        .split_once("kept open as vi session ")
        .unwrap_or_else(|| panic!("the error must name the kept draft: {message}"));
    let new_sid: u64 = tail.chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap();

    let no = d.dispatch(&[s("vi"), s("keys"), new_sid.to_string(), s("iS<Esc>")], &stranger).await;
    assert!(matches!(no, KjResult::Err(_)), "a third party is refused: {no:?}");
    for who in [&performer, &requester] {
        let ok = d.dispatch(&[s("vi"), s("keys"), new_sid.to_string(), s("iA<Esc>")], who).await;
        assert!(matches!(ok, KjResult::Ok { .. }), "requester and performer type: {ok:?}");
    }
}
