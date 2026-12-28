//! e2e: **a model's turn holds on its own ask.** A gated tool call leaves a
//! durable ask, and the turn that made the call waits for the answer instead
//! of ending at the gate. The approval worker still runs the approved
//! command; the model reads its real output, or the denial, as the tool
//! result in the same turn. `docs/approval-identity.md`, "The turn holds".
//!
//! Driven through real surfaces on a live server: a scripted mock model makes
//! the call inside `kj drive`, and the assigned reviewer answers with
//! `kj ledger allow|deny` from its own authenticated connection.

use crate::common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use common::run_local;
use kaijutsu_client::{KernelHandle, KeySource, RpcClient, ServerEvent, SshClient, SshConfig, turn_events_channel};
use kaijutsu_kernel::llm::{ContentBlock, Message, MessageContent, MockClient, Provider, stream::StreamEvent};
use kaijutsu_kernel::mcp::{AskSpec, GlobPattern, HookAction, HookEntry, HookId};
use kaijutsu_server::{AuthDb, SharedKernel, SshServer, SshServerConfig};
use kaijutsu_types::{BlockKind, ContextId, PrincipalId, Status};
use russh::keys::{Algorithm, PrivateKey};
use tokio::sync::broadcast::Receiver;

/// Poll until `check` holds, or fail: every wait here is on work a
/// background driver does, so a timeout is the bug.
async fn wait_for(label: &str, mut check: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline {
        if check() { return; }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {label}");
}

async fn turn_end(rx: &mut Receiver<ServerEvent>, context: ContextId) -> ServerEvent {
    loop {
        match tokio::time::timeout(Duration::from_secs(20), rx.recv()).await {
            Ok(Ok(ev @ ServerEvent::TurnCompleted { context_id, .. }))
            | Ok(Ok(ev @ ServerEvent::TurnFailed { context_id, .. }))
                if context_id == context => return ev,
            Ok(Ok(_)) => continue,
            Ok(Err(e)) => panic!("turn push channel error: {e}"),
            Err(_) => panic!("timed out waiting for a turn event on {context}"),
        }
    }
}

fn done(stop: &str) -> StreamEvent {
    StreamEvent::Done { stop_reason: Some(stop.into()), input_tokens: None, output_tokens: None, extra: None }
}

fn shell_write(id: &str, command: &str) -> StreamEvent {
    StreamEvent::ToolUse { id: id.into(), name: "shell".into(), input: serde_json::json!({ "command": command }), signature: None }
}

fn reply(text: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::TextStart, StreamEvent::TextDelta(text.into()), StreamEvent::TextEnd, done("end_turn")]
}

/// The tool results a request carried, in order, as (id, content, is_error).
fn tool_results(request: &[Message]) -> Vec<(String, String, bool)> {
    request.iter().flat_map(|m| match &m.content {
        MessageContent::Blocks(blocks) => blocks.iter().filter_map(|b| match b {
            ContentBlock::ToolResult { tool_use_id, content, is_error } => Some((tool_use_id.clone(), content.clone(), *is_error)),
            _ => None,
        }).collect(),
        _ => Vec::new(),
    }).collect()
}

/// A model performer and its reviewer on distinct connections, and a
/// scratch directory for the commands to leave markers in.
struct Held {
    _performer_client: RpcClient,
    _reviewer_client: RpcClient,
    performer_kj: KernelHandle,
    reviewer_kj: KernelHandle,
    server: SharedKernel,
    context: ContextId,
    reviewer_context: ContextId,
    scratch: tempfile::TempDir,
    _tmp: tempfile::TempDir,
}

