//! `kj` kaish builtin — routes argv through `KjDispatcher`.
//!
//! Registered as a kaish Tool in EmbeddedKaish via the `configure_tools` callback.
//! Each invocation has its own identity and session map. Context switches change
//! the map; requester, performer, and reviewer remain fixed.
//!
//! ## Synthesis command interception
//!
//! `kj synth` is intercepted here before forwarding to `KjDispatcher` because
//! this builtin receives the shared semantic index and its block source.

use std::sync::Arc;

use async_trait::async_trait;

use kaish_kernel::interpreter::ExecResult;
use kaish_kernel::tools::{ParamSchema, ToolArgs, ToolCtx, ToolSchema};
use kaish_kernel::{ExecContext, Tool};

use crate::kj::{KjCaller, KjDispatcher, KjResult};
use kaijutsu_types::{ContentType, ContextId};

use super::context_engine::{SessionContextExt, SessionContextMap};
use super::context_shell::ShellIdentity;

/// kaish builtin tool for the `kj` command.
///
/// Bridges kaish's `Tool` trait to `KjDispatcher`. Resolved argv is classified
/// before dispatch when the invocation is read-only.
pub struct KjBuiltin {
    dispatcher: Arc<KjDispatcher>,
    session_contexts: SessionContextMap,
    identity: ShellIdentity,
    read_only: bool,
    /// Semantic index for synthesis commands. None if embedding model not configured.
    semantic_index: Option<Arc<kaijutsu_index::SemanticIndex>>,
    /// Block source adapter for fetching context blocks during synthesis.
    block_source: Arc<dyn kaijutsu_index::BlockSource>,
    /// True only when registered by the rc lifecycle's privileged kaish.
    /// Stamped onto every `KjCaller` this builtin constructs so the binding
    /// setter can tell rc-assigned loadouts from agent-issued ones. Trusted
    /// because the agent cannot influence how its `KjBuiltin` was built.
    privileged: bool,
    /// The `kj` statements an allowed ask's plan contained, in the shell that
    /// runs its source (`ShellPolicy::Approved`). Each runs as confirmed,
    /// because the approval confirmed it; any other `kj` there runs
    /// unconfirmed, and runs as confirmed only when it spells `--confirm`.
    approved: Option<ApprovedKj>,
    /// Kernel-owned origin of the model turn that built this shell. Set only
    /// by `EmbeddedKaish::for_context_with_origin` for the real writable
    /// foreground model shell; absent everywhere else.
    shell_origin: Option<crate::invocation::ShellOrigin>,
    /// Execution-start deadline cell of the enclosing shell tool call, when
    /// the shell was built for a foreground call with a finite timeout. `kj
    /// wait` clamps its own deadline below it so it returns its status instead
    /// of being killed.
    shell_deadline: Option<crate::invocation::ShellDeadlineCell>,
    /// True for interactive shells started from `kaijutsu-ui` (`UiKernel.shellExecute`
    /// / shell draft submit), where console-only `kj` verbs are refused.
    deny_console_only_verbs: bool,
}

/// The `kj` statements an approval confirms: each planned `kj` command of the
/// approved source whose every argument is a literal word, as its argv
/// without `--confirm` and `--json`. A `kj` invocation is confirmed when its
/// argv, read the same way, equals one of them. A literal `$(kj ...)` in the
/// source is planned as its own command, so it is confirmed. A `kj` the plan
/// did not contain as a literal statement (one a sourced file or an expanded
/// argument reaches) is not confirmed, so a `Destroy` verb latches there
/// unless the invocation spells `--confirm` itself. See `docs/character.md`,
/// "Gate".
#[derive(Clone, Debug, Default)]
pub struct ApprovedKj {
    statements: Arc<Vec<Vec<String>>>,
    /// A person allowed the ask, so its statements count as a person's too.
    by_person: bool,
}

impl ApprovedKj {
    /// The literal `kj` statements kaish plans in `source`. Source that does
    /// not plan confirms nothing.
    pub fn planned_in(source: &str) -> Self {
        use kaish_types::plan::PlannedValue;
        let Ok(statements) = kaish_kernel::plan_program(source) else { return Self::default() };
        let planned = statements
            .iter()
            .flat_map(|statement| statement.plan.commands.iter())
            .filter(|command| command.name == "kj")
            .filter_map(|command| {
                command
                    .args
                    .iter()
                    .map(|arg| match arg {
                        PlannedValue::Literal { value, .. } => Some(value.clone()),
                        _ => None,
                    })
                    .collect::<Option<Vec<String>>>()
            })
            .map(Self::comparable)
            .collect();
        Self { statements: Arc::new(planned), by_person: false }
    }

    /// Record whether a person, not a model reviewer or a policy, allowed it.
    pub fn allowed_by_person(mut self, by_person: bool) -> Self {
        self.by_person = by_person;
        self
    }

    /// Whether the approval confirms a `kj` invocation with this argv.
    pub fn confirms(&self, argv: &[String]) -> bool {
        let argv = Self::comparable(argv.to_vec());
        self.statements.contains(&argv)
    }

    /// `argv` without the flags kaish or the builtin lifts before dispatch.
    fn comparable(mut argv: Vec<String>) -> Vec<String> {
        crate::kj::parse::strip_flag(&mut argv, &["--confirm", "--json"]);
        argv
    }
}

impl KjBuiltin {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        dispatcher: Arc<KjDispatcher>, session_contexts: SessionContextMap,
        identity: ShellIdentity, semantic_index: Option<Arc<kaijutsu_index::SemanticIndex>>,
        block_source: Arc<dyn kaijutsu_index::BlockSource>, privileged: bool, read_only: bool,
        approved: Option<ApprovedKj>,
    ) -> Self {
        Self {
            dispatcher, session_contexts, identity, semantic_index, block_source, privileged, read_only, approved,
            shell_origin: None,
            shell_deadline: None,
            deny_console_only_verbs: false,
        }
    }

    /// Mark whether `kj` invocations in this shell must refuse console-only verbs.
    pub(crate) fn with_deny_console_only_verbs(mut self, deny: bool) -> Self {
        self.deny_console_only_verbs = deny;
        self
    }

    /// Attach the kernel-owned origin captured by the model shell builder.
    /// Only that builder calls this, and only for a foreground `Agent` shell.
    pub(crate) fn with_origin(mut self, origin: Option<crate::invocation::ShellOrigin>) -> Self {
        self.shell_origin = origin;
        self
    }

    /// Attach the enclosing shell call's deadline cell. Only that builder
    /// calls this.
    pub(crate) fn with_shell_deadline(
        mut self,
        deadline: Option<crate::invocation::ShellDeadlineCell>,
    ) -> Self {
        self.shell_deadline = deadline;
        self
    }

    fn current_context_id(&self) -> Option<ContextId> {
        self.session_contexts.current(&self.identity.session)
    }

    fn set_context_id(&self, id: ContextId) {
        self.session_contexts.insert(self.identity.session, id);
    }

    /// Persist outgoing cwd before publishing a context switch. A removed
    /// directory or failed write refuses the switch without changing live state.
    async fn save_context_cwd(&self, context_id: ContextId, ctx: &ExecContext) -> Result<(), String> {
        let path = &ctx.cwd;
        Self::validate_directory(ctx, path).await?;
        self.dispatcher.kernel_db().lock().upsert_context_shell(&crate::kernel_db::ContextShellRow {
            context_id,
            cwd: Some(path.to_string_lossy().into_owned()),
            updated_at: kaijutsu_types::now_millis() as i64,
        }).map_err(|error| format!("persist context cwd for {context_id}: {error}"))
    }

    /// Check `path` through the running shell's backend, the one `cd`
    /// resolves through: it includes the shell's own `/v/docs` and `/v/swap`.
    async fn validate_directory(ctx: &ExecContext, path: &std::path::Path) -> Result<(), String> {
        super::shell_state::validate_cwd(Some(path))?;
        match ctx.backend.stat(path).await {
            Ok(entry) if entry.is_dir() => Ok(()),
            result => {
                kaijutsu_telemetry::record_cwd_restore_failed();
                let reason = match result {
                    Err(error) => error.to_string(),
                    Ok(_) => "not a directory".into(),
                };
                Err(format!("cwd '{}' is unavailable: {reason}; set a valid cwd before switching", path.display()))
            }
        }
    }

    /// Validate the target's cwd and exports, then persist the outgoing cwd.
    /// Only after every fallible step succeeds may the live shell change.
    async fn switch_context(
        &self,
        context_id: ContextId,
        ctx: &mut ExecContext,
    ) -> Result<(), String> {
        let current = self.current_context_id();
        let (mut persisted_cwd, env_vars) = {
            let db = self.dispatcher.kernel_db().lock();
            db.require_local_execution(context_id).map_err(|e| e.to_string())?;
            let cwd = super::shell_state::read_context_cwd(&db, context_id)?;
            let vars = db.get_context_exports(context_id)
                .map_err(|error| format!("read context exports for {context_id}: {error}"))?;
            (cwd, vars)
        };
        // Reattaching this context saves its live cwd. Do not restore the older
        // durable value over the directory we are about to persist.
        if current == Some(context_id) {
            persisted_cwd = Some(ctx.cwd.clone());
        }
        let pairs = super::embedded_kaish::context_env_values(&env_vars).map_err(|e| e.to_string())?;
        if let Some(path) = &persisted_cwd {
            Self::validate_directory(ctx, path).await?;
        }
        if let Some(old_id) = current {
            self.save_context_cwd(old_id, ctx).await?;
        }
        if let Some(path) = persisted_cwd {
            ctx.set_cwd(path);
        }
        // The running shell keeps its own PATH: the gate judged this program's
        // names against it. The next shell built for the target starts with
        // the target's, and is judged by that.
        for (key, value) in pairs.into_iter().filter(|(key, _)| key != "PATH") {
            ctx.scope.set_exported(&key, value);
        }
        self.set_context_id(context_id);
        Ok(())
    }

    // ========================================================================
    // Synthesis commands
    // ========================================================================

    /// Dispatch `kj synth <subcommand>`.
    async fn dispatch_synth(&self, argv: &[String], caller: &KjCaller) -> ExecResult {
        use clap::FromArgMatches;
        let parsed = crate::kj::effect::cached_kj_args_command().try_get_matches_from(
            std::iter::once("synth").chain(argv.iter().map(String::as_str)),
        ).and_then(|matches| crate::kj::effect::KjArgs::from_arg_matches(&matches));
        let (target, force) = match parsed {
            Ok(crate::kj::effect::KjArgs { command: crate::kj::effect::KjCommand::Synth { target, force }, .. }) => (target, force),
            Ok(_) => unreachable!("synth parser starts with the synth verb"),
            Err(error) if matches!(error.kind(), clap::error::ErrorKind::DisplayHelp) => {
                return ExecResult::success(error.to_string());
            }
            Err(error) => return ExecResult::failure(2, error.to_string()),
        };
        let sub = target.as_str();
        if force && matches!(sub, "status" | "rebuild" | "help") {
            return ExecResult::failure(2, "--force applies only to synthesis for a context or all active contexts");
        }
        if sub == "help" {
            return ExecResult::success(Self::synth_help());
        }
        // Route non-help `kj synth` invocations through the shared Ring 1 /
        // Ring 2 matrix gate before touching the semantic index.
        let full_argv: Vec<String> = std::iter::once("synth".to_string())
            .chain(argv.iter().cloned())
            .collect();
        if let Err(denied) = self.dispatcher.check_matrix_gate(&full_argv, caller).await {
            return ExecResult::failure(1, denied.message().to_string());
        }
        match sub {
            "all" => self.synth_all(caller, force).await,
            "status" => self.synth_status(),
            "rebuild" => self.synth_rebuild().await,
            _ => self.synth_context(sub, caller, force).await,
        }
    }

    async fn refresh_synthesis(
        &self, ctx: ContextId, index: Arc<kaijutsu_index::SemanticIndex>, force: bool,
    ) -> Result<(bool, kaijutsu_index::synthesis::SynthesisResult), String> {
        let source = self.block_source.clone();
        let blocks = tokio::task::spawn_blocking(move || source.block_snapshots(ctx))
            .await.map_err(|e| format!("block fetch task: {e}"))?
            .map_err(|e| format!("block fetch: {e}"))?;
        let indexed = index.index_context(ctx, &blocks).await.map_err(|e| format!("index: {e}"))?;
        let synthesis = super::synthesis::run_synthesis_and_cache(
            ctx, index, self.block_source.clone(), force,
        ).await.map_err(|e| format!("synthesis: {e}"))?;
        Ok((indexed, synthesis))
    }

    /// Index and prepare synthesis for all active contexts visible to `caller`,
    /// reusing unchanged results. Excludes `private-*` and non-owned
    /// `isolated-*` contexts (failing closed on DB errors) so cross-tenant
    /// content never enters the shared semantic index.
    async fn synth_all(&self, caller: &KjCaller, force: bool) -> ExecResult {
        let Some(ref idx) = self.semantic_index else {
            return ExecResult::failure(1, "semantic index unavailable; `kj embedding show` says why");
        };
        let owner_user_key = self
            .dispatcher
            .kernel()
            .session_holds_user_key(caller.inv.session_id)
            .then_some(caller.inv.principal_id);
        let contexts = {
            let db = self.dispatcher.kernel_db().lock();
            let raw = match db.list_active_contexts() {
                Ok(rows) => rows,
                Err(e) => return ExecResult::failure(1, format!("failed to list contexts: {e}")),
            };
            let mut visible = Vec::with_capacity(raw.len());
            for row in raw {
                match db.isolated_context_owner(row.context_id) {
                    Ok(Some(owner)) if owner_user_key != Some(owner) => continue,
                    Ok(_) => {}
                    Err(e) => return ExecResult::failure(1, format!("failed to check context isolation: {e}")),
                }
                if let Some(label) = row.label.as_deref()
                    && self.dispatcher.kernel().is_private_label(label)
                {
                    let owned_private = match owner_user_key {
                        Some(owner) => match db.live_lineage_root(row.context_id) {
                            Ok(root) => root == Some(owner),
                            Err(e) => return ExecResult::failure(1, format!("failed to check context lineage: {e}")),
                        },
                        None => false,
                    };
                    if !owned_private {
                        continue;
                    }
                }
                visible.push(row);
            }
            visible
        };
        if contexts.is_empty() { return ExecResult::success("no active contexts"); }
        let mut indexed = 0;
        let mut ready = 0;
        let mut errors = Vec::new();
        for row in &contexts {
            match self.refresh_synthesis(row.context_id, idx.clone(), force).await {
                Ok((was_indexed, _)) => { indexed += usize::from(was_indexed); ready += 1; }
                Err(e) => errors.push(format!("{}: {e}", row.context_id.short())),
            }
        }
        let mut out = format!("{} contexts: {indexed} indexed, {ready} synthesis results ready", contexts.len());
        if errors.is_empty() { ExecResult::success(out) } else {
            out.push_str(&format!("\nerrors ({}):\n  {}", errors.len(), errors.join("\n  ")));
            ExecResult::failure(1, out)
        }
    }

    /// `kj synth rebuild` — compact the HNSW index, reclaiming slots left
    /// dead by LRU eviction (`max_contexts`). Blocking work runs off the
    /// async runtime via `spawn_blocking`, matching `synth_all`.
    async fn synth_rebuild(&self) -> ExecResult {
        let Some(ref idx) = self.semantic_index else {
            return ExecResult::failure(
                1,
                "semantic index not configured; `kj embedding show` says why".to_string(),
            );
        };

        let idx = idx.clone();
        let result = tokio::task::spawn_blocking(move || idx.rebuild()).await;

        match result {
            Ok(Ok(stats)) => ExecResult::success(format!(
                "rebuilt: {} kept, {} dead vectors dropped, {} orphan rows repaired",
                stats.kept, stats.dropped_dead, stats.repaired_orphan_rows
            )),
            Ok(Err(e)) => ExecResult::failure(1, format!("rebuild failed: {e}")),
            Err(e) => ExecResult::failure(1, format!("rebuild failed: join error: {e}")),
        }
    }

    /// `kj synth <ctx_ref>` — index + synthesize a single context.
    async fn synth_context(&self, ctx_ref: &str, caller: &KjCaller, force: bool) -> ExecResult {
        let Some(ref idx) = self.semantic_index else {
            return ExecResult::failure(
                1,
                "semantic index not configured; `kj embedding show` says why".to_string(),
            );
        };

        // Resolve context reference and fail closed on private/isolated targets.
        let parsed = crate::kj::refs::parse_context_ref(ctx_ref);
        let _kernel_id = self.dispatcher.kernel_id();
        let owner_user_key = self
            .dispatcher
            .kernel()
            .session_holds_user_key(caller.inv.session_id)
            .then_some(caller.inv.principal_id);
        let ctx_id = {
            let db = self.dispatcher.kernel_db().lock();
            let id = match crate::kj::refs::resolve_context_ref(&parsed, caller, &db) {
                Ok(id) => id,
                Err(e) => return ExecResult::failure(1, e),
            };
            match db.isolated_context_owner(id) {
                Ok(Some(owner)) if owner_user_key != Some(owner) => {
                    return ExecResult::failure(1, format!("kj synth: context {} is isolated", id.short()));
                }
                Ok(_) => {}
                Err(e) => return ExecResult::failure(1, format!("kj synth: {e}")),
            }
            match db.get_context(id) {
                Ok(Some(row))
                    if row
                        .label
                        .as_deref()
                        .is_some_and(|l| self.dispatcher.kernel().is_private_label(l)) =>
                {
                    let owned_private = match owner_user_key {
                        Some(owner) => match db.live_lineage_root(id) {
                            Ok(root) => root == Some(owner),
                            Err(e) => return ExecResult::failure(1, format!("kj synth: {e}")),
                        },
                        None => false,
                    };
                    if !owned_private {
                        return ExecResult::failure(1, format!("kj synth: context {} is private", id.short()));
                    }
                }
                Ok(_) => {}
                Err(e) => return ExecResult::failure(1, format!("kj synth: {e}")),
            }
            id
        };

        match self.refresh_synthesis(ctx_id, idx.clone(), force).await {
            Ok((was_indexed, synth)) => {
                let mut out = ctx_id.short().to_string();
                if was_indexed { out.push_str(" (newly indexed)"); }
                let keywords: Vec<&str> = synth.keywords.iter().map(|(word, _)| word.as_str()).collect();
                out.push_str(&format!("\nkeywords: {}", if keywords.is_empty() { "(none)".into() } else { keywords.join(", ") }));
                if let Some((_, _, preview)) = synth.top_blocks.first() {
                    out.push_str(&format!("\npreview: {}...", preview.chars().take(60).collect::<String>()));
                }
                ExecResult::success(out)
            }
            Err(e) => ExecResult::failure(1, format!("synthesis failed: {e}")),
        }
    }

    /// `kj synth status` — show index statistics.
    fn synth_status(&self) -> ExecResult {
        let Some(ref idx) = self.semantic_index else {
            return ExecResult::success(
                "semantic index: not configured\n`kj embedding show` says why".to_string(),
            );
        };

        let count = idx.len();
        let model = idx.embedder().model_name().to_string();
        let dims = idx.embedder().dimensions();

        ExecResult::success(format!(
            "semantic index: {count} contexts indexed\nmodel: {model} ({dims}d)"
        ))
    }

    fn synth_help() -> String {
        crate::kj::kj_command().find_subcommand_mut("synth")
            .expect("synth is declared in the shared command tree").render_long_help().to_string()
    }

}

