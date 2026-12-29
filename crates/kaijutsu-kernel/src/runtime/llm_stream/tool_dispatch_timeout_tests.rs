use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::mcp::{
    CallContext, ContextToolBinding, InstanceId, InstancePolicy, KernelCallParams,
    KernelTool, KernelToolResult, McpResult, McpServerLike, ServerNotification,
};
use kaijutsu_types::SessionId;

use super::*;

// ─────────────────────────────────────────────────────────────────
// map_tool_dispatch_result — pure mapping, no I/O

/// A failing tool that wrote a structured body must hand the model that
/// body verbatim. Prefixing "Error: " onto the shell envelope made it
/// unparseable and reported the failure twice — once in the prefix, once
/// in the envelope's own `status`/`exit_code`.
#[test]
fn a_failing_tool_body_reaches_the_model_verbatim() {
    let envelope = kaijutsu_types::shell_envelope::ShellEnvelope {
        exit_code: Some(1),
        stderr: "boom".into(),
        ..kaijutsu_types::shell_envelope::ShellEnvelope::new(
            kaijutsu_types::shell_envelope::ShellStatus::Error,
        )
    };
    let body = envelope.to_value().to_string();
    let failed = crate::ExecResult {
        stdout: body.clone(),
        stderr: String::new(),
        exit_code: 1,
        success: false,
        output: None,
    };

    let out = map_tool_dispatch_result("shell", Ok(failed));
    assert!(out.is_error, "a nonzero exit is still an error");
    assert_eq!(out.content, body, "the body must not be editorialized");
    let parsed: serde_json::Value =
        serde_json::from_str(&out.content).expect("the model must receive parseable JSON");
    assert_eq!(parsed["exit_code"], 1);
    assert_eq!(parsed["status"], "error");
}

/// The ANSI regression this split closed: escape codes must not survive
/// into either reader. Projecting the ENVELOPE finds nothing — its JSON
/// spells an escape as the six characters `\u001b`, not a raw 0x1b — so
/// the projection has to run on the command's real output, which is what
/// step 4a extracts. Composed here exactly as the agentic loop composes
/// it.
#[test]
fn ansi_escapes_survive_into_neither_the_block_nor_the_model() {
    let mut env = kaijutsu_types::shell_envelope::ShellEnvelope::new(
        kaijutsu_types::shell_envelope::ShellStatus::Done,
    );
    env.stdout = "\u{1b}[32mgreen\u{1b}[0m text".into();
    env.exit_code = Some(0);
    let tool_body = env.to_value().to_string();

    // Projecting the envelope directly is the no-op that made this a bug.
    assert!(
        crate::ansi_ingest::project(tool_body.as_bytes()).is_none(),
        "the envelope's JSON has no raw ESC to find — this is why 4a exists"
    );

    // Step 4a → 4b, as the loop does it.
    let recovered = ShellEnvelope::from_tool_result(&tool_body).expect("a shell envelope");
    let block_source = recovered.readable_output();
    let ansi = crate::ansi_ingest::project(block_source.as_bytes());
    let block_content = match ansi {
        Some(ref p) => p.text.clone(),
        None => block_source,
    };
    let model_content = recovered.with_clean_output(&block_content).to_value().to_string();

    assert_eq!(block_content, "green text", "the block holds clean output");
    assert!(
        !block_content.contains('\u{1b}'),
        "no raw escapes in the durable block"
    );
    assert!(
        !model_content.contains("\\u001b") && !model_content.contains('\u{1b}'),
        "no escapes, raw or spelled, reach the model: {model_content}"
    );
    let parsed: serde_json::Value =
        serde_json::from_str(&model_content).expect("the model still gets an envelope");
    assert_eq!(parsed["stdout"], "green text");
    assert_eq!(parsed["exit_code"], 0);
}

/// A tool that is NOT the shell keeps one text for both readers — the
/// split must not change anything for the rest of the tool surface.
#[test]
fn a_non_shell_tool_body_reaches_the_block_verbatim() {
    let body = "some ordinary tool output";
    assert!(
        ShellEnvelope::from_tool_result(body).is_none(),
        "ordinary output is not an envelope, so block and model stay one text"
    );
}

/// The "Error: " prefix still exists for a tool that failed with nothing
/// but stderr to show — removing it there would leave a bare message with
/// no indication it was a failure.
#[test]
fn a_failing_tool_with_only_stderr_still_gets_the_prefix() {
    let out = map_tool_dispatch_result(
        "something",
        Ok(crate::ExecResult::failure(1, "it broke")),
    );
    assert!(out.is_error);
    assert_eq!(out.content, "Error: it broke");
}

