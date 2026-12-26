//! Confined `kaish-kernel` backend and execution runner for `kaijutsu-kaishd`.
//!
//! - Implements `KernelBackend` directly over `Workspace`'s Linux `openat2` dirfd
//!   (never `kaish_vfs::LocalFs`), enforcing `BENEATH | NO_SYMLINKS | NO_XDEV`.
//! - Replaces writable `/v/blobs` and `/v/jobs` with `ReadOnlyEmptyFs`.
//! - Pins `HOME` to the workspace root and overrides `cd` with `ConfinedCdBuiltin`
//!   so `cd /`, `cd /v`, `cd /dev`, and `cd ..` out of root fail closed.
//! - Registers `kaish-tools-git` (`GitConfig::read_only()`) unless `--deny-git`.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use kaish_kernel::ast::Value;
use kaish_kernel::interpreter::ExecResult;
use kaish_kernel::tools::{ExecContext, Tool, ToolArgs, ToolCtx, ToolSchema};
use kaish_kernel::vfs::{DirEntry, DirEntryKind, Filesystem, MountInfo};
use kaish_kernel::{
    BackendError, BackendResult, Kernel as KaishKernel, KernelBackend, KernelConfig,
    OutputLimitConfig, PatchOp, ReadRange, ToolInfo, ToolResult, WriteMode,
};
use kaijutsu_types::kaishd::{
    DEFAULT_OUTPUT_LIMIT_BYTES, MAX_OUTCOME_PAYLOAD_BYTES, Profile, Reject, RejectReason,
    RunKaishReply, RunKaishRequest, RunOutcome, Termination, normalize_rel_cwd,
};
use tokio_util::sync::CancellationToken;

use crate::workspace::Workspace;

/// Read-only empty `Filesystem` mounted over `/v/blobs` and `/v/jobs` so a
/// read-only kaishd session cannot mutate virtual scratch mounts.
struct ReadOnlyEmptyFs;

#[async_trait]
impl Filesystem for ReadOnlyEmptyFs {
    async fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{}: not available in kaishd", path.display()),
        ))
    }

    async fn list(&self, _path: &Path) -> io::Result<Vec<DirEntry>> {
        Ok(Vec::new())
    }

    async fn stat(&self, path: &Path) -> io::Result<DirEntry> {
        if path == Path::new("") || path == Path::new("/") {
            let mut entry = DirEntry::directory("/");
            entry.permissions = Some(0o555);
            Ok(entry)
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{}: not found", path.display()),
            ))
        }
    }

    async fn exists(&self, path: &Path) -> bool {
        path == Path::new("") || path == Path::new("/")
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn write(&self, path: &Path, _data: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("write {}: read-only workspace provider (no writes)", path.display()),
        ))
    }

    async fn mkdir(&self, path: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("mkdir {}: read-only workspace provider (no writes)", path.display()),
        ))
    }

    async fn remove(&self, path: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("remove {}: read-only workspace provider (no writes)", path.display()),
        ))
    }

    async fn rename(&self, from: &Path, _to: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("rename {}: read-only workspace provider (no writes)", from.display()),
        ))
    }
}

/// `KernelBackend` backed directly by `Workspace`'s Linux `openat2` dirfd.
pub(crate) struct ConfinedWorkspaceBackend {
    workspace: Arc<Workspace>,
    read_only: bool,
}

impl ConfinedWorkspaceBackend {
    pub(crate) fn new(workspace: Arc<Workspace>, read_only: bool) -> Self {
        Self {
            workspace,
            read_only,
        }
    }

    fn map_io_err(path: &Path, err: io::Error) -> BackendError {
        match err.kind() {
            io::ErrorKind::NotFound => BackendError::NotFound(path.display().to_string()),
            io::ErrorKind::PermissionDenied => {
                BackendError::PermissionDenied(format!("{}: {err}", path.display()))
            }
            io::ErrorKind::IsADirectory => {
                BackendError::IsDirectory(path.display().to_string())
            }
            io::ErrorKind::NotADirectory => {
                BackendError::NotDirectory(path.display().to_string())
            }
            _ => BackendError::Io(format!("{}: {err}", path.display())),
        }
    }

