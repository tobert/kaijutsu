//! Contextual kaish construction shared by command, rc, hook, and editor callers.
//!
//! Each invocation gets isolated scope and session tracking, seeded from durable
//! cwd and environment. Callers own write-back policy; `kj context set` writes
//! durable state explicitly. Kaish jobs share the context's job manager and can
//! outlive the invocation. See `docs/shell-envelope.md`.

use std::sync::Arc;

use anyhow::Result;
use kaijutsu_types::{ContextId, PrincipalId, SessionId};

use crate::invocation::ConsoleVerbScope;
use crate::kj::KjDispatcher;
use crate::rc::RcAuthority;
use super::context_engine::SessionContextMap;
use super::embedded_kaish::{EmbeddedKaish, OutputProfile, ShellMode, ShellSpec};

/// Identity captured before execution; context switches do not change the performer.
#[derive(Clone, Copy, Debug)]
pub struct ShellIdentity {
    pub requester: PrincipalId,
    pub performer: PrincipalId,
    pub reviewer: Option<PrincipalId>,
    pub context: ContextId,
    pub session: SessionId,
}

/// Execution profiles distinguish output consumers from lifecycle authority.
pub enum ShellPolicy {
    /// Context loadout controls host execution; output uses the agent limit.
    Agent,
    /// [`Self::Agent`] for the source of an ask a reviewer allowed. Each `kj`
    /// statement its plan contained runs as confirmed: an approval is a
    /// stronger confirmation than `--confirm` (`docs/character.md`, "Gate").
    Approved(crate::runtime::kj_builtin::ApprovedKj),
    /// Editor and kernel probe output uses the internal limit, without rc authority.
    Internal,
    /// [`Self::Internal`] for a hook body. A hook guards the call it runs
    /// in, so the context's stored variables choose none of its programs.
    Hook,
    /// Shared file/state writes, host execution, MCP calls, and network tools
    /// are refused. Only classified `kj` reads and local shell operations run.
    ReadOnly,
    /// Only lifecycle orchestration can supply the authority to widen a loadout.
    Rc(RcAuthority),
}

/// The context cwd disappeared. Recovery is already persisted; the call
/// must return this error rather than run or open an ask in the new cwd.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct RemovedContextCwd(String);

/// Source of the working directory, independent of output and execution policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellCwd {
    /// Restore the current context's durable cwd; an unset cwd keeps the default.
    Context,
    /// Restore the approval's captured cwd, including its explicitly unset state.
    Captured(Option<std::path::PathBuf>),
}

/// Inputs shared by contextual construction and approval capture.
pub(crate) struct ContextShellInputs {
    pub cwd: Option<std::path::PathBuf>,
    pub exports: Vec<crate::kernel_db::ContextEnvRow>,
    pub external_exec: super::embedded_kaish::ExternalExec,
    /// The context's `context_egress` rows (`docs/character-authority.md`), handed to
    /// `curl_tool` so the shell's `curl` reaches only what this context's
    /// list names.
    pub egress_hosts: Vec<String>,
    /// The model-facing output the context's model reads whole.
    pub preview: super::embedded_kaish::PreviewLimit,
}

impl ContextShellInputs {
    pub async fn load(kernel: &crate::Kernel, context: ContextId, read_only: bool, cwd: ShellCwd) -> Result<Self> {
        // In-kernel EmbeddedKaish never spawns arbitrary host subprocesses;
        // `Capability::Exec` authorizes remote `Profile::Exec` kaijutsu-kaishd
        // dispatch (`docs/rings.md`, "Out-of-kernel host exec").
        let external_exec = if read_only {
            super::embedded_kaish::ExternalExec::LookupOnly { path: kernel.host_path().map(str::to_string) }
        } else {
            super::embedded_kaish::ExternalExec::Deny
        };
        let (cwd, exports, egress_hosts, preview) = {
            let db = kernel.kernel_db().lock();
            let cwd = match cwd {
                ShellCwd::Context => super::shell_state::read_context_cwd(&db, context)
                    .map_err(anyhow::Error::msg)?,
                ShellCwd::Captured(cwd) => cwd,
            };
            super::shell_state::validate_cwd(cwd.as_deref()).map_err(anyhow::Error::msg)?;
            let exports = db.get_context_exports(context)
                .map_err(|error| anyhow::anyhow!("read context_env for {context}: {error}"))?;
            let egress_hosts = db.list_context_egress(context)
                .map_err(|error| anyhow::anyhow!("read context_egress for {context}: {error}"))?;
            let preview = super::embedded_kaish::PreviewLimit::for_context(&db, context)
                .map_err(|error| anyhow::anyhow!("read the preview limit of {context}: {error}"))?;
            (cwd, exports, egress_hosts, preview)
        };
        Ok(Self { cwd, exports, external_exec, egress_hosts, preview })
    }

    pub fn environment(&self) -> std::collections::HashMap<String, String> {
        let mut env: std::collections::HashMap<_, _> = initial_environment(&self.external_exec)
            .into_iter().map(|(name, value)| (name, kaish_kernel::interpreter::value_to_string(&value))).collect();
        // Kaish initializes PWD from cwd before durable exports are applied.
        let cwd = self.cwd.clone().unwrap_or_else(kaish_kernel::home_dir);
        env.insert("PWD".into(), cwd.to_string_lossy().into_owned());
        env.extend(self.exports.iter().map(|row| (row.key.clone(), row.value.clone())));
        env
    }
}

/// Interpreter defaults. Durable exports may override these values.
pub(crate) fn initial_environment(external_exec: &super::embedded_kaish::ExternalExec)
    -> std::collections::HashMap<String, kaish_kernel::ast::Value>
{
    use kaish_kernel::ast::Value;
    let mut env = std::collections::HashMap::from([
        ("HOME".into(), Value::String(kaish_kernel::home_dir().to_string_lossy().into_owned())),
    ]);
    use super::embedded_kaish::ExternalExec;
    if let ExternalExec::Allow { path: Some(path) } | ExternalExec::LookupOnly { path: Some(path) } = external_exec {
        env.insert("PATH".into(), Value::String(path.clone()));
    }
    env
}

/// The commands a writable context shell registers beyond kaish's own
/// builtins and the wrapped python names: the tools `for_context` registers
/// in its `configure_tools`. The council's shell case reads it to say what a
/// command name runs.
pub(crate) const CONTEXT_SHELL_BUILTINS: [&str; 5] = ["vi", "fg", "ps", "kj", "curl"];

impl EmbeddedKaish {
    /// Construct a contextual shell with explicit identity and execution policy.
    ///
    /// Synthesis uses the supplied index and block source. This constructor seeds
    /// scope but does not persist it or run command hooks.
    pub async fn for_context(
        dispatcher: &KjDispatcher,
        name: &str,
        identity: ShellIdentity,
        policy: ShellPolicy,
        cwd: ShellCwd,
        semantic_index: Option<Arc<kaijutsu_index::SemanticIndex>>,
        block_source: Arc<dyn kaijutsu_index::BlockSource>,
    ) -> Result<Self> {
        Self::for_context_inner(dispatcher, name, identity, policy, cwd, semantic_index, block_source, None, None, ConsoleVerbScope::Unrestricted).await
    }

    /// Like [`Self::for_context`], but marks the `kj` builtin to refuse
    /// console-only verbs (`kj::person::requires_console_subsystem`).
    pub async fn for_context_ui_restricted(
        dispatcher: &KjDispatcher,
        name: &str,
        identity: ShellIdentity,
        policy: ShellPolicy,
        cwd: ShellCwd,
        semantic_index: Option<Arc<kaijutsu_index::SemanticIndex>>,
        block_source: Arc<dyn kaijutsu_index::BlockSource>,
    ) -> Result<Self> {
        Self::for_context_inner(dispatcher, name, identity, policy, cwd, semantic_index, block_source, None, None, ConsoleVerbScope::Ui).await
    }

    pub(crate) async fn for_interactive(
        dispatcher: &KjDispatcher,
        identity: ShellIdentity,
        policy: ShellPolicy,
        scope: ConsoleVerbScope,
    ) -> Result<Self> {
        Self::for_context_inner(dispatcher, "interactive", identity, policy, ShellCwd::Context,
            dispatcher.semantic_index(), dispatcher.block_source(), None, None, scope).await
    }

