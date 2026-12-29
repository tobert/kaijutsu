//! One-shot reply wakes through the model's shell and the SSH client.

use crate::actor_delivery_wire::{blocks_with, command, response, shell_call, text};
use crate::common::*;
use kaijutsu_client::{KernelHandle, RpcClient};
use kaijutsu_council::test_server::{Captured, Reply, reply, serve_with};
use kaijutsu_kernel::vfs::VfsOps;
use kaijutsu_server::{SharedKernel, SshServer, SshServerConfig};
use kaijutsu_types::{BlockKind, BlockQuery, ContextId, DriftKind, Role};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const LEAD: &str = "lead-model";
const WORKER: &str = "worker-model";
const OBSERVER: &str = "observer-model";
const RESULT_A: &str = "first tracked result";
const RESULT_B: &str = "second tracked result";
const ASSIGN_INPUT: &str = "Send both assignments";
const ARM_INPUT: &str = "Yield until a result arrives";

struct RunningServer {
    task: tokio::task::JoinHandle<()>,
    shared: SharedKernel,
    kj: KernelHandle,
    client: RpcClient,
}

impl RunningServer {
    async fn start(config: &SshServerConfig) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        register_root_key(addr, config.root_key());
        let server = SshServer::new(config.clone());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = tokio::task::spawn_local(async move {
            server.run_on_listener_with_kernel_sink(listener, tx).await.unwrap();
        });
        let shared = rx.await.unwrap();
        let client = connect_client(addr).await;
        let (kj, _) = client.bind_kernel().await.unwrap();
        Self { task, shared, kj, client }
    }

    async fn stop(self) {
        drop(self.client);
        self.shared.shutdown.cancel();
        self.shared.kernel.shutdown_runtime_worker().await.unwrap();
        self.task.abort();
        let _ = self.task.await;
    }

    async fn prompt(&self, context: ContextId, input: &str) {
        self.kj.join_context(context, "wake-fixture").await.unwrap();
        self.kj.prompt(input, context).await.unwrap();
        self.idle(context).await;
    }

    async fn idle(&self, context: ContextId) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.shared.kernel.turn_in_flight(context) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("turn settles");
    }
}

struct Provider {
    scripts: Arc<Mutex<HashMap<String, VecDeque<Reply>>>>,
    requests: Arc<Mutex<Vec<Captured>>>,
}