// ─────────────────────────────────────────────────────────────────

#[test]
fn map_success_passes_stdout_through() {
    let ToolDispatch { content, is_error, payload, .. } =
        map_tool_dispatch_result("echo", Ok(crate::ExecResult::success("hi")));
    assert_eq!(content, "hi");
    assert!(!is_error);
    assert!(payload.is_none());
}

#[test]
fn map_tool_failure_sets_generic_error_no_code() {
    let ToolDispatch { content, is_error, payload, .. } = map_tool_dispatch_result(
        "grep",
        Ok(crate::ExecResult::failure(1, "no matches")),
    );
    assert!(is_error);
    assert_eq!(content, "Error: no matches");
    let payload = payload.expect("failure carries a payload");
    assert!(payload.code.is_none(), "non-timeout tool failure has no `code`");
}

#[test]
fn map_generic_mcp_error_sets_no_code() {
    let err = McpError::ToolNotFound {
        instance: InstanceId::new("x"),
        tool: "y".to_string(),
    };
    let ToolDispatch { content, is_error, payload, .. } = map_tool_dispatch_result("y", Err(err));
    assert!(is_error);
    assert!(content.starts_with("Execution error:"));
    let payload = payload.expect("execution error carries a payload");
    assert!(
        payload.code.is_none(),
        "a non-timeout McpError must not be mistaken for tool.timeout"
    );
}

#[test]
fn map_policy_timeout_sets_tool_timeout_code_with_real_timeout_ms() {
    // The core of the Problem 1 fix: a broker policy timeout must map
    // to the SAME `code: "tool.timeout"` shape the old hardcoded-120s
    // outer wrapper produced, but using the REAL timeout_ms from the
    // broker's error, not a hardcoded number.
    let err = McpError::Policy(PolicyError::Timeout {
        instance: InstanceId::new("builtin.shell"),
        timeout_ms: 4242,
    });
    let ToolDispatch { content, is_error, payload, .. } = map_tool_dispatch_result("shell", Err(err));
    assert!(is_error);
    assert!(
        content.contains("shell") && content.contains("timed out"),
        "got: {content:?}"
    );
    assert!(
        content.contains("4.2"),
        "message should reflect the real 4242ms timeout, not a hardcoded 120s: {content:?}"
    );
    let payload = payload.expect("timeout carries a payload");
    assert_eq!(
        payload.code.as_deref(),
        Some("tool.timeout"),
        "must keep the same code so existing consumers matching on it keep working"
    );
    assert!(
        payload
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("4.2")),
        "detail should carry the real timeout_ms-derived duration: {payload:?}"
    );
}

/// A gate refusal reaching the model's own tool path is a verdict, and
/// the three kinds settle their blocks differently. Before this, every
/// refusal fell into the generic arm: content prefixed "Execution
/// error", no code, and `Status::Error` derived from `is_error` — so a
/// pending ask read as a failed tool call to the model, to the context
/// list, and to ACP.
///
/// Falsified by deriving `status` from `is_error` again, or by letting
/// a refusal fall through to the generic arm.
#[test]
fn a_pending_gate_stays_loud_but_does_not_settle_as_a_failure() {
    let err = McpError::refused_gate(
        kaijutsu_types::RefusalKind::Pending,
        "shell_write",
        Some(kaijutsu_types::AskRef {
            request_id: "01a05d19-0000-7000-8000-000000000000".to_string(),
            status: kaijutsu_types::AskStatus::Pending,
        }),
        "nothing was run",
    );
    let out = map_tool_dispatch_result("shell_write", Err(err));

    assert!(out.is_error, "a refusal is never a quiet success");
    assert_eq!(
        out.status,
        Status::Waiting,
        "an unanswered question is not a refusal; the blocks must not say it was",
    );
    assert!(
        !out.content.contains("Execution error"),
        "a verdict is not a crash: {}",
        out.content
    );
    assert!(
        out.content.contains("01a05d19-0000-7000-8000-000000000000"),
        "the model must be handed the ask id: {}",
        out.content
    );
}

