//! The `<loadable-tools>` element, read from the system prompt a provider
//! receives (`docs/tools.md`).

use super::*;
use crate::mcp::{Capability, ContextToolBinding, InstanceId, McpError, McpResult, McpServerLike};
use kaijutsu_types::paths;
use std::sync::Arc;

type Systems = Arc<parking_lot::Mutex<Vec<Option<String>>>>;

/// A turn fixture with the builtin servers registered and `/config` host
/// backed: `kernel/mcp.toml` holds `mcp_toml`, reconciled once as at boot;
/// `rc/performer/` is empty.
struct Rig {
    kernel: Arc<Kernel>,
    context: ContextId,
    requester: PrincipalId,
    systems: Systems,
    dispatcher: Arc<crate::KjDispatcher>,
    config: tempfile::TempDir,
}

async fn rig(mcp_toml: &str) -> Rig {
    let (mock, systems) = MockClient::new("ack").recording_sent_systems();
    let (kernel, context, _after, call) = fixture(Some(mock)).await;
    let config = tempfile::tempdir().expect("tmpdir");
    let (kernel_dir, rc_dir) = (config.path().join("kernel"), config.path().join("rc"));
    std::fs::create_dir_all(&kernel_dir).unwrap();
    std::fs::create_dir_all(rc_dir.join("performer")).unwrap();
    std::fs::write(kernel_dir.join("mcp.toml"), mcp_toml).unwrap();
    kernel.mount(paths::CONFIG_ROOT, crate::vfs::LocalBackend::new(&kernel_dir)).await;
    kernel.mount(paths::RC_ROOT, crate::vfs::LocalBackend::new(&rc_dir)).await;
    kernel
        .register_builtin_mcp_servers(kernel.blocks().clone(), kernel.file_cache().clone(), None, kernel.kernel_db().clone())
        .await
        .unwrap();
    let dispatcher = Arc::new(crate::KjDispatcher::new(kernel.drift().clone(), kernel.blocks().clone(),
        kernel.kernel_db().clone(), kernel.clone()));
    dispatcher.set_self_arc();
    kernel.broker().set_kj_dispatcher(&dispatcher).await;
    crate::mcp::reconcile_external_mcp_servers(&kernel).await;
    Rig { kernel, context, requester: call.inv.principal_id, systems, dispatcher, config }
}

impl Rig {
    async fn bind(&self, caps: &[Capability]) {
        let auth_path = self.config.path().join("rc/performer/authority.toml");
        if !auth_path.exists() {
            std::fs::write(
                &auth_path,
                "version = 1\n[native]\ngrants = [\"*\", \"facade:*\"]\n",
            )
            .unwrap();
        }
        let mut binding = ContextToolBinding::new();
        for cap in caps {
            binding.grant(cap.clone());
        }
        self.kernel.broker().set_binding(self.context, binding).await.unwrap();
    }

    fn write_mcp_toml(&self, mcp_toml: &str) {
        std::fs::write(self.config.path().join("kernel/mcp.toml"), mcp_toml).unwrap();
    }

    /// `kj mcp reload` after `mcp.toml` became `mcp_toml`.
    async fn reload(&self, mcp_toml: &str) {
        self.write_mcp_toml(mcp_toml);
        crate::mcp::reconcile_external_mcp_servers(&self.kernel).await;
    }

    async fn run_server(&self, name: &str) {
        self.kernel.broker()
            .register_silently(Arc::new(Desk(InstanceId::new(name))), crate::mcp::InstancePolicy::for_kernel(&self.kernel))
            .await
            .unwrap();
    }

    /// The system prompt of one real turn.
    async fn system(&self) -> String {
        let sent = self.systems.lock().len();
        let mut completed = self.kernel.turn_flows().subscribe("turn.completed");
        submit_text(&self.kernel, self.context, self.requester, "go").await;
        tokio::time::timeout(Duration::from_secs(5), completed.recv()).await.unwrap().unwrap();
        let systems = self.systems.lock();
        assert_eq!(systems.len(), sent + 1, "one request per turn");
        systems[sent].clone().expect("a system prompt")
    }

    /// The `<loadable-tools>` line of one real turn's system prompt.
    async fn line(&self) -> Option<String> {
        element(&self.system().await)
    }

    /// The same line as `kj context prompt` previews it.
    async fn preview(&self) -> crate::kj::KjResult {
        let mut caller = crate::kj::test_helpers::caller_with_context(self.context);
        caller.inv.principal_id = self.requester;
        self.dispatcher.dispatch(&["context".into(), "prompt".into()], &caller).await
    }
}

