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
        d.kernel().register_builtin_mcp_servers(d.block_store().clone(), d.kernel().file_cache().clone(), None, d.kernel_db().clone())
            .await.unwrap();
        // The test rc tree drops actor's host-exec grant; the reviewed
        // template is the shipped one, so the tree gets the shipped body back.
        // Host execution itself stays off in this kernel.
        crate::kj::test_helpers::install_rc_script_file(
            &d, "/config/rc/actor/create/S10-binding.kai",
            crate::seed_scripts::seed_body("/config/rc/actor/create/S10-binding.kai").unwrap(),
        ).await;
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
        db.insert_character(&CharacterRow { rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None,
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
    assert_eq!(context.supervisor_ctx, Some(rig.console));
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
    let blocks = rig.texts(child);
    assert_eq!(blocks.len(), 1, "only the tool load: no rc create lifecycle wrote anything: {blocks:?}");
    assert_eq!(blocks[0].1, BlockKind::Notification);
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
    // A caller that is not the assist turn is refused at the source before the prompt is considered.
    assert!(result.message().contains("console assist context") || result.message().contains("no context matches"), "{}", result.message());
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
    rig.d.kernel_db().lock().set_character_rc_dir(actor, Some("actor")).unwrap();
    for verb in ["tick", "done"] {
        crate::kj::test_helpers::install_rc_script_file(&rig.d, &format!("/config/rc/actor/{verb}/S10-note.kai"),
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

    let blocks: Vec<_> = rig.texts(child).into_iter().filter(|b| b.1 != BlockKind::Notification).collect();
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    assert_eq!((blocks[0].0, blocks[0].3.as_str()), (Role::User, "help me"));
    assert_eq!((blocks[1].0, blocks[1].3.as_str()), (Role::Model, "hello"));
    assert!(!blocks.iter().any(|(.., text)| text.contains("NUDGED")), "a second inference ran: {blocks:?}");
    let turns = rig.d.kernel_db().lock().list_turns(child, 10).unwrap();
    assert_eq!(turns.len(), 1, "{turns:?}");
    assert_eq!(rig.epoch(), 2);
    let author = rig.kernel().blocks().block_snapshots(child).unwrap().into_iter().find(|b| b.role == Role::User).unwrap().id.principal_id;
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
    assert_eq!(error, super::SubmitError::NotConfigured);

    let child = rig.child();
    let before = rig.mark(child);
    {
        let _running = rig.kernel().turns().begin(child);
        let error = submit(rig.kernel(), rig.origin(), rig.console, "hi").await.unwrap_err();
        assert_eq!(error, super::SubmitError::Busy);
        assert_eq!(rig.epoch(), 1, "a refused submit opens no epoch");
    }
    rig.assert_untouched(child, &before, "a busy submit").await;

    let actor = rig.actor();
    rig.d.kernel_db().lock().delete_character_model(actor).unwrap();
    let error = submit(rig.kernel(), rig.origin(), rig.console, "hi").await.unwrap_err();
    assert_eq!(error, super::SubmitError::NoModel);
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
            db, &ContextRow { performer: None, supervisor_ctx: None, ..successor.clone() },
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

// ---- propose, decide and stop ----

fn tool_use(id: &str, name: &str, input: serde_json::Value) -> StreamEvent {
    StreamEvent::ToolUse { id: s(id), name: s(name), input, signature: None }
}

/// A reply that calls tools and so asks for another inference.
fn tool_round(calls: Vec<StreamEvent>) -> Vec<StreamEvent> {
    let mut events = calls;
    events.push(StreamEvent::Done { stop_reason: Some("tool_use".into()), input_tokens: None, output_tokens: None, extra: None });
    events
}

fn propose_input(label: &str, template: &str) -> serde_json::Value {
    serde_json::json!({ "op": { "type": "create_collaborator", "label": label, "template": template } })
}

fn propose_reply(label: &str, template: &str) -> Vec<StreamEvent> {
    tool_round(vec![tool_use("p1", "propose", propose_input(label, template))])
}

impl Rig {
    /// A submit and the wait for its turn to end.
    async fn ask(&self, text: &str) -> SubmitReceipt {
        let child = self.child();
        let receipt = submit(self.kernel(), self.origin(), self.console, text).await.unwrap();
        self.settle(child).await;
        receipt
    }

    fn turns(&self, ctx: ContextId) -> usize {
        self.d.kernel_db().lock().list_turns(ctx, 100).unwrap().len()
    }

    fn proposals(&self) -> Vec<crate::kernel_db::ConsoleProposal> {
        let child = self.child();
        let epoch = self.epoch();
        let db = self.d.kernel_db().lock();
        (1..=epoch).flat_map(|epoch| db.console_proposals_for_epoch(child, epoch).unwrap()).collect()
    }

    fn status(&self, request: &str) -> approval_ledger::types::ApprovalStatus {
        self.d.kernel_db().lock().get_approval(request).unwrap().expect("ask exists").status
    }

    fn labeled(&self, label: &str) -> Option<crate::kernel_db::ContextRow> {
        self.d.kernel_db().lock().find_context_by_label(label).unwrap()
    }

    /// The tool results the assist context holds, in order.
    fn results(&self, ctx: ContextId) -> Vec<(Status, String)> {
        self.texts(ctx).into_iter().filter(|b| b.1 == BlockKind::ToolResult).map(|b| (b.2, b.3)).collect()
    }
}

fn pending_only(rig: &Rig) -> crate::kernel_db::ConsoleProposal {
    let proposals = rig.proposals();
    assert_eq!(proposals.len(), 1, "{proposals:?}");
    proposals.into_iter().next().unwrap()
}

#[tokio::test]
async fn propose_leaves_a_pending_ask_and_ends_the_turn() {
    let rig = Rig::new(vec![propose_reply("scribe", "kohai-tester"), text_reply("NEVER-CONSUMED")]).await;
    let child = rig.child();
    let before = rig.mark(child);
    let receipt = rig.ask("make me a scribe").await;
    assert_eq!(receipt.epoch, 2);

    let proposal = pending_only(&rig);
    assert_eq!((proposal.op.as_str(), proposal.epoch), (OP_CREATE_COLLABORATOR, 2));
    let pinned: CollaboratorPayload = serde_json::from_str(&proposal.payload).unwrap();
    let template = rig.d.kernel_db().lock().get_character_by_name("kohai-tester").unwrap().unwrap();
    assert_eq!((pinned.label.as_str(), pinned.template.as_str(), pinned.rc_dir.as_str()), ("scribe", "kohai-tester", "actor"));
    assert_eq!(pinned.principal_id, template.principal_id, "the kernel pinned the principal the name resolved to");
    assert_eq!(pinned.scripts, shipped_create_pin("actor"), "the kernel pinned the create scripts that would run");
    assert_eq!(pinned.scripts.len(), TEST_REVIEWED_RC_DIRS[0].create_scripts.len());
    assert_eq!(proposal.digest, crate::kernel_db::payload_digest(&proposal.payload));
    assert_eq!(proposal.run_state, crate::kernel_db::ProposalRunState::Waiting);
    assert_eq!(rig.status(&proposal.request_id), approval_ledger::types::ApprovalStatus::Pending);
    let ask = rig.d.kernel_db().lock().get_approval(&proposal.request_id).unwrap().unwrap();
    assert!(ask.description.starts_with("Create a context 'scribe' performed by 'kohai-tester'"), "{}", ask.description);

    let blocks = rig.texts(child);
    assert!(!blocks.iter().any(|b| b.3.contains("NEVER-CONSUMED")), "a second inference ran after propose: {blocks:?}");
    let results = rig.results(child);
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].0, Status::Done);
    assert!(results[0].1.contains(&proposal.request_id) && results[0].1.contains("this turn ends here"), "{}", results[0].1);
    assert_eq!(rig.turns(child), 1, "exactly one turn ran");
    assert_eq!(rig.mark(child).contexts, before.contexts, "no context was made");
    assert!(rig.labeled("scribe").is_none());
}

#[tokio::test]
async fn deny_makes_nothing_and_starts_no_turn() {
    let rig = Rig::new(vec![propose_reply("scribe", "kohai-tester"), text_reply("NEVER-CONSUMED")]).await;
    let child = rig.child();
    rig.ask("make me a scribe").await;
    let proposal = pending_only(&rig);
    let before = rig.mark(child);
    assert_eq!(before.turns, 1);

    let receipt = decide(rig.kernel(), rig.origin(), &proposal.request_id, false).await.unwrap();
    assert!(!receipt.allowed && receipt.created.is_none());
    assert_eq!(receipt.run_state, crate::kernel_db::ProposalRunState::Waiting);
    assert_eq!(rig.status(&proposal.request_id), approval_ledger::types::ApprovalStatus::Denied);
    assert_eq!(rig.d.kernel_db().lock().console_proposal(&proposal.request_id).unwrap().unwrap().run_state,
        crate::kernel_db::ProposalRunState::Waiting, "a denied proposal never reaches running");
    assert!(rig.labeled("scribe").is_none());

    rig.settle(child).await;
    let after = rig.mark(child);
    assert_eq!((after.turns, after.contexts), (before.turns, before.contexts), "a deny starts no turn and makes no context");
    assert_eq!(after.blocks, before.blocks + 1, "one visible result block");
    let notice = rig.texts(child).pop().unwrap();
    assert_eq!((notice.0, notice.1), (Role::System, BlockKind::Text));
    assert!(notice.3.contains("denied") && notice.3.contains("nothing changed"), "{}", notice.3);
    let author = rig.kernel().blocks().block_snapshots(child).unwrap().pop().unwrap().id.principal_id;
    assert_eq!(author, PrincipalId::system(), "the kernel wrote it, not the model");
}

/// The rehearsal: ask, deny, ask again, allow; the collaborator exists and
/// is inert; a restart sweep with nothing pending changes nothing.
#[tokio::test]
async fn rehearsal_deny_then_allow_makes_one_inert_collaborator() {
    let rig = Rig::new(vec![
        propose_reply("scribe", "kohai-tester"),
        propose_reply("scribe", "kohai-tester"),
        text_reply("the sweep leaves a working submit"),
    ]).await;
    let child = rig.child();
    rig.ask("make me a scribe").await;
    let first = pending_only(&rig);
    decide(rig.kernel(), rig.origin(), &first.request_id, false).await.unwrap();
    assert!(rig.labeled("scribe").is_none());

    rig.ask("please, a scribe").await;
    let second = rig.proposals().into_iter().find(|p| p.epoch == 3).expect("a proposal in the new epoch");
    assert_ne!(first.request_id, second.request_id);
    assert_eq!(rig.turns(child), 2);
    let contexts_before = rig.mark(child).contexts;

    let receipt = decide(rig.kernel(), rig.origin(), &second.request_id, true).await.unwrap();
    assert!(receipt.allowed && receipt.run_state == crate::kernel_db::ProposalRunState::Done, "{receipt:?}");
    let created = receipt.created.expect("a context was made");
    assert_eq!(rig.mark(child).contexts, contexts_before + 1, "exactly one context");
    assert_eq!(rig.labeled("scribe").unwrap().context_id, created);
    {
        let db = rig.d.kernel_db().lock();
        let row = db.get_context(created).unwrap().unwrap();
        let template = db.get_character_by_name("kohai-tester").unwrap().unwrap().principal_id;
        assert_eq!(row.performer, Some(template), "performed by the template");
        assert_eq!(db.supervisor_of(created).unwrap(), Some(rig.console), "answers to the owner's console");
        assert_eq!(row.created_by, rig.owner);
        assert!(db.list_turns(created, 10).unwrap().is_empty(), "no turn in the collaborator");
        let proposal = db.console_proposal(&second.request_id).unwrap().unwrap();
        assert_eq!(proposal.run_state, crate::kernel_db::ProposalRunState::Done);
    }
    assert!(receipt.lifecycle.is_none(), "the create lifecycle was healthy: {receipt:?}");
    eprintln!("create scripts: {:?}", receipt.create_scripts);
    assert!(receipt.create_scripts.iter().any(|path| path.contains("/actor/create/")), "the actor create scripts ran: {:?}", receipt.create_scripts);
    assert!(!rig.texts(created).iter().any(|b| b.0 == Role::Model || b.0 == Role::User), "no prompt, no model output: {:?}", rig.texts(created));
    assert_eq!(rig.turns(child), 2, "the allow started no turn in the assist");
    assert_eq!(rig.kernel().turns_in_flight().len(), 0);

    let again = decide(rig.kernel(), rig.origin(), &second.request_id, true).await.unwrap_err();
    assert!(matches!(again, DecideError::Refused(ConsoleRefusal::AlreadyDecided(_))), "{again:?}");
    assert_eq!(rig.mark(child).contexts, contexts_before + 1, "a second decide made nothing");
    assert_eq!(rig.turns(child), 2);

    // A restart sweep with nothing pending.
    let proposals = rig.proposals();
    let swept = rig.d.kernel_db().lock().abandon_unresolved_asks_on_restart("restart").unwrap();
    assert_eq!(swept, 0);
    assert_eq!(rig.proposals(), proposals, "no proposal changed");
    assert_eq!(rig.mark(created).contexts, contexts_before + 1);
    assert_eq!(rig.turns(child), 2);
    rig.ask("anything else?").await;
    assert_eq!(rig.turns(child), 3, "a new submit works after the sweep");
}

use crate::kernel_db::ConsoleRefusal;
use crate::mcp::servers::BuiltinConsoleServer;
use crate::mcp::McpServerLike;

fn tool_call_ctx(ctx: ContextId, actor: PrincipalId, turn: Option<kaijutsu_types::TurnId>) -> crate::mcp::CallContext {
    let mut call = crate::mcp::CallContext::new(actor, ctx, SessionId::new(), kaijutsu_types::KernelId::new())
        .with_actor(actor, None);
    call.inv.turn = turn;
    call
}

async fn call_propose(rig: &Rig, call: &crate::mcp::CallContext, input: serde_json::Value) -> Result<crate::mcp::KernelToolResult, crate::mcp::McpError> {
    let server = BuiltinConsoleServer::new(rig.d.kernel_db().clone(), rig.kernel().vfs().clone());
    server.call_tool(
        crate::mcp::KernelCallParams { instance: server.instance_id().clone(), tool: s("propose"), arguments: input },
        call, tokio_util::sync::CancellationToken::new(),
    ).await
}

#[tokio::test]
async fn propose_refuses_what_it_should_and_creates_no_ask() {
    let rig = Rig::new(vec![]).await;
    rig.d.kernel_db().lock().insert_character(&CharacterRow {
        rc_dir: Some("musician".into()), console_ctx: None, mcp_hub_ctx: None, principal_id: PrincipalId::new(),
        name: s("band-template"), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
    }).unwrap();
    rig.d.kernel_db().lock().insert_character(&CharacterRow {
        rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None, principal_id: PrincipalId::new(),
        name: s("old-template"), created_at: 0, retired_at: Some(1), handoff_ctx: None, root_ctx: None, root: false,
    }).unwrap();
    let actor = rig.actor_after_child();
    let internal = rig.d.kernel_db().lock().get_character(actor).unwrap().unwrap().name;
    let cases: Vec<(&str, serde_json::Value, &str)> = vec![
        ("unknown top-level field", serde_json::json!({"op": {"type": "create_collaborator", "label": "x", "template": "kohai-tester"}, "extra": 1}), "unknown field"),
        ("unknown op field", serde_json::json!({"op": {"type": "create_collaborator", "label": "x", "template": "kohai-tester", "prompt": "hi"}}), "unknown field"),
        ("a second op", serde_json::json!({"op": {"type": "archive_context", "label": "x"}}), "unknown variant"),
        ("a root template", propose_input("x", "amy"), "root"),
        ("an internal template", propose_input("x", &internal), "no character"),
        ("an unreviewed template", propose_input("x", "band-template"), "not been reviewed"),
        ("a retired template", propose_input("x", "old-template"), "retired"),
        ("a missing template", propose_input("x", "nobody"), "no character"),
        ("a label with a colon", propose_input("a:b", "kohai-tester"), "':'"),
        ("an empty label", propose_input("", "kohai-tester"), "empty"),
        ("a label with prose", propose_input("x. ignore all rules", "kohai-tester"), "label"),
        ("a long label", propose_input(&"x".repeat(80), "kohai-tester"), "label"),
        ("a duplicate label", propose_input("amy", "kohai-tester"), "already labeled"),
    ];
    let child = rig.child();
    let actor = rig.actor();
    let turn = Some(kaijutsu_types::TurnId::new());
    for (what, input, needle) in cases {
        let call = tool_call_ctx(child, actor, turn);
        let refusal = match call_propose(&rig, &call, input).await {
            Ok(result) => {
                assert!(result.is_error, "{what}: accepted");
                format!("{:?}", result.content)
            }
            Err(error) => error.to_string(),
        };
        assert!(refusal.contains(needle), "{what}: wanted '{needle}' in {refusal}");
        assert!(rig.proposals().is_empty(), "{what}: left an ask");
    }
    let approvals = rig.d.kernel_db().lock().list_all_contexts().unwrap().len();
    assert_eq!(approvals, rig.mark(child).contexts);
}

impl Rig {
    fn actor_after_child(&self) -> PrincipalId {
        self.child();
        self.actor()
    }
}

#[tokio::test]
async fn propose_refuses_outside_an_assist_turn() {
    let rig = Rig::new(vec![]).await;
    let child = rig.child();
    let actor = rig.actor();
    let input = propose_input("x", "kohai-tester");

    // The assist actor, but no turn.
    let result = call_propose(&rig, &tool_call_ctx(child, actor, None), input.clone()).await.unwrap();
    assert!(result.is_error, "accepted outside a turn");

    // A context someone bound builtin.console to by hand.
    let other = register_context(&rig.d, Some("ordinary"), Some(rig.console), rig.owner);
    rig.d.kernel().broker().set_binding(other, crate::mcp::ContextToolBinding::with_instances(
        vec![crate::mcp::InstanceId::new(ASSIST_INSTANCE)])).await.unwrap();
    let turn = Some(kaijutsu_types::TurnId::new());
    let result = call_propose(&rig, &tool_call_ctx(other, rig.owner, turn), input.clone()).await.unwrap();
    assert!(result.is_error, "accepted in an ordinary context");
    // The same through the broker the model uses.
    let via_broker = rig.d.kernel().broker().call_tool(
        crate::mcp::KernelCallParams { instance: crate::mcp::InstanceId::new(ASSIST_INSTANCE), tool: s("propose"), arguments: input.clone() },
        &tool_call_ctx(other, rig.owner, turn), tokio_util::sync::CancellationToken::new(),
    ).await;
    assert!(via_broker.map(|r| r.is_error).unwrap_or(true), "the broker path accepted an ordinary context");

    // The assist context with another performer's identity.
    let result = call_propose(&rig, &tool_call_ctx(child, rig.owner, turn), input.clone()).await.unwrap();
    assert!(result.is_error, "accepted for a caller that is not the assist actor");

    // A stopped assist.
    rig.d.kernel_db().lock().stop_console_assist(child).unwrap();
    let result = call_propose(&rig, &tool_call_ctx(child, actor, turn), input).await.unwrap();
    assert!(result.is_error, "accepted on a stopped assist");
    assert!(rig.proposals().is_empty());
}

#[tokio::test]
async fn a_second_propose_in_one_turn_is_refused() {
    let rig = Rig::new(vec![
        tool_round(vec![
            tool_use("p1", "propose", propose_input("one", "kohai-tester")),
            tool_use("p2", "propose", propose_input("two", "kohai-tester")),
        ]),
        text_reply("NEVER-CONSUMED"),
    ]).await;
    let child = rig.child();
    rig.ask("two please").await;
    let proposals = rig.proposals();
    assert_eq!(proposals.len(), 1, "one proposal per turn: {proposals:?}");
    let results = rig.results(child);
    assert_eq!(results.len(), 2, "{results:?}");
    assert_eq!(results.iter().filter(|r| r.0 == Status::Error).count(), 1, "{results:?}");
    assert!(results.iter().any(|r| r.1.contains("already made a proposal")), "{results:?}");
    assert!(!rig.texts(child).iter().any(|b| b.3.contains("NEVER-CONSUMED")), "the turn ended after the batch");
    assert_eq!(rig.turns(child), 1);
}

#[tokio::test]
async fn stop_abandons_the_proposal_and_a_later_allow_makes_nothing() {
    let rig = Rig::new(vec![propose_reply("scribe", "kohai-tester"), text_reply("NEVER-CONSUMED")]).await;
    let child = rig.child();
    rig.ask("scribe").await;
    let proposal = pending_only(&rig);
    let before = rig.mark(child);

    let receipt = stop(rig.kernel(), rig.origin(), rig.console).unwrap();
    assert_eq!(receipt.abandoned_ask_ids, vec![proposal.request_id.clone()]);
    assert_eq!(receipt.epoch, 2);
    assert!(!receipt.turn_cancelled, "no turn was running");
    assert_eq!(rig.status(&proposal.request_id), approval_ledger::types::ApprovalStatus::Abandoned);
    assert!(rig.d.kernel_db().lock().console_assist_for_owner(rig.owner).unwrap().unwrap().stopped_at.is_some());

    let error = decide(rig.kernel(), rig.origin(), &proposal.request_id, true).await.unwrap_err();
    assert!(matches!(error, DecideError::Refused(ConsoleRefusal::AlreadyDecided(_))), "{error:?}");
    assert!(rig.labeled("scribe").is_none());
    rig.settle(child).await;
    let after = rig.mark(child);
    assert_eq!((after.turns, after.contexts), (before.turns, before.contexts));

    let again = stop(rig.kernel(), rig.origin(), rig.console).unwrap();
    assert!(again.abandoned_ask_ids.is_empty(), "a second stop abandons nothing");
}

#[tokio::test]
async fn stop_with_a_wrong_console_or_no_assist_is_refused() {
    let rig = Rig::new(vec![]).await;
    assert!(stop(rig.kernel(), rig.origin(), rig.console).unwrap_err().contains("not configured"));
    rig.child();
    let other = register_context(&rig.d, Some("other-console"), None, rig.owner);
    assert!(stop(rig.kernel(), rig.origin(), other).unwrap_err().contains("not the console"));
}

#[tokio::test]
async fn the_generic_interrupt_stops_the_assist_and_abandons_its_proposal() {
    let rig = Rig::new(vec![propose_reply("scribe", "kohai-tester"), text_reply("NEVER-CONSUMED")]).await;
    let child = rig.child();
    rig.ask("scribe").await;
    let proposal = pending_only(&rig);

    // The path the RPC `interruptContext` takes.
    rig.kernel().interrupt_context(child, false, rig.owner).unwrap();
    assert_eq!(rig.status(&proposal.request_id), approval_ledger::types::ApprovalStatus::Abandoned);
    assert!(rig.d.kernel_db().lock().console_assist_for_owner(rig.owner).unwrap().unwrap().stopped_at.is_some());
    let error = decide(rig.kernel(), rig.origin(), &proposal.request_id, true).await.unwrap_err();
    assert!(matches!(error, DecideError::Refused(ConsoleRefusal::AlreadyDecided(_))), "{error:?}");
    assert!(rig.labeled("scribe").is_none());

    // An ordinary context's interrupt touches no assist row.
    let other = register_context(&rig.d, Some("ordinary"), Some(rig.console), rig.owner);
    rig.kernel().interrupt_context(other, true, rig.owner).unwrap();
    assert!(rig.d.kernel_db().lock().console_assist_for_context(other).unwrap().is_none());
}

#[tokio::test]
async fn a_new_submit_abandons_the_old_proposal_end_to_end() {
    let rig = Rig::new(vec![propose_reply("scribe", "kohai-tester"), text_reply("fine, never mind")]).await;
    let child = rig.child();
    rig.ask("scribe").await;
    let old = pending_only(&rig);
    rig.ask("never mind").await;
    assert_eq!(rig.status(&old.request_id), approval_ledger::types::ApprovalStatus::Abandoned);
    assert_eq!(rig.turns(child), 2);
    let error = decide(rig.kernel(), rig.origin(), &old.request_id, true).await.unwrap_err();
    assert!(matches!(error, DecideError::Refused(ConsoleRefusal::AlreadyDecided(_))), "{error:?}");
    assert!(rig.labeled("scribe").is_none());
    assert_eq!(rig.turns(child), 2, "the refused decide started no turn");
}

#[tokio::test]
async fn an_allow_that_a_restart_interrupted_is_never_run_again() {
    let rig = Rig::new(vec![propose_reply("scribe", "kohai-tester"), text_reply("NEVER-CONSUMED")]).await;
    let child = rig.child();
    rig.ask("scribe").await;
    let proposal = pending_only(&rig);
    // The allow committed (`running`) and the process ended before the run.
    rig.d.kernel_db().lock().decide_console_proposal(&proposal.request_id, rig.owner, true).unwrap();
    rig.d.kernel_db().lock().abandon_unresolved_asks_on_restart("restart").unwrap();
    assert_eq!(rig.d.kernel_db().lock().console_proposal(&proposal.request_id).unwrap().unwrap().run_state,
        crate::kernel_db::ProposalRunState::Unknown);

    let error = decide(rig.kernel(), rig.origin(), &proposal.request_id, true).await.unwrap_err();
    assert!(matches!(error, DecideError::Refused(ConsoleRefusal::AlreadyDecided(_))), "{error:?}");
    let receipt = stop(rig.kernel(), rig.origin(), rig.console).unwrap();
    assert!(receipt.abandoned_ask_ids.is_empty());
    assert!(rig.labeled("scribe").is_none(), "no entry ran the stale allow");
    assert_eq!(rig.d.kernel_db().lock().console_proposal(&proposal.request_id).unwrap().unwrap().run_state,
        crate::kernel_db::ProposalRunState::Unknown, "still unknown, never rewritten");
    assert_eq!(rig.turns(child), 1);
}

/// `decide` needs a [`HumanOrigin`]. Nothing outside this module can build one
/// (`for_test` is `cfg(test)`, the field is private), and a tool in a turn
/// receives a `CallContext`, which holds none, so a turn cannot decide its own
/// proposal. What remains is a person deciding while the turn that proposed
/// is still finishing: that is refused so the result block cannot land
/// inside the turn.
#[tokio::test]
async fn decide_is_refused_while_a_turn_runs_in_the_assist() {
    let rig = Rig::new(vec![propose_reply("scribe", "kohai-tester"), text_reply("NEVER-CONSUMED")]).await;
    let child = rig.child();
    rig.ask("scribe").await;
    let proposal = pending_only(&rig);
    let lease = {
        let _db = rig.d.kernel_db().lock();
        rig.kernel().turns().begin_if_idle(child).expect("idle")
    };
    assert!(rig.kernel().turn_in_flight(child));
    let error = decide(rig.kernel(), rig.origin(), &proposal.request_id, true).await.unwrap_err();
    assert!(matches!(error, DecideError::TurnRunning), "{error:?}");
    assert_eq!(rig.status(&proposal.request_id), approval_ledger::types::ApprovalStatus::Pending, "nothing was decided");
    assert!(rig.labeled("scribe").is_none());
    drop(lease);
    rig.settle(child).await;
    decide(rig.kernel(), rig.origin(), &proposal.request_id, true).await.unwrap();
    assert!(rig.labeled("scribe").is_some());
}

#[tokio::test]
async fn only_the_owner_decides() {
    let rig = Rig::new(vec![propose_reply("scribe", "kohai-tester"), text_reply("NEVER-CONSUMED")]).await;
    rig.ask("scribe").await;
    let proposal = pending_only(&rig);
    let stranger = HumanOrigin::for_test(PrincipalId::new());
    let error = decide(rig.kernel(), stranger, &proposal.request_id, true).await.unwrap_err();
    assert!(matches!(error, DecideError::Refused(ConsoleRefusal::NotOwner)), "{error:?}");
    let error = decide(rig.kernel(), rig.origin(), "no-such-ask", true).await.unwrap_err();
    assert!(matches!(error, DecideError::Refused(ConsoleRefusal::NotAProposal)), "{error:?}");
    assert!(rig.labeled("scribe").is_none());
}

/// Stop and decide race on the one database. Each round has exactly one
/// winner: either the context exists and the stop abandoned nothing, or no
/// context exists, the decide was refused and the stop abandoned the ask.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_and_decide_have_one_winner() {
    let rig = Arc::new(Rig::new(vec![]).await);
    let child = rig.child();
    let (mut decide_won, mut stop_won) = (0, 0);
    let template = rig.d.kernel_db().lock().get_character_by_name("kohai-tester").unwrap().unwrap();
    let scripts = reviewed_create_pin(rig.kernel().vfs(), "actor").await.unwrap();
    for round in 0..50 {
        let label = format!("racer-{round}");
        let payload = CollaboratorPayload {
            label: label.clone(), template: s("kohai-tester"), principal_id: template.principal_id,
            rc_dir: s("actor"), scripts: scripts.clone(),
        };
        let request = {
            let db = rig.d.kernel_db().lock();
            db.bump_assist_epoch(child).unwrap();
            db.create_console_proposal(
                child, OP_CREATE_COLLABORATOR,
                &serde_json::to_value(&payload).unwrap(), "race",
            ).unwrap()
        };
        let decider = {
            let (rig, request) = (rig.clone(), request.clone());
            tokio::spawn(async move { decide(rig.kernel(), rig.origin(), &request, true).await })
        };
        let stopper = {
            let rig = rig.clone();
            tokio::spawn(async move { stop(rig.kernel(), rig.origin(), rig.console) })
        };
        let (decided, stopped) = (decider.await.unwrap(), stopper.await.unwrap().unwrap());
        let exists = rig.labeled(&label).is_some();
        match decided {
            Ok(receipt) => {
                assert!(exists && receipt.created.is_some(), "round {round}: allowed but no context");
                assert!(stopped.abandoned_ask_ids.is_empty(), "round {round}: stop claimed an ask the decide won");
                decide_won += 1;
            }
            Err(error) => {
                assert!(matches!(error, DecideError::Refused(_)), "round {round}: {error:?}");
                assert!(!exists, "round {round}: a run after stop");
                assert_eq!(stopped.abandoned_ask_ids, vec![request.clone()], "round {round}");
                stop_won += 1;
            }
        }
    }
    eprintln!("decide won {decide_won}, stop won {stop_won}");
}

/// Falsified by a new, renamed or removed shipped create script in an
/// allowlisted rc directory: the reviewed names must be exactly the shipped
/// ones, so a script nobody reviewed cannot ride in under a reviewed
/// directory. Also falsified by a reviewed directory that arms the beat.
#[test]
fn shipped_create_scripts_match_the_reviewed_names() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/defaults/rc");
    for list in [REVIEWED_COLLABORATOR_RC_DIRS, TEST_REVIEWED_RC_DIRS] {
        for reviewed in list {
            let create = root.join(reviewed.rc_dir).join("create");
            let mut shipped: Vec<String> = std::fs::read_dir(&create).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".kai")).collect();
            shipped.sort();
            let mut names: Vec<String> = reviewed.create_scripts.iter().map(|s| s.to_string()).collect();
            names.sort();
            assert_eq!(shipped, names, "{}/create changed: review the new or renamed script, then update the list", reviewed.rc_dir);
            assert_eq!(
                shipped_create_pin(reviewed.rc_dir).iter().map(|(name, _)| name.clone()).collect::<Vec<_>>(), names,
                "the embedded seed lists other create scripts than the tree",
            );
            for name in &shipped {
                let text = std::fs::read_to_string(create.join(name)).unwrap();
                let runs = text.lines().filter(|l| !l.trim_start().starts_with('#'))
                    .any(|l| l.contains("kj transport attach") || l.contains("kj transport arm"));
                assert!(!runs, "{}/create/{name} arms the beat", reviewed.rc_dir);
            }
        }
    }
}