impl Provider {
    async fn start() -> (String, Self) {
        let scripts = Arc::new(Mutex::new(HashMap::<String, VecDeque<Reply>>::new()));
        let plan = scripts.clone();
        let (base, requests) = serve_with(move |req| {
            let body: Value = serde_json::from_str(&req.body).unwrap();
            let model = body["model"].as_str().unwrap();
            plan.lock().unwrap().entry(model.to_owned()).or_default().pop_front()
                .unwrap_or_else(|| reply(400, r#"{"error":{"message":"unexpected fixture request"}}"#))
        }).await;
        (base, Self { scripts, requests })
    }

    fn script(&self, model: &str, replies: impl IntoIterator<Item = Reply>) {
        self.scripts.lock().unwrap().entry(model.to_owned()).or_default().extend(replies);
    }

    fn input(&self, model: &str) -> Vec<Value> {
        self.requests.lock().unwrap().iter()
            .map(|req| serde_json::from_str::<Value>(&req.body).unwrap())
            .filter(|body| body["model"] == model)
            .map(|body| body["input"].clone()).collect()
    }

    async fn wait_for_input(&self, model: &str, count: usize) -> Vec<Value> {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let inputs = self.input(model);
                if inputs.len() >= count { break inputs; }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("script reached its next provider request")
    }

    fn cursor(&self) -> String {
        let input = self.input(LEAD);
        let output = input.last().unwrap().as_array().unwrap().iter()
            .find(|item| item["type"] == "function_call_output" && item["call_id"] == "snapshot")
            .expect("the model read the wait output");
        let cursor = output["output"].as_str().unwrap().trim_end()
            .strip_prefix("@replies: snapshot (0 matches); cursor: ")
            .unwrap_or_else(|| panic!("missing reply snapshot in {output}"));
        assert!(!cursor.is_empty() && !cursor.contains(char::is_whitespace), "{output}");
        cursor.to_owned()
    }
}

async fn provider_endpoint(kj: &KernelHandle, root: ContextId, name: &str, base: &str) {
    command(kj, root, &["backend", "set", name, "--kind", "openai-responses",
        "--base-url", &format!("{base}/v1"), "--key-optional"]).await;
}

async fn setup(server: &RunningServer, base: &str, worker_base: &str) -> (ContextId, ContextId, ContextId, ContextId) {
    let kj = &server.kj;
    server.shared.kernel.vfs().write_all(Path::new("/config/kernel/gate.toml"),
        b"[rc.actor]\nallow = [\"kj drift push\", \"kj drive\", \"kj wait\"]\n").await.unwrap();
    let root = kaijutsu_client::choose_parent(None, &kj.list_contexts().await.unwrap()).unwrap().context_id;
    provider_endpoint(kj, root, "gateway", base).await;
    provider_endpoint(kj, root, "worker-gateway", worker_base).await;
    for (model, character, backend) in [(LEAD, "lead-char", "gateway"), (WORKER, "worker-char", "worker-gateway"), (OBSERVER, "observer-char", "gateway")] {
        command(kj, root, &["backend", "model", "set", backend, model, "--context-window", "128000"]).await;
        command(kj, root, &["character", "create", character, "--rc", "actor"]).await;
        crate::common::seed_character_authority(&server.shared, character, "actor");
        command(kj, root, &["character", "model", "set", character, &format!("{backend}/{model}"), "--max-tokens", "2048"]).await;
    }
    let lead = create_context_as(kj, "lead", "lead-char").await.unwrap();
    let worker = create_context_as(kj, "worker", "worker-char").await.unwrap();
    let observer = create_context_as(kj, "observer", "observer-char").await.unwrap();
    command(kj, root, &["context", "set", "worker", "--supervisor", "lead"]).await;
    // Finish the wake with text, without `done` closing the continuation under test.
    command(kj, root, &["binding", "revoke", "builtin.turn", &lead.to_hex()]).await;
    (root, lead, worker, observer)
}

async fn result_to(server: &RunningServer, provider: &Provider, worker: ContextId, assignment: &str, result: &str) {
    provider.script(WORKER, [shell_call("return-result", &format!("kj drift push .reply-to --assignment '{assignment}' '{result}'")), text("result returned")]);
    server.prompt(worker, "Report the result").await;
}

async fn blocks_of(kj: &KernelHandle, context: ContextId, kind: &str) -> Vec<(String, String, String, String)> {
    blocks_with(&kj.get_blocks(context, &BlockQuery::All).await.unwrap(), kind)
}

fn assignment_for(assignments: &[(String, String, String, String)], goal: &str) -> String {
    assignments.iter().find(|entry| entry.2 == goal).unwrap_or_else(|| panic!("missing {goal} in {assignments:?}")).0.clone()
}

async fn assign_pair(server: &RunningServer, provider: &Provider, lead: ContextId, worker: ContextId) -> (String, String, String) {
    provider.script(LEAD, [shell_call("snapshot", "kj wait --on '@replies' --timeout 0"),
        shell_call("assign-a", "kj drift push 'worker' --assign --reply-to . 'task a'"),
        shell_call("assign-b", "kj drift push 'worker' --assign --reply-to . 'task b'"), text("assigned")]);
    server.prompt(lead, ASSIGN_INPUT).await;
    let assignments = blocks_of(&server.kj, worker, "assignment").await;
    (provider.cursor(), assignment_for(&assignments, "task a"), assignment_for(&assignments, "task b"))
}

async fn assert_no_seed_prompt(kj: &KernelHandle, lead: ContextId) {
    let blocks = kj.get_blocks(lead, &BlockQuery::All).await.unwrap();
    let prompts: Vec<_> = blocks.iter().filter(|block| block.role == Role::User && block.kind == BlockKind::Text)
        .map(|block| block.content.as_str()).collect();
    assert_eq!(prompts, [ASSIGN_INPUT, ARM_INPUT], "only the person wrote prompts");
}

async fn arm_id(kj: &KernelHandle, context: ContextId) -> String {
    let blocks = kj.get_blocks(context, &BlockQuery::All).await.unwrap();
    let call = blocks.iter().find(|block| block.kind == BlockKind::ToolCall && block.tool_use_id.as_deref() == Some("arm"))
        .expect("model issued the arm tool call");
    let result = blocks.iter().find(|block| block.kind == BlockKind::ToolResult && block.parent_id == Some(call.id))
        .expect("the arm tool result was persisted");
    assert!(!result.is_error, "arm rejected: {} {:?}", result.content, result.stderr);
    let id = result.content.strip_prefix("Wake ").and_then(|text| text.split_whitespace().next())
        .unwrap_or_else(|| panic!("no wake ID in preview: {}", result.content));
    crate::actor_delivery_wire::assert_hex32(id, "wake preview ID");
    id.to_owned()
}

fn assert_model_saw_preview(input: &Value, wake_id: &str) {
    let preview = input.as_array().unwrap().iter().find(|item| item["type"] == "function_call_output" && item["call_id"] == "arm")
        .expect("the resumed provider received the arm tool result");
    let text = preview["output"].as_str().unwrap();
    assert!(text.contains(&format!("Wake {wake_id} ")), "arm preview did not preserve the receipt ID: {text}");
}

async fn control_topic(kj: &KernelHandle, root: ContextId, title: &str) -> String {
    let topic = command(kj, root, &["board", "post", ".", "--title", title, "created"]).await.unwrap();
    topic["document_id"].as_str().unwrap().to_owned()
}

fn wait_for_post(topic: &str) -> String {
    format!("kj wait --topic '{topic}' --after 1 --timeout 25")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Arrival {
    BeforeYield,
    AfterRestart,
    AfterCancel,
    DuringCompletionWake,
}

async fn exercise_reply_wake(arrival: Arrival) {
    let (base, provider) = Provider::start().await;
    let config = SshServerConfig::ephemeral(0);
    let mut server = RunningServer::start(&config).await;
    let (root, lead, worker, observer) = setup(&server, &base, &base).await;
    let observed = command(&server.kj, observer, &["wait", "--on", "@replies", "--timeout", "0"]).await.unwrap();
    let observer_cursor = observed["cursor"].as_str().unwrap();
    let (cursor, a, b) = assign_pair(&server, &provider, lead, worker).await;
    provider.script(OBSERVER, [shell_call("assign-other", "kj drift push 'worker' --assign --reply-to . 'other task'"), text("assigned elsewhere")]);
    server.prompt(observer, "Send another assignment").await;
    let assignments = blocks_of(&server.kj, worker, "assignment").await;
    let other = assignment_for(&assignments, "other task");
    let initial = provider.input(LEAD).len();
    assert_eq!(initial, 4);
    if arrival == Arrival::BeforeYield {
        result_to(&server, &provider, worker, &a, RESULT_A).await;
        assert_eq!(blocks_of(&server.kj, lead, "result").await.len(), 1);
        assert_eq!(provider.input(LEAD).len(), initial, "an ordinary wait must not arrange a wake");
    }

    let mut wake_requests = server.shared.kernel.turn_flows().subscribe_filtered("turn.requested", move |event| event.context_id() == lead);
    let mut arm_rounds = 1;
    let controls = if arrival == Arrival::DuringCompletionWake {
        let release_background = control_topic(&server.kj, root, "Background release").await;
        let release_turn = control_topic(&server.kj, root, "Turn release").await;
        let arguments = json!({"command": wait_for_post(&release_background),
            "run_in_background": true, "wake_on_completion": true}).to_string();
        provider.script(LEAD, [response(&[json!({"type":"response.output_item.done", "item":{
            "type":"function_call", "name":"shell", "call_id":"background-check", "arguments": arguments}})])]);
        arm_rounds += 1;
        Some((release_background, release_turn))
    } else { None };
    provider.script(LEAD, [shell_call("arm", &format!("kj yield --wake-on '@replies' --since '{cursor}' --expires 5m"))]);
    if let Some((_, release_turn)) = &controls {
        provider.script(LEAD, [shell_call("hold-completion", &wait_for_post(release_turn)), text("completion observed")]);
    } else {
        provider.script(LEAD, [text("wake observed")]);
    }
    server.kj.prompt(ARM_INPUT, lead).await.unwrap();
    let arm = tokio::time::timeout(Duration::from_secs(10), wake_requests.recv()).await.unwrap().unwrap();
    let arm_turn = arm.payload.turn_id();
    server.idle(lead).await;
    let preview_id = arm_id(&server.kj, lead).await;
    let wake_id = preview_id.as_str();
    assert_eq!(provider.input(LEAD).len(), initial + arm_rounds,
        "accepted yield ends its own tool round without another provider request");
    if arrival == Arrival::BeforeYield {
        assert!(provider.input(LEAD).last().unwrap().to_string().contains(RESULT_A));
        let seen = command(&server.kj, root, &["context", "wake-status", wake_id]).await.unwrap();
        let result = blocks_of(&server.kj, lead, "result").await;
        assert_eq!(seen["state"], "coalesced", "{seen}");
        assert_eq!(seen["message_id"], result[0].1);
        assert_eq!(seen["remaining_wakes"], 0);
        result_to(&server, &provider, worker, &other, "result for a different actor").await;
        let outside = command(&server.kj, observer, &["wait", "--on", "@replies", "--since", observer_cursor, "--timeout", "0"]).await.unwrap();
        assert_eq!(outside["matches"].as_array().unwrap().len(), 1);
        assert_eq!(outside["matches"][0]["assignment_id"], other);
        result_to(&server, &provider, worker, &b, RESULT_B).await;
        assert!(tokio::time::timeout(Duration::from_millis(300), wake_requests.recv()).await.is_err(),
            "a reply already in the yielding model's input does not start a second turn");
        assert_eq!(provider.input(LEAD).len(), initial + 1);
        assert_no_seed_prompt(&server.kj, lead).await;
        server.stop().await;
        return;
    }
    if let Some((release_background, release_turn)) = controls {
        command(&server.kj, root, &["board", "reply", &release_background, "job settled"]).await;
        let completion = tokio::time::timeout(Duration::from_secs(10), wake_requests.recv()).await
            .expect("completed background shell starts its existing wake").unwrap();
        let completion_id = completion.payload.turn_id();
        assert_ne!(completion_id, arm_turn);
        result_to(&server, &provider, worker, &a, RESULT_A).await;
        assert!(server.kj.turn_in_flight(lead).await.unwrap(), "completion turn is waiting on the second control");
        assert!(wake_requests.try_recv().is_none(), "the reply cannot admit another turn while busy");
        command(&server.kj, root, &["board", "reply", &release_turn, "continue"]).await;
        server.idle(lead).await;
        let status = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let status = command(&server.kj, root, &["context", "wake-status", wake_id]).await.unwrap();
                if status["state"] != "armed" { break status; }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("the reply seen by the completion turn must settle the arm");
        assert_eq!(status["state"], "coalesced", "{status}");
        assert_eq!(status["remaining_wakes"], 0, "{status}");
        let inputs = provider.input(LEAD);
        assert_eq!(inputs.len(), initial + arm_rounds + 2);
        assert_model_saw_preview(&inputs[initial + arm_rounds], wake_id);
        assert!(inputs.last().unwrap().to_string().contains(RESULT_A));
        result_to(&server, &provider, worker, &b, RESULT_B).await;
        assert!(tokio::time::timeout(Duration::from_millis(300), wake_requests.recv()).await.is_err(),
            "neither the coalesced reply nor a later reply can start another turn");
        assert_eq!(provider.input(LEAD).len(), inputs.len());
        assert_no_seed_prompt(&server.kj, lead).await;
        server.stop().await;
        return;
    }
    if arrival == Arrival::AfterCancel {
        let canceled = command(&server.kj, root, &["context", "wake-cancel", wake_id]).await.unwrap();
        assert_eq!(canceled["wake_id"], wake_id);
        assert_eq!(canceled["state"], "canceled");
        assert_eq!(canceled["remaining_wakes"], 0);
        result_to(&server, &provider, worker, &a, RESULT_A).await;
        let results = blocks_of(&server.kj, lead, "result").await;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, a);
        assert_eq!(results[0].2, RESULT_A, "canceling the wake does not cancel the assignment");
        assert!(tokio::time::timeout(Duration::from_millis(300), wake_requests.recv()).await.is_err(),
            "a canceled request cannot admit a turn");
        assert_eq!(provider.input(LEAD).len(), initial + 1);
        assert_no_seed_prompt(&server.kj, lead).await;
        server.stop().await;
        return;
    }
    if arrival == Arrival::AfterRestart {
        let pending = command(&server.kj, root, &["context", "wake-status", wake_id]).await.unwrap();
        assert_eq!(pending["wake_id"], wake_id);
        assert_eq!(pending["context_id"], lead.to_hex());
        assert_eq!(pending["state"], "armed");
        assert_eq!(pending["remaining_wakes"], 1);
        drop(wake_requests);
        server.stop().await;
        server = RunningServer::start(&config).await;
        let recovered = command(&server.kj, root, &["context", "wake-status", wake_id]).await.unwrap();
        assert_eq!(recovered, pending, "the armed request survives restart");
        wake_requests = server.shared.kernel.turn_flows().subscribe_filtered("turn.requested", move |event| event.context_id() == lead);

        result_to(&server, &provider, worker, &other, "result for a different actor").await;
        assert_eq!(blocks_of(&server.kj, observer, "result").await[0].0, other);
        // Ordinary drift resembling a tracked result has no assignment receipt, even after release.
        let author = server.shared.kernel_db.lock().context_holder(worker).unwrap().unwrap();
        let held = server.shared.documents.insert_held_drift_block_as(lead, None,
            format!("[result {a} message {a}]\nnot a tracked result"), worker, None, DriftKind::Push, author).unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(300), wake_requests.recv()).await.is_err(),
            "neither a different actor's result nor held drift is eligible");
        server.shared.documents.settle_held_drift(lead, &held, true).unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(300), wake_requests.recv()).await.is_err(),
            "releasing ordinary drift does not turn it into a tracked result");
        let dismissed = server.shared.documents.insert_held_drift_block_as(lead, None,
            "sealed fixture text", worker, None, DriftKind::Push, author).unwrap();
        server.shared.documents.settle_held_drift(lead, &dismissed, false).unwrap();
        assert_eq!(provider.input(LEAD).len(), initial + 1);
        result_to(&server, &provider, worker, &a, RESULT_A).await;
    }

    let wake = tokio::time::timeout(Duration::from_secs(10), wake_requests.recv()).await
        .expect("one-shot yield must admit a wake for the tracked reply").unwrap();
    assert_ne!(wake.payload.turn_id(), arm_turn);
    server.idle(lead).await;
    let inputs = provider.input(LEAD);
    assert_eq!(inputs.len(), initial + 2);
    let wake_input = inputs.last().unwrap().to_string();
    assert!(wake_input.contains(RESULT_A), "the admitted wake sees the tracked reply: {wake_input}");
    assert!(!wake_input.contains("sealed fixture text"), "dismissed drift must not reach the provider");
    assert!(!wake_input.contains("result for a different actor"));

    let delivered = blocks_of(&server.kj, lead, "result").await.into_iter()
        .find(|entry| entry.0 == a && entry.2 == RESULT_A).expect("the tracked first result is durable");
    let spent = command(&server.kj, root, &["context", "wake-status", wake_id]).await.unwrap();
    assert_eq!(spent["wake_id"], wake_id);
    assert_eq!(spent["message_id"], delivered.1);
    assert!(matches!(spent["state"].as_str(), Some("admitted" | "started")), "{spent}");
    assert_eq!(spent["remaining_wakes"], 0);
    let recorded = spent["turn_id"].as_str().and_then(|id| kaijutsu_types::TurnId::parse(id).ok());
    assert_eq!(recorded, Some(wake.payload.turn_id()));
    drop(wake_requests);
    server.stop().await;
    server = RunningServer::start(&config).await;
    let recovered = command(&server.kj, root, &["context", "wake-status", wake_id]).await.unwrap();
    assert_eq!(recovered, spent, "the spent admission receipt survives restart");
    wake_requests = server.shared.kernel.turn_flows().subscribe_filtered("turn.requested", move |event| event.context_id() == lead);
    result_to(&server, &provider, worker, &b, RESULT_B).await;
    let results = blocks_of(&server.kj, lead, "result").await;
    for (id, body) in [(&a, RESULT_A), (&b, RESULT_B)] {
        assert_eq!(results.iter().filter(|entry| &entry.0 == id && entry.2 == body).count(), 1);
    }
    assert!(tokio::time::timeout(Duration::from_millis(300), wake_requests.recv()).await.is_err(),
        "a second tracked result must not spend the one-shot wake again");
    assert_eq!(provider.input(LEAD).len(), initial + 2);
    assert_no_seed_prompt(&server.kj, lead).await;
    server.stop().await;
}

