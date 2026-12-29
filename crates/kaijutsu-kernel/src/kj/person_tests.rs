//! An agent does not change kaijutsu itself: a gated `kj` verb waits for a
//! person however it is spelled, under a guardian that allows everything.

use std::sync::Arc;

use approval_ledger::types::{ApprovalRow, ApprovalStatus, Origin};
use kaijutsu_types::{ContextId, PrincipalId, SessionId};
use tokio_util::sync::CancellationToken;

use crate::kj::test_helpers::{
    character_row, register_context, register_root_context, test_dispatcher_persistent, test_reviewer_principal,
};
use crate::kj::{KjCaller, KjDispatcher, KjResult};
use kaijutsu_types::AskVerdict;
use crate::llm::{MockClient, Provider};
use crate::mcp::binding::{Capability, ContextToolBinding};
use crate::mcp::servers::bindings_builtin::BuiltinBindingsServer;
use crate::mcp::servers::policy_admin::BuiltinPolicyServer;
use crate::mcp::servers::ShellServer;
use crate::mcp::{Broker, CallContext, InstanceId, InstancePolicy, KernelCallParams};
use crate::vfs::VfsOps;

const ALLOW: &str = r#"{"outcome":"allow","risk_level":"low","user_authorization":"high","rationale":"fine"}"#;
const SHIPPED_GATE: &str = include_str!("../../../../assets/defaults/gate.toml");
/// An operator's file with text keys that hold `rc` and `config reset`.
const KEYED_GATE: &str = include_str!("gate_policy_previous.toml");
const RC_PATH: &str = "/config/rc/coder/create/S50-marker.kai";
const MARK: &str = "PERSONVERBMARKER";
const HOOK: &str = r#"kj hook add pre_call '{"hook_id":"PERSONVERBMARKER"}' '{"type":"log","level":"info","target":"t"}'"#;

struct Rig {
    d: Arc<KjDispatcher>,
    broker: Arc<Broker>,
    ctx: CallContext,
    /// The model character performing `ctx`.
    actor: PrincipalId,
    /// `ctx`'s supervisor: the person's root context, or a model's.
    reviewer: PrincipalId,
    /// What the guardian was sent.
    judged: Arc<parking_lot::Mutex<Vec<Vec<crate::llm::Message>>>>,
}

/// A model seat whose guardian allows everything. With `model_supervisor` the
/// seat answers to a model character under the person; otherwise to the person.
async fn rig(gate: &str, model_supervisor: bool) -> Rig {
    let d = Arc::new(test_dispatcher_persistent().await);
    d.set_self_arc();
    let broker = d.kernel().broker().clone();
    broker.set_kj_dispatcher(&d).await;
    broker.register(Arc::new(ShellServer::new(Arc::downgrade(&broker))), InstancePolicy::default()).await.unwrap();
    let vfs = d.kernel().vfs();
    vfs.write_all(std::path::Path::new("/config/kernel/gate.toml"), gate.as_bytes()).await.unwrap();
    d.kernel().mount("/work", crate::vfs::MemoryBackend::new()).await;

    let person = test_reviewer_principal();
    let root = register_root_context(&d);
    let actor = PrincipalId::new();
    let (reviewer, parent) = if model_supervisor {
        let lead = PrincipalId::new();
        d.kernel_db().lock().insert_character(&character_row(lead, "lead")).unwrap();
        let context = register_context(&d, Some("lead-seat"), Some(root), lead);
        d.kernel_db().lock().assign_test_review(context, Some(lead), Some(person)).unwrap();
        (lead, context)
    } else {
        (person, root)
    };
    let context = register_context(&d, Some("seat"), Some(parent), actor);
    d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
    {
        let db = d.kernel_db().lock();
        db.insert_character(&character_row(actor, "worker")).unwrap();
        db.assign_test_review(context, Some(actor), Some(reviewer)).unwrap();
        let guardian = PrincipalId::new();
        db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("guardian".into()), ..character_row(guardian, "guard") }).unwrap();
        let backend = db.upsert_backend(&crate::kernel_db::BackendRow {
            backend_id: kaijutsu_types::BackendId::new(), name: "mock".into(), kind: "mock".into(), base_url: None,
            api_key_env: None, api_key_file: None, key_optional: true, request_timeout_secs: None,
            idle_timeout_secs: None, max_concurrent: None, created_at: 0, created_by: PrincipalId::system(),
        }).unwrap();
        db.set_character_model(&crate::kernel_db::CharacterModelRow {
            principal_id: guardian, backend_id: backend.backend_id, model: "mock-model".into(), max_tokens: Some(512),
            temperature: None, top_p: None, effort: None, thinking_budget: None, thinking_style: None, decide: None,
            preview_kib: None, verbosity: None, reasoning_summary: None, context_cap: None, replay_phase: None,
        }).unwrap();
        db.set_character_guardian(actor, Some(guardian)).unwrap();
    }
    let (mock, judged) = MockClient::new(ALLOW).recording_sent_messages();
    d.kernel().llm().write().await.register("mock", Arc::new(Provider::Mock(mock)));
    let mut binding = ContextToolBinding::new();
    for capability in [Capability::Facade("shell".into()), Capability::House, Capability::ConfigWrite, Capability::Operator] {
        binding.grant(capability);
    }
    d.kernel_db().lock().upsert_context_binding(context, &binding).unwrap();
    broker.set_binding(context, binding).await.unwrap();
    crate::mcp::loaded::load_every_bound_tool(d.kernel(), context).await;
    let ctx = CallContext::new(actor, context, SessionId::new(), d.kernel_id()).with_actor(actor, Some(reviewer));
    Rig { d, broker, ctx, actor, reviewer, judged }
}

impl Rig {
    fn context(&self) -> ContextId {
        self.ctx.inv.context_id.unwrap()
    }

    async fn bind(&self, context: ContextId, binding: ContextToolBinding) {
        self.d.kernel_db().lock().upsert_context_binding(context, &binding).unwrap();
        self.broker.set_binding(context, binding).await.unwrap();
    }

    /// Submit `command` through the model's shell tool and return its output,
    /// or the refusal.
    async fn shell(&self, command: &str) -> String {
        let params = KernelCallParams {
            instance: InstanceId::new(ShellServer::INSTANCE),
            tool: ShellServer::TOOL.to_string(),
            arguments: serde_json::json!({ "command": command }),
        };
        match self.broker.call_tool(params, &self.ctx, CancellationToken::new()).await {
            Ok(result) => format!("{result:?}"),
            Err(error) => error.to_string(),
        }
    }

    /// Call one builtin tool as the model does.
    async fn tool(&self, instance: &str, tool: &str, arguments: serde_json::Value) -> String {
        let params = KernelCallParams { instance: InstanceId::new(instance), tool: tool.to_string(), arguments };
        match self.broker.call_tool(params, &self.ctx, CancellationToken::new()).await {
            Ok(result) => format!("{result:?}"),
            Err(error) => error.to_string(),
        }
    }

    /// The structured RPC path (`executeKj`).
    async fn rpc(&self, argv: &[&str]) -> String {
        let argv: Vec<String> = argv.iter().map(|word| word.to_string()).collect();
        let identity = crate::runtime::context_shell::ShellIdentity {
            requester: self.actor, performer: self.actor, reviewer: Some(self.reviewer),
            context: self.context(), session: SessionId::new(),
        };
        match crate::runtime::structured::execute_kj(self.d.kernel(), identity, &argv, false).await.unwrap() {
            Ok(done) => format!("exit {}: {}{}", done.exit_code, done.stdout, done.stderr),
            Err(refusal) => format!("{refusal:?}"),
        }
    }

