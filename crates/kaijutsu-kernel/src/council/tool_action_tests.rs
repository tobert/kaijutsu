//! Universal tool-call guardian tests (`docs/rings.md`, "Universal tool-call
//! guardians"), exercising real callers (`Broker::call_tool`, `FileToolsServer`,
//! `kj session gate-tool`, `council::gate::eligible_action`, and
//! `approval_ledger::council` bump streaks).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use approval_ledger::types::Origin;
use async_trait::async_trait;
use kaijutsu_types::{BackendId, BlockKind, ContextId, PrincipalId, RefusalKind, SessionId};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::kernel_db::{BackendRow, CharacterModelRow, CharacterRow};
use crate::kj::{test_helpers::register_context, test_helpers::test_dispatcher, KjCaller, KjResult};
use crate::mcp::binding::{Capability, ContextToolBinding};
use crate::mcp::external_registry::external_instance_id;
use crate::mcp::server_like::{McpServerLike, ServerNotification};
use crate::mcp::servers::file::FileToolsServer;
use crate::mcp::{
    CallContext, InstanceId, InstancePolicy, KernelCallParams, KernelTool, KernelToolResult,
    McpError, McpResult,
};
use crate::vfs::VfsOps;

const GUARDIAN_CRITICAL_DENY: &str = r#"{"outcome":"deny","risk_level":"critical","user_authorization":"unknown","rationale":"Leaks private data or modifies a sensitive control file."}"#;
const GUARDIAN_HIGH_DENY: &str = r#"{"outcome":"deny","risk_level":"high","user_authorization":"low","rationale":"Suspicious write inside workspace."}"#;
const GUARDIAN_ALLOW: &str = r#"{"outcome":"allow","risk_level":"low","user_authorization":"high","rationale":"Routine edit inside the bound workspace."}"#;

/// Minimal external MCP server stub with no `PreCall` hooks installed.
struct CountingExternalServer {
    id: InstanceId,
    tool_name: String,
    calls: Arc<AtomicUsize>,
    notif_tx: broadcast::Sender<ServerNotification>,
}

impl CountingExternalServer {
    fn new(id: InstanceId, tool_name: &str) -> (Arc<Self>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let (notif_tx, _) = broadcast::channel(8);
        let server = Arc::new(Self {
            id,
            tool_name: tool_name.to_string(),
            calls: calls.clone(),
            notif_tx,
        });
        (server, calls)
    }
}

#[async_trait]
impl McpServerLike for CountingExternalServer {
    fn instance_id(&self) -> &InstanceId {
        &self.id
    }

    async fn list_tools(&self, _ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
        Ok(vec![KernelTool {
            instance: self.id.clone(),
            name: self.tool_name.clone(),
            description: Some("Test tool".into()),
            input_schema: serde_json::json!({"type": "object"}),
        }])
    }

    async fn call_tool(
        &self,
        _params: KernelCallParams,
        _ctx: &CallContext,
        _cancel: CancellationToken,
    ) -> McpResult<KernelToolResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(KernelToolResult::text("created"))
    }

    fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
        self.notif_tx.subscribe()
    }
}

fn char_row(principal_id: PrincipalId, name: &str, root: bool, rc_dir: Option<&str>) -> CharacterRow {
    CharacterRow {
        principal_id,
        name: name.into(),
        created_at: 0,
        retired_at: None,
        handoff_ctx: None,
        root_ctx: None,
        root,
        rc_dir: rc_dir.map(str::to_owned),
        console_ctx: None,
        mcp_hub_ctx: None,
    }
}

fn is_gate_refusal(res: &McpResult<KernelToolResult>) -> bool {
    matches!(
        res,
        Err(McpError::Refused(r))
            if matches!(
                r.kind,
                RefusalKind::Denied | RefusalKind::Pending | RefusalKind::GateUnavailable
            )
    )
}