#[async_trait]
impl Tool for KjBuiltin {
    fn name(&self) -> &str {
        "kj"
    }

    fn schema(&self) -> ToolSchema {
        // Reflected from the composed clap `Command` tree — the single source of
        // truth for both routing (`dispatch`) and schema. See
        // crates/kaijutsu-kernel/src/kj/mod.rs §2.1/§2.4. Each leaf carries its own
        // params, so the `-t` collision (cache `--target` vs context `--tree`)
        // resolves per leaf.
        let mut schema = kaish_kernel::tools::schema_tree_from_clap(
            &crate::kj::kj_command(),
            "kj",
            "Kernel command interface. Run `kj help` for the command map, and `kj <command> --help` for a command's detail.",
            [
                ("Discover commands", "kj help"),
                ("View context topology", "kj context list --tree"),
                ("Create isolated workspace", "kj fork --name 'debug-auth'"),
                ("Navigate to context", "kj context switch 'debug-auth'"),
                (
                    "Send a finding to another context (a running turn reads it at its next tool round)",
                    "kj drift push 'main' 'auth tokens are stored in Redis'",
                ),
                ("Batch instead of sending now", "kj drift push --stage 'main' '<message>'"),
                ("Deliver all staged drifts", "kj drift flush"),
                (
                    "Distill another context's work into this context",
                    "kj drift pull 'main' 'what changed in auth?'",
                ),
                ("Merge fork back to parent", "kj drift merge"),
                (
                    "Move the current context under another senpai",
                    "kj context set . --supervisor 'banto'",
                ),
                ("Bulk synthesize keywords", "kj synth all"),
            ],
        );

        // `owns_output` stays `false`: kaish formats `--json` uniformly for every
        // tool via `finalize_output`/`apply_output_format`, reading
        // `.data`/`.output` straight off the `ExecResult` kj returns from
        // `execute()` below. `owns_output && result.ok()` is exactly the case
        // `finalize_output` uses to SKIP formatting, so setting it would turn
        // off JSON rendering on every successful `kj` command.
        //
        // With `owns_output` false, kaish's generic whole-tool help router
        // (`wants_help` in kernel.rs) would intercept `--help`/`-h`, but
        // `kj context create --help` must render `create`'s leaf help from kj's
        // OWN clap parser (tobert/kaish#51). `params_from_clap` cannot express
        // "this tool claims help" (it skips a "help"-id arg at every level, as
        // it does "json"), so a root-level "help" param (aliased "h") is added
        // directly: it makes `wants_help`'s `schema_claims("help")`/
        // `schema_claims("-h")` checks true independent of `owns_output`.
        // Guarded by `owns_output_routes_leaf_help_through_kaish`.
        schema.params.push(
            ParamSchema::new("help", "bool")
                .with_aliases(vec!["h".to_string()])
                .with_description("Show command help (routed to the leaf's own clap help)"),
        );
        // `$(kj …)` binds `.data`, not the rendered table.
        //
        // kaish does not infer this: a tool that prints text AND
        // attaches data has to say which one a command substitution means,
        // because both readings are defensible (`jq` means the data, `cut`
        // means the text). kj means the data — `kj context list` renders a
        // human table on stdout and attaches the id array, and
        // `for h in $(kj context list)` has to iterate ids. Without this the
        // loop silently iterates the table's rendered ROWS instead, which is
        // a wrong-shaped string per iteration rather than an error.
        //
        // Declared here rather than by suppressing kj's text output, because
        // the text is what a human reads in the shell.
        // Falsifiable only because kj actually attaches `.data`: the flag
        // and the payload are INDEPENDENTLY INERT. Setting this on a tool
        // whose `.data` is `None` changes nothing, and attaching `.data`
        // with the flag off changes nothing — only both together move the
        // binding. So a one-variable-at-a-time mutation on a subcommand that
        // sets no data shows green and proves nothing. Mutate against a
        // subcommand that does (`kj context list` attaches the id array).
        schema.with_typed_substitution().with_verbatim_argv()
    }

    async fn execute(&self, args: ToolArgs, ctx: &mut dyn ToolCtx) -> ExecResult {
        // kj is a trusted in-tree builtin: it needs the kernel's full
        // ExecContext (stdin pipe, nonce latch, cwd persistence), not the
        // trimmed portable surface. Downcast through the trait's escape hatch.
        let ctx = ctx
            .as_any_mut()
            .downcast_mut::<ExecContext>()
            .expect("kj builtin always runs against the kernel ExecContext");

        // kj parses its own arguments. Preserve source order so options before
        // trailing prose remain options; rebuilding split arguments can turn
        // `handoff note --for name text` into a note in the caller's log.
        // kaish still owns global output flags such as --json.
        let mut argv = args.words_argv();

        // Classify resolved argv at dispatch, including substitutions and
        // dynamically selected verbs. This is the factory's invocation policy;
        // kaish's overlay backend may have writable temporary mounts.
        if self.read_only {
            use crate::kj::effect::{classify, ClassifyError, Effect};
            match classify(&argv) {
                Ok(Effect::Read) => {}
                Ok(_) => return ExecResult::failure(1,
                    "kj: this command changes state and is unavailable in a read-only shell; use shell"),
                Err(ClassifyError::Parse(error)) => {
                    if matches!(error.kind(), clap::error::ErrorKind::DisplayHelp
                        | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                        | clap::error::ErrorKind::DisplayVersion) {
                        // The ordinary dispatcher owns help rendering. A help
                        // parse returns before any handler can change state.
                    } else {
                        return ExecResult::failure(2, error.to_string());
                    }
                }
            }
        }

        // Extract the bare --confirm flag before dispatch. Presence of the flag
        // IS the confirmation; no nonce store or cross-call state exists. In
        // an approved ask's source, a statement its plan contained is
        // confirmed by the approval.
        let confirmed = crate::kj::parse::has_flag(&argv, &["--confirm"])
            || self.approved.as_ref().is_some_and(|approved| approved.confirms(&argv));
        crate::kj::parse::strip_flag(&mut argv, &["--confirm"]);

        // kaish lifts a global `--json` out of the argv and renders `.data`.
        // A verb that declares its own `--json` (`kj character list`, whose
        // plain `.data` is ids and whose `--json` `.data` is rows) must still
        // see it, or the flag is spent on the ids.
        if args.has_flag("json") && crate::kj::parse::verb_declares_json(&argv) {
            insert_flag(&mut argv, "--json");
        }

        // Preserve stdin exactly when the command accepts content and no
        // explicit --content was supplied. File redirection avoids command
        // substitution's trailing-newline removal and stdout preview limits.
        if wants_stdin_content(&argv)
            && !crate::kj::parse::has_flag(&argv, &["--content", "--help", "-h"])
        {
            match ctx.read_stdin_to_text().await {
                Ok(Some(body)) if !body.is_empty() => {
                    // Insert right after the `<cmd> <subcmd>` prefix so a
                    // trailing variadic body arg (`kj board post`/`reply`)
                    // never swallows `--content`.
                    let insert_at = argv.len().min(2);
                    argv.splice(insert_at..insert_at, ["--content".into(), body]);
                }
                Ok(_) => {} // no stdin (or empty) — nothing to inject
                Err(e) => return ExecResult::failure(1, format!("kj: reading stdin: {e}")),
            }
        }

        // The rc runner's depth arrives in the command's variables. Without
        // this read every rc-driven `kj` reset depth to 0 and an rc
        // create-cycle recursed unbounded past MAX_RC_DEPTH.
        let inv = match crate::invocation::Invocation::from_shell(
            &self.identity, self.current_context_id(), |name| ctx.scope.get(name).cloned(),
        ) {
            Ok(inv) => inv,
            Err(e) => return ExecResult::failure(1, format!("kj: {e}")),
        };
        let shell_deadline = self.shell_deadline.as_ref().and_then(|cell| cell.get().copied());
        let inv = inv.with_shell_origin(self.shell_origin.clone())
            .with_shell_deadline(shell_deadline)
            .with_deny_console_only_verbs(self.deny_console_only_verbs);
        let caller = KjCaller { inv, confirmed, privileged: self.privileged, cancel: ctx.cancel.child_token() };

        // Synthesis uses this invocation's explicit index and block source;
        // its arguments and effects belong to the shared kj command tree.
        if argv.first().map(|s| s.as_str()) == Some("synth") {
            return self.dispatch_synth(&argv[1..], &caller).await;
        }

        // Keep CSV and intake errors out of argv and return them only through
        // the ordinary dispatcher, after its caller and capability checks.
        let preview_stdin = if crate::kj::price::PriceArgs::wants_preview_stdin(&argv) {
            read_price_preview_stdin(ctx).await
        } else {
            Ok(None)
        };

        // Distillation verbs make a blocking, in-line LLM completion
        // (`summarize` → `prompt_with_system`, which has no internal timeout of
        // its own). Without help, that model think-time races the script-level
        // `kaish_request_timeout` watchdog — forcing the operator to choose
        // between a watchdog tight enough to catch a wedged shell loop and one
        // loose enough for a legitimately-slow distill. `ToolCtx::patient`
        // dissolves that conflict: it freezes the script clock for the hold and
        // governs the distill under its own `llm_request_timeout` budget
        // (cancellation stays live, so a wedged provider or a user interrupt
        // still aborts it). The guard is scoped to the dispatch call so it drops
        // before the `match result` below re-borrows `ctx`. Only the distill
        // verbs are wrapped — wrapping every `kj` call would freeze the clock
        // through a tight `while true; do kj …; done` and the watchdog would
        // never catch the runaway.
        //
        // Approval-gated verbs (`kj cc send` today) get the same treatment for
        // the same reason, one degree worse: they block on a HUMAN answering
        // from another surface (`kj ledger`), up to `gate_wait_timeout`. The
        // rc/hook kaish budgets are 10–30s, far shorter than that, so without
        // a patient hold the watchdog would kill the gate long before its own
        // deadline fired — "passes tests, dies in production". The hold and
        // the gate's poll deadline now both route through
        // `TimeoutPolicy::effective_gate_wait()`
        // (`kaijutsu_types::timeout::gate`) instead of reading
        // `gate_wait_timeout` raw, so they cannot drift apart — and neither
        // can drift past what the outer MCP/RPC hops of the gate ladder can
        // absorb.
        let budget = if is_distill_verb(&argv) {
            Some(self.dispatcher.kernel().timeouts().llm_request_timeout)
        } else if is_gated_verb(&argv) {
            Some(self.dispatcher.kernel().timeouts().effective_gate_wait())
        } else {
            None
        };
        // `argv` now holds any piped content, which the command text a person
        // allowed did not show, so such a call does not count as allowed.
        let person_allowed = self.approved.as_ref().is_some_and(|approved| approved.by_person && approved.confirms(&argv));
        let dispatch = self.dispatcher.dispatch_allowed_with_price_stdin(&argv, &caller, person_allowed, preview_stdin);
        let result = if let Some(budget) = budget {
            let _patient = ctx.patient(budget);
            dispatch.await
        } else {
            dispatch.await
        };

        let exec = match result {
            KjResult::Ok {
                message,
                content_type,
                ephemeral,
                data,
            } => {
                let mut result = ExecResult::success(with_trailing_newline(message));
                result.content_type = if content_type != ContentType::Plain {
                    Some(content_type.as_mime().to_string())
                } else {
                    None
                };
                if ephemeral {
                    result
                        .baggage
                        .insert("kaijutsu.ephemeral".into(), "true".into());
                }
                // Carry structured payload into the shell's `.data` slot so
                // `for x in $(kj …)` iterates JSON arrays and `kaish-last`
                // can read JSON objects. See `KjResult::Ok::data` for the
                // shape conventions.
                //
                // Kaish's output limiter can clear the output tree while
                // preserving the data sideband. Runtime command_result's
                // block_output_data restores that data into block output.
                if let Some(json) = data {
                    result.data = Some(kaish_kernel::interpreter::json_to_value(json));
                }
                result
            }
            KjResult::Err(msg) => ExecResult::failure(1, msg),
            KjResult::Switch(new_id, msg) => {
                match self.switch_context(new_id, ctx).await {
                    // A pinned run (structured `kj`) cannot move its caller,
                    // so the target rides in `.data` for the client to follow.
                    Ok(()) => {
                        let mut result = ExecResult::success(with_trailing_newline(msg));
                        result.data = Some(kaish_kernel::interpreter::json_to_value(
                            serde_json::json!({"switched_to": new_id.to_hex()}),
                        ));
                        result
                    }
                    Err(e) => ExecResult::failure(
                        1,
                        format!("context switch refused: {e}"),
                    ),
                }
            }
            KjResult::Latch {
                command,
                target,
                message,
            } => {
                let hint = confirm_hint(&argv);
                latch_result(&command, &target, &message, hint)
            }
        };

        // Kaish formats the result after dispatch, preserving structured data
        // and any context switch already applied above.
        exec
    }
}

