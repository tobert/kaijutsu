//! `FileToolsServer` — virtual MCP server exposing file tools (`read`,
//! `view_image`, `edit`, `write`, `glob`) through the broker.

use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::file_tools::{
    FileDocumentCache, WorkspaceGuard, CacheReadError,
    cache::BufferMark,
    path::resolve_str,
    hashline::line_hash,
    vfs_walker::VfsWalkerAdapter,
};
use crate::vfs::{MountTable, VfsOps};
use crate::execution::{Binding, ExecResult, Registry};
use crate::kernel_db::KernelDb;
use kaijutsu_types::kaishd::Profile;

use super::super::context::CallContext;
use super::super::error::{McpError, McpResult};
use super::super::schema::tool_input_schema;
use super::super::server_like::{McpServerLike, ServerNotification};
use super::super::types::{InstanceId, KernelCallParams, KernelTool, KernelToolResult};
use super::adapter::from_exec_result;

// ── Typed Params (schemars-derived) ────────────────────────────────────────

/// Parameters for the `read` tool.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadParams {
    /// File path. Relative paths resolve against the context cwd.
    pub path: String,
    /// 1-indexed line to start at (matches the line numbers in the output and
    /// in grep results). Omit to start at line 1.
    #[serde(default)]
    pub offset: Option<u32>,
    /// Maximum number of lines to return. Omit to use the default cap (2000);
    /// the output notes when the window is partial.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// Parameters for the `view_image` tool.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewImageParams {
    /// Image file path (png, jpg, webp, or gif). Relative paths resolve
    /// against the context cwd.
    pub path: String,
}

/// Parameters for the `edit` tool. Two addressing modes — pass exactly one of
/// `old_string` (string mode) or `anchor` (hashline mode).
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditParams {
    /// File path to edit or create.
    pub path: String,
    /// String mode: exact substring to find and replace (whitespace-exact).
    /// Pass `""` with a non-empty `new_string` to create a new file or populate
    /// an empty (0-byte) file; non-empty files reject `""`. Mutually exclusive
    /// with `anchor`.
    #[serde(default)]
    pub old_string: Option<String>,
    /// Replacement text. In hashline mode this is the full new content for the
    /// anchored line(s); an empty string deletes them.
    pub new_string: String,
    /// String mode only: replace every occurrence instead of requiring a unique
    /// match (default: false).
    #[serde(default)]
    pub replace_all: bool,
    /// Hashline mode: address a line or range by the `N:hash` anchors that
    /// `read` prints (`42:a3f1` for one line, `42:a3f1..45:0e9c` for an
    /// inclusive range). The hash is verified before writing, so a stale edit
    /// fails cleanly instead of corrupting the file. Mutually exclusive with
    /// `old_string`.
    #[serde(default)]
    pub anchor: Option<String>,
}

/// Parameters for the `write` tool.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteParams {
    /// File path to write.
    pub path: String,
    /// File content.
    pub content: String,
}

/// Parameters for the `glob` tool.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GlobParams {
    /// Glob pattern (e.g., `**/*.rs`).
    pub pattern: String,
    /// Directory to search (defaults to the context's working directory; walking '/' is refused).
    #[serde(default)]
    pub path: Option<String>,
}

// ── Server ─────────────────────────────────────────────────────────────────

pub(in crate::mcp) struct RemoteFileRoute {
    pub(in crate::mcp) binding: Binding,
    pub(in crate::mcp) rel_cwd: String,
    project_grant: Option<uuid::Uuid>,
}

/// Resolve the route without turning a failed project or binding lookup into a local call.
pub(in crate::mcp) fn remote_file_route(
    db: &KernelDb,
    execution: Option<&Registry>,
    ctx: &CallContext,
    tool: &str,
) -> McpResult<Option<RemoteFileRoute>> {
    let context = ctx.require_context()?;
    let project = db.project_access(context).map_err(|e| McpError::BindingUnavailable {
        context, reason: format!("could not authorize project file access: {e}"),
    })?;
    let bound = db.execution_binding_with_cwd(context).map_err(|e| McpError::BindingUnavailable {
        context, reason: format!("could not read the file execution binding and directory: {e}"),
    })?;
    let Some(project) = project else {
        return Ok(bound.map(|(binding, rel_cwd)| RemoteFileRoute {
            binding, rel_cwd, project_grant: None,
        }));
    };
    let deny = || McpError::CapabilityDenied {
        instance: InstanceId::new(FileToolsServer::INSTANCE), tool: tool.into(),
    };
    if db.context_holder(context).map_err(|e| McpError::BindingUnavailable {
        context, reason: format!("could not read the project performer: {e}"),
    })? != Some(ctx.inv.actor_id) {
        return Err(deny());
    }
    let required = match tool {
        "read" => 1,
        "edit" | "write" => 3,
        _ => return Err(deny()),
    };
    let instance = InstanceId::new(FileToolsServer::INSTANCE);
    if project.operations & required != required
        || !db.get_context_binding(context).map_err(|e| McpError::BindingUnavailable {
            context, reason: format!("could not read project file capabilities: {e}"),
        })?.is_some_and(|binding| binding.allows_tool(&instance, tool))
    {
        return Err(deny());
    }
    let pin = project.pinned_export.ok_or_else(|| McpError::Protocol(
        "project file access requires a pinned execution provider".into(),
    ))?;
    if required == 3 && pin.accepted_profile != Profile::Exec {
        return Err(deny());
    }
    let (binding, rel_cwd) = bound.filter(|(binding, _)| *binding == pin.binding())
        .ok_or_else(|| McpError::Protocol("the project file execution binding changed".into()))?;
    if execution.and_then(|registry| pin.online(registry)).is_none() {
        return Err(McpError::Protocol("the project file execution provider is unavailable or no longer matches its pin".into()));
    }
    if ctx.reviewed_rel_cwd.as_ref().is_some_and(|reviewed| reviewed != &rel_cwd) {
        return Err(McpError::Protocol("the project file directory changed since review; nothing was run".into()));
    }
    Ok(Some(RemoteFileRoute { binding, rel_cwd, project_grant: Some(project.grant_id) }))
}

impl RemoteFileRoute {
    pub(in crate::mcp) fn same_placement(&self, other: &Self) -> bool {
        self.binding == other.binding && self.project_grant == other.project_grant
    }
}

pub struct FileToolsServer {
    instance_id: InstanceId,
    cache: Arc<FileDocumentCache>,
    vfs: Arc<MountTable>,
    guard: Option<WorkspaceGuard>,
    /// Answers each performer's `/config` reach (`vfs::config_writes`).
    config_db: Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>,
    /// Where `view_image` attaches its image.
    images: super::block::ImageStore,
    /// Optional remote execution registry for contexts bound to `kaijutsu-kaishd`.
    execution: Option<Arc<crate::execution::Registry>>,
    notif_tx: broadcast::Sender<ServerNotification>,
    /// Runs once between planning an edit and applying it, so a test can
    /// write the file the way a concurrent caller would.
    #[cfg(test)]
    after_plan: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl FileToolsServer {
    pub const INSTANCE: &'static str = "builtin.file";

    pub fn new(
        cache: Arc<FileDocumentCache>,
        vfs: Arc<MountTable>,
        guard: Option<WorkspaceGuard>,
        config_db: Arc<parking_lot::Mutex<crate::kernel_db::KernelDb>>,
        images: super::block::ImageStore,
    ) -> Self {
        let (notif_tx, _) = broadcast::channel(16);
        Self {
            instance_id: InstanceId::new(Self::INSTANCE),
            cache,
            vfs,
            guard,
            config_db,
            images,
            execution: None,
            notif_tx,
            #[cfg(test)]
            after_plan: parking_lot::Mutex::new(None),
        }
    }

    pub fn with_execution(mut self, execution: Arc<crate::execution::Registry>) -> Self {
        self.execution = Some(execution);
        self
    }

    fn queue_remote_file<T>(
        &self,
        execution: &Registry,
        route: &RemoteFileRoute,
        ctx: &CallContext,
        tool: &str,
        queue: impl FnOnce() -> T,
    ) -> McpResult<T> {
        // Order revocation and provider enqueue under the DB lock. The owned
        // reply future is polled only after this guard is gone.
        let db = self.config_db.lock();
        let current = remote_file_route(&db, Some(execution), ctx, tool)?;
        if !current.is_some_and(|current| route.same_placement(&current)
            && (route.project_grant.is_none() || route.rel_cwd == current.rel_cwd))
        {
            return Err(McpError::Protocol("the file execution placement or project directory changed; nothing was run".into()));
        }
        Ok(queue())
    }

    async fn call_remote_tool(
        &self,
        execution: &Registry,
        route: &RemoteFileRoute,
        ctx: &CallContext,
        params: KernelCallParams,
    ) -> McpResult<KernelToolResult> {
        let binding = &route.binding;
        let rel_cwd = ctx.reviewed_rel_cwd.clone().unwrap_or_else(|| route.rel_cwd.clone());
        let exec = match params.tool.as_str() {
            "read" => {
                let p: ReadParams =
                    serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                let req = kaijutsu_types::kaishd::FileReadRequest {
                    workspace: binding.workspace.clone(),
                    generation: binding.generation.clone(),
                    cwd: rel_cwd,
                    path: p.path,
                    offset: p.offset.unwrap_or(1),
                    limit: p.limit.unwrap_or(0),
                };
                let reply = self.queue_remote_file(execution, route, ctx, "read", || execution.queue_file_read(binding, req))?;
                match reply.await {
                    Ok(kaijutsu_types::kaishd::FileReadReply::Ok(o)) => {
                        let mut out = o.content;
                        if o.truncated {
                            out.push_str(&format!(
                                "\n[showing lines {}-{} of {}]\n",
                                o.shown_from, o.shown_to, o.total_lines
                            ));
                        }
                        ExecResult::success(out)
                    }
                    Ok(kaijutsu_types::kaishd::FileReadReply::Rejected(r)) => {
                        ExecResult::failure(1, r.message)
                    }
                    Err(msg) => ExecResult::failure(1, msg),
                }
            }
            "edit" => {
                let p: EditParams =
                    serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                let mode = match (p.old_string, p.anchor) {
                    (Some(old_string), None) => kaijutsu_types::kaishd::FileEditMode::OldString {
                        old_string,
                        replace_all: p.replace_all,
                    },
                    (None, Some(anchor)) => kaijutsu_types::kaishd::FileEditMode::Anchor { anchor },
                    (Some(_), Some(_)) => {
                        return Ok(from_exec_result(ExecResult::failure(
                            1,
                            "edit: pass either `old_string` or `anchor`, not both",
                        )));
                    }
                    (None, None) => {
                        return Ok(from_exec_result(ExecResult::failure(
                            1,
                            "edit: pass one of `old_string` or `anchor`",
                        )));
                    }
                };
                let req = kaijutsu_types::kaishd::FileEditRequest {
                    workspace: binding.workspace.clone(),
                    generation: binding.generation.clone(),
                    cwd: rel_cwd,
                    path: p.path,
                    mode,
                    new_string: p.new_string,
                };
                let reply = self.queue_remote_file(execution, route, ctx, "edit", || execution.queue_file_edit(binding, req))?;
                match reply.await {
                    Ok(kaijutsu_types::kaishd::FileEditReply::Ok(o)) => {
                        ExecResult::success(o.message)
                    }
                    Ok(kaijutsu_types::kaishd::FileEditReply::Rejected(r)) => {
                        ExecResult::failure(1, r.message)
                    }
                    Err(msg) => ExecResult::failure(1, msg),
                }
            }
            "write" => {
                let p: WriteParams =
                    serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                let req = kaijutsu_types::kaishd::FileWriteRequest {
                    workspace: binding.workspace.clone(),
                    generation: binding.generation.clone(),
                    cwd: rel_cwd,
                    path: p.path,
                    content: p.content.into_bytes(),
                };
                let reply = self.queue_remote_file(execution, route, ctx, "write", || execution.queue_file_write(binding, req))?;
                match reply.await {
                    Ok(kaijutsu_types::kaishd::FileWriteReply::Ok(o)) => {
                        ExecResult::success(format!("wrote {} bytes to {}", o.bytes_written, o.path))
                    }
                    Ok(kaijutsu_types::kaishd::FileWriteReply::Rejected(r)) => {
                        ExecResult::failure(1, r.message)
                    }
                    Err(msg) => ExecResult::failure(1, msg),
                }
            }
            other => ExecResult::failure(
                1,
                format!("{other}: unsupported on a bound remote workspace (use `shell` for glob/find)"),
            ),
        };
        Ok(from_exec_result(exec))
    }
}

fn tool_def<P: JsonSchema + 'static>(
    instance: &InstanceId,
    name: &str,
    description: &str,
) -> McpResult<KernelTool> {
    Ok(KernelTool {
        instance: instance.clone(),
        name: name.to_string(),
        description: Some(description.to_string()),
        input_schema: tool_input_schema::<P>(),
    })
}

#[async_trait]
impl McpServerLike for FileToolsServer {
    fn instance_id(&self) -> &InstanceId {
        &self.instance_id
    }

    async fn list_tools(&self, _ctx: &CallContext) -> McpResult<Vec<KernelTool>> {
        Ok(vec![
            tool_def::<ReadParams>(&self.instance_id, "read", 
                "Read file content. Each line is shown as `LINE:hash→ content`; the `LINE:hash` prefix is metadata (not file bytes) that you can pass to `edit` as `anchor` to replace that line. Supports windowing via `offset` and `limit`."
            )?,
            tool_def::<ViewImageParams>(&self.instance_id, "view_image",
                "Attach an image file (png, jpg, webp, gif; up to 5 MB) to this turn. The result confirms the attachment, and the image follows as a user message. Requires a model that accepts images."
            )?,
            tool_def::<EditParams>(&self.instance_id, "edit",
                "Edit or create a file. String mode: exact `old_string` to `new_string` substring replacement (whitespace-exact; set `replace_all` to replace every match). Pass `old_string: \"\"` with non-empty `new_string` to create a new file or populate an empty (0-byte) file; non-empty files reject `old_string: \"\"`. Hashline mode: pass `anchor` (`N:hash` or `N:hash..M:hash` from `read`) to replace a line or range by reference; `new_string` is the full new line content (empty deletes). The hash is verified before writing."
            )?,
            tool_def::<WriteParams>(&self.instance_id, "write",
                "Create or replace a file with the given content."
            )?,
            tool_def::<GlobParams>(&self.instance_id, "glob",
                "Find files matching a glob pattern (supports `**` and `.gitignore`)."
            )?,
        ])
    }