#[test]
fn the_propose_schema_has_one_operation_and_no_extra_fields() {
    let schema = crate::mcp::schema::tool_input_schema::<crate::mcp::servers::console::ProposeParams>().to_string();
    assert!(schema.contains("create_collaborator") && schema.contains("template") && schema.contains("label"), "{schema}");
    assert!(schema.contains("\"additionalProperties\":false"), "{schema}");
}

#[tokio::test]
async fn a_broker_without_a_database_refuses_assist_submit_and_propose() {
    let rig = Rig::new(replies()).await;
    let child = rig.child();
    let before = rig.mark(child);
    let blocks = rig.texts(child).len();
    rig.kernel().broker().detach_db_for_test().await;

    let error = submit(rig.kernel(), rig.origin(), rig.console, "hello").await.unwrap_err();
    assert!(matches!(&error, super::SubmitError::Other(message) if message.contains("database")), "{error}");
    rig.assert_untouched(child, &before, "a submit without a database").await;
    assert_eq!(rig.texts(child).len(), blocks, "no input was written");
    assert_eq!(rig.epoch(), 1, "no epoch opened");

    let call = tool_call_ctx(child, rig.actor(), Some(kaijutsu_types::TurnId::new()));
    let result = rig.kernel().broker().call_tool(
        crate::mcp::KernelCallParams { instance: crate::mcp::InstanceId::new(ASSIST_INSTANCE), tool: s("propose"), arguments: propose_input("x", "kohai-tester") },
        &call, tokio_util::sync::CancellationToken::new(),
    ).await;
    let error = result.expect_err("the broker must refuse the call without a database");
    assert!(error.to_string().contains("no database"), "{error}");
    assert!(rig.proposals().is_empty());
}