// Reinstated options must not become operands on the way back to clap.
fn insert_flag(argv: &mut Vec<String>, flag: &str) {
    let end = argv.iter().position(|word| word == "--").unwrap_or(argv.len());
    argv.insert(end, flag.into());
}

/// The kaish command that confirms a latched `kj`. Insert `--confirm`
/// before any `--` and quote words that kaish would split or expand.
pub fn confirm_hint(argv: &[String]) -> String {
    let mut words: Vec<String> = argv
        .iter()
        .map(|word| {
            let plain = !word.is_empty()
                && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c));
            if plain { word.clone() } else { super::structured::kaish_quote(word) }
        })
        .collect();
    insert_flag(&mut words, "--confirm");
    format!("kj {}", words.join(" "))
}

/// Make `message` end with exactly one trailing newline, the way an
/// ordinary command's own stdout does — mirroring kaish's own `echo` builtin
/// (empty output stays empty; anything else gets exactly one `\n`).
///
/// kaish concatenates consecutive top-level statement outputs raw, with no
/// separator of its own: each command supplies its own trailing newline. A
/// `kj` result that did not was the live bug behind `kj ledger cancel A;
/// echo; kj ledger cancel B` rendering as one run-together line.
fn with_trailing_newline(mut message: String) -> String {
    if !message.is_empty() && !message.ends_with('\n') {
        message.push('\n');
    }
    message
}

async fn read_price_preview_stdin(ctx: &mut ExecContext) -> Result<Option<Vec<u8>>, String> {
    use crate::kj::price::PRICE_PREVIEW_STDIN_MAX_KIB;
    use tokio::io::AsyncReadExt;

    let limit = PRICE_PREVIEW_STDIN_MAX_KIB * 1024;
    let too_large = || format!("input exceeds {PRICE_PREVIEW_STDIN_MAX_KIB} KiB");
    let buffered = ctx.take_stdin();
    if buffered.as_ref().is_some_and(|bytes| bytes.len() > limit) {
        return Err(too_large());
    }
    let Some(reader) = ctx.pipe_stdin.take() else { return Ok(buffered) };
    let mut bytes = buffered.unwrap_or_default();
    // One extra byte distinguishes a full valid input from a truncated prefix.
    reader.take((limit + 1 - bytes.len()) as u64).read_to_end(&mut bytes).await
        .map_err(|e| format!("could not read input: {e}"))?;
    if bytes.len() > limit {
        return Err(too_large());
    }
    Ok(Some(bytes))
}

/// Promote stdin to --content for these commands unless explicitly supplied.
fn wants_stdin_content(argv: &[String]) -> bool {
    matches!(
        (
            argv.first().map(String::as_str),
            argv.get(1).map(String::as_str)
        ),
        (Some("rc"), Some("add"))
            | (Some("block"), Some("create"))
            | (Some("board"), Some("add-note" | "post"))
            | (Some("board"), Some("reply"))
            | (Some("board"), Some("edit"))
    )
}

/// Does this `kj` invocation make a blocking, in-line LLM distillation call?
///
/// These are the only `kj` verbs that synchronously hold the kaish builtin on a
/// `summarize`/`prompt_with_system` completion (kj/drift.rs + kj/fork.rs); every
/// other verb either returns promptly or hands LLM work off to the server's
/// stream loop (`kj drive` publishes a turn request and returns). `argv` here is
/// post-normalization — `--confirm`/`--json` already stripped — so a flag like
/// `--summarize`/`--compact` survives if the caller passed it. The match mirrors
/// the dispatcher's routing; a miss only forfeits the patient hold (status quo),
/// never miscarries the command.
fn is_distill_verb(argv: &[String]) -> bool {
    let has = |flag: &str| argv.iter().any(|a| a == flag);
    match (
        argv.first().map(String::as_str),
        argv.get(1).map(String::as_str),
    ) {
        (Some("fork"), _) => has("--compact"),
        (Some("drift"), Some("pull")) | (Some("drift"), Some("merge")) => true,
        (Some("drift"), Some("push")) => has("--summarize"),
        (Some("board"), Some("promote")) => has("--summarize"),
        _ => false,
    }
}

/// Verbs that block on the approval ledger (`kj/gate.rs`) and therefore need
/// the script clock frozen around them — see the `patient` comment at the
/// dispatch site. `kj cc send --dry-run` writes nothing and is NOT gated, so
/// it is not gated here either; and because clap's trailing-variadic message
/// swallows a `--dry-run` placed AFTER the target, "the flag appears anywhere
/// in argv" is exactly the right test for "this is really a dry run".
fn is_gated_verb(argv: &[String]) -> bool {
    match (
        argv.first().map(String::as_str),
        argv.get(1).map(String::as_str),
    ) {
        (Some("cc"), Some("send")) => !argv.iter().any(|a| a == "--dry-run"),
        _ => false,
    }
}

// ── kj's confirmation gate, carried on kaish baggage ──────────────────────
//
// kj's OWN gate holds `kj context archive`, `kj context retag`,
// `kj doc delete`, `kj preset remove` and `kj workspace remove` at exit 2
// until `--confirm`. It is kaijutsu policy, not kaish's, and rides
// `ExecResult::baggage`, the opaque key-value channel kaish carries and does
// not interpret (kaish-types `ExecResult::baggage`), which propagates up a
// statement the way `.data` does. Producer and consumers are all kaijutsu, so
// the keys below are the whole protocol.

/// Baggage key: the canonical command that latched (e.g. `kj context archive`).
pub const LATCH_COMMAND_KEY: &str = "kj.latch.command";
/// Baggage key: what the command would have acted on.
pub const LATCH_TARGET_KEY: &str = "kj.latch.target";
/// Baggage key: the exact re-run that confirms it.
pub const LATCH_HINT_KEY: &str = "kj.latch.hint";

/// A `kj` confirmation gate, read back off a finished `ExecResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KjLatchInfo {
    /// The canonical command that latched.
    pub command: String,
    /// What it would have acted on.
    pub target: String,
    /// The exact re-run that confirms it.
    pub hint: String,
}

/// Build the standard exit-2 "confirmation required" result and stamp the
/// gate onto the result's baggage so a programmatic caller reads it
/// structurally instead of scraping the prose.
pub fn latch_result(command: &str, target: &str, reason: &str, hint: String) -> ExecResult {
    let authorized = if target.is_empty() {
        String::new()
    } else {
        format!("\nTarget: {target}")
    };
    let mut result = ExecResult::failure(
        2,
        format!("{command}: confirmation required ({reason}){authorized}\nTo confirm, run: {hint}"),
    );
    result
        .baggage
        .insert(LATCH_COMMAND_KEY.to_string(), command.to_string());
    result
        .baggage
        .insert(LATCH_TARGET_KEY.to_string(), target.to_string());
    result.baggage.insert(LATCH_HINT_KEY.to_string(), hint);
    result
}