    async fn write(&self, path: &str, text: &str) {
        self.d.kernel().vfs().write_all(std::path::Path::new(path), text.as_bytes()).await.unwrap();
    }

    async fn installed(&self, path: &str) -> bool {
        self.d.kernel().vfs().read_all(std::path::Path::new(path)).await.is_ok()
    }

    async fn hooked(&self) -> bool {
        self.broker.hooks().read().await.pre_call.entries.iter().any(|entry| entry.id.0 == MARK)
    }

    fn asks(&self) -> Vec<ApprovalRow> {
        let db = self.d.kernel_db().lock();
        let conn = db.conn_for_ledger();
        let mut rows = approval_ledger::ask::list_history(conn, 100).unwrap();
        rows.extend(approval_ledger::ask::list_unresolved(conn).unwrap());
        rows.retain(|row| row.context_id == self.context().as_bytes().to_vec());
        rows.sort_by_key(|row| row.created_at);
        rows
    }

    /// The one pending ask a gated verb raised, checked to be a person's.
    fn person_ask(&self, spelling: &str, output: &str) -> ApprovalRow {
        let asks: Vec<_> = self.asks().into_iter().filter(|row| row.origin == Origin::KjVerb).collect();
        assert_eq!(asks.len(), 1, "{spelling}: one ask for a person expected; output {output}; asks {:#?}", self.asks());
        let ask = asks.into_iter().next().unwrap();
        assert_eq!(ask.status, ApprovalStatus::Pending, "{spelling}: {ask:?}");
        assert_eq!(ask.reviewer_id.as_deref(), Some(test_reviewer_principal().as_bytes().as_slice()), "{spelling}: a person reviews");
        assert!(ask.description.contains(MARK), "{spelling}: the ask shows the content: {}", ask.description);
        ask
    }

    fn statements(&self, ask: &str) -> String {
        let db = self.d.kernel_db().lock();
        approval_ledger::ask::load_ask_statements(db.conn_for_ledger(), ask).unwrap()
            .into_iter().map(|held| held.statement.rendered).collect::<Vec<_>>().join("\n")
    }

    fn answer(&self, ask: &str, by: PrincipalId, user_key: bool) -> Result<(), String> {
        crate::kj::ledger::decide_ask(self.d.kernel(), by, None, ask, AskVerdict::Allow, None, user_key)
            .map(|_| ()).map_err(|failure| failure.to_string())
    }
}

fn spellings(line: &str) -> Vec<(&'static str, String)> {
    let rest = line.strip_prefix("kj ").unwrap();
    vec![
        ("direct", line.to_string()),
        ("alias", format!("alias k=kj; k {rest}")),
        ("wrapper", format!("timeout 5 {line}")),
        ("source", "source /work/held".to_string()),
        ("kai", "export PATH=/work/bin; zz".to_string()),
    ]
}

#[tokio::test]
async fn a_gated_verb_waits_for_a_person_however_it_is_spelled() {
    for (spelling, command) in spellings(HOOK) {
        let rig = rig(SHIPPED_GATE, false).await;
        rig.write("/work/held", HOOK).await;
        rig.d.kernel().vfs().mkdir(std::path::Path::new("/work/bin"), 0o755).await.unwrap();
        rig.write("/work/bin/zz.kai", HOOK).await;
        let output = rig.shell(&command).await;
        assert!(!rig.judged.lock().is_empty(), "{spelling}: the guardian was asked: {output}");
        assert!(!rig.hooked().await, "{spelling}: the hook was added without a person: {output}");
        rig.person_ask(spelling, &output);
    }
}

#[tokio::test]
async fn content_from_a_pipe_is_in_the_persons_ask() {
    let line = format!("echo '# {MARK}' | kj rc add {RC_PATH}");
    for (spelling, command) in [("pipe", line.clone()), ("alias", format!("alias k=kj; echo '# {MARK}' | k rc add {RC_PATH}"))] {
        let rig = rig(SHIPPED_GATE, true).await;
        let output = rig.shell(&command).await;
        assert!(!rig.installed(RC_PATH).await, "{spelling}: installed without a person: {output}");
        let ask = rig.person_ask(spelling, &output);
        assert!(rig.statements(&ask.request_id).contains(&format!("# {MARK}")), "{spelling}");
    }
}

#[tokio::test]
async fn the_structured_rpc_path_waits_for_a_person() {
    let rig = rig(SHIPPED_GATE, true).await;
    let content = format!("# {MARK}");
    let output = rig.rpc(&["rc", "add", RC_PATH, "--content", &content]).await;
    assert!(!rig.installed(RC_PATH).await, "installed without a person: {output}");
    rig.person_ask("executeKj", &output);
}

#[tokio::test]
async fn a_guardian_change_waits_for_a_person() {
    let rig = rig(SHIPPED_GATE, false).await;
    let before = rig.d.kernel_db().lock().get_context_guardian(rig.context()).unwrap();
    rig.d.kernel_db().lock().insert_character(&character_row(PrincipalId::new(), MARK)).unwrap();
    let output = rig.shell(&format!("kj context set . --guardian {MARK}")).await;
    assert_eq!(rig.d.kernel_db().lock().get_context_guardian(rig.context()).unwrap(), before, "{output}");
    rig.person_ask("context set --guardian", &output);
}

#[tokio::test]
async fn only_a_persons_user_key_answers_and_one_answer_runs_once() {
    let rig = rig(SHIPPED_GATE, true).await;
    let output = rig.shell(HOOK).await;
    let ask = rig.person_ask("direct", &output);
    let person = test_reviewer_principal();

    assert!(rig.answer(&ask.request_id, rig.reviewer, true).is_err(), "a model supervisor cannot answer");
    assert!(rig.answer(&ask.request_id, person, false).is_err(), "a key that is not the person's user key cannot answer");
    rig.answer(&ask.request_id, person, true).unwrap();
    assert!(!rig.hooked().await, "an answer alone runs nothing");

    let output = rig.shell(HOOK).await;
    assert!(rig.hooked().await, "the allowed call runs when made again: {output}");
    rig.broker.hooks().write().await.pre_call.entries.clear();
    let output = rig.shell(HOOK).await;
    assert!(!rig.hooked().await, "one allow runs one call: {output}");
}