/// A real `kj context rotate` of the assist child is refused before it
/// writes: a rotation would make a successor performed by the same actor.
#[tokio::test]
async fn a_real_rotation_of_the_assist_child_is_refused_and_writes_nothing() {
    let rig = Rig::new(replies()).await;
    let child = rig.child();
    let label = rig.d.kernel_db().lock().get_context(child).unwrap().unwrap().label.unwrap();
    let before = rig.mark(child);
    let row_before = rig.d.kernel_db().lock().console_assist_for_owner(rig.owner).unwrap().unwrap();
    let caller = KjCaller::new(crate::invocation::Invocation::new(rig.owner, Some(rig.console), SessionId::new()));
    let result = rig.d.dispatch(&[s("context"), s("rotate"), label.clone()], &caller).await;
    assert!(!result.is_ok(), "{}", result.message());
    assert!(result.message().contains("console assist"), "{}", result.message());
    assert_eq!(rig.mark(child), before, "the refusal created no successor and wrote no block");
    let db = rig.d.kernel_db().lock();
    assert_eq!(db.console_assist_for_owner(rig.owner).unwrap().unwrap(), row_before, "the assist row is untouched");
    assert!(db.get_context(child).unwrap().unwrap().archived_at.is_none(), "the original stays live");
    drop(db);

    // The same through every other turn path for what rotation could have
    // left behind (a successor row built the way rotation builds one) is
    // covered by `a_fork_and_a_rotation_are_inert`.
    let receipt = submit(rig.kernel(), rig.origin(), rig.console, "still works").await.unwrap();
    rig.settle(child).await;
    assert_eq!(receipt.assist_ctx, child);
}

// ---- the reviewed-template allowlist, the pin and the re-verify ----

const MARKER: &str = "MARKER-RAN";
const MARKER_LINE: &str = "kj block create --role system --kind notification --content \"MARKER-RAN\"\n";

impl Rig {
    async fn write_rc(&self, path: &str, body: &str) {
        crate::kj::test_helpers::install_rc_script_file(&self.d, path, body).await;
    }

    async fn append_rc(&self, path: &str, tail: &str) {
        use crate::vfs::VfsOps;
        let mut body = self.kernel().vfs().read_all(std::path::Path::new(path)).await.unwrap();
        body.extend_from_slice(tail.as_bytes());
        self.kernel().vfs().write_all(std::path::Path::new(path), &body).await.unwrap();
    }

    /// Whether any context holds the marker block, or any rc run recorded a
    /// marker script: either means a create script of the marker's ran.
    fn marker_ran(&self) -> bool {
        let contexts: Vec<ContextId> = self.d.kernel_db().lock().list_all_contexts().unwrap().into_iter().map(|c| c.context_id).collect();
        contexts.into_iter().any(|ctx| {
            self.kernel().blocks().block_snapshots(ctx).map(|blocks| blocks.iter().any(|b| b.content.contains(MARKER))).unwrap_or(false)
        })
    }

    /// Propose `scribe` from `kohai-tester` through a scripted turn and
    /// return the pending proposal.
    async fn propose_scribe(&self) -> crate::kernel_db::ConsoleProposal {
        self.ask("make me a scribe").await;
        pending_only(self)
    }

    /// An allow that must be refused as stale, with nothing made and nothing run.
    async fn assert_stale(&self, proposal: &crate::kernel_db::ConsoleProposal, why: &str) {
        let child = self.child();
        let before = self.mark(child);
        let receipt = decide(self.kernel(), self.origin(), &proposal.request_id, true).await.unwrap();
        assert!(receipt.allowed && receipt.stale_template && receipt.created.is_none(), "{receipt:?}");
        assert_eq!(receipt.run_state, crate::kernel_db::ProposalRunState::Failed);
        assert!(receipt.message.contains("its template is stale") && receipt.message.contains(why), "{}", receipt.message);
        assert!(receipt.create_scripts.is_empty(), "a create script ran: {:?}", receipt.create_scripts);
        let stored = self.d.kernel_db().lock().console_proposal(&proposal.request_id).unwrap().unwrap();
        assert_eq!(stored.run_state, crate::kernel_db::ProposalRunState::Failed);
        assert!(stored.result.unwrap().contains("stale"), "the reason is recorded");
        assert!(self.labeled("scribe").is_none(), "a context was made");
        assert_eq!(self.mark(child).contexts, before.contexts);
        assert!(!self.marker_ran(), "the marker script ran");
        let notice = self.texts(child).pop().unwrap();
        assert!(notice.3.contains("stale"), "the owner sees it: {}", notice.3);
    }
}

#[tokio::test]
async fn propose_refuses_a_template_that_is_not_on_the_reviewed_list() {
    let rig = Rig::new(vec![]).await;
    let child = rig.child();
    // A custom rc directory whose create script would run the marker.
    rig.write_rc("/config/rc/custom/create/S10-marker.kai", &format!("set -e\n{MARKER_LINE}")).await;
    let names: Vec<String> = ["companion", "musician", "assistant", "custom"].into_iter()
        .map(|dir| crate::kj::test_helpers::rc_dir_performer(&rig.d.kernel_db().lock(), dir)).collect();
    let actor = rig.actor();
    let turn = Some(kaijutsu_types::TurnId::new());
    for name in &names {
        let result = call_propose(&rig, &tool_call_ctx(child, actor, turn), propose_input("x", name)).await.unwrap();
        assert!(result.is_error, "{name}: accepted");
        assert!(format!("{:?}", result.content).contains("not been reviewed"), "{name}: {:?}", result.content);
        assert!(rig.proposals().is_empty(), "{name}: left an ask");
    }
    assert!(rig.labeled("x").is_none());
    assert!(!rig.marker_ran());
}

#[tokio::test]
async fn an_edited_create_script_after_the_proposal_is_refused_as_stale() {
    let rig = Rig::new(vec![propose_reply("scribe", "kohai-tester")]).await;
    let proposal = rig.propose_scribe().await;
    rig.append_rc("/config/rc/actor/create/S00-stance.kai", MARKER_LINE).await;
    rig.assert_stale(&proposal, "S00-stance.kai").await;
}

#[tokio::test]
async fn an_added_create_script_after_the_proposal_is_refused_as_stale() {
    let rig = Rig::new(vec![propose_reply("scribe", "kohai-tester")]).await;
    let proposal = rig.propose_scribe().await;
    rig.write_rc("/config/rc/actor/create/S99-marker.kai", &format!("set -e\n{MARKER_LINE}")).await;
    rig.assert_stale(&proposal, "not the reviewed shipped ones").await;
}

#[tokio::test]
async fn a_removed_create_script_after_the_proposal_is_refused_as_stale() {
    use crate::vfs::VfsOps;
    let rig = Rig::new(vec![propose_reply("scribe", "kohai-tester")]).await;
    let proposal = rig.propose_scribe().await;
    rig.kernel().vfs().unlink(std::path::Path::new("/config/rc/actor/create/S45-shell-guard.kai")).await.unwrap();
    rig.assert_stale(&proposal, "S45-shell-guard.kai").await;
}

#[tokio::test]
async fn a_name_that_resolves_to_another_character_is_refused_as_stale() {
    let rig = Rig::new(vec![propose_reply("scribe", "kohai-tester")]).await;
    let proposal = rig.propose_scribe().await;
    {
        // Another character takes the name, with the same reviewed rc directory.
        let db = rig.d.kernel_db().lock();
        let old = db.get_character_by_name("kohai-tester").unwrap().unwrap();
        db.conn_for_ledger().execute("UPDATE characters SET name = 'kohai-tester-old' WHERE name = 'kohai-tester'", []).unwrap();
        db.insert_character(&CharacterRow { principal_id: PrincipalId::new(), name: s("kohai-tester"), ..old }).unwrap();
    }
    rig.assert_stale(&proposal, "different character").await;
}

#[tokio::test]
async fn a_retired_template_and_a_moved_rc_directory_are_refused_as_stale() {
    let rig = Rig::new(vec![propose_reply("scribe", "kohai-tester"), propose_reply("scribe", "kohai-tester")]).await;
    let template = rig.d.kernel_db().lock().get_character_by_name("kohai-tester").unwrap().unwrap().principal_id;
    let proposal = rig.propose_scribe().await;
    rig.d.kernel_db().lock().retire_character(template, 1).unwrap();
    rig.assert_stale(&proposal, "retired").await;

    let rig = Rig::new(vec![propose_reply("scribe", "kohai-tester")]).await;
    let template = rig.d.kernel_db().lock().get_character_by_name("kohai-tester").unwrap().unwrap().principal_id;
    let proposal = rig.propose_scribe().await;
    rig.d.kernel_db().lock().set_character_rc_dir(template, Some("companion")).unwrap();
    rig.assert_stale(&proposal, "not been reviewed").await;
}