/// Read a `kj` confirmation gate back off an `ExecResult`, or `None` when the
/// command did not latch. The command key is what marks a latch; the other two
/// are informational and default to empty rather than suppressing the gate.
pub fn latch_from_result(result: &ExecResult) -> Option<KjLatchInfo> {
    let command = result.baggage.get(LATCH_COMMAND_KEY)?.clone();
    Some(KjLatchInfo {
        command,
        target: result
            .baggage
            .get(LATCH_TARGET_KEY)
            .cloned()
            .unwrap_or_default(),
        hint: result
            .baggage
            .get(LATCH_HINT_KEY)
            .cloned()
            .unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    //! End-to-end coverage that `KjResult::Ok::data` survives the
    //! kj → KjBuiltin → ExecResult → kaish for-loop pipeline. The
    //! dispatcher-level tests in `kj/{context,block}.rs` cover the
    //! `KjResult` half; these tests cover the wiring half — concretely,
    //! that `for c in $(kj context list); do echo $c; done` walks the
    //! handles instead of the rendered table.
    use super::*;
    use crate::block_store::shared_block_store;
    use crate::kj::test_helpers::{register_context, test_dispatcher, test_dispatcher_rc};
    use crate::runtime::context_engine::session_context_map;
    use crate::runtime::embedded_kaish::EmbeddedKaish;
    use kaijutsu_types::{PrincipalId, SessionId};
    use kaish_kernel::ast::Value;
    use kaish_kernel::ExecuteOptions;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    /// The approval confirms a planned `kj` and ignores `--confirm` and
    /// `--json` on either side.
    ///
    /// Falsified by a `comparable` that keeps either flag.
    #[test]
    fn an_approval_ignores_confirm_and_json_on_both_sides() {
        let approved = ApprovedKj::planned_in("kj context archive con --confirm --json");
        assert!(approved.confirms(&argv(&["context", "archive", "con"])), "flags removed from the plan");
        assert!(approved.confirms(&argv(&["context", "archive", "con", "--confirm"])));
        assert!(approved.confirms(&argv(&["context", "archive", "--json", "con"])), "and from the invocation");
        let bare = ApprovedKj::planned_in("kj context archive con");
        assert!(bare.confirms(&argv(&["context", "archive", "con", "--confirm", "--json"])));
    }

    #[test]
    fn approval_compares_flag_shaped_operands_after_the_terminator() {
        let approved = ApprovedKj::planned_in("kj context archive -- '--confirm'");
        assert!(approved.confirms(&argv(&["context", "archive", "--", "--confirm"])));
        assert!(!approved.confirms(&argv(&["context", "archive", "--"])));
        assert!(!approved.confirms(&argv(&["context", "archive", "--", "--json"])));
    }

    /// A planned `kj` with an argument that expands confirms nothing: the
    /// plan does not know what the argument becomes.
    ///
    /// Falsified by keeping non-literal arguments in the plan.
    #[test]
    fn a_planned_kj_with_a_non_literal_argument_confirms_nothing() {
        let approved = ApprovedKj::planned_in("X=con; kj context archive $X");
        assert!(!approved.confirms(&argv(&["context", "archive", "con"])));
        assert!(!approved.confirms(&argv(&["context", "archive"])), "not the literal prefix either");
        assert!(!approved.confirms(&argv(&["context", "archive", "$X"])));
    }

    /// A literal `$(kj ...)` in the source is planned as its own command, so
    /// the approval confirms it.
    #[test]
    fn a_literal_kj_in_a_substitution_is_confirmed() {
        let approved = ApprovedKj::planned_in("echo $(kj context archive con)");
        assert!(approved.confirms(&argv(&["context", "archive", "con"])));
    }

    /// A different argv is not confirmed, and a statement with no `kj`, or
    /// source that does not plan, confirms nothing.
    #[test]
    fn a_different_argv_or_no_kj_confirms_nothing() {
        let approved = ApprovedKj::planned_in("kj context archive con");
        assert!(!approved.confirms(&argv(&["context", "archive", "other"])));
        assert!(!approved.confirms(&argv(&["context", "archive", "con", "extra"])), "not a prefix match");
        assert!(!approved.confirms(&argv(&["context", "archive"])));
        assert!(!approved.confirms(&argv(&["context", "demote", "con"])));
        for source in ["echo kj context archive con", "ls", "if then"] {
            let approved = ApprovedKj::planned_in(source);
            assert!(!approved.confirms(&argv(&["context", "archive", "con"])), "{source}");
        }
        assert!(!ApprovedKj::default().confirms(&argv(&["context", "archive", "con"])));
    }

    /// The latch hint re-runs the command that latched: a word with a space
    /// stays one word.
    ///
    /// Falsified by joining the words with spaces and no quoting.
    #[test]
    fn the_latch_hint_quotes_a_word_with_a_space() {
        assert_eq!(confirm_hint(&argv(&["context", "archive", "con"])), "kj context archive con --confirm");
        assert_eq!(
            confirm_hint(&argv(&["context", "archive", "my ctx", "", "a\"$b"])),
            "kj context archive \"my ctx\" \"\" \"a\\\"\\$b\" --confirm"
        );
    }

    /// Build an `EmbeddedKaish` wired to a `KjBuiltin` rooted at the given
    /// dispatcher. Mirrors the rc-lifecycle wiring in `rc/mod.rs`
    /// but without the script-execution scaffolding.
    async fn embedded_with_kj(dispatcher: Arc<KjDispatcher>, ctx: ContextId) -> EmbeddedKaish {
        embedded_with_index(dispatcher, ctx, None, Arc::new(crate::runtime::synthesis::NoopBlockSource)).await
    }

    async fn embedded_with_index(
        dispatcher: Arc<KjDispatcher>, ctx: ContextId,
        index: Option<Arc<kaijutsu_index::SemanticIndex>>, source: Arc<dyn kaijutsu_index::BlockSource>,
    ) -> EmbeddedKaish {
        let blocks = shared_block_store(PrincipalId::system());
        let kernel = dispatcher.kernel().clone();
        let _kernel_id = dispatcher.kernel_id();
        // The shell's performer plays the context it runs in, as a seat does, so
        // the context's loadout is the shell's own to spend.
        {
            let db = dispatcher.kernel_db().lock();
            if db.get_context(ctx).unwrap().is_some_and(|row| row.performer.is_none()) {
                db.update_performer(ctx, Some(PrincipalId::system())).unwrap();
            }
        }
        let session_id = SessionId::new();
        let session_contexts = session_context_map();
        session_contexts.insert(session_id, ctx);

        let configure_tools =
            move |scm: SessionContextMap,
                  sid: SessionId,
                  tools: &mut kaish_kernel::ToolRegistry| {
                tools.register(KjBuiltin::new(
                    dispatcher,
                    scm,
                    ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(),
                        reviewer: None, context: ctx, session: sid },
                    index,
                    source,
                    false, false, None,
                ));
            };

        EmbeddedKaish::build(
            crate::runtime::embedded_kaish::ShellSpec {
                session_contexts,
                ..crate::runtime::embedded_kaish::ShellSpec::new("test-kj-data", blocks, kernel, crate::runtime::context_shell::ShellIdentity { requester: PrincipalId::system(), performer: PrincipalId::system(), reviewer: None, context: ctx, session: session_id })
            },
            configure_tools,
        )
        .expect("EmbeddedKaish init")
    }

    struct SynthEmbedder(Arc<std::sync::atomic::AtomicUsize>);
    #[async_trait]
    impl kaijutsu_index::Embedder for SynthEmbedder {
        fn model_name(&self) -> &str { "test" }
        fn revision(&self) -> &str { "test-v1" }
        fn dimensions(&self) -> usize { 3 }
        async fn embed_batch(&self, texts: &[&str], _purpose: kaijutsu_index::EmbeddingPurpose) -> Result<Vec<Vec<f32>>, kaijutsu_index::IndexError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(vec![vec![1.0, 0.0, 0.0]; texts.len()])
        }
    }
    struct SynthSource;
    impl kaijutsu_index::BlockSource for SynthSource {
        fn block_snapshots(&self, ctx: ContextId) -> Result<Vec<kaijutsu_types::BlockSnapshot>, String> {
            let id = kaijutsu_types::BlockId::new(ctx, PrincipalId::system(), 1);
            Ok(vec![kaijutsu_types::BlockSnapshot::text(id, None, kaijutsu_types::Role::Model,
                "A sentence with enough content to exercise synthesis through kaish.")])
        }
    }

    struct PartlyFailingSynthSource { failing_context: ContextId }
    impl kaijutsu_index::BlockSource for PartlyFailingSynthSource {
        fn block_snapshots(&self, ctx: ContextId) -> Result<Vec<kaijutsu_types::BlockSnapshot>, String> {
            if ctx == self.failing_context { return Err("injected block read failure".into()); }
            SynthSource.block_snapshots(ctx)
        }
    }

    #[tokio::test]
    async fn synth_all_reports_partial_failure_and_keeps_successful_results() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let good = register_context(&dispatcher, Some("synth-good"), None, PrincipalId::system());
        let bad = register_context(&dispatcher, Some("synth-bad"), None, PrincipalId::system());
        let dir = tempfile::tempdir().unwrap();
        let index = Arc::new(kaijutsu_index::SemanticIndex::new(
            kaijutsu_index::IndexConfig::new(3, 2048, dir.path()),
            Box::new(SynthEmbedder(Arc::new(std::sync::atomic::AtomicUsize::new(0)))),
        ).unwrap());
        let kaish = embedded_with_index(dispatcher, good, Some(index.clone()),
            Arc::new(PartlyFailingSynthSource { failing_context: bad })).await;
        let result = kaish.execute_with_options("kj synth all", ExecuteOptions::default()).await.unwrap();
        assert_eq!(result.code, 1, "{result:?}");
        assert!(result.err.contains("injected block read failure"), "{result:?}");
        assert!(result.err.contains(&bad.short()), "failure must identify its context: {result:?}");
        assert!(index.synthesis_cache().get_any(good).is_some());
        assert!(index.synthesis_cache().get_any(bad).is_none());
    }

    #[tokio::test]
    async fn synth_force_reaches_single_and_all_context_refreshes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let ctx = register_context(&dispatcher, Some("synth-force"), None, PrincipalId::system());
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let index = Arc::new(kaijutsu_index::SemanticIndex::new(
            kaijutsu_index::IndexConfig::new(3, 2048, dir.path()), Box::new(SynthEmbedder(calls.clone())),
        ).unwrap());
        let kaish = embedded_with_index(dispatcher, ctx, Some(index), Arc::new(SynthSource)).await;
        for target in [".", "all"] {
            let command = format!("kj synth {target}");
            let first = kaish.execute_with_options(&command, ExecuteOptions::default()).await.unwrap();
            assert!(first.ok(), "{first:?}");
            let n = calls.load(Ordering::SeqCst);
            let cached = kaish.execute_with_options(&command, ExecuteOptions::default()).await.unwrap();
            assert!(cached.ok(), "{cached:?}");
            assert_eq!(calls.load(Ordering::SeqCst), n);
            let forced = kaish.execute_with_options(&format!("{command} --force"), ExecuteOptions::default()).await.unwrap();
            assert!(forced.ok(), "{forced:?}");
            assert!(calls.load(Ordering::SeqCst) > n);
        }
    }

    #[tokio::test]
    async fn synth_help_and_argument_errors_reach_kaish() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let ctx = register_context(&dispatcher, Some("synth-help"), None, PrincipalId::system());
        let kaish = embedded_with_kj(dispatcher, ctx).await;
        let help = kaish.execute_with_options("kj synth --help", ExecuteOptions::default()).await.unwrap();
        assert!(help.ok(), "{help:?}");
        assert!(help.text_out().contains("--force recomputes synthesis"));
        println!("{}", help.text_out());
        for command in ["kj synth all extra", "kj synth status --force", "kj synth --unknown"] {
            let result = kaish.execute_with_options(command, ExecuteOptions::default()).await.unwrap();
            assert_eq!(result.code, 2, "{command}: {result:?}");
        }
    }

    #[tokio::test]
    async fn synth_all_excludes_private_and_isolated_and_rebuild_enforces_own_context() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let pub_ctx = register_context(&dispatcher, Some("synth-pub"), None, PrincipalId::system());
        let priv_ctx = register_context(&dispatcher, Some("private-synth-secret"), None, PrincipalId::system());
        let iso_ctx = register_context(&dispatcher, Some("isolated-synth-vault"), None, PrincipalId::system());
        {
            let db = dispatcher.kernel_db().lock();
            db.set_context_isolated(iso_ctx, PrincipalId::new()).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let index = Arc::new(kaijutsu_index::SemanticIndex::new(
            kaijutsu_index::IndexConfig::new(3, 2048, dir.path()),
            Box::new(SynthEmbedder(Arc::new(std::sync::atomic::AtomicUsize::new(0)))),
        ).unwrap());
        let kaish = embedded_with_index(dispatcher.clone(), pub_ctx, Some(index.clone()), Arc::new(SynthSource)).await;
        let res = kaish.execute_with_options("kj synth all", ExecuteOptions::default()).await.unwrap();
        assert!(res.ok(), "{res:?}");
        assert!(index.synthesis_cache().get_any(pub_ctx).is_some(), "public context indexed");
        assert!(index.synthesis_cache().get_any(priv_ctx).is_none(), "private-* must not be indexed by synth all");
        assert!(index.synthesis_cache().get_any(iso_ctx).is_none(), "isolated-* must not be indexed by synth all");

        // Non-performer stranger sitting on `pub_ctx` must be refused `kj synth rebuild` via Ring 1 OwnContext.
        let other_ctx = register_context(&dispatcher, Some("synth-other"), None, PrincipalId::new());
        dispatcher.kernel_db().lock().update_performer(other_ctx, Some(PrincipalId::new())).unwrap();
        let stranger_kaish = embedded_with_index(dispatcher, other_ctx, Some(index), Arc::new(SynthSource)).await;
        let refused = stranger_kaish.execute_with_options("kj synth rebuild", ExecuteOptions::default()).await.unwrap();
        assert!(!refused.ok(), "stranger must not run `kj synth rebuild`: {refused:?}");
    }

    /// Contents of every block in `ctx`, read from the dispatcher's store —
    /// where rc lifecycle blocks (guard errors, instruction blocks) land.
    fn block_contents_in(dispatcher: &KjDispatcher, ctx: ContextId) -> Vec<String> {
        dispatcher
            .block_store()
            .block_snapshots(ctx)
            .unwrap_or_default()
            .into_iter()
            .map(|b| b.content)
            .collect()
    }

    fn lookup_context_id(dispatcher: &KjDispatcher, label: &str) -> ContextId {
        let db = dispatcher.kernel_db().lock();
        db.find_context_by_label(label)
            .expect("find_context_by_label")
            .unwrap_or_else(|| panic!("context '{label}' should exist"))
            .context_id
    }

    /// The rc recursion guard's missing link: `KJ_RC_DEPTH` seeded into the
    /// shell scope (exactly what `run_kai_script` does for rc scripts) MUST
    /// reach the `KjCaller` the builtin constructs — otherwise every rc-driven
    /// `kj` call resets depth to 0 and an rc create-cycle recurses unbounded.
    /// This red test asserts propagation via the guard's observable effect,
    /// WITHOUT any self-recreating script (so a pre-fix run cannot fork-bomb):
    /// at `KJ_RC_DEPTH == MAX_RC_DEPTH`, a `kj context create` still creates
    /// the context, but its rc scripts are refused with the guard error block
    /// and the instruction script never runs.
    #[tokio::test]
    async fn rc_depth_in_scope_reaches_recursion_guard() {
        use crate::rc::MAX_RC_DEPTH;
        use crate::kj::test_helpers::install_rc_script_file;

        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        // The embedded shell performs as the system principal; `kj context create` needs a live character.
        crate::kj::test_helpers::give_character(&dispatcher, &crate::kj::test_helpers::caller_with_context(kaijutsu_types::ContextId::new()).with_actor(PrincipalId::system(), None));
        let principal = PrincipalId::new();
        let home = register_context(&dispatcher, Some("rcdepth-home"), None, principal);
        dispatcher.kernel_db().lock().update_performer(home, Some(PrincipalId::system())).unwrap();
        crate::kj::test_helpers::rc_performer(&dispatcher, "rdtest");
        // Inert banner: proves the lifecycle ran (pre-fix) or was refused (post-fix).
        install_rc_script_file(
            &dispatcher,
            "/config/rc/rdtest/create/S00-banner.kai",
            r#"kj block create --role system --kind text --content 'rdtest-would-run'"#,
        )
        .await;

        let kaish = embedded_with_kj(dispatcher.clone(), home).await;

        // Seed the depth the same way the rc runner does: a scope var overlay.
        let mut vars = std::collections::HashMap::new();
        vars.insert(
            "KJ_RC_DEPTH".to_string(),
            Value::String(MAX_RC_DEPTH.to_string()),
        );
        let res = kaish
            .execute_with_options(
                "kj context create rc-rdtest --name rcdepth-e2e",
                ExecuteOptions::new().with_vars(vars),
            )
            .await
            .expect("kaish exec");
        assert!(
            res.ok(),
            "context create itself should succeed (only its rc is refused): {}",
            res.err
        );

        let new_id = lookup_context_id(&dispatcher, "rcdepth-e2e");
        let contents = block_contents_in(&dispatcher, new_id);
        assert!(
            contents.iter().any(|c| c.contains("rc depth limit exceeded")),
            "at KJ_RC_DEPTH=MAX the recursion guard must refuse the child's rc \
             scripts — depth from the scope never reached the caller; got: {contents:?}"
        );
        assert!(
            !contents.iter().any(|c| c.contains("rdtest-would-run")),
            "guarded run must not execute the instruction script; got: {contents:?}"
        );
    }

    /// End-to-end: a genuinely self-recreating rc chain — a create script that
    /// creates a context of its own type — terminates at the guard instead of
    /// recursing unbounded. Chain: test shell (depth 0) creates chain-d0; its
    /// rc (KJ_RC_DEPTH=1) creates chain-d1; … chain-d3's rc (KJ_RC_DEPTH=4)
    /// still *creates* chain-d4, but chain-d4's lifecycle sees caller depth
    /// == MAX_RC_DEPTH and refuses its scripts — so chain-d5 never exists and
    /// chain-d4 carries the guard's error block. Pre-fix this WAS the fork
    /// bomb (depth reset to 0 at every hop), which is why the red tests above
    /// assert propagation without self-recreation; this proof only runs green.
    ///
    /// The deep rc nest (each hop re-enters kaish) overflows the default 2 MiB
    /// test stack, so the body runs through `spawn_kaish_thread` — the same
    /// stack production rc-driving threads use (see transport.rs's
    /// `run_on_rc_stack` for the pattern's origin).
    #[test]
    fn self_recreating_rc_chain_stops_at_guard() {
        crate::spawn_kaish_thread("rc-test-thread", || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build current-thread runtime")
                .block_on(self_recreating_rc_chain_body());
        })
        .expect("spawn rc-stack thread")
        .join()
        .expect("rc-stack thread panicked");
    }

    /// Body of [`self_recreating_rc_chain_stops_at_guard`], extracted so the
    /// wrapper can run it on a deep stack.
    async fn self_recreating_rc_chain_body() {
        use crate::kj::test_helpers::install_rc_script_file;

        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        // The embedded shell performs as the system principal; `kj context create` needs a live character.
        crate::kj::test_helpers::give_character(&dispatcher, &crate::kj::test_helpers::caller_with_context(kaijutsu_types::ContextId::new()).with_actor(PrincipalId::system(), None));
        let principal = PrincipalId::new();
        let home = register_context(&dispatcher, Some("chain-home"), None, principal);
        dispatcher.kernel_db().lock().update_performer(home, Some(PrincipalId::system())).unwrap();
        crate::kj::test_helpers::rc_performer(&dispatcher, "chaintest");
        install_rc_script_file(
            &dispatcher,
            "/config/rc/chaintest/create/S00-recreate.kai",
            "kj context create rc-chaintest --name \"chain-d$KJ_RC_DEPTH\"\n",
        )
        .await;

        let kaish = embedded_with_kj(dispatcher.clone(), home).await;
        let res = kaish
            .execute_with_options(
                "kj context create rc-chaintest --name chain-d0",
                ExecuteOptions::default(),
            )
            .await
            .expect("kaish exec");
        assert!(res.ok(), "root create should succeed: {}", res.err);

        // The deepest context the chain may reach is chain-d4 (created at
        // caller depth MAX_RC_DEPTH; its own rc is refused).
        let deepest = lookup_context_id(&dispatcher, "chain-d4");
        let contents = block_contents_in(&dispatcher, deepest);
        assert!(
            contents.iter().any(|c| c.contains("rc depth limit exceeded")),
            "chain-d4 must carry the recursion-guard error block; got: {contents:?}"
        );
        let past_guard = dispatcher
            .kernel_db()
            .lock()
            .find_context_by_label("chain-d5")
            .expect("find_context_by_label");
        assert!(
            past_guard.is_none(),
            "the chain must stop at the guard — chain-d5 must never be created"
        );
    }

    /// `KJ_RC_DEPTH` is kernel-seeded (`run_kai_script` writes `child_depth`),
    /// so a present-but-unparsable value means the recursion-guard control
    /// channel is corrupt. Reading it as 0 would silently disable the guard —
    /// the exact bug class this fixes — so garbage fails the invocation loud.
    #[tokio::test]
    async fn rc_depth_garbage_in_scope_fails_loud() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let principal = PrincipalId::new();
        let home = register_context(&dispatcher, Some("rcdepth-garbage"), None, principal);
        let kaish = embedded_with_kj(dispatcher.clone(), home).await;

        let mut vars = std::collections::HashMap::new();
        vars.insert(
            "KJ_RC_DEPTH".to_string(),
            Value::String("banana".to_string()),
        );
        let res = kaish
            .execute_with_options("kj context list", ExecuteOptions::new().with_vars(vars))
            .await
            .expect("kaish exec");
        assert!(
            !res.ok(),
            "garbage KJ_RC_DEPTH must fail the kj invocation loudly, got ok: {}",
            res.text_out()
        );
        assert!(
            res.err.contains("KJ_RC_DEPTH"),
            "the error must name the corrupt var: {}",
            res.err
        );
    }

    /// The headline guarantee: structured `.data` makes
    /// `for c in $(kj context list)` iterate per handle. Without the
    /// wiring this loop would split the rendered table line-by-line and
    /// the asserted echoes would look very different.
    #[tokio::test]
    async fn for_loop_iterates_kj_context_list_handles() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();

        let principal = PrincipalId::new();
        let alpha = register_context(&dispatcher, Some("alpha"), None, principal);
        let beta = register_context(&dispatcher, Some("beta"), None, principal);

        let kaish = embedded_with_kj(dispatcher.clone(), alpha).await;

        // The loop body uses `echo` so we can assert on a stable stdout shape.
        let script = "for c in $(kj context list); do echo \"got=$c\"; done";
        let res = kaish
            .execute_with_options(script, ExecuteOptions::default())
            .await
            .expect("kaish exec");

        assert!(res.ok(), "for-loop exit code != 0: {:?}", res);
        let stdout = res.text_out();
        assert!(
            stdout.contains("got=alpha"),
            "expected per-handle echo for 'alpha': {stdout}"
        );
        assert!(
            stdout.contains("got=beta"),
            "expected per-handle echo for 'beta': {stdout}"
        );
        // Negative: the rendered table looks like `* <short>  alpha …`. If
        // `.data` were missing kaish would split the table per line, and we'd
        // see lines that begin with the column header rather than just the
        // handle. Iterations must be exactly two and exactly the labels —
        // anything else means the fallback path is leaking through.
        let got_lines: Vec<&str> = stdout.lines().filter(|l| l.starts_with("got=")).collect();
        assert_eq!(
            got_lines.len(),
            2,
            "expected 2 iterations, got {}: {got_lines:?}",
            got_lines.len()
        );
        for line in &got_lines {
            let payload = line.strip_prefix("got=").unwrap();
            assert!(
                payload == "alpha" || payload == "beta",
                "iteration leaked table text in line {line:?}; \
                 expected exactly a label, got {payload:?}"
            );
        }
        let _ = beta; // touched above; keep the binding live
    }

    /// `kj context list --json` (flag AFTER the subcommand) must emit valid
    /// JSON, not error with "unexpected argument" — `--json` binds at the leaf
    /// even though no leaf declares it (kaish's undeclared-flag-defaults-to-bool
    /// fallback). kaish owns `--json` rendering: on success with `.data`
    /// set and no `.output`, `apply_output_format` serializes `.data` DIRECTLY
    /// (no `{ok,...}` wrapper) — `kj context list`'s `.data` is the array of
    /// context handles, so stdout is exactly that array.
    #[tokio::test]
    async fn json_flag_after_subcommand_emits_envelope() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let principal = PrincipalId::new();
        let alpha = register_context(&dispatcher, Some("alpha"), None, principal);
        register_context(&dispatcher, Some("beta"), None, principal);
        let kaish = embedded_with_kj(dispatcher.clone(), alpha).await;

        let res = kaish
            .execute_with_options("kj context list --json", ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert!(res.ok(), "context list --json exit != 0: {res:?}");

        let stdout = res.text_out();
        let parsed: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("stdout not JSON ({e}): {stdout}"));
        // kaish's --json is kj's raw `.data` array verbatim — no envelope.
        let data = parsed
            .as_array()
            .unwrap_or_else(|| panic!("stdout must be a bare JSON array, got: {parsed}"));
        let labels: Vec<&str> = data.iter().filter_map(|v| v.as_str()).collect();
        assert!(
            labels.contains(&"alpha") && labels.contains(&"beta"),
            "kaish's --json output must carry the context handles: {labels:?}"
        );
        // res.data (the kaish sideband, independent of what stdout renders)
        // must carry the same array too.
        assert!(
            res.data.is_some(),
            "ExecResult.data must survive alongside the rendered stdout"
        );
    }

    /// A verb that declares its own `--json` (`kj character list --json`
    /// returns full rows where the plain call returns ids) must still see the
    /// flag when it comes through the shell: kaish lifts a global `--json`
    /// out of the argv, so the builtin hands it back to a verb that declares
    /// it. Verbs that do not declare it keep getting the bare `.data`.
    #[tokio::test]
    async fn json_flag_reaches_a_verb_that_declares_its_own() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let principal = PrincipalId::new();
        let alpha = register_context(&dispatcher, Some("alpha"), None, principal);
        let made = dispatcher
            .dispatch(
                &["character", "create", "hajime", "--rc", "actor"].map(String::from),
                &crate::kj::test_helpers::test_caller(),
            )
            .await;
        assert!(made.is_ok(), "{made:?}");
        let kaish = embedded_with_kj(dispatcher.clone(), alpha).await;

        let plain = kaish
            .execute_with_options("kj character list", ExecuteOptions::default())
            .await
            .expect("kaish exec");
        let ids: serde_json::Value = serde_json::from_str(&plain.text_out()).unwrap_or(serde_json::Value::Null);
        assert!(ids.is_null() || ids.as_array().is_some_and(|a| a.iter().all(|v| v.is_string())), "{ids}");

        for script in ["kj character list --json", "kj --json character list"] {
            let res = kaish
                .execute_with_options(script, ExecuteOptions::default())
                .await
                .expect("kaish exec");
            assert!(res.ok(), "{script}: {res:?}");
            let parsed: serde_json::Value = serde_json::from_str(&res.text_out())
                .unwrap_or_else(|e| panic!("{script}: stdout not JSON ({e}): {}", res.text_out()));
            let rows = parsed.as_array().unwrap_or_else(|| panic!("{script}: not an array: {parsed}"));
            let row = rows
                .iter()
                .find(|r| r["name"] == "hajime")
                .unwrap_or_else(|| panic!("{script}: --json must return rows, got {parsed}"));
            assert!(row.get("principal_id").is_some(), "{script}: {row}");
        }
    }

    /// `kj --json context list` (flag BEFORE the subcommand) is the other form
    /// the issue called out — it must work identically to the after-subcommand
    /// form: a bare JSON array, no envelope.
    #[tokio::test]
    async fn json_flag_before_subcommand_emits_envelope() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let principal = PrincipalId::new();
        let alpha = register_context(&dispatcher, Some("alpha"), None, principal);
        let kaish = embedded_with_kj(dispatcher.clone(), alpha).await;

        let res = kaish
            .execute_with_options("kj --json context list", ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert!(res.ok(), "--json context list exit != 0: {res:?}");
        let parsed: serde_json::Value = serde_json::from_str(&res.text_out())
            .unwrap_or_else(|e| panic!("stdout not JSON ({e}): {}", res.text_out()));
        let data = parsed
            .as_array()
            .unwrap_or_else(|| panic!("stdout must be a bare JSON array, got: {parsed}"));
        let labels: Vec<&str> = data.iter().filter_map(|v| v.as_str()).collect();
        assert!(
            labels.contains(&"alpha"),
            "leading --json must bind identically to the trailing form: {labels:?}"
        );
    }

    /// An error under `--json` still produces parseable JSON — kaish's
    /// `{"error", "code"}` object (`apply_output_format`'s no-output-and-failed
    /// branch), with the exit code preserved.
    #[tokio::test]
    async fn json_flag_renders_errors_as_envelope() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let principal = PrincipalId::new();
        let ctx = register_context(&dispatcher, Some("alpha"), None, principal);
        let kaish = embedded_with_kj(dispatcher.clone(), ctx).await;

        // A context ref that resolves to nothing → KjResult::Err.
        let res = kaish
            .execute_with_options(
                "kj context info no-such-context --json",
                ExecuteOptions::default(),
            )
            .await
            .expect("kaish exec");
        assert!(
            !res.ok(),
            "errored command should keep nonzero exit: {res:?}"
        );
        assert_eq!(res.code, 1, "kj's plain Err maps to exit 1: {res:?}");
        let parsed: serde_json::Value = serde_json::from_str(&res.text_out())
            .unwrap_or_else(|e| panic!("error output not JSON ({e}): {}", res.text_out()));
        assert_eq!(
            parsed["code"],
            serde_json::json!(1),
            "kaish's error envelope carries the exit code: {parsed}"
        );
        assert!(
            parsed["error"].as_str().is_some_and(|m| !m.is_empty()),
            "kaish's error envelope must carry a nonempty `error` message: {parsed}"
        );
        // Not a kj-owned `{ok,message}` shape.
        assert!(
            parsed.get("ok").is_none() && parsed.get("message").is_none(),
            "must not resemble an {{ok,message}} envelope: {parsed}"
        );
    }

    /// Archive requires confirmation and retains the context once confirmed.
    #[tokio::test]
    async fn archive_confirmation_retains_context() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let principal = PrincipalId::new();
        let home = register_context(&dispatcher, Some("archive-home"), None, principal);
        let target = register_context(&dispatcher, Some("retained"), Some(home), principal);
        // The shell performs as the system principal; it holds `home`, the
        // target's supervisor, so the authority rule lets it archive.
        dispatcher.kernel_db().lock().update_performer(home, Some(PrincipalId::system())).unwrap();
        dispatcher.kernel_db().lock().update_performer(target, Some(principal)).unwrap();
        let kaish = embedded_with_kj(dispatcher.clone(), home).await;
        let held = kaish.execute_with_options("kj context archive retained", ExecuteOptions::default()).await.unwrap();
        assert_eq!(held.code, 2, "{}", held.err);
        assert!(!dispatcher.kernel_db().lock().get_context(target).unwrap().unwrap().is_archived());
        let done = kaish.execute_with_options("kj context archive retained --confirm", ExecuteOptions::default()).await.unwrap();
        assert!(done.ok(), "{}", done.err);
        assert!(dispatcher.kernel_db().lock().get_context(target).unwrap().unwrap().is_archived());
    }

    /// A space-separated valued flag (`--dir default`) must reach kj
    /// through kaish, not just the `--dir=default` form. Regression: kaish
    /// only treats `--flag value` as a valued arg when the flag is declared
    /// in the kj tool schema; an undeclared flag was parsed as a bool flag
    /// and the value dropped, so `kj rc list` silently listed every
    /// directory. Asserts the filter actually applies.
    #[tokio::test]
    async fn space_separated_dir_flag_reaches_kj() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let principal = PrincipalId::new();
        let ctx = register_context(&dispatcher, Some("alpha"), None, principal);
        let kaish = embedded_with_kj(dispatcher.clone(), ctx).await;

        let res = kaish
            .execute_with_options("kj rc list --dir actor", ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert!(res.ok(), "kj rc list exit != 0: {res:?}");
        let stdout = res.text_out();

        assert!(
            stdout.contains("/config/rc/actor/"),
            "filtered list should include actor paths: {stdout}"
        );
        // The filter must EXCLUDE other directories — the whole point of --dir.
        for other in [
            "/config/rc/companion/",
            "/config/rc/mcp/",
            "/config/rc/banto/",
            "/config/rc/toolie/",
        ] {
            assert!(
                !stdout.contains(other),
                "--dir kohai must exclude {other}, got: {stdout}"
            );
        }
    }

    /// Per-leaf schemas: `-t` means different things on different leaves and
    /// BOTH bind correctly.
    /// `kj cache add -t <target>` takes a value (the cache target); `kj context
    /// list -t` is a bool (tree view). This is the acceptance gate for the
    /// reflected schema.
    #[tokio::test]
    async fn dash_t_disambiguates_per_leaf() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let principal = PrincipalId::system();
        let ctx = register_context(&dispatcher, Some("alpha"), None, principal);
        let kaish = embedded_with_kj(dispatcher.clone(), ctx).await;

        // `-t tools` binds as a VALUE on `cache add`. If `-t` bound as a bool,
        // clap would reject the missing required `--target` (or strand "tools"),
        // so a clean exit already proves it took the value.
        let add = kaish
            .execute_with_options(
                "kj cache add -t tools --ttl extended",
                ExecuteOptions::default(),
            )
            .await
            .expect("kaish exec (cache add)");
        assert!(add.ok(), "cache add -t tools (value) failed: {add:?}");

        // Confirm the value reached the target — a 'tools' breakpoint exists.
        let bps = dispatcher
            .kernel_db()
            .lock()
            .list_cache_breakpoints(ctx)
            .expect("list breakpoints");
        assert!(
            bps.iter()
                .any(|bp| matches!(bp, crate::llm::stream::CacheTarget::Tools(_))),
            "`-t tools` must bind target=tools, got: {bps:?}"
        );

        // `-t` binds as a BOOL on `context list` (tree view): it resolves to
        // `--tree` on its own leaf.
        let list = kaish
            .execute_with_options("kj context list -t", ExecuteOptions::default())
            .await
            .expect("kaish exec (context list -t)");
        assert!(list.ok(), "context list -t (bool tree) failed: {list:?}");
    }

    /// A newly-declared clap-subcommand value flag binds in the space form.
    /// `kj block append <id> --text <body>` lives in the clap-parsed `block`
    /// surface; before `text` was added to the kj tool schema, kaish would
    /// bind `--text` as a bool and divorce the body, and clap would then
    /// reject the leftover positional. Asserts the appended text landed.
    #[tokio::test]
    async fn block_append_text_flag_binds_space_form() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let principal = PrincipalId::system();
        let ctx = register_context(&dispatcher, Some("append-ctx"), None, principal);
        dispatcher
            .block_store()
            .create_document(ctx, kaijutsu_types::DocKind::Conversation, None)
            .expect("create_document");
        let bid = dispatcher
            .block_store()
            .insert_block(
                ctx,
                None,
                None,
                kaijutsu_types::Role::User,
                kaijutsu_types::BlockKind::Text,
                "seed ",
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
            )
            .expect("insert block");

        let kaish = embedded_with_kj(dispatcher.clone(), ctx).await;
        let script = format!("kj block append {} --text appended", bid.to_key());
        let res = kaish
            .execute_with_options(&script, ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert!(res.ok(), "block append exit != 0: {res:?}");

        let snap = dispatcher
            .block_store()
            .get_block_snapshot(ctx, &bid)
            .expect("block store ok")
            .expect("block exists");
        assert!(
            snap.content.contains("appended"),
            "space-form `--text appended` must reach block append, got: {:?}",
            snap.content
        );
    }

    /// The other half of the headline guarantee: the keys `kj block list`
    /// emits round-trip through `kj block inspect` without manual munging.
    /// Before fix: `block list` returned `to_key()` (delimiter `_`) but
    /// `block inspect` parsed `split(':')` and rejected every iteration as
    /// "malformed id". This test runs the full loop and asserts an inspect
    /// record came back per block.
    #[tokio::test]
    async fn for_loop_block_list_to_inspect_round_trips() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();

        let principal = PrincipalId::new();
        let ctx = register_context(&dispatcher, Some("inspect-ctx"), None, principal);
        dispatcher
            .block_store()
            .create_document(ctx, kaijutsu_types::DocKind::Conversation, None)
            .expect("create_document");

        // Two blocks so iteration is non-trivial.
        let b1 = dispatcher
            .block_store()
            .insert_block(
                ctx,
                None,
                None,
                kaijutsu_types::Role::User,
                kaijutsu_types::BlockKind::Text,
                "alpha body",
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
            )
            .expect("insert block 1");
        let b2 = dispatcher
            .block_store()
            .insert_block(
                ctx,
                None,
                None,
                kaijutsu_types::Role::Model,
                kaijutsu_types::BlockKind::Text,
                "beta body",
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
            )
            .expect("insert block 2");

        let kaish = embedded_with_kj(dispatcher, ctx).await;

        let script = "for b in $(kj block list); do echo \"---\"; kj block inspect $b; done";
        let res = kaish
            .execute_with_options(script, ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert!(res.ok(), "round-trip exit != 0: {res:?}");

        let stdout = res.text_out();
        assert!(
            !stdout.contains("malformed"),
            "block inspect rejected an emitted key: {stdout}"
        );
        // Each block must show up once in the inspect output (we used
        // `id:` as the leading line in plain-text inspect render).
        assert!(
            stdout.contains(&b1.to_key()),
            "missing block 1 ({}) in stdout: {stdout}",
            b1.to_key()
        );
        assert!(
            stdout.contains(&b2.to_key()),
            "missing block 2 ({}) in stdout: {stdout}",
            b2.to_key()
        );
        // And we should have crossed the `---` separator twice.
        assert_eq!(
            stdout.matches("---").count(),
            2,
            "expected two iterations, got: {stdout}"
        );
    }

    /// End-to-end round-trip: emit handles from `kj context list`, feed
    /// each into `kj context info`. The fix is that unlabeled contexts
    /// now emit *full hex* (not short prefix), so `kj context info` —
    /// which resolves via prefix-match in the DB — accepts handles
    /// emitted by `list` even when no label is set.
    #[tokio::test]
    async fn for_loop_context_list_to_info_round_trips_with_full_hex() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();

        let principal = PrincipalId::new();
        // One labeled, one unlabeled — both must round-trip.
        let labeled = register_context(&dispatcher, Some("gamma"), None, principal);
        let unlabeled = register_context(&dispatcher, None, None, principal);

        let kaish = embedded_with_kj(dispatcher, labeled).await;

        let script = "for c in $(kj context list); do echo \"---\"; kj context info $c; done";
        let res = kaish
            .execute_with_options(script, ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert!(res.ok(), "round-trip exit != 0: {res:?}");

        let stdout = res.text_out();
        // Two contexts → two `---` separators, no `not found` errors.
        assert!(
            !stdout.contains("not found"),
            "context info rejected a handle: {stdout}"
        );
        assert_eq!(
            stdout.matches("---").count(),
            2,
            "expected 2 iterations: {stdout}"
        );
        // `kj context info` renders "ID: <short> (full <hex>)"; both contexts'
        // short ids should appear (independent of whether the handle
        // was the label or the full hex).
        assert!(
            stdout.contains(&labeled.short()),
            "labeled context short id missing: {stdout}"
        );
        assert!(
            stdout.contains(&unlabeled.short()),
            "unlabeled context short id missing: {stdout}"
        );
    }

    /// Live bug: `kj ledger cancel A; echo; kj ledger cancel B` rendered as
    /// `cancelled ask A; nothing rancancelled ask B; nothing ran` — no
    /// newline between the two `kj` results. kaish concatenates consecutive
    /// statement outputs raw with no separator by design (see
    /// `push_stdout_of`'s doc comment in kaish-kernel's `kernel.rs`, pinned
    /// rev — "a trailing newline only appears when a command emits its own,
    /// as `echo` does"), so `kj` must supply its own trailing newline the
    /// same way `echo` does, or two results in one statement list run
    /// together on the same line.
    #[tokio::test]
    async fn each_kj_result_ends_with_a_newline_like_an_ordinary_command() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();

        let principal = PrincipalId::new();
        let ctx = {
            let c = register_context(&dispatcher, Some("solo"), None, principal);
            dispatcher
                .block_store()
                .create_document(c, kaijutsu_types::DocKind::Conversation, None)
                .expect("create_document");
            c
        };

        let kaish = embedded_with_kj(dispatcher, ctx).await;

        let res = kaish
            .execute_with_options("kj block count; kj block count", ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert!(res.ok(), "kj block count exit != 0: {res:?}");
        assert_eq!(
            res.text_out(),
            "0\n0\n",
            "two kj results in one statement list must not run together: {:?}",
            res.text_out()
        );
    }

    /// `kj block count` returns a scalar (number, not array). It must
    /// still set `.data` so `kaish-last`-style consumers see the value,
    /// but the for-loop case won't iterate. This guards the scalar path
    /// in `KjBuiltin::execute`'s data conversion.
    #[tokio::test]
    async fn scalar_data_flows_into_exec_result() {
        use kaish_kernel::ast::Value;

        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();

        let principal = PrincipalId::new();
        let ctx = {
            let c = register_context(&dispatcher, Some("solo"), None, principal);
            dispatcher
                .block_store()
                .create_document(c, kaijutsu_types::DocKind::Conversation, None)
                .expect("create_document");
            c
        };

        let kaish = embedded_with_kj(dispatcher, ctx).await;

        let res = kaish
            .execute_with_options("kj block count", ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert!(res.ok(), "kj block count exit != 0: {res:?}");
        assert_eq!(
            res.data,
            Some(Value::Int(0)),
            "expected scalar Int(0) in .data, got {:?}",
            res.data,
        );
    }

    /// Regression pin for a real gotcha: it's tempting to also set `.output`
    /// (OutputData::rich_json) here so structured `kj` payloads persist to
    /// the block directly. That does NOT work — kaish's output limiter runs
    /// `ExecResult::materialize()` on every result passing through
    /// `spill_if_needed` (kaish-types `result.rs`), which unconditionally
    /// clears `.output` even when `.out` already carries independent text
    /// (which it always does here, via `message`). By the time
    /// `execute_with_options` returns, `.output` is back to `None` — `.data`
    /// is the only channel that survives the trip. Block persistence bridges
    /// `.data` → OutputData at the server seam instead (`block_output_data`
    /// in `kaijutsu-server/src/rpc.rs`).
    #[tokio::test]
    async fn kj_output_channel_does_not_survive_the_kaish_output_limiter() {
        use kaish_kernel::ast::Value;

        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();

        let principal = PrincipalId::new();
        let ctx = {
            let c = register_context(&dispatcher, Some("solo"), None, principal);
            dispatcher
                .block_store()
                .create_document(c, kaijutsu_types::DocKind::Conversation, None)
                .expect("create_document");
            c
        };

        let kaish = embedded_with_kj(dispatcher, ctx).await;

        let res = kaish
            .execute_with_options("kj block count", ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert!(res.ok(), "kj block count exit != 0: {res:?}");

        // `.data` channel — the kaish $() sideband — this is the one that survives.
        assert_eq!(
            res.data,
            Some(Value::Int(0)),
            "expected scalar Int(0) in .data, got {:?}",
            res.data,
        );

        // `.output()` — pinned `None`. If this starts failing, kaish's
        // materialize()/spill_if_needed contract changed upstream and the
        // `.data`→block bridge in kaijutsu-server may be revisitable.
        assert!(
            res.output().is_none(),
            "expected .output() to be None (dropped by kaish's output limiter), got {:?}",
            res.output(),
        );
    }

    #[test]
    fn add_note_accepts_piped_content_like_a_board_reply() {
        assert!(super::wants_stdin_content(&["board".into(), "add-note".into()]));
    }

    /// Piped stdin populates `--content` for `kj rc add` when the flag is
    /// omitted. Without the injection in `KjBuiltin::execute`, `rc add`
    /// would error with "missing content" and the documented
    /// `echo … | kj rc add …` example would never have worked.
    #[tokio::test]
    async fn pipe_stdin_provides_rc_add_content() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();

        let principal = PrincipalId::new();
        let ctx = register_context(&dispatcher, Some("stdinhost"), None, principal);
        let kaish = embedded_with_kj(dispatcher, ctx).await;

        let script = r#"
            echo 'hello from pipe' | kj rc add /config/rc/stditest/create/S00-from-pipe.kai
            kj rc show /config/rc/stditest/create/S00-from-pipe.kai
        "#;
        let res = kaish
            .execute_with_options(script, ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert!(res.ok(), "pipe-into-rc-add exit != 0: {res:?}");

        let stdout = res.text_out();
        assert!(
            stdout.contains("hello from pipe"),
            "stdin content didn't reach the script: {stdout}"
        );
        // Make sure the old "missing --content" error didn't leak through.
        assert!(
            !stdout.contains("missing content") && !stdout.contains("missing --content"),
            "rc add still reported missing content despite piped stdin: {stdout}"
        );
    }

    /// Explicit `--content` wins over stdin: pipe + flag → flag's value
    /// ends up persisted. Guards the precedence promised by the help text.
    #[tokio::test]
    async fn explicit_content_wins_over_stdin() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();

        let principal = PrincipalId::new();
        let ctx = register_context(&dispatcher, Some("stdinhost2"), None, principal);
        let kaish = embedded_with_kj(dispatcher, ctx).await;

        let script = r#"
            echo 'from stdin' | kj rc add /config/rc/stditest2/create/S00-flag-wins.kai --content 'from flag'
            kj rc show /config/rc/stditest2/create/S00-flag-wins.kai
        "#;
        let res = kaish
            .execute_with_options(script, ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert!(res.ok(), "flag-wins exit != 0: {res:?}");

        let stdout = res.text_out();
        assert!(
            stdout.contains("from flag"),
            "explicit --content didn't win: {stdout}"
        );
        assert!(
            !stdout.contains("from stdin"),
            "stdin leaked when --content was provided: {stdout}"
        );
    }

    /// Regression: a literal `"--json"` string passed as a *value* (here,
    /// `--content`'s body) must survive argv reconstruction untouched — it is
    /// not the global `--json` presentation flag just because it matches the
    /// same spelling. Before the fix, `argv.retain(|a| a != "--json")` struck
    /// every token spelled "--json" out of the flattened argv, corrupting the
    /// content and (worse) flipping `json_requested` on for a command that
    /// never asked for it.
    #[tokio::test]
    async fn literal_json_content_value_survives_argv_reconstruction() {
        let dispatcher = Arc::new(test_dispatcher_rc().await);
        dispatcher.set_self_arc();

        let principal = PrincipalId::new();
        let ctx = register_context(&dispatcher, Some("jsonliteralhost"), None, principal);
        let kaish = embedded_with_kj(dispatcher, ctx).await;

        let path = "/config/rc/jsonliteral/create/S00-x.kai";
        let script = r#"kj rc add /config/rc/jsonliteral/create/S00-x.kai --content "--json""#;
        let res = kaish
            .execute_with_options(script, ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert!(res.ok(), "add with literal --json content failed: {res:?}");
        // No --json flag was passed, so the result renders as kj's normal
        // human text, not a JSON envelope.
        assert!(
            !serde_json::from_str::<serde_json::Value>(&res.text_out()).is_ok_and(|v| v
                .get("ok")
                .is_some()),
            "unexpected JSON envelope with no --json flag: {}",
            res.text_out()
        );

        let show = kaish
            .execute_with_options(
                &format!("kj rc show {path} --json"),
                ExecuteOptions::default(),
            )
            .await
            .expect("kaish exec");
        assert!(show.ok(), "show --json failed: {show:?}");
        assert!(
            show.text_out().contains("--json"),
            "the literal content value must survive byte-for-byte: {}",
            show.text_out()
        );
    }

    /// The combined case: a literal `"--json"` content value AND a real
    /// trailing `--json` presentation flag in the same call. Both must take
    /// effect independently — the output is formatted as JSON (the flag was
    /// really set) while the stored content is still the untouched literal.
    /// `kj config set` has no structured `.data` (a plain `KjResult::ok(..)`),
    /// so kaish's `apply_output_format` hits its text-only branch: the human
    /// message is wrapped as a JSON *string*, not an `{ok,...}` object — see
    /// `json_flag_after_subcommand_emits_envelope`'s doc comment for the
    /// shape table.
    #[tokio::test]
    async fn literal_json_content_value_coexists_with_real_json_flag() {
        let dispatcher = Arc::new(test_dispatcher_rc().await);
        dispatcher.set_self_arc();

        let principal = PrincipalId::new();
        let ctx = register_context(&dispatcher, Some("jsonbothhost"), None, principal);
        let kaish = embedded_with_kj(dispatcher, ctx).await;

        let script =
            r#"kj rc add /config/rc/jsonboth/create/S00-x.kai --content "--json" --json"#;
        let res = kaish
            .execute_with_options(script, ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert!(res.ok(), "add with literal + real --json failed: {res:?}");
        let rendered: serde_json::Value = serde_json::from_str(&res.text_out())
            .unwrap_or_else(|e| panic!("--json flag should render valid JSON ({e}): {}", res.text_out()));
        assert!(
            rendered
                .as_str()
                .is_some_and(|s| s.contains("S00-x.kai")),
            "text-only success under --json wraps the message as a JSON string: {rendered}"
        );

        let show = kaish
            .execute_with_options(
                "kj rc show /config/rc/jsonboth/create/S00-x.kai --json",
                ExecuteOptions::default(),
            )
            .await
            .expect("kaish exec");
        assert!(
            show.text_out().contains("--json"),
            "the literal content value must survive alongside a real --json flag: {}",
            show.text_out()
        );
    }

    #[tokio::test]
    async fn flag_shaped_label_latches_and_the_hint_confirms_before_the_terminator() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let context = register_context(&dispatcher, Some("alpha"), None, PrincipalId::new());
        let shell = embedded_with_kj(dispatcher, context).await;
        let held = shell.execute_with_options("kj context retag -- '--confirm' 'alpha'", ExecuteOptions::default()).await.unwrap();
        assert_eq!(held.code, 2, "{held:?}");
        let latch = latch_from_result(&held).unwrap();
        assert_eq!(latch.target, "--confirm");
        let confirmed = shell.execute_with_options(&latch.hint, ExecuteOptions::default()).await.unwrap();
        assert!(confirmed.ok(), "{}: {confirmed:?}", latch.hint);
    }

    /// The confirmation gate round-trips across a *fresh* `EmbeddedKaish` for
    /// the same context — the real path a follow-up MCP `execute` takes, since
    /// kaish is materialized per call. The gate is a bare flag with no
    /// cross-call state: unconfirmed refuses, confirmed runs.
    #[tokio::test]
    async fn confirmation_gate_round_trips_across_a_fresh_shell() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();

        let principal = PrincipalId::new();
        let ctx = register_context(&dispatcher, Some("alpha"), None, principal);

        // Shell #1: the gate holds (no --confirm yet → exit 2).
        let kaish_a = embedded_with_kj(dispatcher.clone(), ctx).await;
        let issue = kaish_a
            .execute_with_options("kj context retag beta alpha", ExecuteOptions::default())
            .await
            .expect("kaish exec (issue)");
        assert_eq!(
            issue.code, 2,
            "retag without --confirm should latch (exit 2): {issue:?}"
        );
        assert!(
            issue.err.contains("--confirm"),
            "the refusal must name the flag that releases it: {}",
            issue.err
        );

        // Shell #2: a *fresh* materialization for the same context.
        let kaish_b = embedded_with_kj(dispatcher.clone(), ctx).await;
        let confirm = kaish_b
            .execute_with_options(
                "kj context retag beta alpha --confirm",
                ExecuteOptions::default(),
            )
            .await
            .expect("kaish exec (confirm)");

        assert!(
            confirm.ok(),
            "confirm in a fresh shell should succeed, got code {} / err {:?}",
            confirm.code,
            confirm.err
        );
    }

    #[tokio::test]
    async fn reattach_current_context_keeps_live_and_durable_cwd_together() {
        use crate::vfs::VfsOps;
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let context = register_context(&dispatcher, Some("reattach"), None, PrincipalId::new());
        dispatcher.kernel().mount("/scratch", crate::vfs::MemoryBackend::new()).await;
        dispatcher.kernel().vfs().mkdir(std::path::Path::new("/scratch/live"), 0o755).await.unwrap();
        dispatcher.kernel_db().lock().upsert_context_shell(&crate::kernel_db::ContextShellRow {
            context_id: context, cwd: Some("/scratch".into()), updated_at: 0,
        }).unwrap();
        let kaish = embedded_with_kj(dispatcher.clone(), context).await;
        assert!(kaish.try_set_cwd("/scratch/live".into()).await);
        let result = kaish.execute_with_options("kj attach reattach", ExecuteOptions::default()).await.unwrap();
        assert!(result.ok(), "{result:?}");
        assert_eq!(kaish.cwd().await, std::path::Path::new("/scratch/live"));
        assert_eq!(super::super::shell_state::context_cwd(dispatcher.kernel(), context).unwrap(),
            Some("/scratch/live".into()));
    }

    #[tokio::test]
    async fn context_switch_failure_preserves_live_context_cwd_and_exports() {
        for fault in ["read", "write", "missing", "relative", "export", "export-read", "outgoing"] {
            let dispatcher = Arc::new(test_dispatcher().await);
            dispatcher.set_self_arc();
            let principal = PrincipalId::new();
            let source = register_context(&dispatcher, Some("switch-src"), None, principal);
            let target = register_context(&dispatcher, Some("switch-dst"), None, principal);
            use crate::vfs::VfsOps;
            dispatcher.kernel().mount("/scratch", crate::vfs::MemoryBackend::new()).await;
            for path in ["/scratch/source", "/scratch/target"] {
                dispatcher.kernel().vfs().mkdir(std::path::Path::new(path), 0o755).await.unwrap();
            }
            let kaish = embedded_with_kj(dispatcher.clone(), source).await;
            assert!(kaish.try_set_cwd("/scratch/source".into()).await);
            let setup = kaish.execute_with_options(
                "export KEEP=original",
                ExecuteOptions::default(),
            ).await.unwrap();
            assert!(setup.ok(), "{setup:?}");
            let before = kaish.exported_vars().await;
            {
                let db = dispatcher.kernel_db().lock();
                db.upsert_context_shell(&crate::kernel_db::ContextShellRow {
                    context_id: target,
                    cwd: Some(match fault {
                        "missing" => "/scratch/missing",
                        "relative" => "scratch/target",
                        _ => "/scratch/target",
                    }.into()), updated_at: 0,
                }).unwrap();
                db.set_context_env(target, "KEEP", "target").unwrap();
                match fault {
                    "read" => db.conn_for_ledger().execute_batch(
                        "ALTER TABLE context_shell RENAME TO unavailable_context_shell"
                    ).unwrap(),
                    "write" => db.conn_for_ledger().execute_batch(
                        "CREATE TRIGGER refuse_cwd BEFORE INSERT ON context_shell
                         BEGIN SELECT RAISE(ABORT, 'cwd write refused'); END;"
                    ).unwrap(),
                    "export" => db.conn_for_ledger().execute_batch(
                        "UPDATE context_env SET key = 'not-an-env-name' WHERE key = 'KEEP'"
                    ).unwrap(),
                    "export-read" => db.conn_for_ledger().execute_batch(
                        "ALTER TABLE context_env RENAME TO unavailable_context_env"
                    ).unwrap(),
                    _ => {}
                }
            }
            if fault == "outgoing" {
                dispatcher.kernel().vfs().rmdir(std::path::Path::new("/scratch/source")).await.unwrap();
            }
            let result = kaish.execute_with_options(
                "kj context switch switch-dst", ExecuteOptions::default(),
            ).await.unwrap();
            assert!(!result.ok(), "{fault} must refuse the switch: {result:?}");
            assert_eq!(kaish.context_id(), Some(source), "{fault} changed context");
            assert_eq!(kaish.cwd().await, std::path::Path::new("/scratch/source"), "{fault} changed cwd");
            assert_eq!(kaish.exported_vars().await, before, "{fault} changed exports");
        }
    }

    /// Context switching preserves literal quotes, dollar signs, and newlines
    /// in durable exports, matching contextual shell construction.
    #[tokio::test]
    async fn context_switch_applies_special_char_env_verbatim() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();

        let principal = PrincipalId::new();
        let source = register_context(&dispatcher, Some("switch-src"), None, principal);
        let target = register_context(&dispatcher, Some("switch-dst"), None, principal);

        let special_value = "it's a $HOME test\nwith a second line";
        {
            let db = dispatcher.kernel_db().lock();
            db.set_context_env(target, "KJ_TEST_SPECIAL", special_value)
                .unwrap();
        }

        dispatcher.kernel().mount("/scratch", crate::vfs::MemoryBackend::new()).await;
        let kaish = embedded_with_kj(dispatcher.clone(), source).await;
        assert!(kaish.try_set_cwd("/scratch".into()).await);
        let switch = kaish
            .execute_with_options("kj context switch switch-dst", ExecuteOptions::default())
            .await
            .expect("kaish exec (switch)");
        assert!(
            switch.ok(),
            "context switch must succeed: code {} / err {:?}",
            switch.code,
            switch.err
        );

        let exported = kaish.exported_vars().await;
        let value = exported
            .iter()
            .find(|(k, _)| k == "KJ_TEST_SPECIAL")
            .map(|(_, v)| v.as_str());
        assert_eq!(
            value,
            Some(special_value),
            "a value with a single quote, $, and a newline must round-trip verbatim; got {exported:?}",
        );
    }

    /// `is_distill_verb` must classify exactly the four in-line-LLM verbs and
    /// nothing else. A false positive would freeze the script watchdog for a
    /// fast command (e.g. a tight loop never trips its timeout); a false
    /// negative silently forfeits the patient hold. Mirrors the dispatcher's
    /// routing, so it fails loudly if the two drift apart.
    #[test]
    fn is_distill_verb_classifies_inline_llm_verbs() {
        let argv = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();

        // Positives: the only verbs that block on `summarize`/`prompt_with_system`.
        assert!(is_distill_verb(&argv("fork --compact")));
        assert!(is_distill_verb(&argv("fork --name x --compact")));
        assert!(is_distill_verb(&argv("drift pull main what-changed")));
        assert!(is_distill_verb(&argv("drift merge")));
        assert!(is_distill_verb(&argv("drift merge some-ctx")));
        assert!(is_distill_verb(&argv("drift push main --summarize")));

        // Negatives: a plain fork copies (no distill); `drift push` without
        // `--summarize` ships literal content; `drift flush` only delivers
        // what is already staged; `drive` only publishes a turn request;
        // everything else is local.
        assert!(!is_distill_verb(&argv("fork --name x")));
        assert!(!is_distill_verb(&argv(
            "drift push main some literal content"
        )));
        assert!(!is_distill_verb(&argv("drift flush")));
        assert!(!is_distill_verb(&argv("drift queue")));
        assert!(!is_distill_verb(&argv("drive")));
        assert!(!is_distill_verb(&argv("drive --prompt go")));
        assert!(!is_distill_verb(&argv("block list")));
        assert!(!is_distill_verb(&argv("context list")));
        assert!(!is_distill_verb(&[]));
    }

    /// The gate's patient-hold must wrap exactly the verbs that block on the
    /// approval ledger — today `kj cc send` without `--dry-run` — and nothing
    /// else. Freezing the script clock for an ungated verb would hide a real
    /// wedge from the watchdog; missing a gated one lets kaish kill the wait
    /// before the gate's deadline.
    #[test]
    fn is_gated_verb_classifies_approval_gated_verbs() {
        let argv = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();

        // Positive: a real send blocks on a human answer.
        assert!(is_gated_verb(&argv("cc send kaijutsu-chan hello there")));
        assert!(is_gated_verb(&argv("cc send 1234 hi")));

        // Negatives: dry-run writes nothing and is exempt — including the
        // swallowed-flag position, which clap routes into the message only
        // when `--dry-run` leads, so "anywhere in argv" is the right test.
        assert!(!is_gated_verb(&argv("cc send --dry-run kaijutsu-chan hi")));
        assert!(!is_gated_verb(&argv("cc list")));
        assert!(!is_gated_verb(&argv("cc")));
        assert!(!is_gated_verb(&argv("ledger list")));
        assert!(!is_gated_verb(&argv("context list")));
        assert!(!is_gated_verb(&[]));
    }

    /// The headline guarantee of the `patient` adoption: a distill verb whose
    /// LLM completion runs *longer than* the script-level `kaish_request_timeout`
    /// still completes, because `ctx.patient(llm_request_timeout)` freezes the
    /// script clock for the hold. Delete the `ctx.patient(...)` line in
    /// `execute` and this test fails (the slow distill trips the watchdog → the
    /// command errors). The control half proves the watchdog is genuinely armed
    /// and tight in this harness, so the positive half isn't passing vacuously.
    #[tokio::test]
    async fn slow_distill_survives_tight_request_timeout() {
        use crate::llm::{MockClient, Provider};
        use std::time::Duration;

        // A tight 300ms script watchdog, but a generous 10s per-LLM budget —
        // exactly the split `patient` exists to honor.
        let policy = kaijutsu_types::TimeoutPolicy {
            kaish_request_timeout: Duration::from_millis(300),
            llm_request_timeout: Duration::from_secs(10),
            ..Default::default()
        };
        let dispatcher =
            Arc::new(crate::kj::test_helpers::test_dispatcher_with_timeouts(policy).await);
        dispatcher.set_self_arc();

        // A provider that takes 800ms to answer — past the 300ms watchdog, well
        // under the 10s LLM budget. The summary runs on the context's
        // `distill` slot.
        dispatcher.kernel().llm().write().await.register(
            "mock",
            Arc::new(Provider::Mock(
                MockClient::new("distilled summary").with_delay(Duration::from_millis(800)),
            )),
        );

        let principal = PrincipalId::system();
        let here = crate::kj::test_helpers::register_context_with_model(&dispatcher, Some("here"), None, principal, &["distill"]);
        let sink = register_context(&dispatcher, Some("sink"), None, principal);
        // `push` delivers immediately, so the target needs a document to
        // receive the distilled block.
        dispatcher
            .block_store()
            .create_document(sink, kaijutsu_types::DocKind::Conversation, None)
            .expect("create_document (sink)");
        // summarize needs blocks to distill — seed one.
        dispatcher
            .block_store()
            .create_document(here, kaijutsu_types::DocKind::Conversation, None)
            .expect("create_document");
        dispatcher
            .block_store()
            .insert_block(
                here,
                None,
                None,
                kaijutsu_types::Role::User,
                kaijutsu_types::BlockKind::Text,
                "something worth distilling",
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
            )
            .expect("insert block");

        let kaish = embedded_with_kj(dispatcher.clone(), here).await;

        // Control: a plain shell sleep well past the 300ms watchdog is NOT
        // wrapped in patient, so it must be interrupted (cancelled fast, nonzero
        // exit) — proving the watchdog is live and tight in this harness.
        let control = kaish
            .execute_with_options("sleep 5", ExecuteOptions::default())
            .await
            .expect("kaish exec (control sleep)");
        assert!(
            !control.ok(),
            "control sleep 5 under a 300ms watchdog must be interrupted, got {control:?}"
        );

        // Headline: the 800ms distill outlasts the same 300ms watchdog but still
        // completes, because patient froze the script clock for the LLM hold.
        let res = kaish
            .execute_with_options("kj drift push sink --summarize", ExecuteOptions::default())
            .await
            .expect("kaish exec (distill)");
        assert!(
            res.ok(),
            "slow distill should survive the tight watchdog under patient, got code {} / {:?}",
            res.code,
            res.text_out()
        );
        assert_ne!(
            res.code, 124,
            "distill must not trip the script timeout (124)"
        );
        assert!(
            res.text_out().contains("drifted"),
            "distill should have delivered the summary: {}",
            res.text_out()
        );
    }

    /// Regression guard for the outer-help-router papercut, end-to-end through
    /// the kaish bridge: `kj <group> <leaf> --help` must render the *leaf's*
    /// clap help, not the generic whole-tool help.
    ///
    /// kaish's `dispatch_command` intercepts `--help` (renders the whole-tool
    /// help, skips the tool) unless the tool's **root** schema claims the
    /// `help` flag. kj re-parses its argv with clap and wants `--help` at the
    /// leaf, and `owns_output` must stay `false` for uniform `--json`
    /// formatting (see `schema()`), so `schema()` pushes a root `help`/`h`
    /// param to satisfy `schema_claims("help")`.
    #[tokio::test]
    async fn owns_output_routes_leaf_help_through_kaish() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let principal = PrincipalId::new();
        let home = register_context(&dispatcher, Some("help-home"), None, principal);
        let kaish = embedded_with_kj(dispatcher.clone(), home).await;

        let res = kaish
            .execute_with_options("kj context create --help", ExecuteOptions::default())
            .await
            .expect("kaish exec");
        let out = res.text_out();

        // Leaf help reached: clap's create-subcommand usage + its positional.
        assert!(
            out.contains("Usage: create [OPTIONS] <CHARACTER>")
                && out.contains("The live character that performs the new context"),
            "`kj context create --help` must render the leaf's clap help; got:\n{out}"
        );
        // NOT intercepted by the outer router (which would emit the whole-tool
        // help headed by the kj banner instead of the create leaf).
        assert!(
            !out.contains("# kj — kernel command interface"),
            "outer help router intercepted `kj context create --help` — it \
             rendered top-level help instead of the leaf; got:\n{out}"
        );
    }

    /// `kj fork --include <range>` through the kaish bridge.
    /// `--include` reflects as a repeatable clap flag (`Vec<String>` →
    /// `ArgAction::Append`), so kaish hands the builtin its value as a
    /// `Value::Json(Array(...))` (one element per occurrence).
    /// `KjBuiltin::execute`'s argv reconstruction must expand that array into
    /// one argv token per element; Debug-formatting it into one token
    /// (`Json(Array [String("0:1")])`) makes the range parser reject a bad
    /// endpoint. This drives the forms end-to-end through kaish, including a repeated `--include` (two
    /// occurrences → the array path is guaranteed).
    ///
    /// Driving `kj fork` through kaish (rather than a direct `dispatch`
    /// call) stacks the interpreter's own frames on top of the fork's rc
    /// lifecycle, overflowing the default 2 MiB test stack; run it on the
    /// production rc stack instead (see `self_recreating_rc_chain_stops_at_
    /// guard` above for the pattern's origin).
    #[test]
    fn fork_include_ranges_survive_kaish_bridge() {
        crate::spawn_kaish_thread("rc-test-thread", || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build current-thread runtime")
                .block_on(fork_include_ranges_survive_kaish_bridge_body());
        })
        .expect("spawn rc-stack thread")
        .join()
        .expect("rc-stack thread panicked");
    }

    async fn fork_include_ranges_survive_kaish_bridge_body() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let principal = PrincipalId::new();
        let source = register_context(&dispatcher, Some("src"), None, principal);
        dispatcher
            .block_store()
            .create_document(source, kaijutsu_types::DocKind::Conversation, None)
            .expect("create_document");
        for body in ["alpha", "bravo", "charlie", "delta"] {
            dispatcher
                .block_store()
                .insert_block(
                    source,
                    None,
                    None,
                    kaijutsu_types::Role::User,
                    kaijutsu_types::BlockKind::Text,
                    body,
                    kaijutsu_types::Status::Done,
                    kaijutsu_types::ContentType::Plain,
                )
                .expect("insert block");
        }

        let kaish = embedded_with_kj(dispatcher.clone(), source).await;

        // Every documented endpoint form (int, end, end-N), plus a repeated
        // `--include` that forces the multi-occurrence array path.
        let cases = [
            ("k0", "--include 0:1"),
            ("k1", "--include end-2:"),
            ("k2", "--include :"),
            ("k3", "--include 2:end"),
            ("k4", "--include 0:1 --include 2:4"),
        ];
        for (label, flags) in cases {
            let script = format!("kj fork --name {label} {flags}");
            let res = kaish
                .execute_with_options(&script, ExecuteOptions::default())
                .await
                .expect("kaish exec");
            let combined = format!("out={} err={}", res.text_out(), res.err);
            assert!(
                res.ok(),
                "`{script}` must survive the kaish bridge: {combined}"
            );
            // Guard against a mangled token reaching the range parser.
            assert!(
                !combined.contains("valid endpoint") && !combined.contains("not a range"),
                "`{script}` reached the parser mangled: {combined}"
            );
        }
    }

    /// A latched `kj … --json` result must still surface the gate. Under `--json` a refusal renders as kaish's ordinary error
    /// envelope (`{"error", "code": 2}`) and the structured gate rides
    /// `ExecResult::baggage` — which is what the MCP shell layer and the RPC
    /// `execute_kj` path read. This drives a real latched command end-to-end
    /// through the kaish bridge to prove the baggage survives kaish's `--json`
    /// formatting.
    #[tokio::test]
    async fn json_flag_surfaces_and_preserves_latch() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let principal = PrincipalId::new();
        let home = register_context(&dispatcher, Some("latch-json-home"), None, principal);
        let doomed = register_context(&dispatcher, Some("doomed"), Some(home), principal);
        let kaish = embedded_with_kj(dispatcher.clone(), home).await;
        // The shell may archive it, so the latch has something to ask.
        dispatcher.kernel_db().lock().assign_stand_in_character(doomed, PrincipalId::new()).unwrap();

        let res = kaish
            .execute_with_options(
                "kj context archive doomed --json",
                ExecuteOptions::default(),
            )
            .await
            .expect("kaish exec");
        assert_eq!(
            res.code, 2,
            "an unconfirmed destructive kj op latches at exit 2 under --json too: out={} err={}",
            res.text_out(),
            res.err
        );

        // kaish's own error envelope carries the refusal prose under --json.
        let body: serde_json::Value = serde_json::from_str(&res.text_out())
            .unwrap_or_else(|e| panic!("--json latch output not JSON ({e}): {}", res.text_out()));
        assert_eq!(body["code"], serde_json::json!(2), "envelope: {body}");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|e| e.contains("--confirm") && e.contains("doomed")),
            "the error must be the ready-to-run confirmation: {body}"
        );
        // Not a kj-owned {ok,message} shape.
        assert!(
            body.get("ok").is_none(),
            "must not resemble an {{ok,message}} envelope: {body}"
        );

        // The structured gate survives so the MCP shell layer
        // (`shell_result_to_envelope`) still reads it from the returned result.
        let latch = latch_from_result(&res)
            .expect("the kj latch baggage must survive kaish's --json formatting");
        assert_eq!(latch.command, "kj context archive");
        assert_eq!(latch.target, "doomed");
        assert!(
            latch.hint.contains("--confirm") && latch.hint.contains("doomed"),
            "hint is the ready-to-run confirmation: {}",
            latch.hint
        );
    }

    /// End-to-end proof that a *real* latched kj command stamps its gate onto
    /// `ExecResult::baggage` through the full kaish bridge — not just the
    /// synthetic constructions the envelope tests use. `kj context archive
    /// <child>` without `--confirm` must come back exit 2 with a hint that
    /// re-runs the exact command with `--confirm`. This is what feeds the
    /// `--json`/MCP-shell/RPC surfacing.
    #[tokio::test]
    async fn kj_latch_stamps_exec_result_through_the_bridge() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let principal = PrincipalId::new();
        let home = register_context(&dispatcher, Some("latch-home"), None, principal);
        // A child of the shell's context, which the shell may archive.
        let doomed = register_context(&dispatcher, Some("doomed"), Some(home), principal);
        let kaish = embedded_with_kj(dispatcher.clone(), home).await;
        dispatcher.kernel_db().lock().assign_stand_in_character(doomed, PrincipalId::new()).unwrap();

        let res = kaish
            .execute_with_options("kj context archive doomed", ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert_eq!(
            res.code, 2,
            "an unconfirmed destructive kj op latches at exit 2: out={} err={}",
            res.text_out(),
            res.err
        );
        let latch = latch_from_result(&res)
            .expect("a latched kj result must carry its gate on baggage through the bridge");
        assert_eq!(latch.command, "kj context archive");
        assert_eq!(latch.target, "doomed");
        assert!(
            latch.hint.contains("--confirm") && latch.hint.contains("doomed"),
            "hint is the ready-to-run confirmation naming the target: {}",
            latch.hint
        );
    }
    /// The wire half of `kj diff`: `content_type` has to survive the
    /// kj → KjBuiltin → ExecResult bridge as the `text/x-diff` MIME string,
    /// because that string — and nothing else — is what the RPC shell path
    /// stamps onto the output block (`rpc.rs`, `set_content_type`). A typed
    /// block that loses its type here degrades to plain text everywhere: no
    /// diff rendering, no hydration projection.
    #[tokio::test]
    async fn kj_diff_carries_the_diff_mime_through_the_bridge() {
        let dispatcher = Arc::new(test_dispatcher().await);
        dispatcher.set_self_arc();
        let principal = PrincipalId::new();
        let home = register_context(&dispatcher, Some("diff-home"), None, principal);

        let dir = tempfile::tempdir().expect("tmpdir");
        std::fs::write(dir.path().join("w.txt"), "before\n").expect("write");
        dispatcher
            .kernel()
            .mount("/mnt/wire", crate::vfs::LocalBackend::new(dir.path()))
            .await;

        // Diverge the document copy from disk so there is something to show.
        {
            let blocks = dispatcher.block_store();
            let cache = dispatcher.kernel().file_cache().clone();
            let (ctx, block) = cache.try_get_or_load("/mnt/wire/w.txt").await.expect("load");
            blocks
                .edit_text(ctx, &block, 0, "after\n", "before\n".chars().count())
                .expect("edit");
            cache.mark_dirty("/mnt/wire/w.txt").unwrap();
        }

        let kaish = embedded_with_kj(dispatcher.clone(), home).await;
        let res = kaish
            .execute_with_options("kj diff /mnt/wire/w.txt", ExecuteOptions::default())
            .await
            .expect("kaish exec");
        assert!(res.ok(), "kj diff failed: out={} err={}", res.text_out(), res.err);
        assert_eq!(
            res.content_type.as_deref(),
            Some("text/x-diff"),
            "kj diff must reach the block layer typed"
        );
        let out = res.text_out().into_owned();
        assert!(out.contains("-before") && out.contains("+after"), "got: {out}");
        kaijutsu_diff::parse(&out).expect("what lands on the block must parse as a diff");
    }
}