/// A pending ask is not an error: the `ToolResult` block already carries
/// the refusal's text via `content`, and nothing outside this file reads
/// a `gate.pending` error child. The fill touches only the linked pair,
/// never a sibling error child, so one authored here would stay in the
/// log saying nothing ran after the pair carries the real output.
///
/// `is_error` still reports true (a refusal is loud, always); only the
/// block-store payload is withheld. Falsified by authoring a payload
/// for a `Waiting` dispatch again.
#[test]
fn a_pending_gate_carries_no_error_payload_to_author() {
    let err = McpError::refused_gate(
        kaijutsu_types::RefusalKind::Pending,
        "shell_write",
        Some(kaijutsu_types::AskRef {
            request_id: "01a05d19-0000-7000-8000-000000000000".to_string(),
            status: kaijutsu_types::AskStatus::Pending,
        }),
        "nothing was run",
    );
    let out = map_tool_dispatch_result("shell_write", Err(err));

    assert_eq!(out.status, Status::Waiting);
    assert!(out.is_error, "a refusal is still loud on the D-28 channel");
    assert!(
        out.payload.is_none(),
        "a Waiting dispatch must not carry an error payload to author; got: {:?}",
        out.payload
    );
}

/// The neighbouring kinds settle `Error` — nothing is coming back for a
/// denial or a broken control, and a block left `Waiting` would name a
/// question no one is composing.
#[test]
fn a_denial_and_a_broken_gate_settle_as_errors() {
    for (kind, code) in [
        (kaijutsu_types::RefusalKind::Denied, "gate.denied"),
        (kaijutsu_types::RefusalKind::GateUnavailable, "gate.unavailable"),
    ] {
        let err = McpError::refused_gate(kind, "shell_write", None, "no");
        let out = map_tool_dispatch_result("shell_write", Err(err));
        assert!(out.is_error);
        assert_eq!(out.status, Status::Error, "{kind} has no answer coming");
        assert_eq!(out.payload.expect("payload").code.as_deref(), Some(code));
    }
}

#[test]
fn map_other_policy_errors_are_not_mistaken_for_timeout() {
    // Only PolicyError::Timeout gets the tool.timeout code — a
    // concurrency-cap or result-too-large policy error must still fall
    // through to the generic path (no `code`), same as before.
    let err = McpError::Policy(PolicyError::ConcurrencyCap {
        instance: InstanceId::new("builtin.shell"),
        max: 4,
    });
    let ToolDispatch { is_error, payload, .. } = map_tool_dispatch_result("shell", Err(err));
    assert!(is_error);
    let payload = payload.expect("payload present");
    assert!(payload.code.is_none());
}

// ─────────────────────────────────────────────────────────────────
// dispatch_and_map_tool_result — real kernel + broker, paused clock
// ─────────────────────────────────────────────────────────────────

/// A single-tool `McpServerLike` that sleeps for a fixed duration then
/// returns success — stands in for a slow shell command / cargo build.
struct SleepyServer {
    id: InstanceId,
    sleep_for: Duration,
    notif_tx: broadcast::Sender<ServerNotification>,
}

impl SleepyServer {
    fn new(id: &str, sleep_for: Duration) -> Self {
        let (notif_tx, _) = broadcast::channel(4);
        Self {
            id: InstanceId::new(id),
            sleep_for,
            notif_tx,
        }
    }
}

#[async_trait]
impl McpServerLike for SleepyServer {
    fn instance_id(&self) -> &InstanceId {
        &self.id
    }

    async fn list_tools(&self, _ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
        Ok(vec![KernelTool {
            instance: self.id.clone(),
            name: "sleep".to_string(),
            description: None,
            input_schema: serde_json::json!({ "type": "object" }),
        }])
    }

    async fn call_tool(
        &self,
        _params: KernelCallParams,
        _ctx: &CallContext,
        _cancel: CancellationToken,
    ) -> McpResult<KernelToolResult> {
        tokio::time::sleep(self.sleep_for).await;
        Ok(KernelToolResult::text("done"))
    }

    fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
        self.notif_tx.subscribe()
    }
}