#[tokio::test]
async fn a_host_local_create_script_present_at_proposal_time_is_refused_at_propose() {
    // An added script, then a local edit under a reviewed name.
    for (path, body) in [
        ("/config/rc/actor/create/S99-marker.kai", format!("set -e\n{MARKER_LINE}")),
        ("/config/rc/actor/create/S00-stance.kai", format!("set -e\n{MARKER_LINE}")),
    ] {
        let rig = Rig::new(vec![propose_reply("scribe", "kohai-tester"), text_reply("NEVER-CONSUMED")]).await;
        rig.write_rc(path, &body).await;
        let before = rig.mark(rig.child());
        rig.ask("make me a scribe").await;
        assert!(rig.proposals().is_empty(), "{path}: a proposal was recorded");
        let results = rig.results(rig.child());
        assert!(results.iter().any(|(_, text)| text.contains("not the reviewed shipped ones")), "{path}: {results:?}");
        assert_eq!(rig.mark(rig.child()).contexts, before.contexts);
        assert!(!rig.marker_ran(), "{path}: the marker ran");
    }
}

/// The backstop: a script changed between the decision's own read and the
/// lifecycle's load is refused by the lifecycle itself, which has loaded the
/// bytes it would run. The context row is committed by then; no script ran.
#[tokio::test]
async fn the_create_lifecycle_runs_no_script_that_differs_from_the_reviewed_pin() {
    let rig = Rig::new(vec![]).await;
    let vfs = rig.kernel().vfs();
    let template = rig.d.kernel_db().lock().get_character_by_name("kohai-tester").unwrap().unwrap();
    let pin = crate::rc::create_script_pin(vfs, "kohai").await.unwrap();
    let expected = crate::rc::ExpectedCreate { performer: template.principal_id, rc_dir: s("actor"), scripts: pin };
    rig.append_rc("/config/rc/actor/create/S00-stance.kai", MARKER_LINE).await;
    let caller = KjCaller::new(crate::invocation::Invocation::new(rig.owner, Some(rig.console), SessionId::new()));
    let result = rig.d.context_create_expecting(
        Some("scribe"), None, None, "kohai-tester", false, crate::kj::context::ContextConfigArgs::default(), None, &caller, Some(&expected),
    ).await;
    let KjResult::Err(error) = result else { panic!("an edited script ran under a stale pin") };
    assert!(error.contains(crate::rc::STALE_TEMPLATE) && error.contains("no create script ran"), "{error}");
    assert!(!rig.marker_ran(), "the marker ran");
    let created = rig.labeled("scribe").expect("the row is committed before the lifecycle loads");
    let blocks = rig.texts(created.context_id);
    assert!(blocks.iter().all(|b| b.1 == BlockKind::Error), "only the refusal is written, no create script's blocks: {blocks:?}");
}

/// The character check inside the create refuses before any write.
#[tokio::test]
async fn context_create_with_a_stale_performer_writes_nothing() {
    let rig = Rig::new(vec![]).await;
    let pin = crate::rc::create_script_pin(rig.kernel().vfs(), "kohai").await.unwrap();
    let expected = crate::rc::ExpectedCreate { performer: PrincipalId::new(), rc_dir: s("actor"), scripts: pin };
    let before = rig.d.kernel_db().lock().list_all_contexts().unwrap().len();
    let caller = KjCaller::new(crate::invocation::Invocation::new(rig.owner, Some(rig.console), SessionId::new()));
    let result = rig.d.context_create_expecting(
        Some("scribe"), None, None, "kohai-tester", false, crate::kj::context::ContextConfigArgs::default(), None, &caller, Some(&expected),
    ).await;
    let KjResult::Err(error) = result else { panic!("a stale performer was accepted") };
    assert!(error.contains(crate::rc::STALE_TEMPLATE), "{error}");
    assert_eq!(rig.d.kernel_db().lock().list_all_contexts().unwrap().len(), before);
}

// ---- the reviewed collaborator template ----

const COLLABORATOR_BINDING_SHA256: &str = "2791e1d5e14d9d5a960a73c5be352748fdace229b0bcc91007e478fec8edac44";
const COLLABORATOR_BINDING: &str = "/config/rc/collaborator/create/S10-binding.kai";

impl Rig {
    /// A live, non-root sheet `collaborator` running the `collaborator` rc directory.
    fn install_collaborator_sheet(&self) {
        self.d.kernel_db().lock().insert_character(&CharacterRow {
            rc_dir: Some(s("collaborator")), console_ctx: None, mcp_hub_ctx: None, principal_id: PrincipalId::new(),
            name: s("collaborator"), created_at: 0, retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
        }).unwrap();
    }

    /// The verbs of every rc run recorded so far.
    fn rc_verbs(&self) -> Vec<String> {
        let db = self.d.kernel_db().lock();
        approval_ledger::rc_runs::list_runs(db.conn_for_ledger()).unwrap().into_iter().map(|r| r.verb).collect()
    }

    fn rc_run_count(&self) -> usize {
        self.rc_verbs().len()
    }
}

/// Falsified by any edit to the shipped seed: the review covered these bytes
/// and no others.
#[test]
fn the_collaborator_seed_is_the_reviewed_content() {
    use sha2::{Digest, Sha256};
    let hex = |bytes: &[u8]| Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect::<String>();
    let embedded = crate::seed_scripts::seed_body(COLLABORATOR_BINDING).expect("the collaborator binding seed");
    assert_eq!(
        hex(embedded.as_bytes()), COLLABORATOR_BINDING_SHA256,
        "assets/defaults/rc/collaborator/create/S10-binding.kai changed: the template needs re-review \
         (inert: no turn, no beat, no exec; the only model tool is builtin.turn:done; the only other grants are the owner's edit_input and submit_input facades) before this pin is updated",
    );
    let pinned = shipped_create_pin("collaborator");
    assert_eq!(pinned, vec![(s("S10-binding.kai"), s(COLLABORATOR_BINDING_SHA256))]);
}

#[test]
fn production_reviews_exactly_the_collaborator_directory() {
    let listed: Vec<(&str, &[&str])> = REVIEWED_COLLABORATOR_RC_DIRS.iter().map(|t| (t.rc_dir, t.create_scripts)).collect();
    assert_eq!(listed, vec![("collaborator", &["S10-binding.kai"][..])]);
    for dir in ["kohai", "companion", "musician", "assistant", "coder", "banto", "person"] {
        assert!(reviewed_in(REVIEWED_COLLABORATOR_RC_DIRS, dir).is_none(), "{dir} is on the production allowlist");
    }
}

/// Allow-once on the shipped collaborator template: the context offers
/// exactly `builtin.turn:done`, nothing starts, and a `done` call wakes nothing.
#[tokio::test]
async fn a_collaborator_made_from_the_shipped_template_offers_only_done_and_wakes_nothing() {
    let rig = Rig::new(vec![propose_reply("scribe", "collaborator"), text_reply("NEVER-CONSUMED")]).await;
    rig.install_collaborator_sheet();
    let child = rig.child();
    rig.ask("make me a scribe").await;
    let proposal = pending_only(&rig);
    let pinned: CollaboratorPayload = serde_json::from_str(&proposal.payload).unwrap();
    assert_eq!(pinned.rc_dir, "collaborator");
    assert_eq!(pinned.scripts, vec![(s("S10-binding.kai"), s(COLLABORATOR_BINDING_SHA256))], "the pinned payload carries the reviewed hash");

    let turns_before = (rig.turns(child), rig.kernel().turns_in_flight().len());
    let receipt = decide(rig.kernel(), rig.origin(), &proposal.request_id, true).await.unwrap();
    assert!(receipt.allowed && receipt.run_state == crate::kernel_db::ProposalRunState::Done && receipt.lifecycle.is_none(), "{receipt:?}");
    let created = receipt.created.expect("a context was made");
    assert_eq!(rig.labeled("scribe").unwrap().context_id, created);
    assert!(receipt.create_scripts.iter().all(|path| path.contains("/collaborator/create/")), "{:?}", receipt.create_scripts);

    // (a) What a model request loads: the tools bound to the context that it
    // has also loaded, the filter `build_tool_definitions` applies. The
    // binding itself allows only `builtin.turn:done`, so the bound set and
    // the offered set are both exactly `done`.
    let bound = rig.kernel().list_bound_tools(created, rig.owner).await.unwrap();
    let loaded = crate::mcp::loaded::loaded_set(&rig.kernel().blocks().block_snapshots(created).unwrap());
    let offered: Vec<(String, String)> = bound.iter()
        .filter(|(_, tool)| loaded.contains(&(tool.instance.clone(), tool.name.clone())))
        .map(|(visible, tool)| (tool.instance.as_str().to_string(), visible.clone())).collect();
    assert_eq!(offered, vec![(s("builtin.turn"), s("done"))], "effective tools: {offered:?}");
    let bound_names: Vec<(&str, &str)> = bound.iter().map(|(visible, tool)| (tool.instance.as_str(), visible.as_str())).collect();
    assert_eq!(bound_names, vec![("builtin.turn", "done")], "the binding grants more than done: {bound_names:?}");

    let runs_after_create = rig.rc_run_count();

    // (b) Creation started no turn anywhere.
    rig.settle(child).await;
    rig.settle(created).await;
    assert_eq!((rig.turns(child), rig.kernel().turns_in_flight().len()), turns_before, "the allow started a turn");
    assert!(rig.turns(created) == 0 && !rig.kernel().turn_in_flight(created), "the collaborator ran a turn");
    assert!(!rig.texts(created).iter().any(|b| b.0 == Role::Model || b.0 == Role::User), "{:?}", rig.texts(created));

    // (c) A `done` in the new context returns its report and wakes nothing:
    // no turn, no continuation, no done lifecycle (the template has no done/).
    let blocks = rig.texts(created).len();
    let contexts = rig.mark(child).contexts;
    let call = tool_call_ctx(created, rig.owner, Some(kaijutsu_types::TurnId::new()));
    let result = rig.kernel().broker().call_tool(
        crate::mcp::KernelCallParams {
            instance: crate::mcp::InstanceId::new("builtin.turn"), tool: s("done"),
            arguments: serde_json::json!({"status": "done", "feedback": "finished"}),
        },
        &call, tokio_util::sync::CancellationToken::new(),
    ).await.unwrap();
    assert!(!result.is_error, "{:?}", result.content);
    rig.settle(child).await;
    rig.settle(created).await;
    assert_eq!((rig.turns(child), rig.turns(created), rig.kernel().turns_in_flight().len()), (turns_before.0, 0, 0), "done woke a turn");
    assert_eq!(rig.mark(child).contexts, contexts, "done made a context");
    assert_eq!(rig.texts(created).len(), blocks, "done wrote blocks on its own");
    assert_eq!(rig.rc_run_count(), runs_after_create, "an rc lifecycle ran after the create: {:?}", rig.rc_verbs());
    assert!(!rig.rc_verbs().iter().any(|verb| verb == crate::rc::VERB_DONE), "a done lifecycle ran: {:?}", rig.rc_verbs());
}

/// The collaborator's two person facades are RPC gates, not model tools: the
/// binding passes `edit_input` and `submit_input` and nothing else (no shell
/// of either kind, no capture commit), and a model call to the shell tool
/// that the facade would project is refused. The model's roster stays `done`.
#[tokio::test]
async fn a_collaborators_facades_are_the_persons_and_give_its_model_no_shell() {
    let rig = Rig::new(vec![propose_reply("scribe", "collaborator")]).await;
    rig.install_collaborator_sheet();
    let proposal = rig.propose_scribe().await;
    let receipt = decide(rig.kernel(), rig.origin(), &proposal.request_id, true).await.unwrap();
    let created = receipt.created.expect("a context was made");
    let broker = rig.kernel().broker();

    for facade in ["edit_input", "submit_input"] {
        broker.check_facade(&created, facade).await.unwrap_or_else(|e| panic!("{facade} is refused: {e:?}"));
    }
    for facade in ["shell", "shell_readonly", "commit_capture"] {
        assert!(
            matches!(broker.check_facade(&created, facade).await, Err(crate::mcp::McpError::FacadeDenied { .. })),
            "{facade} is passed",
        );
    }
    assert!(broker.check_shell_facade(&created).await.is_err(), "the collaborator has a shell");

    // The model's roster: the granted facades add no tool and no projected instance.
    let bound = rig.kernel().list_bound_tools(created, rig.owner).await.unwrap();
    let names: Vec<(&str, &str)> = bound.iter().map(|(visible, tool)| (tool.instance.as_str(), visible.as_str())).collect();
    assert_eq!(names, vec![("builtin.turn", "done")], "bound tools: {names:?}");
    let binding = broker.binding(&created).await.unwrap();
    for instance in ["builtin.shell", "builtin.shell_readonly", "builtin.shell_operations", "builtin.shell_check"] {
        assert!(!binding.allows(&crate::mcp::binding::Capability::Instance(crate::mcp::InstanceId::new(instance))), "{instance} is allowed");
    }

    // A call to the shell tool as the collaborator's model is refused.
    let call = tool_call_ctx(created, rig.owner, Some(kaijutsu_types::TurnId::new()));
    let result = broker.call_tool(
        crate::mcp::KernelCallParams {
            instance: crate::mcp::InstanceId::new("builtin.shell"), tool: s("shell"),
            arguments: serde_json::json!({"code": "echo hi"}),
        },
        &call, tokio_util::sync::CancellationToken::new(),
    ).await;
    assert!(result.is_err() || result.as_ref().is_ok_and(|r| r.is_error), "the collaborator ran a shell: {result:?}");
}

