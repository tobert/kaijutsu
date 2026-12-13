//! `shell_check`: validate kaish source and echo its plan without running it.
//!
//! Projected by `facade:shell`, so a context that can run scripts can check
//! them first; a read-only seat stays one tool. It checks syntax and kaish's builtin catalog only; context
//! tools, policy, and the approval gate are outside it, and a clean check
//! authorizes nothing.

use std::sync::Weak;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use super::super::broker::Broker;
use super::super::context::CallContext;
use super::super::error::{McpError, McpResult};
use super::super::schema::tool_input_schema;
use super::super::server_like::{McpServerLike, ServerNotification};
use super::super::types::{InstanceId, KernelCallParams, KernelTool, KernelToolResult};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShellCheckParams {
    /// Inline kaish source. Pass either command or file, not both.
    #[serde(default)]
    pub command: Option<String>,
    /// UTF-8 script path under the context's working directory.
    #[serde(default)]
    pub file: Option<String>,
}

const CHECK_LIMIT: usize = 256 * 1024;
const PREVIEW_STATEMENTS: usize = 6;
const PREVIEW_CHARS: usize = 160;
const DESCRIPTION: &str = "Check kaish syntax and builtin usage, then echo a short plan and \
    any parse-error context from the source. Pass `command` or `file` (UTF-8, up to 256 KiB, \
    under the working directory). Runs nothing and approves nothing; context tools and \
    approval policy are not checked.";

pub struct ShellCheckServer {
    instance_id: InstanceId,
    broker: Weak<Broker>,
    notif_tx: broadcast::Sender<ServerNotification>,
}

impl ShellCheckServer {
    pub const INSTANCE: &'static str = "builtin.shell_check";
    pub const TOOL: &'static str = "shell_check";

    pub fn new(broker: Weak<Broker>) -> Self {
        let (notif_tx, _) = broadcast::channel(16);
        Self { instance_id: InstanceId::new(Self::INSTANCE), broker, notif_tx }
    }
}

fn refused(message: impl std::fmt::Display) -> McpResult<KernelToolResult> {
    Ok(KernelToolResult::error_text(format!("{message}\nNothing ran.")))
}

/// Read a script through the kernel's mounts, one byte past the limit.
async fn read_source(
    broker: &Broker,
    ctx: &CallContext,
    file: &str,
) -> McpResult<Result<(String, String), String>> {
    use crate::vfs::VfsOps;
    let dispatcher = broker
        .kj_dispatcher()
        .await
        .ok_or_else(|| McpError::Protocol("kj dispatcher not wired".into()))?;
    let kernel = dispatcher.kernel();
    // Lexical confinement; a symlink inside the cwd is followed by the mount.
    let mut relative = std::path::PathBuf::new();
    for part in std::path::Path::new(file).components() {
        use std::path::Component::*;
        let escapes = match part {
            Normal(name) => { relative.push(name); false }
            CurDir => false,
            ParentDir => !relative.pop(),
            RootDir | Prefix(_) => true,
        };
        if escapes {
            return Ok(Err(format!("{file}: file must stay under the context's working directory.")));
        }
    }
    let context = ctx.require_context()?;
    let cwd = crate::runtime::shell_state::context_cwd(kernel, context).map_err(McpError::Protocol)?;
    let path = cwd.unwrap_or_else(crate::runtime::shell_state::no_cwd_dir).join(relative);
    let guard = crate::file_tools::WorkspaceGuard::new(dispatcher.kernel_db().clone());
    if let Err(denied) = guard.check_read(ctx, &path.to_string_lossy()) {
        return Ok(Err(denied.stderr.trim().to_owned()));
    }
    let mut bytes = Vec::new();
    while bytes.len() <= CHECK_LIMIT {
        let size = (CHECK_LIMIT + 1 - bytes.len()) as u32;
        match kernel.vfs().read(&path, bytes.len() as u64, size).await {
            Ok(chunk) if chunk.is_empty() => break,
            Ok(chunk) => bytes.extend(chunk),
            Err(error) => return Ok(Err(format!("Cannot read {}: {error}", path.display()))),
        }
    }
    if bytes.len() > CHECK_LIMIT {
        return Ok(Err("Script exceeds the 256 KiB check limit.".into()));
    }
    match String::from_utf8(bytes) {
        Ok(source) => Ok(Ok((path.display().to_string(), source))),
        Err(_) => Ok(Err(format!("{} is not UTF-8 text.", path.display()))),
    }
}