fn element(prompt: &str) -> Option<String> {
    prompt.lines().find(|line| line.contains("<loadable-tools")).map(str::to_string)
}

fn instance(name: &str) -> Capability {
    Capability::Instance(InstanceId::new(name))
}

fn shell() -> Capability {
    Capability::Facade("shell".into())
}

const JIRA: &str = r#"
[servers.jira]
command = "/definitely/not/here"
description = 'issues, <sprints> & "boards"'

[servers.plain]
command = "/definitely/not/here"

[servers.keyless]
command = "/definitely/not/here"
env.KEY = { file = "/definitely/not/here" }
description = "secret unresolved"

[servers.misplaced]
command = "/definitely/not/here"
headers.x = "not for a child process"

[servers."two\nlines"]
command = "/definitely/not/here"
"#;

/// An external server that is up, offering one tool.
struct Desk(InstanceId);

#[async_trait::async_trait]
impl McpServerLike for Desk {
    fn instance_id(&self) -> &InstanceId {
        &self.0
    }
    async fn list_tools(&self, _ctx: &crate::mcp::CallContext) -> McpResult<Vec<crate::mcp::KernelTool>> {
        Ok(vec![crate::mcp::KernelTool {
            instance: self.0.clone(),
            name: "status".into(),
            description: Some("SERVER-SUPPLIED text".into()),
            input_schema: serde_json::json!({"type": "object"}),
        }])
    }
    async fn call_tool(
        &self,
        _params: crate::mcp::KernelCallParams,
        _ctx: &crate::mcp::CallContext,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> McpResult<crate::mcp::KernelToolResult> {
        Err(McpError::Unsupported)
    }
    fn notifications(&self) -> tokio::sync::broadcast::Receiver<crate::mcp::ServerNotification> {
        tokio::sync::broadcast::channel(1).1
    }
    async fn health(&self) -> crate::mcp::Health {
        crate::mcp::Health::Ready
    }
}

/// Bound instances in order, an external server with its `mcp.toml`
/// description escaped, built-ins by name alone.
#[tokio::test]
async fn the_system_prompt_names_the_bound_instances() {
    let rig = rig(JIRA).await;
    rig.bind(&[instance("external.plain"), instance("external.jira"), instance("builtin.file"), shell()]).await;
    load(&rig.kernel, rig.context, "builtin.file", &["read"]);
    let system = rig.system().await;
    assert_eq!(
        element(&system).as_deref(),
        Some("  <loadable-tools find=\"kj tool search\">builtin.file, builtin.shell, builtin.shell_check, \
              builtin.shell_operations, external.jira (issues, &lt;sprints&gt; &amp; &quot;boards&quot;), \
              external.plain</loadable-tools>"),
        "{system}"
    );
    let situation = &system[system.find("<situation>").expect("situation")..];
    assert!(situation.contains("<loadable-tools") && situation.ends_with("</situation>\n"), "{situation}");
}

#[tokio::test]
async fn provider_gets_the_performers_project_only_while_admitted() {
    use crate::kernel_db::{ProjectAction, ProjectSelector, WorkspaceRow};
    use crate::kj::test_helpers::{register_context, root_character};
    let rig = rig("").await;
    rig.bind(&[shell()]).await;
    load(&rig.kernel, rig.context, "builtin.shell", &["shell"]);
    let root = root_character(&rig.dispatcher);
    let console = register_context(&rig.dispatcher, Some("owner"), None, root);
    let owner = {
        let db = rig.kernel.kernel_db().lock();
        db.assign_test_review(console, Some(root), None).unwrap();
        let supervisor = db.supervisor_of(rig.context).unwrap().unwrap();
        db.set_context_supervisor(supervisor, Some(console)).unwrap();
        let owner = db.get_character(root).unwrap().unwrap().name;
        let worker = db.context_holder(rig.context).unwrap().unwrap();
        assert_ne!(worker, rig.requester);
        db.create_workspace_project(&WorkspaceRow {
            workspace_id: kaijutsu_types::WorkspaceId::new(), label: "design".into(), description: None,
            created_at: 0, created_by: root, archived_at: None,
        }, None, "", &Default::default()).unwrap();
        for name in ["reviewer", "performer"] {
            db.change_workspace_project_use("design", &owner, name, Some(0)).unwrap();
        }
        db.change_workspace_project_placement("design", &owner, "reviewer", "performer", true).unwrap();
        let project = db.resolve_project(ProjectSelector::Label("design"), ProjectAction::Place { supervisor, worker }).unwrap().unwrap();
        db.in_transaction(|db| db.admit_project(rig.context, &project)).unwrap();
        db.change_workspace_project_use("design", &owner, "reviewer", None).unwrap();
        owner
    };
    let sent = rig.system().await;
    let line = sent.lines().find(|line| line.contains("<project ")).expect("worker membership in the provider request");
    assert!(line.contains("label=\"design\"") && line.contains("status=\"board_only\"") && line.contains("access=\"member\""), "{line}");
    assert!(!line.contains("cwd=") && !line.contains("profile="), "{line}");
    rig.kernel.kernel_db().lock().change_workspace_project_use("design", &owner, "performer", None).unwrap();
    let after = rig.system().await;
    assert!(!after.contains("<project "), "{after}");
}

/// Loading a tool, and a server arriving or leaving, do not change the line:
/// it is part of the cached prompt prefix.
#[tokio::test]
async fn the_line_does_not_follow_loads_or_running_servers() {
    for grant in [vec![instance("external.jira"), instance("builtin.file")], vec![Capability::AllInstances]] {
        let rig = rig(JIRA).await;
        let mut caps = grant.clone();
        caps.push(shell());
        rig.bind(&caps).await;
        load(&rig.kernel, rig.context, "builtin.file", &["read"]);
        let before = rig.line().await.expect("a line");
        assert!(before.contains("external.jira (issues,"), "{grant:?}: {before}");
        assert!(!before.contains("SERVER-SUPPLIED"), "{before}");

        let id = InstanceId::new("external.jira");
        rig.kernel.broker()
            .register_silently(Arc::new(Desk(id.clone())), crate::mcp::InstancePolicy::for_kernel(&rig.kernel))
            .await
            .unwrap();
        load(&rig.kernel, rig.context, "external.jira", &["status"]);
        rig.run_server("external.ghost").await;
        assert_eq!(rig.line().await.as_ref(), Some(&before), "{grant:?}: up and loaded");
        rig.kernel.broker().unregister(&id).await.unwrap();
        assert_eq!(rig.line().await.as_ref(), Some(&before), "{grant:?}: gone");
        rig.kernel.shutdown_runtime_worker().await.unwrap();
    }
}

/// `*` names every instance it covers: no opt-in instance it was not given,
/// and every configured server.
#[tokio::test]
async fn a_wildcard_names_what_it_covers() {
    let rig = rig(JIRA).await;
    rig.bind(&[Capability::AllInstances, shell()]).await;
    load(&rig.kernel, rig.context, "builtin.file", &["read"]);
    let line = rig.line().await.expect("a line");
    for name in ["builtin.block", "builtin.file", "builtin.tasks", "external.jira", "external.plain",
                 "external.keyless (secret unresolved)"] {
        assert!(line.contains(name), "{name}: {line}");
    }
    for name in ["builtin.turn", "builtin.notes", "builtin.console", "external.misplaced", "external.two"] {
        assert!(!line.contains(name), "{name}: {line}");
    }
}

/// Without `shell` the model cannot run `kj tool search`, so nothing is said.
#[tokio::test]
async fn no_line_without_shell() {
    for caps in [
        vec![instance("builtin.file")],
        vec![instance("builtin.file"), Capability::Facade("shell_readonly".into())],
    ] {
        let rig = rig(JIRA).await;
        rig.bind(&caps).await;
        load(&rig.kernel, rig.context, "builtin.file", &["read"]);
        assert_eq!(rig.line().await, None, "{caps:?}");
    }
}

/// An instance the character's authority file cuts is not named, and a grant
/// of one of an instance's tools names the instance.
#[tokio::test]
async fn the_line_follows_the_effective_binding() {
    let authority = "version = 1\n[native]\ngrants = [\"facade:shell\", \"builtin.file:read\"]\n";
    let rig = rig(JIRA).await;
    let read = Capability::Tool { instance: InstanceId::new("builtin.file"), tool: "read".into() };
    rig.bind(&[read, instance("external.jira"), shell()]).await;
    std::fs::write(rig.config.path().join("rc/performer/authority.toml"), authority).unwrap();
    load(&rig.kernel, rig.context, "builtin.file", &["read"]);
    assert_eq!(
        rig.line().await.as_deref(),
        Some("  <loadable-tools find=\"kj tool search\">builtin.file, builtin.shell, builtin.shell_check, \
              builtin.shell_operations</loadable-tools>")
    );
}

#[tokio::test]
async fn the_preview_gives_the_same_line() {
    let rig = rig(JIRA).await;
    rig.bind(&[instance("external.jira"), instance("builtin.file"), shell()]).await;
    load(&rig.kernel, rig.context, "builtin.file", &["read"]);
    let sent = rig.line().await.expect("a line");
    let preview = rig.preview().await;
    assert!(preview.is_ok(), "{}", preview.message());
    assert_eq!(element(preview.message()), Some(sent));
}

/// A binding that cannot be read is an error, never a prompt without the line.
#[tokio::test]
async fn an_unreadable_binding_fails_the_preview() {
    let rig = rig(JIRA).await;
    rig.bind(&[instance("builtin.file"), shell()]).await;
    rig.kernel.broker().fail_next_binding_read_for_test();
    rig.kernel.broker().forget_cached_bindings_for_test().await;
    let preview = rig.preview().await;
    assert!(!preview.is_ok() && preview.message().contains("injected read failure"), "{}", preview.message());
}

/// The line follows what `kj mcp reload` accepted, not the file: an edit
/// alone changes nothing, and a file that does not parse keeps the last one.
#[tokio::test]
async fn the_line_changes_at_reload_and_not_before() {
    let rig = rig(JIRA).await;
    rig.bind(&[Capability::AllInstances, shell()]).await;
    load(&rig.kernel, rig.context, "builtin.file", &["read"]);
    let before = rig.line().await.expect("a line");
    let edited = "[servers.desk]\ncommand = \"/definitely/not/here\"\ndescription = \"the desk\"\n";

    rig.write_mcp_toml(edited);
    assert_eq!(rig.line().await.as_ref(), Some(&before), "edited, not reloaded");
    rig.reload("[invalid").await;
    assert_eq!(rig.line().await.as_ref(), Some(&before), "unparseable at reload");
    rig.reload(edited).await;
    let after = rig.line().await.expect("a line");
    assert!(after.contains("external.desk (the desk)") && !after.contains("external.jira"), "{after}");
}

/// A grant's instance name is the caller's text; it stays on the one line.
#[tokio::test]
async fn a_granted_name_cannot_break_the_line() {
    let rig = rig(JIRA).await;
    rig.bind(&[instance("external.a\nb<\u{2028}"), instance("builtin.file"), shell()]).await;
    load(&rig.kernel, rig.context, "builtin.file", &["read"]);
    let line = rig.line().await.expect("a line");
    assert!(line.ends_with("external.a\\nb&lt;\\u{2028}</loadable-tools>"), "{line}");
}

/// A turn whose binding cannot be read for the line is stopped.
#[tokio::test]
async fn an_unreadable_binding_stops_the_turn() {
    let rig = rig(JIRA).await;
    rig.bind(&[instance("builtin.file"), shell()]).await;
    load(&rig.kernel, rig.context, "builtin.file", &["read"]);
    // The first listing resolves names just before the line reads the binding.
    let broker = Arc::downgrade(rig.kernel.broker());
    *rig.kernel.broker().sticky_write_hook.lock().unwrap() = Some(Box::new(move || {
        broker.upgrade().expect("broker").fail_next_binding_read_for_test();
    }));
    let mut failed = rig.kernel.turn_flows().subscribe("turn.failed");
    submit_text(&rig.kernel, rig.context, rig.requester, "go").await;
    tokio::time::timeout(Duration::from_secs(5), failed.recv()).await.unwrap().unwrap();

    assert!(rig.systems.lock().is_empty(), "no request was sent");
    let error = rig.kernel.blocks().block_snapshots(rig.context).unwrap().into_iter()
        .find(|b| b.kind == BlockKind::Error).expect("the refusal is recorded");
    let detail = error.error.as_ref().and_then(|e| e.detail.clone()).unwrap_or_default();
    assert!(detail.contains("Could not read this context's binding:") && detail.contains("injected read failure"), "{detail}");
}

/// A context bound to a remote workspace is offered the file, shell and
/// turn-control instances only, so only those are named.
#[tokio::test]
async fn a_remote_workspace_context_names_what_it_is_offered() {
    let rig = rig(JIRA).await;
    rig.bind(&[instance("builtin.file"), instance("builtin.block"), instance("external.jira"), shell()]).await;
    load(&rig.kernel, rig.context, "builtin.file", &["read"]);
    rig.kernel.kernel_db().lock().insert_execution_binding(rig.context, &crate::execution::Binding {
        provider: "key".into(),
        workspace: "repo".into(),
        generation: "one".into(),
        fingerprint: "key".into(),
    }).unwrap();
    let preview = rig.preview().await;
    assert_eq!(
        element(preview.message()).as_deref(),
        Some("  <loadable-tools find=\"kj tool search\">builtin.file, builtin.shell, \
              builtin.shell_operations</loadable-tools>"),
        "{}", preview.message()
    );
}
