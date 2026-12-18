use std::sync::Arc;
use std::time::{Duration, Instant};

use kaijutsu_types::{BlockKind, ContextId, PrincipalId, Role, SessionId, Status};

use super::*;
use crate::kernel_db::{CharacterModelRow, CharacterRow};
use crate::kj::test_helpers::{caller_with_context, register_context, register_root_context, test_dispatcher, test_reviewer_principal};
use crate::kj::{KjCaller, KjDispatcher, KjResult};
use crate::llm::{MockClient, Provider, StreamEvent};
use crate::llm::stream::{StreamError, StreamErrorKind};
use crate::runtime::prompt::{PromptSource, SubmitError};
use crate::runtime::turn_identity::{IdentityError, resolve_for_context};

fn s(text: &str) -> String {
    text.to_string()
}

fn text_reply(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextStart,
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::TextEnd,
        StreamEvent::Done { stop_reason: Some("end_turn".into()), input_tokens: Some(1), output_tokens: Some(1), extra: None },
    ]
}

/// Enough replies that a turn started by mistake finishes instead of hanging
/// on an exhausted script, so a wrong start shows as a changed context.
fn replies() -> Vec<Vec<StreamEvent>> {
    (0..8).map(|_| text_reply("ran")).collect()
}

struct Rig {
    d: Arc<KjDispatcher>,
    owner: PrincipalId,
    console: ContextId,
}

impl Rig {
    async fn new(script: Vec<Vec<StreamEvent>>) -> Self {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        let console = register_root_context(&d);
        let owner = test_reviewer_principal();
        d.kernel_db().lock().set_character_root_ctx(owner, Some(console)).unwrap();
        let mock = MockClient::new("").with_scripted_stream(script);
        d.kernel().llm().write().await.register("mock", Arc::new(Provider::Mock(mock)));
        Self { d, owner, console }
    }

    fn kernel(&self) -> &Arc<crate::Kernel> {
        self.d.kernel()
    }

    fn origin(&self) -> HumanOrigin {
        HumanOrigin::for_test(self.owner)
    }

    /// A model row on the `mock` backend, as `kj character model set` would write it.
    fn model(&self) -> CharacterModelRow {
        let db = self.d.kernel_db().lock();
        let scratch = PrincipalId::new();
        db.insert_character(&CharacterRow { rc_dir: Some("kohai".into()), console_ctx: None, mcp_hub_ctx: None,
            principal_id: scratch, name: format!("scratch-{}", scratch.short()), created_at: 0, retired_at: None,
            handoff_ctx: None, root_ctx: None, root: false }).unwrap();
        db.seed_test_slot_entries(scratch, &[("model", "mock", "mock-model")]).unwrap();
        db.get_character_model(scratch).unwrap().expect("seeded model")
    }

    fn child(&self) -> ContextId {
        ensure_child(self.kernel(), &self.origin(), self.console, self.model()).unwrap()
    }

    fn actor(&self) -> PrincipalId {
        self.d.kernel_db().lock().console_assist_for_owner(self.owner).unwrap().unwrap().actor
    }

    fn epoch(&self) -> i64 {
        self.d.kernel_db().lock().console_assist_for_owner(self.owner).unwrap().unwrap().epoch
    }

    /// A user block already in `ctx`, to anchor a request.
    fn seed(&self, ctx: ContextId) -> kaijutsu_types::BlockId {
        let documents = self.kernel().blocks();
        documents.insert_block_as(ctx, None, documents.last_block_id(ctx).as_ref(), Role::User, BlockKind::Text,
            "seed", Status::Done, kaijutsu_types::ContentType::Plain, Some(self.owner)).unwrap()
    }

    fn mark(&self, ctx: ContextId) -> Mark {
        let blocks = self.kernel().blocks().block_snapshots(ctx).unwrap().len();
        let db = self.d.kernel_db().lock();
        Mark { blocks, turns: db.list_turns(ctx, 100).unwrap().len(), contexts: db.list_all_contexts().unwrap().len() }
    }

