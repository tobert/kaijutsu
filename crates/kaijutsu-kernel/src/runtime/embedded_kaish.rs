//! Embedded kaish executor using MountBackend + VFS adapters.
//!
//! Instead of spawning kaish as a subprocess, this module embeds the kaish
//! interpreter directly, routing I/O through the kaijutsu kernel's MountTable
//! for real filesystem access and VFS adapters for kernel blocks.
//!
//! # Architecture
//!
//! ```text
//! Kaijutsu runtime
//!     │
//!     └── EmbeddedKaish
//!             │
//!             ├── kaish::Kernel (in-process)
//!             │       │
//!             │       ├── /v/docs → KaijutsuFilesystem (kernel blocks)
//!             │       ├── /v/swap → SwapFilesystem (dirty file buffers, read-only)
//!             │       ├── /v/jobs, /v/cas → kaish builtins
//!             │       └── everything else → MountBackend
//!             │               │
//!             │               ├── File ops → MountTable → LocalBackend
//!             │               └── Tool calls → KaijutsuBackend
//!             │
//!             └── Shared state with kaijutsu kernel
//! ```
//!
//! This enables kaish scripts to access both kernel blocks and real files,
//! with tool dispatch routed through the kernel's tool registry.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;

use kaish_kernel::interpreter::ExecResult;
use kaish_kernel::tools::{ToolArgs, ToolCtx, ToolSchema};
use kaish_kernel::Tool;
use kaish_kernel::output_limit::OutputLimitConfig;
use kaish_kernel::{
    ExecuteOptions, IgnoreConfig, Kernel as KaishKernel, KernelConfig as KaishConfig,
};

use crate::Kernel as KaijutsuKernel;
use crate::block_store::SharedBlockStore;
use crate::vfs::ConfigWrites;
use kaijutsu_types::paths::{DOCS_ROOT, SWAP_ROOT};
use kaijutsu_types::{ContextId, PrincipalId, SessionId};

use super::docs_filesystem::KaijutsuFilesystem;
use super::kaish_backend::KaijutsuBackend;
use super::mount_backend::{MountBackend, WorkbenchCalls, WORKBENCH_BAGGAGE};
use super::workbench::WriteRecorder;
use super::read_only_fs::ReadOnlyFs;
use super::swap_filesystem::SwapFilesystem;
use super::context_shell::ShellIdentity;
use super::context_engine::{SessionContextExt, SessionContextMap};

/// Embedded kaish executor backed by kernel blocks.
///
/// File access uses `MountBackend`; document access and tool dispatch use
/// `KaijutsuBackend`.
pub struct EmbeddedKaish {
    /// The embedded kaish kernel. Held as `Arc` via `into_arc()` so
    /// `Kernel::dispatcher()` can upgrade its `self_weak` — builtins that
    /// dispatch an inner command through the full resolution chain (e.g.
    /// `timeout`) need `ctx.dispatcher`, which is only populated this way.
    kernel: Arc<KaishKernel>,
    mount_backend: Arc<MountBackend>,
    /// Kernel name/id.
    name: String,
    /// Invocation-local session map for context tracking.
    session_contexts: SessionContextMap,
    session_id: SessionId,
    /// Snapshot of the kaijutsu kernel's `TimeoutPolicy` at construction.
    /// Callers use `timeouts()` when supplying per-invocation `ExecuteOptions`.
    timeouts: kaijutsu_types::TimeoutPolicy,
    /// The store a model-facing (Agent profile) shell keeps cut output in,
    /// and the limit it cuts at; `None` for an Internal shell, whose results
    /// are never cut.
    preview_store: Option<(Arc<kaijutsu_cas::FileStore>, PreviewLimit)>,
}

struct WorkbenchCall<'a> {
    calls: &'a WorkbenchCalls,
    key: String,
}

impl<'a> WorkbenchCall<'a> {
    fn new(calls: &'a WorkbenchCalls, opts: &mut ExecuteOptions, recorder: &WriteRecorder) -> Self {
        let key = uuid::Uuid::new_v4().to_string();
        opts.baggage.insert(WORKBENCH_BAGGAGE.into(), key.clone());
        calls.insert(key.clone(), recorder.clone());
        Self { calls, key }
    }
}

impl Drop for WorkbenchCall<'_> {
    fn drop(&mut self) {
        self.calls.remove(&self.key);
    }
}

/// Refuse tools whose effects cannot be limited to observation. Register these
/// after the invocation's tools so a read-only shell cannot replace the refusal.
struct ReadOnlyDeniedBuiltin {
    name: &'static str,
    reason: &'static str,
}

#[async_trait::async_trait]
impl Tool for ReadOnlyDeniedBuiltin {
    fn name(&self) -> &str { self.name }

    fn schema(&self) -> ToolSchema {
        ToolSchema::new(self.name, "Not available in a read-only kaijutsu shell; use shell.")
    }

    async fn execute(&self, _args: ToolArgs, _ctx: &mut dyn ToolCtx) -> ExecResult {
        ExecResult::failure(1, format!(
            "{} is not available in a read-only kaijutsu shell: {}; use shell", self.name, self.reason,
        ))
    }
}

/// Read-only replacement for kaish's `jobs`: listing is observation, while
/// cleanup changes the shared manager and therefore stays unavailable.
struct ReadOnlyJobsBuiltin;

#[async_trait::async_trait]
impl Tool for ReadOnlyJobsBuiltin {
    fn name(&self) -> &str { "jobs" }

    fn schema(&self) -> ToolSchema {
        ToolSchema::new("jobs", "List context shell operations without changing them.")
    }

    async fn execute(&self, _args: ToolArgs, ctx: &mut dyn ToolCtx) -> ExecResult {
        let Some(ctx) = ctx.as_any_mut().downcast_mut::<kaish_kernel::tools::ExecContext>() else {
            return ExecResult::failure(1, "internal error: kernel builtin requires ExecContext");
        };
        let Some(manager) = &ctx.job_manager else {
            return ExecResult::success("(no job manager)");
        };
        let jobs = manager.list().await;
        let mut output = String::new();
        for job in jobs {
            output.push_str(&format!("[{}] {:?}: {}\n", job.id, job.status, job.command));
        }
        ExecResult::success(output)
    }
}

/// Whether a materialized shell may spawn host subprocesses, and the `$PATH`
/// it sees. Decided at materialization from the context's loadout (the `exec`
/// authority — see `Capability::Exec`): kaish's `subprocess` feature is
/// compiled in workspace-wide, so *every* shell must pass an explicit policy —
/// deny-by-default, never inherited from kaish's feature-driven default.
#[derive(Clone, Debug, Default)]
pub enum ExternalExec {
    /// No host subprocesses: unknown commands fail fast as `command not found`.
    /// Builtins, `kj`, and backend tools are unaffected.
    #[default]
    Deny,
    /// Host subprocess exec enabled. `path` seeds `$PATH` in the shell's scope
    /// (kaish never reads OS env); absolute paths work regardless of `path`.
    Allow { path: Option<String> },
    /// No host subprocesses, but `path` seeds `$PATH` so `which` reports the
    /// programs the host has. The read-only `shell` uses this with the
    /// writable shell's `path`; running a program there is refused.
    LookupOnly { path: Option<String> },
}

/// Output limits selected by the consumer.
///
/// Both profiles run kaish under a 4 MiB memory ceiling. Past it, kaish keeps
/// a head and tail, sets exit code 3, and retains the command's code in
/// `original_code`; that remap also reaches script `$?`. Callers must reject
/// spilled output when a preview would corrupt the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputProfile {
    /// Model-facing output: the kernel cuts a final result past the limit to
    /// a head and tail and stores the whole of it in CAS, named by its
    /// `/v/cas` path (`preview_for_model`).
    Agent(PreviewLimit),
    /// Rc, hook, and editor output: the full text, up to the ceiling.
    Internal,
}

/// Memory ceiling for every embedded shell's captured output.
const OUTPUT_CEILING_BYTES: usize = 4 * 1024 * 1024;

/// The model-facing output a shell sends whole. A result past `bytes`,
/// stdout or stderr, is cut to its first 30% and last 60%. A context takes
/// its model slot's `preview_kib` (`PreviewLimit::for_context`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewLimit {
    bytes: usize,
}

impl PreviewLimit {
    /// About 10,000 tokens, the limit Codex gives the GPT plan models: a
    /// source read or a test summary arrives whole, and a full test run is cut.
    pub const DEFAULT: Self = Self::from_kib(40);
    /// Below this, a preview's markers outweigh the output they replace.
    pub const MIN_KIB: u32 = 4;
    /// Above this, a preview and its envelope pass the broker's shell result
    /// budget, which cuts the envelope with no `/v/cas` copy.
    pub const MAX_KIB: u32 = 48;

    pub const fn from_kib(kib: usize) -> Self {
        Self { bytes: kib * 1024 }
    }

    /// The limit of context `context_id`: its model slot's `preview_kib`, or
    /// [`Self::DEFAULT`] when the context has no model slot or the slot sets none.
    pub(crate) fn for_context(db: &crate::kernel_db::KernelDb, context_id: ContextId) -> crate::kernel_db::KernelDbResult<Self> {
        let kib = crate::model_resolution::preview_kib(db, context_id)?;
        Ok(kib.and_then(|kib| usize::try_from(kib).ok()).map_or(Self::DEFAULT, Self::from_kib))
    }

    pub const fn bytes(self) -> usize {
        self.bytes
    }

    /// The preview keeps this much of the start.
    pub const fn head(self) -> usize {
        self.bytes * 3 / 10
    }

    /// And this much of the end, where test summaries and errors land.
    pub const fn tail(self) -> usize {
        self.bytes * 6 / 10
    }
}

const _: () = assert!((PreviewLimit::MAX_KIB as usize) * 1024 < crate::mcp::InstancePolicy::SHELL_RESULT_BYTES);

impl OutputProfile {
    /// The model-facing profile at the default limit, for a shell that serves
    /// no context's model.
    pub const AGENT: Self = Self::Agent(PreviewLimit::DEFAULT);

    /// Build the kaish config for this profile.
    fn to_config(self) -> OutputLimitConfig {
        let mut cfg = OutputLimitConfig::agent();
        cfg.set_limit(Some(OUTPUT_CEILING_BYTES));
        if matches!(self, Self::Agent(_)) {
            // Past the ceiling, CAS keeps what kaish kept.
            cfg.set_head_bytes(OUTPUT_CEILING_BYTES / 4 * 3);
            cfg.set_tail_bytes(OUTPUT_CEILING_BYTES / 4);
        }
        cfg
    }
}

/// Cut a model-facing result to a preview, storing each oversized stream in
/// CAS (`cut_preview`). A cut stdout also drops the result's structured data.
///
/// The exit code stays the command's own. `did_spill` reports the cut.
async fn preview_for_model(result: &mut ExecResult, cas: &Arc<kaijutsu_cas::FileStore>, limit: PreviewLimit) {
    let kept_by_kaish = result.did_spill;
    let stdout = match result.out_bytes() {
        Some(bytes) if std::str::from_utf8(bytes).is_err() => {
            (bytes.len() > limit.bytes()).then(|| (bytes.to_vec(), "application/octet-stream"))
        }
        _ => {
            let text = result.text_out();
            (text.len() > limit.bytes()).then(|| (text.into_owned().into_bytes(), "text/plain"))
        }
    };
    if let Some((bytes, mime)) = stdout {
        let stored = store_in_cas(cas, &bytes, mime, "output").await;
        let preview = if mime == "text/plain" {
            let text = String::from_utf8(bytes).expect("checked as UTF-8 above");
            cut_preview(&text, "output", &stored, kept_by_kaish, limit)
        } else {
            match &stored {
                Ok(path) => format!(
                    "[output truncated: {} bytes of binary output, over the {}-byte limit; the full output is at {path}]",
                    bytes.len(), limit.bytes()
                ),
                Err(e) => format!("[output truncated: {} bytes of binary output; storing it failed: {e}]", bytes.len()),
            }
        };
        result.set_out(preview);
        // The structured copy would carry every line the preview cut.
        result.data = None;
        result.set_output(None);
        if let Some(code) = result.original_code.take() {
            result.code = code;
        }
        result.did_spill = true;
    }
    if result.err.len() > limit.bytes() {
        let err = std::mem::take(&mut result.err);
        let stored = store_in_cas(cas, err.as_bytes(), "text/plain", "stderr").await;
        result.err = cut_preview(&err, "stderr", &stored, false, limit);
        result.did_spill = true;
    }
}

/// Store `bytes`, returning their `/v/cas` path or why storing failed.
async fn store_in_cas(
    cas: &Arc<kaijutsu_cas::FileStore>,
    bytes: &[u8],
    mime: &'static str,
    stream: &str,
) -> Result<String, String> {
    use kaijutsu_cas::ContentStore;
    let store = cas.clone();
    let owned = bytes.to_vec();
    let stored = tokio::task::spawn_blocking(move || store.store(&owned, mime))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r.map_err(|e| e.to_string()));
    stored
        .map(|hash| format!("{}/{}/{hash}", kaijutsu_types::paths::CAS_ROOT, hash.prefix()))
        .inspect_err(|e| tracing::error!(error = %e, len = bytes.len(), "storing a model-facing {stream} in CAS failed"))
}