#[test]
fn reply_seen_between_wait_and_yield_coalesces_without_another_turn() {
    run_local(|| exercise_reply_wake(Arrival::BeforeYield));
}

#[test]
fn pending_and_spent_reply_wake_survive_restart() {
    run_local(|| exercise_reply_wake(Arrival::AfterRestart));
}

#[test]
fn canceling_a_reply_wake_leaves_the_assignment_deliverable() {
    run_local(|| exercise_reply_wake(Arrival::AfterCancel));
}

#[test]
fn a_completion_wake_already_running_takes_the_reply_without_a_second_turn() {
    run_local(|| exercise_reply_wake(Arrival::DuringCompletionWake));
}

#[test]
fn a_reply_already_in_the_arm_input_does_not_hide_the_next_reply() {
    run_local(|| async {
        let (base, provider) = Provider::start().await;
        let (worker_base, worker_provider) = Provider::start().await;
        let config = SshServerConfig::ephemeral(0);
        let server = RunningServer::start(&config).await;
        let (root, lead, worker, _) = setup(&server, &base, &worker_base).await;
        let (cursor, a, b) = assign_pair(&server, &provider, lead, worker).await;
        let initial = provider.input(LEAD).len();
        let release = control_topic(&server.kj, root, "Release arm input").await;
        let mut requests = server.shared.kernel.turn_flows().subscribe_filtered("turn.requested", move |event| event.context_id() == lead);
        let mut arm = shell_call("arm", &format!("kj yield --wake-on '@replies' --since '{cursor}' --expires 5m"));
        // The provider holds its arm response while the worker delivers on its separate endpoint.
        arm.delay = Duration::from_secs(5);
        provider.script(LEAD, [shell_call("load-first-reply", &wait_for_post(&release)), arm, text("second reply observed")]);
        server.kj.prompt(ARM_INPUT, lead).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(10), requests.recv()).await.unwrap().unwrap();
        result_to(&server, &worker_provider, worker, &a, RESULT_A).await;
        command(&server.kj, root, &["board", "reply", &release, "continue"]).await;
        let posted = provider.wait_for_input(LEAD, initial + 2).await;
        let arm_input = posted.last().unwrap().to_string();
        assert!(arm_input.contains(RESULT_A));
        assert!(!arm_input.contains(RESULT_B));
        result_to(&server, &worker_provider, worker, &b, RESULT_B).await;
        let blocks = server.kj.get_blocks(lead, &BlockQuery::All).await.unwrap();
        assert!(blocks_with(&blocks, "result").iter().any(|entry| entry.0 == b && entry.2 == RESULT_B));
        assert!(!blocks.iter().any(|block| block.tool_use_id.as_deref() == Some("arm")),
            "the second delivery must commit before the model emits yield");
        server.idle(lead).await;
        let preview_id = arm_id(&server.kj, lead).await;
        let wake_id = preview_id.as_str();
        let wake = tokio::time::timeout(Duration::from_secs(10), requests.recv()).await;
        if wake.is_err() {
            let status = command(&server.kj, root, &["context", "wake-status", wake_id]).await.unwrap();
            panic!("an unseen second reply must start one wake; final receipt: {status}");
        }
        server.idle(lead).await;
        let inputs = provider.input(LEAD);
        assert_eq!(inputs.len(), initial + 3);
        assert!(inputs.last().unwrap().to_string().contains(RESULT_B));
        let status = command(&server.kj, root, &["context", "wake-status", wake_id]).await.unwrap();
        let results = blocks_with(&blocks, "result");
        let message = results.iter().find(|entry| entry.0 == b && entry.2 == RESULT_B).unwrap();
        assert_eq!(status["message_id"], message.1);
        assert_eq!(status["remaining_wakes"], 0);
        assert_no_seed_prompt(&server.kj, lead).await;
        server.stop().await;
    });
}