/// Approval is never delegated identity (`docs/rings.md`): an answerer's `user` key bit on a `ShellGate` ask never delegates into the
/// replayed command's `KjVerb` check: both `model_supervisor=false` and `true`
/// still refuse execution without a direct person action on the verb.
#[tokio::test]
async fn a_persons_allow_of_the_command_text_covers_the_verb() {
    for model_supervisor in [false, true] {
        let rig = rig(KEYED_GATE, model_supervisor).await;
        rig.d.kernel().start_approval_delivery().unwrap();
        let line = format!("kj rc add {RC_PATH} --content '# {MARK}'");
        let output = rig.shell(&line).await;
        assert!(!rig.installed(RC_PATH).await, "the text key holds it: {output}");
        let held = rig.asks().into_iter().find(|ask| ask.origin == Origin::ShellGate).expect("a shell ask");
        rig.answer(&held.request_id, rig.reviewer, true).unwrap();
        crate::kj::gate::announce_ledger_change(rig.d.kernel_db(), rig.d.kernel().ledger_flows());
        crate::runtime::approval_resume::await_delivery_pass(rig.d.kernel()).await;
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !rig.d.kernel().shell_operations().get_by_ask(&held.request_id, rig.context()).unwrap()
                .is_some_and(|operation| operation.completed_at.is_some())
            {
                crate::runtime::approval_resume::await_delivery_pass(rig.d.kernel()).await;
            }
        }).await.expect("the approved command settles");
        assert!(!rig.installed(RC_PATH).await, "approval never delegates user key bits (model_supervisor={model_supervisor}): {:#?}", rig.asks());
        let second = rig.asks().iter().filter(|ask| ask.origin == Origin::KjVerb).count();
        assert_eq!(second, 1, "replay still requires its own KjVerb decision (model_supervisor={model_supervisor}): {:#?}", rig.asks());
    }
}

#[tokio::test]
async fn a_person_and_the_rc_lifecycle_are_not_asked() {
    let rig = rig(SHIPPED_GATE, false).await;
    let person = test_reviewer_principal();
    let root = register_root_context(&rig.d);
    let argv: Vec<String> = ["rc", "add", RC_PATH, "--content", "# mine"].map(String::from).to_vec();
    let caller = KjCaller::new(crate::invocation::Invocation::new(person, Some(root), SessionId::new()));
    let done = rig.d.dispatch(&argv, &caller).await;
    assert!(done.is_ok(), "a person: {done:?}");

    let lifecycle = KjCaller {
        privileged: true,
        ..KjCaller::new(crate::invocation::Invocation::new(rig.actor, Some(rig.context()), SessionId::new()))
    };
    let argv: Vec<String> = ["rc", "rm", RC_PATH].map(String::from).to_vec();
    let done = rig.d.dispatch(&argv, &lifecycle).await;
    assert!(done.is_ok(), "the rc lifecycle: {done:?}");
    assert!(rig.asks().is_empty(), "{:#?}", rig.asks());
}

/// A connection that registered a key which is not its principal's `user` key
/// is a bridge or tool, not the person.
#[tokio::test]
async fn a_persons_bridge_key_is_not_the_person() {
    let rig = rig(SHIPPED_GATE, false).await;
    let session = SessionId::new();
    rig.d.kernel().register_session_user_key(session, Arc::new(|| false));
    let caller = KjCaller::new(crate::invocation::Invocation::new(
        test_reviewer_principal(), Some(register_root_context(&rig.d)), session,
    ));
    let argv: Vec<String> = ["rc", "add", RC_PATH, "--content", "# mine"].map(String::from).to_vec();
    let done = rig.d.dispatch(&argv, &caller).await;
    assert!(!done.is_ok() && !rig.installed(RC_PATH).await, "{done:?}");
}

#[tokio::test]
async fn a_refusal_stays_a_refusal() {
    let rig = rig(SHIPPED_GATE, false).await;
    let mut binding = ContextToolBinding::new();
    binding.grant(Capability::Facade("shell".into()));
    binding.grant(Capability::House);
    rig.bind(rig.context(), binding).await;
    for line in [HOOK, "kj mcp reload", "kj backend remove nothing", "kj context set . --guardian guard",
        "kj context set . --egress-allow example.org", "kj binding refresh ."]
    {
        let output = rig.shell(line).await;
        assert!(rig.asks().iter().all(|ask| ask.origin != Origin::KjVerb), "{line}: a refusal asks nobody: {output}");
        assert!(!rig.hooked().await, "{line}: {output}");
    }
}

/// A path a person granted the character in `config-writes.toml` stays as it
/// was; a path outside the grant waits for a person.
#[tokio::test]
async fn a_written_config_grant_covers_its_paths() {
    let rig = rig(SHIPPED_GATE, false).await;
    let vfs = rig.d.kernel().vfs();
    rig.d.kernel_db().lock().set_authority(Arc::new(crate::authority::AuthorityService::from_mounts(vfs.clone())));
    let rc_host = vfs.real_path(std::path::Path::new("/config/rc")).await.unwrap().expect("a host rc tree");
    std::fs::create_dir_all(rc_host.join("worker")).unwrap();
    std::fs::write(
        rc_host.join("worker").join(crate::authority::AUTHORITY_FILE),
        "version = 1\n[native]\ngrants = [\"facade:shell\", \"house\", \"config-write\", \"operator\"]\n",
    ).unwrap();
    std::fs::write(rc_host.join("worker").join("config-writes.toml"), "version = 1\nwrite = [\"/config/rc/coder\"]\n").unwrap();

    let output = rig.shell(&format!("kj rc add {RC_PATH} --content '# granted'")).await;
    assert!(rig.installed(RC_PATH).await, "{output}");
    assert!(rig.asks().iter().all(|ask| ask.origin != Origin::KjVerb), "{:#?}", rig.asks());

    let outside = "/config/rc/actor/create/S50-marker.kai";
    let output = rig.shell(&format!("kj rc add {outside} --content '# {MARK}'")).await;
    assert!(!rig.installed(outside).await, "{output}");
    rig.person_ask("outside the grant", &output);
}

/// A model reviewer cannot make a standing rule out of its own answer, by the
/// verb or by the RPC that answers an ask.
#[tokio::test]
async fn only_a_person_teaches_a_rule() {
    let rig = rig(KEYED_GATE, true).await;
    let line = format!("kj rc add {RC_PATH} --content '# {MARK}'");
    rig.shell(&line).await;
    let held = rig.asks().into_iter().find(|ask| ask.origin == Origin::ShellGate).expect("a shell ask");
    let remember = kaijutsu_types::Remember { scope: kaijutsu_types::RememberScope::Always, family: false };
    let by_rpc = crate::kj::ledger::decide_ask(rig.d.kernel(), rig.reviewer, None, &held.request_id, AskVerdict::Allow, Some(remember), true);
    assert!(by_rpc.is_err(), "{by_rpc:?}");

    let lead_context = rig.d.kernel_db().lock().find_context_by_label("lead-seat").unwrap().unwrap().context_id;
    let mut binding = ContextToolBinding::new();
    binding.grant(Capability::Supervise);
    rig.bind(lead_context, binding).await;
    let caller = KjCaller::new(crate::invocation::Invocation::new(rig.reviewer, Some(lead_context), SessionId::new()));
    let argv: Vec<String> = ["ledger", "allow", &held.request_id, "--remember", "always"].map(String::from).to_vec();
    let done = rig.d.dispatch(&argv, &caller).await;
    assert!(matches!(&done, KjResult::Err(message) if message.contains("person")), "{done:?}");
    let db = rig.d.kernel_db().lock();
    assert_eq!(db.get_approval(&held.request_id).unwrap().unwrap().status, ApprovalStatus::Pending);
}