/// The preview a model reads for `text`, which is over `limit`: its first
/// `limit.head()` and last `limit.tail()` bytes, each cut at a
/// line end when there is one, a `[cut: …]` line where the middle was, and
/// a last `[{stream} truncated: …]` line. When the cut falls on line ends,
/// the marker names the lines left out and a `sed -n` command that prints
/// them from `stored`.
fn cut_preview(text: &str, stream: &str, stored: &Result<String, String>, kept_by_kaish: bool, limit: PreviewLimit) -> String {
    let len = text.len();
    let bytes = limit.bytes();
    let lines = match count_lines(text) {
        1 => "1 line".to_string(),
        n => format!("{n} lines"),
    };
    let floor = |mut i: usize| {
        while !text.is_char_boundary(i) {
            i -= 1;
        }
        i
    };
    let ceil = |mut i: usize| {
        while !text.is_char_boundary(i) {
            i += 1;
        }
        i
    };
    let head_limit = floor(limit.head().min(len));
    let head_end = text[..head_limit].rfind('\n').map_or(head_limit, |i| i + 1);
    let tail_limit = ceil(len.saturating_sub(limit.tail()).max(head_end));
    let tail_start = text[tail_limit..].find('\n').map(|i| tail_limit + i + 1).filter(|&i| i < len).unwrap_or(tail_limit);
    let on_lines = head_end > 0 && text.as_bytes()[head_end - 1] == b'\n' && text.as_bytes()[tail_start - 1] == b'\n';
    let cut = tail_start - head_end;
    let marker = if on_lines {
        let first = text[..head_end].matches('\n').count() + 1;
        let last = text[..tail_start].matches('\n').count();
        match stored {
            Ok(path) => format!("[cut: lines {first}-{last}, {cut} bytes; sed -n '{first},{last}p' {path}]"),
            Err(_) => format!("[cut: lines {first}-{last}, {cut} bytes]"),
        }
    } else {
        format!("[cut: bytes {}-{}, {cut} bytes]", head_end + 1, tail_start)
    };
    let fact = match stored {
        Ok(path) if kept_by_kaish => format!(
            "[{stream} truncated: past the {OUTPUT_CEILING_BYTES}-byte ceiling; the {len} bytes, {lines} kept are at {path}]"
        ),
        Ok(path) => format!(
            "[{stream} truncated: {len} bytes, {lines}, over the {bytes}-byte limit; the full {stream} is at {path}]"
        ),
        Err(e) => format!(
            "[{stream} truncated: {len} bytes, {lines}, over the {bytes}-byte limit; storing the full {stream} failed: {e}]"
        ),
    };
    let head = &text[..head_end];
    let tail = &text[tail_start..];
    let head_break = if head.is_empty() || head.ends_with('\n') { "" } else { "\n" };
    let tail_break = if tail.ends_with('\n') { "" } else { "\n" };
    format!("{head}{head_break}{marker}\n{tail}{tail_break}{fact}")
}

/// Lines in `text`, counting a last line with no newline.
fn count_lines(text: &str) -> usize {
    text.matches('\n').count() + usize::from(!text.is_empty() && !text.ends_with('\n'))
}

impl EmbeddedKaish {
    /// Create a new embedded kaish executor with default identity.
    ///
    /// Uses `PrincipalId::system()` and a fresh `ContextId` for engine tests.
    /// Production callers use `for_context` to apply contextual policy.
    pub fn new(
        name: &str,
        blocks: SharedBlockStore,
        kernel: Arc<KaijutsuKernel>,
        project_root: Option<PathBuf>,
    ) -> Result<Self> {
        Self::with_identity(
            name,
            blocks,
            kernel,
            project_root,
            ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(),
                reviewer: None, context: ContextId::new(), session: SessionId::new() },
            crate::runtime::context_engine::session_context_map(),
            ExternalExec::Deny,
            OutputProfile::AGENT,
            |_, _, _| {},
        )
    }

    /// Build the interpreter and adapters with a complete invocation identity.
    /// Context switches share the supplied session map. The tool callback uses
    /// the same map; contextual policy and durable scope are applied by
    /// `for_context` before production execution.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_identity(
        name: &str,
        blocks: SharedBlockStore,
        kernel: Arc<KaijutsuKernel>,
        project_root: Option<PathBuf>,
        identity: ShellIdentity,
        session_contexts: SessionContextMap,
        external_exec: ExternalExec,
        output: OutputProfile,
        configure_tools: impl FnOnce(SessionContextMap, SessionId, &mut kaish_kernel::ToolRegistry),
    ) -> Result<Self> {
        Self::with_identity_writes(
            name, blocks, kernel, project_root, identity, session_contexts, external_exec, output, None,
            configure_tools,
        )
    }

    /// [`Self::with_identity`] with the shell's `/config` reach given: `None`
    /// takes the performer's (`KernelDb::config_writes_for`), and the rc
    /// lifecycle passes [`ConfigWrites::Open`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_identity_writes(
        name: &str,
        blocks: SharedBlockStore,
        kernel: Arc<KaijutsuKernel>,
        project_root: Option<PathBuf>,
        identity: ShellIdentity,
        session_contexts: SessionContextMap,
        external_exec: ExternalExec,
        output: OutputProfile,
        config_writes: Option<ConfigWrites>,
        configure_tools: impl FnOnce(SessionContextMap, SessionId, &mut kaish_kernel::ToolRegistry),
    ) -> Result<Self> {
        Self::with_identity_mode(
            name,
            blocks,
            kernel,
            project_root,
            identity,
            session_contexts,
            false,
            external_exec,
            output,
            None,
            config_writes,
            configure_tools,
        )
    }

    /// Like [`Self::with_identity`], but binds a dedicated `JobManager` instead
    /// of the context's shared one (used by persistent REPL sessions so their
    /// background jobs stay isolated from LLM turns and survive rotations).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_identity_and_jobs(
        name: &str,
        blocks: SharedBlockStore,
        kernel: Arc<KaijutsuKernel>,
        project_root: Option<PathBuf>,
        identity: ShellIdentity,
        session_contexts: SessionContextMap,
        external_exec: ExternalExec,
        output: OutputProfile,
        jobs: Arc<kaish_kernel::scheduler::JobManager>,
        configure_tools: impl FnOnce(SessionContextMap, SessionId, &mut kaish_kernel::ToolRegistry),
    ) -> Result<Self> {
        Self::with_identity_mode(
            name,
            blocks,
            kernel,
            project_root,
            identity,
            session_contexts,
            false,
            external_exec,
            output,
            Some(jobs),
            None,
            configure_tools,
        )
    }

    /// Like [`Self::with_identity`] but the materialized shell is **read-only**:
    /// every filesystem mutation and every external command is refused by
    /// construction, while reads — real files *and* the kernel document views at
    /// `/v/docs` — still work. Used by the model `shell` tool.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_identity_read_only(
        name: &str,
        blocks: SharedBlockStore,
        kernel: Arc<KaijutsuKernel>,
        project_root: Option<PathBuf>,
        identity: ShellIdentity,
        session_contexts: SessionContextMap,
        preview: PreviewLimit,
        configure_tools: impl FnOnce(SessionContextMap, SessionId, &mut kaish_kernel::ToolRegistry),
    ) -> Result<Self> {
        let path = kernel.host_path().map(str::to_string);
        Self::with_identity_mode(
            name,
            blocks,
            kernel,
            project_root,
            identity,
            session_contexts,
            true,
            // Read-only never spawns: external exec is the sandbox's fourth
            // lever, held off by construction (no caller choice to get wrong).
            // Lookups still see the writable shell's PATH.
            ExternalExec::LookupOnly { path },
            // The read-only shell is always model-facing.
            OutputProfile::Agent(preview),
            None,
            // Every write is refused; the reach is never consulted.
            Some(ConfigWrites::Open),
            configure_tools,
        )
    }

    /// Shared builder for [`Self::with_identity`] /
    /// [`Self::with_identity_read_only`]. When `read_only` is set, the
    /// `MountBackend` refuses every mutation, the `/v/*` document mounts are wrapped
    /// read-only, and external command execution is disabled — three structural
    /// levers, mirroring kaibo's read-only sandbox recipe (`sandbox.rs`) adapted
    /// to kaijutsu's *shared*, kernel-owned mount table.
    #[allow(clippy::too_many_arguments)]
    fn with_identity_mode(
        name: &str,
        blocks: SharedBlockStore,
        kernel: Arc<KaijutsuKernel>,
        project_root: Option<PathBuf>,
        identity: ShellIdentity,
        session_contexts: SessionContextMap,
        read_only: bool,
        external_exec: ExternalExec,
        output: OutputProfile,
        jobs_override: Option<Arc<kaish_kernel::scheduler::JobManager>>,
        config_writes: Option<ConfigWrites>,
        configure_tools: impl FnOnce(SessionContextMap, SessionId, &mut kaish_kernel::ToolRegistry),
    ) -> Result<Self> {
        let ShellIdentity { context: context_id, session: session_id, .. } = identity;
        session_contexts.entry(session_id).or_insert(context_id);
        // The performer's `/config` reach: what a context's shell writes is
        // the performer's act, whoever typed it (`vfs::config_writes`).
        let config_writes = match config_writes {
            Some(writes) => writes,
            None => kernel.kernel_db().lock().config_writes_for(identity.performer),
        };

        // The kernel's own file cache — the same instance the MCP file tools
        // use, built once at kernel construction. Routing MountBackend
        // through it is the whole point of kaish — shell scripting on the
        // same documents.
        let file_cache = kernel.file_cache().clone();
        let docs_backend = Arc::new(KaijutsuBackend::new(
            blocks,
            kernel.clone(),
            identity,
            session_contexts.clone(),
                    ));
        let mount_table = kernel.vfs().clone();

        // Read-only mode refuses every mutation at the MountBackend boundary
        // (real files + the FileDocumentCache), regardless of whether the
        // shared mount is writable. The `/v/*` document mounts bypass MountBackend,
        // so they're wrapped separately below.
        let mount_backend = if read_only {
            Arc::new(MountBackend::new_read_only(
                mount_table,
                docs_backend.clone(),
                file_cache,
                identity.performer,
            ))
        } else {
            Arc::new(MountBackend::new(
                mount_table,
                docs_backend.clone(),
                file_cache,
                identity.performer,
                config_writes,
            ))
        };

        let docs_fs = Arc::new(KaijutsuFilesystem::new(docs_backend));

        // `/v/swap` (docs/file-buffers.md): a read-only view over unflushed
        // file buffers, mirrored by real path under this kernel's identity
        // segment. Read-only by construction (`SwapFilesystem` refuses every
        // mutation itself), so — unlike `docs_fs` — it needs no
        // conditional `ReadOnlyFs` wrap for the read-only shell mode.
        let swap_fs = Arc::new(SwapFilesystem::new(
            kernel.kernel_db().clone(),
            kernel.file_cache().clone(),
            kernel.id(),
        ));

        // KaishConfig primarily sets the cwd and kernel name. The VFS mode
        // in the config is secondary to kaijutsu's MountTable — real filesystem
        // access is routed through MountBackend → MountTable → LocalBackend,
        // not through kaish's own VFS modes.
        //
        // `project_root` sets the cwd to a specific project directory (used by
        // MCP sessions that operate on a particular repo). When None, cwd
        // defaults to $HOME via `KaishConfig::named()`. The context's persisted
        // cwd is selected before construction by `for_context`, which validates
        // it against the backend namespace before returning the shell.
        // kaijutsu overrides the backend with MountBackend (see below), so the
        // config's vfs_mode is moot — what matters is the cwd and the agent-grade
        // ignore/output-limit presets (gitignore-aware walks + capped output).
        // Build them explicitly via the builder chain rather than a bundled
        // constructor so this survives kaish config-API churn.
        let mut config = KaishConfig::named(name)
            .with_ignore_config(IgnoreConfig::agent())
            // On Linux, tie direct external children to their spawning OS
            // thread so abrupt server death does not leave them running.
            .with_kill_children_on_parent_death(true)
            // Refuse POSIX in-place `exec` so a shell cannot replace the server image.
            .with_allow_in_place_exec(false)
            // Output cap by consumer, not by trust — see `OutputProfile`.
            .with_output_limit(output.to_config());
        config = config.with_cwd(project_root.unwrap_or_else(super::shell_state::no_cwd_dir));

        if matches!(external_exec, ExternalExec::Allow { .. }) {
            let spec = kernel.confinement().prepare_launch()?;
            let policy = kaish_kernel::ChildLaunchPolicy {
                #[cfg(target_os = "linux")]
                cgroup_procs_fd: spec.cgroup_procs_fd,
                #[cfg(unix)]
                nice: spec.nice,
                concurrency_limit: Some(spec.concurrency_limit),
            };
            config = config.with_child_launch_policy(policy);
        }

        // Apply kernel-wide kaish-script default timeout. Per-call sites
        // (rc lifecycle, hook bodies, init scripts) can override via
        // `ExecuteOptions::with_timeout` for stricter per-context bounds.
        config.request_timeout = Some(kernel.timeouts().kaish_request_timeout);
        // Shells materialized for one context share kaish's job table, while
        // every call retains its own identity, backend, and tool registry.
        // A background program therefore remains observable after this
        // throwaway shell instance drops without crossing context boundaries.
        let context_jobs = jobs_override.unwrap_or_else(|| kernel.context_job_manager(context_id));
        config = config.with_job_manager(context_jobs.clone());

        config.initial_vars = super::context_shell::initial_environment(&external_exec);
        // Python is a wrapped command wherever host exec is allowed, so a
        // plan can name the program it runs (`runtime::python_tool`). Other
        // shells refuse it as they refuse any host program.
        let python_tools = match &external_exec {
            ExternalExec::Allow { path } => super::python_tool::python_tools(path.as_deref())?,
            ExternalExec::Deny | ExternalExec::LookupOnly { .. } => Vec::new(),
        };
        config = config.with_allow_unwrapped_commands(matches!(external_exec, ExternalExec::Allow { .. }));

        // The kernel document view (`/v/docs`) mounts directly on the kaish VFS,
        // bypassing MountBackend. ReadOnlyFs refuses writes in read-only mode.
        let docs_mount: Arc<dyn kaish_kernel::vfs::Filesystem> = if read_only {
            Arc::new(ReadOnlyFs::new(docs_fs))
        } else {
            docs_fs
        };

        let preview_store = match output {
            OutputProfile::Agent(limit) => Some((kernel.cas().clone(), limit)),
            OutputProfile::Internal => None,
        };
        let ctx_for_tools = session_contexts.clone();
        let sid_for_tools = session_id;
        let timeouts = kernel.timeouts().clone();
        let kaish_kernel = KaishKernel::with_backend(
            mount_backend.clone(),
            config,
            |vfs| {
                vfs.mount_arc(DOCS_ROOT, docs_mount);
                vfs.mount_arc(SWAP_ROOT, swap_fs);
                if read_only {
                    vfs.mount_arc("/v/jobs", Arc::new(ReadOnlyFs::new(
                        Arc::new(kaish_kernel::JobFs::new(context_jobs.clone())),
                    )));
                }
            },
            |tools| {
                for python in python_tools {
                    tools.register(python);
                }
                configure_tools(ctx_for_tools, sid_for_tools, tools);
                if read_only {
                    for name in ["kill", "bg", "fg"] {
                        tools.register(ReadOnlyDeniedBuiltin { name,
                            reason: "job control can change a shared context operation" });
                    }
                    for name in ["vi", "edit", "curl"] {
                        tools.register(ReadOnlyDeniedBuiltin { name,
                            reason: "the tool can change shared or remote state" });
                    }
                    tools.register(ReadOnlyJobsBuiltin);
                }
            },
        )?;
        // Populate `self_weak` so `Kernel::dispatcher()` can hand out an
        // `Arc<dyn CommandDispatcher>` to builtins like `timeout` — without
        // this, `ctx.dispatcher` is always `None` and those builtins refuse
        // with "no dispatcher available".
        let kaish_kernel = kaish_kernel.into_arc();

        Ok(Self {
            kernel: kaish_kernel,
            mount_backend,
            name: name.to_string(),
            session_contexts,
            session_id,
            timeouts,
            preview_store,
        })
    }

    /// Execute kaish code with the given options.
    ///
    /// Single canonical entry point: `ExecuteOptions` carries the per-call
    /// vars overlay, timeout, and external cancellation token. With no
    /// options (`ExecuteOptions::default()`), the kaish kernel falls back to
    /// the kernel-wide `request_timeout` set by this factory from
    /// `Kernel::timeouts().kaish_request_timeout`.
    ///
    /// Every call also parents the kaish kernel's execution span onto the
    /// embedder's active OTel trace (W3C `traceparent`/`tracestate` pulled from
    /// the current `tracing` span via [`kaijutsu_telemetry::inject_trace_context`])
    /// so kernel spans are not orphaned. The wiring is a no-op when OTel is
    /// inactive (empty carrier) or when a caller has already set its own
    /// `traceparent` — see [`merge_trace_context`].
    /// Returns kaish's typed [`kaish_kernel::KernelError`] rather than
    /// flattening it into `anyhow`. The distinction is the whole point: a
    /// `Parse`/`Validation` error means the program was refused and NOTHING
    /// RAN, while `Execution` means a statement started and faulted. A caller
    /// that reports the first as a fault teaches a model to retry a command
    /// that will never work. `is_rejected()` is the predicate; `Display` is
    /// byte-identical either way, so a caller that only prints needs nothing.
    pub async fn execute_with_options(
        &self,
        code: &str,
        opts: ExecuteOptions,
    ) -> std::result::Result<ExecResult, kaish_kernel::KernelError> {
        let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
        let context_id = self.context_id().map(|cid| cid.to_string());
        let opts = merge_trace_context(opts, traceparent, tracestate, context_id);
        let mut result = self.kernel.execute_with_options(code, opts).await?;
        if let Some((cas, limit)) = &self.preview_store {
            preview_for_model(&mut result, cas, *limit).await;
        }
        Ok(result)
    }

    /// Capture the final result and report each completed statement to the
    /// command owner's raw job stream. Hooks consume the final capture.
    pub(crate) async fn execute_with_options_streaming(
        &self, code: &str, opts: ExecuteOptions,
        on_output: &mut (dyn FnMut(&ExecResult) + Send),
    ) -> std::result::Result<ExecResult, kaish_kernel::KernelError> {
        let (traceparent, tracestate) = kaijutsu_telemetry::inject_trace_context();
        let context_id = self.context_id().map(|cid| cid.to_string());
        let opts = merge_trace_context(opts, traceparent, tracestate, context_id);
        let mut result = self.kernel.execute_with_options_streaming(code, opts, on_output).await?;
        if let Some((cas, limit)) = &self.preview_store {
            preview_for_model(&mut result, cas, *limit).await;
        }
        Ok(result)
    }

    pub(crate) async fn execute_with_options_captured(
        &self, code: &str, mut opts: ExecuteOptions, recorder: &WriteRecorder,
    ) -> std::result::Result<ExecResult, kaish_kernel::KernelError> {
        let _call = WorkbenchCall::new(&self.mount_backend.workbench_calls, &mut opts, recorder);
        let mut result = self.execute_with_options(code, opts).await?;
        result.baggage.remove(WORKBENCH_BAGGAGE);
        Ok(result)
    }

    pub(crate) async fn execute_with_options_streaming_captured(
        &self, code: &str, mut opts: ExecuteOptions,
        on_output: &mut (dyn FnMut(&ExecResult) + Send), recorder: &WriteRecorder,
    ) -> std::result::Result<ExecResult, kaish_kernel::KernelError> {
        let _call = WorkbenchCall::new(&self.mount_backend.workbench_calls, &mut opts, recorder);
        let mut result = self.execute_with_options_streaming(code, opts, &mut |output| {
            if output.baggage.contains_key(WORKBENCH_BAGGAGE) {
                let mut output = output.clone();
                output.baggage.remove(WORKBENCH_BAGGAGE);
                on_output(&output);
            } else {
                on_output(output);
            }
        }).await?;
        result.baggage.remove(WORKBENCH_BAGGAGE);
        Ok(result)
    }

    /// Get a variable value.
    pub async fn get_var(&self, name: &str) -> Option<kaish_kernel::ast::Value> {
        self.kernel.get_var(name).await
    }

    /// Set the invoked script name (`$0`) and its positional arguments.
    pub async fn set_positional(&self, script_name: &str, args: Vec<String>) {
        self.kernel.set_positional(script_name, args).await
    }

    /// Set a variable value.
    pub async fn set_var(&self, name: &str, value: kaish_kernel::ast::Value) {
        self.kernel.set_var(name, value).await
    }

    /// List all variable names.
    pub async fn list_vars(&self) -> Vec<String> {
        self.kernel
            .list_vars()
            .await
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    }

    /// Snapshot the shell's exported (env) variables as `(name, value)` string
    /// pairs, coerced with the same `value_to_string` a child process sees.
    /// Used to diff a command's effect on durable `context_env`.
    pub async fn exported_vars(&self) -> Vec<(String, String)> {
        self.kernel
            .exported_vars()
            .await
            .into_iter()
            .map(|(name, value)| {
                (name, kaish_kernel::interpreter::value_to_string(&value))
            })
            .collect()
    }

    /// Get the kernel name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The name of every tool registered in this shell.
    #[cfg(test)]
    pub(crate) fn tool_names(&self) -> Vec<String> {
        self.kernel.tool_schemas().into_iter().map(|schema| schema.name).collect()
    }

    /// Snapshot of the kaijutsu kernel's `TimeoutPolicy` taken at this
    /// `EmbeddedKaish`'s construction. Callers that build per-call
    /// `ExecuteOptions` (rc lifecycle, hook bodies) read their bound from here.
    pub fn timeouts(&self) -> &kaijutsu_types::TimeoutPolicy {
        &self.timeouts
    }

    /// Update the context ID (e.g., after a context switch).
    ///
    /// Propagates to `KaijutsuBackend` via the shared map.
    pub fn set_context_id(&self, id: ContextId) {
        self.session_contexts.insert(self.session_id, id);
    }

    /// Read the current context ID. Returns None if none active.
    pub fn context_id(&self) -> Option<ContextId> {
        self.session_contexts.current(&self.session_id)
    }

    /// Get current working directory.
    pub async fn cwd(&self) -> std::path::PathBuf {
        self.kernel.cwd().await
    }

    /// Set current working directory.
    pub async fn set_cwd(&self, path: std::path::PathBuf) {
        self.kernel.set_cwd(path).await
    }

    /// Set cwd only if `path` resolves to a directory in the shell's backend
    /// (the VFS namespace `cd` validates against). Returns whether it changed.
    pub async fn try_set_cwd(&self, path: std::path::PathBuf) -> bool {
        self.kernel.try_set_cwd(path).await
    }

    /// Get the last execution result ($?).
    pub async fn last_result(&self) -> Option<ExecResult> {
        Some(self.kernel.last_result().await)
    }

    /// Cancel all running kaish execution (best-effort).
    ///
    /// Signals the kaish cancellation token, which causes any active
    /// `execute()` or `execute_streaming()` call to abort at its next
    /// yield point. Background jobs within the same session are also
    /// terminated when their containing pipeline is cancelled.
    pub fn cancel(&self) {
        self.kernel.cancel();
    }

    /// Apply durable exports through the shared environment restore path.
    pub(crate) async fn export_env_vars(&self, vars: &[crate::kernel_db::ContextEnvRow]) -> Result<()> {
        let values = context_env_values(vars)?.into_iter()
            .map(|(name, value)| (name, Some(value))).collect();
        self.restore_env_values(values).await
    }
}