    fn deny_write(&self, op: &str, path: &Path) -> BackendError {
        BackendError::PermissionDenied(format!(
            "{op} {}: read-only workspace provider (no writes)",
            path.display()
        ))
    }
}

#[async_trait]
impl KernelBackend for ConfinedWorkspaceBackend {
    async fn read(&self, path: &Path, range: Option<ReadRange>) -> BackendResult<Vec<u8>> {
        let rel = self
            .workspace
            .resolve_to_rel(path)
            .map_err(BackendError::PermissionDenied)?;
        let bytes = self
            .workspace
            .read_bytes(&rel, crate::workspace::MAX_READ_BYTES)
            .map_err(|e| Self::map_io_err(path, e))?;
        Ok(match range {
            None => bytes,
            Some(r) => {
                let start = (r.offset.unwrap_or(0) as usize).min(bytes.len());
                let end = match r.limit {
                    Some(len) => start.saturating_add(len as usize).min(bytes.len()),
                    None => bytes.len(),
                };
                bytes[start..end].to_vec()
            }
        })
    }

    async fn write(&self, path: &Path, _content: &[u8], _mode: WriteMode) -> BackendResult<()> {
        Err(self.deny_write("write", path))
    }

    async fn append(&self, path: &Path, _content: &[u8]) -> BackendResult<()> {
        Err(self.deny_write("append", path))
    }

    async fn patch(&self, path: &Path, _ops: &[PatchOp]) -> BackendResult<()> {
        Err(self.deny_write("patch", path))
    }

    async fn list(&self, path: &Path) -> BackendResult<Vec<DirEntry>> {
        let rel = self
            .workspace
            .resolve_to_rel(path)
            .map_err(BackendError::PermissionDenied)?;
        self.workspace
            .list_rel(&rel)
            .map_err(|e| Self::map_io_err(path, e))
    }

    async fn stat(&self, path: &Path) -> BackendResult<DirEntry> {
        let rel = self
            .workspace
            .resolve_to_rel(path)
            .map_err(BackendError::PermissionDenied)?;
        self.workspace
            .stat_rel(&rel)
            .map_err(|e| Self::map_io_err(path, e))
    }

    async fn lstat(&self, path: &Path) -> BackendResult<DirEntry> {
        self.stat(path).await
    }

    async fn mkdir(&self, path: &Path) -> BackendResult<()> {
        Err(self.deny_write("mkdir", path))
    }

    async fn set_mtime(&self, path: &Path, _mtime: SystemTime) -> BackendResult<()> {
        Err(self.deny_write("set_mtime", path))
    }

    async fn remove(&self, path: &Path, _recursive: bool) -> BackendResult<()> {
        Err(self.deny_write("remove", path))
    }

    async fn exists(&self, path: &Path) -> bool {
        self.stat(path).await.is_ok()
    }

    async fn rename(&self, from: &Path, _to: &Path) -> BackendResult<()> {
        Err(self.deny_write("rename", from))
    }

    async fn read_link(&self, path: &Path) -> BackendResult<PathBuf> {
        Err(BackendError::PermissionDenied(format!(
            "readlink {}: symlinks are refused by workspace confinement",
            path.display()
        )))
    }

    async fn symlink(&self, _target: &Path, link: &Path) -> BackendResult<()> {
        Err(self.deny_write("symlink", link))
    }

    async fn call_tool(
        &self,
        name: &str,
        _args: ToolArgs,
        _ctx: &mut dyn ToolCtx,
    ) -> BackendResult<ToolResult> {
        Err(BackendError::ToolNotFound(name.to_string()))
    }

    async fn list_tools(&self) -> BackendResult<Vec<ToolInfo>> {
        Ok(Vec::new())
    }