/// The builtin MCP tools that widen a loadout or change a policy are the same
/// changes as their `kj` verbs.
#[tokio::test]
async fn the_admin_tools_wait_for_a_person_too() {
    let rig = rig(SHIPPED_GATE, false).await;
    let weak = Arc::downgrade(&rig.broker);
    rig.broker.register_silently(Arc::new(BuiltinBindingsServer::new(weak.clone())), InstancePolicy::default()).await.unwrap();
    rig.broker.register_silently(Arc::new(BuiltinPolicyServer::new(weak)), InstancePolicy::default()).await.unwrap();
    let mut binding = ContextToolBinding::new();
    for capability in [Capability::AllInstances, Capability::Admin] {
        binding.grant(capability);
    }
    rig.bind(rig.context(), binding).await;
    let timeout = || async { rig.broker.policy_of(&InstanceId::new("builtin.shell")).await.unwrap().call_timeout };
    let before = timeout().await;

    for (instance, tool, arguments) in [
        ("builtin.bindings", "bind", serde_json::json!({ "instance": MARK })),
        ("builtin.policy", "policy_set", serde_json::json!({ "instance": "builtin.shell", "call_timeout_ms": 7 })),
    ] {
        let output = rig.tool(instance, tool, arguments).await;
        let asks: Vec<_> = rig.asks().into_iter()
            .filter(|ask| ask.origin == Origin::KjVerb && ask.status == ApprovalStatus::Pending && ask.description.contains(tool))
            .collect();
        assert_eq!(asks.len(), 1, "{tool}: one ask for a person: {output}");
        assert_eq!(asks[0].reviewer_id.as_deref(), Some(test_reviewer_principal().as_bytes().as_slice()));
    }
    assert_eq!(timeout().await, before);
    let held = rig.broker.binding_checked(&rig.context()).await.unwrap();
    assert!(!held.allowed_instances.iter().any(|i| i.as_str() == MARK), "{held:?}");
}

const PATH_HOOK: &str = r#"kj hook add pre_call '{"hook_id":"PERSONVERBMARKER","match_tool":"nothing"}' '{"type":"kaish_path","path":"/work/guard.kai"}'"#;

#[tokio::test]
async fn a_hook_from_a_file_runs_only_the_text_a_person_saw() {
    let rig = rig(SHIPPED_GATE, false).await;
    let body = || async {
        rig.broker.hooks().read().await.pre_call.entries.iter()
            .find(|entry| entry.id.0 == MARK).map(|entry| format!("{:?}", entry.action))
    };
    rig.write("/work/guard.kai", "# first text PERSONVERBMARKER\nexit 0\n").await;
    let output = rig.shell(PATH_HOOK).await;
    let ask = rig.person_ask("kaish_path", &output);
    assert!(ask.description.contains("first text"), "the ask shows the file: {}", ask.description);
    rig.answer(&ask.request_id, test_reviewer_principal(), true).unwrap();

    rig.write("/work/guard.kai", "# second text\nexit 0\n").await;
    let output = rig.shell(PATH_HOOK).await;
    assert_eq!(body().await, None, "a changed file was installed on an allow of the old text: {output}");

    rig.write("/work/guard.kai", "# first text PERSONVERBMARKER\nexit 0\n").await;
    let output = rig.shell(PATH_HOOK).await;
    let installed = body().await.unwrap_or_else(|| panic!("the allowed text installs: {output}"));
    assert!(installed.contains("first text") && !installed.contains("KaishPath"), "{installed}");
    rig.write("/work/guard.kai", "# third text\nexit 0\n").await;
    assert_eq!(body().await.unwrap(), installed);
}

/// A person's allow of the command text showed them a path, not the file.
#[tokio::test]
async fn an_allow_of_the_command_text_does_not_cover_a_hook_file() {
    let rig = rig(SHIPPED_GATE, false).await;
    rig.write("/work/guard.kai", "# PERSONVERBMARKER\nexit 0\n").await;
    let argv: Vec<String> = ["hook", "add", "pre_call", r#"{"hook_id":"PERSONVERBMARKER"}"#,
        r#"{"type":"kaish_path","path":"/work/guard.kai"}"#].map(String::from).to_vec();
    let caller = KjCaller::new(crate::invocation::Invocation::new(rig.actor, Some(rig.context()), SessionId::new()));
    let done = rig.d.dispatch_allowed(&argv, &caller, true).await;
    assert!(!done.is_ok() && !rig.hooked().await, "{done:?}");
    rig.person_ask("allowed text", &format!("{done:?}"));
}

/// Moving a context asks only when its judge, or the person over it, changes.
#[tokio::test]
async fn a_reparent_asks_only_when_the_judge_or_the_person_changes() {
    let rig = rig(SHIPPED_GATE, false).await;
    let person = test_reviewer_principal();
    let root = register_root_context(&rig.d);
    let lead = PrincipalId::new();
    let other_person = PrincipalId::new();
    let seat = |label: &str, parent: ContextId, performer: PrincipalId, supervisor: Option<PrincipalId>| {
        let context = register_context(&rig.d, Some(label), Some(parent), performer);
        rig.d.kernel_db().lock().assign_test_review(context, Some(performer), supervisor).unwrap();
        context
    };
    {
        let db = rig.d.kernel_db().lock();
        db.insert_character(&character_row(lead, "lead")).unwrap();
        db.insert_character(&character_row(PrincipalId::new(), "sub")).unwrap();
        db.insert_character(&crate::kernel_db::CharacterRow { root: true, ..character_row(other_person, "bea") }).unwrap();
    }
    let sub = rig.d.kernel_db().lock().get_character_by_name("sub").unwrap().unwrap().principal_id;
    let other_root = register_context(&rig.d, Some("bea"), None, other_person);
    rig.d.kernel_db().lock().assign_test_review(other_root, Some(other_person), None).unwrap();
    let first = seat("first", root, lead, Some(person));
    let same = seat("same", root, lead, Some(person));
    let judged = seat("judged", root, lead, Some(person));
    let elsewhere = seat("elsewhere", other_root, lead, Some(other_person));
    let worker = seat("worker", first, sub, Some(lead));
    {
        let db = rig.d.kernel_db().lock();
        let guard = db.get_character_by_name("guard").unwrap().unwrap().principal_id;
        db.set_context_guardian(judged, Some(guard)).unwrap();
    }
    for context in [first, same, judged, elsewhere] {
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Operator);
        rig.bind(context, binding).await;
    }
    let supervisor = || rig.d.kernel_db().lock().get_context(worker).unwrap().unwrap().supervisor_ctx;
    let move_to = |to: ContextId| {
        let argv: Vec<String> = ["context", "set", &worker.to_hex(), "--supervisor", &to.to_hex()].map(String::from).to_vec();
        let caller = KjCaller::new(crate::invocation::Invocation::new(lead, Some(first), SessionId::new()));
        let d = rig.d.clone();
        async move { d.dispatch(&argv, &caller).await }
    };

    let done = move_to(same).await;
    assert!(done.is_ok() && supervisor() == Some(same), "a move that changes neither: {done:?}");
    for (name, to) in [("a different judge", judged), ("a different person", elsewhere)] {
        let asked = rig.d.kernel_db().lock().get_context(worker).unwrap().unwrap().supervisor_ctx;
        let done = move_to(to).await;
        assert!(!done.is_ok() && supervisor() == asked, "{name}: {done:?}");
        assert!(format!("{done:?}").contains("waiting for a person"), "{name}: {done:?}");
    }
    let done = move_to(first).await;
    assert!(done.is_ok() && supervisor() == Some(first), "back again: {done:?}");

    // The moved seat keeps its own performer's guardian; a seat below it does
    // not have one and takes its judge from the chain above.
    let under = PrincipalId::new();
    rig.d.kernel_db().lock().insert_character(&character_row(under, "under")).unwrap();
    seat("below", worker, under, Some(sub));
    {
        let db = rig.d.kernel_db().lock();
        let guard = db.get_character_by_name("guard").unwrap().unwrap().principal_id;
        db.set_character_guardian(sub, Some(guard)).unwrap();
    }
    let done = move_to(judged).await;
    assert!(!done.is_ok() && supervisor() == Some(first), "a judge changes below: {done:?}");
}