impl EmbeddedKaish {
    /// Restore the values an ask's free variables held when it escalated:
    /// export each recorded value into the root frame the way durable
    /// `context_env` is seeded, and `unset` each name the ask recorded as
    /// absent. After this, a variable set since the human read the statement
    /// cannot change what runs. Rejects a name that is not a legal kaish
    /// identifier before anything is executed. `docs/gate-resume.md`.
    pub async fn apply_ask_env(&self, rows: &[approval_ledger::types::AskEnvRow]) -> Result<()> {
        let values = rows.iter().map(|row| (row.name.clone(),
            row.value.clone().map(kaish_kernel::ast::Value::String))).collect();
        self.restore_env_values(values).await
    }

    /// Values cross through typed overlays, never script interpolation. Temporary
    /// names must differ from every target, including unset targets: export writes
    /// an existing scope entry, and unset removes one. Otherwise either operation
    /// could alter the temporary frame instead of the persistent environment.
    async fn restore_env_values(
        &self,
        values: Vec<(String, Option<kaish_kernel::ast::Value>)>,
    ) -> Result<()> {
        if values.is_empty() { return Ok(()); }
        let mut names = std::collections::HashSet::with_capacity(values.len());
        for (name, _) in &values {
            if !is_valid_env_key(name) {
                anyhow::bail!("environment name {name:?} is not a valid identifier");
            }
            if !names.insert(name.as_str()) {
                anyhow::bail!("duplicate environment name {name:?} in captured values");
            }
        }
        let mut overlay = std::collections::HashMap::new();
        let mut script = String::new();
        let mut next_temp = 0;
        for (name, value) in &values {
            match value {
                Some(value) => {
                    let tmp = loop {
                        let candidate = format!("__kj_env_{next_temp}__");
                        next_temp += 1;
                        if !names.contains(candidate.as_str()) { break candidate; }
                    };
                    overlay.insert(tmp.clone(), value.clone());
                    script.push_str(&format!("export {name}=\"${tmp}\"\n"));
                }
                None => script.push_str(&format!("unset {name}\n")),
            }
        }
        let result = self.execute_with_options(&script, ExecuteOptions::new().with_vars(overlay)).await?;
        if result.code != 0 {
            anyhow::bail!("environment restore exited {}: {}", result.code, result.err);
        }
        Ok(())
    }
}

/// Validate durable export names before contextual construction or switching.
/// Identifiers follow kaish's export builtin: ASCII letter/underscore first,
/// then ASCII alphanumeric/underscore. Values remain typed strings.
pub(crate) fn context_env_values(
    vars: &[crate::kernel_db::ContextEnvRow],
) -> Result<Vec<(String, kaish_kernel::ast::Value)>> {
    vars.iter()
        .map(|v| {
            if !is_valid_env_key(&v.key) {
                anyhow::bail!("context_env: key {:?} is not a valid identifier", v.key);
            }
            Ok((
                v.key.clone(),
                kaish_kernel::ast::Value::String(v.value.clone()),
            ))
        })
        .collect()
}