    async fn get_tool(&self, _name: &str) -> BackendResult<Option<ToolInfo>> {
        Ok(None)
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn backend_type(&self) -> &str {
        "kaishd-confined"
    }

    fn mounts(&self) -> Vec<MountInfo> {
        vec![MountInfo {
            path: self.workspace.root_path().to_path_buf(),
            read_only: self.read_only,
            resident_bytes: None,
        }]
    }

    fn walk_boundaries(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    fn resolve_real_path(&self, path: &Path) -> Option<PathBuf> {
        // Used by `kaish-tools-git` to find the ceilinged repository root.
        let rel = self.workspace.resolve_to_rel(path).ok()?;
        self.workspace.rel_to_abs(&rel).ok()
    }
}

/// Confined `cd` override: rejects `cd /`, `cd /v`, `cd /dev`, `cd ..` past root,
/// symlinks, and non-directories by validating directly against `Workspace`.
struct ConfinedCdBuiltin {
    workspace: Arc<Workspace>,
}

#[async_trait]
impl Tool for ConfinedCdBuiltin {
    fn name(&self) -> &str {
        "cd"
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema::new("cd", "Change working directory within the confined workspace.")
    }

    async fn execute(&self, args: ToolArgs, ctx: &mut dyn ToolCtx) -> ExecResult {
        let Some(exec_ctx) = ctx.as_any_mut().downcast_mut::<ExecContext>() else {
            return ExecResult::failure(1, "internal error: confined cd requires ExecContext");
        };
        let target_arg = args.positional.first().and_then(|v| match v {
            Value::String(s) => Some(s.as_str()),
            _ => None,
        });
        let raw_target = match target_arg {
            None | Some("") | Some("~") => self.workspace.root_path().to_path_buf(),
            Some("-") => {
                if let Some(Value::String(old)) = exec_ctx.scope.get("OLDPWD") {
                    PathBuf::from(old)
                } else {
                    return ExecResult::failure(1, "cd: OLDPWD not set");
                }
            }
            Some(s) => {
                let p = Path::new(s);
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    exec_ctx.cwd.join(p)
                }
            }
        };

        let rel = match self.workspace.resolve_to_rel(&raw_target) {
            Ok(rel) => rel,
            Err(reason) => return ExecResult::failure(1, format!("cd: {reason}")),
        };
        match self.workspace.stat_rel(&rel) {
            Ok(entry) if entry.kind == DirEntryKind::Directory => {
                let abs = match self.workspace.rel_to_abs(&rel) {
                    Ok(a) => a,
                    Err(e) => return ExecResult::failure(1, format!("cd: {e}")),
                };
                let old = exec_ctx.cwd.display().to_string();
                exec_ctx.scope.set("OLDPWD", Value::String(old));
                exec_ctx.set_cwd(abs);
                ExecResult::success("")
            }
            Ok(_) => ExecResult::failure(1, format!("cd: '{}': not a directory", raw_target.display())),
            Err(e) => ExecResult::failure(1, format!("cd: '{}': {e}", raw_target.display())),
        }
    }
}

/// Refuses write/control builtins (and `--deny-git`) with a clear error message.
struct DeniedBuiltin {
    name: &'static str,
    reason: &'static str,
}

#[async_trait]
impl Tool for DeniedBuiltin {
    fn name(&self) -> &str {
        self.name
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema::new(self.name, self.reason)
    }