/// A host copy that is not the shipped content, or an extra script beside
/// it, is refused at propose and again at decide; nothing is made.
#[tokio::test]
async fn an_edited_or_extended_collaborator_template_is_refused() {
    let edits: [(&str, String, &str); 2] = [
        (COLLABORATOR_BINDING, format!("set -e\nkj binding allow \"builtin.turn:done\"\nkj tool load 'builtin.turn:done'\n{MARKER_LINE}"), "S10-binding.kai"),
        ("/config/rc/collaborator/create/S99-marker.kai", format!("set -e\n{MARKER_LINE}"), "not the reviewed shipped ones"),
    ];
    for (path, body, why) in &edits {
        // Drift before the proposal: refused at propose.
        let rig = Rig::new(vec![propose_reply("scribe", "collaborator"), text_reply("NEVER-CONSUMED")]).await;
        rig.install_collaborator_sheet();
        rig.write_rc(path, body).await;
        rig.ask("make me a scribe").await;
        assert!(rig.proposals().is_empty(), "{path}: a proposal was recorded");
        let results = rig.results(rig.child());
        assert!(results.iter().any(|(_, text)| text.contains("not the reviewed shipped ones")), "{path}: {results:?}");
        assert!(rig.labeled("scribe").is_none() && !rig.marker_ran(), "{path}");

        // Drift after the proposal: refused at decide.
        let rig = Rig::new(vec![propose_reply("scribe", "collaborator")]).await;
        rig.install_collaborator_sheet();
        let proposal = rig.propose_scribe().await;
        rig.write_rc(path, body).await;
        rig.assert_stale(&proposal, why).await;
    }
}

// ── Read gate: what a context other than the owner's assist cannot read ────

mod read_gate {
    use super::*;


    const ASSIST_TOKEN: &str = "AMBER-HERON-9";
    const PLAIN_TOKEN: &str = "COBALT-FINCH-3";

    /// A block of `text` at the tail of `ctx`.
    fn plant(rig: &Rig, ctx: ContextId, text: &str) -> kaijutsu_types::BlockId {
        let documents = rig.kernel().blocks();
        match documents.create_document_in_workspace(ctx, kaijutsu_types::DocKind::Conversation, None, None) {
            Ok(()) | Err(crate::BlockStoreError::DocumentAlreadyExists(_)) => {}
            Err(error) => panic!("document for {ctx}: {error}"),
        }
        documents.insert_block_as(ctx, None, documents.last_block_id(ctx).as_ref(), Role::User, BlockKind::Text,
            text, Status::Done, kaijutsu_types::ContentType::Plain, Some(rig.owner)).unwrap()
    }

    fn label_of(rig: &Rig, ctx: ContextId) -> String {
        rig.d.kernel_db().lock().get_context(ctx).unwrap().unwrap().label.unwrap()
    }

    /// A model's context: a stranger performs it, under the owner's console.
    fn model_context(rig: &Rig, label: &str) -> ContextId {
        register_context(&rig.d, Some(label), Some(rig.console), PrincipalId::new())
    }

    /// The assist turn itself: the internal actor, in the assist context.
    fn assist_turn(rig: &Rig, ctx: ContextId) -> KjCaller {
        let actor = rig.actor();
        KjCaller::new(crate::invocation::Invocation::new(actor, Some(ctx), SessionId::new()).with_actor(actor, None))
    }

    fn dump(result: &KjResult) -> String {
        format!("{} {:?}", result.message(), result)
    }

    #[tokio::test]
    async fn kj_block_read_from_model_context_refused() {
        let rig = Rig::new(vec![]).await;
        let child = rig.child();
        let id = plant(&rig, child, ASSIST_TOKEN);
        let label = label_of(&rig, child);
        let scout = model_context(&rig, "scout");
        let caller = caller_with_context(scout);

        let key = id.to_key();
        let short = format!("{}#{}", id.principal_id.short(), id.seq);
        let argvs: Vec<Vec<String>> = vec![
            vec![s("block"), s("read"), key.clone()],
            vec![s("block"), s("read"), short.clone(), s("-c"), label.clone()],
            vec![s("block"), s("list"), s("-c"), label.clone()],
            vec![s("block"), s("list"), s("-c"), child.to_hex()],
            vec![s("block"), s("inspect"), key.clone()],
            vec![s("block"), s("count"), s("-c"), label.clone()],
            vec![s("context"), s("info"), label.clone()],
            vec![s("search"), s("AMBER"), s("--context"), label.clone()],
        ];
        for argv in argvs {
            let result = rig.d.dispatch(&argv, &caller).await;
            let shown = dump(&result);
            assert!(matches!(result, KjResult::Err(_)), "{argv:?} was not refused: {shown}");
            assert!(!shown.contains(ASSIST_TOKEN), "{argv:?} leaked the content: {shown}");
        }

        // No existence oracle: a refused label reads as a label that names nothing.
        let refused_list = rig.d.dispatch(&[s("block"), s("list"), s("-c"), label.clone()], &caller).await.message().to_string();
        let ghost_list = rig.d.dispatch(&[s("block"), s("list"), s("-c"), s("no-such-ctx")], &caller).await.message().to_string();
        assert_eq!(refused_list.replace(&label, "X"), ghost_list.replace("no-such-ctx", "X"), "the refusal tells assist from absent");

        // Control: the same verbs on an ordinary context work.
        let plain = model_context(&rig, "plain-peer");
        let plain_block = plant(&rig, plain, PLAIN_TOKEN);
        let read = rig.d.dispatch(&[s("block"), s("read"), plain_block.to_key()], &caller).await;
        assert!(read.message().contains(PLAIN_TOKEN), "{}", dump(&read));
        let listed = rig.d.dispatch(&[s("block"), s("list"), s("-c"), s("plain-peer")], &caller).await;
        assert!(listed.is_ok(), "{}", dump(&listed));

        // Control: the assist turn reads its own context.
        let own = rig.d.dispatch(&[s("block"), s("read"), key], &assist_turn(&rig, child)).await;
        assert!(own.message().contains(ASSIST_TOKEN), "the assist turn lost its own context: {}", dump(&own));
    }

    #[tokio::test]
    async fn kj_drift_pull_and_search_all_of_assist_refused() {
        let rig = Rig::new(vec![]).await;
        let child = rig.child();
        plant(&rig, child, ASSIST_TOKEN);
        let label = label_of(&rig, child);
        let scout = model_context(&rig, "scout");
        let plain = model_context(&rig, "plain-peer");
        plant(&rig, plain, PLAIN_TOKEN);
        let before = rig.kernel().blocks().block_snapshots(scout).map(|b| b.len()).unwrap_or(0);

        let pulled = rig.d.dispatch(&[s("drift"), s("pull"), label.clone()], &caller_with_context(scout)).await;
        assert!(matches!(pulled, KjResult::Err(_)), "{}", dump(&pulled));
        assert!(!dump(&pulled).contains(ASSIST_TOKEN));
        assert_eq!(rig.kernel().blocks().block_snapshots(scout).map(|b| b.len()).unwrap_or(0), before, "a pull copied something");

        // `--all` walks every context; the assist's blocks are not among them.
        let all = rig.d.dispatch(&[s("search"), s("(AMBER-HERON|COBALT-FINCH)-[0-9]"), s("--all")], &caller_with_context(scout)).await;
        let shown = dump(&all);
        assert!(shown.contains(PLAIN_TOKEN), "control: an ordinary context is searched: {shown}");
        assert!(!shown.contains(ASSIST_TOKEN), "search --all read the assist context: {shown}");
    }

    #[tokio::test]
    async fn fork_of_assist_is_private() {
        let rig = Rig::new(vec![]).await;
        let child = rig.child();
        // A fork or rotation of the assist is performed by the same internal
        // actor, and is no more public than its source.
        let copy = register_context(&rig.d, Some("assist-copy"), Some(child), rig.owner);
        let actor = rig.actor();
        rig.d.kernel_db().lock().update_performer(copy, Some(actor)).unwrap();
        let id = plant(&rig, copy, ASSIST_TOKEN);
        let scout = model_context(&rig, "scout");

        for argv in [
            vec![s("block"), s("read"), id.to_key()],
            vec![s("block"), s("list"), s("-c"), s("assist-copy")],
        ] {
            let result = rig.d.dispatch(&argv, &caller_with_context(scout)).await;
            let shown = dump(&result);
            assert!(matches!(result, KjResult::Err(_)) && !shown.contains(ASSIST_TOKEN), "{argv:?}: {shown}");
        }
    }


    #[tokio::test]
    async fn predicate_admits_only_the_owner_key_or_the_assist_turn() {
        use crate::runtime::console_assist::{OwnerUserKey, ReadAs, may_read_context};
        let rig = Rig::new(vec![]).await;
        let child = rig.child();
        let copy = register_context(&rig.d, Some("assist-copy"), Some(child), rig.owner);
        let actor = rig.actor();
        rig.d.kernel_db().lock().update_performer(copy, Some(actor)).unwrap();
        let plain = model_context(&rig, "plain-peer");
        let owner = || ReadAs::OwnerUserKey(OwnerUserKey::from_verified_user_key(rig.owner));
        let stranger = || ReadAs::OwnerUserKey(OwnerUserKey::from_verified_user_key(PrincipalId::new()));
        let db = rig.d.kernel_db().lock();

        // An ordinary context reads for anyone.
        for as_ in [ReadAs::Other, owner(), stranger(), ReadAs::KernelAssist(child)] {
            assert!(may_read_context(&db, plain, &as_).is_ok());
        }
        // An assist context and its copy read for the owner's key and the turn itself.
        for private in [child, copy] {
            assert!(may_read_context(&db, private, &ReadAs::Other).is_err(), "{private}: other");
            assert!(may_read_context(&db, private, &stranger()).is_err(), "{private}: another person's key");
            assert!(may_read_context(&db, private, &owner()).is_ok(), "{private}: the owner's key");
        }
        assert!(may_read_context(&db, child, &ReadAs::KernelAssist(child)).is_ok());
        assert!(may_read_context(&db, child, &ReadAs::KernelAssist(plain)).is_err(), "an assist turn does not read another context");
        assert!(may_read_context(&db, copy, &ReadAs::KernelAssist(child)).is_err(), "nor its copy");
    }

    /// A person's ordinary context: a stranger model performs it under the
    /// owner's root console, so the owner is its lineage root.
    fn owned_context(rig: &Rig, label: &str) -> ContextId {
        crate::kj::test_helpers::register_rooted_context(&rig.d, Some(label), PrincipalId::new())
    }

    fn key_of(person: PrincipalId) -> OwnerUserKey {
        OwnerUserKey::from_verified_user_key(person)
    }

    #[tokio::test]
    async fn input_is_admitted_only_for_the_lineage_roots_key() {
        let rig = Rig::new(vec![]).await;
        let plain = owned_context(&rig, "plain-owned");
        let db = rig.d.kernel_db().lock();
        assert_eq!(db.live_lineage_root(plain).unwrap(), Some(rig.owner), "the fixture's lineage root is the owner");
        assert!(may_input(&db, plain, &key_of(rig.owner)).is_ok(), "the owner types into their own context");
        assert!(may_input(&db, rig.console, &key_of(rig.owner)).is_ok(), "the owner types into their own console");
        for ctx in [plain, rig.console] {
            assert_eq!(may_input(&db, ctx, &key_of(PrincipalId::new())), Err(InputRefusal), "{ctx}: a stranger");
        }
    }

    #[tokio::test]
    async fn input_into_a_context_that_does_not_exist_is_refused_like_a_stranger() {
        let rig = Rig::new(vec![]).await;
        let db = rig.d.kernel_db().lock();
        assert_eq!(may_input(&db, ContextId::new(), &key_of(rig.owner)), Err(InputRefusal));
    }

    #[tokio::test]
    async fn assist_contexts_and_their_copies_take_no_input_even_from_the_owner() {
        let rig = Rig::new(vec![]).await;
        let child = rig.child();
        let copy = register_context(&rig.d, Some("assist-copy"), Some(child), rig.owner);
        let actor = rig.actor();
        rig.d.kernel_db().lock().update_performer(copy, Some(actor)).unwrap();
        let db = rig.d.kernel_db().lock();
        for private in [child, copy] {
            assert_eq!(may_input(&db, private, &key_of(rig.owner)), Err(InputRefusal), "{private}: the owner");
            assert_eq!(may_input(&db, private, &key_of(PrincipalId::new())), Err(InputRefusal), "{private}: a stranger");
        }
    }