impl Held {
    async fn new(label: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let auth_db_path = tmp.path().join("auth.db");
        let performer = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let performer_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let reviewer_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let auth_db = AuthDb::open(&auth_db_path).unwrap();
        auth_db.add_key(performer, performer_key.public_key(), Some("held-performer")).unwrap();
        auth_db.add_key(reviewer, reviewer_key.public_key(), Some("held-reviewer")).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut config = SshServerConfig::ephemeral(addr.port());
        // Setup runs as non-root principals, whose uncovered statements ask;
        // only the model's own calls should reach a reviewer here.
        common::allow_in_shipped_gate(&config, &["kj context create", "kj drive", "kj binding allow", "cd", "pwd"]);
        config.auth_db_path = Some(auth_db_path);
        let rc_root = config.config_mounts.host_dir(kaijutsu_types::paths::RC_ROOT);
        let held_auth = "version = 1\n[native]\ngrants = [\n  \"builtin.block:block_read\", \"builtin.file:read\", \"builtin.resources\", \"builtin.tool_search\", \"builtin.kernel_info\", \"builtin.turn\",\n  \"facade:shell\", \"facade:edit_input\", \"facade:submit_input\", \"facade:commit_capture\",\n  \"supervise\", \"drive\", \"drift\"\n]\noptional = [\"builtin.file\", \"builtin.file:glob\"]\n";
        for name in ["held-performer", "held-reviewer"] {
            kaijutsu_kernel::authority_seed::write_authority_file_if_absent(&rc_root, name, held_auth).unwrap();
        }
        common::bootstrap_mock(&config, "mock-model").await;
        let (kernel_tx, kernel_rx) = tokio::sync::oneshot::channel();
        tokio::task::spawn_local(async move {
            SshServer::new(config).run_on_listener_with_kernel_sink(listener, kernel_tx).await.unwrap();
        });
        let server = kernel_rx.await.unwrap();
        {
            let db = server.kernel_db.lock();
            for (principal_id, name) in [(performer, "held-performer"), (reviewer, "held-reviewer")] {
                db.insert_character(&kaijutsu_kernel::kernel_db::CharacterRow { rc_dir: Some("banto".into()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id, name: name.into(), created_at: kaijutsu_types::now_millis() as i64,
                    retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
                }).unwrap();
            }
        }
        let connect = |key: PrivateKey| async move {
            let config = SshConfig { host: addr.ip().to_string(), port: addr.port(), username: "held".into(),
                key_source: KeySource::InMemory(Arc::new(key)), host_key_policy: kaijutsu_client::HostKeyPolicy::AcceptAny };
            let mut ssh = SshClient::new(config);
            let channel = ssh.connect().await.unwrap();
            let mut client = RpcClient::new(channel.into_stream()).await.unwrap();
            client.retain_ssh_session(ssh);
            client
        };
        let performer_client = connect(performer_key).await;
        let reviewer_client = connect(reviewer_key).await;
        let (performer_kj, _) = performer_client.bind_kernel().await.unwrap();
        let (reviewer_kj, _) = reviewer_client.bind_kernel().await.unwrap();
        let context = common::seed_context(&server, performer, label).await.unwrap();
        let reviewer_context = common::seed_context(&server, reviewer, &format!("{label}-review")).await.unwrap();
        server.kernel_db.lock().assign_test_review_recasting(context, Some(performer), Some(reviewer)).unwrap();
        // The reviewer answers from its own seat: a character runs shell in the context it performs.
        server.kernel_db.lock().assign_test_review_recasting(reviewer_context, Some(reviewer), None).unwrap();
        performer_kj.join_context(context, label).await.unwrap();
        Self {
            _performer_client: performer_client, _reviewer_client: reviewer_client,
            performer_kj, reviewer_kj, server, context, reviewer_context,
            scratch: tempfile::tempdir().unwrap(), _tmp: tmp,
        }
    }

    fn marker(&self, name: &str) -> PathBuf { self.scratch.path().join(name) }

    /// A pre_call hook that asks before any `tool` call in this context. Its
    /// ask stores no command: allowing it lets the call itself proceed.
    async fn ask_before(&self, tool: &str) {
        if tool == "glob" {
            common::seed_grant(&self.server, self.context, "builtin.file:glob").await;
        }
        self.server.kernel.broker().hooks().write().await.pre_call.entries.push(HookEntry {
            id: HookId(format!("held-ask-{tool}")),
            match_instance: None,
            match_tool: Some(GlobPattern(tool.into())),
            match_context: Some(self.context),
            match_principal: None,
            action: HookAction::Ask(AskSpec { description: Some(format!("a human looks at every {tool}")) }),
            priority: 0,
            kaish_script_id: None,
        });
    }

    async fn script_model(&self, script: Vec<Vec<StreamEvent>>) -> (Arc<parking_lot::Mutex<Vec<Vec<Message>>>>, Receiver<ServerEvent>) {
        let (mock, sent) = MockClient::new("").with_scripted_stream(script).recording_sent_messages();
        self.server.kernel.llm().write().await.register("mock", Arc::new(Provider::Mock(mock)));
        let (callback, events) = turn_events_channel(32);
        self.performer_kj.subscribe_turn_events(callback).await.unwrap();
        (sent, events)
    }

    /// Script the model, subscribe to turn events, and start one drive.
    async fn drive(&self, script: Vec<Vec<StreamEvent>>) -> (Arc<parking_lot::Mutex<Vec<Vec<Message>>>>, Receiver<ServerEvent>) {
        let (sent, events) = self.script_model(script).await;
        let admitted = self.performer_kj.execute_kj_quiet(self.context,
            &["drive".into(), "--prompt".into(), "run it".into()]).await.unwrap();
        assert_eq!(admitted.exit_code, 0, "{}", admitted.stderr);
        (sent, events)
    }

    /// The pending asks this context's turn raised, oldest first.
    fn pending(&self) -> Vec<approval_ledger::types::ApprovalRow> {
        self.server.kernel_db.lock().list_pending_asks().unwrap().into_iter()
            .filter(|row| row.context_id == self.context.as_bytes().to_vec()).collect()
    }

    async fn wait_for_asks(&self, count: usize) -> Vec<String> {
        wait_for(&format!("{count} pending ask(s)"), || self.pending().len() >= count).await;
        self.pending().into_iter().map(|row| row.request_id).collect()
    }

    /// Answer from the reviewer's own seat, the way a human does.
    async fn answer(&self, request_id: &str, allow: bool) {
        self.answer_with(request_id, if allow { "allow" } else { "deny" }).await
    }

    /// `allow --remember always`. Only a person makes a standing allow rule,
    /// so the reviewer is one for the length of the answer.
    async fn allow_always_as_a_person(&self, request_id: &str) {
        let reviewer = {
            let db = self.server.kernel_db.lock();
            let row = db.get_approval(request_id).unwrap().expect("the ask");
            kaijutsu_types::PrincipalId::try_from_slice(&row.reviewer_id.expect("a reviewer")).unwrap()
        };
        self.server.kernel_db.lock().update_character_root(reviewer, true).unwrap();
        let answered = kaijutsu_kernel::kj::ledger::decide_ask(
            &self.server.kernel, reviewer, None, request_id, kaijutsu_types::AskVerdict::Allow,
            Some(kaijutsu_types::Remember { scope: kaijutsu_types::RememberScope::Always, family: false }), true,
        );
        self.server.kernel_db.lock().update_character_root(reviewer, false).unwrap();
        answered.expect("the person's answer");
    }

    /// Answer with `verb` and any flags, e.g. `allow --remember always`.
    async fn answer_with(&self, request_id: &str, verb: &str) {
        self.reviewer_kj.join_context(self.reviewer_context, "held-review").await.unwrap();
        let (verb, flags) = verb.split_once(' ').unwrap_or((verb, ""));
        self.reviewer_kj.shell_execute(&format!("kj ledger {verb} {request_id} {flags}"), self.reviewer_context, true)
            .await.expect("shell_execute for the answer");
        wait_for("the answer to land in the ledger", || matches!(
            self.server.kernel_db.lock().get_approval(request_id).unwrap(),
            Some(row) if matches!(row.status, kaijutsu_kernel::ApprovalStatus::Allowed | kaijutsu_kernel::ApprovalStatus::Denied)
        )).await;
    }

    async fn deny_with_reason(&self, request_id: &str, reason: &str) {
        let answer = self.reviewer_kj.execute_kj_quiet(self.reviewer_context,
            &["ledger".into(), "deny".into(), request_id.into(), "--reason".into(), reason.into()]).await.unwrap();
        assert_eq!(answer.exit_code, 0, "{}{}", answer.stdout, answer.stderr);
    }

    fn approval(&self, request_id: &str) -> approval_ledger::types::ApprovalRow {
        self.server.kernel_db.lock().get_approval(request_id).unwrap().expect("the ask row")
    }

    fn blocks(&self) -> Vec<kaijutsu_types::BlockSnapshot> {
        self.server.kernel.blocks().block_snapshots(self.context).unwrap()
    }

    fn result_block(&self, tool_use_id: &str) -> kaijutsu_types::BlockSnapshot {
        self.blocks().into_iter()
            .find(|b| b.kind == BlockKind::ToolResult && b.tool_use_id.as_deref() == Some(tool_use_id))
            .unwrap_or_else(|| panic!("no result block for {tool_use_id}"))
    }

    /// Nothing but the turn itself reports the outcome: no seed, no
    /// follow-up prompt.
    fn assert_no_seed(&self) {
        let seeds: Vec<_> = self.blocks().into_iter()
            .filter(|b| b.kind == BlockKind::Text && b.role != kaijutsu_types::Role::Model
                && (b.content.contains("the action you were waiting on") || b.content.contains("approved and ran")))
            .map(|b| b.content).collect();
        assert!(seeds.is_empty(), "a held turn reads its own result; no seed may be written: {seeds:?}");
    }

    /// Rehydrating the log sends the bytes the turn sent.
    fn assert_rehydrates_as_sent(&self, sent: &[Message], final_text: &str) {
        let mut mailbox = kaijutsu_kernel::ConversationMailbox::new();
        mailbox.catch_up(&self.blocks());
        let mut expected = sent.to_vec();
        expected.push(Message::assistant(final_text));
        let replayed: Vec<serde_json::Value> = mailbox.snapshot().iter().map(|m| serde_json::to_value(m).unwrap()).collect();
        let expected: Vec<serde_json::Value> = expected.iter().map(|m| serde_json::to_value(m).unwrap()).collect();
        if let Some(i) = (0..replayed.len().max(expected.len())).find(|&i| replayed.get(i) != expected.get(i)) {
            panic!("message {i} differs\nreplayed: {:#}\nsent: {:#}",
                replayed.get(i).unwrap_or(&serde_json::Value::Null), expected.get(i).unwrap_or(&serde_json::Value::Null));
        }
    }

    async fn close(self) {
        self.server.kernel.shutdown_runtime_worker().await.unwrap();
    }
}

#[test]
fn a_removed_cwd_returns_a_tool_error_without_opening_an_ask() {
    run_local(|| async {
        use kaijutsu_kernel::runtime::prompt::{PromptSource, submit};
        let h = Held::new("held-missing-cwd").await;
        let removed = h.marker("removed");
        std::fs::create_dir(&removed).unwrap();
        let setup = common::shell_exec_wait(&h.performer_kj, &format!("cd {}", removed.display()), h.context).await;
        assert_eq!(setup.2, Status::Done, "cd: {}", setup.1);
        std::fs::remove_dir(&removed).unwrap();
        let marker = h.marker("must-not-run");
        let (sent, mut events) = h.script_model(vec![
            vec![shell_write("missing-cwd", &format!("echo ran > {}", marker.display())), done("tool_use")],
            vec![shell_write("recovered-cwd", "pwd"), done("tool_use")],
            reply("understood"),
        ]).await;
        let principal = h.server.kernel_db.lock().get_context(h.context).unwrap().unwrap().performer.unwrap();
        submit(&h.server.kernel, h.context, principal, kaijutsu_types::SessionId::new(),
            PromptSource::Text { content: "Try the shell twice".into() }).await.unwrap();
        wait_for("both shell results or an unexpected ask", || sent.lock().len() >= 3 || !h.pending().is_empty()).await;
        let pending = h.pending();
        assert!(pending.is_empty(), "neither shell call should raise an ask: {pending:?}");
        assert!(matches!(turn_end(&mut events, h.context).await, ServerEvent::TurnCompleted { .. }));
        let sent = sent.lock().clone();
        let results = tool_results(&sent[1]);
        let refused = results.iter().find(|r| r.0 == "missing-cwd").expect("the model received the missing-cwd result");
        assert!(refused.2 && refused.1.contains("no longer exists") && refused.1.contains("nothing was run"), "{refused:?}");
        assert!(refused.1.contains(h.scratch.path().to_str().unwrap()), "{refused:?}");
        let results = tool_results(&sent[2]);
        let recovered = results.iter().find(|r| r.0 == "recovered-cwd").unwrap();
        assert!(!recovered.2 && recovered.1.contains(h.scratch.path().to_str().unwrap()), "{recovered:?}");
        assert!(!marker.exists(), "the refused command must not run in the recovered directory");
        h.close().await;
    });
}

#[test]
fn file_tools_follow_the_cwd_persisted_by_shell_write() {
    run_local(|| Box::pin(async {
        let h = Held::new("held-file-cwd").await;
        let new = h.marker("new");
        std::fs::create_dir(&new).unwrap();
        std::fs::write(h.marker("target.txt"), "old cwd\n").unwrap();
        std::fs::write(new.join("target.txt"), "new cwd\n").unwrap();
        let initial = common::shell_exec_wait(&h.performer_kj, &format!("cd {}", h.scratch.path().display()), h.context).await;
        assert_eq!(initial.2, Status::Done, "cd: {}", initial.1);
        common::seed_grant(&h.server, h.context, "builtin.file").await;
        let tool = |id: &str, name: &str, input| StreamEvent::ToolUse {
            id: id.into(), name: name.into(), input, signature: None,
        };
        let (sent, mut events) = h.drive(vec![
            vec![shell_write("cd", "cd new"), done("tool_use")],
            vec![
                tool("read", "builtin_file__read", serde_json::json!({"path": "target.txt"})),
                tool("write", "write", serde_json::json!({"path": "created.txt", "content": "created"})),
                done("tool_use"),
            ],
            vec![tool("edit", "edit", serde_json::json!({"path": "target.txt", "old_string": "new cwd", "new_string": "edited"})), done("tool_use")],
            reply("done"),
        ]).await;
        assert!(matches!(turn_end(&mut events, h.context).await, ServerEvent::TurnCompleted { .. }));
        let sent = sent.lock().clone();
        let results = tool_results(sent.last().unwrap());
        for id in ["cd", "read", "write", "edit"] {
            let result = results.iter().find(|r| r.0 == id).unwrap();
            assert!(!result.2, "{result:?}");
            if id == "read" { assert!(result.1.contains("new cwd"), "{result:?}"); }
        }
        assert_eq!(std::fs::read_to_string(new.join("target.txt")).unwrap(), "edited\n");
        assert_eq!(std::fs::read_to_string(new.join("created.txt")).unwrap(), "created");
        assert_eq!(std::fs::read_to_string(h.marker("target.txt")).unwrap(), "old cwd\n");
        assert!(!h.marker("created.txt").exists());
        h.close().await;
    }));
}

/// The model asks, the reviewer allows, and the same turn continues with the
/// command's real output as its tool result.
///
/// Falsified by ending the turn at the gate: the first `kj drive` completes
/// with one request sent, and the output arrives later as a seed.
#[test]
fn an_allowed_ask_continues_the_same_turn_with_the_real_output() {
    run_local(|| async {
        let h = Held::new("held-allow").await;
        let marker = h.marker("allowed");
        let command = format!("echo held-ran | tee -a {}", marker.display());
        let (sent, mut events) = h.drive(vec![
            vec![shell_write("held-1", &command), done("tool_use")],
            reply("saw it"),
        ]).await;

        let asks = h.wait_for_asks(1).await;
        wait_for("the turn to hold on its ask", || h.server.kernel.turn_holds_ask(&asks[0])).await;
        assert_eq!(sent.lock().len(), 1, "the model is not asked again while its call waits");
        assert!(h.server.kernel.turn_in_flight(h.context), "the turn holds while its ask is pending");
        assert!(!marker.exists(), "nothing runs before the answer");

        h.answer(&asks[0], true).await;
        assert!(matches!(turn_end(&mut events, h.context).await, ServerEvent::TurnCompleted { .. }));

        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2, "one turn, two requests");
        let results = tool_results(&sent[1]);
        assert_eq!(results.len(), 1);
        assert!(results[0].1.contains("held-ran"), "the model reads the real output: {results:?}");
        assert!(!results[0].2);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "held-ran\n", "the command ran exactly once");
        assert_eq!(h.result_block("held-1").status, Status::Done);
        assert!(h.approval(&asks[0]).status == kaijutsu_kernel::ApprovalStatus::Allowed);
        assert!(!h.server.kernel_db.lock().undelivered_answers().unwrap().iter().any(|a| a.request_id == asks[0]),
            "delivery spent the answer");
        h.assert_no_seed();
        h.assert_rehydrates_as_sent(&sent[1], "saw it");
        h.close().await;
    });
}