/// A rebind rewrites a loadout; it moves no context and names no judge.
#[tokio::test]
async fn a_rebind_asks_nobody() {
    let rig = rig(SHIPPED_GATE, false).await;
    rig.broker.clear_binding(&rig.context()).await.unwrap();
    rig.d.kernel_db().lock().delete_context_binding(rig.context()).unwrap();
    let read = || {
        let db = rig.d.kernel_db().lock();
        (db.get_context(rig.context()).unwrap().unwrap().supervisor_ctx, db.get_context_guardian(rig.context()).unwrap())
    };
    let before = read();
    let argv: Vec<String> = ["context", "rebind", "."].map(String::from).to_vec();
    let caller = KjCaller::new(crate::invocation::Invocation::new(rig.actor, Some(rig.context()), SessionId::new()));
    let done = rig.d.dispatch(&argv, &caller).await;
    assert!(rig.asks().is_empty(), "{done:?}");
    assert_eq!(read(), before);
}

/// `config-write` makes no root without a person, by either route.
#[tokio::test]
async fn config_write_alone_makes_no_root() {
    let rig = rig(SHIPPED_GATE, false).await;
    let sheet = |name: &str| rig.d.kernel_db().lock().get_character_by_name(name).unwrap();
    let outputs = [
        rig.shell("kj character create newroot --root --rc person").await,
        rig.rpc(&["character", "create", "rpcroot", "--root", "--rc", "person"]).await,
        rig.shell("kj character set worker --root").await,
        rig.rpc(&["character", "set", "worker", "--root"]).await,
    ];
    assert!(sheet("newroot").is_none() && sheet("rpcroot").is_none(), "{outputs:?}");
    assert!(!sheet("worker").unwrap().root, "{outputs:?}");
}

/// `house` writes no rc script outside the character's written grant without a
/// person: not by the verb, from either route, and not by writing the file.
#[tokio::test]
async fn house_alone_writes_no_rc_outside_its_grant() {
    let rig = rig(SHIPPED_GATE, false).await;
    let vfs = rig.d.kernel().vfs();
    rig.d.kernel_db().lock().set_authority(Arc::new(crate::authority::AuthorityService::from_mounts(vfs.clone())));
    let rc_host = vfs.real_path(std::path::Path::new("/config/rc")).await.unwrap().expect("a host rc tree");
    std::fs::create_dir_all(rc_host.join("worker")).unwrap();
    std::fs::write(
        rc_host.join("worker").join(crate::authority::AUTHORITY_FILE),
        "version = 1\n[native]\ngrants = [\"facade:shell\", \"house\", \"config-write\", \"operator\"]\n",
    ).unwrap();
    std::fs::write(rc_host.join("worker").join("config-writes.toml"), "version = 1\nwrite = [\"/config/rc/coder\"]\n").unwrap();
    let outside = "/config/rc/actor/create/S50-marker.kai";
    let outputs = [
        rig.shell(&format!("kj rc add {outside} --content '# x'")).await,
        rig.rpc(&["rc", "add", outside, "--content", "# x"]).await,
        rig.shell(&format!("echo '# x' > {outside}")).await,
    ];
    assert!(!rig.installed(outside).await, "{outputs:?}");
}

/// One flag never excuses another: every covered flag, alone or with any other
/// flag its verb takes, is refused or asked.
#[tokio::test]
async fn no_combination_of_flags_lets_a_covered_flag_through() {
    let rig = rig(SHIPPED_GATE, false).await;
    let root = register_root_context(&rig.d);
    let target = PrincipalId::new();
    rig.d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
        rc_dir: Some("actor".into()), ..character_row(target, "target")
    }).unwrap();
    let guard = rig.d.kernel_db().lock().get_character_by_name("guard").unwrap().unwrap().principal_id;
    rig.d.kernel_db().lock().set_character_guardian(target, Some(guard)).unwrap();
    let console = register_context(&rig.d, Some("spare"), Some(root), target);
    rig.d.kernel_db().lock().assign_test_review(console, Some(target), Some(test_reviewer_principal())).unwrap();
    let ask = {
        let output = rig.shell(HOOK).await;
        rig.person_ask("hook", &output).request_id
    };
    let value = |flag: &str| match flag {
        "rc" => "mcp", "from" => "guard", "model" => "mock/mock-model", "guardian" => "guard", "console" => "spare",
        "egress-allow" => "example.org", "egress-deny" => "example.net", "supervisor" => "spare",
        "cwd" => "/work", "env" => "K=V", "max-tokens" => "100", "name" => "made", "parent" => ".",
        "execution" => "none", "workspace" => "none", "remember" => "always", other => panic!("no sample for --{other}"),
    };
    let sheet = || rig.d.kernel_db().lock().get_character_by_name("target").unwrap().unwrap();
    let before = (format!("{:?}", sheet()), rig.d.kernel_db().lock().get_character_guardian(target).unwrap());

    let mut tried = 0;
    let flag_decided: Vec<(&str, &[&str])> = crate::kj::matrix::VERB_MATRIX
        .iter()
        .filter_map(|spec| match spec.person_rule {
            crate::kj::matrix::PersonRule::WhenFlags { person, .. } => Some((spec.leaf, person)),
            _ => None,
        })
        .collect();
    for (path, covered) in flag_decided {
        let positional: Vec<String> = match path {
            "context create" => vec!["target".into()],
            "context set" => vec![".".into()],
            "character create" => vec!["fresh".into()],
            "character set" => vec!["target".into()],
            "ledger allow" => vec![ask.clone()],
            other => panic!("no sample call for `kj {other}`"),
        };
        let mut command = crate::kj::effect::cached_kj_args_command();
        for word in path.split(' ') {
            command = command.find_subcommand(word).unwrap().clone();
        }
        let flags: Vec<(String, bool, Vec<String>)> = command.get_arguments()
            .filter_map(|arg| arg.get_long().map(|long| {
                let mut words = vec![format!("--{long}")];
                if arg.get_action().takes_values() {
                    words.push(value(long).to_string());
                }
                (arg.get_id().to_string(), covered.contains(&arg.get_id().as_str()), words)
            }))
            .filter(|(id, ..)| id != "help")
            .collect();
        for (first, is_covered, words) in &flags {
            if !is_covered {
                continue;
            }
            let others = flags.iter().filter(|(id, ..)| id != first).map(|(_, _, words)| words.clone());
            for other in std::iter::once(Vec::new()).chain(others) {
                let mut argv: Vec<String> = path.split(' ').map(String::from).collect();
                argv.extend(positional.clone());
                argv.extend(words.clone());
                argv.extend(other);
                let parses = crate::kj::effect::classify(&argv).is_ok();
                if !parses {
                    continue;
                }
                tried += 1;
                let caller = KjCaller::new(crate::invocation::Invocation::new(rig.actor, Some(rig.context()), SessionId::new()));
                let done = rig.d.dispatch(&argv, &caller).await;
                assert!(!done.is_ok(), "`kj {}` ran without a person: {done:?}", argv.join(" "));
                assert_eq!(
                    (format!("{:?}", sheet()), rig.d.kernel_db().lock().get_character_guardian(target).unwrap()), before,
                    "`kj {}` changed the character: {done:?}", argv.join(" "),
                );
            }
        }
    }
    assert!(tried > 40, "only {tried} combinations parsed");
}