    /// [`Self::for_context`] carrying the model shell's bound request origin.
    /// Only the real writable foreground model shell passes one; the origin is
    /// dropped unless the policy is `Agent` (never Approved replay, Rc, ReadOnly
    /// or Internal) and is handed only to `KjBuiltin`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn for_context_with_origin(
        dispatcher: &KjDispatcher,
        name: &str,
        identity: ShellIdentity,
        policy: ShellPolicy,
        cwd: ShellCwd,
        semantic_index: Option<Arc<kaijutsu_index::SemanticIndex>>,
        block_source: Arc<dyn kaijutsu_index::BlockSource>,
        origin: Option<crate::invocation::ShellOrigin>,
        shell_deadline: Option<crate::invocation::ShellDeadlineCell>,
    ) -> Result<Self> {
        Self::for_context_inner(dispatcher, name, identity, policy, cwd, semantic_index, block_source, origin, shell_deadline, ConsoleVerbScope::Unrestricted).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn for_context_inner(
        dispatcher: &KjDispatcher,
        name: &str,
        identity: ShellIdentity,
        policy: ShellPolicy,
        cwd: ShellCwd,
        semantic_index: Option<Arc<kaijutsu_index::SemanticIndex>>,
        block_source: Arc<dyn kaijutsu_index::BlockSource>,
        origin: Option<crate::invocation::ShellOrigin>,
        shell_deadline: Option<crate::invocation::ShellDeadlineCell>,
        console_verb_scope: ConsoleVerbScope,
    ) -> Result<Self> {
        let ShellIdentity {
            requester: principal, context: context_id, session: session_id, ..
        } = identity;
        // Work a person installed: what the context stores is data to it.
        let installed_script = matches!(&policy, ShellPolicy::Rc(_) | ShellPolicy::Hook);
        // Installed scripts run in the kernel. A project without a provider
        // must not lend them a local checkout or its stored exports either.
        let bound_script = if installed_script {
            let db = dispatcher.kernel_db().lock();
            db.has_project(context_id)? || db.execution_binding(context_id)?.is_some()
        } else {
            dispatcher.kernel_db().lock().require_local_execution(context_id)?;
            false
        };
        let approved = match &policy {
            ShellPolicy::Approved(planned) => Some(planned.clone()),
            _ => None,
        };
        let carries_model_origin = matches!(&policy, ShellPolicy::Agent);
        // A model-facing shell cuts output at the context's preview limit.
        let (privileged, read_only, model_facing) = match policy {
            ShellPolicy::Agent | ShellPolicy::Approved(_) => (false, false, true),
            ShellPolicy::Internal | ShellPolicy::Hook => (false, false, false),
            ShellPolicy::ReadOnly => (false, true, true),
            ShellPolicy::Rc(_) => (true, false, false),
        };
        let origin = (carries_model_origin && !read_only).then_some(origin).flatten();
        // Fresh, isolated session map: this kaish lives for one invocation and
        // tracks exactly one session→context mapping. No cross-invocation
        // leakage, nothing to evict.
        let session_contexts: SessionContextMap =
            crate::runtime::context_engine::session_context_map();
        session_contexts.insert(session_id, context_id);

        let kj_dispatcher = dispatcher.self_arc().ok_or_else(|| {
            anyhow::anyhow!("context shell requires a registered kj dispatcher")
        })?;
        // Loaded before `configure_tools` so the closure can move the
        // context's egress rows straight into `curl_tool`. The shell reads
        // them once, when it is built.
        // Installed scripts still see the kernel VFS. Start them in
        // the rc tree without importing a workspace directory or exports.
        let inputs = if bound_script {
            ContextShellInputs {
                cwd: Some(kaijutsu_types::paths::RC_ROOT.into()), exports: Vec::new(),
                external_exec: super::embedded_kaish::ExternalExec::Deny,
                egress_hosts: dispatcher.kernel_db().lock().list_context_egress(context_id)?,
                preview: super::embedded_kaish::PreviewLimit::DEFAULT,
            }
        } else {
            ContextShellInputs::load(dispatcher.kernel(), context_id, read_only, cwd.clone()).await?
        };
        let output = if model_facing { OutputProfile::Agent(inputs.preview) } else { OutputProfile::Internal };
        let egress_hosts = inputs.egress_hosts.clone();
        let configure_tools =
            move |scm: SessionContextMap,
                  _sid: SessionId,
                  tools: &mut kaish_kernel::ToolRegistry| {
                let d = kj_dispatcher;
                tools.register(crate::runtime::vi_builtin::ViBuiltin::new(
                    d.clone(), "vi", identity, scm.clone(),
                ));
                // `fg` — job-control resume of an editor suspended with Ctrl+Z.
                tools.register(crate::runtime::vi_builtin::FgBuiltin::new(
                    d.clone(),
                    Some(principal),
                ));
                // Replace the host process listing with this context's own
                // shell operations.
                tools.register(crate::runtime::ps_builtin::PsBuiltin::new(
                    d.kernel().shell_operations().clone(),
                    context_id,
                ));
                let kj = crate::runtime::kj_builtin::KjBuiltin::new(
                    d,
                    scm,
                    identity,
                    semantic_index,
                    block_source,
                    privileged, read_only, approved,
                );
                let kj = kj
                    .with_origin(origin)
                    .with_shell_deadline(shell_deadline)
                    .with_console_verb_scope(console_verb_scope);
                tools.register(kj);
                // The read-only interpreter replaces curl with an explicit
                // refusal after tool registration.
                tools.register(crate::runtime::curl_tool::curl_tool(&egress_hosts));
                // Read-only `git` (`runtime/git_tool.rs`): registered only
                // here, so only a `ShellPolicy::ReadOnly` shell sees it.
                // Writable in-kernel shells keep `ExternalExec::Deny`; host
                // `git` runs on a bound `Profile::Exec` `kaijutsu-kaishd`.
                if read_only {
                    tools.register(crate::runtime::git_tool::git_tool());
                }
            };

        let mode = if read_only {
            ShellMode::ReadOnly { preview: inputs.preview }
        } else {
            ShellMode::Writable {
                external_exec: inputs.external_exec,
                output,
                // The rc lifecycle is the kernel's own work on a person's
                // scripts and writes every `/config` tree; any other shell
                // takes its performer's reach.
                config_writes: privileged.then_some(crate::vfs::ConfigWrites::Open),
            }
        };
        let kaish = EmbeddedKaish::build(
            ShellSpec {
                project_root: inputs.cwd.clone(),
                session_contexts,
                mode,
                ..ShellSpec::new(name, dispatcher.block_store().clone(), dispatcher.kernel().clone(), identity)
            },
            configure_tools,
        )?;

        if bound_script {
            kaish.set_var("HOME", kaish_kernel::ast::Value::String(kaijutsu_types::paths::RC_ROOT.into())).await;
        }
        if installed_script {
            kaish.set_stored_vars(&inputs.exports).await?;
        } else {
            kaish.export_env_vars(&inputs.exports).await?;
        }
        // Validate the initial directory without changing its scope after seeding.
        if let Some(path) = &inputs.cwd
            && !kaish.try_set_cwd(path.clone()).await
        {
                if bound_script {
                    anyhow::bail!("an installed script of a bound context requires the kernel rc directory '{}'; nothing was run", path.display());
                }
                kaijutsu_telemetry::record_cwd_restore_failed();
                if matches!(cwd, ShellCwd::Captured(_)) {
                    anyhow::bail!("approved cwd '{}' no longer resolves to a directory; nothing was run", path.display());
                }
                // The context's own cwd was removed, often by the command
                // before this one. Nothing runs in a directory the caller did
                // not expect: move the context to the nearest ancestor that
                // exists and refuse this command, so the next one runs there
                // knowingly instead of every later command refusing. A mount
                // point always resolves, so the walk stops at the old cwd's
                // mount root at the latest. It never lands on `/`, where a
                // walk reaches the whole host: with only `/` left, the cwd is
                // cleared and the next command runs where a context without
                // a cwd runs.
                let mut used = None;
                for ancestor in path.ancestors().skip(1).filter(|ancestor| ancestor.parent().is_some()) {
                    if kaish.try_set_cwd(ancestor.to_path_buf()).await {
                        used = Some(ancestor.to_path_buf());
                        break;
                    }
                }
                let newer = super::shell_state::move_missing_cwd(&dispatcher.kernel_db().lock(), context_id, path, used.as_deref())
                    .map_err(anyhow::Error::msg)?;
                let now = match newer {
                    Some(newer) => newer,
                    None => {
                        tracing::warn!(%context_id, missing = %path.display(), used = ?used,
                            "context cwd no longer exists; moved to its nearest ancestor below /, or cleared");
                        match used {
                            Some(used) => used,
                            None => return Err(RemovedContextCwd(format!(
                                "context cwd '{}' no longer exists, and no directory above it except `/` does; \
                                 nothing was run. The context now has no working directory, so the next command \
                                 runs in '{}'. `cd DIR` sets a new one.",
                                path.display(), super::shell_state::no_cwd_dir().display())).into()),
                        }
                    }
                };
                return Err(RemovedContextCwd(format!(
                    "context cwd '{}' no longer exists; nothing was run. The working directory is now '{}'; run the command again",
                    path.display(), now.display())).into());
        }

        Ok(kaish)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::synthesis::NoopBlockSource;
    use crate::kj::test_helpers::*;
    use kaish_kernel::ExecuteOptions;

    #[tokio::test]
    async fn contextual_shell_requires_registered_dispatcher() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("unwired"), None, principal);
        let result = EmbeddedKaish::for_context(
            &d,
            "unwired",
            ShellIdentity {
                requester: principal, performer: principal, reviewer: None,
                context: ctx, session: SessionId::new(),
            },
            ShellPolicy::Agent, ShellCwd::Context,
            None,
            Arc::new(NoopBlockSource),
        ).await;
        let error = match result {
            Ok(_) => panic!("contextual construction must not silently omit kj and editor builtins"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("dispatcher"), "{error}");
    }

    #[tokio::test]
    async fn contextual_shell_denies_host_exec_without_reading_bindings() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("broken-binding"), None, principal);
        d.kernel().broker().set_db(d.kernel_db().clone()).await;
        {
            let mut db = d.kernel_db().lock();
            db.upsert_context_binding(ctx, &crate::mcp::ContextToolBinding::default()).unwrap();
            db.poison_context_binding_detail_table_for_test().unwrap();
        }
        let inputs = ContextShellInputs::load(d.kernel(), ctx, false, ShellCwd::Context)
            .await
            .expect("in-kernel writable shell always uses ExternalExec::Deny");
        assert!(matches!(inputs.external_exec, crate::runtime::embedded_kaish::ExternalExec::Deny));
    }

    #[tokio::test]
    async fn contextual_shell_reports_cwd_read_failure() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("broken-cwd"), None, principal);
        d.kernel_db().lock().conn_for_ledger().execute_batch(
            "ALTER TABLE context_shell RENAME TO unavailable_context_shell"
        ).unwrap();
        let result = EmbeddedKaish::for_context(&d, "broken-cwd", ShellIdentity {
            requester: principal, performer: principal, reviewer: None,
            context: ctx, session: SessionId::new(),
        }, ShellPolicy::Internal, ShellCwd::Context, None, Arc::new(NoopBlockSource)).await;
        let error = match result {
            Ok(_) => panic!("a cwd read failure must refuse construction"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("context_shell"), "{error}");
    }

    #[tokio::test]
    async fn stored_and_captured_cwd_must_be_absolute() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("relative-cwd"), None, principal);
        d.kernel_db().lock().upsert_context_shell(&crate::kernel_db::ContextShellRow {
            context_id: context, cwd: Some("relative/path".into()), updated_at: 0,
        }).unwrap();
        for cwd in [ShellCwd::Context, ShellCwd::Captured(Some("relative/path".into()))] {
            let result = EmbeddedKaish::for_context(&d, "relative-cwd", ShellIdentity {
                requester: principal, performer: principal, reviewer: None,
                context, session: SessionId::new(),
            }, ShellPolicy::Internal, cwd, None, Arc::new(NoopBlockSource)).await;
            let error = match result {
                Ok(_) => panic!("relative cwd must refuse construction"),
                Err(error) => error.to_string(),
            };
            assert!(error.contains("must be absolute"), "{error}");
        }
    }

    /// An approval's captured cwd that no longer resolves refuses loudly and
    /// never falls back to the context's current cwd: the approval
    /// authorized running there, and nowhere else.
    #[tokio::test]
    async fn a_captured_cwd_that_no_longer_resolves_refuses() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("dead-pin"), None, principal);
        let dead = "/this/directory/does/not/exist/kaijutsu-gate-pin-test";
        let result = EmbeddedKaish::for_context(&d, "dead-pin", ShellIdentity {
            requester: principal, performer: principal, reviewer: None,
            context, session: SessionId::new(),
        }, ShellPolicy::Agent, ShellCwd::Captured(Some(dead.into())), None, Arc::new(NoopBlockSource)).await;
        let error = match result {
            Ok(_) => panic!("a dead captured cwd must refuse construction"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("no longer resolves") && error.contains("nothing was run"), "{error}");
    }

    /// Build a context shell for `ctx` from its stored cwd.
    async fn context_shell(d: &Arc<KjDispatcher>, ctx: ContextId, principal: PrincipalId) -> Result<EmbeddedKaish> {
        EmbeddedKaish::for_context(d, "missing-cwd", ShellIdentity {
            requester: principal, performer: principal, reviewer: None,
            context: ctx, session: SessionId::new(),
        }, ShellPolicy::Internal, ShellCwd::Context, None, Arc::new(NoopBlockSource)).await
    }

    /// Store a `context_env` row as a database written before the kernel
    /// refused the name holds it.
    fn store_env_unchecked(d: &KjDispatcher, ctx: ContextId, key: &str, value: &str) {
        d.kernel_db().lock().conn_for_ledger().execute(
            "INSERT INTO context_env (context_id, key, value) VALUES (?1, ?2, ?3)",
            rusqlite::params![ctx.as_bytes().as_slice(), key, value],
        ).unwrap();
    }

    async fn output_of(kaish: &EmbeddedKaish, command: &str, inv: Option<&crate::invocation::Invocation>) -> String {
        let mut options = ExecuteOptions::default();
        if let Some(inv) = inv {
            options = options.with_vars(inv.shell_vars());
        }
        let result = kaish.execute_with_options(command, options).await.unwrap();
        assert!(result.ok(), "{command}: {result:?}");
        result.text_out().trim().to_string()
    }

    /// A stored row for a variable the kernel sets for each command is not
    /// exported, is logged, and stays stored. Inside a turn the turn's own
    /// value arrives.
    #[tokio::test]
    async fn stored_exports_of_kernel_variables_are_not_exported() {
        let (logs, _capture) = crate::test_logs::capture_logs();
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("old-rows"), None, principal);
        store_env_unchecked(&d, ctx, "KJ_TURN", "stale-turn");
        store_env_unchecked(&d, ctx, "KJ_RC_DEPTH", "7");
        d.kernel_db().lock().set_context_env(ctx, "KEPT", "kept").unwrap();

        let kaish = context_shell(&d, ctx, principal).await.unwrap();
        assert_eq!(output_of(&kaish, "echo ${KJ_TURN:-unset} ${KJ_RC_DEPTH:-unset} $KEPT", None).await, "unset unset kept");
        let turn = kaijutsu_types::TurnId::new();
        let inv = crate::invocation::Invocation { turn: Some(turn), ..crate::invocation::Invocation::new(principal, Some(ctx), SessionId::new()) };
        assert_eq!(output_of(&kaish, "echo $KJ_TURN $KJ_RC_DEPTH", Some(&inv)).await, format!("{turn} 0"));

        let environment = ContextShellInputs::load(d.kernel(), ctx, false, ShellCwd::Context).await.unwrap().environment();
        assert!(!environment.contains_key("KJ_TURN") && !environment.contains_key("KJ_RC_DEPTH"), "{environment:?}");
        let logged = logs.text();
        for key in ["KJ_TURN", "KJ_RC_DEPTH"] {
            assert!(
                logged.lines().any(|line| line.contains("WARN") && line.contains(key) && line.contains(&ctx.to_string())),
                "no warning names {key} and the context: {logged}",
            );
        }
        assert_eq!(d.kernel_db().lock().get_context_env(ctx).unwrap().len(), 3, "stored rows are kept");
    }

    /// `kj context switch` exports the target's rows into the running shell,
    /// under the same rule.
    #[tokio::test]
    async fn a_context_switch_does_not_export_stored_kernel_variables() {
        let d = dispatcher_with_full_broker().await;
        let principal = PrincipalId::new();
        let initial = register_context(&d, Some("switch-from"), None, principal);
        let target = register_context(&d, Some("switch-to"), None, principal);
        grant_broad_binding(&d, initial, false).await;
        store_env_unchecked(&d, target, "KJ_TURN", "stale-turn");
        d.kernel_db().lock().set_context_env(target, "KEPT", "kept").unwrap();
        d.kernel().mount("/scratch", crate::vfs::MemoryBackend::new()).await;
        for context in [initial, target] {
            d.kernel_db().lock().upsert_context_shell(&crate::kernel_db::ContextShellRow {
                context_id: context, cwd: Some("/scratch".into()), updated_at: 0,
            }).unwrap();
        }
        let kaish = context_shell(&d, initial, principal).await.unwrap();
        output_of(&kaish, "kj context switch 'switch-to'", None).await;
        assert_eq!(output_of(&kaish, "echo ${KJ_TURN:-unset} $KEPT", None).await, "unset kept");
    }

    fn stored_cwd(d: &KjDispatcher, ctx: ContextId) -> Option<String> {
        d.kernel_db().lock().get_context_shell(ctx).unwrap().and_then(|row| row.cwd)
    }

    fn set_stored_cwd(d: &KjDispatcher, ctx: ContextId, cwd: &str) {
        d.kernel_db().lock().upsert_context_shell(&crate::kernel_db::ContextShellRow {
            context_id: ctx, cwd: Some(cwd.into()), updated_at: 0,
        }).unwrap();
    }

    /// `kj context switch` checks the outgoing cwd with the same resolver as
    /// `cd`, so a context standing in the shell's own `/v/docs` can leave.
    #[tokio::test]
    async fn context_switch_leaves_a_cwd_only_the_shell_mounts() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("in-docs"), None, principal);
        register_context(&d, Some("elsewhere"), None, principal);
        set_stored_cwd(&d, ctx, "/v/docs");
        let kaish = context_shell(&d, ctx, principal).await.expect("/v/docs is a cwd `cd` enters");
        let result = kaish.execute_with_options("kj context switch elsewhere", ExecuteOptions::default())
            .await.unwrap();
        assert!(result.ok(), "switch away from /v/docs: {} {}", result.text_out(), result.err);
        assert_eq!(stored_cwd(&d, ctx).as_deref(), Some("/v/docs"), "the outgoing cwd is saved");
        let result = kaish.execute_with_options("kj context switch in-docs; pwd", ExecuteOptions::default())
            .await.unwrap();
        assert!(result.ok(), "switch back into /v/docs: {} {}", result.text_out(), result.err);
        assert_eq!(result.text_out().lines().last(), Some("/v/docs"));
    }

    /// `ps` lists this context's own shell operations, with no `system`
    /// authority: unfinished ones by default, finished ones with `-a`.
    /// Another context's work never shows.
    #[tokio::test]
    async fn ps_lists_this_contexts_own_operations() {
        use kaijutsu_types::shell_envelope::{ShellEnvelope, ShellStatus};
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("ps-mine"), None, principal);
        let other = register_context(&d, Some("ps-other"), None, principal);
        let registry = d.kernel().shell_operations();
        let block = |c, n| kaijutsu_types::BlockId::new(c, principal, n);
        let kaish = context_shell(&d, ctx, principal).await.unwrap();

        let empty = kaish.execute_with_options("ps", ExecuteOptions::default()).await.unwrap();
        assert!(empty.ok(), "{}", empty.err);
        assert!(empty.text_out().contains("no shell operations in this context"), "{}", empty.text_out());

        let running = registry.register(ctx, principal, principal, block(ctx, 1), block(ctx, 2), "sleep 600", None).unwrap();
        let finished = registry.register(ctx, principal, principal, block(ctx, 3), block(ctx, 4), "echo finished", None).unwrap();
        let mut envelope = ShellEnvelope::new(ShellStatus::Done);
        envelope.exit_code = Some(0);
        registry.complete(&finished.operation_id, envelope).unwrap();
        registry.register(other, principal, principal, block(other, 1), block(other, 2), "echo not mine", None).unwrap();

        let result = kaish.execute_with_options("ps", ExecuteOptions::default()).await.unwrap();
        assert!(result.ok(), "{}", result.err);
        let out = result.text_out();
        assert!(out.contains(&running.operation_id) && out.contains("sleep 600") && out.contains("running"), "{out}");
        assert!(!out.contains("echo finished") && !out.contains("not mine"), "{out}");
        assert!(out.contains("1 finished"), "the default view says what it left out: {out}");

        let result = kaish.execute_with_options("ps -a", ExecuteOptions::default()).await.unwrap();
        let out = result.text_out();
        assert!(out.contains("echo finished") && out.contains("done") && out.contains("sleep 600"), "{out}");
        assert!(!out.contains("not mine"), "{out}");

        let bad = kaish.execute_with_options("ps -ef", ExecuteOptions::default()).await.unwrap();
        assert_eq!(bad.code, 2, "an unknown flag is a usage error: {}", bad.err);
        assert!(bad.err.contains("-a"), "the error names the flag ps takes: {}", bad.err);
    }

    /// `cd` enters a symlink to a directory and keeps the link's path, as a
    /// shell's logical `cd` does.
    #[tokio::test]
    async fn cd_enters_a_symlink_to_a_directory() {
        use crate::vfs::VfsOps;
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("linked"), None, principal);
        d.kernel().mount("/work", crate::vfs::backends::MemoryBackend::new()).await;
        d.kernel().vfs().mkdir(std::path::Path::new("/work/real"), 0o755).await.unwrap();
        d.kernel().vfs().symlink(std::path::Path::new("/work/link"), std::path::Path::new("real")).await.unwrap();
        let kaish = context_shell(&d, ctx, principal).await.unwrap();
        let result = kaish.execute_with_options("cd /work/link; pwd", ExecuteOptions::default()).await.unwrap();
        assert!(result.ok(), "cd into a link: {}", result.err);
        assert_eq!(result.text_out().trim(), "/work/link");
    }

    /// A removed cwd refuses the one command and moves the context to the
    /// nearest directory above it on the same mount, at most the mount root.
    #[tokio::test]
    async fn a_removed_cwd_moves_up_within_its_mount() {
        use crate::vfs::VfsOps;
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("missing-cwd"), None, principal);
        d.kernel().mount("/work", crate::vfs::backends::MemoryBackend::new()).await;
        d.kernel().vfs().mkdir(std::path::Path::new("/work/a"), 0o755).await.unwrap();

        for (missing, moved) in [("/work/a/b/c", "/work/a"), ("/work/gone/deep", "/work")] {
            set_stored_cwd(&d, ctx, missing);
            let error = match context_shell(&d, ctx, principal).await {
                Ok(_) => panic!("an unavailable persisted cwd must not run in a different directory"),
                Err(error) => error.to_string(),
            };
            assert!(error.contains(missing) && error.contains("nothing was run"), "{error}");
            assert!(error.contains(&format!("now '{moved}'")), "{error}");
            assert_eq!(stored_cwd(&d, ctx).as_deref(), Some(moved));
            context_shell(&d, ctx, principal).await.expect("the moved cwd resolves");
        }
    }

    /// A mount point always resolves, so the walk ends at the old cwd's
    /// mount root at the latest. When only `/` is left, the context is left
    /// with no cwd rather than moved to `/`; the refusal says where the next
    /// command runs.
    #[tokio::test]
    async fn a_removed_cwd_with_only_the_root_above_clears_the_cwd() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("missing-cwd"), None, principal);

        for missing in ["/unmounted/context-shell-missing-cwd"] {
            set_stored_cwd(&d, ctx, missing);
            let error = match context_shell(&d, ctx, principal).await {
                Ok(_) => panic!("an unavailable persisted cwd must not run in a different directory"),
                Err(error) => error.to_string(),
            };
            assert!(error.contains(missing) && error.contains("nothing was run"), "{error}");
            assert!(error.contains("no working directory") && error.contains("`cd DIR`"), "{error}");
            assert!(!error.contains("now '/'"), "{error}");
            assert_eq!(stored_cwd(&d, ctx), None, "{missing}: the cwd is cleared, not moved to /");
            let kaish = context_shell(&d, ctx, principal).await.expect("a context without a cwd runs");
            assert_eq!(kaish.cwd().await, crate::runtime::shell_state::no_cwd_dir());
        }
    }

    #[tokio::test]
    async fn captured_cwd_does_not_depend_on_newer_context_state() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("captured-cwd"), None, principal);
        d.kernel().mount("/approved", crate::vfs::backends::MemoryBackend::new()).await;
        d.kernel_db().lock().upsert_context_shell(&crate::kernel_db::ContextShellRow {
            context_id: ctx, cwd: Some("/missing/current-cwd".into()), updated_at: 0,
        }).unwrap();
        for pinned in [None, Some(std::path::PathBuf::from("/approved"))] {
            let kaish = EmbeddedKaish::for_context(&d, "captured-cwd", ShellIdentity {
                requester: principal, performer: principal, reviewer: None,
                context: ctx, session: SessionId::new(),
            }, ShellPolicy::Agent, ShellCwd::Captured(pinned.clone()), None, Arc::new(NoopBlockSource)).await.unwrap();
            let expected = pinned.unwrap_or_else(crate::runtime::shell_state::no_cwd_dir);
            assert_eq!(kaish.cwd().await, expected, "captured state wins, including an unset cwd");
        }
    }

    /// Wire a dispatcher whose kernel carries the FULL builtin MCP server set
    /// (block/file/shell/tool_search/…) and whose broker knows the dispatcher —
    /// the runtime shape a live context shell runs in. The bare `test_dispatcher`
    /// leaves the broker empty, so an unknown command's fall-through to the
    /// backend tool lookup never traverses the real registry there; this does.
    async fn dispatcher_with_full_broker() -> Arc<KjDispatcher> {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let store = d.block_store().clone();
        let file_cache = d.kernel().file_cache().clone();
        d.kernel()
            .register_builtin_mcp_servers(store, file_cache, None, d.kernel_db().clone())
            .await
            .expect("register builtin mcp servers");
        d.kernel().broker().set_kj_dispatcher(&d).await;
        d
    }

    /// Grant `ctx` a broad, `all_instances` binding in the broker's in-memory
    /// map so the unknown-command fall-through's `list_visible_tools` actually
    /// walks the full registered server set — the real shape a broad context
    /// (coder/toolie) dispatches in. `exec` controls whether the shell may spawn
    /// host subprocesses (the `mount`-wedge axis); it is never implied by `*`.
    async fn grant_broad_binding(d: &Arc<KjDispatcher>, ctx: ContextId, exec: bool) {
        let mut binding = crate::mcp::ContextToolBinding {
            all_instances: true,
            all_facades: true,
            ..Default::default()
        };
        if exec {
            binding.grant(crate::mcp::Capability::Exec);
        }
        d.kernel().broker().set_binding(ctx, binding).await.unwrap();
    }

    struct IdentityProbe {
        id: crate::mcp::InstanceId,
        calls: Arc<parking_lot::Mutex<Vec<crate::mcp::CallContext>>>,
    }

    #[async_trait::async_trait]
    impl crate::mcp::McpServerLike for IdentityProbe {
        fn instance_id(&self) -> &crate::mcp::InstanceId { &self.id }
        async fn list_tools(&self, _: &crate::mcp::CallContext) -> crate::mcp::McpResult<Vec<crate::mcp::KernelTool>> {
            Ok(vec![crate::mcp::KernelTool { instance: self.id.clone(), name: "identity-probe".into(),
                description: None, input_schema: serde_json::json!({"type":"object","properties":{}}) }])
        }
        async fn call_tool(&self, _: crate::mcp::KernelCallParams, ctx: &crate::mcp::CallContext,
            _: tokio_util::sync::CancellationToken) -> crate::mcp::McpResult<crate::mcp::KernelToolResult> {
            self.calls.lock().push(ctx.clone());
            Ok(crate::mcp::KernelToolResult { is_error: false, content: vec![], structured: None })
        }
        fn notifications(&self) -> tokio::sync::broadcast::Receiver<crate::mcp::ServerNotification> {
            tokio::sync::broadcast::channel(1).1
        }
    }

    #[tokio::test]
    async fn mcp_dispatch_preserves_complete_invocation_identity() {
        for read_only in [false, true] {
            let d = dispatcher_with_full_broker().await;
            crate::vfs::VfsOps::write_all(
                d.kernel().vfs().as_ref(),
                std::path::Path::new("/config/kernel/gate.toml"),
                b"[global]\nuncovered = \"allow\"\n",
            ).await.expect("write isolated test gate");
            let requester = PrincipalId::new();
            let initial = register_context(&d, Some("probe-initial"), None, requester);
            let switched = register_context(&d, Some("probe-switched"), None, requester);
            for context in [initial, switched] { grant_broad_binding(&d, context, false).await; }
            let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
            d.kernel().broker().register_silently(Arc::new(IdentityProbe {
                id: crate::mcp::InstanceId("identity-probe".into()), calls: calls.clone(),
            }), crate::mcp::InstancePolicy::default()).await.unwrap();
            let identity = ShellIdentity { requester, performer: PrincipalId::new(), reviewer: Some(PrincipalId::new()),
                context: initial, session: SessionId::new() };
            let kaish = EmbeddedKaish::for_context(&d, "probe", identity,
                if read_only { ShellPolicy::ReadOnly } else { ShellPolicy::Agent },
                ShellCwd::Context, None, Arc::new(NoopBlockSource)).await.unwrap();
            kaish.set_context_id(switched);
            let mut sent = crate::invocation::Invocation::new(requester, Some(switched), identity.session);
            sent.turn = Some(kaijutsu_types::TurnId::new());
            let result = kaish.execute_with_options("identity-probe", ExecuteOptions::new().with_vars(sent.shell_vars()))
                .await.unwrap();
            if read_only {
                assert!(!result.ok() && result.err.contains("read-only"), "{result:?}");
                assert!(calls.lock().is_empty(), "read-only refusal happens before MCP dispatch");
                continue;
            }
            assert!(result.ok(), "{result:?}");
            let calls = calls.lock();
            assert_eq!(calls.len(), 1);
            let observed = &calls[0];
            assert_eq!(observed.inv.principal_id, identity.requester);
            assert_eq!(observed.inv.actor_id, identity.performer);
            assert_eq!(observed.inv.reviewer_id, identity.reviewer);
            assert_eq!(observed.inv.session_id, identity.session);
            assert_eq!(observed.inv.context_id, Some(switched));
            assert_eq!(observed.inv.turn, sent.turn, "the command's turn reaches the MCP call it makes");
        }
    }

    #[tokio::test]
    async fn mcp_block_authorship_preserves_shell_performer_after_context_switch() {
        let d = dispatcher_with_full_broker().await;
        let requester = PrincipalId::new();
        let performer = PrincipalId::new();
        let initial = register_context(&d, Some("identity-initial"), None, requester);
        let switched = register_context(&d, Some("identity-switched"), None, requester);
        for context in [initial, switched] {
            d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
            grant_broad_binding(&d, context, false).await;
        }
        let kaish = EmbeddedKaish::for_context(&d, "mcp-identity", ShellIdentity {
            requester, performer, reviewer: Some(PrincipalId::new()), context: initial, session: SessionId::new(),
        }, ShellPolicy::Agent, ShellCwd::Context, None, Arc::new(NoopBlockSource)).await.unwrap();
        kaish.set_context_id(switched);
        for command in [
            "block_create --role user --kind text --content performer-block",
            "svg_block --content '<svg xmlns=\"http://www.w3.org/2000/svg\"/>'",
            "task_create --content performer-task",
        ] {
            let result = kaish.execute_with_options(command, ExecuteOptions::default()).await.unwrap();
            assert!(result.ok(), "{command}: {result:?}");
        }
        let blocks = d.block_store().block_snapshots(switched).unwrap();
        assert_eq!(blocks.len(), 3);
        for block in blocks {
            assert_eq!(block.author(), performer, "MCP writes belong to the performer: {}", block.content);
        }
        assert!(d.block_store().block_snapshots(initial).unwrap().is_empty());
    }

    /// The council names a command a kaijutsu builtin from
    /// `CONTEXT_SHELL_BUILTINS`; it must match what a writable shell
    /// registers beyond kaish's builtins and the wrapped python names.
    #[tokio::test]
    async fn context_shell_builtins_are_what_a_writable_shell_adds_to_kaish() {
        let d = dispatcher_with_full_broker().await;
        let requester = PrincipalId::new();
        let context = register_context(&d, Some("builtin-names"), None, requester);
        grant_broad_binding(&d, context, true).await;
        let kaish = EmbeddedKaish::for_context(&d, "builtin-names", ShellIdentity {
            requester, performer: requester, reviewer: None, context, session: SessionId::new(),
        }, ShellPolicy::Agent, ShellCwd::Context, None, Arc::new(NoopBlockSource)).await.unwrap();
        let mut kaish_builtins = kaish_kernel::ToolRegistry::new();
        kaish_kernel::tools::register_builtins(&mut kaish_builtins);
        let mut added: Vec<String> = kaish
            .tool_names()
            .into_iter()
            .filter(|name| !crate::runtime::python_tool::PYTHON_NAMES.contains(&name.as_str()))
            .filter(|name| !kaish_builtins.contains(name) || CONTEXT_SHELL_BUILTINS.contains(&name.as_str()))
            .collect();
        added.sort();
        let mut expected: Vec<String> = CONTEXT_SHELL_BUILTINS.iter().map(|n| n.to_string()).collect();
        expected.sort();
        assert_eq!(added, expected);
    }

    /// `edit` is kaish's hashline editor, not a vi front door. Production
    /// construction must not route it to a vi session, whatever its arguments.
    #[tokio::test]
    async fn edit_is_kaish_hashline_and_opens_no_vi_session() {
        let d = dispatcher_with_full_broker().await;
        let requester = PrincipalId::new();
        let context = register_context(&d, Some("edit-not-vi"), None, requester);
        d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        grant_broad_binding(&d, context, false).await;
        use crate::vfs::VfsOps;
        d.kernel().vfs().write_all(std::path::Path::new("/config/kernel/edit-not-vi.txt"), b"original").await.unwrap();
        let identity = ShellIdentity {
            requester, performer: requester, reviewer: None, context, session: SessionId::new(),
        };
        let kaish = EmbeddedKaish::for_context(&d, "edit-not-vi", identity,
            ShellPolicy::Agent, ShellCwd::Context, None, Arc::new(NoopBlockSource)).await.unwrap();
        let _ = kaish.execute_with_options("edit /config/kernel/edit-not-vi.txt", ExecuteOptions::default()).await.unwrap();
        assert!(d.kernel().editor_list().is_empty(), "edit must not allocate a vi session");
    }

    #[tokio::test]
    async fn read_only_shell_renders_the_kj_command_map() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let dir = tempfile::tempdir().unwrap();
        let shell = read_only_shell_rooted_at(&d, "readonly-help", dir.path()).await;
        let help = shell.execute_with_options("kj help", ExecuteOptions::default()).await.unwrap();
        assert!(help.ok(), "{help:?}");
        assert!(help.text_out().contains("kj whoami"), "{help:?}");
    }

    #[tokio::test]
    async fn read_only_model_shell_refuses_mutating_tools_and_editor_keys() {
        use crate::mcp::{CallContext, KernelCallParams, InstanceId};
        use crate::vfs::VfsOps;
        let d = dispatcher_with_full_broker().await;
        let principal = PrincipalId::new();
        let rc_host = d.kernel().vfs().real_path(std::path::Path::new("/config/rc")).await.unwrap().unwrap();
        crate::authority_seed::write_authority_file_if_absent(
            &rc_host,
            "readonly-performer",
            "version = 1\n\n[native]\ngrants = [\"*\", \"facade:*\", \"house\", \"fork\", \"drift\", \"drive\", \"transport\", \"operator\", \"config-write\", \"admin\", \"exec\", \"editor\"]\n",
        )
        .expect("seed readonly-performer authority.toml");
        let context = register_context(&d, Some("readonly-tools"), None, principal);
        {
            let db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                ..crate::kj::test_helpers::character_row(principal, "readonly-performer")
            })
            .unwrap();
            db.update_performer(context, Some(principal)).unwrap();
        }
        d.block_store().create_document(context, kaijutsu_types::DocKind::Conversation, None).unwrap();
        grant_broad_binding(&d, context, false).await;
        let path = "/config/kernel/readonly-editor.txt";
        d.kernel().vfs().write_all(std::path::Path::new(path), b"original").await.unwrap();
        let opener = crate::editor::EditorOpener { principal, performer: principal, reviewer: None,
            context_id: context, session_id: SessionId::new() };
        let (editor, _) = d.kernel().editor_open_as(path, Some(opener)).await.unwrap();
        let call_context = CallContext::new(principal, context, SessionId::new(), d.kernel_id());
        // The document view mounts beside the file backend, not through it.
        let block = d.block_store().insert_block_as(context, None, None, kaijutsu_types::Role::User,
            kaijutsu_types::BlockKind::Text, "kept block", kaijutsu_types::Status::Done,
            kaijutsu_types::ContentType::Plain, Some(principal)).unwrap();
        let block_path = format!("/v/docs/{}/{}", context.to_hex(), block.to_key());
        let new_document = format!("/v/docs/{}", kaijutsu_types::ContextId::new().to_hex());
        let mut wrong = Vec::new();
        for command in [
            format!("echo overwritten > '{block_path}'"),
            format!("rm '{block_path}'"),
            format!("mkdir '{new_document}'"),
            "kj context create 'help'".to_string(),
            "kj block create --role user --kind text --content readonly-must-not-write".to_string(),
            "kj block $(echo create) --role user --kind text --content readonly-must-not-write".to_string(),
            "kj block create --confirm --role user --kind text --content readonly-must-not-write".to_string(),
            "kj synth all".to_string(),
            "kj synth rebuild".to_string(),
            "block_create --role user --kind text --content readonly-must-not-write".to_string(),
            format!("vi {path}"),
            format!("edit {path}"),
            format!("kj vi keys {} 'iX<Esc>'", editor.as_u64()),
            "curl -X POST http://127.0.0.1:9".to_string(),
        ] {
            let result = d.kernel().broker().call_tool(KernelCallParams {
                instance: InstanceId::new(crate::mcp::servers::shell::ShellServer::INSTANCE_READONLY),
                tool: "shell_readonly".into(),
                arguments: serde_json::json!({"command": command, "run_in_background": false}),
            }, &call_context, tokio_util::sync::CancellationToken::new()).await.unwrap();
            let text = format!("{result:?}");
            if !result.is_error || !text.contains("read-only") {
                wrong.push(format!("{command}: {text}"));
            }
        }
        assert!(wrong.is_empty(), "mutating tools must refuse before dispatch:\n{}", wrong.join("\n"));
        assert!(!d.block_store().block_snapshots(context).unwrap().iter().any(|b| b.content == "readonly-must-not-write"));
        assert_eq!(d.block_store().get_block_snapshot(context, &block).unwrap().expect("the block stays").content, "kept block");
        assert_eq!(d.kernel().editor_state(editor).unwrap().text, "original");
        assert_eq!(d.kernel().editor_list().len(), 1, "refused vi must not allocate sessions");
        let mut failed_reads = Vec::new();
        for command in ["kj context list", "kj block list", "kj vi open --help", "cat /config/kernel/readonly-editor.txt",
            "kj help", "kj context create --help", "kj synth status", "kj synth help", "kj synth --help"] {
            let result = d.kernel().broker().call_tool(KernelCallParams {
                instance: InstanceId::new(crate::mcp::servers::shell::ShellServer::INSTANCE_READONLY), tool: "shell_readonly".into(),
                arguments: serde_json::json!({"command": command, "run_in_background": false}),
            }, &call_context, tokio_util::sync::CancellationToken::new()).await.unwrap();
            if result.is_error { failed_reads.push(format!("{command}: {result:?}")); }
        }
        assert!(failed_reads.is_empty(), "read-only inspection remains available: {}", failed_reads.join("\n"));
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    async fn assert_model_shell_cannot_reach_compose_draft(command: &str) {
        for read_only in [true, false] {
            let d = dispatcher_with_full_broker().await;
            let requester = PrincipalId::new();
            let performer = PrincipalId::new();
            let ctx = register_context(&d, Some("draft-isolation"), None, requester);
            d.block_store()
                .create_document(ctx, kaijutsu_types::DocKind::Conversation, None)
                .unwrap();
            grant_broad_binding(&d, ctx, false).await;
            let drafts = [(requester, "requester unfinished draft"), (performer, "performer unfinished draft")];
            for (principal, text) in drafts {
                d.block_store().edit_draft(ctx, principal, 0, text, 0).unwrap();
            }

            let kaish = EmbeddedKaish::for_context(
                &d,
                "draft-isolation",
                ShellIdentity {
                    requester, performer, reviewer: Some(requester),
                    context: ctx, session: SessionId::new(),
                },
                if read_only { ShellPolicy::ReadOnly } else { ShellPolicy::Agent }, ShellCwd::Context,
                None,
                Arc::new(NoopBlockSource),
            ).await.expect("materialize model shell");

            let ready = kaish.execute_with_options("echo shell-ready", ExecuteOptions::default())
                .await.unwrap();
            assert!(ready.ok(), "model shell must otherwise work: {}", ready.err);
            assert_eq!(ready.text_out().trim(), "shell-ready");

            let draft_id = d.block_store().draft_block(ctx, requester).unwrap().unwrap().id;
            let command = command.replace("{draft}", &draft_id.to_key())
                .replace("{context}", &ctx.to_hex());
            let result = kaish.execute_with_options(&command, ExecuteOptions::default())
                .await.expect("valid command must return an execution result");
            assert!(!result.ok(), "read_only={read_only}: {command} must fail, got {result:?}");
            for (principal, text) in drafts {
                assert!(!result.text_out().contains(text), "read_only={read_only}: draft leaked");
                let draft = d.block_store().draft_block(ctx, principal).unwrap().unwrap();
                assert_eq!(draft.content, text, "read_only={read_only}: {command} changed a draft");
            }
        }
    }

    #[tokio::test]
    async fn model_shells_cannot_reach_drafts_through_docs() {
        for command in [
            "cat /v/docs/{context}/{draft}",
            "echo replacement > /v/docs/{context}/{draft}",
            "rm /v/docs/{context}/{draft}",
        ] {
            assert_model_shell_cannot_reach_compose_draft(command).await;
        }
    }

    #[tokio::test]
    async fn model_shells_cannot_read_compose_draft() {
        assert_model_shell_cannot_reach_compose_draft("cat /v/input").await;
    }

    #[tokio::test]
    async fn model_shells_cannot_write_compose_draft() {
        assert_model_shell_cannot_reach_compose_draft("echo replacement > /v/input").await;
    }

    #[tokio::test]
    async fn model_shells_cannot_clear_compose_draft() {
        assert_model_shell_cannot_reach_compose_draft("rm /v/input").await;
    }

    /// Unknown commands must fail promptly even with the full broker registry.
    #[tokio::test]
    async fn unknown_command_fails_fast_exec_denied_shell() {
        let d = dispatcher_with_full_broker().await;
        let principal = PrincipalId::new();
        // register_context grants a broad loadout but NOT Exec, so this
        // materializes a Deny shell; the broad binding makes the fall-through
        // walk every registered server.
        let ctx = register_context(&d, Some("deny"), None, principal);
        grant_broad_binding(&d, ctx, false).await;

        let kaish = EmbeddedKaish::for_context(
            &d,
            "unknown-cmd-deny",
            ShellIdentity {
                requester: principal, performer: principal, reviewer: None,
                context: ctx, session: SessionId::new(),
            },
            ShellPolicy::Agent, ShellCwd::Context,
            None,
            Arc::new(NoopBlockSource),
        )
            .await
            .expect("materialize context shell");

        let res = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            kaish.execute_with_options("mount", ExecuteOptions::default()),
        )
        .await
        .expect("unknown command must fail fast, not hang the shell timeout")
        .expect("exec returns");
        assert_eq!(
            res.code, 127,
            "unknown command should be command-not-found (127): {}",
            res.err
        );
    }

    /// Read-only shells deny host execution and resolve unknown names promptly.
    #[tokio::test]
    async fn unknown_command_fails_fast_read_only_shell() {
        let d = dispatcher_with_full_broker().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("toolie"), None, principal);
        grant_broad_binding(&d, ctx, false).await;

        let kaish = EmbeddedKaish::for_context(
            &d,
            "unknown-cmd-ro",
            ShellIdentity {
                requester: principal, performer: principal, reviewer: None,
                context: ctx, session: SessionId::new(),
            },
            ShellPolicy::ReadOnly, ShellCwd::Context,
            None,
            Arc::new(NoopBlockSource),
        )
            .await
            .expect("materialize read-only context shell");

        let res = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            kaish.execute_with_options("mount", ExecuteOptions::default()),
        )
        .await
        .expect("unknown command must fail fast in a read-only shell, not hang")
        .expect("exec returns");
        assert_eq!(
            res.code, 127,
            "unknown command should be command-not-found (127): {}",
            res.err
        );
    }

    /// Even when `Capability::Exec` is granted, an unbound in-kernel shell
    /// keeps `ExternalExec::Deny` and refuses host subprocesses without hanging.
    #[tokio::test]
    async fn unknown_command_fails_fast_exec_granted_shell() {
        let d = dispatcher_with_full_broker().await;
        d.kernel()
            .mount("/", crate::vfs::backends::LocalBackend::read_only("/"))
            .await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("allow"), None, principal);
        grant_broad_binding(&d, ctx, true).await;

        let kaish = EmbeddedKaish::for_context(
            &d,
            "unknown-cmd-allow",
            ShellIdentity {
                requester: principal, performer: principal, reviewer: None,
                context: ctx, session: SessionId::new(),
            },
            ShellPolicy::Agent, ShellCwd::Context,
            None,
            Arc::new(NoopBlockSource),
        )
            .await
            .expect("materialize context shell");

        // In-kernel host exec is permanently disabled: `id` must be refused with 127.
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            kaish.execute_with_options("id", ExecuteOptions::default()),
        )
        .await
        .expect("`id` must fail fast, not hang the shell timeout")
        .expect("exec returns");
        assert_eq!(
            res.code, 127,
            "in-kernel host exec must be denied even with Capability::Exec: {}",
            res.err
        );
        assert!(
            res.err.contains("external commands are disabled"),
            "expected external-command denial, got: {}",
            res.err
        );

        // A name on neither PATH nor the registry falls through and must 127.
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            kaish.execute_with_options(
                "definitely_not_a_real_binary_kaijutsu_xyz",
                ExecuteOptions::default(),
            ),
        )
        .await
        .expect("unknown command must fail fast, not hang the shell timeout")
        .expect("exec returns");
        assert_eq!(
            res.code, 127,
            "unknown command should be command-not-found (127): {}",
            res.err
        );
    }

    #[tokio::test]
    async fn captured_environment_matches_materialized_scope_and_exec_policy() {
        let d = dispatcher_with_full_broker().await;
        d.kernel().mount("/", crate::vfs::backends::LocalBackend::read_only("/")).await;
        let cwd = tempfile::tempdir().unwrap();
        let principal = PrincipalId::new();
        let context = register_context(&d, Some("effective-env"), None, principal);
        grant_broad_binding(&d, context, true).await;
        d.kernel_db().lock().upsert_context_shell(&crate::kernel_db::ContextShellRow {
            context_id: context, cwd: Some(cwd.path().to_string_lossy().into_owned()), updated_at: 0,
        }).unwrap();
        for (read_only, overridden) in [(false, false), (true, false), (false, true), (true, true)] {
            if overridden {
                let db = d.kernel_db().lock();
                for (name, value) in [("HOME", "/configured-home"), ("PWD", "/configured-pwd"), ("PATH", "/configured-bin")] {
                    db.set_context_env(context, name, value).unwrap();
                }
            }
            let inputs = ContextShellInputs::load(d.kernel(), context, read_only, ShellCwd::Context).await.unwrap();
            let captured = inputs.environment();
            let shell = EmbeddedKaish::for_context(&d, "effective-env", ShellIdentity {
                requester: principal, performer: principal, reviewer: None, context, session: SessionId::new(),
            }, if read_only { ShellPolicy::ReadOnly } else { ShellPolicy::Agent },
                ShellCwd::Context, None, Arc::new(NoopBlockSource)).await.unwrap();
            let expected_path = if overridden {
                Some("/configured-bin")
            } else if read_only {
                d.kernel().host_path()
            } else {
                None
            };
            assert_eq!(captured.get("PATH").map(String::as_str), expected_path);
            for name in ["HOME", "PWD", "PATH", "UNSET"] {
                let value = shell.get_var(name).await.map(|value| kaish_kernel::interpreter::value_to_string(&value));
                assert_eq!(value.as_ref(), captured.get(name), "{name}, read_only={read_only}");
                if let Some(value) = captured.get(name) {
                    let result = shell.execute_with_options(&format!("echo \"${name}\""), ExecuteOptions::default()).await.unwrap();
                    assert_eq!(result.code, 0, "{name}: {}", result.err);
                    assert_eq!(result.text_out(), format!("{value}\n"), "{name}, read_only={read_only}");
                }
            }
            assert_eq!(shell.cwd().await, cwd.path());
        }
    }

    /// Every invocation reads the context's durable environment.
    #[tokio::test]
    async fn materialized_shell_restores_durable_exports_and_vfs_cwd() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("here"), None, principal);
        use crate::vfs::VfsOps;
        d.kernel().mount("/scratch", crate::vfs::MemoryBackend::new()).await;
        d.kernel().vfs().mkdir(std::path::Path::new("/scratch/work"), 0o755).await.unwrap();
        let special = "it's a $HOME test\nwith a second line";
        {
            let db = d.kernel_db().lock();
            db.upsert_context_shell(&crate::kernel_db::ContextShellRow {
                context_id: ctx, cwd: Some("/scratch/work".into()), updated_at: 0,
            }).unwrap();
            db.set_context_env(ctx, "SPECIAL", special).unwrap();
            db.set_context_env(ctx, "NUMBER", "42").unwrap();
        }

        // L1: set a durable env var on the context.
        d.kernel_db()
            .lock()
            .set_context_env(ctx, "FOO", "bar")
            .unwrap();

        let kaish = EmbeddedKaish::for_context(
            &d,
            "test-ctx-shell",
            ShellIdentity {
                requester: principal, performer: principal, reviewer: None,
                context: ctx, session: SessionId::new(),
            },
            ShellPolicy::Agent, ShellCwd::Context,
            None,
            Arc::new(NoopBlockSource),
        )
            .await
            .expect("materialize context shell");
        assert_eq!(kaish.cwd().await, std::path::Path::new("/scratch/work"));
        let exported = kaish.exported_vars().await;
        assert!(exported.contains(&("SPECIAL".into(), special.into())));
        assert!(exported.contains(&("NUMBER".into(), "42".into())));

        let result = kaish
            .execute_with_options("echo $FOO", ExecuteOptions::default())
            .await
            .expect("run echo");
        assert_eq!(
            result.text_out().trim(),
            "bar",
            "durable context_env FOO should seed the materialized shell",
        );
    }

    /// `docs/character-authority.md`, "The rule": a context with an empty egress list
    /// reaches nothing, loopback included; after `--egress-allow 127.0.0.1`
    /// the same context's shell reaches a local mock server. Driven through
    /// a real context shell (`EmbeddedKaish::for_context`), not by calling
    /// `curl_tool` directly, so the wiring in `configure_tools` is what gets
    /// exercised. The shell reads the rows when it is built, so granting the
    /// host requires a fresh shell for the second command — matching "a
    /// running `curl` keeps the list it started with".
    ///
    /// Multi-thread runtime, deliberately: `kaish-tools-curl`'s ureq backend
    /// runs its blocking HTTP call directly on a current-thread runtime
    /// (`block_in_place_compat`), which would starve the `tokio::spawn`'d
    /// mock server below on the same executor and hang until `curl`'s own
    /// timeout fired.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn context_curl_reaches_loopback_only_after_the_context_grants_it() {
        use tokio::io::AsyncWriteExt;

        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("curl-egress"), None, principal);
        let identity = ShellIdentity {
            requester: principal, performer: principal, reviewer: None,
            context: ctx, session: SessionId::new(),
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
            stream.shutdown().await.unwrap();
        });
        let url = format!("http://127.0.0.1:{port}/");

        // Empty list: refused before any connection opens — the mock server
        // never sees a request for this call.
        let kaish = EmbeddedKaish::for_context(
            &d, "curl-egress-empty", identity, ShellPolicy::Agent, ShellCwd::Context,
            None, Arc::new(NoopBlockSource),
        ).await.unwrap();
        let refused = kaish
            .execute_with_options(&format!("curl {url}"), ExecuteOptions::default())
            .await
            .unwrap();
        assert!(!refused.ok(), "an empty egress list must refuse a loopback host: {}", refused.err);

        // Grant loopback, then rebuild the shell to pick up the change.
        d.kernel_db().lock().add_context_egress(ctx, "127.0.0.1").unwrap();
        let kaish = EmbeddedKaish::for_context(
            &d, "curl-egress-granted", identity, ShellPolicy::Agent, ShellCwd::Context,
            None, Arc::new(NoopBlockSource),
        ).await.unwrap();
        let allowed = kaish
            .execute_with_options(&format!("curl {url}"), ExecuteOptions::default())
            .await
            .unwrap();
        assert!(allowed.ok(), "granting 127.0.0.1 must let curl reach the mock server: {}", allowed.err);
        assert_eq!(allowed.text_out(), "ok");

        server.await.unwrap();
    }

    /// Transient scope is isolated across invocations of a shared context.
    #[tokio::test]
    async fn materializations_are_independent_per_principal() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let alice = PrincipalId::new();
        let bob = PrincipalId::new();
        let ctx = register_context(&d, Some("shared"), None, alice);

        let ka = EmbeddedKaish::for_context(
            &d,
            "alice",
            ShellIdentity {
                requester: alice, performer: alice, reviewer: None,
                context: ctx, session: SessionId::new(),
            },
            ShellPolicy::Agent, ShellCwd::Context,
            None,
            Arc::new(NoopBlockSource),
        )
            .await
            .expect("materialize for alice");
        let kb = EmbeddedKaish::for_context(
            &d,
            "bob",
            ShellIdentity {
                requester: bob, performer: bob, reviewer: None,
                context: ctx, session: SessionId::new(),
            },
            ShellPolicy::Agent, ShellCwd::Context,
            None,
            Arc::new(NoopBlockSource),
        )
            .await
            .expect("materialize for bob");

        // A var set in one instance's scope must not bleed into the other —
        // transients are per-invocation, the durable channel is the DB.
        ka.execute_with_options("export ONLY_ALICE=1", ExecuteOptions::default())
            .await
            .expect("set in alice");
        let leaked = kb
            .execute_with_options("echo \"[$ONLY_ALICE]\"", ExecuteOptions::default())
            .await
            .expect("read in bob");
        assert_eq!(
            leaked.text_out().trim(),
            "[]",
            "transient scope must not leak between materialized instances",
        );
    }

    /// A plain (non-exported) variable stays inside its shell: neither another
    /// principal's shell nor a fresh materialization for the same principal
    /// sees it. Companion to the exported-variable check above.
    #[tokio::test]
    async fn unexported_variable_does_not_leak_to_another_shell() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let alice = PrincipalId::new();
        let bob = PrincipalId::new();
        let ctx = register_context(&d, Some("shared-plain"), None, alice);
        let mk = |name: &'static str, principal: PrincipalId| {
            let d = d.clone();
            async move {
                EmbeddedKaish::for_context(
                    &d,
                    name,
                    ShellIdentity {
                        requester: principal, performer: principal, reviewer: None,
                        context: ctx, session: SessionId::new(),
                    },
                    ShellPolicy::Agent, ShellCwd::Context,
                    None,
                    Arc::new(NoopBlockSource),
                )
                    .await
                    .expect("materialize shell")
            }
        };
        let ka = mk("alice", alice).await;
        let kb = mk("bob", bob).await;

        // Run through the durable write-back, as a shell call does.
        let before = crate::runtime::shell_state::snapshot_shell_state(&ka).await;
        let own = ka
            .execute_with_options("LOCAL_ONLY=1; echo \"[$LOCAL_ONLY]\"", ExecuteOptions::default())
            .await
            .expect("set in alice");
        assert_eq!(own.text_out().trim(), "[1]", "control: the setter sees its own variable");
        let after = crate::runtime::shell_state::snapshot_shell_state(&ka).await;
        crate::runtime::shell_state::persist_shell_state(d.kernel_db(), ctx, &before, &after)
            .expect("persist shell state");

        for (who, shell) in [("bob", &kb), ("a fresh alice", &mk("alice-2", alice).await)] {
            let leaked = shell
                .execute_with_options("echo \"[$LOCAL_ONLY]\"", ExecuteOptions::default())
                .await
                .expect("read in other shell");
            assert_eq!(
                leaked.text_out().trim(),
                "[]",
                "an unexported variable must not reach {who}",
            );
        }
    }

    /// Model synthesis sees context blocks; rc and hook sources are empty.
    #[tokio::test]
    async fn block_source_surfaces_real_blocks_where_noop_is_blind() {
        use crate::runtime::synthesis::NoopBlockSource;
        use kaijutsu_index::BlockSource as _;
        use kaijutsu_types::{BlockKind, ContentType, DocKind, Role, Status};

        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("synth"), None, principal);

        // Seed one block into the context's document.
        d.block_store()
            .create_document(ctx, DocKind::Conversation, None)
            .expect("create document");
        d.block_store()
            .insert_block(
                ctx,
                None,
                None,
                Role::Model,
                BlockKind::Text,
                "hello synthesis",
                Status::Done,
                ContentType::Plain,
            )
            .expect("insert block");

        // The real source sees the block; NoopBlockSource (rc/hook path) does not.
        let real = d
            .block_source()
            .block_snapshots(ctx)
            .expect("real snapshots");
        assert!(
            !real.is_empty(),
            "block_source must surface the context's blocks (the synthesis fix)",
        );
        let noop = NoopBlockSource
            .block_snapshots(ctx)
            .expect("noop snapshots");
        assert!(
            noop.is_empty(),
            "NoopBlockSource is the degraded path — it surfaces nothing",
        );

        // The index install round-trips (server wires it at bootstrap; None
        // when embeddings are off — the model shell then degrades gracefully).
        assert!(
            d.semantic_index().is_none(),
            "no index installed by default"
        );
        d.set_semantic_index(None);
        assert!(d.semantic_index().is_none());
    }

    // ── read-only `git` (runtime/git_tool.rs) ──
    //
    // A `ShellPolicy::ReadOnly` shell never grants host exec, so an
    // unregistered `git` reports kaish's generic "external commands are
    // disabled" (exit 127) and a director review's `git status`/`git diff`
    // becomes an approval ask instead of an inspection. These pin the
    // registered builtin's actual behavior: its own refusal outside a
    // repository, and a real repository read end to end.

    /// Build a real repository with a dirty working tree using the HOST
    /// `git` binary directly (`std::process::Command`), OUTSIDE the kaish
    /// shell under test. CLAUDE.md: "Tests should deny host subprocess
    /// execution unless they test subprocess behavior" — this is fixture
    /// setup, not the shell's own execution path; the read-only
    /// `EmbeddedKaish` built from it still has `ExternalExec::Deny` and can
    /// never itself spawn a process. The host `git` binary building the
    /// fixture is a separate concern from the in-process, no-exec
    /// `kaish-tools-git` tool this test exercises.
    fn git_fixture_repo_with_a_modified_file() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .expect("host git must be on PATH to build the test fixture");
            assert!(status.success(), "git {args:?} failed to set up the fixture");
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "kaijutsu test fixture"]);
        std::fs::write(dir.path().join("tracked.txt"), "original\n").unwrap();
        run(&["add", "tracked.txt"]);
        run(&["commit", "-q", "-m", "initial"]);
        // Dirty the working tree after the commit so `git status` has
        // something to report.
        std::fs::write(dir.path().join("tracked.txt"), "modified\n").unwrap();
        dir
    }

    /// Materialize a `ShellPolicy::ReadOnly` shell rooted at `cwd`, over a
    /// real (read-only-mounted) host filesystem — the shape a director's
    /// review shell runs in, minus the full broker wiring this doesn't need
    /// (git construction never reaches `binding_checked`: `ContextShellInputs::load`
    /// short-circuits `external_exec` to `Deny` for `read_only`, so no
    /// context binding row is required).
    async fn read_only_shell_rooted_at(
        d: &Arc<KjDispatcher>,
        name: &str,
        cwd: &std::path::Path,
    ) -> EmbeddedKaish {
        d.kernel().mount("/", crate::vfs::backends::LocalBackend::read_only("/")).await;
        let principal = PrincipalId::new();
        let ctx = register_context(d, Some(name), None, principal);
        d.kernel_db().lock().upsert_context_shell(&crate::kernel_db::ContextShellRow {
            context_id: ctx, cwd: Some(cwd.to_string_lossy().into_owned()), updated_at: 0,
        }).unwrap();
        EmbeddedKaish::for_context(d, name, ShellIdentity {
            requester: principal, performer: principal, reviewer: None,
            context: ctx, session: SessionId::new(),
        }, ShellPolicy::ReadOnly, ShellCwd::Context, None, Arc::new(NoopBlockSource))
            .await
            .expect("materialize read-only context shell")
    }

    /// In a directory that is not a repository, `git info` must return the
    /// builtin's own "no repository" refusal (exit 1) — not kaish's generic
    /// "external commands are disabled" (exit 127), which is what a read-only
    /// shell reports for any unregistered command today. This is the RED
    /// case: it fails until the `git` tool is registered for `ShellPolicy::ReadOnly`.
    #[tokio::test]
    async fn read_only_shell_git_info_outside_a_repo_reports_no_repository() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let not_a_repo = tempfile::tempdir().unwrap();
        let kaish = read_only_shell_rooted_at(&d, "git-no-repo", not_a_repo.path()).await;

        let result = kaish
            .execute_with_options("git info", ExecuteOptions::default())
            .await
            .unwrap();
        assert!(!result.ok(), "git info outside a repository must fail: {result:?}");
        assert_eq!(
            result.code, 1,
            "must be the git tool's own NotARepository refusal (exit 1), not kaish's \
             external-command-disabled refusal (exit 127): {result:?}"
        );
        assert!(
            result.err.contains("no repository"),
            "must name the git-level refusal, not \"external commands are disabled\": {}",
            result.err
        );
        assert!(
            !result.err.contains("external commands are disabled"),
            "an unregistered command's refusal must not leak through: {}",
            result.err
        );
    }

    /// A read-only shell whose cwd is a real git repository runs `git status`
    /// successfully and reports the modified file — the builtin actually
    /// works end to end (schema, dispatch, real host-path discovery through
    /// `resolve_real_path`), not just "refuses cleanly outside a repo".
    #[tokio::test]
    async fn read_only_shell_git_status_reports_a_modified_file_in_a_real_repo() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let repo = git_fixture_repo_with_a_modified_file();
        let kaish = read_only_shell_rooted_at(&d, "git-status-real-repo", repo.path()).await;

        let result = kaish
            .execute_with_options("git status", ExecuteOptions::default())
            .await
            .unwrap();
        assert!(result.ok(), "git status in a real repo must succeed: {result:?}");
        assert!(
            result.text_out().contains("tracked.txt"),
            "must report the modified file: {}",
            result.text_out()
        );

        // `git diff` (unstaged, index vs. worktree) — the second half of the
        // banto review idiom this change exists for. This build has no
        // `--stat` flag (`kaish-tools-git` 0.9.0's `git diff` reports the
        // typed per-file model, not a patch-style stat summary — see
        // `docs/instrument-design.md` §B.4 in `~/src/kaish-extras`); bare
        // `git diff` is the closest available equivalent and still names the
        // changed file.
        let diff = kaish
            .execute_with_options("git diff", ExecuteOptions::default())
            .await
            .unwrap();
        assert!(diff.ok(), "git diff in a real repo must succeed: {diff:?}");
        assert!(
            diff.text_out().contains("tracked.txt"),
            "diff must name the changed file: {}",
            diff.text_out()
        );
    }

    /// The read-only shell refuses `python3` as it refuses any host program:
    /// exit 127 and the same message an unwrapped program gets. The python
    /// wrapper is registered only where host exec is allowed.
    #[tokio::test]
    async fn read_only_shell_refuses_python_like_any_host_program() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let dir = tempfile::tempdir().unwrap();
        let kaish = read_only_shell_rooted_at(&d, "python-read-only", dir.path()).await;
        let refuse = |name: &str| format!("{name} -c 'print(1)'");

        let python = kaish.execute_with_options(&refuse("python3"), ExecuteOptions::default()).await.unwrap();
        let other = kaish.execute_with_options(&refuse("perl"), ExecuteOptions::default()).await.unwrap();
        assert_eq!(python.code, 127, "{python:?}");
        assert!(python.err.contains("external commands are disabled on this shell"), "{python:?}");
        assert_eq!(python.err.replace("python3", "NAME"), other.err.replace("perl", "NAME"),
            "python3 and an unwrapped program must get the same refusal");
        let typed = kaish.execute_with_options("type -t python3", ExecuteOptions::default()).await.unwrap();
        assert_ne!(typed.text_out().trim(), "builtin", "no python wrapper on a read-only shell: {typed:?}");
    }

    /// The writable shell does not carry the read-only `git` builtin: `git
    /// info` there is not this crate's tool, so it never produces the
    /// builtin's `gix_pins` marker (unique to `kaish-tools-git`'s JSON
    /// output — real host `git` has no `info` subcommand at all). Cheapest
    /// honest signal that registration stayed scoped to the read-only shell,
    /// without depending on whether a host `git` binary is even reachable.
    #[tokio::test]
    async fn writable_shell_has_no_git_builtin() {
        let d = Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().mount("/", crate::vfs::backends::LocalBackend::read_only("/")).await;
        let repo = git_fixture_repo_with_a_modified_file();
        let principal = PrincipalId::new();
        let ctx = register_context(&d, Some("git-writable"), None, principal);
        d.kernel_db().lock().upsert_context_shell(&crate::kernel_db::ContextShellRow {
            context_id: ctx, cwd: Some(repo.path().to_string_lossy().into_owned()), updated_at: 0,
        }).unwrap();
        let kaish = EmbeddedKaish::for_context(&d, "git-writable", ShellIdentity {
            requester: principal, performer: principal, reviewer: None,
            context: ctx, session: SessionId::new(),
        }, ShellPolicy::Agent, ShellCwd::Context, None, Arc::new(NoopBlockSource))
            .await
            .expect("materialize writable context shell");

        let result = kaish
            .execute_with_options("git info", ExecuteOptions::default())
            .await
            .unwrap();
        assert!(
            !result.text_out().contains("gix_pins"),
            "the writable shell must not carry the read-only git builtin: {result:?}"
        );
    }

    /// `/config` for the shells, file tools and editor of a kernel whose rc
    /// tree is guarded as the server guards it. Returns the dispatcher, the
    /// rc tree's host directory, the non-person character and the person.
    async fn config_fixture() -> (Arc<KjDispatcher>, std::path::PathBuf, PrincipalId, PrincipalId) {
        use crate::vfs::VfsOps;
        let d = dispatcher_with_full_broker().await;
        let rc_host = d.kernel().vfs().real_path(std::path::Path::new(kaijutsu_types::paths::RC_ROOT)).await.unwrap().unwrap();
        d.kernel().mount(kaijutsu_types::paths::RC_ROOT, crate::vfs::AuthorityGuard::new(
            crate::vfs::LocalBackend::new(&rc_host), &rc_host)).await;
        let agent = d.kernel_db().lock().get_character_by_name(TEST_PERFORMER).unwrap().unwrap().principal_id;
        let person = test_reviewer_principal();
        for (path, text) in [("/config/kernel/held.txt", "held"), ("/config/rc/kohai/held.txt", "held")] {
            d.kernel().vfs().write_all(std::path::Path::new(path), text.as_bytes()).await.unwrap();
        }
        d.kernel().mount("/scratch", crate::vfs::backends::MemoryBackend::new()).await;
        d.kernel().vfs().write_all(std::path::Path::new("/scratch/loose.txt"), b"loose").await.unwrap();
        (d, rc_host, agent, person)
    }

    async fn shell_for(d: &Arc<KjDispatcher>, performer: PrincipalId, policy: ShellPolicy) -> EmbeddedKaish {
        let context = register_context(d, None, None, performer);
        grant_broad_binding(d, context, false).await;
        EmbeddedKaish::for_context(d, "config-writes", ShellIdentity {
            requester: performer, performer, reviewer: None, context, session: SessionId::new(),
        }, policy, ShellCwd::Context, None, Arc::new(NoopBlockSource)).await.unwrap()
    }

    /// Every way a shell changes a file, aimed at both trees.
    fn config_changes() -> Vec<String> {
        let mut commands = Vec::new();
        for tree in ["/config/kernel", "/config/rc/kohai"] {
            commands.extend([
                format!("echo new > {tree}/new.txt"),
                format!("echo more >> {tree}/held.txt"),
                format!("echo over > {tree}/held.txt"),
                format!("rm {tree}/held.txt"),
                format!("mv {tree}/held.txt {tree}/moved.txt"),
                format!("mv {tree}/held.txt /scratch/out.txt"),
                format!("mv /scratch/loose.txt {tree}/in.txt"),
                format!("mkdir {tree}/fresh"),
                format!("touch {tree}/held.txt"),
                format!("ln -s /scratch/loose.txt {tree}/link"),
            ]);
        }
        commands
    }

    async fn config_unchanged(d: &Arc<KjDispatcher>) -> Vec<String> {
        use crate::vfs::VfsOps;
        let mut changed = Vec::new();
        for tree in ["/config/kernel", "/config/rc/kohai"] {
            let held = d.kernel().vfs().read_all(std::path::Path::new(&format!("{tree}/held.txt"))).await;
            if held.as_deref().ok() != Some(b"held".as_slice()) { changed.push(format!("{tree}/held.txt: {held:?}")); }
            for name in ["new.txt", "moved.txt", "in.txt", "fresh", "link"] {
                let path = format!("{tree}/{name}");
                if d.kernel().vfs().exists(std::path::Path::new(&path)).await { changed.push(path); }
            }
        }
        if !d.kernel().vfs().exists(std::path::Path::new("/scratch/loose.txt")).await { changed.push("/scratch/loose.txt moved".into()); }
        changed
    }

    /// A model's shell reads `/config` and changes nothing there; each
    /// refusal names the character and the setting a person changes.
    #[tokio::test]
    async fn a_characters_shell_reads_config_and_changes_nothing_there() {
        let (d, _, agent, _) = config_fixture().await;
        let kaish = shell_for(&d, agent, ShellPolicy::Agent).await;
        let mut wrong = Vec::new();
        for command in config_changes() {
            let result = kaish.execute_with_options(&command, ExecuteOptions::default()).await.unwrap();
            if result.ok() || !result.err.contains(&format!("read-only for {TEST_PERFORMER}"))
                || !result.err.contains(&format!("rc/{TEST_PERFORMER}/config-writes.toml"))
            {
                wrong.push(format!("{command}: {result:?}"));
            }
        }
        assert!(wrong.is_empty(), "a character's shell must refuse every change:\n{}", wrong.join("\n"));
        assert_eq!(config_unchanged(&d).await, Vec::<String>::new());
        for read in ["cat /config/kernel/held.txt", "cat /config/rc/kohai/held.txt", "ls /config/rc"] {
            let result = kaish.execute_with_options(read, ExecuteOptions::default()).await.unwrap();
            assert!(result.ok(), "{read}: {result:?}");
        }
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// Every spelling of a `/config` path is judged where it lands: `..`,
    /// `.`, doubled slashes, and a link from a writable mount into a tree.
    #[tokio::test]
    async fn spellings_of_a_config_path_are_refused_too() {
        use crate::vfs::VfsOps;
        let (d, _, agent, _) = config_fixture().await;
        let kernel_host = d.kernel().vfs().real_path(std::path::Path::new("/config/kernel")).await.unwrap().unwrap();
        let work = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&kernel_host, work.path().join("cfg")).unwrap();
        std::os::unix::fs::symlink(kernel_host.join("held.txt"), work.path().join("held-link")).unwrap();
        d.kernel().mount("/work", crate::vfs::LocalBackend::new(work.path())).await;
        let kaish = shell_for(&d, agent, ShellPolicy::Agent).await;
        let mut wrong = Vec::new();
        for command in [
            "echo x > /config/kernel/../kernel/spelled.txt",
            "echo x > /config/./kernel/spelled.txt",
            "echo x > //config/kernel/spelled.txt",
            "echo x > /config//kernel/spelled.txt",
            "echo x > /config/rc/kohai/../../kernel/spelled.txt",
            "echo x > /scratch/../config/kernel/spelled.txt",
            "echo x > /work/cfg/spelled.txt",
            "echo x >> /work/held-link",
            "rm /work/cfg/held.txt",
            "rm /config/kernel/sub/../held.txt",
        ] {
            let result = kaish.execute_with_options(command, ExecuteOptions::default()).await.unwrap();
            if result.ok() {
                wrong.push(format!("{command}: {result:?}"));
            }
        }
        assert!(wrong.is_empty(), "every spelling must be refused:\n{}", wrong.join("\n"));
        assert!(!kernel_host.join("spelled.txt").exists());
        assert_eq!(std::fs::read_to_string(kernel_host.join("held.txt")).unwrap(), "held");
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn kaishd_bound_rc_keeps_kernel_tools_without_workspace_state_or_host_exec() {
        let (d, _, agent, _) = config_fixture().await;
        let context = register_context(&d, None, None, agent);
        grant_broad_binding(&d, context, true).await;
        assert!(d.kernel().broker().binding_checked(&context).await.unwrap().allows(&crate::mcp::Capability::Exec));
        {
            let db = d.kernel_db().lock();
            db.upsert_context_shell(&crate::kernel_db::ContextShellRow {
                context_id: context, cwd: Some("/scratch".into()), updated_at: 0,
            }).unwrap();
            for key in ["HOME", "PATH", "PWD", "WORKSPACE_SECRET"] {
                db.set_context_env(context, key, "/scratch").unwrap();
            }
            db.insert_execution_binding(context, &crate::execution::Binding {
                provider: "key".into(), fingerprint: "key".into(), workspace: "project".into(), generation: "one".into(),
            }).unwrap();
        }
        let shell = EmbeddedKaish::for_context(&d, "bound-rc", ShellIdentity {
            requester: agent, performer: agent, reviewer: None, context, session: SessionId::new(),
        }, ShellPolicy::Rc(RcAuthority::for_test()), ShellCwd::Context, None, Arc::new(NoopBlockSource)).await.unwrap();
        assert_eq!(shell.cwd().await, std::path::Path::new(kaijutsu_types::paths::RC_ROOT));
        for key in ["HOME", "PWD"] {
            let value = shell.get_var(key).await.unwrap();
            assert_eq!(kaish_kernel::interpreter::value_to_string(&value), kaijutsu_types::paths::RC_ROOT);
        }
        for key in ["PATH", "WORKSPACE_SECRET"] {
            assert!(shell.get_var(key).await.is_none(), "{key}");
        }
        for command in ["kj help", "echo configured > /config/kernel/rc-test.txt"] {
            let result = shell.execute_with_options(command, ExecuteOptions::default()).await.unwrap();
            assert!(result.ok(), "{command}: {result:?}");
        }
        let result = shell.execute_with_options("/usr/bin/id", ExecuteOptions::default()).await.unwrap();
        assert_eq!(result.code, 127, "{result:?}");
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// The person's own shell and the rc lifecycle write `/config` as before.
    #[tokio::test]
    async fn the_person_and_the_rc_lifecycle_still_write_config() {
        use crate::vfs::VfsOps;
        for who in ["person", "rc"] {
            let (d, _, agent, person) = config_fixture().await;
            let kaish = if who == "person" {
                shell_for(&d, person, ShellPolicy::Agent).await
            } else {
                shell_for(&d, agent, ShellPolicy::Rc(crate::rc::RcAuthority::for_test())).await
            };
            for command in ["echo new > /config/kernel/new.txt", "echo more >> /config/rc/kohai/held.txt",
                "mkdir /config/kernel/fresh", "mv /config/kernel/held.txt /config/kernel/moved.txt"] {
                let result = kaish.execute_with_options(command, ExecuteOptions::default()).await.unwrap();
                assert!(result.ok(), "{who}: {command}: {result:?}");
            }
            assert_eq!(d.kernel().vfs().read_all(std::path::Path::new("/config/kernel/new.txt")).await.unwrap(), b"new\n");
            assert!(d.kernel().vfs().exists(std::path::Path::new("/config/kernel/moved.txt")).await, "{who}");
            d.kernel().shutdown_runtime_worker().await.unwrap();
        }
    }

    /// A person's `config-writes.toml` admits its paths and nothing else,
    /// and no grant reaches the grant files themselves.
    #[tokio::test]
    async fn a_grant_admits_only_its_paths_and_never_the_grant_file() {
        use crate::vfs::VfsOps;
        let (d, rc_host, agent, _) = config_fixture().await;
        let grant_dir = rc_host.join(TEST_PERFORMER);
        std::fs::create_dir_all(&grant_dir).unwrap();
        std::fs::write(grant_dir.join("config-writes.toml"),
            "version = 1\nwrite = [\"/config/kernel/granted\", \"/config/rc\"]\n").unwrap();
        std::fs::create_dir_all(d.kernel().vfs().real_path(std::path::Path::new("/config/kernel")).await.unwrap().unwrap().join("granted")).unwrap();
        let kaish = shell_for(&d, agent, ShellPolicy::Agent).await;
        for command in ["echo ok > /config/kernel/granted/a.txt", "echo ok > /config/rc/kohai/a.txt"] {
            let result = kaish.execute_with_options(command, ExecuteOptions::default()).await.unwrap();
            assert!(result.ok(), "{command}: {result:?}");
        }
        for command in ["echo no > /config/kernel/other.txt", "echo no > /config/kernel/granted-not.txt",
            "mv /config/kernel/granted /config/kernel/elsewhere",
            // No link inside a tree, even under the grant (`ConfigWrites::check_link`).
            "ln -s /scratch/loose.txt /config/kernel/granted/link"] {
            let result = kaish.execute_with_options(command, ExecuteOptions::default()).await.unwrap();
            assert!(!result.ok() && result.err.contains("read-only for"), "{command}: {result:?}");
        }
        // The grant covers `/config/rc`, yet the character cannot widen it:
        // the grant files are host-only.
        for command in [
            format!("echo 'version = 1' > /config/rc/{TEST_PERFORMER}/config-writes.toml"),
            format!("echo \"write = ['/config']\" >> /config/rc/{TEST_PERFORMER}/config-writes.toml"),
            format!("rm /config/rc/{TEST_PERFORMER}/config-writes.toml"),
            format!("mv /config/rc/{TEST_PERFORMER} /config/rc/elsewhere"),
            format!("echo 'version = 1' > /config/rc/{TEST_PERFORMER}/authority.toml"),
        ] {
            let result = kaish.execute_with_options(&command, ExecuteOptions::default()).await.unwrap();
            assert!(!result.ok(), "{command}: {result:?}");
        }
        assert_eq!(std::fs::read_to_string(grant_dir.join("config-writes.toml")).unwrap(),
            "version = 1\nwrite = [\"/config/kernel/granted\", \"/config/rc\"]\n");
        assert!(!d.kernel().vfs().exists(std::path::Path::new("/config/kernel/other.txt")).await);
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// The kernel file tools refuse what the shell refuses, before the file
    /// cache holds anything.
    #[tokio::test]
    async fn file_tools_refuse_a_characters_config_writes() {
        use crate::mcp::{CallContext, InstanceId, KernelCallParams};
        use crate::vfs::VfsOps;
        let (d, _, agent, person) = config_fixture().await;
        let file = InstanceId::new(crate::mcp::servers::file::FileToolsServer::INSTANCE);
        let call = |who: PrincipalId, tool: &str, arguments: serde_json::Value| {
            let d = d.clone();
            let tool = tool.to_string();
            let file = file.clone();
            async move {
                let context = register_context(&d, None, None, who);
                grant_broad_binding(&d, context, false).await;
                let mut ctx = CallContext::new(who, context, SessionId::new(), d.kernel_id());
                ctx.cwd = Some("/".into());
                d.kernel().broker().call_tool(KernelCallParams { instance: file, tool: tool.into(), arguments },
                    &ctx, tokio_util::sync::CancellationToken::new()).await.unwrap()
            }
        };
        for (tool, args) in [
            ("write", serde_json::json!({"path": "/config/kernel/new.txt", "content": "new"})),
            ("write", serde_json::json!({"path": "/config/rc/kohai/held.txt", "content": "over"})),
            ("edit", serde_json::json!({"path": "/config/kernel/held.txt", "old_string": "held", "new_string": "edited"})),
            ("edit", serde_json::json!({"path": "/config/kernel/created.txt", "old_string": "", "new_string": "new"})),
        ] {
            let result = call(agent, tool, args.clone()).await;
            let text = format!("{result:?}");
            assert!(result.is_error && text.contains(&format!("read-only for {TEST_PERFORMER}")), "{tool} {args}: {text}");
        }
        assert_eq!(config_unchanged(&d).await, Vec::<String>::new());
        assert!(!d.kernel().vfs().exists(std::path::Path::new("/config/kernel/created.txt")).await);
        let result = call(person, "write", serde_json::json!({"path": "/config/kernel/new.txt", "content": "new"})).await;
        assert!(!result.is_error, "{result:?}");
        assert_eq!(d.kernel().vfs().read_all(std::path::Path::new("/config/kernel/new.txt")).await.unwrap(), b"new");
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    /// An editor session a character opened saves nothing into `/config`;
    /// the buffer stays, and the person's own session saves.
    #[tokio::test]
    async fn the_editor_refuses_a_characters_config_save() {
        use crate::vfs::VfsOps;
        let (d, _, agent, person) = config_fixture().await;
        let path = "/config/kernel/held.txt";
        for who in [agent, person] {
            let context = register_context(&d, None, None, who);
            let opener = crate::editor::EditorOpener { principal: who, performer: who, reviewer: None,
                context_id: context, session_id: SessionId::new() };
            let (id, _) = d.kernel().editor_open_as(path, Some(opener)).await.unwrap();
            let result = d.kernel().editor_keys(id, "ggdGiedited<Esc>:w<CR>", who).await;
            let saved = d.kernel().vfs().read_all(std::path::Path::new(path)).await.unwrap();
            if who == agent {
                let message = result.expect_err("agent edit into /config/kernel must be refused pre-edit");
                assert!(message.contains(&format!("read-only for {TEST_PERFORMER}")), "{message}");
                assert_eq!(saved, b"held");
                let message = d.kernel().editor_save(id).await.unwrap().message.unwrap_or_default();
                assert!(message.contains("read-only for"), "{message}");
                assert_eq!(d.kernel().vfs().read_all(std::path::Path::new(path)).await.unwrap(), b"held");
                d.kernel().editor_quit(id, who).unwrap();
            } else {
                let state = result.unwrap();
                assert_eq!(String::from_utf8(saved).unwrap().trim_end(), "edited", "{:?}", state.message);
            }
        }
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }
}