#[test]
fn a_same_epoch_rearm_refuses_cleanly_without_disturbing_the_existing_budget() {
    run_local(|| async {
        let (base, provider) = Provider::start().await;
        let config = SshServerConfig::ephemeral(0);
        let server = RunningServer::start(&config).await;
        let (root, lead, worker, _) = setup(&server, &base, &base).await;
        let (cursor, a, b) = assign_pair(&server, &provider, lead, worker).await;
        let initial = provider.input(LEAD).len();
        let release = control_topic(&server.kj, root, "Release same-epoch completion").await;
        let arguments = json!({"command": wait_for_post(&release), "run_in_background": true, "wake_on_completion": true}).to_string();
        let start_background = response(&[json!({"type":"response.output_item.done", "item":{
            "type":"function_call", "name":"shell", "call_id":"background-check", "arguments": arguments}})]);
        let arm = format!("kj yield --wake-on '@replies' --since '{cursor}' --expires 5m");
        provider.script(LEAD, [start_background, shell_call("arm", &arm), shell_call("rearm", &arm),
            text("kept the original request"), text("first reply observed")]);
        let mut requests = server.shared.kernel.turn_flows().subscribe_filtered("turn.requested", move |event| event.context_id() == lead);
        server.prompt(lead, ARM_INPUT).await;
        let first = tokio::time::timeout(Duration::from_secs(10), requests.recv()).await.unwrap().unwrap();
        assert_eq!(provider.input(LEAD).len(), initial + 2);
        let preview_id = arm_id(&server.kj, lead).await;
        let wake_id = preview_id.as_str();
        let existing = command(&server.kj, root, &["context", "wake-status", wake_id]).await.unwrap();
        assert_eq!(existing["state"], "armed");
        command(&server.kj, root, &["board", "reply", &release, "job settled"]).await;
        let completion = tokio::time::timeout(Duration::from_secs(10), requests.recv()).await.unwrap().unwrap();
        assert_ne!(first.payload.turn_id(), completion.payload.turn_id());
        server.idle(lead).await;
        let inputs = provider.input(LEAD);
        assert_eq!(inputs.len(), initial + 4, "rejected rearm keeps the model's current turn alive");
        let input = inputs.last().unwrap().as_array().unwrap();
        let feedback: Vec<_> = input.iter().filter(|item| item["call_id"] == "rearm")
            .filter_map(|item| item["output"].as_str())
            .chain(input.iter().filter_map(|item| item["content"].as_array()).flatten()
                .filter_map(|part| part["text"].as_str()).filter(|text| text.starts_with("kj yield was not accepted")))
            .collect();
        assert!(feedback.iter().all(|line| !line.contains("UNIQUE constraint")), "SQLite error leaked into model feedback: {feedback:?}");
        assert!(feedback.iter().any(|line| line.contains(wake_id) && line.contains("wake-status") && line.contains("wake-cancel")),
            "refusal identifies the existing wake and how to inspect or cancel it: {feedback:?}");
        let still_armed = command(&server.kj, root, &["context", "wake-status", wake_id]).await.unwrap();
        assert_eq!(still_armed, existing, "refusal preserves the original registration");
        result_to(&server, &provider, worker, &a, RESULT_A).await;
        let admitted = tokio::time::timeout(Duration::from_secs(10), requests.recv()).await.unwrap().unwrap();
        assert_ne!(admitted.payload.turn_id(), completion.payload.turn_id());
        server.idle(lead).await;
        result_to(&server, &provider, worker, &b, RESULT_B).await;
        assert!(tokio::time::timeout(Duration::from_millis(300), requests.recv()).await.is_err(), "only the original budget was available");
        assert_eq!(provider.input(LEAD).len(), initial + 5);
        assert_no_seed_prompt(&server.kj, lead).await;
        server.stop().await;
    });
}