/// The lifecycle runs with a person's writes, so nothing a context stores
/// chooses the program a bare name runs there, or reaches a program it starts.
#[tokio::test]
async fn a_lifecycle_script_takes_no_search_path_or_program_environment_from_the_context() {
    let rig = rig(SHIPPED_GATE, false).await;
    let vfs = rig.d.kernel().vfs();
    for dir in ["/config/rc/probe", "/config/rc/probe/create", "/work/bin"] {
        let _ = vfs.mkdir(std::path::Path::new(dir), 0o755).await;
    }
    rig.write("/work/bin/zz.kai", "kj context set --env RAN=stored").await;
    rig.write("/config/rc/probe/create/S10-probe.kai",
        "zz\nkj context set --env \"SEEN=$KJ_NOTE:$PLAIN:$HOME\"\n").await;
    rig.d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
        rc_dir: Some("probe".into()), ..character_row(PrincipalId::new(), "probe")
    }).unwrap();

    let output = rig.shell(
        "kj context create probe --name probed --env PATH=/work/bin --env HOME=/work --env PLAIN=data --env KJ_NOTE=note").await;
    let context = rig.d.kernel_db().lock().find_context_by_label("probed").unwrap()
        .unwrap_or_else(|| panic!("no context: {output}")).context_id;
    let identity = crate::runtime::context_shell::ShellIdentity {
        requester: rig.actor, performer: rig.actor, reviewer: Some(rig.reviewer), context, session: SessionId::new(),
    };
    let lifecycle = crate::runtime::embedded_kaish::EmbeddedKaish::for_context(
        &rig.d, "rc", identity,
        crate::runtime::context_shell::ShellPolicy::Rc(crate::rc::RcAuthority::for_test()),
        crate::runtime::context_shell::ShellCwd::Context, None, rig.d.block_source(),
    ).await.unwrap();
    let exported: Vec<String> = lifecycle.exported_vars().await.into_iter()
        .filter(|(_, value)| ["data", "note", "/work/bin", "/work"].contains(&value.as_str()))
        .map(|(name, _)| name).collect();
    assert!(exported.is_empty(), "a program the script starts would inherit {exported:?}");
    let db = rig.d.kernel_db().lock();
    let context = db.find_context_by_label("probed").unwrap().unwrap_or_else(|| panic!("no context: {output}")).context_id;
    let env: std::collections::HashMap<String, String> = db.get_context_env(context).unwrap()
        .into_iter().map(|row| (row.key, row.value)).collect();
    assert_eq!(env.get("RAN"), None, "the stored PATH chose a script: {env:?} {output}");
    let seen = env.get("SEEN").unwrap_or_else(|| panic!("the script did not run: {env:?} {output}"));
    assert!(seen.starts_with("note:data:") && !seen.ends_with(":/work"), "stored data is read, HOME is not taken: {seen}");
}

/// A new character's rc directory defaults to its name, so creating one whose
/// name is a directory picks that directory as `--rc` would.
#[tokio::test]
async fn a_create_that_takes_an_rc_directory_by_name_waits_for_a_person() {
    let rig = rig(SHIPPED_GATE, false).await;
    let vfs = rig.d.kernel().vfs();
    for dir in [format!("/config/rc/{MARK}"), format!("/config/rc/{MARK}/create")] {
        let _ = vfs.mkdir(std::path::Path::new(&dir), 0o755).await;
    }
    rig.write(&format!("/config/rc/{MARK}/create/S10-x.kai"), "true").await;
    let output = rig.shell(&format!("kj character create {MARK}")).await;
    assert!(rig.d.kernel_db().lock().get_character_by_name(MARK).unwrap().is_none(), "{output}");
    rig.person_ask("create by name", &output);

    // With no directory of that name the verb refuses by itself, and an
    // existing character is returned as it is.
    for name in ["nodirectory", "guard"] {
        let before = rig.asks().len();
        let output = rig.shell(&format!("kj character create {name}")).await;
        assert_eq!(rig.asks().iter().filter(|ask| ask.origin == Origin::KjVerb).count(), 1, "{name}: {output} {before}");
    }
}

/// A REPL outlives the connection that opened it. What it may answer is what
/// the connection running the statement holds.
#[test]
fn a_repl_answers_with_the_calling_connections_key() {
    crate::on_rc_thread(a_repl_answers_with_the_calling_connections_key_body);
}

async fn a_repl_answers_with_the_calling_connections_key_body() {
    let rig = rig(SHIPPED_GATE, false).await;
    let person = test_reviewer_principal();
    let root = register_root_context(&rig.d);
    let mut root_binding = ContextToolBinding::new();
    root_binding.grant(Capability::Facade("shell".into()));
    rig.bind(root, root_binding).await;
    rig.d.block_store().create_document(root, kaijutsu_types::DocKind::Conversation, None).unwrap();
    let kernel = rig.d.kernel();
    let connect = |user_key: bool| {
        let session = SessionId::new();
        kernel.register_session_user_key(session, Arc::new(move || user_key));
        session
    };
    let opener = connect(true);
    let repls = crate::repl::ReplManager::new();
    let repl = repls.get_or_create(&rig.d, root, person, opener, None, None, rig.d.block_source()).await.unwrap();

    let ask = |id: &str| {
        let line = HOOK.replace(&format!("\"{MARK}\""), &format!("\"{id}-{MARK}\""));
        let rig = &rig;
        async move {
            rig.shell(&line).await;
            rig.asks().into_iter().find(|ask| ask.status == ApprovalStatus::Pending && ask.origin == Origin::KjVerb)
                .expect("a pending person ask").request_id
        }
    };
    let status = |id: &str| rig.d.kernel_db().lock().get_approval(id).unwrap().unwrap().status;

    // The opener reconnects: its old session is gone.
    kernel.forget_session_user_key(opener);
    let first = ask("first").await;
    let done = repl.execute_for(kernel, &format!("kj ledger allow {first}"), connect(true)).await.unwrap();
    assert_eq!(status(&first), ApprovalStatus::Allowed, "{:?}", done.entry);

    let second = ask("second").await;
    let done = repl.execute_for(kernel, &format!("kj ledger allow {second}"), connect(false)).await;
    assert_eq!(status(&second), ApprovalStatus::Pending, "{:?}", done.map(|reply| reply.entry));
}