/// A denial is the tool result; nothing runs and the model continues.
#[test]
fn a_denied_ask_returns_the_denial_in_the_same_turn() {
    run_local(|| async {
        let h = Held::new("held-deny").await;
        let marker = h.marker("denied");
        let command = format!("echo must-not-run | tee {}", marker.display());
        let (sent, mut events) = h.drive(vec![
            vec![shell_write("held-2", &command), done("tool_use")],
            reply("understood"),
        ]).await;

        let asks = h.wait_for_asks(1).await;
        let reason = "Use the generated report instead.\nThe source file stays unchanged.";
        h.deny_with_reason(&asks[0], reason).await;
        assert!(matches!(turn_end(&mut events, h.context).await, ServerEvent::TurnCompleted { .. }));

        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2);
        let results = tool_results(&sent[1]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, "held-2");
        assert!(results[0].2, "a denial is an error result: {results:?}");
        assert!(results[0].1.contains("denied") && results[0].1.contains(reason),
            "the model reads the reason in the denial: {results:?}");
        assert!(!marker.exists());
        assert_eq!(h.result_block("held-2").status, Status::Error);
        h.assert_no_seed();
        h.assert_rehydrates_as_sent(&sent[1], "understood");
        h.close().await;
    });
}

/// Two calls in one response: the turn waits for both answers, whatever
/// their order, and sends both results in call order.
#[test]
fn parallel_calls_wait_for_every_answer() {
    run_local(|| async {
        let h = Held::new("held-parallel").await;
        let first = h.marker("first");
        let second = h.marker("second");
        let (sent, mut events) = h.drive(vec![
            vec![shell_write("held-a", &format!("echo a | tee {}", first.display())),
                 shell_write("held-b", &format!("echo b | tee {}", second.display())), done("tool_use")],
            reply("both"),
        ]).await;

        let asks = h.wait_for_asks(2).await;
        let ask_for = |needle: &std::path::Path| asks.iter().find(|id| h.approval(id).exec_source.as_deref()
            .is_some_and(|s| s.contains(&needle.display().to_string()))).unwrap().clone();
        let (a, b) = (ask_for(&first), ask_for(&second));
        h.answer(&b, true).await;
        wait_for("the second command to run", || second.exists()).await;
        wait_for("the second answer to reach the turn", || !h.server.kernel.turn_holds_ask(&b)).await;
        wait_for("the turn to hold on the first ask", || h.server.kernel.turn_holds_ask(&a)).await;
        assert_eq!(sent.lock().len(), 1, "one answer is not enough to continue");
        h.answer(&a, true).await;
        assert!(matches!(turn_end(&mut events, h.context).await, ServerEvent::TurnCompleted { .. }));

        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2);
        let results = tool_results(&sent[1]);
        let ids: Vec<&str> = results.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(ids, ["held-a", "held-b"], "results keep call order");
        assert!(results[0].1.contains('a') && results[1].1.contains('b'), "{results:?}");
        h.assert_no_seed();
        h.close().await;
    });
}