/// Build an ephemeral kernel with `napper`/`sleep` registered under the
/// given `call_timeout`, bound into a fresh context. Returns
/// `(kernel, CallContext)` ready for `dispatch_and_map_tool_result`.
async fn kernel_with_sleepy_tool(
    name: &str,
    sleep_for: Duration,
    call_timeout: Duration,
) -> (Arc<Kernel>, crate::mcp::CallContext, Arc<crate::kj::KjDispatcher>) {
    let kernel = Arc::new(Kernel::new_ephemeral(name).await);
    let config_backend = crate::vfs::backends::MemoryBackend::new();
    kernel.mount(kaijutsu_types::paths::CONFIG_ROOT, config_backend).await;
    crate::vfs::VfsOps::write_all(
        kernel.vfs().as_ref(),
        std::path::Path::new("/config/kernel/gate.toml"),
        b"[global]\nuncovered = \"allow\"\n",
    )
    .await
    .expect("write isolated test gate");
    let dispatcher = Arc::new(crate::kj::KjDispatcher::new(
        kernel.drift().clone(),
        kernel.blocks().clone(),
        kernel.kernel_db().clone(),
        kernel.clone(),
    ));
    dispatcher.set_self_arc();
    kernel.broker().set_kj_dispatcher(&dispatcher).await;
    let ctx = ContextId::new();
    let principal = PrincipalId::new();
    {
        let db = kernel.kernel_db().lock();
        let ws = db.get_or_create_default_workspace(principal).unwrap();
        db.insert_context_with_document(&crate::ContextRow {
            context_id: ctx, label: None, system_prompt: None,
            context_state: kaijutsu_types::ContextState::Live,
            created_at: 0, created_by: principal,
            forked_from: None, fork_kind: None, archived_at: None, workspace_id: None,
            preset_id: None, concluded_at: None, last_activity_at: None, promoted_at: None, pinned_slot: None,
            demoted_at: None, paused_at: None, origin_host: None,
            performer: None, supervisor_ctx: None, persona: None, board_id: None,
        }, ws).unwrap();
    }
    let server = Arc::new(SleepyServer::new("napper", sleep_for));
    kernel
        .broker()
        .register(
            server,
            InstancePolicy {
                call_timeout,
                max_result_bytes: 1024,
                max_concurrency: 4,
            },
        )
        .await
        .unwrap();
    kernel
        .broker()
        .set_binding(
            ctx,
            ContextToolBinding::with_instances(vec![InstanceId::new("napper")]),
        )
        .await.unwrap();
    let tool_ctx = crate::mcp::CallContext::new(
        principal,
        ctx,
        SessionId::new(),
        kernel.id(),
    )
    .with_cwd(PathBuf::from("/"));
    (kernel, tool_ctx, dispatcher)
}

#[tokio::test(start_paused = true)]
async fn low_policy_timeout_produces_tool_timeout_result() {
    let (kernel, tool_ctx, _dispatcher) =
        kernel_with_sleepy_tool("timeout-low", Duration::from_secs(5), Duration::from_millis(50))
            .await;

    let ToolDispatch { content, is_error, payload, .. } = dispatch_and_map_tool_result(
        &kernel,
        "sleep",
        "{}",
        &tool_ctx,
        CancellationToken::new(),
    )
    .await;

    assert!(is_error, "a call exceeding the low policy timeout must error");
    let payload = payload.expect("timeout carries a payload");
    assert_eq!(payload.code.as_deref(), Some("tool.timeout"));
    assert!(content.contains("timed out"), "got: {content:?}");
}

#[tokio::test(start_paused = true)]
async fn regression_call_exceeding_old_hardcoded_120s_succeeds_when_policy_allows_more() {
    // The regression guard for the removed `TOOL_TIMEOUT_SECS = 120`
    // const: with the per-instance policy timeout set ABOVE 120s, a
    // call that runs LONGER than 120s (but under the policy timeout)
    // must still succeed. Paused clock ⇒ this is instant, not a
    // 125-second test.
    let (kernel, tool_ctx, _dispatcher) = kernel_with_sleepy_tool(
        "timeout-regress",
        Duration::from_secs(125),
        Duration::from_secs(130),
    )
    .await;

    let ToolDispatch { content, is_error, payload, .. } = dispatch_and_map_tool_result(
        &kernel,
        "sleep",
        "{}",
        &tool_ctx,
        CancellationToken::new(),
    )
    .await;

    assert!(
        !is_error,
        "a call under the configured 130s policy timeout must succeed even though it \
         exceeds the OLD hardcoded 120s wrapper — got error: {content:?} / {payload:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn update_policy_raising_timeout_above_120s_lets_the_call_through() {
    // Mirrors the real `kj policy set` path (`Broker::update_policy`,
    // the same mutation `kj policy set` performs): a timeout that
    // starts low is raised live, past the old hardcoded 120s ceiling,
    // and the very next call honors the new value.
    let (kernel, tool_ctx, _dispatcher) = kernel_with_sleepy_tool(
        "timeout-update",
        Duration::from_secs(125),
        Duration::from_millis(50), // would fail outright if left as-is
    )
    .await;

    kernel
        .broker()
        .update_policy(&InstanceId::new("napper"), Some(Duration::from_secs(130)), None)
        .await
        .unwrap();

    let ToolDispatch { content, is_error, .. } = dispatch_and_map_tool_result(
        &kernel,
        "sleep",
        "{}",
        &tool_ctx,
        CancellationToken::new(),
    )
    .await;

    assert!(
        !is_error,
        "`kj policy set` raising call_timeout above 120s must actually take effect once \
         the redundant loop-level timeout is gone — got: {content:?}"
    );
}