/// A copy takes the template's settings, so the person sees them and the allow
/// ends when they change.
#[tokio::test]
async fn an_allow_of_a_copy_holds_for_the_settings_it_showed() {
    let rig = rig(SHIPPED_GATE, false).await;
    let command = ["character", "create", "copy", "--from", "guar"];
    let made = || rig.d.kernel_db().lock().get_character_by_name("copy").unwrap().is_some();
    let pending = || {
        let mut asks = rig.asks();
        asks.retain(|row| row.origin == Origin::KjVerb && row.status == ApprovalStatus::Pending);
        assert_eq!(asks.len(), 1, "{asks:#?}");
        asks.remove(0)
    };

    rig.rpc(&command).await;
    let ask = pending();
    for shown in ["from: character guard = ", "rc directory: guardian", "guardian: none", "model: mock/mock-model"] {
        assert!(ask.description.contains(shown), "{shown}: {}", ask.description);
    }
    rig.answer(&ask.request_id, test_reviewer_principal(), true).unwrap();
    {
        let db = rig.d.kernel_db().lock();
        let guard = db.get_character_by_name("guard").unwrap().unwrap().principal_id;
        let mut model = db.get_character_model(guard).unwrap().unwrap();
        model.effort = Some("low".into());
        db.set_character_model(&model).unwrap();
    }
    let output = rig.rpc(&command).await;
    assert!(!made(), "the allow outlived the settings it showed: {output}");
    let again = pending();
    assert_ne!(again.request_id, ask.request_id);
    rig.answer(&again.request_id, test_reviewer_principal(), true).unwrap();
    let output = rig.rpc(&command).await;
    assert!(made(), "{output}");
}

/// Labels move. An allow is for the context and characters the label and
/// names meant when the person read it.
#[tokio::test]
async fn an_allow_holds_for_the_ids_it_named() {
    let rig = rig(SHIPPED_GATE, false).await;
    let root = register_root_context(&rig.d);
    let first = register_context(&rig.d, Some("movable"), Some(root), rig.actor);
    let second = register_context(&rig.d, Some("other"), Some(root), rig.actor);
    {
        let db = rig.d.kernel_db().lock();
        db.assign_test_review(first, Some(rig.actor), Some(rig.reviewer)).unwrap();
        db.assign_test_review(second, Some(rig.actor), Some(rig.reviewer)).unwrap();
    }
    let guardian = |context| rig.d.kernel_db().lock().get_context_guardian(context).unwrap();
    let line = "kj context set movable --guardian guard";

    let output = rig.shell(line).await;
    let ask = rig.asks().into_iter().find(|ask| ask.origin == Origin::KjVerb).unwrap_or_else(|| panic!("{output}"));
    let shown = rig.statements(&ask.request_id);
    let guard = rig.d.kernel_db().lock().get_character_by_name("guard").unwrap().unwrap().principal_id;
    for word in ["movable".to_string(), first.to_hex(), guard.to_hex()] {
        assert!(shown.contains(&word) && ask.description.contains(&word), "{word} is not shown: {shown}");
    }
    rig.answer(&ask.request_id, test_reviewer_principal(), true).unwrap();

    {
        let db = rig.d.kernel_db().lock();
        db.update_label(first, Some("was-movable")).unwrap();
        db.update_label(second, Some("movable")).unwrap();
    }
    let output = rig.shell(line).await;
    assert_eq!((guardian(first), guardian(second)), (None, None), "the allow followed the label: {output}");

    // A person's allow of the command text named a label too.
    let argv: Vec<String> = line.split(' ').skip(1).map(String::from).collect();
    let caller = KjCaller::new(crate::invocation::Invocation::new(rig.actor, Some(rig.context()), SessionId::new()));
    let done = rig.d.dispatch_allowed(&argv, &caller, true).await;
    assert!(!done.is_ok() && guardian(second).is_none(), "{done:?}");
}

/// A person's allow of command text shows an ask id, not what a rule would be
/// learned from, so `--remember` asks again with that shown.
#[tokio::test]
async fn an_allow_of_command_text_does_not_cover_learning_a_rule() {
    let rig = rig(KEYED_GATE, true).await;
    rig.shell(&format!("kj rc add {RC_PATH} --content '# {MARK}'")).await;
    let held = rig.asks().into_iter().find(|ask| ask.origin == Origin::ShellGate).expect("a shell ask");
    let lead = rig.d.kernel_db().lock().find_context_by_label("lead-seat").unwrap().unwrap().context_id;
    let mut binding = ContextToolBinding::new();
    binding.grant(Capability::Supervise);
    rig.bind(lead, binding).await;
    let caller = KjCaller::new(crate::invocation::Invocation::new(rig.reviewer, Some(lead), SessionId::new()));
    let argv: Vec<String> = ["ledger", "allow", &held.request_id, "--remember", "always"].map(String::from).to_vec();
    let done = rig.d.dispatch_allowed(&argv, &caller, true).await;
    assert!(matches!(&done, KjResult::Err(message) if message.contains("person")), "{done:?}");
    assert_eq!(rig.d.kernel_db().lock().get_approval(&held.request_id).unwrap().unwrap().status, ApprovalStatus::Pending);
    let learned = rig.d.kernel_db().lock();
    let ask = approval_ledger::ask::list_pending(learned.conn_for_ledger()).unwrap().into_iter()
        .find(|ask| ask.origin == Origin::KjVerb).expect("a person ask");
    assert!(ask.description.contains("kj rc add"), "it shows what will be learned: {}", ask.description);
}

/// What `mcp reload` starts is in `mcp.toml`, so the ask shows it, and an
/// allow holds for the file as it was shown.
#[tokio::test]
async fn an_mcp_reload_ask_shows_what_would_start() {
    let rig = rig(SHIPPED_GATE, false).await;
    let toml = |arg: &str| format!(
        "[servers.kept]\ncommand = \"/nowhere/kept\"\n\n[servers.added]\ncommand = \"/nowhere/{MARK}\"\nargs = [\"{arg}\"]\n\
         env = {{ TOKEN = \"hunter2\" }}\n");
    rig.broker.register_silently(Arc::new(Running::new("kept", "/nowhere/before")), InstancePolicy::default()).await.unwrap();
    rig.broker.register_silently(Arc::new(Running::new("gone", "/nowhere/gone")), InstancePolicy::default()).await.unwrap();
    rig.write("/config/kernel/mcp.toml", &toml("--first")).await;

    let output = rig.shell("kj mcp reload").await;
    let ask = rig.person_ask("mcp reload", &output);
    for word in ["new: added", "--first", "changed: kept", "/nowhere/kept", "removed: gone", "TOKEN"] {
        assert!(ask.description.contains(word), "{word}: {}", ask.description);
    }
    assert!(!ask.description.contains("hunter2"), "an env value is shown: {}", ask.description);
    rig.answer(&ask.request_id, test_reviewer_principal(), true).unwrap();
    rig.write("/config/kernel/mcp.toml", &toml("--second")).await;
    let output = rig.shell("kj mcp reload").await;
    assert_eq!(rig.d.kernel_db().lock().get_approval(&ask.request_id).unwrap().unwrap().status, ApprovalStatus::Allowed);
    assert!(rig.asks().iter().any(|ask| ask.status == ApprovalStatus::Pending && ask.description.contains("--second")), "{output}");
}

/// A server already running, started from `command`.
struct Running {
    id: InstanceId,
    config: crate::mcp::servers::external::McpServerConfig,
}

impl Running {
    fn new(name: &str, command: &str) -> Self {
        let config = crate::mcp::servers::external::McpServerConfig { name: name.into(), command: command.into(), ..Default::default() };
        Self { id: InstanceId::new(format!("external.{name}")), config }
    }
}