/// An interrupt ends the hold. The pending ask is abandoned, the pair
/// settles as an error, and a late answer runs nothing.
fn interrupt_ends_the_hold(immediate: bool) {
    run_local(move || async move {
        let h = Held::new(if immediate { "held-hard" } else { "held-soft" }).await;
        let marker = h.marker("interrupted");
        let (sent, mut events) = h.drive(vec![
            vec![shell_write("held-3", &format!("echo late | tee {}", marker.display())), done("tool_use")],
            reply("unused"),
        ]).await;

        let asks = h.wait_for_asks(1).await;
        let by = PrincipalId::new();
        let outcome = h.server.kernel.interrupt_context(h.context, immediate, by).unwrap();
        assert!(outcome.turn_interrupted);
        turn_end(&mut events, h.context).await;
        assert!(!h.server.kernel.turn_in_flight(h.context));

        assert_eq!(h.approval(&asks[0]).status, kaijutsu_kernel::ApprovalStatus::Abandoned,
            "an interrupted hold abandons its ask");
        assert_eq!(h.result_block("held-3").status, Status::Error);
        let late = h.reviewer_kj.shell_execute(&format!("kj ledger allow {}", asks[0]), h.reviewer_context, true).await;
        drop(late);
        // The worker runs only answered asks, and has had a pass at this one.
        assert!(!h.server.kernel_db.lock().undelivered_answers().unwrap().iter().any(|a| a.request_id == asks[0]),
            "an abandoned ask takes no answer");
        kaijutsu_kernel::runtime::approval_resume::await_delivery_pass(&h.server.kernel).await;
        assert!(!marker.exists(), "an answer after the interrupt runs nothing");
        assert_eq!(sent.lock().len(), 1, "an interrupted hold asks the model nothing more");
        h.assert_no_seed();
        h.close().await;
    });
}