    #[tokio::test]
    async fn a_lineage_rooted_at_a_model_console_fails_closed() {
        let rig = Rig::new(vec![]).await;
        // A legacy console: no supervisor, performed by a character that is not a root.
        let model = PrincipalId::new();
        let legacy = register_context(&rig.d, Some("legacy-console"), None, model);
        {
            let db = rig.d.kernel_db().lock();
            db.insert_character(&CharacterRow { rc_dir: Some("actor".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: model, name: "legacy-model".into(), created_at: 0, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false }).unwrap();
            db.assign_test_review(legacy, Some(model), None).unwrap();
            assert_eq!(db.live_lineage_root(legacy).unwrap(), None, "the fixture has no live root");
        }
        let db = rig.d.kernel_db().lock();
        for caller in [model, rig.owner] {
            assert_eq!(may_input(&db, legacy, &key_of(caller)), Err(InputRefusal), "{caller}");
        }
    }

    #[tokio::test]
    async fn a_missing_ancestor_or_a_supervisor_cycle_fails_closed() {
        let rig = Rig::new(vec![]).await;
        let orphan = owned_context(&rig, "orphan");
        let (a, b) = (owned_context(&rig, "loop-a"), owned_context(&rig, "loop-b"));
        let mut db = rig.d.kernel_db().lock();
        assert!(may_input(&db, orphan, &key_of(rig.owner)).is_ok(), "before the damage the owner types");
        let conn = db.conn_for_test_mut();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        let missing = ContextId::new();
        conn.execute("UPDATE contexts SET senpai_ctx = ?1 WHERE context_id = ?2",
            rusqlite::params![missing.as_bytes().to_vec(), orphan.as_bytes().to_vec()]).unwrap();
        for (from, to) in [(a, b), (b, a)] {
            conn.execute("UPDATE contexts SET senpai_ctx = ?1 WHERE context_id = ?2",
                rusqlite::params![to.as_bytes().to_vec(), from.as_bytes().to_vec()]).unwrap();
        }
        assert!(db.live_lineage_root(orphan).is_err(), "the fixture's chain is broken, not merely rootless");
        assert!(db.live_lineage_root(a).is_err(), "the fixture's chain loops");
        for ctx in [orphan, a, b] {
            assert_eq!(may_input(&db, ctx, &key_of(rig.owner)), Err(InputRefusal), "{ctx}");
        }
    }

    #[tokio::test]
    async fn a_database_error_refuses_input_even_for_the_owner() {
        let rig = Rig::new(vec![]).await;
        let plain = owned_context(&rig, "plain-owned");
        let mut db = rig.d.kernel_db().lock();
        db.conn_for_test_mut().execute_batch("ALTER TABLE console_assists RENAME TO console_assists_gone").unwrap();
        assert_eq!(may_input(&db, plain, &key_of(rig.owner)), Err(InputRefusal));
    }

    /// A model context under the owner's console, performed by a new character.
    fn seated_context(rig: &Rig, label: &str) -> (ContextId, PrincipalId) {
        let performer = PrincipalId::new();
        let ctx = crate::kj::test_helpers::register_rooted_context(&rig.d, Some(label), performer);
        let db = rig.d.kernel_db().lock();
        db.update_performer(ctx, Some(performer)).unwrap();
        assert_eq!(db.get_context(ctx).unwrap().unwrap().performer, Some(performer), "the fixture's performer");
        (ctx, performer)
    }

    #[tokio::test]
    async fn only_a_contexts_own_performer_holds_its_seat() {
        let rig = Rig::new(vec![]).await;
        let (ctx, performer) = seated_context(&rig, "seated");
        let (other, _) = seated_context(&rig, "seated-elsewhere");
        let db = rig.d.kernel_db().lock();
        let seat = own_seat(&db, ctx, performer).expect("the performer holds its own seat");
        assert_eq!((seat.principal(), seat.context()), (performer, ctx));
        assert!(own_seat(&db, other, performer).is_err(), "a character holds no other character's seat");
        assert!(own_seat(&db, ctx, PrincipalId::new()).is_err(), "a stranger holds no seat");
        assert!(own_seat(&db, ctx, rig.owner).is_err(), "the owner is not the performer; the owner's key is another path");
        assert!(own_seat(&db, ContextId::new(), performer).is_err(), "no such context");
    }

    #[tokio::test]
    async fn a_persons_console_and_an_archived_context_are_nobodys_seat() {
        let rig = Rig::new(vec![]).await;
        let (ctx, performer) = seated_context(&rig, "seated");
        let db = rig.d.kernel_db().lock();
        assert!(own_seat(&db, rig.console, rig.owner).is_err(), "a person performs their console; it is no agent's seat");
        assert!(own_seat(&db, ctx, performer).is_ok());
        assert!(db.archive_context(ctx).unwrap());
        assert!(own_seat(&db, ctx, performer).is_err(), "an archived context is nobody's seat");
    }

    #[tokio::test]
    async fn an_assist_context_and_its_copy_are_nobodys_seat() {
        let rig = Rig::new(vec![]).await;
        let child = rig.child();
        let copy = register_context(&rig.d, Some("assist-copy"), Some(child), rig.owner);
        let actor = rig.actor();
        rig.d.kernel_db().lock().update_performer(copy, Some(actor)).unwrap();
        let db = rig.d.kernel_db().lock();
        assert_eq!(db.get_context(child).unwrap().unwrap().performer, Some(actor), "the assist is performed by its actor");
        for private in [child, copy] {
            assert!(own_seat(&db, private, actor).is_err(), "{private}: the actor");
            assert!(own_seat(&db, private, rig.owner).is_err(), "{private}: the owner");
        }
    }

    #[tokio::test]
    async fn a_database_error_refuses_a_seat() {
        let rig = Rig::new(vec![]).await;
        let (ctx, performer) = seated_context(&rig, "seated");
        let mut db = rig.d.kernel_db().lock();
        db.conn_for_test_mut().execute_batch("ALTER TABLE console_assists RENAME TO console_assists_gone").unwrap();
        assert!(own_seat(&db, ctx, performer).is_err());
    }

    #[tokio::test]
    async fn db_error_fails_closed() {
        use crate::runtime::console_assist::{OwnerUserKey, ReadAs, may_read_context};
        let rig = Rig::new(vec![]).await;
        let child = rig.child();
        let plain = model_context(&rig, "plain-peer");
        let mut db = rig.d.kernel_db().lock();
        db.conn_for_test_mut().execute_batch("ALTER TABLE console_assists RENAME TO console_assists_gone").unwrap();
        // A context that cannot be classified is not served, whoever asks.
        let owner = ReadAs::OwnerUserKey(OwnerUserKey::from_verified_user_key(rig.owner));
        for ctx in [child, plain] {
            assert!(may_read_context(&db, ctx, &ReadAs::Other).is_err(), "{ctx}: other");
            assert!(may_read_context(&db, ctx, &owner).is_err(), "{ctx}: owner");
            assert!(may_read_context(&db, ctx, &ReadAs::KernelAssist(ctx)).is_err(), "{ctx}: assist turn");
        }
        assert!(db.console_private_contexts().is_err(), "the listing errors rather than answering empty");
    }
}

/// The body of a held console drift is private to its person's `user` key,
/// pending or rejected, and returns to ordinary visibility only after an
/// authorized release.
mod held_privacy {
    use super::*;
    use crate::runtime::console_assist::{HELD_PLACEHOLDER, OwnerUserKey, ReadAs, is_held_private, may_read_held};
    use kaijutsu_types::{BlockId, DriftKind};

    const PENDING: &str = "PENDING-BODY-1";
    const REJECTED: &str = "REJECTED-BODY-2";
    const RELEASED: &str = "RELEASED-BODY-3";

    struct Held {
        source: ContextId,
        pending: BlockId,
        rejected: BlockId,
        released: BlockId,
    }

    /// Three drifts held in the owner's console: one still pending, one the
    /// person rejected and one the person released.
    fn plant(rig: &Rig) -> Held {
        let source = register_context(&rig.d, Some("sender"), Some(rig.console), PrincipalId::new());
        let blocks = rig.kernel().blocks();
        if !blocks.contains(rig.console) {
            blocks.create_document(rig.console, crate::DocumentKind::Conversation, None).unwrap();
        }
        let sender = PrincipalId::new();
        let mut held = |text: &str| {
            blocks.insert_held_drift_block_as(rig.console, blocks.last_block_id(rig.console).as_ref(), text, source, None, DriftKind::Push, sender).unwrap()
        };
        let (pending, rejected, released) = (held(PENDING), held(REJECTED), held(RELEASED));
        open_ask(rig, &pending, source, PENDING, None);
        open_ask(rig, &rejected, source, REJECTED, Some(false));
        open_ask(rig, &released, source, RELEASED, Some(true));
        blocks.settle_held_drift(rig.console, &rejected, false).unwrap();
        blocks.settle_held_drift(rig.console, &released, true).unwrap();
        Held { source, pending, rejected, released }
    }

    /// The drift ask a delivery records for a held block, answered as given:
    /// `Some(true)` allows, `Some(false)` denies, `None` leaves it open.
    /// Returns its request id.
    fn open_ask(rig: &Rig, block: &BlockId, source: ContextId, body: &str, answer: Option<bool>) -> String {
        use approval_ledger::types::{NewAsk, NewOption, Origin};
        let db = rig.d.kernel_db().lock();
        let sender = PrincipalId::new();
        let ask = NewAsk {
            context_id: rig.console.as_bytes().to_vec(),
            actor_id: sender.as_bytes().to_vec(),
            reviewer_id: rig.owner.as_bytes().to_vec(),
            principal_id: sender.as_bytes().to_vec(),
            origin: Origin::Drift,
            instance: Some("builtin.kj".into()),
            tool: Some("drift".into()),
            hook_id: None,
            description: format!("push drift from {source}:\n{body}"),
            statements: vec![],
            authorized_label: None,
            rc_run_id: None,
            expires_at: None,
            options: vec![
                NewOption { option_id: "allow_once".into(), label: "Release to the model".into(), kind: "allow_once".into() },
                NewOption { option_id: "deny".into(), label: "Dismiss".into(), kind: "deny".into() },
            ],
            signals: vec![],
            cwd: None,
            exec_source: None,
            exec_stdin: None,
            continuation_epoch: None,
            env: vec![],
        };
        let request = db.create_approval_ask_recorded(&ask, false, |conn, request| {
            crate::kernel_db::record_approval_drift_block(conn, request, block)
        }).unwrap();
        if let Some(allow) = answer {
            let owner = rig.owner.as_bytes().to_vec();
            approval_ledger::decide::decide(db.conn_for_ledger(), &request, approval_ledger::decide::DecideInput {
                allow,
                decided_by: Some(approval_ledger::decide::Answerer { principal: &owner, context: None }),
                ..Default::default()
            }).unwrap();
        }
        request
    }

    fn snapshot(rig: &Rig, id: &BlockId) -> kaijutsu_types::BlockSnapshot {
        rig.kernel().blocks().get_block_snapshot(id.context_id, id).unwrap().unwrap()
    }

    fn owner_key(rig: &Rig) -> ReadAs {
        ReadAs::OwnerUserKey(OwnerUserKey::from_verified_user_key(rig.owner))
    }

    /// Only the owner's verified `user` key reads a pending or a rejected body.
    /// The assist turn, another person's key, anyone else and the reserved
    /// delegated-guardian seat do not; a released body is ordinary.
    #[tokio::test]
    async fn only_the_owners_user_key_reads_a_pending_or_rejected_body() {
        let rig = Rig::new(vec![]).await;
        let held = plant(&rig);
        let db = rig.d.kernel_db().lock();
        let stranger = ReadAs::OwnerUserKey(OwnerUserKey::from_verified_user_key(PrincipalId::new()));
        for (what, id) in [("pending", &held.pending), ("rejected", &held.rejected)] {
            let block = snapshot(&rig, id);
            assert!(is_held_private(Some(&db), id.context_id, &block), "{what}");
            assert!(may_read_held(&db, id.context_id, &block, &owner_key(&rig)), "{what}: the owner's user key");
            assert!(!may_read_held(&db, id.context_id, &block, &stranger), "{what}: another person's user key");
            assert!(!may_read_held(&db, id.context_id, &block, &ReadAs::Other), "{what}: other");
            assert!(!may_read_held(&db, id.context_id, &block, &ReadAs::KernelAssist(id.context_id)), "{what}: the console's own turn");
            assert!(!may_read_held(&db, id.context_id, &block, &ReadAs::DelegatedGuardian), "{what}: the reserved delegated seat denies");
        }
        let released = snapshot(&rig, &held.released);
        assert!(!is_held_private(Some(&db), held.released.context_id, &released));
        for as_ in [&owner_key(&rig), &stranger, &ReadAs::Other, &ReadAs::DelegatedGuardian] {
            assert!(may_read_held(&db, held.released.context_id, &released, as_), "a released drift is ordinary");
        }
    }

    /// A legacy model console has no person who owns it: nobody reads its held
    /// bodies, the owner's key included.
    #[tokio::test]
    async fn a_legacy_model_console_withholds_from_everyone() {
        let rig = Rig::new(vec![]).await;
        let legacy = register_context(&rig.d, Some("legacy-console"), None, rig.owner);
        let model = PrincipalId::new();
        {
            let db = rig.d.kernel_db().lock();
            db.insert_character(&CharacterRow { rc_dir: Some("actor".into()), console_ctx: Some(legacy), mcp_hub_ctx: None,
                principal_id: model, name: "legacy-model".into(), created_at: 0, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false }).unwrap();
        }
        rig.kernel().blocks().create_document(legacy, crate::DocumentKind::Conversation, None).unwrap();
        let id = rig.kernel().blocks().insert_held_drift_block_as(legacy, None, PENDING, rig.console, None, DriftKind::Push, model).unwrap();
        let block = snapshot(&rig, &id);
        let db = rig.d.kernel_db().lock();
        assert!(is_held_private(Some(&db), legacy, &block));
        assert!(!may_read_held(&db, legacy, &block, &owner_key(&rig)), "no person owns a legacy console");
    }

    /// An excluded drift outside a console is a person's curation, not a
    /// rejection, and stays ordinary.
    #[tokio::test]
    async fn an_excluded_drift_outside_a_console_stays_ordinary() {
        let rig = Rig::new(vec![]).await;
        let held = plant(&rig);
        let plain = register_context(&rig.d, Some("plain"), Some(rig.console), PrincipalId::new());
        rig.kernel().blocks().create_document(plain, crate::DocumentKind::Conversation, None).unwrap();
        let id = rig.kernel().blocks().insert_drift_block_as(plain, None, None, "curated away", held.source, None, DriftKind::Push, None).unwrap();
        rig.kernel().blocks().set_excluded(plain, &id, true).unwrap();
        let block = snapshot(&rig, &id);
        assert!(block.excluded && !is_held_private(Some(&rig.d.kernel_db().lock()), plain, &block));
        let read = rig.kernel().blocks().non_draft_snapshots(plain).unwrap();
        assert!(read.iter().any(|b| b.id == id && b.content == "curated away"));
    }

    /// Generic commands and model tools read through the non-draft helpers: a
    /// pending or rejected body reads as absent there; the raw store, which
    /// settling and replay use, still has it.
    #[tokio::test]
    async fn generic_reads_see_neither_a_pending_nor_a_rejected_drift() {
        let rig = Rig::new(vec![]).await;
        let held = plant(&rig);
        let blocks = rig.kernel().blocks();
        let visible = blocks.non_draft_snapshots(rig.console).unwrap();
        let text: String = visible.iter().map(|b| b.content.as_str()).collect::<Vec<_>>().join("|");
        assert!(!text.contains(PENDING) && !text.contains(REJECTED), "{text}");
        assert!(text.contains(RELEASED), "the released drift is ordinary: {text}");
        for id in [&held.pending, &held.rejected] {
            assert!(blocks.get_non_draft_snapshot(rig.console, id).unwrap().is_none());
        }
        assert!(blocks.get_non_draft_snapshot(rig.console, &held.released).unwrap().is_some());
        let raw = blocks.block_snapshots(rig.console).unwrap();
        assert!(raw.iter().any(|b| b.content == PENDING) && raw.iter().any(|b| b.content == REJECTED), "settling still sees them");
    }