    async fn call_tool(
        &self,
        params: KernelCallParams,
        ctx: &CallContext,
        _cancel: CancellationToken,
    ) -> McpResult<KernelToolResult> {
        let tool_ctx = ctx.clone();

        // Bound execution contexts route typed file tools directly to `kaijutsu-kaishd`,
        // never touching local `FileDocumentCache` or the kernel host filesystem.
        if tool_ctx.inv.context_id.is_some() {
            let bound = remote_file_route(&self.config_db.lock(), self.execution.as_deref(), &tool_ctx, &params.tool)?;
            if let Some(route) = bound {
                if tool_ctx.reviewed_local_path.is_some() {
                    return Err(McpError::Protocol("the reviewed file was local but the context is now remote; nothing was run".into()));
                }
                let Some(execution) = &self.execution else {
                    return Ok(from_exec_result(ExecResult::failure(
                        1,
                        "execution registry unavailable for bound file tool",
                    )));
                };
                return self.call_remote_tool(execution, &route, &tool_ctx, params).await;
            }
            if tool_ctx.reviewed_rel_cwd.is_some() {
                return Err(McpError::Protocol("the reviewed file execution binding disappeared; nothing was run".into()));
            }
        }

        // Every arm below resolves a path against `tool_ctx.cwd` — even the
        // ones with an optional `path` param fall back to it. A `None` cwd
        // used to be silently fabricated as `/` by `to_exec_context`
        // (`CallContext::cwd`'s contract says `None` means filesystem tools
        // must reject; nothing enforced it), which broke path resolution
        // for the exact case it was meant to make safe: a relative
        // `src/main.rs` resolved against a fake root instead of failing
        // clean, landing on `/src/main.rs` and a confusing host permission
        // error. Gate here, before any tool-specific logic runs, so every
        // arm — current and future — inherits the refusal without anyone
        // needing to remember to copy it in.
        let Some(cwd) = tool_ctx.cwd.clone() else {
            return Ok(from_exec_result(refuse_missing_cwd(&params.tool)));
        };

        let exec = match params.tool.as_str() {
            "read" => {
                let p: ReadParams =
                    serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                let path = resolve_str(&cwd, &p.path).map_err(|e| McpError::Protocol(e.to_string()))?;
                if let Some(ref guard) = self.guard
                    && let Err(denied) = guard.check_read(&tool_ctx, &path)
                {
                    denied
                } else if let Some(denied) = self.admit_cas_path_read(&path, &tool_ctx) {
                    denied
                } else {
                    match self.cache.read_text(&path).await {
                        Ok(content) => {
                            if crate::file_read_event::enabled() {
                                let (window, range) = served_window(&content, p.offset, p.limit);
                                crate::file_read_event::emit(&crate::file_read_event::FileRead {
                                    route: crate::file_read_event::ReadRoute::FileTool,
                                    path: &path,
                                    served: window.as_bytes(),
                                    range,
                                    performer: Some(tool_ctx.inv.actor_id),
                                    requester: Some(tool_ctx.inv.principal_id),
                                    context: tool_ctx.inv.context_id,
                                    generation: None,
                                });
                            }
                            ExecResult::success(render_file(&content, &path, p.offset, p.limit))
                        }
                        Err(CacheReadError::NotCached) => ExecResult::failure(
                            1,
                            format!("{}: not found or not a text file", path),
                        ),
                        Err(CacheReadError::Backend(e)) => ExecResult::failure(1, e),
                    }
                }
            }
            "view_image" => {
                let p: ViewImageParams =
                    serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                let path = resolve_str(&cwd, &p.path).map_err(|e| McpError::Protocol(e.to_string()))?;
                if let Some(ref guard) = self.guard
                    && let Err(denied) = guard.check_read(&tool_ctx, &path)
                {
                    denied
                } else if let Some(denied) = self.admit_cas_path_read(&path, &tool_ctx) {
                    denied
                } else {
                    self.view_image(&path, &tool_ctx).await?
                }
            }
            "edit" => {
                let p: EditParams =
                    serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                let path = resolve_str(&cwd, &p.path).map_err(|e| McpError::Protocol(e.to_string()))?;
                if let Some(reviewed) = &tool_ctx.reviewed_local_path {
                    let (current_resolved, _, _, _) =
                        crate::council::tool_action::resolve_sensitive_path_vfs(&self.vfs, &path, &[]).await;
                    if current_resolved != *reviewed {
                        return Ok(from_exec_result(ExecResult::failure(
                            1,
                            format!("{path}: target path changed after pre-dispatch review ({reviewed} -> {current_resolved}); retry the call"),
                        )));
                    }
                }
                if let Some(ref guard) = self.guard
                    && let Err(denied) = guard.check_write(&tool_ctx, &path)
                {
                    denied
                } else if let Some(denied) = self.refuse_config_write(tool_ctx.inv.actor_id, &path).await {
                    denied
                } else {
                    self.apply_edit_plan(p, path, &tool_ctx).await
                }
            }
            "write" => {
                let p: WriteParams =
                    serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                let path = resolve_str(&cwd, &p.path).map_err(|e| McpError::Protocol(e.to_string()))?;
                if let Some(reviewed) = &tool_ctx.reviewed_local_path {
                    let (current_resolved, _, _, _) =
                        crate::council::tool_action::resolve_sensitive_path_vfs(&self.vfs, &path, &[]).await;
                    if current_resolved != *reviewed {
                        return Ok(from_exec_result(ExecResult::failure(
                            1,
                            format!("{path}: target path changed after pre-dispatch review ({reviewed} -> {current_resolved}); retry the call"),
                        )));
                    }
                }
                if let Some(ref guard) = self.guard
                    && let Err(denied) = guard.check_write(&tool_ctx, &path)
                {
                    denied
                } else if let Some(denied) = self.refuse_config_write(tool_ctx.inv.actor_id, &path).await {
                    denied
                } else {
                    self.write_file(path, p.content, tool_ctx.inv.actor_id).await
                }
            }
            "glob" => {
                let p: GlobParams =
                    serde_json::from_value(params.arguments).map_err(McpError::InvalidParams)?;
                let glob_path = match kaish_glob::GlobPath::new(&p.pattern) {
                    Ok(g) => g,
                    Err(e) => return Ok(from_exec_result(ExecResult::failure(1, format!("Invalid pattern: {}", e)))),
                };
                let base = match &p.path {
                    Some(pp) => match resolve_str(&cwd, pp) {
                        Ok(s) => s,
                        Err(e) => return Ok(from_exec_result(ExecResult::failure(1, e.to_string()))),
                    },
                    None => cwd.to_string_lossy().into_owned(),
                };
                // The walk starts in the pattern's literal directories and
                // matches the rest of the pattern beneath them.
                let (prefix, glob_path) = glob_path.split_static_dir();
                // Resolved, so the workspace check below sees where a prefix
                // with `..` leads and not the path it was written as.
                let search_root = match resolve_str(std::path::Path::new(&base), &prefix.to_string_lossy()) {
                    Ok(root) => std::path::PathBuf::from(root),
                    Err(e) => return Ok(from_exec_result(ExecResult::failure(1, e.to_string()))),
                };
                // Checked on `search_root`, NOT on `base`: `PathBuf::push`
                // REPLACES the whole path when the pushed component is
                // absolute, so a pattern whose static prefix starts with `/`
                // turns a perfectly good base into `/` after this match. A
                // guard on `base` approves that walk. Same semantic point as
                // grep's check below — the value actually handed to the
                // walker.
                if let Some(refusal) =
                    refuse_filesystem_root_walk("glob", &search_root.to_string_lossy())
                {
                    return Ok(from_exec_result(refusal));
                }
                if let Some(ref guard) = self.guard
                    && let Err(denied) = guard.check_read(&tool_ctx, &search_root.to_string_lossy())
                {
                    denied
                } else {
                    let adapter = VfsWalkerAdapter(&self.vfs);
                    let options = kaish_glob::WalkOptions {
                        respect_gitignore: true,
                        ..Default::default()
                    };
                    let walker = kaish_glob::FileWalker::new(&adapter, &search_root)
                        .with_pattern(glob_path)
                        .with_options(options);
                    match walker.collect().await {
                        Ok(paths) => {
                            let reader = self.artifact_reader_for(&tool_ctx);
                            let mut visible = Vec::with_capacity(paths.len());
                            let mut auth_err = None;
                            {
                                let db = self.config_db.lock();
                                for p in paths {
                                    if let Some(hash) = crate::vfs::cas_object_at(&p) {
                                        match db.can_read_cas_hash(hash.as_str(), &reader) {
                                            Ok(true) => {}
                                            Ok(false) => continue,
                                            Err(e) => {
                                                auth_err = Some(format!("Glob walk failed: {e}"));
                                                break;
                                            }
                                        }
                                    }
                                    visible.push(p);
                                }
                            }
                            if let Some(err) = auth_err {
                                ExecResult::failure(1, err)
                            } else if visible.is_empty() {
                                ExecResult::success("No matches found.")
                            } else {
                                let output: String = visible
                                    .iter()
                                    .map(|p| p.display().to_string())
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                ExecResult::success(format!(
                                    "{}\n\n{} matches",
                                    output,
                                    visible.len()
                                ))
                            }
                        }
                        Err(e) => ExecResult::failure(1, format!("Glob walk failed: {}", e)),
                    }
                }
            }
            other => {
                return Err(McpError::ToolNotFound {
                    instance: self.instance_id.clone(),
                    tool: other.to_string(),
                });
            }
        };

        Ok(from_exec_result(exec))
    }

    fn notifications(&self) -> broadcast::Receiver<ServerNotification> {
        self.notif_tx.subscribe()
    }
}

impl FileToolsServer {
    fn artifact_reader_for(&self, tool_ctx: &CallContext) -> crate::kernel_db::ArtifactReader {
        crate::kernel_db::ArtifactReader {
            requester: tool_ctx.inv.principal_id,
            performer: tool_ctx.inv.actor_id,
            context: tool_ctx.inv.context_id,
            owner_user_key: false,
        }
    }

    /// Gate a tool read of a `/v/cas/<ab>/<hash>` path through the uniform
    /// CAS/artifact seam. Returns `Some(ExecResult)` on refusal or DB fault.
    fn admit_cas_path_read(&self, path: &str, tool_ctx: &CallContext) -> Option<ExecResult> {
        let hash = crate::vfs::cas_object_at(std::path::Path::new(path))?;
        let hash_str = hash.to_string();
        let reader = self.artifact_reader_for(tool_ctx);
        let read = crate::kernel_db::CasRead {
            requester: reader.requester,
            performer: reader.performer,
            context: reader.context,
            hash: Some(&hash_str),
            route: crate::kernel_db::CasReadRoute::Shell,
            owner_user_key: false,
        };
        match self.config_db.lock().cas_read_allowed(&read) {
            Ok(()) => None,
            Err(crate::kernel_db::CasReadStop::NotFound(_)) => Some(ExecResult::failure(
                1,
                format!("{path}: not found or not a text file"),
            )),
            Err(stop) => Some(ExecResult::failure(1, format!("{path}: {stop}"))),
        }
    }

    /// The refusal for a change at `path` outside the performer's `/config`
    /// reach, before the file cache or the disk sees it.
    async fn refuse_config_write(&self, actor: kaijutsu_types::PrincipalId, path: &str) -> Option<ExecResult> {
        let writes = self.config_db.lock().config_writes_for(actor);
        let refused = writes.check(&self.vfs, std::path::Path::new(path), crate::vfs::Reach::Follow).await;
        refused.err().map(|e| ExecResult::failure(1, e.to_string()))
    }

    /// Store the image in CAS and append it to the calling context's log as an
    /// Asset block; hydration places it after this call's result.
    async fn view_image(&self, path: &str, tool_ctx: &CallContext) -> McpResult<ExecResult> {
        let context = tool_ctx.require_context()?;
        let mime = crate::kj::cas::mime_from_extension(path);
        if !super::block::ATTACHABLE_IMAGE_TYPES.contains(&mime) {
            return Ok(ExecResult::failure(
                1,
                format!("{path}: view_image takes png, jpg, webp, or gif files"),
            ));
        }
        let target = std::path::Path::new(path);
        let size = match self.vfs.getattr(target).await {
            Ok(attr) => attr.size,
            Err(e) => return Ok(ExecResult::failure(1, format!("{path}: {e}"))),
        };
        // Checked before the read, so a huge file is never loaded.
        let max = super::block::MAX_ATTACHED_IMAGE_BYTES;
        if size > max as u64 {
            return Ok(ExecResult::failure(1, format!("{path}: {size} bytes is over the {max} byte image limit")));
        }
        let data = match self.vfs.read_all(target).await {
            Ok(d) => d,
            Err(e) => return Ok(ExecResult::failure(1, format!("{path}: {e}"))),
        };
        if let Err(e) = self.images.attach(context, tool_ctx.inv.actor_id, mime, &data) {
            return Ok(ExecResult::failure(1, format!("{path}: {e}")));
        }
        Ok(ExecResult::success(format!(
            "attached {path} ({mime}, {} bytes); the image follows this result",
            data.len()
        )))
    }

    /// Take a write whose flush failed back out of the cache
    /// (`FileDocumentCache::roll_back_failed_write`) and say how that went,
    /// for the tool's failure message. A rollback that cannot happen leaves
    /// the write's text in the buffer as unsaved work, and the message says so.
    fn roll_back_failed_flush(
        &self,
        path: &str,
        before: Option<BufferMark>,
        written: &str,
        actor: kaijutsu_types::PrincipalId,
    ) -> String {
        match self.cache.roll_back_failed_write(path, before, written, actor) {
            Ok(()) => "The file buffer no longer holds it.".to_string(),
            Err(e) => {
                tracing::warn!("{path}: rollback after a failed flush: {e}");
                format!("The rollback did not happen: {e}")
            }
        }
    }

    async fn write_file(&self, path: String, content: String, actor: kaijutsu_types::PrincipalId) -> ExecResult {
        let vfs_path = std::path::Path::new(&path);

        // Read-only mounts reject writes before the file cache changes.
        // This shares MountBackend's rule: a failed physical write must not
        // leave new text in a cache that still claims to mirror unchanged disk.
        if !self.vfs.is_writable(vfs_path).await {
            let existed = self.vfs.exists(vfs_path).await;
            return match self.vfs.write_all(vfs_path, content.as_bytes()).await {
                Ok(()) => ExecResult::success(format!(
                    "{} {} ({} bytes)",
                    if existed { "Updated" } else { "Created" },
                    path,
                    content.len(),
                )),
                // A refusal names its own path.
                Err(e @ crate::vfs::VfsError::ReadOnlyMount(_)) => ExecResult::failure(1, e.to_string()),
                Err(e) => ExecResult::failure(1, format!("{}: {}", path, e)),
            };
        }

        let existed = self.cache.exists(&path).await;
        let before = match self.cache.mark_buffer(&path) {
            Ok(before) => before,
            Err(e) => return ExecResult::failure(1, e),
        };
        match self.cache.create_or_replace(&path, &content, actor).await {
            Ok(_) => {
                if let Err(e) = self.cache.mark_dirty(&path) {
                    return ExecResult::failure(
                        1,
                        format!("wrote the document but failed to record it dirty: {}", e),
                    );
                }
                if let Err(e) = self.cache.flush_one(&path).await {
                    let rollback = self.roll_back_failed_flush(&path, before, &content, actor);
                    return ExecResult::failure(
                        1,
                        format!("failed to write {}: {}. {}", path, e, rollback),
                    );
                }
                ExecResult::success(format!(
                    "{} {} ({} bytes)",
                    if existed { "Updated" } else { "Created" },
                    path,
                    content.len(),
                ))
            }
            Err(e) => ExecResult::failure(1, e),
        }
    }