#[test]
fn a_hard_interrupt_ends_the_hold() { interrupt_ends_the_hold(true) }

#[test]
fn a_soft_interrupt_ends_the_hold() { interrupt_ends_the_hold(false) }

/// The wait is outside every cap: a hold longer than the broker's call
/// timeout still continues with the real output.
#[test]
fn a_hold_outlasts_the_tool_call_timeout() {
    run_local(|| async {
        let h = Held::new("held-long").await;
        h.server.kernel.broker().update_policy(&kaijutsu_kernel::mcp::InstanceId::new("builtin.shell"),
            Some(Duration::from_millis(200)), None).await.unwrap();
        let marker = h.marker("long");
        let (sent, mut events) = h.drive(vec![
            vec![shell_write("held-4", &format!("echo patient | tee {}", marker.display())), done("tool_use")],
            reply("done"),
        ]).await;
        let asks = h.wait_for_asks(1).await;
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(h.server.kernel.turn_in_flight(h.context), "the hold outlasts the call timeout");
        h.answer(&asks[0], true).await;
        assert!(matches!(turn_end(&mut events, h.context).await, ServerEvent::TurnCompleted { .. }));
        let results = tool_results(&sent.lock()[1]);
        assert!(results[0].1.contains("patient"), "{results:?}");
        h.close().await;
    });
}