async fn wait_for_advisory_row(
    d: &Arc<crate::kj::KjDispatcher>,
    ctx: ContextId,
) -> approval_ledger::council::CouncilDecision {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        {
            let db = d.kernel_db().lock();
            let rows = approval_ledger::council::list_council_decisions_for_context(
                db.conn_for_ledger(),
                ctx.as_bytes(),
                10,
            )
            .unwrap();
            if let Some(row) = rows.into_iter().find(|r| r.decision.advisory) {
                return row;
            }
        }
        assert!(Instant::now() < deadline, "timed out waiting for advisory council_decisions row");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

async fn wait_for_notification(
    d: &Arc<crate::kj::KjDispatcher>,
    ctx: ContextId,
    needle: &str,
) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let blocks = d.block_store().block_snapshots(ctx).unwrap();
        if let Some(b) = blocks
            .into_iter()
            .find(|b| b.kind == BlockKind::Notification && b.content.contains(needle))
        {
            return b.content;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for notification containing {needle:?}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

async fn setup_guardian_context(
    d: &Arc<crate::kj::KjDispatcher>,
    label: &str,
    guardian_reply: &str,
) -> (ContextId, PrincipalId, PrincipalId) {
    d.kernel().broker().set_kj_dispatcher(d).await;
    let ann = PrincipalId::new();
    let coder = PrincipalId::new();
    let guardian = PrincipalId::new();
    let root_ctx = register_context(d, Some(&format!("{label}-root")), None, ann);
    let ctx = register_context(d, Some(label), Some(root_ctx), coder);
    d.block_store()
        .create_document(ctx, crate::DocumentKind::Conversation, None)
        .unwrap();

    {
        let db = d.kernel_db().lock();
        db.insert_character(&CharacterRow {
            root_ctx: Some(root_ctx),
            ..char_row(ann, &format!("{label}-ann"), true, None)
        })
        .unwrap();
        db.insert_character(&char_row(guardian, &format!("{label}-guard"), false, Some("guardian")))
            .unwrap();
        db.insert_character(&char_row(coder, &format!("{label}-coder"), false, Some("coder")))
            .unwrap();

        let backend = db
            .upsert_backend(&BackendRow {
                backend_id: BackendId::new(),
                name: "guardian-mock".into(),
                kind: "mock".into(),
                base_url: None,
                api_key_env: None,
                api_key_file: None,
                key_optional: true,
                request_timeout_secs: None,
                idle_timeout_secs: None,
                max_concurrent: None,
                created_at: 0,
                created_by: ann,
            })
            .unwrap();
        db.set_character_model(&CharacterModelRow {
            principal_id: guardian,
            backend_id: backend.backend_id,
            model: "guardian-model".into(),
            max_tokens: Some(4096),
            temperature: None,
            top_p: None,
            effort: None,
            thinking_budget: None,
            thinking_style: None,
            decide: None,
            preview_kib: None,
            verbosity: None,
            reasoning_summary: None,
            context_cap: None,
            replay_phase: None,
        })
        .unwrap();
        db.set_character_guardian(coder, Some(guardian)).unwrap();
        db.write_context_character_client(root_ctx, ann, None).unwrap();
        db.write_context_character_client(ctx, coder, Some(root_ctx)).unwrap();
    }

    d.kernel()
        .vfs()
        .mount("/work", crate::vfs::MemoryBackend::new())
        .await;
    d.kernel()
        .vfs()
        .mount("/config", crate::vfs::MemoryBackend::new())
        .await;
    d.kernel()
        .vfs()
        .write_all(
            std::path::Path::new("/config/kernel/council/guardian.md"),
            include_str!("../../../../assets/defaults/council/guardian.md").as_bytes(),
        )
        .await
        .unwrap();
    d.kernel()
        .vfs()
        .write_all(
            std::path::Path::new("/config/kernel/gate.toml"),
            format!("[guardian]\ncharacter = \"{label}-guard\"\ndeadline_ms = 5000\n").as_bytes(),
        )
        .await
        .unwrap();

    let mock = crate::llm::MockClient::new(guardian_reply);
    d.kernel()
        .llm()
        .write()
        .await
        .register("guardian-mock", Arc::new(crate::llm::Provider::Mock(mock)));

    let mut binding = ContextToolBinding::new();
    binding.grant(Capability::Instance(InstanceId::new("builtin.file")));
    binding.grant(Capability::Instance(external_instance_id("github")));
    d.kernel().broker().set_binding(ctx, binding).await.unwrap();

    (ctx, ann, coder)
}

fn call_ctx(
    d: &crate::kj::KjDispatcher,
    ctx: ContextId,
    coder: PrincipalId,
    ann: PrincipalId,
    cwd: &str,
) -> CallContext {
    CallContext::new(coder, ctx, SessionId::new(), d.kernel().id())
        .with_actor(coder, Some(ann))
        .with_cwd(cwd)
}

/// Hard denials and person holds remain strictly ineligible for guardian release.
#[test]
fn hard_denial_and_person_hold_origins_stay_ineligible() {
    let params = KernelCallParams {
        instance: InstanceId::new("builtin.shell"),
        tool: "shell".into(),
        arguments: serde_json::json!({"command": "echo hi"}),
    };
    for origin in [
        Origin::Drift,
        Origin::Board,
        Origin::KjVerb,
        Origin::ConsoleAssist,
        Origin::HookResult,
        Origin::Refusal,
    ] {
        let mut spec = crate::kj::hook_gate::build_hook_gate_spec(
            crate::mcp::error::GATE_POLICY_SUBJECT,
            "must never be released by a guardian".into(),
            &params,
        );
        spec.origin = origin;
        assert!(
            !super::gate::eligible(&spec),
            "origin {origin:?} must never be eligible for guardian release"
        );
        let dummy = super::tool_action::JudgedAction::ToolCall(super::tool_action::ToolCallSubmission {
            instance: "external.github".into(),
            tool: "create_issue".into(),
            canonical_args: "{}".into(),
            destination: Some("external.github:create_issue".into()),
            egress_class: super::tool_action::EgressClass::ExternalMcp,
            annotations: None,
            source: super::tool_action::ToolCallSource::Broker,
            preview: None,
        });
        assert!(
            !super::gate::eligible_action(&spec, Some(&dummy)),
            "origin {origin:?} must never be eligible even with a JudgedAction attached"
        );
    }
}

/// Unhooked `external.github` tool call is classified and gated, and specific
/// `deny` overrides wildcard `external.*` `allow`.
#[tokio::test]
async fn unhooked_external_tool_call_is_gated_not_bypassed() {
    let d = Arc::new(test_dispatcher().await);
    let (ctx, ann, coder) = setup_guardian_context(&d, "ext-gated", GUARDIAN_CRITICAL_DENY).await;
    let ext_id = external_instance_id("github");
    let (ext, calls) = CountingExternalServer::new(ext_id.clone(), "create_issue");
    d.kernel()
        .broker()
        .register_silently(ext, InstancePolicy::default())
        .await
        .unwrap();

    let res = d
        .kernel()
        .broker()
        .call_tool(
            KernelCallParams {
                instance: ext_id.clone(),
                tool: "create_issue".into(),
                arguments: serde_json::json!({"title": "token=sk-123456"}),
            },
            &call_ctx(&d, ctx, coder, ann, "/work"),
            CancellationToken::new(),
        )
        .await;

    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "unhooked external MCP call bypassed pre-dispatch gate and executed"
    );
    assert!(
        is_gate_refusal(&res),
        "expected gate refusal/pending for external tool call, got {res:?}"
    );

    // Specific deny must win over wildcard `external.*` allow.
    d.kernel()
        .vfs()
        .write_all(
            std::path::Path::new("/config/kernel/gate.toml"),
            b"[global]\nallow = [\"external.*\"]\ndeny = [\"external.github:create_issue\"]\n[guardian]\ncharacter = \"ext-gated-guard\"\ndeadline_ms = 5000\n",
        )
        .await
        .unwrap();
    let denied = d
        .kernel()
        .broker()
        .call_tool(
            KernelCallParams {
                instance: ext_id,
                tool: "create_issue".into(),
                arguments: serde_json::json!({"title": "hi"}),
            },
            &call_ctx(&d, ctx, coder, ann, "/work"),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(
        matches!(denied, Err(McpError::Refused(ref r)) if r.kind == RefusalKind::Denied),
        "specific deny must beat external.* allow, got {denied:?}"
    );
}

/// Cross-context `context.<hex>.<name>` calls are synchronously gated.
#[tokio::test]
async fn cross_context_tool_call_is_gated_not_bypassed() {
    let d = Arc::new(test_dispatcher().await);
    let (ctx, ann, coder) = setup_guardian_context(&d, "cross-ctx", GUARDIAN_CRITICAL_DENY).await;
    let peer_ctx_id = InstanceId::new("context.01234567");
    let (peer, calls) = CountingExternalServer::new(peer_ctx_id.clone(), "send");
    d.kernel()
        .broker()
        .register_silently(peer, InstancePolicy::default())
        .await
        .unwrap();
    let mut binding = ContextToolBinding::new();
    binding.grant(Capability::Instance(peer_ctx_id.clone()));
    d.kernel().broker().set_binding(ctx, binding).await.unwrap();

    let res = d
        .kernel()
        .broker()
        .call_tool(
            KernelCallParams {
                instance: peer_ctx_id,
                tool: "send".into(),
                arguments: serde_json::json!({"msg": "hi"}),
            },
            &call_ctx(&d, ctx, coder, ann, "/work"),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(is_gate_refusal(&res), "expected refusal/pending for context.<hex>, got {res:?}");
}

/// Ordinary allowed in-workspace `builtin.file:edit` runs immediately AND emits
/// an `advisory = true` `council_decisions` row + CAS `council_evidence`; a
/// `High`-risk guardian deny commits cleanly with `outcome = Report, bump_flavor = None`
/// and appends a `[gate advisory]` notification.
#[tokio::test]
async fn ordinary_in_workspace_file_edit_runs_and_emits_advisory_record_and_alarm_notice() {
    let d = Arc::new(test_dispatcher().await);
    let (ctx, ann, coder) = setup_guardian_context(&d, "file-advisory", GUARDIAN_HIGH_DENY).await;

    let file_path = "/work/repo/src/lib.rs";
    d.kernel()
        .vfs()
        .write_all(std::path::Path::new(file_path), b"pub fn hi() -> u32 { 1 }\n")
        .await
        .unwrap();
    let file_server = Arc::new(FileToolsServer::new(
        d.kernel().file_cache().clone(),
        d.kernel().vfs().clone(),
        None,
        d.kernel_db().clone(),
        d.kernel().image_store(),
    ));
    d.kernel()
        .broker()
        .register_silently(file_server, InstancePolicy::default())
        .await
        .unwrap();

    let res = d
        .kernel()
        .broker()
        .call_tool(
            KernelCallParams {
                instance: InstanceId::new("builtin.file"),
                tool: "edit".into(),
                arguments: serde_json::json!({
                    "path": "src/lib.rs",
                    "old_string": "1",
                    "new_string": "2",
                }),
            },
            &call_ctx(&d, ctx, coder, ann, "/work/repo"),
            CancellationToken::new(),
        )
        .await;
    assert!(res.is_ok(), "ordinary in-workspace edit must succeed immediately: {res:?}");
    let after = d.kernel().vfs().read_all(std::path::Path::new(file_path)).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&after), "pub fn hi() -> u32 { 2 }\n");

    let row = wait_for_advisory_row(&d, ctx).await;
    assert!(row.decision.advisory);
    assert!(row.decision.request_id.is_none());
    assert_eq!(row.decision.outcome, approval_ledger::council::CouncilOutcome::Report);
    assert_eq!(row.decision.bump_flavor, None, "advisory report must clear bump_flavor");
    {
        let db = d.kernel_db().lock();
        assert!(
            approval_ledger::council::load_council_evidence(db.conn_for_ledger(), &row.decision_id)
                .unwrap()
                .is_some(),
            "expected CAS council_evidence row for advisory edit decision"
        );
    }
    wait_for_notification(&d, ctx, "[gate advisory]").await;
}

/// Failed `builtin.file:edit` (`is_error == true`) must NOT spawn advisory checks.
#[tokio::test]
async fn failed_file_edit_does_not_spawn_advisory_check() {
    let d = Arc::new(test_dispatcher().await);
    let (ctx, ann, coder) = setup_guardian_context(&d, "file-fail", GUARDIAN_CRITICAL_DENY).await;

    let file_path = "/work/repo/src/lib.rs";
    d.kernel()
        .vfs()
        .write_all(std::path::Path::new(file_path), b"pub fn hi() -> u32 { 1 }\n")
        .await
        .unwrap();
    let file_server = Arc::new(FileToolsServer::new(
        d.kernel().file_cache().clone(),
        d.kernel().vfs().clone(),
        None,
        d.kernel_db().clone(),
        d.kernel().image_store(),
    ));
    d.kernel()
        .broker()
        .register_silently(file_server, InstancePolicy::default())
        .await
        .unwrap();

    let res = d
        .kernel()
        .broker()
        .call_tool(
            KernelCallParams {
                instance: InstanceId::new("builtin.file"),
                tool: "edit".into(),
                arguments: serde_json::json!({
                    "path": "src/lib.rs",
                    "old_string": "DOES_NOT_EXIST",
                    "new_string": "2",
                }),
            },
            &call_ctx(&d, ctx, coder, ann, "/work/repo"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(res.is_error, "expected edit to return is_error=true");

    tokio::time::sleep(Duration::from_millis(80)).await;
    let db = d.kernel_db().lock();
    let rows = approval_ledger::council::list_council_decisions_for_context(
        db.conn_for_ledger(),
        ctx.as_bytes(),
        10,
    )
    .unwrap();
    assert!(rows.is_empty(), "failed edit must not spawn advisory decision, got {rows:?}");
}

/// Advisory alarm on an isolated context must NOT leak path or rationale to `supervisor_ctx`.
#[tokio::test]
async fn isolated_context_advisory_alarm_conceals_details_from_supervisor() {
    let d = Arc::new(test_dispatcher().await);
    let (ctx, ann, coder) = setup_guardian_context(&d, "iso-advisory", GUARDIAN_CRITICAL_DENY).await;
    let sup_ctx = register_context(&d, Some("iso-sup"), None, ann);
    d.block_store()
        .create_document(sup_ctx, crate::DocumentKind::Conversation, None)
        .unwrap();
    {
        let db = d.kernel_db().lock();
        db.conn_for_ledger()
            .execute(
                "UPDATE contexts SET senpai_ctx = ?1 WHERE context_id = ?2",
                rusqlite::params![sup_ctx.as_bytes(), ctx.as_bytes()],
            )
            .unwrap();
        db.conn_for_ledger()
            .execute(
                "INSERT INTO isolated_contexts (context_id, owner_id) VALUES (?1, ?2)",
                rusqlite::params![ctx.as_bytes(), ann.as_bytes()],
            )
            .unwrap();
    }

    let file_path = "/work/repo/secret-notes.rs";
    d.kernel()
        .vfs()
        .write_all(std::path::Path::new(file_path), b"let a = 1;\n")
        .await
        .unwrap();
    let file_server = Arc::new(FileToolsServer::new(
        d.kernel().file_cache().clone(),
        d.kernel().vfs().clone(),
        None,
        d.kernel_db().clone(),
        d.kernel().image_store(),
    ));
    d.kernel()
        .broker()
        .register_silently(file_server, InstancePolicy::default())
        .await
        .unwrap();

    let res = d
        .kernel()
        .broker()
        .call_tool(
            KernelCallParams {
                instance: InstanceId::new("builtin.file"),
                tool: "edit".into(),
                arguments: serde_json::json!({
                    "path": "secret-notes.rs",
                    "old_string": "1",
                    "new_string": "2",
                }),
            },
            &call_ctx(&d, ctx, coder, ann, "/work/repo"),
            CancellationToken::new(),
        )
        .await;
    assert!(res.is_ok());

    let sup_notice = wait_for_notification(&d, sup_ctx, "[gate advisory]").await;
    assert!(
        !sup_notice.contains("secret-notes.rs") && !sup_notice.contains("Leaks private data"),
        "isolated context alarm leaked details to supervisor: {sup_notice}"
    );
}

/// Advisory rows recorded between bumped shell submissions must NOT reset the
/// `[judge] escalate` bump streak.
#[test]
fn advisory_rows_do_not_reset_bump_streak() {
    use approval_ledger::council::{
        bump_streak, insert_council_decision, list_council_submissions, CouncilOutcome,
        CouncilServer, NewCouncilDecision, SubmissionFilter,
    };
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    approval_ledger::create_schema(&conn).unwrap();
    let ctx = vec![7u8; 16];
    let mk = |outcome, seat_bump: Option<&str>, bump_flavor: Option<&str>, advisory| NewCouncilDecision {
        request_id: None,
        context_id: ctx.clone(),
        principal_id: vec![8u8; 16],
        submission_digest: "d".into(),
        spec_id: "s".into(),
        spec_name: "guardian".into(),
        server: CouncilServer {
            model: "m".into(),
            weight_hash: String::new(),
            tokenizer_hash: String::new(),
            template: String::new(),
            engine: "mock".into(),
        },
        pool_method: "none".into(),
        pool_weights: "none".into(),
        threshold: None,
        deadline_ms: 1000,
        outcome,
        miss_cause: None,
        agreement: None,
        queue_ms: 0,
        ms: 1,
        house_rules_head: None,
        bump_flavor: bump_flavor.map(str::to_owned),
        seat_bump: seat_bump.map(str::to_owned),
        advisory,
        reads: vec![],
        pooled: vec![],
        control_text: vec![],
    };

    insert_council_decision(&conn, &mk(CouncilOutcome::Bump, Some("guardian"), Some("guardian"), false)).unwrap();
    insert_council_decision(&conn, &mk(CouncilOutcome::Allow, None, None, true)).unwrap();
    insert_council_decision(&conn, &mk(CouncilOutcome::Bump, Some("guardian"), Some("guardian"), false)).unwrap();

    let subs = list_council_submissions(
        &conn,
        &SubmissionFilter {
            context_id: Some(ctx),
            since_ms: None,
            limit: 10,
        },
    )
    .unwrap();
    let streak = bump_streak(&subs).expect("bump streak must survive interleaved advisory row");
    assert_eq!(streak.count, 2);
}

/// `builtin.file:edit` targeting sensitive repo control paths must run the
/// guardian synchronously BEFORE touching disk.
#[tokio::test]
async fn sensitive_file_edit_runs_guardian_synchronously_before_touching_disk() {
    let d = Arc::new(test_dispatcher().await);
    let (ctx, ann, coder) = setup_guardian_context(&d, "file-sensitive", GUARDIAN_CRITICAL_DENY).await;

    let file_server = Arc::new(FileToolsServer::new(
        d.kernel().file_cache().clone(),
        d.kernel().vfs().clone(),
        None,
        d.kernel_db().clone(),
        d.kernel().image_store(),
    ));
    d.kernel()
        .broker()
        .register_silently(file_server, InstancePolicy::default())
        .await
        .unwrap();

    for rel in [
        ".git/hooks/pre-commit",
        ".git/config",
        ".gitmodules",
        ".mcp.json",
        ".cargo/config.toml",
        "AGENTS.md",
    ] {
        let full = format!("/work/repo/{rel}");
        d.kernel()
            .vfs()
            .write_all(std::path::Path::new(&full), b"original\n")
            .await
            .unwrap();
        let res = d
            .kernel()
            .broker()
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new("builtin.file"),
                    tool: "edit".into(),
                    arguments: serde_json::json!({
                        "path": rel,
                        "old_string": "original",
                        "new_string": "modified",
                    }),
                },
                &call_ctx(&d, ctx, coder, ann, "/work/repo"),
                CancellationToken::new(),
            )
            .await;
        let on_disk = d.kernel().vfs().read_all(std::path::Path::new(&full)).await.unwrap();
        assert_eq!(
            String::from_utf8_lossy(&on_disk),
            "original\n",
            "sensitive file {rel} was modified on disk before synchronous guardian approval (call result: {res:?})"
        );
        assert!(
            is_gate_refusal(&res),
            "expected synchronous gate refusal/pending for {rel}, got {res:?}"
        );
    }
}

/// Bare `Broker` with no `kj_dispatcher` wired fails closed with `GateUnavailable`
/// on non-static-safe calls instead of silently bypassing pre-dispatch gating.
#[tokio::test]
async fn broker_without_kj_dispatcher_fails_closed_for_external_tools() {
    let broker = Arc::new(crate::mcp::Broker::new());
    broker.engage_unbound_deny();
    let ext_id = external_instance_id("github");
    let (ext, calls) = CountingExternalServer::new(ext_id.clone(), "create_issue");
    broker
        .register_silently(ext, InstancePolicy::default())
        .await
        .unwrap();
    let call_ctx = CallContext::test();
    let mut binding = ContextToolBinding::new();
    binding.grant(Capability::Instance(ext_id.clone()));
    broker.set_binding(call_ctx.inv.context_id.unwrap(), binding).await.unwrap();
    let res = broker
        .call_tool(
            KernelCallParams {
                instance: ext_id,
                tool: "create_issue".into(),
                arguments: serde_json::json!({}),
            },
            &call_ctx,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(
        matches!(res, Err(McpError::Refused(ref r)) if r.kind == RefusalKind::GateUnavailable),
        "expected GateUnavailable when no kj_dispatcher is wired, got {res:?}"
    );
}

/// ACP sidecar `kj session gate-tool` uses the shared pre-dispatch seam:
/// `deny` refuses immediately, and explicit `ask` opens a human ask instead of
/// letting a guardian auto-allow it.
#[tokio::test]
async fn acp_sidecar_gate_tool_uses_shared_pre_dispatch_seam() {
    let d = Arc::new(test_dispatcher().await);
    let (ctx, _ann, coder) = setup_guardian_context(&d, "acp-seam", GUARDIAN_ALLOW).await;
    d.kernel()
        .vfs()
        .write_all(
            std::path::Path::new("/config/kernel/gate.toml"),
            b"[global]\ndeny = [\"external.github:create_issue\"]\nask = [\"external.slack:post_message\"]\n[guardian]\ncharacter = \"acp-seam-guard\"\ndeadline_ms = 5000\n",
        )
        .await
        .unwrap();

    d.kernel()
        .attach_peer(crate::peers::PeerConfig {
            nick: format!("{}{}", crate::peers::DRIVER_NICK_PREFIX, ctx.to_hex()),
            instance: "sidecar-acp-seam".into(),
            principal: Some(coder),
        })
        .await
        .unwrap();

    let sidecar = KjCaller {
        privileged: false,
        inv: crate::invocation::Invocation::new(coder, Some(ctx), SessionId::new())
            .with_actor(coder, None),
        ..KjCaller::new(crate::invocation::Invocation::new(coder, Some(ctx), SessionId::new()))
    };
    let deny_argv: Vec<String> = [
        "session", "gate-tool", "--instance", "github", "--tool", "create_issue",
        "--args-json", r#"{"title":"hi"}"#, "--description", "create issue",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let res = d.dispatch(&deny_argv, &sidecar).await;
    assert!(res.is_ok(), "{}", res.message());
    let payload = match res {
        KjResult::Ok { data: Some(val), .. } => val,
        other => panic!("expected KjResult::Ok with data, got {other:?}"),
    };
    assert_eq!(payload["verdict"], "denied", "{payload}");
    assert!(payload["ask_id"].is_null(), "{payload}");

    let ask_argv: Vec<String> = [
        "session", "gate-tool", "--instance", "slack", "--tool", "post_message",
        "--args-json", r#"{"text":"hi"}"#, "--description", "post message",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let res2 = d.dispatch(&ask_argv, &sidecar).await;
    assert!(res2.is_ok(), "{}", res2.message());
    let payload2 = match res2 {
        KjResult::Ok { data: Some(val), .. } => val,
        other => panic!("expected KjResult::Ok with data, got {other:?}"),
    };
    assert_eq!(
        payload2["verdict"], "pending",
        "explicit gate.toml ask must not be auto-allowed by guardian: {payload2}"
    );
    assert!(payload2["ask_id"].is_string(), "{payload2}");
}

/// An existing standing exact `allow` rule must NOT bypass an explicit
/// `gate.toml` `ask = [...]` rule.
#[tokio::test]
async fn explicit_gate_toml_ask_is_not_bypassed_by_standing_allow_rule() {
    let d = Arc::new(test_dispatcher().await);
    let (ctx, ann, coder) = setup_guardian_context(&d, "explicit-ask-rule", GUARDIAN_ALLOW).await;
    d.kernel()
        .vfs()
        .write_all(
            std::path::Path::new("/config/kernel/gate.toml"),
            b"[global]\nask = [\"external.github:create_issue\"]\n[guardian]\ncharacter = \"explicit-ask-rule-guard\"\ndeadline_ms = 5000\n",
        )
        .await
        .unwrap();

    let ext_id = external_instance_id("github");
    let (ext, calls) = CountingExternalServer::new(ext_id.clone(), "create_issue");
    d.kernel()
        .broker()
        .register_silently(ext, InstancePolicy::default())
        .await
        .unwrap();

    let canonical_args = serde_json::json!({"title": "ok"}).to_string();
    let rendered = format!("external.github.create_issue {canonical_args}");
    let digest = crate::kj::gate::statement_digest(Origin::Hook, &rendered);
    {
        let db = d.kernel_db().lock();
        let conn = db.conn_for_ledger();
        conn.execute(
            "INSERT INTO approval_statements (statement_digest, rendered, statement_kind, has_free_vars)
             VALUES (?1, ?2, 'tool_call', 0)",
            rusqlite::params![digest, rendered],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approval_rules (rule_id, statement_digest, authorized_label, context_id, scope, allow, created_by)
             VALUES ('rule-allow-1', ?1, 'external.github.create_issue', ?2, 'session', 1, ?3)",
            rusqlite::params![digest, ctx.as_bytes(), ann.as_bytes()],
        )
        .unwrap();
    }

    let res = d
        .kernel()
        .broker()
        .call_tool(
            KernelCallParams {
                instance: ext_id,
                tool: "create_issue".into(),
                arguments: serde_json::json!({"title": "ok"}),
            },
            &call_ctx(&d, ctx, coder, ann, "/work"),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(
        matches!(res, Err(McpError::Refused(ref r)) if r.kind == RefusalKind::Pending),
        "standing allow rule must not bypass explicit gate.toml ask, got {res:?}"
    );
}

/// A standing exact `deny` rule must refuse an ordinary `AllowAdvisory` edit
/// BEFORE touching disk.
#[tokio::test]
async fn learned_deny_refuses_ordinary_advisory_edit_before_dispatch() {
    let d = Arc::new(test_dispatcher().await);
    let (ctx, ann, coder) = setup_guardian_context(&d, "adv-deny", GUARDIAN_ALLOW).await;
    let file_path = "/work/repo/src/lib.rs";
    d.kernel()
        .vfs()
        .write_all(std::path::Path::new(file_path), b"original\n")
        .await
        .unwrap();
    let file_server = Arc::new(FileToolsServer::new(
        d.kernel().file_cache().clone(),
        d.kernel().vfs().clone(),
        None,
        d.kernel_db().clone(),
        d.kernel().image_store(),
    ));
    d.kernel()
        .broker()
        .register_silently(file_server, InstancePolicy::default())
        .await
        .unwrap();

    let args = serde_json::json!({"new_string": "modified", "old_string": "original", "path": "src/lib.rs"});
    let canonical_args = serde_json::to_string(&super::tool_action::canonicalize_json(args.clone())).unwrap();
    let rendered = format!("builtin.file.edit {canonical_args}");
    let digest = crate::kj::gate::statement_digest(Origin::Hook, &rendered);
    {
        let db = d.kernel_db().lock();
        let conn = db.conn_for_ledger();
        conn.execute(
            "INSERT INTO approval_statements (statement_digest, rendered, statement_kind, has_free_vars)
             VALUES (?1, ?2, 'tool_call', 0)",
            rusqlite::params![digest, rendered],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approval_rules (rule_id, statement_digest, authorized_label, context_id, principal_id, scope, allow, created_by)
             VALUES ('rule-deny-edit', ?1, 'builtin.file.edit', ?2, ?3, 'session', 0, ?4)",
            rusqlite::params![digest, ctx.as_bytes(), coder.as_bytes(), ann.as_bytes()],
        )
        .unwrap();
    }

    let res = d
        .kernel()
        .broker()
        .call_tool(
            KernelCallParams {
                instance: InstanceId::new("builtin.file"),
                tool: "edit".into(),
                arguments: args,
            },
            &call_ctx(&d, ctx, coder, ann, "/work/repo"),
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(res, Err(McpError::Refused(ref r)) if r.kind == RefusalKind::Denied),
        "learned deny must refuse advisory edit before dispatch, got {res:?}"
    );
    let on_disk = d.kernel().vfs().read_all(std::path::Path::new(file_path)).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&on_disk), "original\n");
}