/// ASCII-identifier check mirroring kaish's `export` builtin's `check_name`:
/// letter/underscore first, then alphanumeric/underscore.
fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Merge ambient W3C trace context (and a context-id baggage tag) into per-call
/// `ExecuteOptions`.
///
/// `traceparent`/`tracestate` come from
/// [`kaijutsu_telemetry::inject_trace_context`], which yields empty strings when
/// no OTel context is active. The rules, mirroring the W3C spec and kaish's
/// `ExecuteOptions` contract:
///
/// - **A caller-set `traceparent` is a full hand-off.** When `opts.traceparent`
///   is already populated, the caller owns this call's telemetry context end to
///   end; we touch nothing — not the parent, not baggage. No current caller does
///   this (rc lifecycle and hook bodies build their own `opts` but leave
///   `traceparent` unset, so they still get ambient context + baggage below); the
///   branch reserves the seam for an embedder that threads an external trace.
/// - **No ambient context is a true no-op.** An empty `traceparent` means OTel is
///   inactive (or no span is entered); we add nothing — *including* baggage — so
///   an OTel-off build never spuriously seeds a local trace root via baggage.
/// - `tracestate` is meaningless without a `traceparent`, so it rides along only
///   when we set the parent, and only if non-empty.
/// - `context_id`, when present, is added as `kj.context_id` baggage so every
///   downstream kaish span carries the kaijutsu context it ran for. We don't
///   clobber an existing entry.
fn merge_trace_context(
    mut opts: ExecuteOptions,
    traceparent: String,
    tracestate: String,
    context_id: Option<String>,
) -> ExecuteOptions {
    // The caller owns its telemetry context — hands off entirely (incl. baggage).
    if opts.traceparent.is_some() {
        return opts;
    }
    // No ambient context (OTel inactive) — stay a true no-op.
    if traceparent.is_empty() {
        return opts;
    }
    opts.traceparent = Some(traceparent);
    if !tracestate.is_empty() {
        opts.tracestate = Some(tracestate);
    }
    if let Some(cid) = context_id {
        opts.baggage.entry("kj.context_id".to_string()).or_insert(cid);
    }
    opts
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREVIEW_LIMIT_BYTES: usize = PreviewLimit::DEFAULT.bytes();
    const PREVIEW_HEAD_BYTES: usize = PreviewLimit::DEFAULT.head();
    const PREVIEW_TAIL_BYTES: usize = PreviewLimit::DEFAULT.tail();
    use crate::block_store::shared_block_store;
    use kaijutsu_types::paths::{CAS_ROOT, RC_ROOT};

    /// `Kernel::new_ephemeral` already opens its own `KernelDb` and builds
    /// `file_cache()` over it, so `EmbeddedKaish::new`'s `MountBackend` has
    /// somewhere durable to mark unsaved buffers with no further wiring.
    async fn test_kernel(name: &str) -> Arc<KaijutsuKernel> {
        Arc::new(KaijutsuKernel::new_ephemeral(name).await)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shell_file_traces_keep_the_bound_identity() {
        let performer = PrincipalId::new();
        let context = ContextId::new();
        let session = SessionId::new();
        let kernel = test_kernel("file-trace").await;
        kernel.mount("/tmp", crate::vfs::backends::MemoryBackend::new()).await;
        let shell = EmbeddedKaish::with_identity(
            "file-trace", shared_block_store(performer), kernel, Some("/tmp".into()),
            ShellIdentity { requester: performer, performer, reviewer: None, context, session },
            crate::runtime::context_engine::session_context_map(), ExternalExec::Deny,
            OutputProfile::AGENT, |_, _, _| {},
        ).unwrap();
        let (logs, _guard) = crate::test_logs::capture_logs();
        let result = shell.execute_with_options(
            "echo first > /tmp/one; echo second >> /tmp/one; mv /tmp/one /tmp/two",
            ExecuteOptions::default(),
        ).await.unwrap();
        assert!(result.ok(), "{}", result.err);
        let text = logs.text();
        assert!(text.contains("operation=write"), "{text}");
        assert!(text.contains("operation=append"), "{text}");
        assert!(text.contains("operation=rename"), "{text}");
        assert!(text.contains("/tmp/one") && text.contains("/tmp/two"), "{text}");
        assert!(text.contains(&context.to_string()) && text.contains(&performer.to_string()), "{text}");
    }

    #[tokio::test]
    async fn concurrent_workspace_appends_through_aliases_record_only_their_own_text() {
        use kaijutsu_types::DocKind;
        use kaijutsu_types::{BlockKind, ContentType, Role, Status};

        let dir = tempfile::tempdir().unwrap();
        use std::os::unix::fs::MetadataExt;

        let file = dir.path().join("shared.txt");
        tokio::fs::write(&file, b"initial\n").await.unwrap();
        let linked = dir.path().join("linked.txt");
        tokio::fs::hard_link(&file, &linked).await.unwrap();
        let original = tokio::fs::metadata(&file).await.unwrap();
        let kernel = test_kernel("concurrent-workbench").await;
        kernel.mount("/workspace", crate::vfs::backends::LocalBackend::new(dir.path()).workspace()).await;
        let store = shared_block_store(PrincipalId::system());
        let make_shell = |name: &str| {
            let performer = PrincipalId::new();
            let context = ContextId::new();
            store.create_document(context, DocKind::Conversation, None).unwrap();
            let command = store.insert_block(context, None, None, Role::User, BlockKind::ToolCall,
                "append", Status::Running, ContentType::Plain).unwrap();
            let recorder = WriteRecorder::start(store.clone(), command);
            let shell = EmbeddedKaish::with_identity(
                name, store.clone(), kernel.clone(), Some("/workspace".into()),
                ShellIdentity { requester: performer, performer, reviewer: None, context, session: SessionId::new() },
                crate::runtime::context_engine::session_context_map(), ExternalExec::Deny,
                OutputProfile::AGENT, |_, _, _| {},
            ).unwrap();
            (shell, recorder, context, command)
        };
        let (left_shell, left_recorder, left_context, left_command) = make_shell("left");
        let (right_shell, right_recorder, right_context, right_command) = make_shell("right");
        let (left, right) = tokio::join!(
            left_shell.execute_with_options_captured(
                "echo left | cat >> shared.txt", ExecuteOptions::default(), &left_recorder,
            ),
            right_shell.execute_with_options_captured(
                "echo right | cat >> linked.txt", ExecuteOptions::default(), &right_recorder,
            ),
        );
        for result in [left.unwrap(), right.unwrap()] {
            assert!(result.ok(), "{}", result.err);
            assert!(!result.baggage.contains_key(WORKBENCH_BAGGAGE));
        }
        let (left, right) = tokio::join!(left_recorder.finish(), right_recorder.finish());
        left.unwrap();
        right.unwrap();
        for (context, command, own, other) in [
            (left_context, left_command, "left", "right"),
            (right_context, right_command, "right", "left"),
        ] {
            let blocks = store.block_snapshots(context).unwrap();
            assert_eq!(blocks.len(), 2, "{blocks:?}");
            assert_eq!(blocks[1].parent_id, Some(command));
            assert!(blocks[1].content.contains(&format!("+{own}\n")), "{}", blocks[1].content);
            assert!(!blocks[1].content.contains(&format!("+{other}\n")), "{}", blocks[1].content);
        }
        let text = tokio::fs::read_to_string(&file).await.unwrap();
        assert!(text == "initial\nleft\nright\n" || text == "initial\nright\nleft\n", "{text}");
        assert_eq!(tokio::fs::read_to_string(&linked).await.unwrap(), text);
        let uncaptured = left_shell.execute_with_options(
            "echo uncaptured >> shared.txt", ExecuteOptions::default(),
        ).await.unwrap();
        assert!(uncaptured.ok(), "{}", uncaptured.err);
        let current = tokio::fs::metadata(&file).await.unwrap();
        assert_eq!((current.ino(), current.mode()), (original.ino(), original.mode()));
        assert_eq!(tokio::fs::read_to_string(&linked).await.unwrap(), format!("{text}uncaptured\n"));
        assert!(!store.block_snapshots(left_context).unwrap()[1].content.contains("uncaptured"));
    }

    const TP: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
    const TS: &str = "vendor=value";

    #[test]
    fn merge_trace_context_no_ambient_is_noop() {
        // OTel inactive → inject yields empty strings → nothing is touched,
        // including baggage. The execution path must stay a true no-op.
        let opts = merge_trace_context(
            ExecuteOptions::default(),
            String::new(),
            String::new(),
            Some("ctx-123".to_string()),
        );
        assert!(opts.traceparent.is_none());
        assert!(opts.tracestate.is_none());
        assert!(opts.baggage.is_empty());
    }

    #[test]
    fn merge_trace_context_sets_parent_state_and_baggage() {
        let opts = merge_trace_context(
            ExecuteOptions::default(),
            TP.to_string(),
            TS.to_string(),
            Some("ctx-123".to_string()),
        );
        assert_eq!(opts.traceparent.as_deref(), Some(TP));
        assert_eq!(opts.tracestate.as_deref(), Some(TS));
        assert_eq!(opts.baggage.get("kj.context_id").map(String::as_str), Some("ctx-123"));
    }

    #[test]
    fn merge_trace_context_respects_caller_parent() {
        // A caller that already set a traceparent keeps it untouched, and we
        // don't smuggle baggage in behind their back.
        let caller = ExecuteOptions::default().with_traceparent("caller-parent");
        let opts = merge_trace_context(
            caller,
            TP.to_string(),
            TS.to_string(),
            Some("ctx-123".to_string()),
        );
        assert_eq!(opts.traceparent.as_deref(), Some("caller-parent"));
        assert!(opts.tracestate.is_none());
        assert!(opts.baggage.is_empty());
    }

    #[test]
    fn merge_trace_context_empty_tracestate_omitted() {
        // tracestate is meaningless without a parent and absent when the SDK
        // produced none — set the parent, leave tracestate unset.
        let opts = merge_trace_context(
            ExecuteOptions::default(),
            TP.to_string(),
            String::new(),
            None,
        );
        assert_eq!(opts.traceparent.as_deref(), Some(TP));
        assert!(opts.tracestate.is_none());
        assert!(opts.baggage.is_empty());
    }

    #[tokio::test]
    async fn test_embedded_kaish_creation() {
        let blocks = shared_block_store(kaijutsu_types::PrincipalId::system());
        let kernel = test_kernel("test-agent").await;

        let kaish = EmbeddedKaish::new("test-kernel", blocks, kernel, None);
        assert!(kaish.is_ok());

        let kaish = kaish.unwrap();
        assert_eq!(kaish.name(), "test-kernel");
    }

    /// Canary for kaish #367/#368. A command substitution in a NON-LAST
    /// pipeline stage must keep that stage's output; losing it silently at
    /// exit 0 would hand a model an empty string from
    /// `echo $(git rev-parse HEAD) | cut -c1-8`. Fixed in kaish 0.15.0.
    ///
    /// **If this test fails, the kaish dependency has gone backward.** Check
    /// the `kaish-*` versions in the workspace `Cargo.toml`: they must be
    /// 0.15 or later, and a `path` dep pointing at a pre-0.15 worktree
    /// reintroduces the bug with nothing else to signal it. Do not delete or
    /// weaken this assertion to make a downgrade build.
    #[tokio::test]
    async fn command_substitution_survives_a_non_last_pipeline_stage() {
        let blocks = shared_block_store(kaijutsu_types::PrincipalId::system());
        let kernel = test_kernel("test-subst-pipe").await;
        let kaish = EmbeddedKaish::new("test-subst-pipe", blocks, kernel, None).unwrap();

        let result = kaish
            .execute_with_options("echo $(echo sub) | cat", ExecuteOptions::default())
            .await
            .unwrap();
        assert_eq!(
            result.text_out().trim(),
            "sub",
            "a command substitution in a non-last pipeline stage must survive; \
             empty output here means the kaish dependency regressed below 0.15",
        );

        // Quoting did not save it either, and the literal text around the
        // substitution was lost with it — so assert the whole stage survives,
        // not just the substituted part.
        let quoted = kaish
            .execute_with_options("echo \"x:[$(echo C)]\" | cat", ExecuteOptions::default())
            .await
            .unwrap();
        assert_eq!(
            quoted.text_out().trim(),
            "x:[C]",
            "the whole stage's output must survive, not only the substitution",
        );
    }

    /// Canary for kaish #479. `grep` without `-E`/`-F` reads GNU BRE, as
    /// GNU grep 3.12 does: a bare `( ) { } | + ?` is literal, while the
    /// escaped forms (`\(`, `\|`, ...) keep their special meaning. Models
    /// write patterns like `grep 'fn consult('` from GNU habit.
    ///
    /// **If this test fails, the kaish dependency has gone backward.**
    /// Check the `kaish-*` revs in the workspace `Cargo.toml` against
    /// github.com/tobert/kaish PR #479.
    #[tokio::test]
    async fn grep_reads_gnu_bre_by_default() {
        let blocks = shared_block_store(kaijutsu_types::PrincipalId::system());
        let kernel = test_kernel("test-grep-bre").await;
        let kaish = EmbeddedKaish::new("test-grep-bre", blocks, kernel, None).unwrap();

        // A bare `(` is literal in GNU BRE, not an unclosed group.
        let result = kaish
            .execute_with_options(
                "echo 'fn consult(x) {}' | grep 'fn consult('",
                ExecuteOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            result.text_out().trim(),
            "fn consult(x) {}",
            "a bare '(' must be literal in default grep, as in GNU grep 3.12",
        );

        // `\|` still means alternation, escaped, as GNU BRE has always
        // allowed.
        let result = kaish
            .execute_with_options(
                "printf 'onlyfoo\\nonlybar\\nneither\\n' | grep 'foo\\|bar'",
                ExecuteOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            result.text_out().trim(),
            "onlyfoo\nonlybar",
            "escaped alternation \\| must still match, as GNU BRE allows",
        );
    }

    #[tokio::test]
    async fn test_execute_with_options_feeds_stdin() {
        let blocks = shared_block_store(kaijutsu_types::PrincipalId::system());
        let kernel = test_kernel("test-stdin").await;
        let kaish = EmbeddedKaish::new("test-stdin", blocks, kernel, None).unwrap();

        // `cat` with no operands reads stdin; the embedder seam (`with_stdin`)
        // must feed it through, and the trace-context wrapper must not drop it.
        let result = kaish
            .execute_with_options("cat", ExecuteOptions::default().with_stdin("piped-in\n"))
            .await
            .unwrap();
        assert_eq!(
            result.text_out().trim(),
            "piped-in",
            "stdin from ExecuteOptions::with_stdin should reach the first reader",
        );
    }

    /// The kaish surface for init.d-style rc composition: an agent shell does
    /// `ln -s` over the `/config/rc` mount with a host-relative target, and
    /// `cat` through the link returns the *target's* content. This proves
    /// the path is wired end-to-end — kaish `ln`/`cat` builtins →
    /// MountBackend → MountTable → `LocalBackend` — with no rc-specific
    /// shell code. (KaijutsuBackend's `/docs/` block scheme is a separate
    /// thing and keeps its honest "not supported" stub.)
    #[tokio::test]
    async fn ln_s_over_rc_mount_creates_followable_link() {
        let blocks = shared_block_store(kaijutsu_types::PrincipalId::system());
        let kernel = test_kernel("test-ln").await;
        // Mount the production rc shape — an ordinary host directory — over
        // the same block store the shell uses.
        let dir = tempfile::tempdir().unwrap();
        kernel
            .mount(RC_ROOT, crate::vfs::LocalBackend::new(dir.path()))
            .await;
        let kaish = EmbeddedKaish::new("test-ln", blocks, kernel.clone(), None).unwrap();

        let run = |cmd: &'static str| {
            let k = &kaish;
            async move {
                k.execute_with_options(cmd, ExecuteOptions::default())
                    .await
                    .unwrap_or_else(|e| panic!("`{cmd}` failed: {e}"))
            }
        };

        // A shared script body, written once under a `lib` type. A redirect
        // target's parent directory must exist, as in bash.
        let r = run("mkdir -p /config/rc/lib/create /config/rc/coder/create").await;
        assert!(r.ok(), "mkdir -p: {}", r.text_out());
        let r = run("echo shared-body > /config/rc/lib/create/binding.kai").await;
        assert!(r.ok(), "echo>: {}", r.text_out());
        // Compose it into a context type by symlink. `LocalBackend::symlink`
        // writes the target string verbatim as a real host symlink — a
        // host-relative target (what `reseed_rc_files` writes for the
        // embedded seed's own composition) resolves; a VFS-absolute one
        // would not.
        let r = run(
            "ln -s ../../lib/create/binding.kai /config/rc/coder/create/S10-binding.kai",
        )
        .await;
        assert!(r.ok(), "ln -s: {}", r.text_out());
        // `cat` through the link follows to the target's content.
        let r = run("cat /config/rc/coder/create/S10-binding.kai").await;
        assert_eq!(r.text_out().trim(), "shared-body");
        // `readlink` reports the raw target through the VFS directly. Not the
        // kaish `readlink` builtin here: it pre-checks `is_symlink()` via
        // `lstat`, which for `LocalBackend` resolves through `getattr`'s
        // `canonicalize()` — that follows a *resolvable* symlink to its
        // target before lstat-ing it, so it reports "not a symbolic link"
        // for exactly the working links this test cares about
        // (`VfsOps::readlink` itself has no such bug — see its own
        // doc comment; only the `getattr`-based pre-check does).
        use crate::vfs::VfsOps;
        let target = kernel
            .vfs()
            .readlink(std::path::Path::new("/config/rc/coder/create/S10-binding.kai"))
            .await
            .expect("readlink the real host symlink");
        assert_eq!(target.to_string_lossy(), "../../lib/create/binding.kai");
    }

    /// `/v/cas` regression: `is_virtual_path` is purely mount-coverage based,
    /// so an unclaimed `/v/*` path falls through to the embedder's backend and
    /// `ls`/`cat /v/cas/...` through kaish reach a live `CasFs` mount on the
    /// kernel `MountTable`. A kaish that reserved every `/v/*` path for its own
    /// always-empty overlay would silently show nothing (SFTP and `kj cas`
    /// bypass kaish's VFS and would look fine). This pins the behavior so a
    /// kaish bump can't reintroduce the shadow.
    #[tokio::test]
    async fn kaish_ls_and_cat_reach_the_real_cas_mount_at_v_cas() {
        use kaijutsu_cas::{ContentStore, FileStore};
        use tempfile::TempDir;

        let blocks = shared_block_store(kaijutsu_types::PrincipalId::system());
        let kernel = test_kernel("test-cas").await;

        let dir = TempDir::new().unwrap();
        let store = Arc::new(FileStore::at_path(dir.path()));
        let hash = store.store(b"the quick brown fox", "text/plain").unwrap();
        kernel.mount(CAS_ROOT, crate::vfs::CasFs::new(store)).await;

        let kaish = EmbeddedKaish::new("test-cas", blocks, kernel, None).unwrap();
        let run = |cmd: String| {
            let k = &kaish;
            async move {
                k.execute_with_options(&cmd, ExecuteOptions::default())
                    .await
                    .unwrap_or_else(|e| panic!("`{cmd}` failed: {e}"))
            }
        };

        let ls = run(format!("ls {CAS_ROOT}/{}", hash.prefix())).await;
        assert!(
            ls.text_out().contains(&hash.to_string()),
            "ls should list the stored object through kaish, got: {}",
            ls.text_out()
        );

        let cat = run(format!("cat {CAS_ROOT}/{}/{}", hash.prefix(), hash)).await;
        assert_eq!(cat.text_out(), "the quick brown fox");
    }

    /// The shell idioms our rc scripts rely on for **failure detection**, run
    /// through the real embedded kaish.
    ///
    /// This exists because the assistant seat's tick script was written with
    /// `x="$(cmd)" || x="READ-FAIL"` — the obvious idiom, correct in bash, and
    /// **dead code in kaish**: a command-substitution assignment always
    /// reports success, so the `||` branch never runs. That script's only
    /// health signal was built on it, so it could never raise a turn and would
    /// have logged "no turn requested" forever while looking healthy. Nothing
    /// in the suite could see it, because nothing executed the idiom.
    ///
    /// So this pins the working form (`rc=$?` on the next line) AND the broken
    /// one, deliberately asserting kaish's current divergence rather than the
    /// behavior we would prefer. The `||` case is filed with Amy for a scope
    /// call; **if it gets fixed, this test fails** — which is the point. It
    /// should fail loudly and be updated on purpose, not silently start
    /// passing for a new reason.
    ///
    /// Guards `assets/defaults/rc/assistant/tick/S10-checkin.kai`.
    #[tokio::test]
    async fn rc_failure_detection_idioms_behave_as_the_scripts_assume() {
        let blocks = shared_block_store(kaijutsu_types::PrincipalId::system());
        let kernel = test_kernel("test-idioms").await;
        let kaish = EmbeddedKaish::new("test-idioms", blocks, kernel, None).unwrap();
        let run = |cmd: &str| {
            let k = &kaish;
            let cmd = cmd.to_string();
            async move {
                k.execute_with_options(&cmd, ExecuteOptions::default())
                    .await
                    .unwrap_or_else(|e| panic!("`{cmd}` failed: {e}"))
                    .text_out()
                    .to_string()
            }
        };

        // The WORKING idiom: capture rc on the next line and branch on it.
        let out = run(
            r#"v="$(cat /definitely/not/here)"; rc=$?; if [[ "$rc" -ne 0 ]]; then v="READ-FAIL"; fi; echo "[$v]""#,
        )
        .await;
        assert!(
            out.contains("[READ-FAIL]"),
            "rc=$? must detect a failed command substitution — this is the idiom \
             every rc probe depends on; got: {out}"
        );

        // The idiom must NOT false-positive on success.
        let ok = run(
            r#"v="$(echo alive)"; rc=$?; if [[ "$rc" -ne 0 ]]; then v="READ-FAIL"; fi; echo "[$v]""#,
        )
        .await;
        assert!(
            ok.contains("[alive]"),
            "a successful substitution must keep its value; got: {ok}"
        );

        // A bare assignment takes the status of the LAST command substitution
        // performed, or 0 if none (POSIX, verified in bash), so `||` after a
        // failed substitution fires:
        //
        //   false; x=5              rc=0   not stale; no substitution ran
        //   x="$(false)$(true)"     rc=0   \ last wins — decisively NOT
        //   x="$(true)$(false)"     rc=1   / "any failed"
        //   x=$(false) true         rc=0   has a command NAME, so it's that
        //
        // The two middle rows are the easy ones to get wrong.
        //
        // **If this ever asserts `[]`, the kaish dependency moved BACKWARD**
        // (a bare assignment returned success unconditionally). That is a
        // regression signal, not a test to relax.
        let fixed = run(
            r#"v="$(cat /definitely/not/here)" || v="READ-FAIL"; echo "[$v]""#,
        )
        .await;
        assert!(
            fixed.contains("[READ-FAIL]"),
            "`||` after a command-substitution assignment must fire — fixed in the \
             linked kaish. Getting `[]` means the kaish dependency regressed to a \
             version predating the fix. Got: {fixed}"
        );

        // Quiet-hours arithmetic on the UNPADDED hour the script asks
        // for (`date '+%-H'`). Pins the 8/9 would-be-octal boundary.
        let hours = run(
            r#"for h in "3" "8" "14" "22"; do q=0; if [[ "$h" -ge 22 ]] || [[ "$h" -lt 6 ]]; then q=1; fi; echo "$h=$q"; done"#,
        )
        .await;
        for expected in ["3=1", "8=0", "14=0", "22=1"] {
            assert!(
                hours.contains(expected),
                "quiet-hours comparison wrong: expected {expected} in {hours}"
            );
        }

        // The other half, and the reason the script asks for `%-H`: kaish
        // reads no octal and refuses a zero-padded hour as a number rather
        // than guessing. `date '+%H'` into this comparison is a hard error
        // every hour before 10:00. If this stops erroring, kaish changed
        // its numeric parsing — revisit `%-H` in the rc scripts before
        // relaxing anything.
        let padded = kaish
            .execute_with_options(
                r#"h="03"; if [[ "$h" -lt 6 ]]; then echo "quiet"; fi"#,
                ExecuteOptions::default(),
            )
            .await;
        let err = padded.expect_err("a zero-padded hour must not compare numerically");
        let msg = err.to_string();
        assert!(
            msg.contains("leading zero"),
            "expected kaish's leading-zero type error, got: {msg}"
        );
    }

    /// Pin the substitution-guard semantics on which the create/submit rc
    /// scripts place their `|| true` guards — and which S16's comment got
    /// wrong for a while ("a trailing `||` … kaish never fires it"). That
    /// was true of the older linked kaish and was fixed in the build pinned
    /// now (0.18.1, 7630292a); kaibo's DeepSeek review flagged the stale
    /// comment on 2026-10-01, and this test is what keeps the corrected
    /// text honest through the next dependency bump.
    ///
    /// All four rows were verified live in a kernel shell before being
    /// written here. **If an assertion flips, kaish changed `set -e` or
    /// substitution-status semantics** — re-verify the rc guard placements
    /// (`lib/create/S16-handoff.kai`, `S17-predecessor.kai`,
    /// `lib/submit/S10-edge.kai`) against the new behavior instead of
    /// relaxing the test.
    #[tokio::test]
    async fn set_e_substitution_guards_behave_as_rc_scripts_place_them() {
        let blocks = shared_block_store(kaijutsu_types::PrincipalId::system());
        let kernel = test_kernel("test-sete-guards").await;
        let kaish = EmbeddedKaish::new("test-sete-guards", blocks, kernel, None).unwrap();
        let run = |cmd: &str| {
            let k = &kaish;
            let cmd = cmd.to_string();
            async move {
                let r = k
                    .execute_with_options(&cmd, ExecuteOptions::default())
                    .await
                    .unwrap_or_else(|e| panic!("`{cmd}` errored: {e}"));
                (r.code, r.text_out().to_string())
            }
        };

        // 1. A BARE failing substitution under `set -e` aborts the script —
        //    the hazard that forces a guard to exist at all. Unreached echo,
        //    nonzero exit.
        let (code, out) = run(r#"set -e; x="$(false)"; echo NOT-ABORTED"#).await;
        assert_ne!(code, 0, "an unguarded failing substitution must abort under set -e");
        assert!(
            !out.contains("NOT-ABORTED"),
            "the script must stop at the failing substitution, got: {out}"
        );

        // 2. A TRAILING `|| true` on the assignment fires on the pinned
        //    kaish — this is the half S16's comment said "never" happens.
        //    (Mutation-checked 2026-10-01: asserting the pre-fix behavior
        //    fails with code 0, so this row really pins the fix.)
        let (code, out) = run(r#"set -e; x="$(false)" || true; echo REACHED"#).await;
        assert_eq!(code, 0, "a trailing `|| true` must carry the assignment, got code {code}: {out}");
        assert!(out.contains("REACHED"), "the script must continue past the guarded assignment, got: {out}");

        // 3. The guard INSIDE the substitution — the placement every rc
        //    script actually uses — works as before.
        let (code, out) = run(r#"set -e; y="$(false || true)"; echo REACHED"#).await;
        assert_eq!(code, 0, "the inner guard must carry the substitution, got code {code}: {out}");
        assert!(out.contains("REACHED"), "the script must continue with the inner guard, got: {out}");

        // 4. Why inner beats trailing: an assignment's status is the LAST
        //    substitution's (POSIX last-wins), so with two substitutions a
        //    trailing guard misses an earlier failure, while the inner guard
        //    reacts at the failing command itself.
        let (code, out) =
            run(r#"set -e; z="$(false)$(echo tail)" || z="TRAILING-CAUGHT"; echo "[$z]""#).await;
        assert_eq!(code, 0, "the last substitution's success decides: {out}");
        assert!(
            out.contains("[tail]"),
            "`||` must NOT fire when only an earlier substitution failed \
             (last-wins; mutation-checked 2026-10-01 — asserting \
             `[TRAILING-CAUGHT]` here fails); got {out}"
        );
        let (code, out) =
            run(r#"set -e; w="$(false || echo GUARDED)$(echo tail)"; echo "[$w]""#).await;
        assert_eq!(code, 0, "an inner guard keeps the script running: {out}");
        assert!(
            out.contains("[GUARDEDtail]"),
            "the inner guard reacts at the failure point; got {out}"
        );
    }

    /// The external-exec policy end to end: `Allow` + a Local-mounted cwd runs
    /// a real host binary through kaish's subprocess path; `Deny` fails fast
    /// with `command not found` (127) — no PATH, no absolute-path escape.
    /// Linux-shaped by design (the runner/CI are): `/usr/bin/id` is the probe.
    #[tokio::test]
    async fn external_exec_policy_gates_host_subprocesses() {
        let principal = kaijutsu_types::PrincipalId::system();
        let blocks = shared_block_store(principal);
        let kernel = test_kernel("test-exec").await;
        // Real host root so the shell's cwd resolves to a real directory —
        // the same shape as production's read-only "/" mount.
        kernel
            .mount("/", crate::vfs::backends::LocalBackend::read_only("/"))
            .await;

        let mk = |name: &str, exec: ExternalExec| {
            EmbeddedKaish::with_identity(
                name,
                blocks.clone(),
                kernel.clone(),
                Some(std::env::temp_dir()),
                crate::runtime::context_shell::ShellIdentity { requester: principal, performer: principal, reviewer: None, context: ContextId::new(), session: SessionId::new() },
                crate::runtime::context_engine::session_context_map(),
                exec,
                OutputProfile::AGENT,
                |_, _, _| {},
            )
            .unwrap()
        };

        // Allow: absolute path spawns for real.
        let allowed = mk(
            "test-exec-allow",
            ExternalExec::Allow { path: Some("/usr/bin:/bin".to_string()) },
        );
        let r = allowed
            .execute_with_options("/usr/bin/id", ExecuteOptions::default())
            .await
            .unwrap();
        assert!(r.ok(), "Allow + absolute path must spawn: {}", r.err);
        assert!(r.text_out().contains("uid="), "absolute id must execute: {}", r.text_out());

        // Allow + seeded PATH: bare names resolve too.
        let r = allowed
            .execute_with_options("id", ExecuteOptions::default())
            .await
            .unwrap();
        assert!(r.ok(), "Allow + PATH must resolve bare names: {}", r.err);
        assert!(r.text_out().contains("uid="), "bare id must execute: {}", r.text_out());

        // Deny: the same absolute path fails fast as command-not-found.
        let denied = mk("test-exec-deny", ExternalExec::Deny);
        let r = denied
            .execute_with_options("/usr/bin/id", ExecuteOptions::default())
            .await
            .unwrap();
        assert!(!r.ok(), "Deny must refuse external exec");
        assert_eq!(r.code, 127, "fail-fast command-not-found: {}", r.err);
    }

    /// In-place `exec` must refuse cleanly in embedded mode even when
    /// `ExternalExec::Allow` is active, leaving the test process and kernel responsive.
    #[tokio::test]
    async fn embedded_kaish_refuses_in_place_exec_and_stays_responsive() {
        let principal = kaijutsu_types::PrincipalId::system();
        let blocks = shared_block_store(principal);
        let kernel = test_kernel("test-no-in-place-exec").await;
        kernel
            .mount("/", crate::vfs::backends::LocalBackend::read_only("/"))
            .await;

        let shell = EmbeddedKaish::with_identity(
            "test-exec-refuse",
            blocks,
            kernel.clone(),
            Some(std::env::temp_dir()),
            crate::runtime::context_shell::ShellIdentity {
                requester: principal,
                performer: principal,
                reviewer: None,
                context: ContextId::new(),
                session: SessionId::new(),
            },
            crate::runtime::context_engine::session_context_map(),
            ExternalExec::Allow { path: Some("/usr/bin:/bin".to_string()) },
            OutputProfile::AGENT,
            |_, _, _| {},
        )
        .unwrap();

        let refused = shell
            .execute_with_options("exec /bin/true", ExecuteOptions::default())
            .await
            .unwrap();
        assert!(!refused.ok(), "in-place exec must be refused");
        assert_eq!(refused.code, 126, "expected exit 126, got {}: {}", refused.code, refused.err);
        assert!(refused.err.contains("in-place exec"), "unexpected stderr: {}", refused.err);

        // Both the shell and kernel remain alive and responsive afterwards.
        let after = shell
            .execute_with_options("echo alive", ExecuteOptions::default())
            .await
            .unwrap();
        assert!(after.ok(), "shell must remain responsive: {}", after.err);
        assert_eq!(after.text_out().trim(), "alive");
        assert_eq!(kernel.turns_in_flight().len(), 0);
    }

    /// End-to-end Linux delegated-scope verification for Wave 1 confinement.
    /// Run inside a fresh exclusive delegated scope:
    ///   systemd-run --user --scope -p Delegate=yes -- <test-bin> delegated_cgroup_routes --ignored --test-threads=1
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore]
    async fn delegated_cgroup_routes_external_env_and_python_to_exec_and_fails_on_deleted_target() {
        let confinement = kaijutsu_confinement::ConfinementHandle::init(
            kaijutsu_confinement::ConfinementMode::Required,
            kaijutsu_confinement::ExecLimits::default(),
        )
        .expect("init required cgroup v2 confinement in delegated scope");
        let status = confinement.backend_status().clone();
        assert_eq!(status.kind, kaijutsu_confinement::BackendKind::CgroupV2);
        let anchor = std::path::PathBuf::from(status.anchor_path.expect("anchor path"));

        let self_cgroup = std::fs::read_to_string("/proc/self/cgroup").expect("read self cgroup");
        assert!(
            self_cgroup.trim().ends_with("/service"),
            "server/test process must sit in service/, got: {self_cgroup}"
        );

        let principal = kaijutsu_types::PrincipalId::system();
        let blocks = shared_block_store(principal);
        let kernel = Arc::new(
            crate::Kernel::new_ephemeral("test-delegated-confinement")
                .await
                .with_confinement(confinement),
        );
        kernel
            .mount("/", crate::vfs::backends::LocalBackend::read_only("/"))
            .await;

        let mk = |name: &str| {
            EmbeddedKaish::with_identity(
                name,
                blocks.clone(),
                kernel.clone(),
                Some(std::env::temp_dir()),
                crate::runtime::context_shell::ShellIdentity {
                    requester: principal,
                    performer: principal,
                    reviewer: None,
                    context: ContextId::new(),
                    session: SessionId::new(),
                },
                crate::runtime::context_engine::session_context_map(),
                ExternalExec::Allow { path: Some("/usr/bin:/bin".to_string()) },
                OutputProfile::AGENT,
                |_, _, _| {},
            )
        };

        let shell = mk("test-delegated-shell").expect("materialize confined shell");

        // Builtin `cat` runs in-process and observes the server's `service/` cgroup.
        let builtin_cat = shell
            .execute_with_options("cat /proc/self/cgroup", ExecuteOptions::default())
            .await
            .unwrap();
        assert!(builtin_cat.ok(), "builtin cat failed: {}", builtin_cat.err);
        assert!(
            builtin_cat.text_out().trim().ends_with("/service"),
            "in-process builtin cat must observe service/, got: {}",
            builtin_cat.text_out()
        );

        // External binaries (`cat` via absolute path, `env`, and wrapped `python3`)
        // must migrate into `exec/`.
        for cmd in [
            "/usr/bin/cat /proc/self/cgroup",
            "env /usr/bin/cat /proc/self/cgroup",
        ] {
            let r = shell
                .execute_with_options(cmd, ExecuteOptions::default())
                .await
                .unwrap();
            assert!(r.ok(), "{cmd} failed: {}", r.err);
            assert!(
                r.text_out().trim().ends_with("/exec"),
                "{cmd} must run in exec/, got: {}",
                r.text_out()
            );
        }

        if std::path::Path::new("/usr/bin/python3").exists() {
            let r = shell
                .execute_with_options(
                    "python3 -c 'print(open(\"/proc/self/cgroup\").read().strip())'",
                    ExecuteOptions::default(),
                )
                .await
                .unwrap();
            assert!(r.ok(), "python3 failed: {}", r.err);
            assert!(
                r.text_out().trim().ends_with("/exec"),
                "wrapped python3 must run in exec/, got: {}",
                r.text_out()
            );
        }

        let self_cgroup_after = std::fs::read_to_string("/proc/self/cgroup").expect("re-read self cgroup");
        assert!(
            self_cgroup_after.trim().ends_with("/service"),
            "parent must remain in service/, got: {self_cgroup_after}"
        );

        // Removing the empty exec/ leaf must make the next launch fail loudly,
        // never falling back unconfined.
        let exec_dir = anchor.join("exec");
        std::fs::remove_dir(&exec_dir).expect("remove empty exec/ leaf");
        let err = match mk("test-deleted-exec-leaf") {
            Ok(_) => panic!("deleted exec/cgroup.procs must fail shell launch loudly"),
            Err(e) => e,
        };
        let msg = format!("{err:#}");
        assert!(
            msg.contains("cgroup.procs") || msg.contains("exec"),
            "unexpected error for deleted exec leaf: {msg}"
        );
    }

    /// A model shell that prints a lot keeps the real `$?`, reads a head and
    /// tail preview, and can recover every byte from `/v/cas`.
    ///
    /// A preview that cannot cut on line ends (one long line) names the
    /// bytes it left out; a failed store leaves no command to run.
    #[test]
    fn a_cut_names_bytes_without_line_ends_and_no_command_without_a_store() {
        let line = "x".repeat(PREVIEW_LIMIT_BYTES * 2);
        let stored = Ok("/v/cas/ab/abc".to_string());
        let preview = cut_preview(&line, "output", &stored, false, PreviewLimit::DEFAULT);
        let cut = line.len() - PREVIEW_HEAD_BYTES - PREVIEW_TAIL_BYTES;
        assert!(
            preview.contains(&format!("\n[cut: bytes {}-{}, {cut} bytes]\n", PREVIEW_HEAD_BYTES + 1, PREVIEW_HEAD_BYTES + cut)),
            "{}",
            &preview[PREVIEW_HEAD_BYTES..PREVIEW_HEAD_BYTES + 80]
        );
        assert!(preview.ends_with(&format!(
            "\n[output truncated: {} bytes, 1 line, over the {PREVIEW_LIMIT_BYTES}-byte limit; the full output is at /v/cas/ab/abc]",
            line.len()
        )));

        let text: String = (1..=12000).map(|n| format!("{n}\n")).collect();
        let failed = cut_preview(&text, "stderr", &Err("disk full".into()), false, PreviewLimit::DEFAULT);
        let marker = failed.lines().find(|l| l.starts_with("[cut: ")).unwrap();
        assert!(marker.starts_with("[cut: lines ") && !marker.contains("sed"), "{marker}");
        assert!(failed.ends_with(&format!("over the {PREVIEW_LIMIT_BYTES}-byte limit; storing the full stderr failed: disk full]")), "{failed}");
    }

    /// The Agent profile caps only what the model reads: kaish runs under the
    /// internal ceiling, so `$?` inside the script is the command's own exit,
    /// and the kernel stores the full output in CAS and names its path in the
    /// preview. The Internal half is the control: rc, hook, and editor shells
    /// read the output verbatim.
    #[tokio::test]
    async fn agent_profile_previews_large_output_and_keeps_all_of_it_in_cas() {
        let principal = kaijutsu_types::PrincipalId::system();
        let blocks = shared_block_store(principal);
        let kernel = test_kernel("test-outlimit").await;
        kernel.mount(CAS_ROOT, crate::vfs::CasFs::new(kernel.cas().clone())).await;

        let mk = |name: &str, profile: OutputProfile| {
            EmbeddedKaish::with_identity(
                name,
                blocks.clone(),
                kernel.clone(),
                Some(std::env::temp_dir()),
                crate::runtime::context_shell::ShellIdentity { requester: principal, performer: principal, reviewer: None, context: ContextId::new(), session: SessionId::new() },
                crate::runtime::context_engine::session_context_map(),
                ExternalExec::Deny,
                profile,
                |_, _, _| {},
            )
            .unwrap()
        };

        // Output from a kaish builtin, so this is the shell's own
        // captured-output path and nothing else. ~23 KB is a typical source
        // read or test summary and reaches the model whole; ~65 KB is cut.
        const BIG: &str = "seq 1 12000; echo \"status=$?\"";
        const READ: &str = "seq 1 5000; echo \"status=$?\"";

        let agent = mk("test-outlimit-agent", OutputProfile::AGENT);
        let r = agent.execute_with_options(READ, ExecuteOptions::default()).await.unwrap();
        assert!(!r.did_spill, "control: a {}-byte read is under the preview limit", r.text_out().len());
        assert!(r.text_out().starts_with("1\n") && r.text_out().ends_with("4999\n5000\nstatus=0\n"), "the read is whole");

        let r = agent.execute_with_options(BIG, ExecuteOptions::default()).await.unwrap();
        let text = r.text_out().into_owned();
        assert!(r.did_spill, "a previewed result reports the cut");
        assert_eq!((r.code, r.original_code), (0, None), "the real exit, not kaish's spill remap");
        assert!(text.len() < PREVIEW_LIMIT_BYTES, "the model reads a preview, not {} bytes", text.len());
        assert!(text.starts_with("1\n2\n3\n"), "the preview keeps the head: {text}");
        assert!(text.contains("status=0"), "the script's own $? is real, and the tail keeps it: {text}");
        let full = format!("{}status=0\n", (1..=12000).map(|n| format!("{n}\n")).collect::<String>());
        let fact = format!(
            "[output truncated: {} bytes, 12001 lines, over the {PREVIEW_LIMIT_BYTES}-byte limit; the full output is at {CAS_ROOT}/",
            full.len()
        );
        let at = text.find(&fact).unwrap_or_else(|| panic!("the preview names its CAS path: {text}"));
        let path = text[at + fact.len() - CAS_ROOT.len() - 1..].trim_end().trim_end_matches(']').to_string();

        // The cut marker's own command prints exactly the lines it left out.
        let marker = text.lines().find(|l| l.starts_with("[cut: lines ")).unwrap_or_else(|| panic!("a cut marker: {text}"));
        let command = marker.split_once("; ").unwrap().1.trim_end_matches(']');
        assert!(command.ends_with(&path), "the command reads the stored output: {marker}");
        let middle = agent.execute_with_options(command, ExecuteOptions::default()).await.unwrap();
        let (head, rest) = text.split_once(&format!("{marker}\n")).unwrap();
        let tail = &rest[..rest.rfind("\n[output truncated").unwrap() + 1];
        assert_eq!(
            format!("{head}{}{tail}", middle.text_out()),
            full,
            "the head, the lines `{command}` prints, and the tail make the whole output"
        );

        let back = agent.execute_with_options(&format!("grep '^7000$' {path}"), ExecuteOptions::default()).await.unwrap();
        assert_eq!(back.text_out(), "7000\n", "the model can search the stored output at {path}: {}", back.err);
        let hash = path.rsplit('/').next().unwrap();
        use kaijutsu_cas::ContentStore;
        let stored = kernel.cas().retrieve(&hash.parse().unwrap()).unwrap().expect("stored in CAS");
        assert_eq!(stored, full.as_bytes(), "CAS holds every byte the command printed");

        // `seq` last: its structured data would carry every line past the cut.
        let r = agent.execute_with_options("seq 1 12000", ExecuteOptions::default()).await.unwrap();
        assert!(r.did_spill);
        assert!(
            r.data.is_none() && r.output().is_none(),
            "a preview carries no structured copy of the output it cut; CAS holds the whole"
        );

        let internal = mk("test-outlimit-internal", OutputProfile::Internal);
        let r = internal.execute_with_options(BIG, ExecuteOptions::default()).await.unwrap();
        assert!(!r.did_spill);
        assert_eq!(r.text_out(), full, "Internal output is verbatim: the editor splices it into a document");
    }

    /// `$HOME` and `~` must give the SAME answer, and it must be non-empty.
    /// kaish reads both from the session scope's `HOME` (never the host env), so
    /// an unseeded shell has `$HOME` empty *and* `~` left literal — `$HOME/path`
    /// then silently resolves wrong while `~/path` also fails. Seeding `HOME` at
    /// materialization makes the two agree by construction. Runs against the
    /// default `EmbeddedKaish::new` (a Deny, non-read-only shell) to prove the
    /// seeding is unconditional, not gated on the exec grant.
    #[tokio::test]
    async fn home_var_and_tilde_agree() {
        let blocks = shared_block_store(kaijutsu_types::PrincipalId::system());
        let kernel = test_kernel("test-home").await;
        let kaish = EmbeddedKaish::new("test-home", blocks, kernel, None).unwrap();

        let home = kaish
            .execute_with_options("echo $HOME", ExecuteOptions::default())
            .await
            .unwrap();
        let home = home.text_out().trim().to_string();
        assert!(
            !home.is_empty(),
            "$HOME must be seeded (non-empty) in the materialized shell",
        );

        let tilde = kaish
            .execute_with_options("echo ~", ExecuteOptions::default())
            .await
            .unwrap();
        assert_eq!(
            tilde.text_out().trim(),
            home,
            "`~` must expand to exactly $HOME — the variable and the tilde must agree",
        );

        // The concrete failure the seeding fixes: `~/sub` must root at the seeded
        // HOME (kaish rejects `$HOME/sub` token-pasting, so the bare tilde word
        // is the surface a user actually types).
        let tilde_sub = kaish
            .execute_with_options("echo ~/sub", ExecuteOptions::default())
            .await
            .unwrap();
        assert_eq!(
            tilde_sub.text_out().trim(),
            format!("{home}/sub"),
            "`~/sub` must root at the seeded HOME",
        );
    }

    #[tokio::test]
    async fn captured_exports_preserve_names_that_resemble_temporary_variables() {
        use kaish_kernel::ast::Value;
        let blocks = shared_block_store(kaijutsu_types::PrincipalId::system());
        let kaish = EmbeddedKaish::new("env-name-collision", blocks,
            test_kernel("env-name-collision").await, None).unwrap();
        let names = ["__kj_env_0__", "__kj_env_1__", "PLAIN"];
        let rows: Vec<_> = names.iter().enumerate().map(|(i, name)| crate::kernel_db::ContextEnvRow {
            context_id: ContextId::new(), key: (*name).into(), value: format!("value {i} '$HOME\n"),
        }).collect();
        kaish.export_env_vars(&rows).await.unwrap();
        for row in &rows {
            assert_eq!(kaish.get_var(&row.key).await, Some(Value::String(row.value.clone())),
                "durable export {} was lost with the temporary overlay", row.key);
        }
        let restored = [
            approval_ledger::types::AskEnvRow { seq: 0, name: "__kj_ask_env_1__".into(), value: None },
            approval_ledger::types::AskEnvRow { seq: 1, name: "PLAIN".into(), value: Some("approved ' $value\n".into()) },
            approval_ledger::types::AskEnvRow { seq: 2, name: "__kj_ask_env_2__".into(), value: Some("keep this".into()) },
            approval_ledger::types::AskEnvRow { seq: 3, name: "__kj_env_2__".into(), value: None },
            approval_ledger::types::AskEnvRow { seq: 4, name: "__kj_env_3__".into(), value: Some("also keep this".into()) },
        ];
        kaish.set_var("__kj_ask_env_1__", Value::String("later value".into())).await;
        kaish.apply_ask_env(&restored).await.unwrap();
        for row in &restored {
            assert_eq!(kaish.get_var(&row.name).await, row.value.clone().map(Value::String),
                "approved export {} collided with a restore temporary", row.name);
        }
        let exports = kaish.exported_vars().await;
        for row in rows.iter().filter(|row| row.key != "PLAIN") {
            assert!(exports.contains(&(row.key.clone(), row.value.clone())));
        }
        assert!(exports.contains(&("PLAIN".into(), "approved ' $value\n".into())));
        assert!(!exports.iter().any(|(name, _)| name == "__kj_ask_env_1__"));
        let invalid = [
            approval_ledger::types::AskEnvRow { seq: 0, name: "PLAIN".into(), value: Some("must not apply".into()) },
            approval_ledger::types::AskEnvRow { seq: 1, name: "bad;name".into(), value: None },
        ];
        assert!(kaish.apply_ask_env(&invalid).await.unwrap_err().to_string().contains("not a valid identifier"));
        assert_eq!(kaish.get_var("PLAIN").await, Some(Value::String("approved ' $value\n".into())),
            "validate the whole capture before applying any entry");
        let duplicate = [
            approval_ledger::types::AskEnvRow { seq: 0, name: "PLAIN".into(), value: Some("first".into()) },
            approval_ledger::types::AskEnvRow { seq: 1, name: "PLAIN".into(), value: Some("second".into()) },
        ];
        assert!(kaish.apply_ask_env(&duplicate).await.unwrap_err().to_string().contains("duplicate"));
        assert_eq!(kaish.get_var("PLAIN").await, Some(Value::String("approved ' $value\n".into())),
            "ambiguous capture must not change the environment");
    }

    #[tokio::test]
    async fn test_embedded_kaish_variables() {
        let blocks = shared_block_store(kaijutsu_types::PrincipalId::system());
        let kernel = test_kernel("test-vars").await;
        let kaish = EmbeddedKaish::new("test-vars", blocks, kernel, None).unwrap();

        // Set and get a variable
        kaish
            .set_var("X", kaish_kernel::ast::Value::String("hello".into()))
            .await;
        let val = kaish.get_var("X").await;
        assert!(val.is_some());

        match val.unwrap() {
            kaish_kernel::ast::Value::String(s) => assert_eq!(s, "hello"),
            _ => panic!("Expected String value"),
        }
    }

    #[tokio::test]
    async fn test_named_config_cwd_is_home() {
        let blocks = shared_block_store(kaijutsu_types::PrincipalId::system());
        let kernel = test_kernel("test-cwd-home").await;
        let kaish = EmbeddedKaish::new("test-cwd-home", blocks, kernel, None).unwrap();

        let cwd = kaish.cwd().await;
        // With no project root the shell starts in `no_cwd_dir()`, which
        // follows the process cwd; just verify it's a real existing directory.
        assert!(
            cwd.is_dir(),
            "cwd should be an existing directory, got {:?}",
            cwd
        );
        assert!(cwd.is_absolute(), "cwd should be absolute, got {:?}", cwd);
    }

    /// `timeout` (a kaish builtin) dispatches its inner command through
    /// `ctx.dispatcher`, which comes from `kaish_kernel::Kernel::dispatcher()`
    /// — populated only when the kernel is wrapped via `into_arc()`. A bare
    /// `Kernel` (no `into_arc`) makes `dispatcher()` return `None`, and
    /// `timeout` refuses with "no dispatcher available". This pins that
    /// `EmbeddedKaish` wraps its kaish kernel in `Arc` via `into_arc()` so
    /// `timeout` (and anything else needing `ctx.dispatcher`) works.
    #[tokio::test]
    async fn timeout_builtin_dispatches_through_the_wrapped_kernel() {
        let blocks = shared_block_store(kaijutsu_types::PrincipalId::system());
        let kernel = test_kernel("test-timeout").await;
        let kaish = EmbeddedKaish::new("test-timeout", blocks, kernel, None).unwrap();

        let r = kaish
            .execute_with_options("timeout 5 echo hi", ExecuteOptions::default())
            .await
            .unwrap_or_else(|e| panic!("`timeout 5 echo hi` failed: {e}"));
        assert_eq!(r.code, 0, "timeout wrapping a builtin must succeed: {}", r.err);
        assert_eq!(r.text_out(), "hi\n", "stdout should be the wrapped command's output");

        // An expiring timeout: `sleep` is a kaish builtin (no host subprocess),
        // so this stays within the read-only-shell-safe surface. Observed exit
        // code is reported rather than assumed.
        let r = kaish
            .execute_with_options("timeout 1 sleep 5", ExecuteOptions::default())
            .await
            .unwrap_or_else(|e| panic!("`timeout 1 sleep 5` failed: {e}"));
        assert_eq!(r.code, 124, "an expired timeout should report exit 124, got: {r:?}");
    }

    /// Probe: does a `&` background job need the TOP-LEVEL kernel wrapped via
    /// `into_arc()`, or does it work regardless because `execute_background`
    /// forks (`fork_inner` always ends with `fork.into_arc()` on the fork
    /// itself — kaish kernel.rs `fork_inner`/`execute_background`, ~1470 and
    /// ~3586) and the background task's `ctx.dispatcher` is taken from the
    /// FORK's own `dispatcher()`, not the parent's? A forked kernel's
    /// dispatcher is legitimately `None` immediately after `fork()`/`fork_attached()`
    /// (repopulated lazily on first dispatch) — this test does not assert an
    /// "always Some" invariant anywhere, only the observable behavior of
    /// `&` + `wait` end to end, builtins only (no host subprocess).
    ///
    /// Observed: this passes identically whether or not the parent kernel
    /// itself is wrapped via `into_arc()` — the background job's own fork
    /// wraps itself independently of the parent, so `&` jobs (including one
    /// wrapped in `timeout`) do not depend on the parent's dispatcher.
    #[tokio::test]
    async fn background_jobs_of_builtins_complete_and_report_through_wait() {
        let blocks = shared_block_store(kaijutsu_types::PrincipalId::system());
        let kernel = test_kernel("test-bg-jobs").await;
        let kaish = EmbeddedKaish::new("test-bg-jobs", blocks, kernel, None).unwrap();

        // Plain builtin background job.
        let r = kaish
            .execute_with_options("sleep 0.1 &", ExecuteOptions::default())
            .await
            .unwrap_or_else(|e| panic!("`sleep 0.1 &` failed: {e}"));
        assert!(r.ok(), "backgrounding a builtin should succeed: {}", r.err);
        assert!(r.err.contains("[1]"), "job announcement rides stderr: {:?}", r.err);

        let r = kaish
            .execute_with_options("wait", ExecuteOptions::default())
            .await
            .unwrap_or_else(|e| panic!("`wait` failed: {e}"));
        assert!(r.ok(), "wait on a completed builtin job should succeed: code={} err={} out={}",
            r.code, r.err, r.text_out());
        assert!(r.text_out().contains("[1] Done"),
            "expected wait to report job 1 done, got: {}", r.text_out());

        // `timeout` wrapping a builtin, itself backgrounded — exercises the
        // fork's own dispatcher, not the parent's.
        let r = kaish
            .execute_with_options("timeout 5 echo hi &", ExecuteOptions::default())
            .await
            .unwrap_or_else(|e| panic!("`timeout 5 echo hi &` failed: {e}"));
        assert!(r.ok(), "backgrounding a timeout-wrapped builtin should succeed: {}", r.err);
        assert!(r.err.contains("[2]"), "job announcement rides stderr: {:?}", r.err);

        let r = kaish
            .execute_with_options("wait 2", ExecuteOptions::default())
            .await
            .unwrap_or_else(|e| panic!("`wait 2` failed: {e}"));
        assert!(r.ok(), "wait on the backgrounded timeout job should succeed: code={} err={} out={}",
            r.code, r.err, r.text_out());
        assert!(r.text_out().contains("[2] Done"),
            "expected wait to report job 2 done (timeout must have found its \
             dispatcher via the FORK's own into_arc, not the parent's), got: {}",
            r.text_out());
    }

    #[tokio::test]
    async fn test_mcp_config_cwd_is_project_root() {
        let tmp = tempfile::tempdir().unwrap();
        let blocks = shared_block_store(kaijutsu_types::PrincipalId::system());
        let kernel = test_kernel("test-cwd-project").await;
        let kaish = EmbeddedKaish::new(
            "test-cwd-project",
            blocks,
            kernel,
            Some(tmp.path().to_path_buf()),
        )
        .unwrap();

        let cwd = kaish.cwd().await;
        // Canonicalize both to handle symlinks (e.g., /tmp → /private/tmp on macOS)
        let expected = tmp
            .path()
            .canonicalize()
            .unwrap_or_else(|_| tmp.path().to_path_buf());
        let actual = cwd.canonicalize().unwrap_or(cwd.clone());
        assert_eq!(actual, expected, "cwd should be project root");
    }


    /// A builtin recursive walk that starts above an unlisted path never
    /// reaches it, and naming the path still does. The live failure was
    /// `grep -r PATTERN /` reading `/proc/<pid>/pagemap` whole, which grew
    /// until the kernel was killed for memory (`docs/issues.md`). Falsified by
    /// dropping the filter in `MountTable::readdir`.
    #[tokio::test]
    async fn a_recursive_walk_from_above_skips_an_unlisted_path() {
        let principal = kaijutsu_types::PrincipalId::system();
        let blocks = shared_block_store(principal);
        let kernel = test_kernel("test-unlisted-walk").await;
        let root = tempfile::TempDir::new().unwrap();
        for sub in ["proc/self", "usr"] {
            std::fs::create_dir_all(root.path().join(sub)).unwrap();
        }
        std::fs::write(root.path().join("proc/self/status"), "NEEDLE\n").unwrap();
        std::fs::write(root.path().join("usr/notes"), "NEEDLE\n").unwrap();
        kernel
            .mount("/", crate::vfs::backends::LocalBackend::read_only(root.path()))
            .await;
        assert!(kernel.vfs().unlist("/proc").await);

        let shell = EmbeddedKaish::with_identity(
            "test-unlisted-walk",
            blocks,
            kernel.clone(),
            Some(PathBuf::from("/")),
            crate::runtime::context_shell::ShellIdentity { requester: principal, performer: principal, reviewer: None, context: ContextId::new(), session: SessionId::new() },
            crate::runtime::context_engine::session_context_map(),
            ExternalExec::Deny,
            OutputProfile::AGENT,
            |_, _, _| {},
        )
        .unwrap();
        let run = |cmd: &'static str| {
            let shell = &shell;
            async move {
                let r = shell.execute_with_options(cmd, ExecuteOptions::default()).await.unwrap();
                (r.code, r.text_out().to_string())
            }
        };

        let (code, out) = run("grep -rl NEEDLE /").await;
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("/usr/notes"), "the walk reaches listed trees: {out}");
        assert!(!out.contains("proc"), "the walk from / must not enter /proc: {out}");

        let (code, out) = run("ls /").await;
        assert_eq!(code, 0, "{out}");
        assert!(!out.lines().any(|l| l.trim() == "proc"), "`ls /` leaves /proc out: {out}");

        let (code, out) = run("grep -rl NEEDLE /proc").await;
        assert_eq!(code, 0, "naming /proc still walks it: {out}");
        assert!(out.contains("/proc/self/status"), "{out}");

        let (code, out) = run("ls /proc/self").await;
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("status"), "{out}");
    }

    /// A recursive walk from `/` walks through host workspace mounts and
    /// stops at the kernel's own trees (`docs/mounts.md`, "Where a walk
    /// stops"), saying once which mounts it skipped. Naming a kernel tree
    /// walks it; `--cross-mounts` crosses.
    #[tokio::test]
    async fn a_walk_from_root_enters_workspace_mounts_and_stops_at_kernel_trees() {
        let principal = kaijutsu_types::PrincipalId::system();
        let blocks = shared_block_store(principal);
        let kernel = test_kernel("test-walk-boundaries").await;
        let root = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(root.path().join("usr")).unwrap();
        std::fs::write(root.path().join("usr/notes"), "NEEDLE\n").unwrap();
        let app = tempfile::TempDir::new().unwrap();
        std::fs::write(app.path().join("main.rs"), "NEEDLE\n").unwrap();
        let rc = tempfile::TempDir::new().unwrap();
        std::fs::write(rc.path().join("S00.kai"), "NEEDLE\n").unwrap();
        kernel
            .mount("/", crate::vfs::backends::LocalBackend::read_only(root.path()))
            .await;
        kernel.mount("/app", crate::vfs::backends::LocalBackend::new(app.path())).await;
        kernel.mount("/config/rc", crate::vfs::backends::LocalBackend::new(rc.path())).await;
        kernel.mount("/r", crate::vfs::backends::MemoryBackend::new()).await;

        let shell = EmbeddedKaish::with_identity(
            "test-walk-boundaries",
            blocks,
            kernel.clone(),
            Some(PathBuf::from("/")),
            crate::runtime::context_shell::ShellIdentity { requester: principal, performer: principal, reviewer: None, context: ContextId::new(), session: SessionId::new() },
            crate::runtime::context_engine::session_context_map(),
            ExternalExec::Deny,
            OutputProfile::AGENT,
            |_, _, _| {},
        )
        .unwrap();
        let run = |cmd: &'static str| {
            let shell = &shell;
            async move {
                let r = shell.execute_with_options(cmd, ExecuteOptions::default()).await.unwrap();
                (r.code, r.text_out().to_string(), r.err.clone())
            }
        };
        let (code, _, err) = run("mkdir -p /r/laptop && echo NEEDLE > /r/laptop/share.txt").await;
        assert_eq!(code, 0, "{err}");

        let (code, out, err) = run("grep -rl NEEDLE /").await;
        assert_eq!(code, 0, "{out} {err}");
        assert!(out.contains("/app/main.rs"), "the walk enters a workspace mount: {out}");
        assert!(out.contains("/usr/notes"), "{out}");
        assert!(!out.contains("/config/"), "the walk from / must not enter /config: {out}");
        assert!(!out.contains("/r/"), "the walk from / must not enter /r: {out}");
        assert_eq!(err.lines().count(), 1, "one note per walk: {err}");
        assert!(err.starts_with("grep: skipped mounts "), "{err}");
        for skipped in ["/config", "/r", "/v"] {
            assert!(err.split_whitespace().any(|word| word == skipped), "{skipped} not named: {err}");
        }
        assert!(err.contains("--cross-mounts"), "{err}");

        let (code, out, err) = run("grep -rl NEEDLE /r").await;
        assert_eq!(code, 0, "naming /r walks it: {out} {err}");
        assert!(out.contains("/r/laptop/share.txt"), "{out}");
        assert_eq!(err, "", "a named tree skips nothing");

        let (code, out, err) = run("grep -rl --cross-mounts NEEDLE /").await;
        assert_eq!(code, 0, "{out} {err}");
        assert!(out.contains("/r/laptop/share.txt"), "{out}");
        assert!(out.contains("/config/rc/S00.kai"), "{out}");
    }

    /// `ls -l` on a host mount prints the host's link count, numeric owner
    /// and group, a `total` line, and `link -> target` for a symlink. On a
    /// memory mount, which tracks none
    /// of those, it prints `?` and no `total` line.
    #[tokio::test]
    async fn ls_long_prints_host_owners_and_question_marks_for_untracked_fields() {
        use std::os::unix::fs::MetadataExt;

        let principal = kaijutsu_types::PrincipalId::system();
        let blocks = shared_block_store(principal);
        let kernel = test_kernel("test-ls-long").await;
        let host = tempfile::TempDir::new().unwrap();
        std::fs::write(host.path().join("a.txt"), "hello\n").unwrap();
        std::fs::hard_link(host.path().join("a.txt"), host.path().join("b.txt")).unwrap();
        std::os::unix::fs::symlink("a.txt", host.path().join("link")).unwrap();
        let meta = std::fs::metadata(host.path().join("a.txt")).unwrap();
        kernel.mount("/host", crate::vfs::backends::LocalBackend::new(host.path())).await;
        kernel.mount("/mem", crate::vfs::backends::MemoryBackend::new()).await;

        let shell = EmbeddedKaish::with_identity(
            "test-ls-long",
            blocks,
            kernel.clone(),
            Some(PathBuf::from("/")),
            crate::runtime::context_shell::ShellIdentity { requester: principal, performer: principal, reviewer: None, context: ContextId::new(), session: SessionId::new() },
            crate::runtime::context_engine::session_context_map(),
            ExternalExec::Deny,
            OutputProfile::AGENT,
            |_, _, _| {},
        )
        .unwrap();
        let run = |cmd: &'static str| {
            let shell = &shell;
            async move {
                let r = shell.execute_with_options(cmd, ExecuteOptions::default()).await.unwrap();
                assert_eq!(r.code, 0, "{cmd}: {}", r.err);
                r.text_out().to_string()
            }
        };
        let fields = |out: &str, name: &str| -> Vec<String> {
            let line = out.lines().find(|l| l.ends_with(&format!(" {name}"))).unwrap_or_else(|| panic!("no {name} row: {out}"));
            line.split_whitespace().map(str::to_string).collect()
        };

        let out = run("ls -l /host").await;
        assert!(out.starts_with("total "), "every host entry reports blocks: {out}");
        let (uid, gid) = (meta.uid().to_string(), meta.gid().to_string());
        assert_eq!(fields(&out, "a.txt")[1..5], ["2", uid.as_str(), gid.as_str(), "6"], "{out}");
        assert!(out.lines().any(|l| l.starts_with('l') && l.ends_with(" link -> a.txt")), "a symlink names its target: {out}");
        assert!(run("ls /host").await.lines().any(|l| l == "link"), "plain ls prints a symlink's bare name");

        run("echo hello > /mem/m.txt").await;
        let out = run("ls -l /mem").await;
        assert!(!out.contains("total"), "a memory mount reports no blocks: {out}");
        assert_eq!(fields(&out, "m.txt")[1..5], ["?", "?", "?", "6"], "{out}");
    }

    /// A builtin's write under the read-only host root says which mount
    /// refused it and lists the writable mounts, so one refusal maps the
    /// boundary. `docs/mounts.md`, "When a write is refused".
    #[tokio::test]
    async fn a_builtin_write_under_the_read_only_root_lists_the_writable_mounts() {
        let principal = kaijutsu_types::PrincipalId::system();
        let blocks = shared_block_store(principal);
        let kernel = test_kernel("test-read-only-refusal").await;
        let root = tempfile::TempDir::new().unwrap();
        let app = tempfile::TempDir::new().unwrap();
        std::fs::write(app.path().join("hook"), "#!/bin/sh\n").unwrap();
        kernel
            .mount("/", crate::vfs::backends::LocalBackend::read_only(root.path()))
            .await;
        kernel.mount("/app", crate::vfs::backends::LocalBackend::new(app.path())).await;
        kernel.mount("/tmp", crate::vfs::backends::MemoryBackend::new()).await;

        let shell = EmbeddedKaish::with_identity(
            "test-read-only-refusal",
            blocks,
            kernel.clone(),
            Some(PathBuf::from("/app")),
            crate::runtime::context_shell::ShellIdentity { requester: principal, performer: principal, reviewer: None, context: ContextId::new(), session: SessionId::new() },
            crate::runtime::context_engine::session_context_map(),
            ExternalExec::Deny,
            OutputProfile::AGENT,
            |_, _, _| {},
        )
        .unwrap();
        let run = |cmd: &'static str| {
            let shell = &shell;
            async move {
                let r = shell.execute_with_options(cmd, ExecuteOptions::default()).await.unwrap();
                (r.code, r.err.clone())
            }
        };
        let table = "kaijutsu mounts / read-only. Writable mounts are marked rw:\n\
                     \x20 /     ro  host\n\
                     \x20 /app  rw  host\n\
                     \x20 /tmp  rw  memory";

        let (code, err) = run("touch /git/x").await;
        assert_ne!(code, 0, "{err}");
        assert_eq!(err.trim_end(), format!("touch: /git/x: invalid operation: {table}"));

        // A redirect into a missing directory is refused by kaish first, with
        // its own `mkdir -p` advice; one into an existing directory reaches
        // the mount.
        std::fs::create_dir(root.path().join("etc")).unwrap();
        for cmd in ["mkdir -p /git/server/hooks", "echo hi > /etc/x", "cp /app/hook /etc/hook"] {
            let (code, err) = run(cmd).await;
            assert_ne!(code, 0, "{cmd}: {err}");
            assert!(err.contains(table), "{cmd}: {err}");
        }
        assert!(!root.path().join("git").exists(), "nothing was created on the host");
        assert!(!root.path().join("etc/x").exists() && !root.path().join("etc/hook").exists());

        let (code, err) = run("touch /app/new && mkdir -p /app/a/b && echo hi > /tmp/x").await;
        assert_eq!(code, 0, "writes to the writable mounts still succeed: {err}");
        assert!(app.path().join("new").exists());
        assert!(app.path().join("a/b").is_dir());
    }
}