fn background_shell_write(id: &str, command: &str) -> StreamEvent {
    StreamEvent::ToolUse { id: id.into(), name: "shell".into(),
        input: serde_json::json!({ "command": command, "run_in_background": true }), signature: None }
}

/// A background call holds only until the answer: an allow returns a
/// running receipt as soon as the command starts, and the turn continues
/// while it runs; completion reaches the model through its notice.
///
/// Falsified by returning the waiting receipt at the gate: the model is
/// asked again before anyone answers.
#[test]
fn an_allowed_background_call_returns_a_running_receipt() {
    run_local(|| async {
        let h = Held::new("held-bg").await;
        let marker = h.marker("background");
        let (sent, mut events) = h.drive(vec![
            vec![background_shell_write("held-bg-1", &format!("echo bg-ran | tee {}", marker.display())), done("tool_use")],
            reply("started"),
            reply("it finished"),
        ]).await;
        let asks = h.wait_for_asks(1).await;
        wait_for("the turn to hold on its ask", || h.server.kernel.turn_holds_ask(&asks[0])).await;
        assert_eq!(sent.lock().len(), 1, "a background call holds until its answer");
        h.answer(&asks[0], true).await;
        assert!(matches!(turn_end(&mut events, h.context).await, ServerEvent::TurnCompleted { .. }));
        let results = tool_results(&sent.lock()[1]);
        assert!(results[0].1.contains("running in the background"), "{results:?}");
        assert!(!results[0].2);
        wait_for("the background command to run", || marker.exists()).await;
        // The notice joins the running turn when the command finishes before
        // it ends ("Input during a turn"), or starts the next one.
        wait_for("the completion notice to reach the model", || sent.lock().iter()
            .any(|request| serde_json::to_string(request).unwrap().contains("bg-ran"))).await;
        h.close().await;
    });
}