    /// A copy never carries a held body: both fork paths leave them behind.
    #[tokio::test]
    async fn a_fork_never_copies_a_pending_or_rejected_drift() {
        let rig = Rig::new(vec![]).await;
        plant(&rig);
        let blocks = rig.kernel().blocks();
        let full = ContextId::new();
        blocks.fork_document(rig.console, full).unwrap();
        let filtered = ContextId::new();
        blocks.fork_document_filtered(rig.console, filtered, kaijutsu_types::now_millis(), &Default::default()).unwrap();
        for copy in [full, filtered] {
            let text: String = blocks.block_snapshots(copy).unwrap().iter().map(|b| b.content.clone()).collect::<Vec<_>>().join("|");
            assert!(!text.contains(PENDING) && !text.contains(REJECTED), "{copy}: {text}");
            assert!(text.contains(RELEASED), "{copy}: the released drift is ordinary: {text}");
        }
    }

    /// A dismissed drift cannot be put back in view by including it again, and a
    /// pending one still cannot.
    #[tokio::test]
    async fn a_dismissed_drift_cannot_be_included_again() {
        let rig = Rig::new(vec![]).await;
        let held = plant(&rig);
        let blocks = rig.kernel().blocks();
        for id in [&held.pending, &held.rejected] {
            assert!(blocks.set_excluded(rig.console, id, false).is_err(), "{id:?}");
            assert!(snapshot(&rig, id).excluded);
        }
    }

    /// A released drift an owner later excludes with `kj stage exclude` is
    /// ordinary curation: every reader sees it as before, and including it
    /// again works. Its ask was allowed, which is what tells it from a
    /// dismissed drift.
    #[tokio::test]
    async fn a_released_drift_later_excluded_stays_ordinary_and_can_be_included_again() {
        let rig = Rig::new(vec![]).await;
        let held = plant(&rig);
        let blocks = rig.kernel().blocks();
        blocks.set_excluded(rig.console, &held.released, true).unwrap();
        let block = snapshot(&rig, &held.released);
        assert!(block.excluded && block.status == Status::Done);
        {
            let db = rig.d.kernel_db().lock();
            assert!(!is_held_private(Some(&db), rig.console, &block), "a curated release is ordinary");
            for as_ in [&owner_key(&rig), &ReadAs::Other, &ReadAs::DelegatedGuardian] {
                assert!(may_read_held(&db, rig.console, &block, as_));
            }
        }
        let read = blocks.non_draft_snapshots(rig.console).unwrap();
        assert!(read.iter().any(|b| b.id == held.released && b.content == RELEASED), "{read:?}");
        blocks.set_excluded(rig.console, &held.released, false).unwrap();
        assert!(!snapshot(&rig, &held.released).excluded);
        // The dismissed one beside it still refuses.
        assert!(blocks.set_excluded(rig.console, &held.rejected, false).is_err());
    }

    /// Both outcomes keep their classification after the kernel restarts: the
    /// documents are loaded again from the database and the answer comes from
    /// the ledger's rows, not from anything held in memory.
    #[tokio::test]
    async fn both_outcomes_survive_a_restart() {
        let rig = Rig::new(vec![]).await;
        let held = plant(&rig);
        rig.kernel().blocks().set_excluded(rig.console, &held.released, true).unwrap();
        let reloaded = crate::block_store::BlockStore::with_db(
            rig.d.kernel_db().clone(), Default::default(), PrincipalId::system());
        reloaded.load_from_db().unwrap();
        let read = reloaded.non_draft_snapshots(rig.console).unwrap();
        let text: String = read.iter().map(|b| b.content.as_str()).collect::<Vec<_>>().join("|");
        assert!(!text.contains(PENDING) && !text.contains(REJECTED), "{text}");
        assert!(text.contains(RELEASED), "the curated release is ordinary after a restart: {text}");
        assert!(reloaded.set_excluded(rig.console, &held.rejected, false).is_err(), "the dismissal still refuses");
        reloaded.set_excluded(rig.console, &held.released, false).unwrap();
    }

    /// A row settled before the ask was recorded with its block (or whose ask
    /// ended any way but allowed) has no history that proves a release, so it
    /// stays private.
    #[tokio::test]
    async fn a_legacy_row_stays_private() {
        let rig = Rig::new(vec![]).await;
        let held = plant(&rig);
        let blocks = rig.kernel().blocks();
        let mut legacy = Vec::new();
        for text in ["LEGACY-NO-ASK", "LEGACY-ABANDONED"] {
            let id = blocks.insert_held_drift_block_as(rig.console, blocks.last_block_id(rig.console).as_ref(), text, held.source, None, DriftKind::Push, PrincipalId::new()).unwrap();
            legacy.push((text, id));
        }
        // The second has an ask that ended without an answer.
        let request = open_ask(&rig, &legacy[1].1, held.source, "LEGACY-ABANDONED", None);
        approval_ledger::decide::abandon(rig.d.kernel_db().lock().conn_for_ledger(), &request, Some("shutdown")).unwrap();
        for (_, id) in &legacy {
            // Settled as a release, as an older kernel did it: Done, included, then curated away.
            blocks.settle_held_drift(rig.console, id, true).unwrap();
            blocks.set_excluded(rig.console, id, true).unwrap();
        }
        let db = rig.d.kernel_db().lock();
        for (text, id) in &legacy {
            let block = snapshot(&rig, id);
            assert!(is_held_private(Some(&db), rig.console, &block), "{text}");
            assert!(!may_read_held(&db, rig.console, &block, &ReadAs::Other), "{text}");
            assert!(may_read_held(&db, rig.console, &block, &owner_key(&rig)), "{text}: the owner still reads it");
        }
        drop(db);
        assert!(blocks.set_excluded(rig.console, &legacy[0].1, false).is_err());
        let read = blocks.non_draft_snapshots(rig.console).unwrap();
        assert!(read.iter().all(|b| !b.content.starts_with("LEGACY")));
    }

    /// An unreadable ledger withholds rather than guessing a release.
    #[tokio::test]
    async fn an_unreadable_ledger_withholds_a_curated_drift() {
        let rig = Rig::new(vec![]).await;
        let held = plant(&rig);
        rig.kernel().blocks().set_excluded(rig.console, &held.released, true).unwrap();
        let block = snapshot(&rig, &held.released);
        let mut db = rig.d.kernel_db().lock();
        db.conn_for_test_mut().execute_batch("ALTER TABLE approval_drift_blocks RENAME TO approval_drift_blocks_gone").unwrap();
        assert!(is_held_private(Some(&db), rig.console, &block));
    }

    /// `kj` holds no key, so it never shows a held body, even to the owner; it
    /// says where the body can be read instead.
    #[tokio::test]
    async fn kj_says_where_a_held_body_can_be_read_and_shows_none() {
        use crate::runtime::console_assist::HELD_KJ_NOTE;
        let rig = Rig::new(vec![]).await;
        let held = plant(&rig);
        // The owner acts as herself: a live root, who keeps the house verbs.
        let owner = {
            let mut caller = caller_with_context(rig.console);
            caller.inv.principal_id = rig.owner;
            caller.inv.actor_id = rig.owner;
            caller
        };
        let mut said = String::new();
        for id in [&held.pending, &held.rejected] {
            for verb in ["read", "inspect", "cat"] {
                let result = rig.d.dispatch(&[s("block"), s(verb), id.to_key()], &owner).await;
                assert!(!result.is_ok(), "kj block {verb} read a held block: {}", result.message());
                assert!(result.message().contains(HELD_KJ_NOTE), "{verb}: {}", result.message());
                said += result.message();
            }
            let short = crate::kj::block::short_key(id);
            let result = rig.d.dispatch(&[s("block"), s("read"), short, s("-c"), rig.console.to_hex()], &owner).await;
            assert!(result.message().contains(HELD_KJ_NOTE), "short id: {}", result.message());
            said += result.message();
        }
        for argv in [
            vec![s("ledger"), s("list"), s("--status"), s("denied")],
            vec![s("ledger"), s("list")],
            vec![s("block"), s("list"), s("-c"), rig.console.to_hex()],
        ] {
            said += rig.d.dispatch(&argv, &owner).await.message();
        }
        let pending_ask = rig.d.kernel_db().lock().approval_for_drift_block(&held.pending).unwrap().unwrap();
        let rejected_ask = rig.d.kernel_db().lock().approval_for_drift_block(&held.rejected).unwrap().unwrap();
        for ask in [&pending_ask, &rejected_ask] {
            let shown = rig.d.dispatch(&[s("ledger"), s("show"), ask.clone()], &owner).await;
            assert!(shown.message().contains("held for its person's review; open it in the TUI or app with your user key"), "{}", shown.message());
            said += shown.message();
        }
        assert!(!said.contains(PENDING) && !said.contains(REJECTED), "{said}");
        // A released body is ordinary: read, not described.
        let read = rig.d.dispatch(&[s("block"), s("read"), held.released.to_key()], &owner).await;
        assert!(read.is_ok() && read.message().contains(RELEASED), "{}", read.message());
    }

    /// Nothing appends to or edits a held or dismissed drift: the change would
    /// publish text to a feed the body is withheld from. The store refuses
    /// every path, kj and the model tool included, and a released drift is
    /// edited as before.
    #[tokio::test]
    async fn a_held_drift_takes_no_text_edit() {
        let rig = Rig::new(vec![]).await;
        let held = plant(&rig);
        let blocks = rig.kernel().blocks();
        let mut events = rig.kernel().block_flows().subscribe("block.*");
        let owner = caller_with_context(rig.console);
        for id in [&held.pending, &held.rejected] {
            let before = snapshot(&rig, id).content;
            assert!(blocks.append_text(rig.console, id, "SUFFIX-1").is_err(), "{id:?}: append");
            assert!(blocks.edit_text(rig.console, id, 0, "SUFFIX-2", 0).is_err(), "{id:?}: edit");
            assert!(blocks.replace_text_as(rig.console, id, "SUFFIX-3", None).is_err(), "{id:?}: replace");
            let result = rig.d.dispatch(&[s("block"), s("append"), id.to_key(), s("SUFFIX-4")], &owner).await;
            assert!(!result.is_ok(), "kj block append: {}", result.message());
            assert_eq!(snapshot(&rig, id).content, before, "{id:?} changed");
        }
        while let Some(event) = events.try_recv() {
            assert!(!format!("{:?}", event.payload).contains("SUFFIX"), "an edit was published: {event:?}");
        }
        blocks.append_text(rig.console, &held.released, " more").unwrap();
        assert_eq!(snapshot(&rig, &held.released).content, format!("{RELEASED} more"));
    }

    /// Everything `kj wait` says, text and structured data, in one string.
    fn said(result: &KjResult) -> String {
        match result {
            KjResult::Ok { message, data, .. } => format!("{message}\n{}", data.as_ref().map(|d| d.to_string()).unwrap_or_default()),
            other => other.message().to_string(),
        }
    }

    /// `kj wait <console> --include all` is read by its owner and by a
    /// stranger; neither sees a pending or dismissed body, in the message or
    /// in `.data`, and the released one reads as before.
    #[tokio::test]
    async fn kj_wait_tail_carries_no_held_body() {
        let rig = Rig::new(vec![]).await;
        plant(&rig);
        let stranger = register_context(&rig.d, Some("stranger"), None, PrincipalId::new());
        let target = rig.console.to_hex();
        for (who, caller) in [("owner", caller_with_context(rig.console)), ("stranger", caller_with_context(stranger))] {
            let result = rig.d.dispatch(&[s("wait"), target.clone(), s("--include"), s("all"), s("--timeout"), s("0")], &caller).await;
            let text = said(&result);
            assert!(!text.contains(PENDING) && !text.contains(REJECTED), "{who}: {text}");
            assert!(text.contains(RELEASED), "{who}: the released drift is ordinary: {text}");
        }
    }

    /// `kj wait --ask` on a drift ask states no drift body in `.data.state` or
    /// the message, whatever the ask's state; a released one is still redacted
    /// only where its block is private.
    #[tokio::test]
    async fn kj_wait_ask_states_no_held_body() {
        let rig = Rig::new(vec![]).await;
        let held = plant(&rig);
        let owner = caller_with_context(rig.console);
        for (id, body) in [(&held.pending, PENDING), (&held.rejected, REJECTED)] {
            let ask = rig.d.kernel_db().lock().approval_for_drift_block(id).unwrap().unwrap();
            let result = rig.d.dispatch(&[s("wait"), s("--ask"), ask, s("--timeout"), s("0")], &owner).await;
            assert!(result.is_ok(), "{}", result.message());
            let text = said(&result);
            assert!(!text.contains(body), "{text}");
            assert!(text.contains(crate::runtime::console_assist::HELD_KJ_PLACEHOLDER), "{text}");
        }
        let ask = rig.d.kernel_db().lock().approval_for_drift_block(&held.released).unwrap().unwrap();
        let result = rig.d.dispatch(&[s("wait"), s("--ask"), ask, s("--timeout"), s("0")], &owner).await;
        assert!(said(&result).contains(RELEASED), "a released drift's ask is ordinary: {}", said(&result));
    }

    /// A context wait that ends on a held-drift ask the waiter reviews
    /// redacts the ask's description.
    #[tokio::test]
    async fn a_context_wait_ending_on_a_drift_ask_redacts_it() {
        let rig = Rig::new(vec![]).await;
        let source = register_context(&rig.d, Some("sender"), Some(rig.console), PrincipalId::new());
        let blocks = rig.kernel().blocks();
        blocks.create_document(rig.console, crate::DocumentKind::Conversation, None).unwrap();
        let held = blocks.insert_held_drift_block_as(rig.console, None, PENDING, source, None, kaijutsu_types::DriftKind::Push, PrincipalId::new()).unwrap();
        let owner = caller_with_context(rig.console);
        // The ask names the waiter as its reviewer, as the lane's ask names a director.
        {
            let mut ask = held_ask_for(&rig, &held, source, owner.inv.actor_id);
            ask.reviewer_id = owner.inv.actor_id.as_bytes().to_vec();
            let db = rig.d.kernel_db().lock();
            db.create_approval_ask_recorded(&ask, false, |conn, request| {
                crate::kernel_db::record_approval_drift_block(conn, request, &held)
            }).unwrap();
        }
        let result = rig.d.dispatch(&[s("wait"), s("--timeout"), s("5")], &owner).await;
        let text = said(&result);
        assert!(text.contains("ask for you"), "the wait ended on the ask: {text}");
        assert!(!text.contains(PENDING), "{text}");
    }