async fn check(broker: &Broker, ctx: &CallContext, params: ShellCheckParams) -> McpResult<KernelToolResult> {
    use kaish_kernel::validator::{Severity, validate_program};
    let (label, source) = match (params.command, params.file) {
        (Some(command), None) => ("Command".to_owned(), command),
        (None, Some(file)) if !file.is_empty() => match read_source(broker, ctx, &file).await? {
            Ok(read) => read,
            Err(message) => return refused(message),
        },
        _ => return refused("Pass exactly one of command or file."),
    };
    if source.len() > CHECK_LIMIT {
        return refused("Command exceeds the 256 KiB check limit.");
    }
    let parse_failure = |errors: Vec<kaish_kernel::parser::ParseError>| {
        refused(format!(
            "{label} does not parse as kaish:\n{}",
            errors.iter().map(|e| e.format(&source)).collect::<Vec<_>>().join("\n")
        ))
    };
    let issues = match validate_program(&source) {
        Ok(issues) => issues,
        Err(errors) => return parse_failure(errors),
    };
    let (mut errors, mut warnings) = (Vec::new(), Vec::new());
    for issue in issues {
        match issue.severity {
            Severity::Error => errors.push(issue.format(&source)),
            Severity::Warning if issue.code.surfaces_to_agent() => warnings.push(issue.format(&source)),
            _ => {}
        }
    }
    if !errors.is_empty() {
        errors.extend(warnings);
        return refused(format!("{label} validation failed:\n{}", errors.join("\n")));
    }
    let statements = match kaish_kernel::plan_program(&source) {
        Ok(statements) => statements,
        Err(errors) => return parse_failure(errors),
    };
    let mut text = format!(
        "{label} passes kaish syntax and builtin checks ({} statement(s)). Nothing ran.",
        statements.len()
    );
    for warning in warnings {
        text.push('\n');
        text.push_str(&warning);
    }
    for statement in statements.iter().take(PREVIEW_STATEMENTS) {
        let mut chars = statement.plan.rendered.chars();
        let line: String = chars.by_ref().take(PREVIEW_CHARS).collect();
        let more = if chars.next().is_some() { "…" } else { "" };
        text.push_str(&format!("\n- {}{more}", line.replace('\n', "\\n")));
    }
    if statements.len() > PREVIEW_STATEMENTS {
        text.push_str("\n- …");
    }
    Ok(KernelToolResult::text(text))
}

#[async_trait]
impl McpServerLike for ShellCheckServer {
    fn instance_id(&self) -> &InstanceId {
        &self.instance_id
    }

    async fn list_tools(&self, _ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
        Ok(vec![KernelTool {
            instance: self.instance_id.clone(),
            name: Self::TOOL.into(),
            description: Some(DESCRIPTION.into()),
            input_schema: tool_input_schema::<ShellCheckParams>(),
        }])
    }

    async fn call_tool(
        &self,
        params: KernelCallParams,
        ctx: &CallContext,
        _cancel: CancellationToken,
    ) -> McpResult<KernelToolResult> {
        if params.tool != Self::TOOL {
            return Err(McpError::ToolNotFound { instance: self.instance_id.clone(), tool: params.tool });
        }
        let parsed = serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
        let broker = self.broker.upgrade().ok_or_else(|| McpError::InstanceDown {
            instance: self.instance_id.clone(),
            reason: "broker dropped".into(),
        })?;
        check(&broker, ctx, parsed).await
    }

    fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
        self.notif_tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kj::test_helpers::{register_context, test_dispatcher_persistent};
    use crate::mcp::binding::{Capability, ContextToolBinding};
    use crate::mcp::InstancePolicy;
    use crate::vfs::VfsOps;
    use kaijutsu_types::{ContextId, PrincipalId, SessionId};
    use std::sync::Arc;