/// A denied background call returns the denial, like a foreground one.
#[test]
fn a_denied_background_call_returns_the_denial() {
    run_local(|| async {
        let h = Held::new("held-bg-deny").await;
        let marker = h.marker("background-denied");
        let (sent, mut events) = h.drive(vec![
            vec![background_shell_write("held-bg-2", &format!("echo no | tee {}", marker.display())), done("tool_use")],
            reply("ok"),
        ]).await;
        let asks = h.wait_for_asks(1).await;
        h.answer(&asks[0], false).await;
        assert!(matches!(turn_end(&mut events, h.context).await, ServerEvent::TurnCompleted { .. }));
        let results = tool_results(&sent.lock()[1]);
        assert!(results[0].2 && results[0].1.contains("denied"), "{results:?}");
        assert!(!marker.exists());
        h.close().await;
    });
}

fn glob(id: &str, dir: &std::path::Path) -> StreamEvent {
    StreamEvent::ToolUse { id: id.into(), name: "glob".into(),
        input: serde_json::json!({ "pattern": "*.txt", "path": dir.display().to_string() }), signature: None }
}

/// An ask with no stored command holds the turn too. On allow, the turn
/// makes the call itself, spending the answer; the model reads the tool's
/// real result in the same turn.
///
/// Falsified by leaving such asks to the retry wake: the worker skips a wake
/// while a turn is in flight, so a held turn would wait forever.
#[test]
fn an_allowed_hook_ask_on_another_tool_runs_the_call_in_the_same_turn() {
    run_local(|| async {
        let h = Held::new("held-hook").await;
        h.ask_before("glob").await;
        std::fs::write(h.marker("found-it.txt"), "x").unwrap();
        // `glob` resolves paths against the context's working directory.
        let cd = common::shell_exec_wait(&h.performer_kj, &format!("cd {}", h.scratch.path().display()), h.context).await;
        assert_eq!(cd.2, Status::Done, "cd: {}", cd.1);
        let (sent, mut events) = h.drive(vec![
            vec![glob("held-glob-1", h.scratch.path()), done("tool_use")],
            reply("listed"),
        ]).await;
        let asks = h.wait_for_asks(1).await;
        assert!(h.approval(&asks[0]).exec_source.is_none(), "a hook ask on glob stores no command");
        wait_for("the turn to hold on its ask", || h.server.kernel.turn_holds_ask(&asks[0])).await;
        assert_eq!(sent.lock().len(), 1);
        h.answer(&asks[0], true).await;
        assert!(matches!(turn_end(&mut events, h.context).await, ServerEvent::TurnCompleted { .. }));
        let sent = sent.lock().clone();
        assert_eq!(sent.len(), 2);
        let results = tool_results(&sent[1]);
        let glob = results.iter().find(|r| r.0 == "held-glob-1").expect("the glob result");
        assert!(!glob.2 && glob.1.contains("found-it.txt"), "the call ran after the answer: {results:?}");
        assert!(!h.server.kernel_db.lock().undelivered_answers().unwrap().iter().any(|a| a.request_id == asks[0]),
            "the call spent the answer");
        h.assert_no_seed();
        h.assert_rehydrates_as_sent(&sent[1], "listed");
        h.close().await;
    });
}