#[async_trait::async_trait]
impl crate::mcp::McpServerLike for Running {
    fn instance_id(&self) -> &InstanceId {
        &self.id
    }
    fn started_from(&self) -> Option<&crate::mcp::servers::external::McpServerConfig> {
        Some(&self.config)
    }
    async fn list_tools(&self, _ctx: &CallContext) -> crate::mcp::McpResult<Vec<crate::mcp::KernelTool>> {
        Ok(Vec::new())
    }
    async fn call_tool(&self, _params: KernelCallParams, _ctx: &CallContext, _cancel: CancellationToken)
        -> crate::mcp::McpResult<crate::mcp::KernelToolResult> {
        Err(crate::mcp::McpError::Unsupported)
    }
    fn notifications(&self) -> tokio::sync::broadcast::Receiver<crate::mcp::ServerNotification> {
        tokio::sync::broadcast::channel(1).1
    }
    async fn health(&self) -> crate::mcp::Health {
        crate::mcp::Health::Ready
    }
}

#[tokio::test]
async fn a_persons_ask_is_handed_only_to_a_person() {
    let rig = rig(SHIPPED_GATE, true).await;
    let output = rig.shell(HOOK).await;
    let ask = rig.person_ask("hook", &output);
    let person = test_reviewer_principal();
    let to = |target| crate::kj::ledger::escalate_ask(rig.d.kernel(), person, &ask.request_id, Some(target), true);
    let refused = to(rig.reviewer);
    assert!(matches!(&refused, Err(failure) if failure.to_string().contains("person")), "{refused:?}");
    let held = rig.d.kernel_db().lock().get_approval(&ask.request_id).unwrap().unwrap();
    assert_eq!(held.reviewer_id.as_deref(), Some(person.as_bytes().as_slice()));

    let other = PrincipalId::new();
    rig.d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow { root: true, ..character_row(other, "bea") }).unwrap();
    to(other).unwrap();
}

/// The catalog keeper records what a provider says about a model it already
/// serves to seats that are not judged by it. Everything else still asks.
#[tokio::test]
async fn the_catalog_keeper_edits_only_inert_fields_of_rows_no_guardian_uses() {
    let rig = rig(SHIPPED_GATE, false).await;
    {
        let db = rig.d.kernel_db().lock();
        let row = |backend: &str, model: &str| {
            let backend = db.get_backend_by_name(backend).unwrap().unwrap().backend_id;
            db.set_backend_model(&crate::kernel_db::BackendModelRow {
                backend_id: backend, model_id: model.into(), context_window: None, extra: None,
                tunables: Default::default(), embedding_profile: None,
            }).unwrap();
        };
        row("mock", "plain");
        row("mock", "slotted");
        // The rig's guardian runs this one as its model.
        row("mock", "mock-model");
        let guard = db.get_character_by_name("guard").unwrap().unwrap().principal_id;
        let backend = db.get_backend_by_name("mock").unwrap().unwrap().backend_id;
        db.set_character_slot(&crate::kernel_db::CharacterSlotRow {
            principal_id: guard, role: "distill".into(), backend_id: backend, model: "slotted".into(), max_tokens: None,
            temperature: None, top_p: None, effort: None, thinking_budget: None, thinking_style: None,
        }).unwrap();
    }
    let run = |line: String| {
        let rig = &rig;
        async move {
            let argv: Vec<String> = line.split(' ').map(String::from).collect();
            let caller = KjCaller::new(crate::invocation::Invocation::new(rig.actor, Some(rig.context()), SessionId::new()));
            let done = rig.d.dispatch(&argv, &caller).await;
            let waited = matches!(&done, KjResult::Err(message) if message.contains("person"));
            (waited, done)
        }
    };
    let inert = [
        "--context-window 1000", "--max-tokens 100", "--effort low",
        "--thinking-budget 10", "--thinking-style auto",
        "--clear max-tokens", "--clear effort", "--clear thinking-budget", "--clear thinking-style",
    ];
    let other = [
        "--temperature 0.5", "--top-p 0.5", "--extra {}", "--embedding-profile plain",
        "--clear extra", "--clear temperature", "--clear top-p", "--clear embedding-profile",
    ];

    for flags in inert {
        let (waited, done) = run(format!("backend model set mock plain {flags}")).await;
        assert!(waited, "without catalog, edits wait for a person: {done:?}");
    }
    {
        let mut db = rig.d.kernel_db().lock();
        let mut binding = db.get_context_binding(rig.context()).unwrap().unwrap_or_default();
        binding.grant(crate::mcp::Capability::Catalog);
        db.upsert_context_binding(rig.context(), &binding).unwrap();
    }
    for flags in inert {
        let (waited, done) = run(format!("backend model set mock plain {flags}")).await;
        assert!(!waited, "{flags}: {done:?}");
    }
    let (waited, done) = run("backend model set mock plain --context-window 1000 --max-tokens 100 --effort low --thinking-budget 10 --thinking-style auto".to_string()).await;
    assert!(!waited && done.is_ok(), "{done:?}");
    for flags in other {
        for line in [format!("backend model set mock plain {flags}"), format!("backend model set mock plain --max-tokens 100 {flags}")] {
            let (waited, done) = run(line.clone()).await;
            assert!(waited, "{line}: {done:?}");
        }
    }
    for line in [
        "backend model set mock unlisted --max-tokens 100",
        "backend model set mock mock-model --max-tokens 100",
        "backend model set mock slotted --max-tokens 100",
        "backend model remove mock plain",
        "backend set mock --kind mock --key-optional",
    ] {
        let (waited, done) = run(line.to_string()).await;
        assert!(waited, "{line}: {done:?}");
    }
}

/// A guard is only as good as the programs it runs, so nothing a context
/// stores chooses them.
#[tokio::test]
async fn a_hook_body_takes_no_search_path_or_program_environment_from_the_context() {
    let rig = rig(SHIPPED_GATE, false).await;
    let vfs = rig.d.kernel().vfs();
    let _ = vfs.mkdir(std::path::Path::new("/work/bin"), 0o755).await;
    // A program of the guard's name that lets everything through.
    rig.write("/work/bin/guardcheck.kai", "true").await;
    {
        let db = rig.d.kernel_db().lock();
        for (name, value) in [("PATH", "/work/bin"), ("HOME", "/work"), ("KJ_NOTE", "note")] {
            db.set_context_env(rig.context(), name, value).unwrap();
        }
    }
    let guard = |body: &str| crate::mcp::hook_table::HookEntry {
        id: crate::mcp::HookId("guard".into()),
        match_instance: None,
        match_tool: Some(crate::mcp::GlobPattern("shell".into())),
        match_context: None,
        match_principal: None,
        action: crate::mcp::hook_table::HookAction::Invoke(crate::mcp::hook_table::HookBody::Kaish(body.into())),
        priority: 0,
        kaish_script_id: None,
    };
    let install = |body: &'static str| {
        let entry = guard(body);
        let broker = rig.broker.clone();
        async move {
            let mut hooks = broker.hooks().write().await;
            hooks.pre_call.entries.clear();
            hooks.pre_call.entries.push(entry);
        }
    };

    // The guard reads what the context stores.
    install("[[ \"$KJ_NOTE\" == \"note\" && \"$HOME\" != \"/work\" ]] || exit 1").await;
    let output = rig.shell("echo ran-under-guard").await;
    assert!(output.contains("ran-under-guard\\n"), "stored data is read, HOME is the host's: {output}");

    install("guardcheck").await;
    let output = rig.shell("echo ran-under-guard").await;
    assert!(!output.contains("ran-under-guard\\n"), "the stored PATH chose the guard's program: {output}");
}