    async fn create_new_file_via_edit(
        &self,
        path: String,
        content: String,
        actor: kaijutsu_types::PrincipalId,
    ) -> ExecResult {
        let before = match self.cache.mark_buffer(&path) {
            Ok(before) => before,
            Err(e) => return ExecResult::failure(1, e),
        };
        if let Err(e) = self.cache.create_or_replace(&path, &content, actor).await {
            return ExecResult::failure(1, e);
        }
        if let Err(e) = self.cache.mark_dirty(&path) {
            return ExecResult::failure(
                1,
                format!("edited the document but failed to record it dirty: {}", e),
            );
        }
        if let Err(e) = self.cache.flush_one(&path).await {
            let rollback = self.roll_back_failed_flush(&path, before, &content, actor);
            return ExecResult::failure(
                1,
                format!("failed to write {}: {}. {}", path, e, rollback),
            );
        }

        let updated = match self.cache.try_read_content(&path).await {
            Ok(c) => c,
            Err(CacheReadError::Backend(e)) => {
                return ExecResult::failure(
                    1,
                    format!("edit applied but post-write read failed for {}: {}", path, e),
                );
            }
            Err(CacheReadError::NotCached) => {
                return ExecResult::failure(
                    1,
                    format!(
                        "edit applied but {} could not be read back to verify it",
                        path
                    ),
                );
            }
        };
        if updated != content {
            let line = updated.lines().zip(content.lines()).take_while(|(a, b)| a == b).count() + 1;
            return ExecResult::failure(
                1,
                format!(
                    "edit applied, but {} read back differs from it starting at line {}: \
                     another writer changed it, or the write did not land as planned. \
                     Re-read the file before further edits.",
                    path, line
                ),
            );
        }

        let context = extract_context(&updated, 0, updated.len());
        ExecResult::success(format!(
            "Created {} ({} bytes)\n\n{}",
            path,
            updated.len(),
            context
        ))
    }

    async fn apply_edit_plan(&self, p: EditParams, path: String, tool_ctx: &CallContext) -> ExecResult {
        match (&p.anchor, &p.old_string) {
            (Some(_), Some(_)) => {
                return ExecResult::failure(
                    1,
                    "provide either `anchor` (hashline) or `old_string` (string mode), not both",
                );
            }
            (None, None) => {
                return ExecResult::failure(
                    1,
                    "edit needs `old_string` (string mode) or `anchor` (hashline mode)",
                );
            }
            (None, Some(old)) if *old == p.new_string => {
                return ExecResult::failure(
                    1,
                    "old_string and new_string are identical",
                );
            }
            _ => {}
        }

        // Same gate as `write_file`: a read-only/OS mount must refuse before
        // anything touches the document cache, not after a flush fails. `edit`
        // has no raw-VFS fallback (it needs the current content to compute a
        // diff against, and a read-only target can never accept the result
        // anyway) — refuse outright.
        if !self.vfs.is_writable(std::path::Path::new(&path)).await {
            let refusal = self.vfs.read_only_refusal(std::path::Path::new(&path)).await;
            return ExecResult::failure(1, refusal.to_string());
        }

        let (ctx_id, block_id) = match self.cache.try_get_or_load(&path).await {
            Ok(ids) => ids,
            Err(CacheReadError::NotCached) => {
                // Only create when string mode explicitly targets an empty
                // preimage AND nothing exists at `path` (never clobber an
                // existing binary file or directory).
                if p.anchor.is_none()
                    && p.old_string.as_deref() == Some("")
                    && !p.new_string.is_empty()
                    && !self.vfs.exists(std::path::Path::new(&path)).await
                {
                    return self
                        .create_new_file_via_edit(path, p.new_string, tool_ctx.inv.actor_id)
                        .await;
                }
                return ExecResult::failure(1, format!("{}: not found or not a text file", path));
            }
            Err(CacheReadError::Backend(e)) => return ExecResult::failure(1, e),
        };

        // `try_get_or_load` above may have just recovered an unacknowledged swap
        // into the cache. Unlike `write_file`
        // (which goes through `create_or_replace`, already gated), this path
        // mutates the block directly via `store.edit_text` below — refuse
        // here, before that first mutation, or the swap gets clobbered and
        // only then reported as a `flush_one` failure (kaibo review of
        // `d45e0484`/`4369bd77`/`f02f3688`, "BUG 3"). Same typed check
        // `create_or_replace` runs, so the message names the same
        // `/v/swap` path and `kj swap ack`/`discard` verbs either way.
        if let Err(e) = self.cache.refuse_if_swap_recovered(&path) {
            return ExecResult::failure(1, e);
        }

        let content = match self.cache.try_read_content(&path).await {
            Ok(c) => c,
            Err(CacheReadError::NotCached) => {
                // Unreachable in practice: `try_get_or_load` just cached this
                // path above. Named rather than folded into Backend so a
                // future caller reordering these two calls gets a message
                // that still points at the right cause.
                return ExecResult::failure(
                    1,
                    format!("{}: not found or not a text file", path),
                );
            }
            Err(CacheReadError::Backend(e)) => return ExecResult::failure(1, e),
        };
        // The read above records whether disk moved under a dirty buffer. A
        // plan from that buffer would flush it over the newer disk text, so
        // refuse before touching either; the buffer's owner resolves it.
        if self.cache.disk_changed_since_load(&path) {
            return ExecResult::failure(1, format!(
                "{path}: has unsaved changes in a buffer and changed on disk since it was read; \
                 nothing was edited. Keep the buffer with the editor's :w!, or drop it with \
                 `kj swap discard '{path}'` so the disk text wins."));
        }

        let plan = if let Some(anchor) = &p.anchor {
            plan_anchor_edit(&content, anchor, &p.new_string)
        } else {
            let old = p.old_string.as_deref().unwrap_or_default();
            plan_string_edit(&content, old, &p.new_string, p.replace_all)
        };
        let plan = match plan {
            Ok(plan) => plan,
            Err(msg) => return ExecResult::failure(1, format!("{}: {}", path, msg)),
        };
        #[cfg(test)]
        if let Some(hook) = self.after_plan.lock().take() { hook(); }

        let before = match self.cache.mark_buffer(&path) {
            Ok(before) => before,
            Err(e) => return ExecResult::failure(1, e),
        };
        // One compare-and-replace: the plan's offsets are only valid against
        // the text it was planned from, so a file another writer changed
        // since then is refused rather than edited at the wrong place.
        if let Err(e) = self.cache.block_store().replace_text_if_unchanged_as(
            ctx_id, &block_id, &content, &plan.expected, Some(tool_ctx.inv.actor_id),
        ) {
            return ExecResult::failure(1, format!("{}: {}", path, e));
        }

        if let Err(e) = self.cache.mark_dirty(&path) {
            return ExecResult::failure(
                1,
                format!("edited the document but failed to record it dirty: {}", e),
            );
        }
        if let Err(e) = self.cache.flush_one(&path).await {
            let rollback = self.roll_back_failed_flush(&path, before, &plan.expected, tool_ctx.inv.actor_id);
            return ExecResult::failure(
                1,
                format!("failed to write the edit to {}: {}. {}", path, e, rollback),
            );
        }

        let updated = match self.cache.try_read_content(&path).await {
            Ok(c) => c,
            Err(CacheReadError::Backend(e)) => {
                return ExecResult::failure(
                    1,
                    format!("edit applied but post-write read failed for {}: {}", path, e),
                );
            }
            Err(CacheReadError::NotCached) => {
                return ExecResult::failure(
                    1,
                    format!(
                        "edit applied but {} could not be read back to verify it",
                        path
                    ),
                );
            }
        };
        if updated != plan.expected {
            let line = updated.lines().zip(plan.expected.lines()).take_while(|(a, b)| a == b).count() + 1;
            return ExecResult::failure(
                1,
                format!(
                    "edit applied, but {} read back differs from it starting at line {}: \
                     another writer changed it, or the write did not land as planned. \
                     Re-read the file before further edits.",
                    path, line
                ),
            );
        }

        let first_byte = plan
            .ops
            .first()
            .map(|op| {
                updated
                    .char_indices()
                    .nth(op.char_offset)
                    .map(|(b, _)| b)
                    .unwrap_or(updated.len())
            })
            .unwrap_or(0);
        let match_len = plan.ops.first().map(|op| op.insert.len()).unwrap_or(0);
        let context = extract_context(&updated, first_byte, match_len);

        ExecResult::success(format!(
            "Replaced {} occurrence{} in {}\n\n{}",
            plan.replacements,
            if plan.replacements == 1 { "" } else { "s" },
            path,
            context
        ))
    }
}

// ── Private Helpers for Read/Edit ──────────────────────────────────────────

const DEFAULT_LINE_LIMIT: u32 = 2000;
const MAX_LINE_CHARS: usize = 2000;

/// The file text a `read` call serves, without the per-line hashline
/// decoration, and the line range when it is not the whole file. The read
/// event hashes this, so the hash compares with the file's own hash.
fn served_window(content: &str, offset: Option<u32>, limit: Option<u32>) -> (String, Option<String>) {
    let total = content.lines().count();
    let start = offset.map(|o| o.saturating_sub(1)).unwrap_or(0) as usize;
    let end = start.saturating_add(limit.unwrap_or(DEFAULT_LINE_LIMIT) as usize).min(total);
    if start == 0 && end >= total {
        return (content.to_string(), None);
    }
    let window = content.lines().skip(start).take(end.saturating_sub(start)).collect::<Vec<_>>().join("\n");
    (window, Some(format!("lines {}-{}", start + 1, end)))
}

fn render_file(content: &str, path: &str, offset: Option<u32>, limit: Option<u32>) -> String {
    if content.is_empty() {
        return format!("(empty file: {})", path);
    }

    let total: usize = content.lines().count();
    let start = offset.map(|o| o.saturating_sub(1)).unwrap_or(0) as usize;
    let limit = limit.unwrap_or(DEFAULT_LINE_LIMIT) as usize;
    let end = start.saturating_add(limit).min(total);

    if start >= total {
        return format!(
            "(offset {} is past end of file: {} has {} line{})",
            start + 1,
            path,
            total,
            if total == 1 { "" } else { "s" },
        );
    }

    let width = total.to_string().len().max(4);
    let mut out: Vec<String> = content
        .lines()
        .enumerate()
        .skip(start)
        .take(end - start)
        .map(|(i, line)| {
            format!(
                "{:>width$}:{}→ {}",
                i + 1,
                line_hash(line),
                truncate_line(line),
                width = width
            )
        })
        .collect();

    if start > 0 || end < total {
        out.push(format!(
            "\n({} lines total; showing {}-{})",
            total,
            start + 1,
            end
        ));
    }

    out.join("\n")
}

fn truncate_line(line: &str) -> std::borrow::Cow<'_, str> {
    if line.chars().count() <= MAX_LINE_CHARS {
        return std::borrow::Cow::Borrowed(line);
    }
    let kept: String = line.chars().take(MAX_LINE_CHARS).collect();
    let elided = line.chars().count() - MAX_LINE_CHARS;
    std::borrow::Cow::Owned(format!("{}… (+{} chars truncated)", kept, elided))
}

#[derive(Debug, PartialEq, Eq)]
struct ReplaceOp {
    char_offset: usize,
    char_delete: usize,
    insert: String,
}

#[derive(Debug)]
struct EditPlan {
    ops: Vec<ReplaceOp>,
    expected: String,
    replacements: usize,
}

fn byte_to_char(s: &str, byte: usize) -> usize {
    s[..byte].chars().count()
}