/// "Always allow" on an ask with no stored command: the retry passes on the
/// learned rule, and the held call still spends the answer, so forgetting
/// the rule cannot leave an old answer to authorize a later call.
#[test]
fn an_always_allowed_hook_ask_spends_its_answer() {
    run_local(|| async {
        let h = Held::new("held-hook-always").await;
        h.ask_before("glob").await;
        let cd = common::shell_exec_wait(&h.performer_kj, &format!("cd {}", h.scratch.path().display()), h.context).await;
        assert_eq!(cd.2, Status::Done, "cd: {}", cd.1);
        let (_sent, mut events) = h.drive(vec![
            vec![glob("held-glob-3", h.scratch.path()), done("tool_use")],
            reply("listed"),
        ]).await;
        let asks = h.wait_for_asks(1).await;
        h.allow_always_as_a_person(&asks[0]).await;
        assert!(matches!(turn_end(&mut events, h.context).await, ServerEvent::TurnCompleted { .. }));
        let rules = common::shell_exec_wait(&h.reviewer_kj, "kj ledger rules", h.reviewer_context).await;
        assert!(rules.1.contains("builtin.file.glob") && rules.1.contains("user rule (always"),
            "the answer learned a rule, so the retry passed on it: {}", rules.1);
        assert!(!h.server.kernel_db.lock().undelivered_answers().unwrap().iter().any(|a| a.request_id == asks[0]),
            "the held call spent the answer the rule made unnecessary");
        h.close().await;
    });
}

/// A denied ask with no stored command returns the denial in the same turn.
#[test]
fn a_denied_hook_ask_on_another_tool_returns_the_denial() {
    run_local(|| async {
        let h = Held::new("held-hook-deny").await;
        h.ask_before("glob").await;
        let (sent, mut events) = h.drive(vec![
            vec![glob("held-glob-2", h.scratch.path()), done("tool_use")],
            reply("fine"),
        ]).await;
        let asks = h.wait_for_asks(1).await;
        let reason = "The file list is already in the report.";
        h.deny_with_reason(&asks[0], reason).await;
        assert!(matches!(turn_end(&mut events, h.context).await, ServerEvent::TurnCompleted { .. }));
        let results = tool_results(&sent.lock()[1]);
        assert!(results[0].2 && results[0].1.contains("denied") && results[0].1.contains(reason), "{results:?}");
        assert!(!h.server.kernel_db.lock().undelivered_answers().unwrap().iter().any(|a| a.request_id == asks[0]),
            "delivering the denial spent it");
        h.assert_no_seed();
        h.close().await;
    });
}