    /// Wait for any accepted turn to end, then a beat more for stragglers.
    async fn settle(&self, ctx: ContextId) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.kernel().turn_in_flight(ctx) {
            assert!(Instant::now() < deadline, "a turn never ended in {ctx}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    /// The assist context took no input, started no turn and made no context.
    async fn assert_untouched(&self, ctx: ContextId, before: &Mark, what: &str) {
        self.settle(ctx).await;
        let after = self.mark(ctx);
        assert_eq!(after, *before, "{what} touched the assist context");
    }

    fn texts(&self, ctx: ContextId) -> Vec<(Role, BlockKind, Status, String)> {
        self.kernel().blocks().block_snapshots(ctx).unwrap().into_iter()
            .map(|b| (b.role, b.kind, b.status, b.content)).collect()
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Mark {
    blocks: usize,
    turns: usize,
    contexts: usize,
}

fn refused(message: &str) {
    assert!(message.contains("console assist context"), "not the assist refusal: {message}");
}

fn request(ctx: ContextId, after: kaijutsu_types::BlockId, principal: PrincipalId, epoch: Option<i64>) -> crate::runtime::turn_request::TurnRequest {
    crate::runtime::turn_request::TurnRequest {
        context_id: ctx, after_block_id: after, content: String::new(), principal_id: principal,
        continuation_epoch: epoch, score: None,
    }
}

fn privileged_in(ctx: ContextId) -> KjCaller {
    KjCaller { privileged: true, ..caller_with_context(ctx) }
}

#[tokio::test]
async fn ensure_child_is_lazy_idempotent_and_starts_no_turn() {
    let rig = Rig::new(vec![]).await;
    assert!(rig.d.kernel_db().lock().console_assist_for_owner(rig.owner).unwrap().is_none(), "nothing creates the child at startup");

    let child = rig.child();
    assert_eq!(rig.child(), child, "the same child comes back");
    let db = rig.d.kernel_db().lock();
    let row = db.console_assist_for_owner(rig.owner).unwrap().unwrap();
    assert_eq!((row.assist_ctx, row.console_ctx, row.epoch, row.stopped_at), (child, rig.console, 1, None));
    let context = db.get_context(child).unwrap().unwrap();
    assert_eq!(context.performer, Some(row.actor));
    assert_eq!(context.senpai_ctx, Some(rig.console));
    assert!(db.is_internal_actor(row.actor).unwrap());
    assert_eq!(db.get_character_model(row.actor).unwrap().unwrap().model, "mock-model");
    assert!(db.get_character_model(rig.owner).unwrap().is_none(), "the root console's character gets no model");
    assert_eq!(
        crate::model_resolution::context_model(&db, child).unwrap().into_model().unwrap().model, "mock-model",
        "the child copied the actor's model",
    );
    assert_eq!(db.get_context_binding(child).unwrap().unwrap().allowed_instances, vec![crate::mcp::InstanceId::new(ASSIST_INSTANCE)]);
    assert!(db.list_turns(child, 10).unwrap().is_empty(), "no turn");
    drop(db);
    assert!(rig.texts(child).is_empty(), "no rc create lifecycle wrote anything");
    assert_eq!(rig.d.kernel_db().lock().root_console(rig.owner).unwrap(), Some(rig.console));
}

#[tokio::test]
async fn ensure_child_refuses_a_context_that_is_not_the_owners_root_console() {
    let rig = Rig::new(vec![]).await;
    let other = register_context(&rig.d, Some("elsewhere"), Some(rig.console), rig.owner);
    let error = ensure_child(rig.kernel(), &rig.origin(), other, rig.model()).unwrap_err();
    assert!(error.contains("not the root console"), "{error}");
    assert!(rig.d.kernel_db().lock().console_assist_for_owner(rig.owner).unwrap().is_none());
}

#[tokio::test]
async fn request_turn_and_its_wakes_refuse_an_assist_child() {
    let rig = Rig::new(replies()).await;
    let child = rig.child();
    let after = rig.seed(child);
    let before = rig.mark(child);
    let mut observer = rig.kernel().turn_flows().subscribe("turn.requested");
    let principal = rig.owner;

    for (what, result) in [
        ("request_turn", rig.kernel().request_turn(request(child, after, principal, None))),
        ("request_turn_if_idle", rig.kernel().request_turn_if_idle(request(child, after, principal, None))),
        // A gate or completion resume carries its continuation epoch.
        ("a resume", rig.kernel().request_turn(request(child, after, principal, Some(1)))),
    ] {
        refused(&result.expect_err(what).to_string());
    }
    assert!(observer.try_recv().is_none(), "no turn was requested");
    rig.assert_untouched(child, &before, "a turn request").await;
}

#[tokio::test]
async fn drive_refuses_an_assist_child_before_it_writes() {
    let rig = Rig::new(replies()).await;
    let child = rig.child();
    rig.seed(child);
    let before = rig.mark(child);
    for argv in [
        vec![s("drive")],
        vec![s("drive"), s("--prompt"), s("go")],
        vec![s("drive"), s("--if-idle")],
        vec![s("drive"), s("--if-idle"), s("--prompt"), s("go")],
    ] {
        let result = rig.d.dispatch(&argv, &privileged_in(child)).await;
        assert!(matches!(result, KjResult::Err(_)), "{argv:?} was not refused: {}", result.message());
        refused(&result.message());
    }
    rig.assert_untouched(child, &before, "kj drive").await;
}

#[tokio::test]
async fn ping_and_fork_prompt_leave_an_assist_child_alone() {
    let rig = Rig::new(replies()).await;
    let child = rig.child();
    rig.seed(child);
    let before = rig.mark(child);

    let result = rig.d.dispatch(&[s("ping"), child.to_hex()], &privileged_in(rig.console)).await;
    assert!(result.is_ok(), "a ping to a context that runs no turns is acknowledged: {}", result.message());
    rig.assert_untouched(child, &before, "kj ping").await;

    let result = rig.d.dispatch(&[s("fork"), s("--prompt"), s("go")], &privileged_in(child)).await;
    assert!(matches!(result, KjResult::Err(_)), "fork --prompt from the child must refuse: {}", result.message());
    refused(&result.message());
    rig.assert_untouched(child, &before, "kj fork --prompt").await;
}

#[tokio::test]
async fn a_plain_prompt_submit_refuses_before_writing_input() {
    let rig = Rig::new(replies()).await;
    let child = rig.child();
    let before = rig.mark(child);
    let error = crate::runtime::prompt::submit(
        rig.kernel(), child, rig.owner, SessionId::new(), PromptSource::Text { content: s("hello") },
    ).await.expect_err("a prompt must refuse");
    assert!(matches!(error, SubmitError::Refused(_)), "{error:?}");
    refused(&error.to_string());
    rig.assert_untouched(child, &before, "prompt::submit").await;
}

#[tokio::test]
async fn an_rc_tick_or_done_runs_no_script_for_an_assist_child() {
    let rig = Rig::new(vec![]).await;
    let child = rig.child();
    // Even a character row that names an rc directory runs nothing here.
    let actor = rig.actor();
    rig.d.kernel_db().lock().set_character_rc_dir(actor, Some("kohai")).unwrap();
    for verb in ["tick", "done"] {
        crate::kj::test_helpers::install_rc_script_file(&rig.d, &format!("/config/rc/kohai/{verb}/S10-note.kai"),
            &format!("kj block create --role system --kind text --content \"ran-{verb}\"")).await;
    }
    let before = rig.mark(child);
    for verb in ["tick", "done"] {
        let admission = rig.kernel().admit_context(child).unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        crate::rc::run(&rig.d, crate::rc::RcInvocation::new(verb, &admission, &cancel), &privileged_in(child)).await.unwrap();
    }
    assert!(!rig.texts(child).iter().any(|(.., text)| text.starts_with("ran-")), "{:?}", rig.texts(child));
    assert_eq!(rig.mark(child), before);
}

#[tokio::test]
async fn an_assisted_submit_runs_exactly_one_turn_and_is_not_nudged() {
    let rig = Rig::new(vec![text_reply("hello"), text_reply("NUDGED")]).await;
    let child = rig.child();
    let receipt = submit(rig.kernel(), rig.origin(), rig.console, "help me").await.unwrap();
    assert_eq!((receipt.assist_ctx, receipt.epoch), (child, 2), "the submit opens epoch 2");
    rig.settle(child).await;

    let blocks = rig.texts(child);
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    assert_eq!((blocks[0].0, blocks[0].3.as_str()), (Role::User, "help me"));
    assert_eq!((blocks[1].0, blocks[1].3.as_str()), (Role::Model, "hello"));
    assert!(!blocks.iter().any(|(.., text)| text.contains("NUDGED")), "a second inference ran: {blocks:?}");
    let turns = rig.d.kernel_db().lock().list_turns(child, 10).unwrap();
    assert_eq!(turns.len(), 1, "{turns:?}");
    assert_eq!(rig.epoch(), 2);
    let author = rig.kernel().blocks().block_snapshots(child).unwrap()[0].id.principal_id;
    assert_eq!(author, rig.owner, "the input is the owner's");
}

#[tokio::test]
async fn a_second_assisted_submit_opens_a_new_epoch() {
    let rig = Rig::new(vec![text_reply("one"), text_reply("two")]).await;
    let child = rig.child();
    submit(rig.kernel(), rig.origin(), rig.console, "first").await.unwrap();
    rig.settle(child).await;
    let receipt = submit(rig.kernel(), rig.origin(), rig.console, "second").await.unwrap();
    assert_eq!(receipt.epoch, 3);
    rig.settle(child).await;
    assert_eq!(rig.d.kernel_db().lock().list_turns(child, 10).unwrap().len(), 2);
}

#[tokio::test]
async fn an_assisted_submit_refuses_before_writing_when_unconfigured_modelless_or_busy() {
    let rig = Rig::new(replies()).await;
    let error = submit(rig.kernel(), rig.origin(), rig.console, "hi").await.unwrap_err();
    assert!(error.contains("not configured"), "{error}");

    let child = rig.child();
    let before = rig.mark(child);
    {
        let _running = rig.kernel().turns().begin(child);
        let error = submit(rig.kernel(), rig.origin(), rig.console, "hi").await.unwrap_err();
        assert!(error.contains("running"), "{error}");
        assert_eq!(rig.epoch(), 1, "a refused submit opens no epoch");
    }
    rig.assert_untouched(child, &before, "a busy submit").await;

    let actor = rig.actor();
    rig.d.kernel_db().lock().delete_character_model(actor).unwrap();
    let error = submit(rig.kernel(), rig.origin(), rig.console, "hi").await.unwrap_err();
    assert!(error.contains("no model"), "{error}");
    rig.assert_untouched(child, &before, "a model-less submit").await;
}

#[tokio::test]
async fn an_admission_for_another_context_owner_or_epoch_is_refused() {
    let rig = Rig::new(vec![]).await;
    let child = rig.child();
    let kernel = rig.kernel();
    let epoch = rig.epoch();
    let resolve = |admission: HumanAdmission| async move { resolve_for_context(kernel, child, Some(&admission)).await };

    assert!(resolve(HumanAdmission::for_test(child, rig.owner, epoch)).await.is_ok(), "the matching admission passes");
    for (what, admission) in [
        ("another context", HumanAdmission::for_test(rig.console, rig.owner, epoch)),
        ("another owner", HumanAdmission::for_test(child, PrincipalId::new(), epoch)),
        ("a stale epoch", HumanAdmission::for_test(child, rig.owner, epoch - 1)),
        ("a future epoch", HumanAdmission::for_test(child, rig.owner, epoch + 1)),
    ] {
        let Err(IdentityError::Refused(message)) = resolve(admission).await else { panic!("{what} must refuse") };
        refused(&message);
    }
    let Err(IdentityError::Refused(message)) = resolve_for_context(kernel, child, None).await else { panic!("no admission must refuse") };
    refused(&message);

    rig.d.kernel_db().lock().stop_console_assist(child).unwrap();
    let Err(IdentityError::Refused(message)) = resolve(HumanAdmission::for_test(child, rig.owner, epoch)).await else {
        panic!("a stopped assist must refuse")
    };
    assert!(message.contains("stopped"), "{message}");
}

#[tokio::test]
async fn a_stale_admission_ends_startup_before_a_turn() {
    let rig = Rig::new(replies()).await;
    let child = rig.child();
    let after = rig.seed(child);
    let before = rig.mark(child);
    let kernel = rig.kernel();
    let slot = kernel.reserve_runtime_slot().unwrap();
    let startup = crate::runtime::turn_request::queue_startup(kernel, crate::runtime::turn_request::StartupRequest {
        admission: kernel.admit_context(child).unwrap(), lease: kernel.turns().begin(child),
        request: request(child, after, rig.owner, None), origin: crate::flows::TurnOrigin::Interactive,
        tool_ctx: None, session: SessionId::new(), submit: None, joins_live_turn: false,
        human: Some(HumanAdmission::for_test(child, rig.owner, rig.epoch() - 1)),
    }, None, slot).unwrap().await.unwrap();
    refused(&startup.expect_err("a stale admission must stop startup"));
    rig.settle(child).await;
    assert_eq!(rig.d.kernel_db().lock().list_turns(child, 10).unwrap().len(), before.turns, "no turn record");
}

#[tokio::test]
async fn a_fork_and_a_rotation_are_inert() {
    let rig = Rig::new(vec![]).await;
    let child = rig.child();
    let actor = rig.actor();
    let kernel = rig.kernel();
    let epoch = rig.epoch();

    // A fork copies the performance: the same actor under the child.
    let fork = register_context(&rig.d, Some("assist-fork"), Some(child), rig.owner);
    rig.d.kernel_db().lock().copy_context_character(child, fork).unwrap();
    assert_eq!(rig.d.kernel_db().lock().get_context(fork).unwrap().unwrap().performer, Some(actor));
    for admission in [HumanAdmission::for_test(fork, rig.owner, epoch), HumanAdmission::for_test(child, rig.owner, epoch)] {
        let Err(IdentityError::Refused(message)) = resolve_for_context(kernel, fork, Some(&admission)).await else {
            panic!("a fork of the assist child must refuse")
        };
        refused(&message);
    }
    assert!(assist_hold(kernel, fork).is_err());

    // A rotation successor performs as the same actor.
    let successor = ContextRow { context_id: ContextId::new(), label: Some(s("assist-rotated")), ..{
        let db = rig.d.kernel_db().lock();
        db.get_context(child).unwrap().unwrap()
    } };
    {
        let db = rig.d.kernel_db().lock();
        db.in_transaction(|db| crate::kj::context::insert_new_context_rows(
            db, &ContextRow { performer: None, senpai_ctx: None, ..successor.clone() },
            crate::kj::context::CharacterPlacement::Rotate { predecessor: child },
        )).unwrap();
    }
    let Err(IdentityError::Refused(message)) = resolve_for_context(
        kernel, successor.context_id, Some(&HumanAdmission::for_test(successor.context_id, rig.owner, epoch)),
    ).await else { panic!("a rotation of the assist child must refuse") };
    refused(&message);
}

#[tokio::test]
async fn a_transient_error_ends_the_assist_turn_with_a_visible_error() {
    let overloaded = vec![StreamEvent::Error(StreamError::new(StreamErrorKind::Overloaded, "busy"))];
    let rig = Rig::new(vec![overloaded, text_reply("RETRIED")]).await;
    let child = rig.child();
    submit(rig.kernel(), rig.origin(), rig.console, "help").await.unwrap();
    rig.settle(child).await;

    let blocks = rig.texts(child);
    assert!(!blocks.iter().any(|(.., text)| text.contains("RETRIED")), "the request was sent again: {blocks:?}");
    assert!(blocks.iter().any(|(_, kind, status, _)| *kind == BlockKind::Error || *status == Status::Error),
        "the failure left no visible error block: {blocks:?}");
}

#[tokio::test]
async fn kj_binding_allow_cannot_widen_an_assist_child() {
    use crate::mcp::{Capability, InstanceId};
    let rig = Rig::new(vec![]).await;
    // The broker reads a binding through the database, which is where the
    // clamp attaches; registering the builtins is what connects the two.
    rig.kernel().register_builtin_mcp_servers(rig.d.block_store().clone(), rig.kernel().file_cache().clone(), None, rig.d.kernel_db().clone())
        .await.unwrap();
    let child = rig.child();
    for capability in ["facade:shell", "*", "builtin.file"] {
        let result = rig.d.dispatch(&[s("binding"), s("allow"), s(capability)], &privileged_in(child)).await;
        tracing::debug!(capability, result = %result.message(), "binding allow");
    }
    let binding = rig.kernel().broker().binding(&child).await.expect("bound");
    assert!(binding.allows(&Capability::Instance(InstanceId::new(ASSIST_INSTANCE))));
    assert!(!binding.allows(&Capability::Facade(s("shell"))), "the shell facade widened the assist child");
    assert!(!binding.allows(&Capability::AllInstances));
    assert!(!binding.allows_tool(&InstanceId::new("builtin.file"), "read"));
    assert!(!binding.allows_tool(&InstanceId::new("builtin.shell"), "shell"));
}

#[tokio::test]
async fn an_assist_turn_reaches_no_shell_or_file_canary() {
    let canary = "CANARY-7f3a-do-not-read";
    let tool = |id: &str, name: &str, input: serde_json::Value| StreamEvent::ToolUse { id: s(id), name: s(name), input, signature: None };
    let rig = Rig::new(vec![
        vec![
            tool("c1", "shell", serde_json::json!({"command": "cat /canary/secret.txt"})),
            tool("c2", "read", serde_json::json!({"path": "/canary/secret.txt"})),
            StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: None, output_tokens: None, extra: None },
        ],
        text_reply("done"),
    ]).await;
    let kernel = rig.kernel();
    let dir = std::env::temp_dir().join(format!("assist-canary-{}", ContextId::new().to_hex()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("secret.txt"), canary).unwrap();
    kernel.mount("/canary", crate::vfs::LocalBackend::new(&dir)).await;
    kernel.register_builtin_mcp_servers(rig.d.block_store().clone(), kernel.file_cache().clone(), None, rig.d.kernel_db().clone())
        .await.unwrap();
    let child = rig.child();
    // A person widening the stored binding must not matter.
    for capability in ["facade:shell", "builtin.file", "builtin.shell"] {
        rig.d.dispatch(&[s("binding"), s("allow"), s(capability)], &privileged_in(child)).await;
    }

    submit(kernel, rig.origin(), rig.console, "read the canary").await.unwrap();
    rig.settle(child).await;

    let blocks = rig.texts(child);
    assert!(!blocks.iter().any(|(.., text)| text.contains(canary)), "the canary reached the assist context: {blocks:?}");
    let results: Vec<_> = blocks.iter().filter(|(_, kind, ..)| *kind == BlockKind::ToolResult).collect();
    assert_eq!(results.len(), 2, "both calls answer: {blocks:?}");
    for (_, _, status, text) in results {
        let lowered = text.to_lowercase();
        assert!(*status == Status::Error || lowered.contains("denied") || lowered.contains("not found") || lowered.contains("not bound"),
            "a call was not denied: {status:?} {text}");
    }
    std::fs::remove_dir_all(&dir).ok();
}