    async fn execute(&self, _args: ToolArgs, _ctx: &mut dyn ToolCtx) -> ExecResult {
        ExecResult::failure(1, format!("{}: {}", self.name, self.reason))
    }
}

/// Execute one `RunKaishRequest` against the confined workspace.
///
/// Designed to run inside a dedicated 16 MiB worker thread with its own
/// `current_thread` Tokio runtime so heavy inspection never starves RPC keepalives.
pub(crate) async fn execute_kaish(
    workspace: Arc<Workspace>,
    profile: Profile,
    req: RunKaishRequest,
    cancel: CancellationToken,
) -> RunKaishReply {
    let start = Instant::now();

    // 1. Validate request bounds and policy before launching kaish.
    if req.background {
        return RunKaishReply::Rejected(Reject {
            reason: RejectReason::PolicyDenied,
            message: "background execution is not supported in Wave 2".into(),
        });
    }
    if profile == Profile::ReadOnly && !req.read_only {
        // A ReadOnly provider still runs read-only inspection when a context's `shell`
        // tool targets it; mutations fail closed at ConfinedWorkspaceBackend.
    }

    let initial_rel = match normalize_rel_cwd(&req.cwd) {
        Ok(r) => r,
        Err(msg) => {
            return RunKaishReply::Rejected(Reject {
                reason: RejectReason::InvalidCwd,
                message: msg,
            });
        }
    };
    match workspace.stat_rel(&initial_rel) {
        Ok(entry) if entry.kind == DirEntryKind::Directory => {}
        Ok(_) => {
            return RunKaishReply::Rejected(Reject {
                reason: RejectReason::InvalidCwd,
                message: format!("cwd '{}' is not a directory", initial_rel),
            });
        }
        Err(e) => {
            return RunKaishReply::Rejected(Reject {
                reason: RejectReason::InvalidCwd,
                message: format!("cwd '{}' unavailable: {e}", initial_rel),
            });
        }
    }
    let initial_abs = match workspace.rel_to_abs(&initial_rel) {
        Ok(p) => p,
        Err(msg) => {
            return RunKaishReply::Rejected(Reject {
                reason: RejectReason::InvalidCwd,
                message: msg,
            });
        }
    };

    // Pre-parse to catch syntax errors cleanly as Rejected(InvalidProgram).
    if let Err(errors) = kaish_kernel::plan_program(&req.program) {
        let msg = errors
            .iter()
            .map(|e| e.format(&req.program))
            .collect::<Vec<_>>()
            .join("; ");
        return RunKaishReply::Rejected(Reject {
            reason: RejectReason::InvalidProgram,
            message: format!("kaish syntax error: {msg}"),
        });
    }

    // 2. Build confined kaish-kernel (no external commands for ReadOnly profile).
    let output_cap = if req.output_limit_bytes == 0 {
        DEFAULT_OUTPUT_LIMIT_BYTES
    } else {
        req.output_limit_bytes.min(MAX_OUTCOME_PAYLOAD_BYTES as u32)
    } as usize;

    let mut limit_cfg = OutputLimitConfig::agent();
    limit_cfg.set_limit(Some(output_cap));

    let mut config = KernelConfig::named("kaishd")
        .with_allow_in_place_exec(false)
        .with_cwd(initial_abs.clone())
        .with_output_limit(limit_cfg);
    let timeout_dur = if req.timeout_ms == 0 {
        Duration::from_secs(60)
    } else {
        Duration::from_millis(req.timeout_ms.min(3_600_000))
    };
    config = config.with_request_timeout(timeout_dur);

    let backend = Arc::new(ConfinedWorkspaceBackend::new(
        Arc::clone(&workspace),
        true, // Wave 2 is strictly Profile::ReadOnly
    ));
    let ws_for_cd = Arc::clone(&workspace);
    let deny_git = workspace.deny_git;

    let kernel = match KaishKernel::with_backend(
        backend,
        config,
        |vfs| {
            // Replace writable /v/blobs and /v/jobs with read-only empty filesystems.
            vfs.mount_arc("/v/blobs", Arc::new(ReadOnlyEmptyFs));
            vfs.mount_arc("/v/jobs", Arc::new(ReadOnlyEmptyFs));
        },
        |tools| {
            tools.register(ConfinedCdBuiltin {
                workspace: ws_for_cd,
            });
            for name in ["vi", "edit", "curl", "kill", "bg", "fg", "jobs"] {
                tools.register(DeniedBuiltin {
                    name,
                    reason: "unavailable on a read-only workspace provider (no system commands or writes)",
                });
            }
            if deny_git {
                tools.register(DeniedBuiltin {
                    name: "git",
                    reason: "disabled by provider policy (--deny-git)",
                });
            } else {
                tools.register(
                    kaish_tools_git::tool(kaish_tools_git::GitConfig::read_only())
                        .expect("GitConfig::read_only() is always valid"),
                );
            }
        },
    ) {
        Ok(k) => k,
        Err(e) => {
            return RunKaishReply::Rejected(Reject {
                reason: RejectReason::PolicyDenied,
                message: format!("failed to initialize confined kaish runtime: {e}"),
            });
        }
    };

    // Pin HOME to workspace root so bare `cd` never targets `/`.
    kernel
        .set_var(
            "HOME",
            Value::String(workspace.root_path().display().to_string()),
        )
        .await;
    for ev in &req.env {
        // Never allow env overrides of HOME to escape workspace root.
        if ev.name == "HOME" {
            continue;
        }
        kernel
            .set_var(&ev.name, Value::String(ev.value.clone()))
            .await;
    }

    let exec_opts = kaish_kernel::ExecuteOptions {
        stdin: req.stdin,
        timeout: Some(timeout_dur),
        ..Default::default()
    };

    // 3. Run with timeout + explicit cancellation.
    let exec_fut = kernel.execute_with_options(&req.program, exec_opts);
    let outcome_res = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return RunKaishReply::Completed(RunOutcome {
                exit_code: 130,
                termination: Termination::Canceled,
                stdout: Vec::new(),
                stderr: b"canceled by caller\n".to_vec(),
                data_json: None,
                content_type: None,
                cwd: initial_rel,
                truncated: false,
                duration_us: start.elapsed().as_micros() as u64,
                source_head: workspace.head_oid(),
            });
        }
        res = tokio::time::timeout(timeout_dur + Duration::from_millis(250), exec_fut) => res,
    };

    let final_cwd = {
        let abs = kernel.cwd().await;
        workspace
            .resolve_to_rel(&abs)
            .unwrap_or_else(|_| initial_rel.clone())
    };

    match outcome_res {
        Err(_) => RunKaishReply::Completed(RunOutcome {
            exit_code: 124,
            termination: Termination::TimedOut,
            stdout: Vec::new(),
            stderr: format!("command timed out after {} ms\n", timeout_dur.as_millis()).into_bytes(),
            data_json: None,
            content_type: None,
            cwd: initial_rel,
            truncated: false,
            duration_us: start.elapsed().as_micros() as u64,
            source_head: workspace.head_oid(),
        }),
        Ok(Err(kernel_err)) => {
            let msg = kernel_err.to_string();
            if msg.contains("timed out") || msg.contains("timeout") {
                RunKaishReply::Completed(RunOutcome {
                    exit_code: 124,
                    termination: Termination::TimedOut,
                    stdout: Vec::new(),
                    stderr: msg.into_bytes(),
                    data_json: None,
                    content_type: None,
                    cwd: initial_rel,
                    truncated: false,
                    duration_us: start.elapsed().as_micros() as u64,
                    source_head: workspace.head_oid(),
                })
            } else {
                RunKaishReply::Rejected(Reject {
                    reason: RejectReason::InvalidProgram,
                    message: msg,
                })
            }
        }
        Ok(Ok(exec_res)) => {
            // Preserve the real exit code on output spill (`original_code.unwrap_or(code)`).
            let exit_code = exec_res.original_code.unwrap_or(exec_res.code) as i32;
            let termination = if exit_code == 124 && exec_res.err.contains("timed out") {
                Termination::TimedOut
            } else {
                Termination::Normal
            };
            let mut stdout = exec_res.text_out().into_owned().into_bytes();
            let mut stderr = exec_res.err.into_bytes();
            let mut truncated = exec_res.did_spill;

            // Enforce hard wire payload cap across stdout + stderr + data_json.
            let max_stream = output_cap.min(MAX_OUTCOME_PAYLOAD_BYTES / 2);
            if stdout.len() > max_stream {
                stdout.truncate(max_stream);
                truncated = true;
            }
            if stderr.len() > max_stream {
                stderr.truncate(max_stream);
                truncated = true;
            }
            // Clear structured data when output was truncated/spilled so partial output
            // does not carry an unbounded JSON payload alongside it.
            let data_json = if truncated {
                None
            } else {
                exec_res
                    .data
                    .and_then(|v| serde_json::to_string(&v).ok())
                    .filter(|s| s.len() <= max_stream)
            };

            RunKaishReply::Completed(RunOutcome {
                exit_code,
                termination,
                stdout,
                stderr,
                data_json,
                content_type: exec_res.content_type,
                cwd: final_cwd,
                truncated,
                duration_us: start.elapsed().as_micros() as u64,
                source_head: workspace.head_oid(),
            })
        }
    }
}