fn plan_string_edit(
    content: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<EditPlan, String> {
    if old.is_empty() {
        if content.is_empty() {
            if new.is_empty() {
                return Err("old_string and new_string are identical".to_string());
            }
            return Ok(EditPlan {
                ops: vec![ReplaceOp {
                    char_offset: 0,
                    char_delete: 0,
                    insert: new.to_string(),
                }],
                expected: new.to_string(),
                replacements: 1,
            });
        }
        return Err("old_string must not be empty for a non-empty file".to_string());
    }

    let byte_offsets: Vec<usize> = content.match_indices(old).map(|(i, _)| i).collect();

    if byte_offsets.is_empty() {
        return Err("old_string not found. Make sure it matches exactly (whitespace \
             included), or use hashline `anchor` addressing instead."
            .to_string());
    }
    if !replace_all && byte_offsets.len() > 1 {
        return Err(format!(
            "old_string found {} times. Pass replace_all: true, add surrounding \
             context to make it unique, or address one line with `anchor`.",
            byte_offsets.len()
        ));
    }

    let char_delete = old.chars().count();
    let take = if replace_all { byte_offsets.len() } else { 1 };
    let ops = byte_offsets
        .iter()
        .take(take)
        .map(|&b| ReplaceOp {
            char_offset: byte_to_char(content, b),
            char_delete,
            insert: new.to_string(),
        })
        .collect::<Vec<_>>();

    let expected = if replace_all {
        content.replace(old, new)
    } else {
        content.replacen(old, new, 1)
    };

    let replacements = ops.len();
    Ok(EditPlan {
        ops,
        expected,
        replacements,
    })
}

struct Endpoint {
    line: usize,
    hash: String,
}

fn parse_endpoint(s: &str) -> Result<Endpoint, String> {
    let (num, hash) = s.split_once(':').ok_or_else(|| {
        format!("anchor endpoint `{s}` must be `LINE:hash` (e.g. `42:a3f1`)")
    })?;
    let line: usize = num
        .trim()
        .parse()
        .map_err(|_| format!("anchor line `{num}` is not a number"))?;
    if line == 0 {
        return Err("anchor line numbers are 1-indexed (got 0)".to_string());
    }
    if hash.is_empty() {
        return Err(format!("anchor endpoint `{s}` is missing its hash"));
    }
    Ok(Endpoint {
        line,
        hash: hash.trim().to_ascii_lowercase(),
    })
}

fn annotate_region(lines: &[&str], start: usize, end: usize) -> String {
    let lo = start.saturating_sub(1);
    let hi = end.min(lines.len());
    lines[lo..hi]
        .iter()
        .enumerate()
        .map(|(i, l)| format!("{}:{}→ {}", lo + i + 1, line_hash(l), l))
        .collect::<Vec<_>>()
        .join("\n")
}

fn plan_anchor_edit(content: &str, anchor: &str, new: &str) -> Result<EditPlan, String> {
    let (start, end) = match anchor.split_once("..") {
        Some((a, b)) => (parse_endpoint(a)?, parse_endpoint(b)?),
        None => {
            let e = parse_endpoint(anchor)?;
            let line = e.line;
            let hash = e.hash.clone();
            (e, Endpoint { line, hash })
        }
    };
    if start.line > end.line {
        return Err(format!(
            "anchor range start line {} is after end line {}",
            start.line, end.line
        ));
    }

    let lines: Vec<&str> = content.lines().collect();

    if end.line > lines.len() {
        return Err(format!(
            "anchor line {} is past end of file ({} line{})",
            end.line,
            lines.len(),
            if lines.len() == 1 { "" } else { "s" }
        ));
    }

    for ep in [&start, &end] {
        let actual = line_hash(lines[ep.line - 1]);
        if actual != ep.hash {
            return Err(format!(
                "anchor stale: line {} is now `{}`, not `{}`. The file changed \
                 since you read it — re-read and retry. Current lines:\n{}",
                ep.line,
                actual,
                ep.hash,
                annotate_region(&lines, start.line, end.line)
            ));
        }
    }

    let pieces: Vec<&str> = content.split_inclusive('\n').collect();
    debug_assert_eq!(lines.len(), pieces.len());

    let prefix: String = pieces[..start.line - 1].concat();
    let body: String = pieces[start.line - 1..end.line].concat();
    let suffix: String = pieces[end.line..].concat();

    let terminator = if body.ends_with("\r\n") {
        "\r\n"
    } else if body.ends_with('\n') {
        "\n"
    } else {
        ""
    };
    let insert = if new.is_empty() {
        String::new()
    } else {
        format!("{new}{terminator}")
    };

    let char_offset = prefix.chars().count();
    let char_delete = body.chars().count();

    let expected = format!("{prefix}{insert}{suffix}");

    Ok(EditPlan {
        ops: vec![ReplaceOp {
            char_offset,
            char_delete,
            insert,
        }],
        expected,
        replacements: 1,
    })
}

fn extract_context(content: &str, pos: usize, match_len: usize) -> String {
    let pieces: Vec<&str> = content.split_inclusive('\n').collect();
    if pieces.is_empty() {
        return String::new();
    }

    let line_of = |byte: usize| -> usize {
        let mut acc = 0;
        for (i, piece) in pieces.iter().enumerate() {
            acc += piece.len();
            if byte < acc {
                return i;
            }
        }
        pieces.len() - 1
    };

    let first = line_of(pos);
    let last = line_of(pos + match_len);
    let start = first.saturating_sub(2);
    let end = (last + 3).min(pieces.len());
    let width = end.to_string().len().max(4);

    pieces[start..end]
        .iter()
        .enumerate()
        .map(|(i, piece)| {
            // Same line notion as `str::lines` (and so as `read`/anchors): a
            // `\r` is a terminator only when a `\n` followed it.
            let line = match piece.strip_suffix('\n') {
                Some(l) => l.strip_suffix('\r').unwrap_or(l),
                None => piece,
            };
            // Same `N:hash→ text` form `read` prints, so the next anchored
            // edit can use these anchors without a re-read.
            format!(
                "{:>width$}:{}→ {}",
                start + i + 1,
                line_hash(line),
                truncate_line(line),
                width = width
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Refuse a filesystem tool call whose context has no working directory.
///
/// `call_tool` checks this before any tool-specific logic, for every arm in
/// the match below — the whole reason `CallContext::cwd` (and
/// `CallContext::cwd` beneath it) is `Option<PathBuf>` rather than a bare
/// path is to make a missing cwd unrepresentable as `/` and reject it
/// structurally instead of relying on each tool author to remember a guard.
/// Before this, `to_exec_context` silently defaulted `None` to `/`, so a
/// relative `src/main.rs` resolved to `/src/main.rs` and failed as a
/// confusing host permission error rather than a clean refusal. This
/// message is deliberately worded differently from
/// `refuse_filesystem_root_walk` below: that one fires when the model asked
/// to search a tree that resolves to the root — this one fires when the
/// model asked for nothing of the sort and the system had no cwd to give it
/// in the first place.
pub(super) fn refuse_missing_cwd(tool: &str) -> ExecResult {
    ExecResult::failure(
        1,
        format!(
            "{tool}: this context has no working directory set, so it cannot \
             resolve any path — relative or otherwise. `cd` to a directory \
             (e.g. from the interactive shell) to give this context a cwd, \
             then retry.",
        ),
    )
}

/// Refuse a tree walk rooted at the filesystem root.
///
/// `glob`/`grep` without an explicit `path` walk from the caller's cwd. A
/// context with NO cwd is caught earlier by `refuse_missing_cwd` above — so
/// by the time a search root reaches here, the context has a real cwd and
/// still ended up at `/`, which only happens by climbing out via `..`
/// (`resolve_str` folds `../../..` etc. against a concrete base). Servicing
/// that walk means descending the entire filesystem: above any repository,
/// so `.gitignore` never applies and the walk falls into build-output trees
/// until the 120s tool timeout fires. That cost a wasted agentic iteration
/// every time an autonomous turn tried to orient itself.
///
/// A refusal that names the fix is strictly better than a walk that cannot
/// finish: the model can retry with a real `path` on the next tool call
/// instead of burning two minutes discovering the timeout.
fn refuse_filesystem_root_walk(tool: &str, root: &str) -> Option<ExecResult> {
    if !normalizes_to_filesystem_root(root) {
        return None;
    }
    Some(ExecResult::failure(
        1,
        format!(
            "{tool}: refusing to walk the filesystem root ('{root}' resolves to \
             `/`). Either this context has no usable working directory, or the \
             path climbs out of one. Pass an explicit `path` under the tree you \
             mean.",
        ),
    ))
}

/// Does this path denote the filesystem root once `.` and `..` are folded?
///
/// Purely lexical — deliberately NOT `canonicalize()`, which hits the host
/// filesystem and would both lie about the VFS (paths here may be virtual,
/// e.g. `/v/docs`) and fail outright on a root that doesn't exist there.
///
/// `Path` equality alone is not enough. It compares components, so `//`,
/// `/.`, `///` already equal `/` — but `..` is NOT resolved by
/// `Components`, so `/tmp/..` compares unequal to `/` while the walker
/// happily descends from the root. That gap let a path climb out of its
/// workspace and reinstate the whole-filesystem walk this guard exists to
/// stop.
fn normalizes_to_filesystem_root(path: &str) -> bool {
    use std::path::Component;

    let p = std::path::Path::new(path);
    if !p.is_absolute() {
        // Relative paths are resolved against a cwd before reaching here;
        // a bare relative path can't denote the root on its own.
        return false;
    }

    let mut depth = 0usize;
    for component in p.components() {
        match component {
            Component::Normal(_) => depth += 1,
            // `..` above the root stays at the root, as the kernel does.
            Component::ParentDir => depth = depth.saturating_sub(1),
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    depth == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block_store::{shared_block_store, shared_block_store_with_db};
    use crate::DocKind;
    use crate::file_tools::FileDocumentCache;
    use crate::kernel_db::KernelDb;
    use crate::mcp::{Broker, InstancePolicy, ToolContent};
    use crate::vfs::backends::MemoryBackend;
    use crate::vfs::MountTable;
    use kaijutsu_cas::FileStore;
    use kaijutsu_types::{ContentType, PrincipalId, Role};

    /// A file server over throwaway block and CAS stores.
    fn file_server(cache: Arc<FileDocumentCache>, vfs: Arc<MountTable>) -> FileToolsServer {
        let cas_dir = tempfile::tempdir().unwrap().keep();
        FileToolsServer::new(
            cache,
            vfs,
            None,
            test_kernel_db(),
            super::super::block::ImageStore {
                documents: shared_block_store(PrincipalId::system()),
                cas: Arc::new(FileStore::at_path(cas_dir)),
                turns: Default::default(),
            },
        )
    }

    /// A fresh temporary `KernelDb` for tests that don't otherwise need one —
    /// `FileDocumentCache` requires a handle to back its durable swap-file
    /// marker, even when the test never exercises it.
    fn test_kernel_db() -> Arc<parking_lot::Mutex<KernelDb>> {
        Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()))
    }

    /// The file server's tools. `grep` is gone: it searched cached copies
    /// that could be stale, and the shell's `grep` reads the files.
    #[tokio::test]
    async fn the_file_tools_are_read_view_image_edit_write_and_glob() {
        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        let cache = Arc::new(FileDocumentCache::new(blocks, vfs.clone(), test_kernel_db()));
        let server = file_server(cache, vfs);
        let names: Vec<String> = server.list_tools(&CallContext::test()).await.unwrap()
            .into_iter().map(|t| t.name).collect();
        assert_eq!(names, ["read", "view_image", "edit", "write", "glob"]);
    }

    /// Every file tool checks the caller's workspace: none reaches a path
    /// outside it, and none changes a read-only path.
    #[tokio::test]
    async fn every_file_tool_honors_the_workspace_guard() {
        let db = test_kernel_db();
        let ctx = default_ctx();
        let context = ctx.inv.context_id.unwrap();
        {
            let g = db.lock();
            let owner = PrincipalId::system();
            let workspace_id = g.get_or_create_default_workspace(owner).unwrap();
            g.insert_document(&crate::kernel_db::DocumentRow {
                document_id: context,
                workspace_id,
                doc_kind: DocKind::Conversation,
                language: None,
                path: None,
                created_at: 0,
                created_by: owner,
            })
            .unwrap();
            g.insert_context(&crate::kernel_db::ContextRow {
                context_id: context,
                label: None,
                system_prompt: None,
                context_state: kaijutsu_types::ContextState::Live,
                created_at: 0,
                created_by: owner,
                forked_from: None,
                fork_kind: None,
                archived_at: None,
                workspace_id: Some(workspace_id),
                preset_id: None,
                concluded_at: None,
                last_activity_at: None,
                promoted_at: None,
                demoted_at: None,
                pinned_slot: None,
                paused_at: None,
                origin_host: None,
                performer: None,
                supervisor_ctx: None,
                persona: None,
                board_id: None,
            })
            .unwrap();
            for (path, read_only) in [("/tmp/rw", false), ("/tmp/ro", true)] {
                g.insert_workspace_path(&crate::kernel_db::WorkspacePathRow {
                    workspace_id,
                    path: path.into(),
                    read_only,
                    created_at: 0,
                })
                .unwrap();
            }
        }

        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        for dir in ["/tmp/ro", "/tmp/out"] {
            vfs.mkdir(std::path::Path::new(dir), 0o755).await.unwrap();
            vfs.write_all(&std::path::Path::new(dir).join("a.txt"), b"before\n").await.unwrap();
            vfs.write_all(&std::path::Path::new(dir).join("a.png"), b"\x89PNG\r\n\x1a\n").await.unwrap();
        }
        let cache = Arc::new(FileDocumentCache::new(blocks.clone(), vfs.clone(), db.clone()));
        let server = FileToolsServer::new(
            cache,
            vfs.clone(),
            Some(crate::file_tools::WorkspaceGuard::new(db.clone())),
            db.clone(),
            super::super::block::ImageStore {
                documents: blocks,
                cas: Arc::new(FileStore::at_path(tempfile::tempdir().unwrap().keep())),
                turns: Default::default(),
            },
        );
        let broker = Arc::new(Broker::new());
        broker.register(Arc::new(server), InstancePolicy::default()).await.unwrap();

        let outside = "outside workspace scope";
        let read_only = "is read-only";
        let edit = |path: &str| serde_json::json!({ "path": path, "old_string": "before", "new_string": "after" });
        let write = |path: &str| serde_json::json!({ "path": path, "content": "after\n" });
        for (tool, args, refusal) in [
            ("read", serde_json::json!({ "path": "/tmp/out/a.txt" }), outside),
            ("view_image", serde_json::json!({ "path": "/tmp/out/a.png" }), outside),
            ("glob", serde_json::json!({ "pattern": "*.txt", "path": "/tmp/out" }), outside),
            ("glob", serde_json::json!({ "pattern": "../out/*.txt", "path": "/tmp/ro" }), outside),
            ("edit", edit("/tmp/out/a.txt"), outside),
            ("write", write("/tmp/out/a.txt"), outside),
            ("edit", edit("/tmp/ro/a.txt"), read_only),
            ("write", write("/tmp/ro/a.txt"), read_only),
            ("write", write("/tmp/ro/new.txt"), read_only),
        ] {
            let result = call_with_ctx(&broker, tool, args.clone(), &ctx).await;
            let text = format!("{:?}", result.content);
            assert!(result.is_error && text.contains(refusal), "{tool} {args}: {text}");
        }

        // `..` behind a wildcard names no directory the walk visits.
        let hidden = serde_json::json!({ "pattern": "*/../../out/*.txt", "path": "/tmp/ro" });
        let result = call_with_ctx(&broker, "glob", hidden, &ctx).await;
        assert!(!format!("{:?}", result.content).contains("/out/"), "{:?}", result.content);

        for path in ["/tmp/ro/a.txt", "/tmp/out/a.txt"] {
            assert_eq!(vfs.read_all(std::path::Path::new(path)).await.unwrap(), b"before\n", "{path}");
        }
        assert!(!vfs.exists(std::path::Path::new("/tmp/ro/new.txt")).await);
        let allowed = call_with_ctx(&broker, "read", serde_json::json!({ "path": "/tmp/ro/a.txt" }), &ctx).await;
        assert!(!allowed.is_error, "a read-only path is still readable: {:?}", allowed.content);
    }

    async fn broker_with_file(path: &str, content: &str) -> (Arc<Broker>, Arc<FileDocumentCache>) {
        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        let cache = Arc::new(FileDocumentCache::new(blocks, vfs.clone(), test_kernel_db()));
        cache.create_or_replace(path, content, PrincipalId::system()).await.unwrap();

        let server = Arc::new(file_server(cache.clone(), vfs));
        let broker = Arc::new(Broker::new());
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();
        (broker, cache)
    }

    /// The default test context: a concrete cwd under the mounted `/tmp`
    /// backend. Most tests pass absolute paths and don't care what this is,
    /// but it must be `Some` — a `None` cwd is refused up front by every
    /// tool now (`refuse_missing_cwd`), so tests that aren't specifically
    /// exercising that refusal need a real one to get past it.
    fn default_ctx() -> CallContext {
        CallContext::test().with_cwd(std::path::PathBuf::from("/tmp"))
    }

    async fn call(broker: &Broker, tool: &str, args: serde_json::Value) -> KernelToolResult {
        call_with_ctx(broker, tool, args, &default_ctx()).await
    }

    async fn call_with_ctx(
        broker: &Broker,
        tool: &str,
        args: serde_json::Value,
        ctx: &CallContext,
    ) -> KernelToolResult {
        broker
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new(FileToolsServer::INSTANCE),
                    tool: tool.to_string(),
                    arguments: args,
                },
                ctx,
                CancellationToken::new(),
            )
            .await
            .unwrap()
    }

    /// An edit whose unsaved text cannot be recorded in `buffers.db` fails
    /// loudly. The swap marker stands: with the file document it still
    /// recovers the edit.
    #[tokio::test]
    async fn edit_fails_loudly_when_buffers_db_cannot_record_the_text() {
        let path = "/tmp/buffers_fault.txt";
        let (broker, cache) = broker_with_file(path, "before").await;
        cache
            .buffers_for_test()
            .lock()
            .conn_for_test()
            .execute_batch("CREATE TRIGGER fault BEFORE INSERT ON file_buffers BEGIN SELECT RAISE(ABORT, 'buffer write fault'); END;")
            .unwrap();

        let result = call(&broker, "edit", serde_json::json!({
            "path": path, "old_string": "before", "new_string": "after",
        })).await;

        assert!(result.is_error, "the edit must fail: {}", text_of(&result));
        assert!(text_of(&result).contains("buffer write fault"), "{}", text_of(&result));
        assert!(cache.buffers_for_test().lock().get(path).unwrap().is_none());
        assert!(cache.db_for_test().lock().get_dirty_file_buffer(path).unwrap().is_some());
    }

    /// One file-tool edit writes its `buffers.db` row once.
    #[tokio::test]
    async fn an_edit_writes_its_buffers_db_row_once() {
        let path = "/tmp/buffers_once.txt";
        let (broker, cache) = broker_with_file(path, "before").await;
        cache
            .buffers_for_test()
            .lock()
            .conn_for_test()
            .execute_batch(
                "CREATE TABLE writes (n INTEGER);
                 CREATE TRIGGER count_insert AFTER INSERT ON file_buffers BEGIN INSERT INTO writes VALUES (1); END;
                 CREATE TRIGGER count_update AFTER UPDATE ON file_buffers BEGIN INSERT INTO writes VALUES (2); END;",
            )
            .unwrap();
        let result = call(&broker, "edit", serde_json::json!({
            "path": path, "old_string": "before", "new_string": "after",
        })).await;
        assert!(!result.is_error, "{}", text_of(&result));
        let writes: i64 = cache
            .buffers_for_test()
            .lock()
            .conn_for_test()
            .query_row("SELECT COUNT(*) FROM writes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(writes, 1);
    }

    /// A file-tool edit records its text before it flushes and removes the
    /// row when the flush lands, so nothing is left behind.
    #[tokio::test]
    async fn a_write_that_flushes_leaves_no_row_behind() {
        let path = "/tmp/buffers_flushed.txt";
        let (broker, cache) = broker_with_file(path, "before").await;
        let result = call(&broker, "edit", serde_json::json!({
            "path": path, "old_string": "before", "new_string": "after",
        })).await;
        assert!(!result.is_error, "{}", text_of(&result));
        assert!(cache.buffers_for_test().lock().get(path).unwrap().is_none());
    }

    #[tokio::test]
    async fn edit_attributes_the_file_document_to_the_current_performer() {
        let path = "/tmp/attribution.txt";
        let (broker, cache) = broker_with_file(path, "before").await;
        let performer = PrincipalId::new();
        let ctx = default_ctx().with_actor(performer, None);

        let result = call_with_ctx(
            &broker,
            "edit",
            serde_json::json!({
                "path": path,
                "old_string": "before",
                "new_string": "after",
            }),
            &ctx,
        )
        .await;

        assert!(!result.is_error, "edit failed: {}", text_of(&result));
        assert_eq!(
            cache
                .block_store()
                .get(crate::file_tools::cache::file_context_id(path))
                .expect("file document")
                .doc
                .principal_id(),
            performer,
            "the current performer, rather than the file hydrator, owns the live edit"
        );
    }

    /// An edit planned against text another writer has since changed must
    /// refuse and leave that writer's text alone, not apply its offsets to
    /// the newer text.
    #[tokio::test]
    async fn edit_refuses_when_the_file_changed_after_it_was_planned() {
        let path = "/tmp/race.txt";
        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        let cache = Arc::new(FileDocumentCache::new(blocks, vfs.clone(), test_kernel_db()));
        cache.create_or_replace(path, "alpha beta gamma\n", PrincipalId::system()).await.unwrap();
        let server = Arc::new(file_server(cache.clone(), vfs));
        let (ctx_id, block_id) = cache.try_get_or_load(path).await.unwrap();
        let writer = cache.block_store().clone();
        *server.after_plan.lock() = Some(Box::new(move || {
            writer.edit_text(ctx_id, &block_id, 0, "PREFIX ", 0).unwrap();
        }));
        let broker = Arc::new(Broker::new());
        broker.register(server, InstancePolicy::default()).await.unwrap();

        let result = call(&broker, "edit", serde_json::json!({
            "path": path, "old_string": "gamma", "new_string": "delta",
        })).await;

        assert!(result.is_error, "a stale edit must refuse: {}", text_of(&result));
        assert!(text_of(&result).contains("changed while the edit was prepared"), "{}", text_of(&result));
        assert_eq!(cache.try_read_content(path).await.unwrap(), "PREFIX alpha beta gamma\n",
            "the other writer's text must survive untouched");
    }

    /// A dirty buffer whose file changed on disk is behind the disk: an edit
    /// planned from it and flushed would overwrite the newer text. It must
    /// refuse and leave both disk and buffer alone.
    #[tokio::test]
    async fn edit_refuses_a_dirty_buffer_the_disk_moved_under() {
        let path = "/tmp/moved.txt";
        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        let cache = Arc::new(FileDocumentCache::new(blocks, vfs.clone(), test_kernel_db()));
        vfs.write_all(std::path::Path::new(path), b"one two\n").await.unwrap();
        assert_eq!(cache.try_read_content(path).await.unwrap(), "one two\n");
        cache.create_or_replace(path, "one two unsaved\n", PrincipalId::system()).await.unwrap();
        cache.mark_dirty(path).unwrap();
        vfs.write_all(std::path::Path::new(path), b"external\n").await.unwrap();
        let server = Arc::new(file_server(cache.clone(), vfs.clone()));
        let broker = Arc::new(Broker::new());
        broker.register(server, InstancePolicy::default()).await.unwrap();

        let result = call(&broker, "edit", serde_json::json!({
            "path": path, "old_string": "two", "new_string": "three",
        })).await;

        assert!(result.is_error, "an edit over a stale buffer must refuse: {}", text_of(&result));
        assert!(text_of(&result).contains("changed on disk"), "{}", text_of(&result));
        let disk = vfs.read_all(std::path::Path::new(path)).await.unwrap();
        assert_eq!(disk, b"external\n", "the newer disk text must survive");
        assert_eq!(cache.try_read_content(path).await.unwrap(), "one two unsaved\n", "the buffer must be untouched");
    }

    /// A broker over a `/tmp` whose writes the test can fail, with `path`
    /// already on disk holding `content`.
    async fn broker_with_faulty_file(
        path: &str,
        content: &str,
    ) -> (
        Arc<Broker>,
        Arc<FileDocumentCache>,
        Arc<MountTable>,
        Arc<parking_lot::Mutex<KernelDb>>,
        Arc<crate::vfs::backends::faulty::Faults>,
    ) {
        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        let (backend, faults) = crate::vfs::backends::faulty::FaultyBackend::new();
        vfs.mount("/tmp", backend).await;
        vfs.write_all(std::path::Path::new(path), content.as_bytes()).await.unwrap();
        let db = test_kernel_db();
        let cache = Arc::new(FileDocumentCache::new(blocks, vfs.clone(), db.clone()));
        let server = Arc::new(file_server(cache.clone(), vfs.clone()));
        let broker = Arc::new(Broker::new());
        broker.register(server, InstancePolicy::default()).await.unwrap();
        (broker, cache, vfs, db, faults)
    }

    /// A write whose flush fails leaves no swap marker behind: after a
    /// restart, a marker would recover the failed text as unsaved work and
    /// block later writes until someone ran `kj swap`.
    #[tokio::test]
    async fn a_failed_write_flush_leaves_no_swap_marker() {
        let path = "/tmp/flushfail.txt";
        let (broker, cache, _vfs, db, faults) = broker_with_faulty_file(path, "disk\n").await;
        faults.fail_writes(true);

        let result = call(&broker, "write", serde_json::json!({ "path": path, "content": "never landed\n" })).await;

        assert!(result.is_error, "a write whose flush fails must fail: {}", text_of(&result));
        assert!(
            db.lock().list_dirty_file_buffers().unwrap().is_empty(),
            "a rolled-back write must not leave a swap marker"
        );
        faults.fail_writes(false);
        assert!(
            !cache.try_read_content(path).await.unwrap().contains("never landed"),
            "a later read must not serve text that never reached disk"
        );
    }

    /// An editor session pins its buffer. An `edit` whose flush fails must
    /// still take its text back out of that buffer, or the session's next
    /// `:w` writes the edit the tool reported as failed.
    #[tokio::test]
    async fn a_failed_edit_flush_under_an_open_editor_takes_the_edit_back() {
        let path = "/tmp/pinned.txt";
        let (broker, cache, vfs, db, faults) = broker_with_faulty_file(path, "alpha\n").await;
        cache.try_get_or_load(path).await.unwrap();
        cache.pin(path, 1).unwrap();
        faults.fail_writes(true);

        let result = call(&broker, "edit", serde_json::json!({
            "path": path, "old_string": "alpha", "new_string": "beta",
        })).await;

        assert!(result.is_error, "an edit whose flush fails must fail: {}", text_of(&result));
        assert!(
            db.lock().get_dirty_file_buffer(path).unwrap().is_none(),
            "the rolled-back buffer holds no unsaved work"
        );
        faults.fail_writes(false);
        // The session's `:w`. The failed write truncated the file first, so
        // the W12 guard may refuse; either way nothing may write the edit.
        match cache.flush_one_guarded(path, false).await {
            Ok(()) | Err(crate::file_tools::cache::FlushError::DiskChanged { .. }) => {}
            Err(e) => panic!("the session's :w failed: {e}"),
        }
        let disk = vfs.read_all(std::path::Path::new(path)).await.unwrap();
        assert_ne!(disk, b"beta\n", "the failed edit must never reach disk through the editor");
        assert!(!cache.try_read_content(path).await.unwrap().contains("beta"));
    }

    fn text_of(r: &KernelToolResult) -> String {
        match r.content.first() {
            Some(ToolContent::Text(s)) => s.clone(),
            other => panic!("expected text content, got {other:?}"),
        }
    }

    /// Every tool in this server must refuse a context with no cwd, up
    /// front — before parsing its own params, let alone resolving a path.
    /// `CallContext::test()` carries no cwd; previously `to_exec_context`
    /// fabricated `/` for it, which both violated `CallContext::cwd`'s own
    /// documented contract ("`None` means filesystem tools must reject")
    /// and, concretely, sent autonomous turns walking the entire filesystem
    /// on a pathless `glob`/`grep` until the 120s tool timeout fired. Empty
    /// `{}` args are enough: the check runs before any arg is even
    /// deserialized, so a tool that would otherwise reject
    /// missing-required-field input must still surface the cwd refusal
    /// first.
    #[tokio::test]
    async fn every_tool_rejects_a_context_with_no_cwd() {
        let (broker, _cache) = broker_with_file("/tmp/a.rs", "fn main() {}\n").await;

        for tool in ["read", "edit", "write", "glob"] {
            let res = call_with_ctx(&broker, tool, serde_json::json!({}), &CallContext::test()).await;
            assert!(res.is_error, "{tool}: expected refusal, got: {}", text_of(&res));
            let msg = text_of(&res);
            assert!(
                msg.contains("no working directory set"),
                "{tool}: refusal must name the actual problem, not the root-walk wording \
                 (a context with no cwd never asked to search anything): {msg}"
            );
        }
    }

    /// The concrete case gemini's review flagged: a relative path on a
    /// cwd-less context must be refused, not silently resolved against a
    /// fabricated `/` (which would turn `src/main.rs` into `/src/main.rs`
    /// and fail as a confusing host permission error instead of a clean
    /// refusal naming the real problem).
    #[tokio::test]
    async fn relative_path_with_no_cwd_is_refused_not_resolved_against_root() {
        let (broker, _cache) = broker_with_file("/tmp/a.rs", "fn main() {}\n").await;

        let res = call_with_ctx(
            &broker,
            "read",
            serde_json::json!({ "path": "src/main.rs" }),
            &CallContext::test(),
        )
        .await;

        assert!(res.is_error, "expected refusal, got: {}", text_of(&res));
        let msg = text_of(&res);
        assert!(
            msg.contains("no working directory set"),
            "got: {msg}"
        );
        assert!(
            !msg.contains("/src/main.rs"),
            "must refuse before resolving against a fabricated root, not after: {msg}"
        );
    }

    /// A pathless `glob` from a context whose cwd genuinely IS the
    /// filesystem root must still refuse, not walk. Unlike the cwd-less
    /// case above (caught earlier by `refuse_missing_cwd`), this context has
    /// a real, concrete cwd — it just happens to be `/` — so it reaches
    /// `refuse_filesystem_root_walk` instead.
    #[tokio::test]
    async fn glob_without_path_refuses_a_filesystem_root_walk() {
        let (broker, _cache) = broker_with_file("/tmp/a.rs", "fn main() {}\n").await;
        let ctx = CallContext::test().with_cwd(std::path::PathBuf::from("/"));

        let res = call_with_ctx(&broker, "glob", serde_json::json!({ "pattern": "**/Cargo.toml" }), &ctx).await;

        assert!(res.is_error, "expected refusal, got: {}", text_of(&res));
        let msg = text_of(&res);
        assert!(
            msg.contains("refusing to walk the filesystem root"),
            "refusal must say what it refused: {msg}"
        );
        assert!(
            msg.contains("path"),
            "refusal must name the fix (pass an explicit path): {msg}"
        );
    }


    /// A path that CLIMBS OUT of its workspace reaches the root walk the
    /// guard exists to stop, even from a context with a perfectly ordinary
    /// cwd (`/tmp`). `Path` equality misses this: `..` is not folded by
    /// `Components`, so `/tmp/..` compares unequal to `/` while the walker
    /// descends from the root all the same.
    #[tokio::test]
    async fn glob_refuses_a_path_that_climbs_out_to_the_root() {
        let (broker, _cache) = broker_with_file("/tmp/c.rs", "fn main() {}\n").await;

        let res = call(
            &broker,
            "glob",
            serde_json::json!({ "pattern": "**/*.rs", "path": "/tmp/.." }),
        )
        .await;

        assert!(res.is_error, "expected refusal, got: {}", text_of(&res));
        assert!(
            text_of(&res).contains("refusing to walk the filesystem root"),
            "a path resolving to `/` must be refused however it spells it: {}",
            text_of(&res)
        );
    }

    /// A pattern with literal leading directories matches beneath them, with
    /// or without a wildcard, and at any depth after the prefix.
    #[tokio::test]
    async fn glob_matches_behind_a_literal_prefix() {
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        for dir in ["/tmp/ro", "/tmp/ro/deep"] {
            vfs.mkdir(std::path::Path::new(dir), 0o755).await.unwrap();
        }
        for file in ["/tmp/top.txt", "/tmp/ro/a.txt", "/tmp/ro/deep/b.txt"] {
            vfs.create(std::path::Path::new(file), 0o644).await.unwrap();
        }
        let cache = Arc::new(FileDocumentCache::new(
            shared_block_store(PrincipalId::system()), vfs.clone(), test_kernel_db(),
        ));
        let broker = Arc::new(Broker::new());
        broker.register(Arc::new(file_server(cache, vfs)), InstancePolicy::default()).await.unwrap();

        for (pattern, found) in [
            ("ro/*.txt", &["/tmp/ro/a.txt"][..]),
            ("ro/deep/*.txt", &["/tmp/ro/deep/b.txt"]),
            ("ro/**/*.txt", &["/tmp/ro/a.txt", "/tmp/ro/deep/b.txt"]),
            ("ro/a.txt", &["/tmp/ro/a.txt"]),
            ("top.txt", &["/tmp/top.txt"]),
        ] {
            let res = call(&broker, "glob", serde_json::json!({ "pattern": pattern, "path": "/tmp" })).await;
            let text = text_of(&res);
            let paths: Vec<&str> = text.lines().filter(|line| line.starts_with('/')).collect();
            assert_eq!(paths, found, "{pattern}: {text}");
        }
    }

    /// An absolute *pattern* must not escape the given `path`.
    ///
    /// `PathBuf::push` replaces the whole path when handed an absolute
    /// component, so if `split_static_dir()` ever returned one, the base would
    /// silently become `/` — which is why the guard sits on `search_root`
    /// rather than on `base`. It drops the anchor: `/etc/*.conf` yields `etc`
    /// and `/**/*.rs` yields an empty directory. This test pins that, so a
    /// future kaish-glob that returns an absolute directory fails here instead
    /// of quietly widening every walk.
    #[tokio::test]
    async fn an_absolute_pattern_does_not_escape_the_given_path() {
        let (broker, _cache) = broker_with_file("/tmp/d.rs", "fn main() {}\n").await;

        let res = call(
            &broker,
            "glob",
            serde_json::json!({ "pattern": "/**/*.rs", "path": "/tmp" }),
        )
        .await;

        assert!(
            !text_of(&res).contains("refusing to walk the filesystem root"),
            "walk stayed under /tmp, so the root guard must not fire: {}",
            text_of(&res)
        );
    }

    #[test]
    fn root_normalization_folds_dots_and_parents() {
        // Component-equality already handles these.
        for s in ["/", "//", "/.", "/./", "///"] {
            assert!(normalizes_to_filesystem_root(s), "{s} should be the root");
        }
        // These are the ones plain `Path` equality misses.
        for s in ["/tmp/..", "/a/b/../..", "/a/../"] {
            assert!(
                normalizes_to_filesystem_root(s),
                "{s} climbs back to the root and must be caught"
            );
        }
        // And these must NOT be refused.
        for s in ["/tmp", "/a/b/..", "/home/player/src", "relative/path"] {
            assert!(
                !normalizes_to_filesystem_root(s),
                "{s} is a real directory, not the root"
            );
        }
    }

    /// The guard must not over-refuse: an explicit path is let through.
    /// Without this, "refuse the root" could be satisfied by refusing
    /// everything.
    ///
    /// Asserts only that the *root refusal* doesn't fire — this harness mounts
    /// a `MemoryBackend` the walker doesn't surface files from (the sibling
    /// `glob_via_broker` likewise only asserts it didn't error), so a match
    /// count would be testing the fixture, not the guard.
    #[tokio::test]
    async fn glob_with_an_explicit_path_is_not_refused() {
        let (broker, _cache) = broker_with_file("/tmp/found.rs", "fn main() {}\n").await;

        let res = call(
            &broker,
            "glob",
            serde_json::json!({ "pattern": "*.rs", "path": "/tmp" }),
        )
        .await;

        assert!(
            !text_of(&res).contains("refusing to walk the filesystem root"),
            "an explicit path must not trip the root guard: {}",
            text_of(&res)
        );
    }

    #[tokio::test]
    async fn edit_multibyte_string_mode_round_trips_via_broker() {
        let path = "/tmp/issues.md";
        let content = "# 改善\n\n- α bullet\n- target line →\n";
        let (broker, cache) = broker_with_file(path, content).await;

        let res = call(
            &broker,
            "edit",
            serde_json::json!({
                "path": path,
                "old_string": "target line →",
                "new_string": "REPLACED",
            }),
        )
        .await;
        assert!(!res.is_error, "edit failed: {}", text_of(&res));
        assert_eq!(
            cache.try_read_content(path).await.unwrap(),
            "# 改善\n\n- α bullet\n- REPLACED\n"
        );
    }

    #[tokio::test]
    async fn edit_anchor_mode_round_trips_via_broker() {
        let path = "/tmp/doc.md";
        let content = "# 改善\n\n- α bullet\n- target line →\n";
        let (broker, cache) = broker_with_file(path, content).await;

        let read = call(&broker, "read", serde_json::json!({ "path": path })).await;
        let rendered = text_of(&read);
        let line = rendered
            .lines()
            .find(|l| l.contains("target"))
            .expect("read output should contain the target line");
        let anchor = line.split_once('→').unwrap().0.trim().to_string();

        let res = call(
            &broker,
            "edit",
            serde_json::json!({
                "path": path,
                "anchor": anchor,
                "new_string": "- done",
            }),
        )
        .await;
        assert!(!res.is_error, "anchor edit failed: {}", text_of(&res));
        assert_eq!(
            cache.try_read_content(path).await.unwrap(),
            "# 改善\n\n- α bullet\n- done\n"
        );
    }

    /// Pull `N:hash` out of the window line whose text contains `needle`.
    fn window_anchor(out: &str, needle: &str) -> String {
        let line = out
            .lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no window line with {needle:?} in: {out}"));
        let (head, _) = line.split_once('→').expect("window line has an arrow");
        assert!(head.contains(':'), "window line lacks a hash: {line:?}");
        head.trim().to_string()
    }

    /// The success window prints hashline anchors, and an anchor copied from
    /// it works in the next edit even though the first edit shifted lines.
    #[tokio::test]
    async fn edit_string_mode_window_carries_usable_anchors() {
        let path = "/tmp/win.md";
        let (broker, cache) = broker_with_file(path, "a\n\nb\nTARGET\nc\nd\n").await;

        let res = call(
            &broker,
            "edit",
            serde_json::json!({ "path": path, "old_string": "TARGET", "new_string": "x1\nx2\nx3" }),
        )
        .await;
        assert!(!res.is_error, "edit failed: {}", text_of(&res));
        let out = text_of(&res);
        assert!(
            out.contains(&format!("4:{}→ x1", line_hash("x1"))),
            "window must be hashline form, got: {out}"
        );

        let anchor = window_anchor(&out, " c");
        let res2 = call(
            &broker,
            "edit",
            serde_json::json!({ "path": path, "anchor": anchor, "new_string": "C" }),
        )
        .await;
        assert!(!res2.is_error, "anchor from window rejected: {}", text_of(&res2));
        assert_eq!(
            cache.try_read_content(path).await.unwrap(),
            "a\n\nb\nx1\nx2\nx3\nC\nd\n"
        );
    }

    #[tokio::test]
    async fn edit_anchor_mode_window_carries_usable_anchors() {
        let path = "/tmp/win2.md";
        let content = "a\nb\nc\nd\ne\n";
        let (broker, cache) = broker_with_file(path, content).await;

        let res = call(
            &broker,
            "edit",
            serde_json::json!({
                "path": path,
                "anchor": format!("2:{}", line_hash("b")),
                "new_string": "B1\nB2",
            }),
        )
        .await;
        assert!(!res.is_error, "edit failed: {}", text_of(&res));
        let out = text_of(&res);
        let anchor = window_anchor(&out, "→ d");
        assert!(anchor.starts_with("5:"), "d moved to line 5: {out}");
        let res2 = call(
            &broker,
            "edit",
            serde_json::json!({ "path": path, "anchor": anchor, "new_string": "D" }),
        )
        .await;
        assert!(!res2.is_error, "anchor from window rejected: {}", text_of(&res2));
        assert_eq!(cache.try_read_content(path).await.unwrap(), "a\nB1\nB2\nc\nD\ne\n");
    }

    /// `apply_edit_plan` converts `try_get_or_load`/`try_read_content`'s typed
    /// [`CacheReadError`] into an `ExecResult` at two call sites. A missing
    /// path is [`CacheReadError::NotCached`] — benign — and must report a
    /// "not found" message, distinct from what a real
    /// [`CacheReadError::Backend`] failure would say. Before this typed
    /// conversion both call sites collapsed through the opaque `get_or_load`/
    /// `read_content` wrappers, which would still name the file here (the
    /// wrapper's `Display` text says so), but gave a caller no way to act on
    /// the distinction — this test pins the message this call site now picks
    /// for the benign case specifically, not just that it fails.
    #[tokio::test]
    async fn edit_missing_file_reports_not_found() {
        let (broker, _cache) = broker_with_file("/tmp/other.txt", "unrelated").await;

        let res = call(
            &broker,
            "edit",
            serde_json::json!({
                "path": "/tmp/does-not-exist.txt",
                "old_string": "a",
                "new_string": "b",
            }),
        )
        .await;

        assert!(res.is_error, "edit on a missing file must fail");
        let msg = text_of(&res);
        assert_eq!(
            msg,
            "/tmp/does-not-exist.txt: not found or not a text file",
            "a missing file must report NotCached's message, not a raw backend string: {msg}"
        );
    }

    #[tokio::test]
    async fn edit_stale_anchor_fails_loud_via_broker() {
        let path = "/tmp/stale.md";
        let (broker, cache) = broker_with_file(path, "one\ntwo\nthree\n").await;

        let res = call(
            &broker,
            "edit",
            serde_json::json!({
                "path": path,
                "anchor": "2:0000",
                "new_string": "X",
            }),
        )
        .await;
        assert!(res.is_error, "stale anchor should fail");
        assert!(text_of(&res).contains("stale"), "got: {}", text_of(&res));
        assert_eq!(cache.try_read_content(path).await.unwrap(), "one\ntwo\nthree\n");
    }

    /// BUG 3 regression (kaibo review of `d45e0484`/`4369bd77`/`f02f3688`):
    /// `apply_edit_plan` called `try_get_or_load` (which recovers a swap into the
    /// cache with `swap_recovered: true`) and then mutated the block directly
    /// via `store.edit_text` — bypassing `create_or_replace`'s swap check
    /// entirely. `flush_one` refused afterward, but by then the recovered
    /// content was already clobbered, and the rollback's `invalidate_document`
    /// deleted the document outright — losing the swap and orphaning the
    /// `dirty_file_buffers` row (the next load would create a fresh doc from
    /// disk and never see the row again). The edit must refuse *before* its
    /// first `edit_text` call. Falsify by removing `apply_edit_plan`'s
    /// `refuse_if_swap_recovered` check.
    #[tokio::test]
    async fn edit_refuses_a_recovered_swap_before_mutating_it() {
        let path = "/tmp/swap_edit.md";
        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        vfs.write_all(std::path::Path::new(path), b"disk-v1")
            .await
            .unwrap();
        let db = test_kernel_db();
        let cache = Arc::new(FileDocumentCache::new(blocks, vfs.clone(), db.clone()));

        // Load, then dirty it with an unsaved edit.
        assert_eq!(cache.try_read_content(path).await.unwrap(), "disk-v1");
        cache.create_or_replace(path, "unsaved-edit", PrincipalId::system()).await.unwrap();
        cache.mark_dirty(path).unwrap();
        // No flush — this is the unsaved edit. Drop the in-memory entry
        // (simulating a restart) while the document and the durable
        // `dirty_file_buffers` row survive.
        cache.invalidate(path).unwrap();

        let server = Arc::new(file_server(cache.clone(), vfs));
        let broker = Arc::new(Broker::new());
        broker.register(server, InstancePolicy::default()).await.unwrap();

        // Recovers the swap into the cache — same as a fresh `vi`/`read`
        // after restart would.
        assert_eq!(cache.try_read_content(path).await.unwrap(), "unsaved-edit");
        assert!(cache.swap_recovered(path), "must have recovered as a swap");

        let res = call(
            &broker,
            "edit",
            serde_json::json!({
                "path": path,
                "old_string": "unsaved",
                "new_string": "CLOBBERED",
            }),
        )
        .await;

        assert!(res.is_error, "edit onto a recovered swap must refuse");
        assert_eq!(
            text_of(&res),
            crate::file_tools::cache::FlushError::UnacknowledgedSwap {
                path: path.to_string(),
            }
            .to_string(),
            "must carry the same message shape create_or_replace's refusal uses"
        );

        // The block must be untouched by the refused edit — still exactly
        // the recovered swap content, not "CLOBBERED" and not "disk-v1".
        assert_eq!(
            cache.try_read_content(path).await.unwrap(),
            "unsaved-edit",
            "a refused edit must not have mutated the recovered buffer"
        );
        assert!(
            cache.swap_recovered(path),
            "still an unacknowledged swap — the refusal did not consume it"
        );
        // The durable marker must survive too — `/v/swap` reads from exactly
        // this row, and a lost row here means the recovered work becomes
        // unreachable even though the block content above is intact.
        assert!(
            db.lock().get_dirty_file_buffer(path).unwrap().is_some(),
            "the dirty_file_buffers row must survive a refused edit"
        );
    }

    #[tokio::test]
    async fn glob_via_broker() {
        let db = Arc::new(parking_lot::Mutex::new(KernelDb::temporary().unwrap()));
        let creator = PrincipalId::system();
        let ws_id = db
            .lock()
            .get_or_create_default_workspace(creator)
            .unwrap();
        let store = shared_block_store_with_db(db.clone(), ws_id, creator);

        let vfs = Arc::new(MountTable::new());
        let cache = Arc::new(FileDocumentCache::new(store, vfs.clone(), db));

        let server = Arc::new(file_server(cache, vfs));
        let broker = Arc::new(Broker::new());
        broker
            .register(server, InstancePolicy::default())
            .await
            .unwrap();

        // `CallContext::test()` carries no cwd, and every tool now refuses
        // that up front (`refuse_missing_cwd`), so this needs a concrete
        // one to reach the broker→tool plumbing this test actually checks.
        // The `path` param stays explicit too — a pathless walk would still
        // hit the root-walk guard, see `glob_without_path_refuses_a_filesystem_root_walk`.
        let ctx = CallContext::test().with_cwd(std::path::PathBuf::from("/tmp"));
        let result = broker
            .call_tool(
                KernelCallParams {
                    instance: InstanceId::new(FileToolsServer::INSTANCE),
                    tool: "glob".to_string(),
                    arguments: serde_json::json!({
                        "pattern": "**/*.nonexistent",
                        "path": "/tmp",
                    }),
                },
                &ctx,
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(!result.is_error, "glob should not error: {:?}", result.content);
        assert!(matches!(result.content.first(), Some(ToolContent::Text(_))));
    }

    // ── Render file tests ────────────────────────────────────────────────────

    #[test]
    fn empty_file_notes_emptiness() {
        assert!(render_file("", "/x.rs", None, None).contains("empty file"));
    }

    #[test]
    fn offset_is_one_indexed() {
        let content = "a\nb\nc\nd\n";
        // offset=2 should start at line 2 ("b"), not line 3.
        let out = render_file(content, "/x", Some(2), Some(1));
        assert!(out.contains(&format!("2:{}→ b", line_hash("b"))), "got: {out}");
        assert!(!out.contains("→ c"));
    }

    #[test]
    fn lines_carry_a_content_hash() {
        let out = render_file("alpha\n", "/x", None, None);
        // `LINE:hash→ content` — the anchor `edit` addresses lines by.
        assert!(out.contains(&format!("1:{}→ alpha", line_hash("alpha"))), "got: {out}");
    }

    #[test]
    fn default_limit_bounds_output_and_adds_footer() {
        let content: String = (1..=3000).map(|n| format!("line{n}\n")).collect();
        let out = render_file(&content, "/big", None, None);
        let shown = out.lines().filter(|l| l.contains("→ line")).count();
        assert_eq!(shown, DEFAULT_LINE_LIMIT as usize);
        assert!(out.contains("3000 lines total; showing 1-2000"), "got footer: {out}");
    }

    #[test]
    fn full_short_file_has_no_footer() {
        let out = render_file("one\ntwo\n", "/x", None, None);
        assert!(!out.contains("lines total"));
        assert!(out.contains(&format!("1:{}→ one", line_hash("one"))));
        assert!(out.contains(&format!("2:{}→ two", line_hash("two"))));
    }

    #[test]
    fn long_lines_are_truncated() {
        let long = "x".repeat(MAX_LINE_CHARS + 50);
        let content = format!("{long}\nshort\n");
        let out = render_file(&content, "/x", None, None);
        assert!(out.contains("(+50 chars truncated)"), "got: {out}");
        assert!(out.contains(&format!("2:{}→ short", line_hash("short"))));
        // The hash is over the full line, not the truncated display.
        assert!(out.contains(&format!("1:{}", line_hash(&long))), "got: {out}");
    }

    #[test]
    fn offset_past_end_is_explicit() {
        let out = render_file("a\nb\n", "/x", Some(99), None);
        assert!(out.contains("past end of file"), "got: {out}");
    }

    // ── String mode ─────────────────────────────────────────────────────────

    #[test]
    fn string_unique_match_plans_one_op() {
        let plan = plan_string_edit("foo bar baz", "bar", "QUX", false).unwrap();
        assert_eq!(plan.replacements, 1);
        assert_eq!(plan.expected, "foo QUX baz");
        assert_eq!(
            plan.ops,
            vec![ReplaceOp {
                char_offset: 4,
                char_delete: 3,
                insert: "QUX".to_string(),
            }]
        );
    }

    #[test]
    fn string_no_match_is_an_error() {
        let err = plan_string_edit("hello", "xyz", "Z", false).unwrap_err();
        assert!(err.contains("not found"), "got: {err}");
    }

    #[test]
    fn string_ambiguous_match_refused_without_replace_all() {
        let err = plan_string_edit("a a a", "a", "b", false).unwrap_err();
        assert!(err.contains("found 3 times"), "got: {err}");
    }

    #[test]
    fn string_replace_all_replaces_every_occurrence() {
        let plan = plan_string_edit("a a a", "a", "b", true).unwrap();
        assert_eq!(plan.replacements, 3);
        assert_eq!(plan.expected, "b b b");
    }

    #[test]
    fn string_empty_old_is_rejected() {
        let err = plan_string_edit("anything", "", "x", false).unwrap_err();
        assert!(err.contains("must not be empty"), "got: {err}");
    }

    #[test]
    fn string_multibyte_uses_char_offsets_not_byte_offsets() {
        let content = "α=1\n改善\ntarget\n";
        let byte_off = content.find("target").unwrap();
        assert!(byte_off > byte_to_char(content, byte_off), "fixture must be multibyte");

        let plan = plan_string_edit(content, "target", "TASK", false).unwrap();
        let op = &plan.ops[0];
        assert_eq!(op.char_offset, byte_to_char(content, byte_off));
        assert!(op.char_offset < byte_off, "must be the smaller char index");
        assert_eq!(op.char_delete, 6); // "target" is 6 chars
        assert_eq!(plan.expected, "α=1\n改善\nTASK\n");
    }

    #[test]
    fn string_multibyte_within_old_string_counts_chars() {
        let plan = plan_string_edit("x 改善 y", "改善", "kaizen", false).unwrap();
        let op = &plan.ops[0];
        assert_eq!(op.char_offset, 2); // "x " is 2 chars
        assert_eq!(op.char_delete, 2); // 改善 is 2 chars, not 6 bytes
        assert_eq!(plan.expected, "x kaizen y");
    }

    // ── Hashline mode ────────────────────────────────────────────────────────

    fn anchor_for(content: &str, line_1indexed: usize) -> String {
        let l = content.lines().nth(line_1indexed - 1).unwrap();
        format!("{}:{}", line_1indexed, line_hash(l))
    }

    #[test]
    fn anchor_single_line_replace() {
        let content = "one\ntwo\nthree\n";
        let plan = plan_anchor_edit(content, &anchor_for(content, 2), "TWO").unwrap();
        assert_eq!(plan.expected, "one\nTWO\nthree\n");
        assert_eq!(plan.replacements, 1);
    }

    #[test]
    fn anchor_range_replace_collapses_lines() {
        let content = "a\nb\nc\nd\n";
        let anchor = format!("{}..{}", anchor_for(content, 2), {
            let l = content.lines().nth(2).unwrap();
            format!("3:{}", line_hash(l))
        });
        let plan = plan_anchor_edit(content, &anchor, "X\nY").unwrap();
        assert_eq!(plan.expected, "a\nX\nY\nd\n");
    }

    #[test]
    fn anchor_empty_new_deletes_the_line() {
        let content = "keep\ndrop\nkeep2\n";
        let plan = plan_anchor_edit(content, &anchor_for(content, 2), "").unwrap();
        assert_eq!(plan.expected, "keep\nkeep2\n");
    }

    #[test]
    fn anchor_last_line_without_trailing_newline() {
        let content = "a\nb\nc"; // no final newline
        let plan = plan_anchor_edit(content, &anchor_for(content, 3), "C").unwrap();
        assert_eq!(plan.expected, "a\nb\nC");
    }

    #[test]
    fn anchor_multibyte_line_replace() {
        let content = "α\n改善\nz\n";
        let plan = plan_anchor_edit(content, &anchor_for(content, 2), "kaizen").unwrap();
        assert_eq!(plan.expected, "α\nkaizen\nz\n");
    }

    #[test]
    fn anchor_stale_hash_fails_loud() {
        let content = "one\ntwo\nthree\n";
        let stale = "2:dead";
        let err = plan_anchor_edit(content, stale, "X").unwrap_err();
        assert!(err.contains("stale"), "got: {err}");
        assert!(err.contains(&line_hash("two")), "should show current hash: {err}");
    }

    #[test]
    fn anchor_crlf_preserves_line_endings() {
        let content = "a\r\nb\r\nc\r\n";
        let plan = plan_anchor_edit(content, &anchor_for(content, 2), "B").unwrap();
        assert_eq!(plan.expected, "a\r\nB\r\nc\r\n");
    }

    #[test]
    fn anchor_crlf_delete_consumes_full_terminator() {
        let content = "a\r\nb\r\nc\r\n";
        let plan = plan_anchor_edit(content, &anchor_for(content, 2), "").unwrap();
        assert_eq!(plan.expected, "a\r\nc\r\n");
    }

    /// A lone `\r` at end of file is part of the last line, as `str::lines`
    /// yields it, so its anchor hashes the `\r`. kaish's `edit` matches this,
    /// and an anchor carries between the two only while both agree.
    #[test]
    fn anchor_lone_cr_at_eof_is_part_of_the_line() {
        let content = "a\r\nb\r";
        assert_ne!(line_hash("b\r"), line_hash("b"));
        let plan = plan_anchor_edit(content, &format!("2:{}", line_hash("b\r")), "B").unwrap();
        assert_eq!(plan.expected, "a\r\nB");
        assert!(plan_anchor_edit(content, &format!("2:{}", line_hash("b")), "B").is_err());
    }

    #[test]
    fn anchor_empty_file_errors_without_panic() {
        let err = plan_anchor_edit("", "1:abcd", "x").unwrap_err();
        assert!(err.contains("past end"), "got: {err}");
    }

    #[test]
    fn anchor_out_of_range_is_an_error() {
        let content = "a\nb\n";
        let err = plan_anchor_edit(content, "9:abcd", "x").unwrap_err();
        assert!(err.contains("past end"), "got: {err}");
    }

    #[test]
    fn anchor_malformed_is_an_error() {
        let content = "a\nb\n";
        assert!(plan_anchor_edit(content, "nope", "x").is_err());
        assert!(plan_anchor_edit(content, "0:abcd", "x").is_err());
        assert!(plan_anchor_edit(content, "2:", "x").is_err());
    }

    #[test]
    fn anchor_reversed_range_is_an_error() {
        let content = "a\nb\nc\n";
        let anchor = format!("{}..{}", anchor_for(content, 3), {
            let l = content.lines().next().unwrap();
            format!("1:{}", line_hash(l))
        });
        let err = plan_anchor_edit(content, &anchor, "x").unwrap_err();
        assert!(err.contains("after end"), "got: {err}");
    }

    // ── read-only mount: clean errors, never corruption ────────────────────

    /// Build a broker over a *real* read-only `LocalBackend` mount (not
    /// `MemoryBackend`) so `write`/`edit` hit the same `VfsError::ReadOnly`
    /// path production's read-only root mount does
    /// (`kernel.mount("/", LocalBackend::read_only("/"))` in
    /// `kaijutsu-server/src/rpc.rs`). Returns the broker plus the real
    /// on-disk file path and the `TempDir` (held so it isn't cleaned up
    /// early).
    async fn broker_with_readonly_file(
        content: &str,
    ) -> (Arc<Broker>, std::path::PathBuf, tempfile::TempDir) {
        use crate::vfs::backends::LocalBackend;
        let tmp = tempfile::tempdir().unwrap();
        let file_path = tmp.path().join("ro.txt");
        std::fs::write(&file_path, content).unwrap();

        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount(tmp.path().to_str().unwrap(), LocalBackend::read_only(tmp.path()))
            .await;
        let cache = Arc::new(FileDocumentCache::new(blocks, vfs.clone(), test_kernel_db()));
        let server = Arc::new(file_server(cache, vfs));
        let broker = Arc::new(Broker::new());
        broker.register(server, InstancePolicy::default()).await.unwrap();

        (broker, file_path, tmp)
    }

    /// Regression: `write` to a read-only mount must fail cleanly AND must
    /// NOT leave the document cache holding the rejected content — a later
    /// `read` on the same path must still see the real (untouched) file, not
    /// a phantom edit that never reached disk.
    ///
    /// Before the `is_writable` gate in `write_file`, `create_or_replace`
    /// landed the new content in the kernel block store unconditionally, and a
    /// failed `flush_one` never rolled it back: `dirty` had no path back to
    /// `false` on failure, and staleness detection is keyed on the VFS
    /// file's `generation`, which a failed write never advances. Live
    /// reproduction before the fix: `write` failed with a clean error, but
    /// the immediately following `read` returned the tampered content while
    /// the on-disk file was still the original bytes.
    ///
    /// The `is_writable` gate and the `invalidate_document` rollback are
    /// deliberately redundant defenses on this path: mutation-verified
    /// (2026-08-10) that disabling the gate alone still passes (the
    /// rollback covers it) and disabling BOTH makes this test fail. Keep
    /// both — the gate refuses before the cache is ever touched; the
    /// rollback covers every *other* way a flush can fail.
    #[tokio::test]
    async fn write_to_readonly_mount_fails_clean_and_does_not_poison_later_reads() {
        let (broker, file_path, _tmp) = broker_with_readonly_file("on-disk-original").await;
        let path = file_path.to_str().unwrap().to_string();
        let ctx = CallContext::test().with_cwd(file_path.parent().unwrap().to_path_buf());

        let w = call_with_ctx(
            &broker,
            "write",
            serde_json::json!({ "path": path, "content": "TAMPERED" }),
            &ctx,
        )
        .await;
        assert!(w.is_error, "write to a read-only mount must fail");
        assert!(
            text_of(&w).to_lowercase().contains("read-only") || text_of(&w).to_lowercase().contains("read only"),
            "refusal must name the read-only mount, got: {}",
            text_of(&w)
        );

        let r = call_with_ctx(&broker, "read", serde_json::json!({ "path": path }), &ctx).await;
        assert!(!r.is_error, "read after a refused write must still succeed: {}", text_of(&r));
        assert!(
            text_of(&r).contains("on-disk-original"),
            "read must return the real file content, not a phantom unflushed edit: {}",
            text_of(&r)
        );
        assert!(
            !text_of(&r).contains("TAMPERED"),
            "read must NOT serve the rejected write's content: {}",
            text_of(&r)
        );

        // The real file on disk was never touched either.
        assert_eq!(
            std::fs::read_to_string(&file_path).unwrap(),
            "on-disk-original",
            "the on-disk file must be byte-identical to before the refused write"
        );
    }

    /// `edit` on a read-only mount must refuse up front, before it ever
    /// touches the document cache — there is no raw-VFS fallback for edit (it
    /// needs the current content to diff against, and the result could never
    /// be written anyway). A subsequent `read` must see the untouched file.
    #[tokio::test]
    async fn edit_to_readonly_mount_fails_clean_and_does_not_poison_later_reads() {
        let (broker, file_path, _tmp) = broker_with_readonly_file("fn main() {}\n").await;
        let path = file_path.to_str().unwrap().to_string();
        let ctx = CallContext::test().with_cwd(file_path.parent().unwrap().to_path_buf());

        let e = call_with_ctx(
            &broker,
            "edit",
            serde_json::json!({
                "path": path,
                "old_string": "fn main()",
                "new_string": "fn tampered()",
            }),
            &ctx,
        )
        .await;
        assert!(e.is_error, "edit on a read-only mount must fail");
        assert!(
            text_of(&e).to_lowercase().contains("read-only") || text_of(&e).to_lowercase().contains("read only"),
            "refusal must name the read-only mount, got: {}",
            text_of(&e)
        );

        let r = call_with_ctx(&broker, "read", serde_json::json!({ "path": path }), &ctx).await;
        assert!(!r.is_error, "read after a refused edit must still succeed: {}", text_of(&r));
        assert!(
            text_of(&r).contains("fn main()"),
            "read must return the real file content, not a phantom edit: {}",
            text_of(&r)
        );
        assert!(
            !text_of(&r).contains("tampered"),
            "read must NOT serve the rejected edit's content: {}",
            text_of(&r)
        );
        assert_eq!(
            std::fs::read_to_string(&file_path).unwrap(),
            "fn main() {}\n",
            "the on-disk file must be byte-identical to before the refused edit"
        );
    }

    /// `write` and `edit` under the read-only host root name the mount that
    /// refused and list the writable mounts, the same text kaish's builtins
    /// carry.
    #[tokio::test]
    async fn write_and_edit_under_the_read_only_root_list_the_writable_mounts() {
        use crate::vfs::backends::LocalBackend;
        let root = tempfile::tempdir().unwrap();
        let app = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("etc")).unwrap();
        std::fs::write(root.path().join("etc/motd"), "hello\n").unwrap();

        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/", LocalBackend::read_only(root.path())).await;
        vfs.mount("/app", LocalBackend::new(app.path())).await;
        vfs.mount("/tmp", MemoryBackend::new()).await;
        let cache = Arc::new(FileDocumentCache::new(blocks, vfs.clone(), test_kernel_db()));
        let server = Arc::new(file_server(cache, vfs));
        let broker = Arc::new(Broker::new());
        broker.register(server, InstancePolicy::default()).await.unwrap();
        let ctx = CallContext::test().with_cwd(std::path::PathBuf::from("/app"));
        let table = "kaijutsu mounts / read-only. Writable mounts are marked rw:\n\
                     \x20 /     ro  host\n\
                     \x20 /app  rw  host\n\
                     \x20 /tmp  rw  memory";

        let w = call_with_ctx(
            &broker,
            "write",
            serde_json::json!({ "path": "/git/server/hooks/post-receive", "content": "#!/bin/sh\n" }),
            &ctx,
        )
        .await;
        assert!(w.is_error);
        assert_eq!(text_of(&w), format!("/git/server/hooks/post-receive: {table}"));

        let e = call_with_ctx(
            &broker,
            "edit",
            serde_json::json!({ "path": "/etc/motd", "old_string": "hello", "new_string": "bye" }),
            &ctx,
        )
        .await;
        assert!(e.is_error);
        assert_eq!(text_of(&e), format!("/etc/motd: {table}"));

        let ok = call_with_ctx(
            &broker,
            "write",
            serde_json::json!({ "path": "/app/hooks.txt", "content": "ok\n" }),
            &ctx,
        )
        .await;
        assert!(!ok.is_error, "a write to a writable mount still succeeds: {}", text_of(&ok));
        assert_eq!(std::fs::read_to_string(app.path().join("hooks.txt")).unwrap(), "ok\n");
    }

    const TEST_PNG: &[u8] = b"\x89PNG\r\n\x1a\nview-image-test";

    /// A server wired to one context's document, with the image on a mounted
    /// backend. Returns the broker, the call context, and the block store.
    async fn broker_with_image(
        path: &str,
        bytes: &[u8],
    ) -> (Arc<Broker>, CallContext, crate::block_store::SharedBlockStore) {
        let blocks = shared_block_store(PrincipalId::system());
        let ctx = default_ctx();
        blocks.create_document(ctx.inv.context_id.unwrap(), DocKind::File, None).unwrap();
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        vfs.write_all(std::path::Path::new(path), bytes).await.unwrap();
        let cache = Arc::new(FileDocumentCache::new(blocks.clone(), vfs.clone(), test_kernel_db()));
        let cas_dir = tempfile::tempdir().unwrap().keep();
        let server = Arc::new(FileToolsServer::new(
            cache, vfs, None, test_kernel_db(),
            super::super::block::ImageStore {
                documents: blocks.clone(),
                cas: Arc::new(FileStore::at_path(cas_dir)),
                turns: Default::default(),
            },
        ));
        let broker = Arc::new(Broker::new());
        broker.register(server, InstancePolicy::default()).await.unwrap();
        (broker, ctx, blocks)
    }

    #[tokio::test]
    async fn view_image_appends_an_image_asset_block_to_the_calling_context() {
        let (broker, ctx, blocks) = broker_with_image("/tmp/pixel.png", TEST_PNG).await;
        let result = call_with_ctx(&broker, "view_image", serde_json::json!({ "path": "pixel.png" }), &ctx).await;
        assert!(!result.is_error, "{}", text_of(&result));
        let snaps = blocks.block_snapshots(ctx.inv.context_id.unwrap()).unwrap();
        let image = snaps.iter().find(|b| b.role == Role::Asset).expect("an Asset block");
        assert_eq!(image.content_type, ContentType::Media);
        assert_eq!(image.content, kaijutsu_cas::ContentHash::from_data(TEST_PNG).to_string());
    }

    #[tokio::test]
    async fn view_image_refuses_bytes_that_are_not_the_named_image_type() {
        let (broker, ctx, blocks) = broker_with_image("/tmp/fake.png", b"plain text pretending").await;
        let result = call_with_ctx(&broker, "view_image", serde_json::json!({ "path": "fake.png" }), &ctx).await;
        assert!(result.is_error, "{}", text_of(&result));
        assert!(blocks.block_snapshots(ctx.inv.context_id.unwrap()).unwrap().iter().all(|b| b.role != Role::Asset));
    }

    #[tokio::test]
    async fn view_image_refuses_a_file_that_is_not_a_raster_image() {
        let (broker, ctx, _blocks) = broker_with_image("/tmp/a.svg", b"<svg xmlns='x'/>").await;
        let result = call_with_ctx(&broker, "view_image", serde_json::json!({ "path": "a.svg" }), &ctx).await;
        assert!(result.is_error);
        assert!(text_of(&result).contains("png, jpg, webp, or gif"), "{}", text_of(&result));
    }

    #[tokio::test]
    async fn view_image_refuses_an_image_over_the_size_limit() {
        let mut big = TEST_PNG.to_vec();
        big.resize(super::super::block::MAX_ATTACHED_IMAGE_BYTES + 1, 0);
        let (broker, ctx, blocks) = broker_with_image("/tmp/big.png", &big).await;
        let result = call_with_ctx(&broker, "view_image", serde_json::json!({ "path": "big.png" }), &ctx).await;
        assert!(result.is_error);
        assert!(text_of(&result).contains("limit"), "{}", text_of(&result));
        assert!(blocks.block_snapshots(ctx.inv.context_id.unwrap()).unwrap().iter().all(|b| b.role != Role::Asset));
    }

    #[tokio::test]
    async fn view_image_reports_a_missing_file() {
        let (broker, ctx, _blocks) = broker_with_image("/tmp/pixel.png", TEST_PNG).await;
        let result = call_with_ctx(&broker, "view_image", serde_json::json!({ "path": "nope.png" }), &ctx).await;
        assert!(result.is_error);
    }

    // ── Empty and new file support for `edit` ────────────────────────────────

    #[test]
    fn string_empty_old_populates_empty_content() {
        let plan = plan_string_edit("", "", "hello\n", false).unwrap();
        assert_eq!(plan.replacements, 1);
        assert_eq!(plan.expected, "hello\n");
        assert_eq!(
            plan.ops,
            vec![ReplaceOp {
                char_offset: 0,
                char_delete: 0,
                insert: "hello\n".to_string(),
            }]
        );
        assert!(plan_string_edit("", "", "", false).is_err());
    }

    #[tokio::test]
    async fn edit_populates_existing_empty_file_with_empty_old_string() {
        let path = "/tmp/empty.txt";
        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        vfs.write_all(std::path::Path::new(path), b"").await.unwrap();
        let cache = Arc::new(FileDocumentCache::new(blocks, vfs.clone(), test_kernel_db()));
        let server = Arc::new(file_server(cache.clone(), vfs.clone()));
        let broker = Arc::new(Broker::new());
        broker.register(server, InstancePolicy::default()).await.unwrap();

        let performer = PrincipalId::new();
        let ctx = default_ctx().with_actor(performer, None);

        let res = call_with_ctx(
            &broker,
            "edit",
            serde_json::json!({
                "path": path,
                "old_string": "",
                "new_string": "line1\nline2\n",
            }),
            &ctx,
        )
        .await;
        assert!(!res.is_error, "edit on empty file failed: {}", text_of(&res));
        let out = text_of(&res);
        assert!(out.contains(&format!("1:{}→ line1", line_hash("line1"))), "got: {out}");
        assert!(out.contains(&format!("2:{}→ line2", line_hash("line2"))), "got: {out}");

        assert_eq!(vfs.read_all(std::path::Path::new(path)).await.unwrap(), b"line1\nline2\n");
        assert_eq!(cache.try_read_content(path).await.unwrap(), "line1\nline2\n");
        assert_eq!(
            cache
                .block_store()
                .get(crate::file_tools::cache::file_context_id(path))
                .expect("file document")
                .doc
                .principal_id(),
            performer,
        );

        let anchor = window_anchor(&out, "line2");
        let res2 = call_with_ctx(
            &broker,
            "edit",
            serde_json::json!({ "path": path, "anchor": anchor, "new_string": "LINE2" }),
            &ctx,
        )
        .await;
        assert!(!res2.is_error, "follow-up anchor edit failed: {}", text_of(&res2));
        assert_eq!(vfs.read_all(std::path::Path::new(path)).await.unwrap(), b"line1\nLINE2\n");
    }

    /// The `read` tool serves disk without minting a document, and emits one
    /// event that hashes the lines served and carries the call's identity.
    #[tokio::test(flavor = "current_thread")]
    async fn read_creates_no_document_and_emits_one_event_for_the_served_window() {
        let path = "/tmp/read-event.txt";
        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        vfs.write_all(std::path::Path::new(path), b"l1\nl2\nl3\nl4\n").await.unwrap();
        let cache = Arc::new(FileDocumentCache::new(blocks, vfs.clone(), test_kernel_db()));
        let server = Arc::new(file_server(cache.clone(), vfs.clone()));
        let broker = Arc::new(Broker::new());
        broker.register(server, InstancePolicy::default()).await.unwrap();
        let performer = PrincipalId::new();
        let ctx = default_ctx().with_actor(performer, None);
        let (captured, _guard) = crate::file_read_event::capture::install();

        let res = call_with_ctx(&broker, "read", serde_json::json!({ "path": path, "offset": 2, "limit": 2 }), &ctx).await;

        assert!(!res.is_error, "{}", text_of(&res));
        assert!(
            cache.block_store().get(crate::file_tools::cache::file_context_id(path)).is_none(),
            "a read must not create the file's document"
        );
        let events = captured.events();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["route"], "file tool");
        assert_eq!(events[0]["path"], path);
        assert_eq!(events[0]["range"], "lines 2-3");
        assert_eq!(events[0]["size"], "5");
        assert_eq!(events[0]["content_hash"], kaijutsu_cas::ContentHash::from_data(b"l2\nl3").to_string());
        assert_eq!(events[0]["performer"], performer.to_hex());
        assert_eq!(events[0]["requester"], ctx.inv.principal_id.to_hex());
    }

    #[tokio::test]
    async fn edit_creates_new_file_with_empty_old_string() {
        let path = "/tmp/brand-new.txt";
        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        let cache = Arc::new(FileDocumentCache::new(blocks, vfs.clone(), test_kernel_db()));
        let server = Arc::new(file_server(cache.clone(), vfs.clone()));
        let broker = Arc::new(Broker::new());
        broker.register(server, InstancePolicy::default()).await.unwrap();

        let performer = PrincipalId::new();
        let ctx = default_ctx().with_actor(performer, None);

        let res = call_with_ctx(
            &broker,
            "edit",
            serde_json::json!({
                "path": path,
                "old_string": "",
                "new_string": "alpha\nbeta\n",
            }),
            &ctx,
        )
        .await;
        assert!(!res.is_error, "edit creating new file failed: {}", text_of(&res));
        let out = text_of(&res);
        assert!(out.starts_with("Created /tmp/brand-new.txt (11 bytes)"), "got: {out}");
        assert!(out.contains(&format!("1:{}→ alpha", line_hash("alpha"))), "got: {out}");
        assert!(out.contains(&format!("2:{}→ beta", line_hash("beta"))), "got: {out}");

        assert_eq!(vfs.read_all(std::path::Path::new(path)).await.unwrap(), b"alpha\nbeta\n");
        assert_eq!(cache.try_read_content(path).await.unwrap(), "alpha\nbeta\n");
        assert_eq!(
            cache
                .block_store()
                .get(crate::file_tools::cache::file_context_id(path))
                .expect("file document")
                .doc
                .principal_id(),
            performer,
        );

        let anchor = window_anchor(&out, "beta");
        let res2 = call_with_ctx(
            &broker,
            "edit",
            serde_json::json!({ "path": path, "anchor": anchor, "new_string": "BETA" }),
            &ctx,
        )
        .await;
        assert!(!res2.is_error, "follow-up anchor edit failed: {}", text_of(&res2));
        assert_eq!(vfs.read_all(std::path::Path::new(path)).await.unwrap(), b"alpha\nBETA\n");
    }

    #[tokio::test]
    async fn edit_non_empty_file_still_rejects_empty_old_string() {
        let path = "/tmp/nonempty.txt";
        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        vfs.write_all(std::path::Path::new(path), b"original\n").await.unwrap();
        let cache = Arc::new(FileDocumentCache::new(blocks, vfs.clone(), test_kernel_db()));
        let server = Arc::new(file_server(cache.clone(), vfs.clone()));
        let broker = Arc::new(Broker::new());
        broker.register(server, InstancePolicy::default()).await.unwrap();

        let res = call(
            &broker,
            "edit",
            serde_json::json!({
                "path": path,
                "old_string": "",
                "new_string": "overwrite\n",
            }),
        )
        .await;
        assert!(res.is_error, "non-empty file must reject empty old_string");
        assert!(text_of(&res).contains("must not be empty"), "got: {}", text_of(&res));
        assert_eq!(vfs.read_all(std::path::Path::new(path)).await.unwrap(), b"original\n");
        assert_eq!(cache.try_read_content(path).await.unwrap(), "original\n");
    }

    #[tokio::test]
    async fn edit_missing_file_still_rejects_non_empty_old_string_and_anchor() {
        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        let cache = Arc::new(FileDocumentCache::new(blocks, vfs.clone(), test_kernel_db()));
        let server = Arc::new(file_server(cache, vfs.clone()));
        let broker = Arc::new(Broker::new());
        broker.register(server, InstancePolicy::default()).await.unwrap();

        let r1 = call(
            &broker,
            "edit",
            serde_json::json!({
                "path": "/tmp/missing-str.txt",
                "old_string": "x",
                "new_string": "y",
            }),
        )
        .await;
        assert!(r1.is_error);
        assert_eq!(text_of(&r1), "/tmp/missing-str.txt: not found or not a text file");
        assert!(!vfs.exists(std::path::Path::new("/tmp/missing-str.txt")).await);

        let r2 = call(
            &broker,
            "edit",
            serde_json::json!({
                "path": "/tmp/missing-anc.txt",
                "anchor": "1:abcd",
                "new_string": "y",
            }),
        )
        .await;
        assert!(r2.is_error);
        assert_eq!(text_of(&r2), "/tmp/missing-anc.txt: not found or not a text file");
        assert!(!vfs.exists(std::path::Path::new("/tmp/missing-anc.txt")).await);

        let r3 = call(
            &broker,
            "edit",
            serde_json::json!({
                "path": "/tmp/missing-empty.txt",
                "old_string": "",
                "new_string": "",
            }),
        )
        .await;
        assert!(r3.is_error);
        assert!(text_of(&r3).contains("identical"), "got: {}", text_of(&r3));
        assert!(!vfs.exists(std::path::Path::new("/tmp/missing-empty.txt")).await);
    }

    #[tokio::test]
    async fn edit_does_not_clobber_existing_binary_file_with_empty_old_string() {
        let path = "/tmp/blob.bin";
        let raw = b"\x89PNG\r\n\x1a\n\xff\xfe";
        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount("/tmp", MemoryBackend::new()).await;
        vfs.write_all(std::path::Path::new(path), raw).await.unwrap();
        let cache = Arc::new(FileDocumentCache::new(blocks, vfs.clone(), test_kernel_db()));
        let server = Arc::new(file_server(cache, vfs.clone()));
        let broker = Arc::new(Broker::new());
        broker.register(server, InstancePolicy::default()).await.unwrap();

        let res = call(
            &broker,
            "edit",
            serde_json::json!({
                "path": path,
                "old_string": "",
                "new_string": "clobbered",
            }),
        )
        .await;
        assert!(res.is_error, "binary file must not be overwritten");
        assert_eq!(text_of(&res), "/tmp/blob.bin: not found or not a text file");
        assert_eq!(vfs.read_all(std::path::Path::new(path)).await.unwrap(), raw);
    }

    #[tokio::test]
    async fn edit_create_new_file_on_readonly_mount_refuses_cleanly() {
        use crate::vfs::backends::LocalBackend;
        let tmp = tempfile::tempdir().unwrap();
        let new_file = tmp.path().join("does-not-exist.txt");
        let path = new_file.to_str().unwrap().to_string();

        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        vfs.mount(tmp.path().to_str().unwrap(), LocalBackend::read_only(tmp.path()))
            .await;
        let cache = Arc::new(FileDocumentCache::new(blocks, vfs.clone(), test_kernel_db()));
        let server = Arc::new(file_server(cache.clone(), vfs));
        let broker = Arc::new(Broker::new());
        broker.register(server, InstancePolicy::default()).await.unwrap();

        let ctx = CallContext::test().with_cwd(tmp.path().to_path_buf());
        let res = call_with_ctx(
            &broker,
            "edit",
            serde_json::json!({
                "path": path,
                "old_string": "",
                "new_string": "tampered",
            }),
            &ctx,
        )
        .await;
        assert!(res.is_error, "read-only mount must refuse creating a new file");
        assert!(
            text_of(&res).to_lowercase().contains("read-only")
                || text_of(&res).to_lowercase().contains("read only"),
            "got: {}",
            text_of(&res)
        );
        assert!(!new_file.exists(), "must not create file on read-only mount");
        assert!(matches!(
            cache.try_read_content(&path).await,
            Err(CacheReadError::NotCached)
        ));
    }

    #[tokio::test]
    async fn a_failed_new_file_edit_flush_rolls_back_and_leaves_no_swap_marker() {
        let path = "/tmp/flushfail-new.txt";
        let blocks = shared_block_store(PrincipalId::system());
        let vfs = Arc::new(MountTable::new());
        let (backend, faults) = crate::vfs::backends::faulty::FaultyBackend::new();
        vfs.mount("/tmp", backend).await;
        let db = test_kernel_db();
        let cache = Arc::new(FileDocumentCache::new(blocks, vfs.clone(), db.clone()));
        let server = Arc::new(file_server(cache.clone(), vfs));
        let broker = Arc::new(Broker::new());
        broker.register(server, InstancePolicy::default()).await.unwrap();

        faults.fail_writes(true);
        let res = call(
            &broker,
            "edit",
            serde_json::json!({
                "path": path,
                "old_string": "",
                "new_string": "never landed\n",
            }),
        )
        .await;

        assert!(res.is_error, "failed flush must fail: {}", text_of(&res));
        assert!(
            db.lock().list_dirty_file_buffers().unwrap().is_empty(),
            "rolled-back new-file edit must not leave a swap marker"
        );
        faults.fail_writes(false);
        assert!(
            !cache.try_read_content(path).await.unwrap().contains("never landed"),
            "later read must not serve text that never reached disk"
        );
    }
}