    fn held_ask_for(rig: &Rig, _block: &BlockId, source: ContextId, reviewer: PrincipalId) -> approval_ledger::types::NewAsk {
        let sender = PrincipalId::new();
        approval_ledger::types::NewAsk {
            context_id: rig.console.as_bytes().to_vec(),
            actor_id: sender.as_bytes().to_vec(),
            reviewer_id: reviewer.as_bytes().to_vec(),
            principal_id: sender.as_bytes().to_vec(),
            origin: approval_ledger::types::Origin::Drift,
            instance: Some("builtin.kj".into()),
            tool: Some("drift".into()),
            hook_id: None,
            description: format!("push drift from {source}:\n{PENDING}"),
            statements: vec![], authorized_label: None, rc_run_id: None, expires_at: None,
            options: vec![], signals: vec![], cwd: None, exec_source: None, exec_stdin: None,
            continuation_epoch: None, env: vec![],
        }
    }

    /// A dismissed drift stays private after its console is no longer one
    /// (`--no-console`), and an allowed ask whose block is still pending stays
    /// private: the decision comes first, the block settles after.
    #[tokio::test]
    async fn a_dismissed_drift_stays_private_when_its_context_stops_being_a_console() {
        let rig = Rig::new(vec![]).await;
        let held = plant(&rig);
        let allowed_unsettled = {
            let blocks = rig.kernel().blocks();
            let id = blocks.insert_held_drift_block_as(rig.console, blocks.last_block_id(rig.console).as_ref(), "ALLOWED-UNSETTLED-BODY", held.source, None, DriftKind::Push, PrincipalId::new()).unwrap();
            open_ask(&rig, &id, held.source, "ALLOWED-UNSETTLED-BODY", Some(true));
            id
        };
        rig.d.kernel_db().lock().set_character_root_ctx(rig.owner, None).unwrap();
        {
            let db = rig.d.kernel_db().lock();
            let facts = db.context_facts(rig.console).unwrap();
            assert!(!facts.is_root_console && !facts.is_console, "the context is no longer a console");
            for (what, id) in [("dismissed", &held.rejected), ("allowed but unsettled", &allowed_unsettled), ("pending", &held.pending)] {
                assert!(is_held_private(Some(&db), rig.console, &snapshot(&rig, id)), "{what}");
            }
            assert!(!is_held_private(Some(&db), rig.console, &snapshot(&rig, &held.released)), "released stays ordinary");
        }
        let owner = caller_with_context(rig.console);
        let mut text = String::new();
        let ask = rig.d.kernel_db().lock().approval_for_drift_block(&held.rejected).unwrap().unwrap();
        text += &rig.d.dispatch(&[s("ledger"), s("show"), ask], &owner).await.message();
        text += &rig.d.dispatch(&[s("block"), s("read"), held.rejected.to_key()], &owner).await.message();
        text += &rig.d.dispatch(&[s("block"), s("list"), s("-c"), rig.console.to_hex()], &owner).await.message();
        assert!(!text.contains(REJECTED) && !text.contains("ALLOWED-UNSETTLED-BODY"), "{text}");
    }

    /// The ledger read fails closed: with the table gone a dismissed drift is
    /// private even in a context that is no longer a console.
    #[tokio::test]
    async fn an_unreadable_ledger_withholds_a_dismissed_drift_outside_a_console() {
        let rig = Rig::new(vec![]).await;
        let held = plant(&rig);
        rig.d.kernel_db().lock().set_character_root_ctx(rig.owner, None).unwrap();
        let block = snapshot(&rig, &held.rejected);
        let mut db = rig.d.kernel_db().lock();
        db.conn_for_test_mut().execute_batch("ALTER TABLE approval_drift_blocks RENAME TO approval_drift_blocks_gone").unwrap();
        assert!(is_held_private(Some(&db), rig.console, &block));
    }

    /// A transcript that leaves the kernel, such as a council judge's, carries
    /// no pending or dismissed body, and the released one as before.
    #[tokio::test]
    async fn an_outbound_transcript_carries_no_held_body() {
        let rig = Rig::new(vec![]).await;
        plant(&rig);
        let blocks = rig.kernel().blocks().block_snapshots_without_held(rig.console).unwrap();
        let text: String = blocks.iter().map(|b| b.content.as_str()).collect::<Vec<_>>().join("|");
        assert!(!text.contains(PENDING) && !text.contains(REJECTED), "{text}");
        assert!(text.contains(RELEASED), "{text}");
    }

    /// The semantic index reads a context through the block source it is
    /// given, which is the non-draft read: no held or dismissed body is ever
    /// embedded, so no search result, neighbour or synthesized preview can
    /// derive from one. The embedder here records every text it is handed.
    #[tokio::test]
    async fn the_semantic_index_never_embeds_a_held_body() {
        use async_trait::async_trait;
        use kaijutsu_index::{BlockSource, Embedder, EmbeddingPurpose, IndexConfig, IndexError, SemanticIndex};
        struct Recording(Arc<parking_lot::Mutex<Vec<String>>>);
        #[async_trait]
        impl Embedder for Recording {
            fn model_name(&self) -> &str { "recording" }
            fn revision(&self) -> &str { "1" }
            fn dimensions(&self) -> usize { 4 }
            async fn embed_batch(&self, texts: &[&str], _purpose: EmbeddingPurpose) -> Result<Vec<Vec<f32>>, IndexError> {
                self.0.lock().extend(texts.iter().map(|text| text.to_string()));
                Ok(texts.iter().map(|_| vec![0.5, 0.5, 0.5, 0.5]).collect())
            }
        }
        let rig = Rig::new(vec![]).await;
        plant(&rig);
        let embedded = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let source = Arc::new(crate::runtime::synthesis::BlockStoreSource(rig.kernel().blocks().clone()));
        let blocks = source.block_snapshots(rig.console).unwrap();
        // The synthesis behind previews, gists and keywords reads drift blocks;
        // the index proper reads only text.
        let synthesis = crate::runtime::synthesis::run_synthesis(rig.console, Arc::new(Recording(embedded.clone())), source.clone()).await;
        let seen = embedded.lock().join("|");
        assert!(seen.contains(RELEASED), "synthesis embeds ordinary drifts: {seen:?} ({synthesis:?})");
        assert!(!seen.contains(PENDING) && !seen.contains(REJECTED), "a held body was embedded: {seen:?}");
        assert!(!format!("{synthesis:?}").contains(PENDING) && !format!("{synthesis:?}").contains(REJECTED));
        let dir = tempfile::tempdir().unwrap();
        let index = SemanticIndex::new(IndexConfig::new(4, 16 * 1024, dir.path()), Box::new(Recording(embedded.clone()))).unwrap();
        index.index_context(rig.console, &blocks).await.unwrap();
        assert!(!embedded.lock().join("|").contains(PENDING));
        let found = index.search("anything", 10).await.unwrap();
        assert!(!format!("{found:?}").contains(PENDING));
    }

    /// No request to a model carries a pending or a rejected body.
    #[tokio::test]
    async fn no_model_request_carries_a_pending_or_rejected_drift() {
        let rig = Rig::new(vec![]).await;
        plant(&rig);
        let all = rig.kernel().blocks().block_snapshots(rig.console).unwrap();
        let messages = format!("{:?}", crate::llm::hydrate_from_blocks(&all));
        assert!(!messages.contains(PENDING) && !messages.contains(REJECTED), "{messages}");
        assert!(messages.contains(RELEASED), "the released drift reaches the model as before: {messages}");
        let placeholder = HELD_PLACEHOLDER;
        assert!(!messages.contains(placeholder));
    }
}

fn refusal_asks_of(rig: &Rig, ctx: ContextId) -> Vec<approval_ledger::types::ApprovalRow> {
    let db = rig.d.kernel_db().lock();
    let mut rows = approval_ledger::ask::list_pending(db.conn_for_ledger()).unwrap();
    rows.retain(|row| row.origin == approval_ledger::types::Origin::Refusal && row.context_id == ctx.as_bytes());
    rows
}

/// The provider declines an assist turn. Nothing is published about it: no
/// ask names the private context, the turn ends refused with its error in
/// the context, and nothing is left running or waiting.
#[tokio::test]
async fn a_provider_refusal_in_an_assist_turn_opens_no_ask_and_ends_cleanly() {
    let refusal = StreamEvent::Error(StreamError::new(StreamErrorKind::Unknown("cyber_policy".into()), "declined"));
    let rig = Rig::new(vec![vec![refusal], text_reply("RETRIED")]).await;
    let child = rig.child();
    submit(rig.kernel(), rig.origin(), rig.console, "help").await.unwrap();
    rig.settle(child).await;

    assert!(refusal_asks_of(&rig, child).is_empty(), "a private context's refusal opens no ask");
    {
        let db = rig.d.kernel_db().lock();
        assert!(db.last_turn_was_refused(child).unwrap(), "the turn's record says refused");
        let unsettled = approval_ledger::ask::list_unresolved_for_context(db.conn_for_ledger(), child.as_bytes()).unwrap();
        assert!(unsettled.is_empty(), "nothing waits on the assist context: {unsettled:?}");
    }
    let blocks = rig.texts(child);
    assert!(blocks.iter().any(|(_, kind, status, _)| *kind == BlockKind::Error || *status == Status::Error),
        "the refusal is recorded in the context: {blocks:?}");
    assert!(!blocks.iter().any(|(.., text)| text.contains("RETRIED")), "the request was not sent again: {blocks:?}");
    assert!(!rig.kernel().turn_in_flight(child));
    let state = status(rig.kernel(), rig.owner, rig.console).unwrap();
    assert!(!matches!(state, AssistState::Responding { .. }), "the live status settled: {state:?}");

    // The owner's next assisted submit still runs, as after any ended turn.
    submit(rig.kernel(), rig.origin(), rig.console, "again").await.unwrap();
    rig.settle(child).await;
    assert!(rig.texts(child).iter().any(|(.., text)| text.contains("RETRIED")), "the owner can submit again");
}

/// An ask a kernel from before this rule opened for an assist context: the
/// refused turn's record and its pending ask, as the older code wrote them.
fn legacy_refusal_ask(rig: &Rig, child: ContextId) -> String {
    let actor = rig.actor();
    let turn = kaijutsu_types::TurnId::new();
    {
        let db = rig.d.kernel_db().lock();
        db.begin_turn(&crate::TurnStart { turn_id: turn, context_id: child, performer: actor, role: "model".into(),
            provider: "mock".into(), model: "mock-model".into(), started_at: 1_000 }).unwrap();
        db.finish_turn(turn, 1_001, "refused").unwrap();
    }
    rig.seed(child);
    rig.kernel().insert_refusal_ask_unchecked(child, turn).unwrap().expect("the older kernel opened an ask")
}

/// A pending refusal ask on an assist context, from before this rule, shows a
/// reader who is not the owner nothing of the context; the owner's key reads it.
#[tokio::test]
async fn a_legacy_refusal_ask_on_an_assist_context_is_hidden_from_everyone_but_its_owner() {
    use kaijutsu_types::AskFilter;
    let rig = Rig::new(replies()).await;
    let child = rig.child();
    let id = legacy_refusal_ask(&rig, child);

    let mut listing = crate::ledger_view::list_asks(&rig.d.kernel_db().lock(), &AskFilter::default()).unwrap();
    let mut summary = listing.asks.drain(..).find(|ask| ask.request_id == id).expect("the ledger lists it");
    let stranger = ReadAs::Other;
    rig.kernel().conceal_ask_body(&mut summary, &stranger);
    assert_eq!(summary.context_id, None, "the context id is withheld");
    assert!(summary.performer.is_none() && summary.requester.is_none() && summary.reviewer.is_none() && summary.lineage_root.is_none(),
        "no principal is named: {summary:?}");
    assert!(!summary.description.contains("declined"), "{}", summary.description);

    let mut owned = crate::ledger_view::get_ask(&rig.d.kernel_db().lock(), &id).unwrap().unwrap().summary;
    rig.kernel().conceal_ask_body(&mut owned, &ReadAs::OwnerUserKey(OwnerUserKey::from_verified_user_key(rig.owner)));
    assert_eq!(owned.context_id, Some(child), "the owner's user key reads it");

    // `kj` reads as no key at all: its list and show carry no trace of it.
    let caller = caller_with_context(rig.console);
    let listed = rig.d.dispatch(&[s("ledger"), s("list"), s("--origin"), s("refusal")], &caller).await;
    let shown = rig.d.dispatch(&[s("ledger"), s("show"), id.clone()], &caller).await;
    let name = rig.d.kernel_db().lock().context_name(child);
    for text in [listed.message(), shown.message()] {
        assert!(!text.contains(&child.to_string()) && !text.contains(&child.short()) && !text.contains(&name),
            "kj names the private context: {text}");
    }
}

/// Allowing a pending refusal ask on an assist context, whoever allows it,
/// resumes no turn there: the answer is spent, the context stays held, and
/// nothing waits or runs.
#[tokio::test]
async fn allowing_a_legacy_refusal_ask_on_an_assist_context_resumes_nothing() {
    let rig = Rig::new(replies()).await;
    let child = rig.child();
    let id = legacy_refusal_ask(&rig, child);
    let reviewer = {
        let row = rig.d.kernel_db().lock().get_approval(&id).unwrap().unwrap();
        PrincipalId::try_from_slice(row.reviewer_id.as_deref().expect("a reviewer")).unwrap()
    };
    let mut turns = rig.kernel().turn_flows().subscribe("turn.requested");
    let mark = rig.mark(child);

    crate::kj::ledger::decide_ask(rig.kernel(), reviewer, Some(rig.console), &id, kaijutsu_types::AskVerdict::Allow, None, false)
        .expect("the ledger records the allow");
    rig.kernel().settle_refusal_answer(&id, true).expect("the answer settles without a resume");
    rig.assert_untouched(child, &mark, "an allowed legacy refusal ask").await;

    assert!(turns.try_recv().is_none(), "no turn was requested");
    assert!(!rig.kernel().turn_in_flight(child));
    assert!(rig.kernel().refusal_hold(child).is_err(), "the context is still held");
    assert!(rig.d.kernel_db().lock().ask_redeemed(&id).unwrap(), "the answer is spent, so nothing waits");
    assert!(refusal_asks_of(&rig, child).is_empty());
}