    async fn wired(facade: &str) -> (Arc<Broker>, CallContext, Arc<crate::kj::KjDispatcher>) {
        let d = Arc::new(test_dispatcher_persistent().await);
        d.set_self_arc();
        let broker = d.kernel().broker().clone();
        broker.set_kj_dispatcher(&d).await;
        broker
            .register_silently(Arc::new(ShellCheckServer::new(Arc::downgrade(&broker))), InstancePolicy::default())
            .await
            .unwrap();
        let principal = PrincipalId::new();
        let ctx_id: ContextId = register_context(&d, Some("check"), None, principal);
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::Facade(facade.into()));
        broker.set_binding(ctx_id, binding).await.unwrap();
        let cc = CallContext::new(principal, ctx_id, SessionId::new(), d.kernel_id());
        (broker, cc, d)
    }

    async fn run(broker: &Broker, cc: &CallContext, args: serde_json::Value) -> KernelToolResult {
        let params = KernelCallParams {
            instance: InstanceId::new(ShellCheckServer::INSTANCE),
            tool: ShellCheckServer::TOOL.into(),
            arguments: args,
        };
        broker.call_tool(params, cc, CancellationToken::new()).await.unwrap()
    }

    fn text(result: &KernelToolResult) -> String {
        match &result.content[..] {
            [super::super::super::types::ToolContent::Text(t)] => t.clone(),
            other => panic!("expected one text part: {other:?}"),
        }
    }

    /// The writable shell facade sees the tool; the read-only one and a
    /// context with neither do not.
    #[tokio::test]
    async fn only_the_writable_shell_facade_projects_the_check() {
        let (broker, cc, _d) = wired("shell").await;
        let visible = broker.list_visible_tools(cc.inv.context_id.unwrap(), &cc).await.unwrap();
        assert!(visible.iter().any(|(name, _)| name == "shell_check"), "{visible:?}");
        for facade in ["shell_readonly", "edit_input"] {
            let (broker, cc, _d) = wired(facade).await;
            let visible = broker.list_visible_tools(cc.inv.context_id.unwrap(), &cc).await.unwrap();
            assert!(!visible.iter().any(|(name, _)| name == "shell_check"), "{facade}: {visible:?}");
        }
    }

    #[tokio::test]
    async fn checks_syntax_builtins_and_files_without_running() {
        let (broker, cc, d) = wired("shell").await;
        let kernel = d.kernel();
        kernel.mount("/work", crate::vfs::backends::MemoryBackend::new()).await;
        d.kernel_db().lock().upsert_context_shell(&crate::kernel_db::ContextShellRow {
            context_id: cc.inv.context_id.unwrap(), cwd: Some("/work".into()), updated_at: 0,
        }).unwrap();
        let script = std::path::Path::new("/work/script.kai");
        kernel.vfs().create(script, 0o644).await.unwrap();
        kernel.vfs().write_all(script, b"touch /work/marker\n").await.unwrap();

        let ok = run(&broker, &cc, serde_json::json!({"file": "script.kai"})).await;
        assert!(!ok.is_error && text(&ok).contains("touch /work/marker") && text(&ok).contains("Nothing ran"), "{ok:?}");

        let bad = run(&broker, &cc, serde_json::json!({"command": "echo \"${var#prefix}\""})).await;
        assert!(bad.is_error && text(&bad).contains("does not parse") && text(&bad).contains("Nothing ran"), "{bad:?}");

        // Parses, but kaish's builtin validation refuses it; no plan is shown.
        let source = "touch /work/marker; break";
        assert!(kaish_kernel::plan_program(source).is_ok(), "fixture must parse");
        let invalid = run(&broker, &cc, serde_json::json!({"command": source})).await;
        let t = text(&invalid);
        assert!(invalid.is_error && t.contains("validation failed") && t.contains("break"), "{t}");
        assert!(!t.contains("\n- touch"), "no plan after validation errors: {t}");

        // Only warnings the kernel shows an agent surface, ahead of the plan.
        let warned = run(&broker, &cc, serde_json::json!({"command": "PАTH=value; unknown_external_command"})).await;
        let t = text(&warned);
        assert!(!warned.is_error && t.matches("warning [").count() == 1, "{t}");
        assert!(t.find("warning [").unwrap() < t.find("\n- ").unwrap(), "{t}");

        for args in [serde_json::json!({}), serde_json::json!({"command": "true", "file": "script.kai"}),
                     serde_json::json!({"file": "missing.kai"})] {
            let r = run(&broker, &cc, args).await;
            assert!(r.is_error && text(&r).contains("Nothing ran"), "{r:?}");
        }
        assert!(kernel.vfs().getattr(std::path::Path::new("/work/marker")).await.is_err(), "a check must not run source");
    }

    #[tokio::test]
    async fn emitted_description_and_schema() {
        let (broker, cc, _d) = wired("shell").await;
        let tools = broker.list_visible_tools(cc.inv.context_id.unwrap(), &cc).await.unwrap();
        let tool = &tools.iter().find(|(n, _)| n == "shell_check").unwrap().1;
        let description = tool.description.as_deref().unwrap();
        println!("{description}\n{}", tool.input_schema);
        assert!(description.contains("Runs nothing") && description.contains("approves nothing"));
        let props = &tool.input_schema["properties"];
        assert!(props["command"].is_object() && props["file"].is_object());
        assert_eq!(tool.input_schema["required"], serde_json::Value::Null);
    }

    /// `file` stays under the context's working directory: no absolute
    /// path, no `..` out of it, and the workspace guard applies as for
    /// `read`. Falsified by joining the path unchecked.
    #[tokio::test]
    async fn file_is_confined_to_the_cwd_and_the_workspace() {
        use crate::kernel_db::{WorkspacePathRow, WorkspaceRow};
        let (broker, cc, d) = wired("shell").await;
        let kernel = d.kernel();
        kernel.mount("/work", crate::vfs::backends::MemoryBackend::new()).await;
        for name in ["/work/sub", "/work/outside.kai", "/work/sub/x.kai"] {
            let path = std::path::Path::new(name);
            if name.ends_with(".kai") {
                kernel.vfs().create(path, 0o644).await.unwrap();
                kernel.vfs().write_all(path, b"echo hi\n").await.unwrap();
            } else {
                kernel.vfs().mkdir(path, 0o755).await.unwrap();
            }
        }
        d.kernel_db().lock().upsert_context_shell(&crate::kernel_db::ContextShellRow {
            context_id: cc.inv.context_id.unwrap(), cwd: Some("/work/sub".into()), updated_at: 0,
        }).unwrap();

        let ok = run(&broker, &cc, serde_json::json!({"file": "x.kai"})).await;
        assert!(!ok.is_error, "{ok:?}");
        let ok = run(&broker, &cc, serde_json::json!({"file": "./x.kai"})).await;
        assert!(!ok.is_error, "{ok:?}");
        for file in ["/work/outside.kai", "../outside.kai", "a/../../outside.kai"] {
            let r = run(&broker, &cc, serde_json::json!({"file": file})).await;
            assert!(r.is_error && text(&r).contains("working directory"), "{file}: {r:?}");
        }

        // A workspace-bound context may read only inside its workspace.
        let (now, creator) = (0, PrincipalId::new());
        let ws = WorkspaceRow {
            workspace_id: kaijutsu_types::WorkspaceId::new(), label: "ws".into(), description: None,
            created_at: now, created_by: creator, archived_at: None,
        };
        {
            let db = d.kernel_db().lock();
            db.insert_workspace(&ws).unwrap();
            db.insert_workspace_path(&WorkspacePathRow {
                workspace_id: ws.workspace_id, path: "/elsewhere".into(), read_only: false, created_at: now,
            }).unwrap();
            db.update_workspace(cc.inv.context_id.unwrap(), Some(ws.workspace_id)).unwrap();
        }
        let r = run(&broker, &cc, serde_json::json!({"file": "x.kai"})).await;
        assert!(r.is_error && text(&r).contains("outside workspace scope"), "{r:?}");
    }

    /// `*` covers the check exactly as it covers the shells themselves.
    #[test]
    fn a_bare_star_covers_the_check_like_the_shells() {
        let mut binding = ContextToolBinding::new();
        binding.grant(Capability::AllInstances);
        for instance in ["builtin.shell", "builtin.shell_readonly", ShellCheckServer::INSTANCE] {
            assert!(binding.allows(&Capability::Instance(InstanceId::new(instance))), "{instance}");
        }
    }
}
