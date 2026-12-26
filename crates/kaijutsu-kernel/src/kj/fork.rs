//! Fork subcommand: spawn a child context from the current one.
//!
//! Fork strategy is KV-cache strategy (copy cost is a non-issue — storage is
//! cheap). Every shape is an **interval selection** over the parent's ordered
//! block log (`docs/fork-filters.md`): a preset supplies the `base`, `--include`
//! / `--exclude` ranges refine it, and the result drives the copy.
//! - **Full fork** (default, no narrowing) — the whole context into a fresh
//!   lineage = a NEW KV cache (resume-as-another-model, orchestrator repair,
//!   drift-a-summary-back). Preserves DTE history (the plain `fork_document`).
//! - **Filtered fork** — any narrowing selection (`--preset window|spawn`, a
//!   user patch, or ad-hoc `--include`/`--exclude` ranges; `--exclude <block>`
//!   exact-key drops still ride here). Routes through `fork_document_filtered`.
//!   Last-N is spelled `--include end-N:` (the retired `--shallow`/`--depth`).
//! - **Compact fork** (`--compact`) — distill a summary seed (`fork_compact`).

use clap::Parser;
use kaijutsu_types::{
    ContentType, ContextId, ContextState, ForkKind, PrincipalId,
};

use crate::kernel_db::ContextRow;
use crate::llm::splice::{SpliceItem, plan_splice};

use super::effect::{Classify, Effect};
use super::{KjCaller, KjDispatcher, KjResult};

#[derive(Parser, Debug, Default)]
#[command(name = "fork", about = "Fork the current context into a child", disable_help_subcommand = true, no_binary_name = true)]
pub(crate) struct ForkArgs {
    /// Label for the child.
    #[arg(long, short = 'n')]
    name: Option<String>,
    /// Seed prompt; drives the child's turn.
    #[arg(long)]
    prompt: Option<String>,
    /// Preset whose fork filters select what the child copies.
    #[arg(long)]
    preset: Option<String>,
    /// Working directory for the forked context's shell. Defaults to the source context's working directory.
    #[arg(long)]
    pwd: Option<String>,
    /// Start the child in staging state.
    #[arg(long, visible_alias = "staging")]
    stage: bool,
    /// Move the session to the child after forking.
    #[arg(long)]
    switch: bool,
    /// Summarize earlier work on the forking context's distill slot; retain chosen instructions and the latest complete turn.
    #[arg(long, conflicts_with_all = ["preset", "include", "exclude"])]
    compact: bool,
    /// Include only these ranges (repeatable). A range is [lo]:[hi], half-open [lo, hi).
    #[arg(long)]
    include: Vec<String>,
    /// Exclude from the fork (repeatable): a range or an exact block key.
    #[arg(long)]
    exclude: Vec<String>,
    /// Drop bulk from the child: images, thinking, tool_results, or mcp:<server>.
    #[arg(long, value_delimiter = ',', conflicts_with = "compact")]
    drop: Vec<String>,
}

/// A result over this many bytes loses its bulk under `kj fork --drop`.
const DROP_LIMIT: usize = 1024;

/// What `kj context rotate --migrate` drops when no `--drop` is given.
pub(super) const MIGRATE_DROP: &[&str] = &["images", "tool_results", "thinking"];

/// The fork-time interval selection, resolved at the fork instant from the
/// recalled preset patch (`base` + stored include/exclude rows) composed with
/// the on-this-command `--include` / `--exclude` ranges, plus the dedicated
/// `--exclude <block-key>` exact drops. See `docs/fork-filters.md`.
struct ForkSelection {
    /// Positional keep-set over the parent's fork-instant ordered snapshot.
    /// `None` only on the plain full-copy fast path (base `full`, nothing
    /// narrowing) — which keeps the history-preserving `fork_document` copy
    /// instead of the snapshot-rebuilding filtered copy.
    selection: Option<crate::blocks::IntervalSet>,
    /// CLI `--exclude <block-key>` exact-form drops, validated present in the
    /// source. Composed as a predicate exclusion on top of the positional
    /// selection (the orchestrator-repair path).
    exclude_block_ids: std::collections::HashSet<String>,
    /// True when the fork narrows the parent → `ForkKind::Filtered` + the
    /// filtered copy path. False = a plain full copy (`ForkKind::Full`).
    filtered: bool,
    /// What the child's first request costs against the parent's cache when
    /// the fork drops history: estimated tokens after the first dropped
    /// block, and the signed thinking blocks after it.
    cost: Option<(u64, usize)>,
}

/// Parse a list of range specs into a canonical [`IntervalSet`], surfacing the
/// offending spec alongside the [`RangeError`] for a quotable message.
fn parse_range_specs(
    specs: &[String],
    len: usize,
) -> Result<crate::blocks::IntervalSet, (String, crate::blocks::RangeError)> {
    let mut ranges = Vec::with_capacity(specs.len());
    for s in specs {
        let r = crate::blocks::parse_range(s, len).map_err(|e| (s.clone(), e))?;
        ranges.push(r);
    }
    Ok(crate::blocks::IntervalSet::from_ranges(ranges))
}

/// Render canonical runs as `lo:hi, …` for an error message naming the
/// positions that violated the include invariant.
fn fmt_runs(runs: &[std::ops::Range<usize>]) -> String {
    runs.iter()
        .map(|r| format!("{}:{}", r.start, r.end))
        .collect::<Vec<_>>()
        .join(", ")
}

impl KjDispatcher {
    /// Resolve `--drop` against `source`. An `mcp:<server>` entry names the
    /// tools the source's binding resolved for that server, and fails when
    /// it resolved none.
    pub(super) fn resolve_drop(&self, source: ContextId, entries: &[String]) -> Result<Option<crate::blocks::DropSpec>, String> {
        if entries.is_empty() || entries.iter().all(|e| e.trim() == "none") {
            return Ok(None);
        }
        let mut spec = crate::blocks::DropSpec { limit: DROP_LIMIT, ..Default::default() };
        for entry in entries {
            match entry.trim() {
                "images" => spec.images = true,
                "thinking" => spec.thinking = true,
                "tool_results" => spec.tool_results = true,
                other => {
                    let Some(server) = other.strip_prefix("mcp:").filter(|s| !s.is_empty()) else {
                        return Err(format!(
                            "--drop {other}: expected images, thinking, tool_results, mcp:<server>, or none alone"
                        ));
                    };
                    let binding = self.kernel_db().lock().get_context_binding(source).map_err(|e| e.to_string())?;
                    let instances = [
                        crate::mcp::external_instance_id(server),
                        crate::mcp::context_servers::context_instance_id(source, server),
                    ];
                    let names: Vec<String> = binding
                        .map(|b| {
                            b.name_map
                                .into_iter()
                                .filter(|(_, (instance, _))| instances.contains(instance))
                                .map(|(visible, _)| visible)
                                .collect()
                        })
                        .unwrap_or_default();
                    if names.is_empty() {
                        return Err(format!("--drop mcp:{server}: this context has named no tools of an MCP server called {server}"));
                    }
                    spec.tool_names.extend(names);
                }
            }
        }
        Ok(Some(spec))
    }

    /// Recall a preset patch and compose it with the CLI ranges into the
    /// fork-time keep-set (`kept = (base ∩ ∪cli_inc) \ ∪exc`), resolved against
    /// the parent's fork-instant ordered snapshot.
    ///
    /// Composition (Amy 2026-06-12 #2): a preset's stored includes WIDEN the
    /// recalled base (a patch may resurrect a section) and are NOT
    /// invariant-checked — only on-this-command CLI `--include`s are sacred and
    /// get the loud include invariant. Excludes union across layers (preset rows
    /// ∪ CLI). `--exclude` values that aren't ranges are taken as exact block
    /// keys (validated present) and ride as a predicate exclusion.
    async fn resolve_fork_selection(
        &self,
        source_id: ContextId,
        preset_label: Option<&str>,
        cli_includes: &[String],
        cli_excludes: &[String],
        before_timestamp: u64,
    ) -> Result<ForkSelection, String> {
        use crate::blocks::{IntervalSet, RangeError, SelectionError};

        // The fork-instant ordered snapshot — the universe positions address
        // (order_key / BlockId order, the same `fork_filtered` rebuilds). MUST be
        // filtered by the SAME `before_timestamp` the copy uses: a block appended
        // between this read and the copy would shift every tail position by one,
        // so the resolved selection would index the wrong blocks. One timestamp,
        // captured by the caller, threads through both.
        let snapshots: Vec<_> = self
            .block_store()
            .block_snapshots(source_id)
            .map_err(|e| format!("could not read source blocks: {e}"))?
            .into_iter()
            .filter(|s| s.created_at <= before_timestamp)
            .collect();
        let len = snapshots.len();

        // ── Recall the preset patch (a snapshot — later edits don't reach an
        // already-forked context). Factory `full`/`window`/`spawn` carry only a
        // `base` row; a user patch may add `include`/`exclude` rows. Other arg
        // names (model knobs) are applied via `apply_preset`, not here.
        let mut base_selector = "full".to_string();
        let mut preset_inc_specs: Vec<String> = Vec::new();
        let mut preset_exc_specs: Vec<String> = Vec::new();
        if let Some(label) = preset_label {
            let preset_id = {
                let db = self.kernel_db().lock();
                db.get_preset_by_label(label)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("preset '{label}' not found"))?
                    .preset_id
            };
            let args = {
                let db = self.kernel_db().lock();
                db.get_preset_args(preset_id, "fork").map_err(|e| e.to_string())?
            };
            for a in args {
                match a.arg_name.as_str() {
                    "base" => base_selector = a.arg_value,
                    "include" => preset_inc_specs.push(a.arg_value),
                    "exclude" => preset_exc_specs.push(a.arg_value),
                    _ => {}
                }
            }
        }

        // ── Resolve the base selector → IntervalSet over [0, len) ───────────
        let base_is_full = base_selector == "full";
        let base = match base_selector.as_str() {
            "full" => IntervalSet::full(len),
            "spawn" => IntervalSet::empty(),
            "window" => {
                // The `window` shape reads the PARENT's hydration policy. No row
                // = a configuration mistake ("no notch is defined here"), loud per
                // docs/fork-filters.md — not a degenerate full.
                let policy = {
                    let db = self.kernel_db().lock();
                    db.get_hydration_policy(source_id).map_err(|e| e.to_string())?
                };
                let (marker, window) = policy.ok_or_else(|| {
                    "preset 'window' needs a hydration policy on the parent, but none is set \
                     — mark one with `kj context hydrate --mark`, or pick a different preset"
                        .to_string()
                })?;
                // A marker absent from the snapshot is anomalous (markers point at
                // durable blocks) — fail-safe to the whole log rather than hide
                // context behind a stale marker (matches the hydrate side).
                let marker_idx = snapshots.iter().position(|b| b.id == marker);
                if marker_idx.is_none() {
                    tracing::warn!(
                        context_id = %source_id,
                        "kj fork --preset window: hydration marker not in snapshot; \
                         carrying the whole log"
                    );
                }
                crate::blocks::window_base(len, marker_idx, window as usize)
            }
            other => {
                // Forward-looking: a user patch may store a literal range as base.
                let r = crate::blocks::parse_range(other, len)
                    .map_err(|e| format!("preset base '{other}': {e}"))?;
                IntervalSet::from_ranges([r])
            }
        };

        // Preset includes WIDEN the base; preset excludes union into the
        // subtraction set.
        let preset_inc = parse_range_specs(&preset_inc_specs, len)
            .map_err(|(s, e)| format!("preset include '{s}': {e}"))?;
        let preset_exc = parse_range_specs(&preset_exc_specs, len)
            .map_err(|(s, e)| format!("preset exclude '{s}': {e}"))?;
        let effective_base = base.union(&preset_inc);

        // CLI includes — ranges only, sacred (the loud include invariant).
        let cli_inc = parse_range_specs(cli_includes, len)
            .map_err(|(s, e)| format!("--include '{s}': {e}"))?;
        let cli_inc_opt = if cli_includes.is_empty() { None } else { Some(cli_inc) };

        // CLI excludes — a range, or (NotARange = the wrong colon count) the exact
        // `--exclude <block-key>` form. A typo'd/absent key fails LOUD: a silent
        // no-op would leave the offending block in a "repaired" child.
        let mut cli_exc_ranges: Vec<std::ops::Range<usize>> = Vec::new();
        let mut exclude_block_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        for spec in cli_excludes {
            match crate::blocks::parse_range(spec, len) {
                Ok(r) => cli_exc_ranges.push(r),
                Err(RangeError::NotARange(_)) => {
                    let id = kaijutsu_types::BlockId::from_key(spec).ok_or_else(|| {
                        format!("--exclude '{spec}': not a range and not a valid block key")
                    })?;
                    if !snapshots.iter().any(|b| b.id == id) {
                        return Err(format!("--exclude block '{spec}' is not in this context"));
                    }
                    exclude_block_ids.insert(id.to_key());
                }
                Err(e) => return Err(format!("--exclude '{spec}': {e}")),
            }
        }
        let excludes = preset_exc.union(&IntervalSet::from_ranges(cli_exc_ranges));

        // ── Compose: kept = (effective_base ∩ ∪cli_inc) \ ∪exc ──────────────
        // The include invariant names the culprit: the preset's shape (when one
        // was recalled) or an exclude. No silent winner.
        let kept = crate::blocks::resolve_keep_set(&effective_base, cli_inc_opt.as_ref(), &excludes)
            .map_err(|SelectionError::IncludeViolation { missing }| {
                let culprit = match preset_label {
                    Some(label) => format!("preset '{label}' or an exclude"),
                    None => "an exclude".to_string(),
                };
                format!(
                    "--include conflicts with the selection: positions {} fall outside the kept \
                     set ({culprit} removed them). Drop the preset, adjust the range, or exclude \
                     explicitly.",
                    fmt_runs(&missing)
                )
            })?;

        // Block-key excludes are a PREDICATE applied during the copy, not part of
        // the positional `excludes` set — so `resolve_keep_set` can't see them eat
        // an explicit include. Close that hole here: an exact `--exclude <key>`
        // landing on a CLI-`--include`d position is the same loud contradiction
        // (`--include 0:5 --exclude <block@2>` must refuse, no silent winner).
        if let Some(inc) = &cli_inc_opt
            && !exclude_block_ids.is_empty()
        {
            let clobbered: Vec<String> = snapshots
                .iter()
                .enumerate()
                .filter(|(pos, snap)| {
                    inc.contains_position(*pos) && exclude_block_ids.contains(&snap.id.to_key())
                })
                .map(|(pos, snap)| format!("{} (position {pos})", snap.id.to_key()))
                .collect();
            if !clobbered.is_empty() {
                return Err(format!(
                    "--include conflicts with --exclude: the block-key exclude(s) {} sit inside an \
                     explicit --include range. Drop the --exclude or narrow the --include.",
                    clobbered.join(", ")
                ));
            }
        }

        // ── Cut hygiene: route the resolved positional keep-set through the
        // SAME splicer `mailbox::rehydrate_windowed` uses (`llm::splice`),
        // instead of applying it raw as `contains_position`. A raw keep-set
        // is order-blind and can end a run on a `ToolCall` (dropping its
        // `ToolResult`) or begin one on a `Model` continuation / agent
        // `ToolResult` (a leading orphan) — exactly the hazards `plan_splice`
        // exists to close. Snapping only ENLARGES a run (`snap_start`/
        // `snap_end` never shrink), so this can't violate the include
        // invariant already checked above. `Seam` items are discarded here:
        // a seam marks elided material for a *live LLM conversation*
        // (`push_seam`), and a forked child's durable block log has no
        // analogous "archived middle" placeholder to inject.
        let spliced = plan_splice(&snapshots, kept.runs());
        let kept = IntervalSet::from_ranges(spliced.into_iter().filter_map(|item| match item {
            SpliceItem::Keep(i) => Some(i..i + 1),
            SpliceItem::Seam { .. } => None,
        }));

        // Plain full-copy fast path: base `full`, nothing narrowing → keep the
        // history-preserving `fork_document` copy + ForkKind::Full. Any preset
        // base other than full, any include, or any exclusion narrows.
        let narrows = !base_is_full
            || cli_inc_opt.is_some()
            || !excludes.is_empty()
            || !exclude_block_ids.is_empty();

        // The child shares the parent's cached prefix up to the first block
        // the model would have read that the fork drops.
        let carried = |pos: usize, snap: &kaijutsu_types::BlockSnapshot| {
            kept.contains_position(pos) && !exclude_block_ids.contains(&snap.id.to_key())
        };
        let cost = if narrows {
            snapshots
                .iter()
                .enumerate()
                .position(|(pos, snap)| crate::llm::hydrate::is_history_eligible(snap) && !carried(pos, snap))
                .map(|first| {
                    let after: Vec<_> = snapshots.iter().enumerate().skip(first)
                        .filter(|(pos, snap)| carried(*pos, snap))
                        .map(|(_, snap)| snap.clone())
                        .collect();
                    crate::llm::prefix::edit_cost(&after)
                })
        } else {
            None
        };

        Ok(ForkSelection {
            selection: if narrows { Some(kept) } else { None },
            exclude_block_ids,
            filtered: narrows,
            cost,
        })
    }

    /// Fail fast when a fork's requested `--name` is already taken — BEFORE any
    /// context/document/LLM work — so a conflict can't strand a half-built child
    /// (an orphan distilled document) and the caller gets an actionable message
    /// (the existing context's full id + how to reach it) instead of a bare
    /// unique-constraint bounce from deep inside the insert. The DB's unique
    /// index stays the real guard: a label that wins the race between this check
    /// and the insert still fails loud there. `None`/free label → `Ok`.
    fn ensure_label_available(&self, label: Option<&str>) -> Result<(), String> {
        let Some(label) = label else {
            return Ok(());
        };
        let existing = {
            let db = self.kernel_db().lock();
            db.find_context_by_label(label).map_err(|e| e.to_string())?
        };
        if let Some(row) = existing {
            let id = row.context_id.to_hex();
            return Err(format!(
                "label '{label}' is already in use by context {id} — switch to it with \
                 `kj context switch '{id}'`, or fork under a different --name"
            ));
        }
        Ok(())
    }

    pub(crate) async fn dispatch_fork(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let args = match super::try_parse_cached::<ForkArgs, _, _>(argv) {
            Ok(a) => a,
            Err(e) => {
                if matches!(
                    e.kind(),
                    clap::error::ErrorKind::DisplayHelp
                        | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                ) {
                    return KjResult::ok_ephemeral(e.to_string(), ContentType::Plain);
                }
                return KjResult::Err(format!("kj fork: {e}"));
            }
        };

        // All fork variants snapshot a context into a child — gated on `fork`.
        if let Err(denied) = self.require_cap(caller, crate::mcp::Capability::Fork, "fork") {
            return denied;
        }

        // A private context is forked only by the assist turn itself.
        if let Some(source) = caller.inv.context_id
            && let Err(e) = super::refs::gate_block_context(&self.kernel_db().lock(), caller, source)
        {
            return KjResult::Err(format!("kj fork: {e}"));
        }

        if let Some(source) = caller.inv.context_id {
            match self.kernel_db().lock().is_root_console(source) {
                Ok(false) => {}
                Ok(true) => return KjResult::Err(
                    "kj fork: a root console is not forked, since the fork would be a second context its \
                     character performs; `kj context rotate` starts it fresh"
                        .to_string(),
                ),
                Err(e) => return KjResult::Err(format!("kj fork: {e}")),
            }
            if let Err(refusal) = self.refuse_client_fork(source) {
                return KjResult::Err(format!("kj fork: {refusal}"));
            }
            // The child continues the source's performance, so `--prompt`
            // from a context a person performs asks for a turn that would
            // refuse; refuse before the child is made.
            if args.prompt.is_some()
                && !args.stage
                && let Err(refusal) = crate::runtime::turn_identity::refuse_a_persons_context(&self.kernel_db().lock(), source)
            {
                return KjResult::Err(format!("kj fork: {refusal}"));
            }
        }

        if args.compact {
            return self.fork_compact(&args, caller).await;
        }

        self.fork_full(&args, caller).await
    }

    /// A client-driven context is not forked: the child would hold the
    /// session's history as a context no client drives. The client's own
    /// subagents attach through the session instead.
    fn refuse_client_fork(&self, source: ContextId) -> Result<(), String> {
        let db = self.kernel_db().lock();
        match db.context_placement(source).map_err(|e| e.to_string())? {
            crate::kernel_db::ContextPlacement::Kernel => Ok(()),
            crate::kernel_db::ContextPlacement::Client => {
                let name = db.context_name(source);
                let attach = match db.agent_session_of_context(source).map_err(|e| e.to_string())? {
                    Some(row) => format!(
                        "`kj session attach --agent '{}' --session '{}' --subagent '<id>'`", row.agent, row.session_id
                    ),
                    _ => "`kj session attach --agent '<agent>' --session '<session>' --subagent '<id>'`".to_string(),
                };
                Err(format!(
                    "context {name} is driven by an external client and is not forked; nothing changed. \
                     Attach a subagent through its client session instead: {attach}"
                ))
            }
        }
    }

    /// Apply MCP fork mode exclusions to a newly forked context.
    ///
    /// Servers with `McpForkMode::Exclude` have their tools denied via ToolFilter.
    /// Called after drift.register_fork() so the context handle exists.
    async fn apply_fork_mcp_exclusions(&self, _new_id: ContextId) {
        // MCP fork-mode exclusions were removed alongside the legacy MCP
        // pool in Phase 1 M5. A Phase 2+ replacement will live against
        // ExternalMcpServer health/policy.
    }

    /// Choose the child's cwd before any mutation: `--pwd`, or else the
    /// source's stored cwd. Either is checked the way `cd` would enter it, so
    /// a child never starts in a missing directory, where its fork rc would
    /// not run.
    async fn fork_cwd(&self, caller: &KjCaller, source: ContextId, pwd: Option<&str>) -> Result<Option<String>, String> {
        self.kernel_db().lock().require_local_execution(source).map_err(|e| e.to_string())?;
        let identity = crate::runtime::context_shell::ShellIdentity {
            requester: caller.inv.principal_id, performer: caller.inv.actor_id, reviewer: caller.inv.reviewer_id,
            context: source, session: caller.inv.session_id,
        };
        if let Some(pwd) = pwd {
            crate::runtime::shell_state::check_shell_cwd(self, identity, std::path::Path::new(pwd))
                .await
                .map_err(|e| format!("--pwd {e}"))?;
            return Ok(Some(pwd.to_string()));
        }
        let inherited = crate::runtime::shell_state::read_context_cwd(&self.kernel_db().lock(), source)?;
        let Some(cwd) = inherited else { return Ok(None) };
        crate::runtime::shell_state::check_shell_cwd(self, identity, &cwd)
            .await
            .map_err(|e| format!("the current context's cwd {e}; name the child's directory with --pwd DIR"))?;
        Ok(Some(cwd.to_string_lossy().into_owned()))
    }

    async fn fork_full(&self, args: &ForkArgs, caller: &KjCaller) -> KjResult {
        let label = args.name.clone();
        let prompt = args.prompt.clone();
        let preset_label = args.preset.clone();
        let pwd_override = args.pwd.clone();
        let staging = args.stage;

        let source_id = match caller.require_context() {
            Ok(id) => id,
            Err(e) => return e,
        };
        let child_cwd = match self.fork_cwd(caller, source_id, pwd_override.as_deref()).await {
            Ok(cwd) => cwd,
            Err(e) => return KjResult::Err(format!("kj fork: {e}")),
        };

        // Reject a taken label up front — before copying the document — so a
        // conflict can't strand an orphan copy and the caller gets an
        // actionable message instead of a late unique-constraint bounce.
        if let Err(e) = self.ensure_label_available(label.as_deref()) {
            return KjResult::Err(format!("kj fork: {e}"));
        }

        let new_id = ContextId::new();

        // One fork-instant timestamp threads through selection resolution AND the
        // copy, so both address the SAME block universe (no off-by-one from a
        // concurrent append between the two reads).
        let fork_ts = kaijutsu_types::now_millis();

        // Recall the preset patch + compose the CLI ranges into the fork-time
        // keep-set, BEFORE any mutations. A range/preset/key error (including the
        // loud include invariant, and a typo'd `--exclude` block key) fails here.
        let selection = match self
            .resolve_fork_selection(
                source_id,
                preset_label.as_deref(),
                &args.include,
                &args.exclude,
                fork_ts,
            )
            .await
        {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj fork: {e}")),
        };
        let drop = match self.resolve_drop(source_id, &args.drop) {
            Ok(d) => d,
            Err(e) => return KjResult::Err(format!("kj fork: {e}")),
        };
        // A narrowing selection or a drop is a Filtered fork; a plain full
        // copy stays Full.
        let filtered = selection.filtered || drop.is_some();
        let fork_kind = if filtered {
            ForkKind::Filtered
        } else {
            ForkKind::Full
        };

        // Deep-copy the BlockStore document. Plain full copy by default (the
        // history-preserving path); a narrowing selection routes through the
        // filtered copy (snapshot-rebuilt with the positional keep-set +
        // block-key drops).
        let copy = if filtered {
            let filter = crate::blocks::ForkBlockFilter {
                selection: selection.selection.clone(),
                exclude_block_ids: selection.exclude_block_ids.clone(),
                drop,
                ..Default::default()
            };
            self.block_store()
                .fork_document_filtered(source_id, new_id, fork_ts, &filter)
        } else {
            self.block_store().fork_document(source_id, new_id).map(|()| Default::default())
        };
        let dropped = match copy {
            Ok(report) => report,
            Err(e) => return KjResult::Err(format!("kj fork: failed to copy document: {e}")),
        };

        // A block still `Running` or `Waiting` in the parent was copied as
        // such, and nothing in the child will ever finish it — the parent's
        // stream, tool, or ask is the parent's. Close them here, the way the
        // restart sweep does, so they neither pin a client's in-flight strip
        // nor wait forever on an answer that cannot reach them. The parent's
        // own blocks are untouched. The count rides on the fork marker below.
        let closed_at_fork = match self.block_store().abandon_open_blocks(
            new_id,
            "left open in the parent when this context was forked; nothing is being retried here",
        ) {
            Ok(closed) => closed,
            Err(error) => return KjResult::Err(format!("kj fork: child {new_id} could not close interrupted work: {error}")),
        };
        // Loads ride with the binding the fork copied (`docs/tools.md`).
        if let Err(e) = self.carry_tool_loads(
            source_id,
            new_id,
            |b| selection.exclude_block_ids.contains(&b.id.to_key()),
            caller.inv.principal_id,
        ) {
            return KjResult::Err(format!("kj fork: child {new_id} could not carry its loaded tools: {e}"));
        }

        // 3d — hydration policy travel. The policy row travels iff the marked
        // block survived the selection. The marker remap is mechanical: fork
        // preserves `(principal, seq)` and rewrites only the context part, so
        // `P_child = BlockId::new(child_ctx, P.principal_id, P.seq)` (see
        // `docs/fork-filters.md`). This ONE rule yields all the documented
        // cases — full: marker always copied → travels; window: marker is the
        // prefix end, in the kept set by construction → travels; spawn: nothing
        // copied → marker absent → dropped (child rc re-marks); ad-hoc: iff the
        // marker survived. A *corrupt* parent policy fails the fork loud (same
        // posture as the hydrate side), not a silent drop.
        let parent_policy = match self.kernel_db().lock().get_hydration_policy(source_id) {
            Ok(p) => p,
            Err(e) => return KjResult::Err(format!("kj fork: {e}")),
        };
        let child_marker = parent_policy
            .as_ref()
            .map(|(m, _)| kaijutsu_types::BlockId::new(new_id, m.principal_id, m.seq));
        let policy_travels = child_marker.as_ref().is_some_and(|cm| {
            self.block_store()
                .get_block_snapshot(new_id, cm)
                .ok()
                .flatten()
                .is_some()
        });

        // The child's own tail block — read from the block store now, OUTSIDE
        // the `kernel_db` lock taken below, so the two locks are never held at
        // once (block_store then kernel_db, same order as everywhere else in
        // this file). Only consumed by the hydration backstop further down:
        // when no policy travels for a beat-attached child, its default window
        // anchors at ITS OWN tail, not the parent's marker.
        let child_tail = self.block_store().last_block_id(new_id);

        // Write-through: KernelDb then DriftRouter
        let admission = {
            let mut db = self.kernel_db().lock();

            // Inherit the workspace from the source. The child copies the
            // source's context character, so it runs on the source's model
            // slots and answers to the source.
            let source_row = db.get_context(source_id).ok().flatten();
            let source_ws = source_row.as_ref().and_then(|r| r.workspace_id);

            let row = ContextRow {
                context_id: new_id,
                label: label.clone(),
                system_prompt: None,
                context_state: if staging {
                    ContextState::Staging
                } else {
                    ContextState::Live
                },
                created_at: kaijutsu_types::now_millis() as i64,
                created_by: caller.inv.principal_id,
                forked_from: Some(source_id),
                fork_kind: Some(fork_kind),
                archived_at: None,
                workspace_id: source_ws,
                preset_id: None,
                concluded_at: None,
                last_activity_at: None,
                promoted_at: None,
                pinned_slot: None,
                demoted_at: None,
                paused_at: None,
                origin_host: None,
                performer: None, supervisor_ctx: None, persona: None, board_id: None,
            };
            let default_ws =
                match db.get_or_create_default_workspace(caller.inv.principal_id) {
                    Ok(id) => id,
                    Err(e) => return KjResult::Err(format!("kj fork: {e}")),
                };
            // Context row, cwd, and env/binding copy land in one transaction, so
            // a failure can't strand a committed-but-misconfigured context.
            if let Err(e) = db.insert_forked_context(&row, default_ws, source_id, child_cwd.as_deref()) {
                return KjResult::Err(format!("kj fork: {e}"));
            }

            // Carry the hydration policy when its marker survived (3d). The
            // child row exists now, so the `context_hydration` FK is satisfied.
            if policy_travels
                && let (Some((_, window)), Some(cm)) = (&parent_policy, &child_marker)
                && let Err(e) = db.set_hydration_policy(new_id, *cm, *window)
            {
                return KjResult::Err(format!("kj fork: failed to carry hydration policy: {e}"));
            }

            // Backstop half of the hydration invariant (docs/chameleon.md): a
            // context that HAS (or gains) a beat-track attachment must carry a
            // hydration-window policy, or an at-tempo driver hydrates the full,
            // ever-growing history every turn until the model's context window
            // overflows — the exact crash-loop this guards (an unwindowed gemma
            // player hit 70k tokens against a 32k window, retrying every beat).
            // The carry above already moved a *surviving* parent policy; this
            // covers the gap it leaves open: a full fork whose PARENT itself had
            // no policy. Keys on attachment PRESENCE
            // (`list_attachments_for_context`): the attachment copy (inside
            // `insert_forked_context`, just above) is the one signal that
            // tells a beat-driven fork from a plain one.
            match db.get_hydration_policy(new_id) {
                // A policy already landed — the carry above, or (in principle)
                // anything upstream. Never override: an operator's explicit
                // `kj context hydrate` or a create-rc window must win over this
                // backstop default.
                Ok(Some(_)) => {}
                Ok(None) => {
                    let has_attachment = match db.list_attachments_for_context(new_id) {
                        Ok(rows) => !rows.is_empty(),
                        Err(e) => {
                            return KjResult::Err(format!(
                                "kj fork: failed to check attachments for hydration backstop: {e}"
                            ));
                        }
                    };
                    if has_attachment
                        && let Some(marker) = child_tail
                        && let Err(e) = db.set_hydration_policy(
                            new_id,
                            marker,
                            crate::kernel_db::DEFAULT_HYDRATION_WINDOW,
                        )
                    {
                        return KjResult::Err(format!(
                            "kj fork: failed to set default hydration window: {e}"
                        ));
                    }
                    // else: no attachment → a plain, non-beat fork → leave the
                    // policy unset, preserving "take it all" full-fork semantics
                    // for ordinary (non-musician) lineages.
                }
                Err(e) => return KjResult::Err(format!("kj fork: {e}")),
            }
            crate::runtime::admission::ContextAdmission::for_inserted(&row)
        };
        self.membership_changed();

        // Register in DriftRouter
        {
            let mut drift = self.drift_router().write();
            if let Err(e) =
                drift.register_fork(new_id, label.as_deref(), source_id, caller.inv.principal_id)
            {
                return KjResult::Err(format!("kj fork: parent context not in router: {e}"));
            }
            // Set staging state if --stage flag was given
            if staging
                && let Err(e) = drift.set_state(new_id, ContextState::Staging)
            {
                return KjResult::Err(format!("kj fork: failed to set staging state: {e}"));
            }
        }

        // If --prompt given, inject a Drift block
        if let Some(note) = &prompt
            && let Err(e) = self.inject_fork_note(new_id, source_id, note, caller.inv.actor_id)
        {
            return KjResult::Err(format!("kj fork: failed to inject fork note: {e}"));
        }

        self.apply_fork_mcp_exclusions(new_id).await;

        // Fork marker: get source label + block count for the summary
        let source_label = {
            let db = self.kernel_db().lock();
            db.get_context(source_id)
                .ok()
                .flatten()
                .and_then(|r| r.label)
        };
        let block_count = self
            .block_store()
            .block_snapshots(new_id)
            .map(|b| b.len())
            .unwrap_or(0);
        // When the parent had a policy but the marker fell outside the
        // selection, the drop is visible in the marker (not silent) — softer
        // than the hydrate-side fail-loud, because a fresh fork's rc lifecycle
        // re-marks downstream.
        let mut notes: Vec<String> = Vec::new();
        if parent_policy.is_some() && !policy_travels {
            notes.push("hydration policy not carried (marker fell outside the selection or was an unsent draft)".to_string());
        }
        if closed_at_fork > 0 {
            notes.push(format!(
                "{closed_at_fork} block(s) left open in the parent were closed here"
            ));
        }
        notes.extend(dropped.note());
        let marker_note = (!notes.is_empty()).then(|| notes.join(" — "));
        if let Err(e) = self.inject_fork_marker(
            new_id,
            source_id,
            fork_kind,
            block_count,
            source_label.as_deref(),
            staging,
            marker_note.as_deref(),
            caller.inv.actor_id,
        ) {
            tracing::warn!("kj fork: failed to inject fork marker: {e}");
        }

        // Run rc fork-lifecycle scripts. Script failures surface as Error
        // blocks; a lifecycle bookkeeping fault stops later child admission.
        let lifecycle = crate::rc::run(
            self,
            crate::rc::RcInvocation {
                parent: Some(source_id),
                fork_kind: Some(fork_kind),
                ..crate::rc::RcInvocation::new("fork", &admission, &caller.cancel)
            },
            caller,
        )
            .await;

        if caller.cancel.is_cancelled() {
            return KjResult::Err(format!(
                "kj fork: child {} was committed, but its rc lifecycle was cancelled; \
                 no child turn was admitted",
                new_id.short()
            ));
        }
        if let Err(e) = lifecycle {
            return KjResult::Err(format!(
                "kj fork: child {} was committed, but its rc lifecycle could not settle: {e}; no child turn was admitted",
                new_id.short()
            ));
        }

        let switch = args.switch;
        self.request_child_turn(new_id, prompt.as_deref(), staging, caller);
        let short = new_id.short();
        let display = label.as_deref().unwrap_or(&short);
        let mut message = format!("forked to '{}' ({})", display, short);
        if let Some((tokens, thinking)) = selection.cost {
            message.push_str(&format!(
                "\nThe child shares the parent's cache up to the first dropped block; on its first \
                 request {}.",
                crate::llm::prefix::edit_cost_note(tokens, thinking)
            ));
        }
        if let Some(line) = child_cwd.as_deref().and_then(|cwd| crate::runtime::shell_state::root_cwd_line(new_id, cwd)) {
            message.push('\n');
            message.push_str(&line);
        }
        self.fork_outcome(new_id, label.as_deref(), switch, message)
    }

    async fn fork_compact(&self, args: &ForkArgs, caller: &KjCaller) -> KjResult {
        let label = args.name.clone();
        let prompt = args.prompt.clone();
        let pwd_override = args.pwd.clone();
        let staging = args.stage;

        let source_id = match caller.require_context() {
            Ok(id) => id,
            Err(e) => return e,
        };
        let child_cwd = match self.fork_cwd(caller, source_id, pwd_override.as_deref()).await {
            Ok(cwd) => cwd,
            Err(e) => return KjResult::Err(format!("kj fork --compact: {e}")),
        };

        // Reject a taken label up front — BEFORE the (slow, billed) distill and
        // before any document is created — so a conflict can't strand an orphan
        // distilled document and the caller gets an actionable message instead
        // of a bare unique-constraint bounce after the summary was already paid
        // for.
        if let Err(e) = self.ensure_label_available(label.as_deref()) {
            return KjResult::Err(format!("kj fork --compact: {e}"));
        }

        let new_id = ContextId::new();

        let source_row = match self.kernel_db().lock().get_context(source_id) {
            Ok(Some(row)) => row,
            Ok(None) => return KjResult::Err("kj fork --compact: source context is missing".into()),
            Err(e) => return KjResult::Err(format!("kj fork --compact: {e}")),
        };
        let (source_version, source_blocks) = {
            let Some(entry) = self.block_store().get(source_id) else {
                return KjResult::Err("kj fork --compact: source document is missing".into());
            };
            (entry.doc.version(), entry.doc.blocks_ordered())
        };
        let recent = crate::drift::most_recent_eligible_turn_group(&source_blocks);
        let retained: std::collections::HashSet<_> = recent.iter().map(|block| block.id)
            .chain(source_blocks.iter().filter(|block| crate::llm::is_system_prompt_section(block))
                .map(|block| block.id))
            .collect();
        let filter = crate::blocks::ForkBlockFilter {
            exclude_block_ids: source_blocks.iter().filter(|block| !retained.contains(&block.id))
                .map(|block| block.id.to_key()).collect(),
            ..Default::default()
        };

        // Keep the native working state and the summary tied to one source version.
        // The summary runs on the `distill` slot of the forking context.
        let summary = match self.summarize_for_continuation(source_id).await {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj fork --compact: {e}")),
        };

        if let Err(e) = self.block_store().fork_document_filtered_checked(
            source_id, new_id, kaijutsu_types::now_millis(), &filter, Some(source_version),
        ) {
            return KjResult::Err(format!("kj fork --compact: failed to retain working state: {e}"));
        }
        if let Err(error) = self.block_store().abandon_open_blocks(
            new_id,
            "left open in the parent when this context was forked; nothing is being retried here",
        ) {
            return KjResult::Err(format!("kj fork --compact: child {new_id} could not close interrupted work: {error}"));
        }
        if let Err(e) = self.carry_tool_loads(source_id, new_id, |_| false, caller.inv.principal_id) {
            return KjResult::Err(format!("kj fork --compact: child {new_id} could not carry its loaded tools: {e}"));
        }

        // Seed with distilled summary as a Drift block
        {
            let source_model = self.bound_model_name(source_id);
            // The distillation seed is a drift block, so it carries the
            // performer as its sender — same rule as the fork note/marker
            // below. The child's `created_by` (inserted further down) names
            // the requester instead; the two identities differ on purpose
            // and must not be conflated (`docs/approval-identity.md`,
            // "Three identities").
            let summary_id = match self.block_store().insert_drift_block_as(
                new_id,
                None,
                None,
                &summary,
                source_id,
                source_model,
                kaijutsu_types::DriftKind::Distill,
                Some(caller.inv.actor_id),
            ) {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj fork --compact: failed to insert summary: {e}")),
            };
            // The handoff is earlier evidence; retained native turns follow it.
            if let Err(e) = self.block_store().move_block(new_id, &summary_id, None) {
                return KjResult::Err(format!("kj fork --compact: failed to order handoff: {e}"));
            }
        }

        // If --prompt given, inject a fork note after the summary
        if let Some(note) = &prompt
            && let Err(e) = self.inject_fork_note(new_id, source_id, note, caller.inv.actor_id)
        {
            tracing::warn!("failed to inject fork note: {e}");
        }

        // Write-through: KernelDb then DriftRouter
        let admission = {
            let mut db = self.kernel_db().lock();

            let source_ws = source_row.workspace_id;

            let row = ContextRow {
                context_id: new_id,
                label: label.clone(),
                system_prompt: None,
                context_state: if staging { ContextState::Staging } else { ContextState::Live },
                created_at: kaijutsu_types::now_millis() as i64,
                created_by: caller.inv.principal_id,
                forked_from: Some(source_id),
                fork_kind: Some(ForkKind::Compact),
                archived_at: None,
                workspace_id: source_ws,
                preset_id: None,
                concluded_at: None,
                last_activity_at: None,
                promoted_at: None,
                pinned_slot: None,
                demoted_at: None,
                paused_at: None,
                origin_host: None,
                performer: None, supervisor_ctx: None, persona: None, board_id: None,
            };
            let default_ws =
                match db.get_or_create_default_workspace(caller.inv.principal_id) {
                    Ok(id) => id,
                    Err(e) => return KjResult::Err(format!("kj fork --compact: {e}")),
                };
            // Context row, cwd, and env/binding copy land in one transaction, so
            // a failure can't strand a committed-but-misconfigured context.
            if let Err(e) = db.insert_forked_context(&row, default_ws, source_id, child_cwd.as_deref()) {
                return KjResult::Err(format!("kj fork --compact: {e}"));
            }

            crate::runtime::admission::ContextAdmission::for_inserted(&row)
        };
        self.membership_changed();

        {
            let mut drift = self.drift_router().write();
            if let Err(e) =
                drift.register_fork(new_id, label.as_deref(), source_id, caller.inv.principal_id)
            {
                return KjResult::Err(format!(
                    "kj fork --compact: parent context not in router: {e}"
                ));
            }
            if staging
                && let Err(e) = drift.set_state(new_id, ContextState::Staging)
            {
                return KjResult::Err(format!("kj fork --compact: failed to set staging state: {e}"));
            }
        }

        self.apply_fork_mcp_exclusions(new_id).await;

        let source_label = {
            let db = self.kernel_db().lock();
            db.get_context(source_id)
                .ok()
                .flatten()
                .and_then(|r| r.label)
        };
        let block_count = self
            .block_store()
            .block_snapshots(new_id)
            .map(|b| b.len())
            .unwrap_or(0);
        if let Err(e) = self.inject_fork_marker(
            new_id,
            source_id,
            ForkKind::Compact,
            block_count,
            source_label.as_deref(),
            staging,
            None,
            caller.inv.actor_id,
        ) {
            tracing::warn!("kj fork --compact: failed to inject fork marker: {e}");
        }

        let lifecycle = crate::rc::run(
            self,
            crate::rc::RcInvocation {
                parent: Some(source_id),
                fork_kind: Some(ForkKind::Compact),
                ..crate::rc::RcInvocation::new("fork", &admission, &caller.cancel)
            },
            caller,
        )
            .await;

        if caller.cancel.is_cancelled() {
            return KjResult::Err(format!(
                "kj fork --compact: child {} was committed, but its rc lifecycle was \
                 cancelled; no child turn was admitted",
                new_id.short()
            ));
        }
        if let Err(e) = lifecycle {
            return KjResult::Err(format!(
                "kj fork --compact: child {} was committed, but its rc lifecycle could not settle: {e}; no child turn was admitted",
                new_id.short()
            ));
        }

        // POSIX-style: drive the child's autonomous turn (if --prompt) after all
        // fork-time block injections + rc lifecycle, then honor stay-on-parent
        // default / --switch via fork_outcome.
        let switch = args.switch;
        self.request_child_turn(new_id, prompt.as_deref(), staging, caller);
        let short = new_id.short();
        let display = label.as_deref().unwrap_or(&short);
        let mut message = format!("compact-forked to '{}' ({})", display, new_id.short());
        if let Some(line) = child_cwd.as_deref().and_then(|cwd| crate::runtime::shell_state::root_cwd_line(new_id, cwd)) {
            message.push('\n');
            message.push_str(&line);
        }
        self.fork_outcome(new_id, label.as_deref(), switch, message)
    }


    /// Build the terminal result for a completed fork.
    ///
    /// POSIX semantics: by default the caller stays on the parent and keeps
    /// running — the child id is returned in `data` so `for x in $(kj fork …)`
    /// and `kaish-last` can pick it up. `--switch` opts into moving the caller
    /// into the child (the old unconditional behaviour).
    fn fork_outcome(
        &self,
        new_id: ContextId,
        label: Option<&str>,
        switch: bool,
        message: String,
    ) -> KjResult {
        if switch {
            KjResult::Switch(new_id, message)
        } else {
            KjResult::Ok {
                message,
                content_type: ContentType::Plain,
                ephemeral: false,
                data: Some(serde_json::json!({
                    "context_id": new_id.to_hex(),
                    "label": label,
                })),
            }
        }
    }

    /// Admit an autonomous child turn after all fork-time blocks are written.
    /// Bare and staged forks stay idle. The request anchors at the final tail;
    /// admission failure is visible in the child's log. `kj wait` joins through
    /// kernel liveness and terminal turn events.
    fn request_child_turn(
        &self,
        new_id: ContextId,
        prompt: Option<&str>,
        staging: bool,
        caller: &KjCaller,
    ) {
        let Some(note) = prompt else { return };
        if staging {
            return;
        }
        if caller.cancel.is_cancelled() {
            tracing::warn!(
                context_id = %new_id,
                "kj fork --prompt: owner cancelled before the child turn was admitted"
            );
            return;
        }
        let Some(after) = self.block_store().last_block_id(new_id) else {
            tracing::warn!(
                context_id = %new_id,
                "kj fork --prompt: child has no blocks to anchor an autonomous turn"
            );
            return;
        };
        let admitted = self.kernel().request_turn(crate::runtime::turn_request::TurnRequest {
            score: None,
            context_id: new_id, after_block_id: after, content: note.into(),
            principal_id: caller.inv.principal_id, continuation_epoch: None,
        });
        if let Err(error) = admitted {
            tracing::warn!(context_id = %new_id, "fork turn was not admitted: {error}");
            let summary = format!("kj fork --prompt: the child was seeded but its turn was not admitted: {error}");
            // Same BlockKind::Error / insert_block_as idiom rc lifecycle uses
            // (see rc/mod.rs insert_rc_failure_block): a plain Error block
            // anchored at the tail, no structured ErrorPayload parent required.
            let after = self.block_store().last_block_id(new_id);
            if let Err(insert_err) = self.block_store().insert_block_as(
                new_id,
                None,
                after.as_ref(),
                kaijutsu_types::Role::System,
                kaijutsu_types::BlockKind::Error,
                summary,
                kaijutsu_types::Status::Error,
                kaijutsu_types::ContentType::Plain,
                Some(caller.inv.principal_id),
            ) {
                tracing::warn!(
                    context_id = %new_id,
                    "kj fork --prompt: failed to insert admission error block: {insert_err}"
                );
            }
        }
    }

    fn inject_fork_note(
        &self,
        target_id: ContextId,
        source_id: ContextId,
        note: &str,
        // A fork note is a drift block, so it carries the performer as its
        // sender (`docs/approval-identity.md`, "Three identities") — never
        // the requester that opened the connection, and never the store's
        // own identity.
        owner: PrincipalId,
    ) -> Result<(), String> {
        use kaijutsu_types::DriftKind;

        let after = self.block_store().last_block_id(target_id);
        self.block_store()
            .insert_drift_block_as(
                target_id,
                None,
                after.as_ref(),
                note,
                source_id,
                None,
                DriftKind::Push,
                Some(owner),
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Insert an ephemeral fork marker block at the end of the forked document.
    ///
    /// The marker summarizes the fork operation (source, kind, block count) and is
    /// excluded from LLM hydration so it doesn't waste model context.
    #[allow(clippy::too_many_arguments)] // a marker is summarized from many facets
    fn inject_fork_marker(
        &self,
        target_id: ContextId,
        source_id: ContextId,
        fork_kind: ForkKind,
        block_count: usize,
        source_label: Option<&str>,
        staging: bool,
        // A visible note appended to the marker — e.g. a dropped hydration
        // policy (3d). `None` for the plain marker.
        note: Option<&str>,
        // Same reasoning as `inject_fork_note`'s `owner`: the marker is a
        // drift block and carries the performer as its sender.
        owner: PrincipalId,
    ) -> Result<(), String> {
        use kaijutsu_types::DriftKind;

        let source_short = source_id.short();
        let source_display = source_label.unwrap_or(&source_short);
        let mut content = format!(
            "forked from '{}' ({}) — {} copy, {} blocks",
            source_display,
            source_short,
            fork_kind.as_str(),
            block_count,
        );
        if let Some(note) = note {
            content.push_str(" — ");
            content.push_str(note);
        }

        let after = self.block_store().last_block_id(target_id);
        let block_id = self
            .block_store()
            .insert_drift_block_as(
                target_id,
                None,
                after.as_ref(),
                &content,
                source_id,
                None,
                DriftKind::Fork,
                Some(owner),
            )
            .map_err(|e| e.to_string())?;

        self.block_store()
            .set_ephemeral(target_id, &block_id, true)
            .map_err(|e| e.to_string())?;

        // In staging mode, fork marker starts excluded (user opts in)
        if staging {
            self.block_store()
                .set_excluded(target_id, &block_id, true)
                .map_err(|e| e.to_string())?;
        }

        Ok(())
    }

}

// Verb class: kj/effect.rs
impl Classify for ForkArgs {
    fn effect(&self) -> Effect {
        // Every fork variant (full/filtered/compact) creates a new context,
        // copies or distills its document, and writes the kernel DB.
        Effect::Write
    }
}

#[cfg(test)]
mod tests {
    use crate::kj::test_helpers::*;
    use kaijutsu_types::{ForkKind, PrincipalId};

    fn s(v: &str) -> String {
        v.to_string()
    }

    #[tokio::test]
    async fn fork_basic() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("source"), None, principal);

        // Create a document for the source context
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, source);
        let result = d.dispatch(&[s("fork"), s("--name"), s("branch")], &c).await;
        assert!(result.is_ok(), "fork failed: {}", result.message());
        assert!(
            result.message().contains("branch"),
            "msg: {}",
            result.message()
        );

        // Verify new context exists in DB
        let db = d.kernel_db().lock();
        let contexts = db.list_active_contexts().unwrap();
        assert!(
            contexts
                .iter()
                .any(|r| r.label.as_deref() == Some("branch"))
        );
    }

    /// Insert a Text block into `ctx` and return its id — for exercising
    /// `--exclude` against a known block.
    fn insert_text(
        d: &crate::KjDispatcher,
        ctx: kaijutsu_types::ContextId,
        principal: PrincipalId,
        body: &str,
    ) -> kaijutsu_types::BlockId {
        d.block_store()
            .insert_block_as(
                ctx,
                None,
                None,
                kaijutsu_types::Role::User,
                kaijutsu_types::BlockKind::Text,
                body.to_string(),
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
                Some(principal),
            )
            .unwrap()
    }

    /// Full fork's power path: `--exclude <block>` drops that block from the
    /// child (the orchestrator-repair case — "fork X without the huge block that
    /// blew it up") while copying everything else. Today full fork copies
    /// everything; this wires the existing ForkBlockFilter onto it.
    #[tokio::test]
    async fn fork_exclude_drops_named_block_keeps_rest() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("source"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        insert_text(&d, source, principal, "keep1");
        let drop_id = insert_text(&d, source, principal, "DROPME");
        insert_text(&d, source, principal, "keep2");

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(
                &[s("fork"), s("--name"), s("repaired"), s("--exclude"), s(&drop_id.to_key())],
                &c,
            )
            .await;
        assert!(result.is_ok(), "fork --exclude failed: {}", result.message());

        let child = d
            .kernel_db()
            .lock()
            .find_context_by_label("repaired")
            .unwrap()
            .unwrap()
            .context_id;
        let contents: Vec<String> = d
            .block_store()
            .block_snapshots(child)
            .unwrap()
            .iter()
            .map(|b| b.content.clone())
            .collect();
        assert!(contents.iter().any(|c| c.contains("keep1")), "kept blocks: {contents:?}");
        assert!(contents.iter().any(|c| c.contains("keep2")), "kept blocks: {contents:?}");
        assert!(
            !contents.iter().any(|c| c.contains("DROPME")),
            "the excluded block must not be copied into the child: {contents:?}"
        );
    }

    /// Insert `snap` as written, under its own id's principal.
    fn insert_snapshot(
        d: &crate::KjDispatcher,
        ctx: kaijutsu_types::ContextId,
        snap: kaijutsu_types::BlockSnapshot,
    ) -> kaijutsu_types::BlockId {
        let principal = snap.id.principal_id;
        let after = d.block_store().last_block_id(ctx);
        d.block_store().insert_from_snapshot_as(ctx, snap, after.as_ref(), Some(principal)).unwrap()
    }

    /// A tool call and its result, the result sent to the model as `sent`.
    fn insert_tool_pair(
        d: &crate::KjDispatcher,
        ctx: kaijutsu_types::ContextId,
        model: PrincipalId,
        tool: &str,
        content: &str,
        sent: Option<&str>,
    ) -> (kaijutsu_types::BlockId, kaijutsu_types::BlockId) {
        insert_tool_pair_with(d, ctx, model, tool, content, sent, None)
    }

    /// [`insert_tool_pair`] with the shell envelope record a shell result keeps.
    fn insert_tool_pair_with(
        d: &crate::KjDispatcher,
        ctx: kaijutsu_types::ContextId,
        model: PrincipalId,
        tool: &str,
        content: &str,
        sent: Option<&str>,
        envelope: Option<String>,
    ) -> (kaijutsu_types::BlockId, kaijutsu_types::BlockId) {
        use kaijutsu_types::{BlockId, BlockSnapshot, Role, ToolKind};
        let seq = d.block_store().block_snapshots(ctx).unwrap().len() as u64;
        let use_id = format!("toolu_{seq}");
        let call = insert_snapshot(d, ctx, BlockSnapshot::tool_call(
            BlockId::new(ctx, model, seq), None, ToolKind::Shell, tool,
            serde_json::json!({"code": "cat big"}), Role::Model, Some(use_id.clone()),
        ));
        let mut result = BlockSnapshot::tool_result(
            BlockId::new(ctx, PrincipalId::system(), seq + 1), call, ToolKind::Shell,
            content, false, Some(0), Some(use_id),
        );
        result.model_content = sent.map(str::to_owned);
        result.shell_envelope = envelope;
        (call, insert_snapshot(d, ctx, result))
    }

    /// `kj fork --drop` keeps every turn's shape and drops the bulk: images
    /// and thinking leave, a big result keeps its small fields and names the
    /// rest, a small result stays whole, and the marker says what was dropped.
    #[tokio::test]
    async fn fork_drop_keeps_turns_and_drops_the_bulk() {
        use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, ContentType, Role};
        let d = test_dispatcher().await;
        let human = PrincipalId::new();
        let model = PrincipalId::new();
        let source = register_context(&d, Some("source"), None, human);
        d.block_store().create_document(source, crate::DocumentKind::Conversation, None).unwrap();

        insert_text(&d, source, human, "read the big file");
        let mut thinking = BlockSnapshot::text(BlockId::new(source, model, 100), None, Role::Model, "THOUGHTS");
        thinking.kind = BlockKind::Thinking;
        thinking.signature = Some("sig".to_string());
        insert_snapshot(&d, source, thinking);
        let stdout = "B".repeat(20_000);
        let mut envelope = kaijutsu_types::shell_envelope::ShellEnvelope::new(kaijutsu_types::shell_envelope::ShellStatus::Done);
        envelope.cwd = Some("/src".to_string());
        let (big_call, big_result) = insert_tool_pair_with(
            &d, source, model, "shell", &stdout, Some(&envelope.model_text(&stdout)),
            Some(serde_json::to_string(&envelope).unwrap()),
        );
        let (_, small_result) = insert_tool_pair(&d, source, model, "shell", "tiny", Some(r#"{"stdout":"tiny","exit_code":0}"#));
        let mut image = BlockSnapshot::text(BlockId::new(source, model, 200), None, Role::Asset, "cafebeef");
        image.content_type = ContentType::Media;
        insert_snapshot(&d, source, image);
        insert_text(&d, source, model, "the file is all Bs");

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(&[s("fork"), s("--name"), s("lean"), s("--drop"), s("images,tool_results,thinking")], &c)
            .await;
        assert!(result.is_ok(), "fork --drop failed: {}", result.message());

        let child = d.kernel_db().lock().find_context_by_label("lean").unwrap().unwrap().context_id;
        let blocks = d.block_store().block_snapshots(child).unwrap();
        let in_child = |id: BlockId| {
            blocks.iter().find(|b| b.id == BlockId::new(child, id.principal_id, id.seq)).cloned()
        };
        assert!(!blocks.iter().any(|b| b.kind == BlockKind::Thinking), "thinking is dropped");
        assert!(!blocks.iter().any(|b| b.content_type == ContentType::Media), "the image is dropped");
        assert!(in_child(big_call).is_some(), "the call stays");

        let slim = in_child(big_result).expect("the big result stays as a stub");
        assert_eq!(
            slim.model_content.as_deref(),
            Some(format!(
                "[dropped: 20000 bytes of output; read with: kj block read '{}']\n[cwd now /src]",
                big_result.to_key()
            ).as_str()),
            "the shell result keeps its fact lines"
        );
        assert!(!slim.content.contains("BBBB"), "the people-facing text is slim too");
        assert_eq!(
            in_child(small_result).unwrap().model_content.as_deref(),
            Some(r#"{"stdout":"tiny","exit_code":0}"#),
            "a small result stays whole"
        );

        // The child's conversation keeps each call paired with its result.
        let messages = crate::llm::hydrate_from_blocks(&blocks);
        let json = serde_json::to_string(&messages).unwrap();
        assert!(!json.contains("BBBB") && !json.contains("THOUGHTS"), "{json}");
        assert_eq!(json.matches("\"ToolUse\"").count(), 2, "{json}");
        assert_eq!(json.matches("\"ToolResult\"").count(), 2, "{json}");

        // The source keeps everything.
        let original = d.block_store().get_block_snapshot(source, &big_result).unwrap().unwrap();
        assert_eq!(original.content, stdout);

        // The child reads the original back with the command its stub names.
        let read = d
            .dispatch(&[s("block"), s("read"), s(&big_result.to_key()), s("--no-line-numbers")], &performer_caller(&d, child))
            .await;
        assert!(read.is_ok() && read.message().contains(&stdout), "the child reads the original: {}", read.message());

        let marker = blocks.iter().find(|b| b.kind == BlockKind::Drift).expect("a fork marker");
        assert!(
            marker.content.contains("dropped 1 tool result bodies")
                && marker.content.contains("1 images")
                && marker.content.contains("1 thinking blocks"),
            "the marker says what was dropped: {}",
            marker.content
        );
    }

    /// `--drop thinking` keeps the thinking of the last turn: a fork taken
    /// mid tool loop still sends the signed thinking that loop's next
    /// request needs. Earlier turns lose theirs.
    #[tokio::test]
    async fn fork_drop_thinking_keeps_the_last_turns_thinking() {
        use kaijutsu_types::{BlockId, BlockKind, BlockSnapshot, Role};
        let d = test_dispatcher().await;
        let human = PrincipalId::new();
        let model = PrincipalId::new();
        let source = register_context(&d, Some("source"), None, human);
        d.block_store().create_document(source, crate::DocumentKind::Conversation, None).unwrap();
        let thinking = |seq, text: &str| {
            let mut snap = BlockSnapshot::text(BlockId::new(source, model, seq), None, Role::Model, text);
            snap.kind = BlockKind::Thinking;
            snap.signature = Some("sig".to_string());
            snap
        };
        insert_text(&d, source, human, "first question");
        insert_snapshot(&d, source, thinking(100, "EARLY THOUGHT"));
        insert_text(&d, source, model, "first answer");
        insert_text(&d, source, human, "second question");
        insert_snapshot(&d, source, thinking(500, "LATE THOUGHT"));
        insert_tool_pair(&d, source, model, "shell", "ok", Some("ok"));

        let c = performer_caller(&d, source);
        let result = d.dispatch(&[s("fork"), s("--name"), s("lean"), s("--drop"), s("thinking")], &c).await;
        assert!(result.is_ok(), "{}", result.message());
        let child = d.kernel_db().lock().find_context_by_label("lean").unwrap().unwrap().context_id;
        let thoughts: Vec<String> = d
            .block_store()
            .block_snapshots(child)
            .unwrap()
            .into_iter()
            .filter(|b| b.kind == BlockKind::Thinking)
            .map(|b| b.content)
            .collect();
        assert_eq!(thoughts, vec!["LATE THOUGHT".to_string()]);
    }

    /// `--drop mcp:<server>` slims only the results of that server's tools,
    /// by the names the context's binding resolved for them.
    #[tokio::test]
    async fn fork_drop_mcp_server_slims_only_that_servers_results() {
        let d = test_dispatcher().await;
        let human = PrincipalId::new();
        let model = PrincipalId::new();
        let source = register_context(&d, Some("source"), None, human);
        d.block_store().create_document(source, crate::DocumentKind::Conversation, None).unwrap();
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(crate::mcp::Capability::AllInstances);
        binding.authorities.insert("fork".to_string());
        binding.name_map.insert(
            "screenshot".to_string(),
            (crate::mcp::external_instance_id("shots"), "screenshot".to_string()),
        );
        d.kernel_db().lock().upsert_context_binding(source, &binding).unwrap();

        let big = "C".repeat(5000);
        let (_, shot) = insert_tool_pair(&d, source, model, "screenshot", &big, None);
        let (_, shell) = insert_tool_pair(&d, source, model, "shell", &big, None);

        let c = performer_caller(&d, source);
        let result = d.dispatch(&[s("fork"), s("--name"), s("lean"), s("--drop"), s("mcp:shots")], &c).await;
        assert!(result.is_ok(), "fork --drop failed: {}", result.message());
        let child = d.kernel_db().lock().find_context_by_label("lean").unwrap().unwrap().context_id;
        let read = |id: kaijutsu_types::BlockId| {
            d.block_store()
                .get_block_snapshot(child, &kaijutsu_types::BlockId::new(child, id.principal_id, id.seq))
                .unwrap()
                .unwrap()
                .content
        };
        assert_eq!(
            read(shot),
            format!("[dropped: 5000 bytes; read with: kj block read '{}']", shot.to_key())
        );
        assert_eq!(read(shell), big, "another tool's result stays whole");

        let unknown = d.dispatch(&[s("fork"), s("--name"), s("lean2"), s("--drop"), s("mcp:nobody")], &c).await;
        assert!(
            !unknown.is_ok() && unknown.message().contains("mcp:nobody"),
            "an unknown server fails loudly: {}",
            unknown.message()
        );
        let typo = d.dispatch(&[s("fork"), s("--name"), s("lean3"), s("--drop"), s("imagez")], &c).await;
        assert!(!typo.is_ok() && typo.message().contains("imagez"), "{}", typo.message());
    }

    /// Fail-loud (consistent with `kj context hydrate --mark`): a `--exclude`
    /// block id that doesn't exist in the source is a typo, not a silent no-op
    /// (which would leave the offending block in the repaired child).
    #[tokio::test]
    async fn fork_exclude_rejects_block_not_in_source() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("source"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        insert_text(&d, source, principal, "real");
        let phantom = kaijutsu_types::BlockId::new(source, PrincipalId::new(), 9999).to_key();

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(&[s("fork"), s("--exclude"), s(&phantom)], &c)
            .await;
        assert!(!result.is_ok(), "a --exclude block not in the source must error");
        assert!(
            result.message().contains("not in") || result.message().contains("not found"),
            "msg: {}",
            result.message()
        );
    }

    // ── slice 3c: preset recall + range composition at fork ──────────────

    /// Seed the factory presets (full/window/spawn) — production does this at
    /// rpc init; the test dispatcher doesn't, so recall tests do it explicitly.
    fn seed_factory_presets(d: &crate::KjDispatcher) {
        let mut db = d.kernel_db().lock();
        crate::seed_presets::ensure_factory_presets(&mut db, PrincipalId::system()).unwrap();
    }

    /// Ordered conversation contents of a context (document order).
    fn ordered_contents(d: &crate::KjDispatcher, ctx: kaijutsu_types::ContextId) -> Vec<String> {
        d.block_store()
            .block_snapshots(ctx)
            .unwrap()
            .iter()
            .map(|b| b.content.clone())
            .collect()
    }

    fn child_id(d: &crate::KjDispatcher, label: &str) -> kaijutsu_types::ContextId {
        d.kernel_db()
            .lock()
            .find_context_by_label(label)
            .unwrap()
            .unwrap()
            .context_id
    }

    /// A source context with five distinct, position-tagged text blocks.
    async fn source_with_five(
        d: &crate::KjDispatcher,
        principal: PrincipalId,
    ) -> (kaijutsu_types::ContextId, Vec<String>) {
        let source = register_context(d, Some("source"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        for body in ["alpha", "bravo", "charlie", "delta", "echo"] {
            insert_text(d, source, principal, body);
        }
        let pc = ordered_contents(d, source);
        assert_eq!(pc.len(), 5, "source ordering: {pc:?}");
        (source, pc)
    }

    fn fork_kind_of(d: &crate::KjDispatcher, ctx: kaijutsu_types::ContextId) -> Option<ForkKind> {
        d.kernel_db().lock().get_context(ctx).unwrap().unwrap().fork_kind
    }

    /// Loads ride with the binding a fork copies (`docs/tools.md`): even a
    /// spawn child, which copies no blocks, carries the parent's loaded set,
    /// and an `--exclude` naming a load block drops that load.
    #[tokio::test]
    async fn a_fork_carries_the_loaded_set_unless_it_excludes_a_load() {
        use crate::mcp::loaded::{load_payload, loaded_set};
        let d = test_dispatcher().await;
        seed_factory_presets(&d);
        let principal = PrincipalId::new();
        let (source, _) = source_with_five(&d, principal).await;
        let load = |instance: &str, tool: &str| {
            let payload = load_payload(&crate::mcp::InstanceId::new(instance), vec![tool.to_string()]);
            d.block_store().insert_notification_block_as(source, None, &payload, "load", None).unwrap()
        };
        let shell = load("builtin.shell", "shell");
        load("builtin.file", "read");
        let loaded = |ctx| -> Vec<String> {
            loaded_set(&d.block_store().block_snapshots(ctx).unwrap()).iter()
                .map(|(i, t)| format!("{}:{t}", i.as_str())).collect()
        };
        let c = performer_caller(&d, source);

        let r = d.dispatch(&[s("fork"), s("--name"), s("born"), s("--preset"), s("spawn")], &c).await;
        assert!(r.is_ok(), "{}", r.message());
        assert_eq!(loaded(child_id(&d, "born")), ["builtin.file:read", "builtin.shell:shell"]);

        let r = d.dispatch(&[s("fork"), s("--name"), s("lean"), s("--exclude"), s(&shell.to_key())], &c).await;
        assert!(r.is_ok(), "{}", r.message());
        assert_eq!(loaded(child_id(&d, "lean")), ["builtin.file:read"]);
    }

    /// `--preset spawn` copies ~nothing: the player-birth shape. None of the
    /// parent's conversation blocks reach the child; the fork is `Filtered`.
    #[tokio::test]
    async fn fork_preset_spawn_copies_no_parent_blocks() {
        let d = test_dispatcher().await;
        seed_factory_presets(&d);
        let principal = PrincipalId::new();
        let (source, pc) = source_with_five(&d, principal).await;

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(&[s("fork"), s("--name"), s("born"), s("--preset"), s("spawn")], &c)
            .await;
        assert!(result.is_ok(), "spawn fork failed: {}", result.message());

        let child = child_id(&d, "born");
        let kid = ordered_contents(&d, child);
        for body in &pc {
            assert!(
                !kid.iter().any(|c| c.contains(body.as_str())),
                "spawn must copy no parent block; found {body:?} in {kid:?}"
            );
        }
        assert_eq!(fork_kind_of(&d, child), Some(ForkKind::Filtered));
    }

    /// `--preset full` is the all-pass base: every parent block survives, and
    /// the fork stays `Full` (the history-preserving plain copy).
    #[tokio::test]
    async fn fork_preset_full_copies_everything() {
        let d = test_dispatcher().await;
        seed_factory_presets(&d);
        let principal = PrincipalId::new();
        let (source, pc) = source_with_five(&d, principal).await;

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(&[s("fork"), s("--name"), s("whole"), s("--preset"), s("full")], &c)
            .await;
        assert!(result.is_ok(), "full fork failed: {}", result.message());

        let child = child_id(&d, "whole");
        let kid = ordered_contents(&d, child);
        for body in &pc {
            assert!(kid.iter().any(|c| c.contains(body.as_str())), "missing {body:?} in {kid:?}");
        }
        assert_eq!(fork_kind_of(&d, child), Some(ForkKind::Full));
    }

    /// `--include 0:2` narrows to the first two positions; the rest are dropped.
    #[tokio::test]
    async fn fork_include_range_keeps_only_that_window() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let (source, pc) = source_with_five(&d, principal).await;

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(&[s("fork"), s("--name"), s("head"), s("--include"), s("0:2")], &c)
            .await;
        assert!(result.is_ok(), "include fork failed: {}", result.message());

        let child = child_id(&d, "head");
        let kid = ordered_contents(&d, child);
        assert!(kid.iter().any(|c| c.contains(&pc[0])), "kept pos0 {:?}: {kid:?}", pc[0]);
        assert!(kid.iter().any(|c| c.contains(&pc[1])), "kept pos1 {:?}: {kid:?}", pc[1]);
        for body in &pc[2..] {
            assert!(!kid.iter().any(|c| c.contains(body.as_str())), "dropped {body:?}: {kid:?}");
        }
        assert_eq!(fork_kind_of(&d, child), Some(ForkKind::Filtered));
    }

    // ── cut hygiene: fork's selection shares plan_splice with mailbox ─────
    // `resolve_fork_selection` used to hand its raw positional keep-set
    // straight to `ForkBlockFilter.selection` (plain `contains_position`, no
    // adjacency logic). These three route through `llm::splice::plan_splice`
    // — the same engine `mailbox::rehydrate_windowed` runs its window
    // keep-set through — to snap every kept run outward to `Role::User`
    // turn-group boundaries before it is applied.

    /// Insert a role-tagged text block — `insert_text` above is always
    /// `Role::User`; the cut-hygiene tests need `Role::Model` continuations.
    fn insert_role_text(
        d: &crate::KjDispatcher,
        ctx: kaijutsu_types::ContextId,
        principal: PrincipalId,
        role: kaijutsu_types::Role,
        body: &str,
    ) -> kaijutsu_types::BlockId {
        d.block_store()
            .insert_block_as(
                ctx,
                None,
                None,
                role,
                kaijutsu_types::BlockKind::Text,
                body.to_string(),
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
                Some(principal),
            )
            .unwrap()
    }

    #[tokio::test]
    async fn fork_reports_failed_interrupted_writer_settlement() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("interrupted-source"), None, principal);
        d.block_store().create_document(source, crate::DocumentKind::Conversation, None).unwrap();
        let call = d.block_store().insert_tool_call(source, None, None, "shell", serde_json::json!({}), None).unwrap();
        d.block_store().arm_accept_fault(1);
        let result = d.dispatch(&[s("fork"), s("--name"), s("failed-child")], &performer_caller(&d, source)).await;
        assert!(!result.is_ok());
        assert!(result.message().contains("could not close interrupted work"), "{}", result.message());
        assert!(result.message().contains("injected acceptance refusal"), "{}", result.message());
        assert_eq!(d.block_store().get_block_snapshot(source, &call).unwrap().unwrap().status, kaijutsu_types::Status::Running);
    }

    /// A fork closes only copied open blocks; the parent's writer keeps ownership.
    #[tokio::test]
    async fn fork_closes_the_parents_open_blocks_in_the_child_only() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("mid-turn"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        use kaijutsu_types::{BlockKind, Role, Status};
        insert_role_text(&d, source, principal, Role::User, "u0");
        let call_id = d
            .block_store()
            .insert_tool_call(source, None, None, "shell", serde_json::json!({"command": "sleep 99"}), None)
            .unwrap();
        d.block_store().set_status(source, &call_id, Status::Waiting).unwrap();

        let c = performer_caller(&d, source);
        let result = d.dispatch(&[s("fork"), s("--name"), s("child")], &c).await;
        assert!(result.is_ok(), "fork failed: {}", result.message());

        let child = child_id(&d, "child");
        let kid_call = kaijutsu_types::BlockId::new(child, call_id.principal_id, call_id.seq);
        let snap = d.block_store().get_block_snapshot(child, &kid_call).unwrap().expect("the call was copied");
        assert_eq!(snap.status, Status::Error, "the copied open call is closed in the child");
        let blocks = d.block_store().block_snapshots(child).unwrap();
        let summary = blocks
            .iter()
            .find(|b| b.kind == BlockKind::Error && b.parent_id == Some(kid_call))
            .expect("one error block names what was closed");
        assert!(summary.content.contains("left open in the parent"), "{}", summary.content);
        let marker = blocks
            .iter()
            .find(|b| b.kind == BlockKind::Drift && b.content.starts_with("forked from"))
            .expect("the fork marker");
        assert!(
            marker.content.contains("1 block(s) left open in the parent were closed here"),
            "the marker carries the count: {}",
            marker.content
        );

        let parent_snap = d.block_store().get_block_snapshot(source, &call_id).unwrap().unwrap();
        assert_eq!(parent_snap.status, Status::Waiting, "the parent's own block is untouched");
    }

    #[tokio::test]
    async fn fork_include_ending_on_tool_call_keeps_the_matching_result() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("source"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        use kaijutsu_types::{BlockKind, Role};

        insert_role_text(&d, source, principal, Role::User, "u0");
        insert_role_text(&d, source, principal, Role::Model, "m0");
        let call_id = d
            .block_store()
            .insert_tool_call(source, None, None, "search", serde_json::json!({"q": "x"}), None)
            .unwrap();
        d.block_store()
            .insert_tool_result(source, &call_id, None, "result", false, None, None)
            .unwrap();
        insert_role_text(&d, source, principal, Role::Model, "m1");
        insert_role_text(&d, source, principal, Role::User, "u1");
        insert_role_text(&d, source, principal, Role::Model, "m2");

        let pc = ordered_contents(&d, source);
        assert_eq!(pc.len(), 7, "source ordering: {pc:?}");

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(&[s("fork"), s("--name"), s("paired"), s("--include"), s("0:3")], &c)
            .await;
        assert!(result.is_ok(), "fork --include 0:3 failed: {}", result.message());

        let child = child_id(&d, "paired");
        let kinds: Vec<BlockKind> = d
            .block_store()
            .block_snapshots(child)
            .unwrap()
            .iter()
            .map(|b| b.kind)
            .collect();
        assert!(kinds.contains(&BlockKind::ToolCall), "child kinds: {kinds:?}");
        assert!(
            kinds.contains(&BlockKind::ToolResult),
            "the ToolResult must ride along with its ToolCall, never torn apart: {kinds:?}"
        );

        // The end snapped forward past the tool_call/tool_result pair to the
        // next User turn (index 5), pulling in the answer (m1) too — but not
        // the following turn group (u1, m2). Membership checks, not an exact
        // vector, because the child also carries a trailing fork marker + rc
        // lifecycle blocks (`inject_fork_marker` / `rc::run`) that
        // aren't part of what this test is verifying.
        let kid = ordered_contents(&d, child);
        for body in ["u0", "m0", "result", "m1"] {
            assert!(kid.iter().any(|c| c == body), "missing {body:?}: {kid:?}");
        }
        assert!(!kid.iter().any(|c| c == "u1"), "kept blocks: {kid:?}");
        assert!(!kid.iter().any(|c| c == "m2"), "kept blocks: {kid:?}");
    }

    /// A `kj fork --include` range STARTING mid-turn-group snaps back to the
    /// `Role::User` turn start. Sequence: 0:u0(User) 1:m0(Model, continuation)
    /// 2:u1(User) 3:m1(Model, continuation). `--include 3:4` is a RAW
    /// keep-set of just {3} (m1) — a bare assistant continuation with no
    /// leading user turn. The start snaps back to the nearest turn boundary
    /// at or before it (index 2, u1), pulling the whole exchange in; it must
    /// NOT reach further back into u0/m0's unrelated turn group.
    #[tokio::test]
    async fn fork_include_starting_mid_turn_snaps_back_to_user() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("source"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        use kaijutsu_types::Role;

        insert_role_text(&d, source, principal, Role::User, "u0");
        insert_role_text(&d, source, principal, Role::Model, "m0");
        insert_role_text(&d, source, principal, Role::User, "u1");
        insert_role_text(&d, source, principal, Role::Model, "m1");
        assert_eq!(ordered_contents(&d, source).len(), 4);

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(&[s("fork"), s("--name"), s("midsnap"), s("--include"), s("3:4")], &c)
            .await;
        assert!(result.is_ok(), "fork --include 3:4 failed: {}", result.message());

        let child = child_id(&d, "midsnap");
        let kid = ordered_contents(&d, child);
        assert!(kid.iter().any(|c| c == "u1"), "snapped back to u1's turn: {kid:?}");
        assert!(kid.iter().any(|c| c == "m1"), "snapped back to u1's turn: {kid:?}");
        assert!(!kid.iter().any(|c| c == "u0"), "must not reach u0's unrelated turn: {kid:?}");
        assert!(!kid.iter().any(|c| c == "m0"), "must not reach u0's unrelated turn: {kid:?}");
    }

    /// Existing-behavior guard: a `--include` range already aligned to a
    /// turn boundary is unchanged by the splice — no accidental widening.
    /// Same fixture as the mid-turn-snap test above; `--include 2:4` already
    /// starts on `u1` (a `Role::User` boundary) and ends at the log's end, so
    /// `plan_splice` must be a no-op here and the result is identical to the
    /// mid-turn-snap case, confirming nothing extra got pulled in.
    #[tokio::test]
    async fn fork_include_already_aligned_is_not_widened() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("source"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        use kaijutsu_types::Role;

        insert_role_text(&d, source, principal, Role::User, "u0");
        insert_role_text(&d, source, principal, Role::Model, "m0");
        insert_role_text(&d, source, principal, Role::User, "u1");
        insert_role_text(&d, source, principal, Role::Model, "m1");
        assert_eq!(ordered_contents(&d, source).len(), 4);

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(&[s("fork"), s("--name"), s("aligned"), s("--include"), s("2:4")], &c)
            .await;
        assert!(result.is_ok(), "fork --include 2:4 failed: {}", result.message());

        let child = child_id(&d, "aligned");
        let kid = ordered_contents(&d, child);
        assert!(kid.iter().any(|c| c == "u1"), "already-aligned range: {kid:?}");
        assert!(kid.iter().any(|c| c == "m1"), "already-aligned range: {kid:?}");
        assert!(
            !kid.iter().any(|c| c == "u0"),
            "already-aligned range must not widen into u0's turn: {kid:?}"
        );
        assert!(
            !kid.iter().any(|c| c == "m0"),
            "already-aligned range must not widen into u0's turn: {kid:?}"
        );
    }

    /// `--exclude 1:4` carves a middle notch: positions 0 and 4 survive.
    #[tokio::test]
    async fn fork_exclude_range_carves_middle() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let (source, pc) = source_with_five(&d, principal).await;

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(&[s("fork"), s("--name"), s("notched"), s("--exclude"), s("1:4")], &c)
            .await;
        assert!(result.is_ok(), "exclude-range fork failed: {}", result.message());

        let child = child_id(&d, "notched");
        let kid = ordered_contents(&d, child);
        assert!(kid.iter().any(|c| c.contains(&pc[0])), "kept pos0: {kid:?}");
        assert!(kid.iter().any(|c| c.contains(&pc[4])), "kept pos4: {kid:?}");
        for body in &pc[1..4] {
            assert!(!kid.iter().any(|c| c.contains(body.as_str())), "dropped {body:?}: {kid:?}");
        }
        assert_eq!(fork_kind_of(&d, child), Some(ForkKind::Filtered));
    }

    /// The loud include invariant: `--include 0:3 --exclude 1:2` contradict on
    /// one line — no silent excludes-win, the fork refuses naming the positions.
    #[tokio::test]
    async fn fork_include_exclude_contradiction_is_loud() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let (source, _pc) = source_with_five(&d, principal).await;

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(
                &[s("fork"), s("--include"), s("0:3"), s("--exclude"), s("1:2")],
                &c,
            )
            .await;
        assert!(!result.is_ok(), "contradiction must error");
        assert!(
            result.message().contains("conflicts") && result.message().contains("1:2"),
            "should name the offending positions: {}",
            result.message()
        );
    }

    /// The include invariant covers block-key excludes too: an exact
    /// `--exclude <key>` landing inside an explicit `--include` range must
    /// refuse loud (no silent winner), even though block-key drops are a
    /// predicate applied during the copy, not a positional subtraction.
    #[tokio::test]
    async fn fork_include_with_blockkey_exclude_inside_is_loud() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let (source, _pc) = source_with_five(&d, principal).await;
        // The block at position 2 is inside --include 0:4; excluding it by key
        // must contradict the include.
        let key2 = d.block_store().block_snapshots(source).unwrap()[2].id.to_key();

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(
                &[s("fork"), s("--include"), s("0:4"), s("--exclude"), s(&key2)],
                &c,
            )
            .await;
        assert!(!result.is_ok(), "block-key exclude inside an include must error");
        assert!(
            result.message().contains("conflicts") && result.message().contains("position 2"),
            "should name the clobbered block/position: {}",
            result.message()
        );
    }

    /// A block-key exclude OUTSIDE the include range is fine (the repair case
    /// still composes with a narrowing include).
    #[tokio::test]
    async fn fork_include_with_blockkey_exclude_outside_is_ok() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let (source, pc) = source_with_five(&d, principal).await;
        let key4 = d.block_store().block_snapshots(source).unwrap()[4].id.to_key();

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(
                &[s("fork"), s("--name"), s("ok"), s("--include"), s("0:3"), s("--exclude"), s(&key4)],
                &c,
            )
            .await;
        assert!(result.is_ok(), "exclude outside the include must compose: {}", result.message());
        let kid = ordered_contents(&d, child_id(&d, "ok"));
        for body in &pc[0..3] {
            assert!(kid.iter().any(|c| c.contains(body.as_str())), "kept {body:?}: {kid:?}");
        }
    }

    /// `--preset window` reads the parent's hydration policy row; absent = a
    /// configuration mistake, loud per docs/fork-filters.md (not a degenerate
    /// full copy).
    #[tokio::test]
    async fn fork_preset_window_without_policy_errors() {
        let d = test_dispatcher().await;
        seed_factory_presets(&d);
        let principal = PrincipalId::new();
        let (source, _pc) = source_with_five(&d, principal).await;

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(&[s("fork"), s("--preset"), s("window")], &c)
            .await;
        assert!(!result.is_ok(), "window with no policy must error");
        assert!(
            result.message().contains("hydration policy"),
            "msg should explain the missing policy: {}",
            result.message()
        );
    }

    /// `--preset window` with a policy in place recalls the `[0,marker] ∪ tail`
    /// shape — the prefix and tail survive, the middle is notched out.
    #[tokio::test]
    async fn fork_preset_window_recalls_prefix_and_tail() {
        let d = test_dispatcher().await;
        seed_factory_presets(&d);
        let principal = PrincipalId::new();
        let (source, pc) = source_with_five(&d, principal).await;

        // Mark position 0 as the pinned prefix end, window=1 → keep [0,0] ∪ last1
        // = positions 0 and 4; 1..4 notched.
        let marker = d.block_store().block_snapshots(source).unwrap()[0].id;
        d.kernel_db().lock().set_hydration_policy(source, marker, 1).unwrap();

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(&[s("fork"), s("--name"), s("win"), s("--preset"), s("window")], &c)
            .await;
        assert!(result.is_ok(), "window fork failed: {}", result.message());

        let child = child_id(&d, "win");
        let kid = ordered_contents(&d, child);
        assert!(kid.iter().any(|c| c.contains(&pc[0])), "kept prefix pos0: {kid:?}");
        assert!(kid.iter().any(|c| c.contains(&pc[4])), "kept tail pos4: {kid:?}");
        for body in &pc[1..4] {
            assert!(!kid.iter().any(|c| c.contains(body.as_str())), "notched {body:?}: {kid:?}");
        }
        assert_eq!(fork_kind_of(&d, child), Some(ForkKind::Filtered));
    }

    // ── slice 3d: hydration policy travel (marker-survives rule) ─────────

    fn child_policy(
        d: &crate::KjDispatcher,
        ctx: kaijutsu_types::ContextId,
    ) -> Option<(kaijutsu_types::BlockId, u32)> {
        d.kernel_db().lock().get_hydration_policy(ctx).unwrap()
    }

    /// A full fork carries the parent's hydration policy: the marker remaps by
    /// `(principal, seq)` onto the child context (resolves the "fork drops the
    /// policy" backlog entry by construction).
    #[tokio::test]
    async fn fork_full_carries_hydration_policy() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let (source, _pc) = source_with_five(&d, principal).await;
        let marker = d.block_store().block_snapshots(source).unwrap()[2].id;
        d.kernel_db().lock().set_hydration_policy(source, marker, 3).unwrap();

        let c = performer_caller(&d, source);
        let result = d.dispatch(&[s("fork"), s("--name"), s("kid")], &c).await;
        assert!(result.is_ok(), "fork failed: {}", result.message());

        let child = child_id(&d, "kid");
        let (cm, w) = child_policy(&d, child).expect("policy carried");
        assert_eq!(w, 3);
        // Marker remapped: same (principal, seq), child's context part.
        assert_eq!(cm.principal_id, marker.principal_id);
        assert_eq!(cm.seq, marker.seq);
        assert_eq!(cm.context_id, child);
        // And the carried marker actually points at a surviving child block.
        assert!(
            d.block_store().get_block_snapshot(child, &cm).unwrap().is_some(),
            "carried marker must resolve in the child"
        );
    }

    /// The backstop half of the hydration invariant (docs/chameleon.md): a full
    /// fork of a beat-attached parent that had NO policy must not hand the child
    /// an unbounded-hydration musician. The child inherits the attachment (copied
    /// by `insert_forked_context`) but has nothing to carry (parent had no
    /// policy), so the guard sets the default window keyed on the child's own
    /// tail — same posture as musician-create, applied retroactively at fork.
    #[tokio::test]
    async fn full_fork_of_beat_attached_parent_without_policy_gets_default_window() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let (source, _pc) = source_with_five(&d, principal).await;

        // Attach the parent to a track — this makes it a musician — WITHOUT ever
        // setting a hydration policy (the exact gap the crash-loop exploited).
        {
            let db = d.kernel_db().lock();
            db.upsert_track(&crate::kernel_db::PersistedTrack {
                track_id: "bass".to_string(),
                period_ms: 250,
                beats_per_phrase: 16,
                playhead_tick: None,
                playing: false,
                score_context_id: None,
                clock_kind: "system".to_string(),
            })
            .unwrap();
            db.upsert_attachment(&crate::kernel_db::PersistedAttachment {
                track_id: "bass".to_string(),
                context_id: source,
                wakeup_every: 1,
                rotate_every_phrases: None,
                ooda_armed: false,
            })
            .unwrap();
            assert!(
                db.get_hydration_policy(source).unwrap().is_none(),
                "precondition: parent has no policy"
            );
        }

        let c = performer_caller(&d, source);
        let result = d.dispatch(&[s("fork"), s("--name"), s("kid")], &c).await;
        assert!(result.is_ok(), "fork failed: {}", result.message());

        let child = child_id(&d, "kid");
        // NB: the marker must anchor at the last COPIED content block ("echo"),
        // not `last_block_id(child)` as observed after the fork completes — a
        // later step (`inject_fork_marker`) appends an ephemeral, hydration-
        // excluded fork-summary block, so a post-hoc `last_block_id` would pick
        // that up instead. The implementation deliberately reads the tail right
        // after the document copy (before the marker note lands) for exactly
        // this reason. Compute the same expected id via the documented (principal,
        // seq)-preserving remap (see the 3d comment above `child_marker`).
        let source_last = d.block_store().block_snapshots(source).unwrap()[4].id;
        let expected_marker =
            kaijutsu_types::BlockId::new(child, source_last.principal_id, source_last.seq);
        let (marker, window) = child_policy(&d, child)
            .expect("beat-attached child without a carried policy must get the backstop default");
        assert_eq!(
            window,
            crate::kernel_db::DEFAULT_HYDRATION_WINDOW,
            "backstop uses the shared default window"
        );
        assert_eq!(
            marker, expected_marker,
            "backstop anchors the marker at the child's last copied content block"
        );
        assert!(
            d.block_store()
                .get_block_snapshot(child, &marker)
                .unwrap()
                .is_some(),
            "the backstop marker must resolve to a real block in the child"
        );
    }

    /// The negative case for the same backstop: a plain (non-beat) full fork of
    /// an unattached parent must NOT gain a policy — "take it all" stays the
    /// default shape for ordinary forks. The guard keys on attachment presence.
    #[tokio::test]
    async fn fork_of_unattached_parent_without_policy_gets_no_window() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let (source, _pc) = source_with_five(&d, principal).await;
        assert!(
            d.kernel_db()
                .lock()
                .list_attachments_for_context(source)
                .unwrap()
                .is_empty(),
            "precondition: parent has no track attachment"
        );

        let c = performer_caller(&d, source);
        let result = d.dispatch(&[s("fork"), s("--name"), s("plain-kid")], &c).await;
        assert!(result.is_ok(), "fork failed: {}", result.message());

        let child = child_id(&d, "plain-kid");
        assert!(
            child_policy(&d, child).is_none(),
            "a non-beat fork must not gain a hydration window"
        );
    }

    /// A `spawn` fork copies nothing, so the marker can't survive: the policy is
    /// dropped (the child rc re-marks) and the fork marker says so visibly.
    #[tokio::test]
    async fn fork_spawn_drops_policy_with_visible_note() {
        let d = test_dispatcher().await;
        seed_factory_presets(&d);
        let principal = PrincipalId::new();
        let (source, _pc) = source_with_five(&d, principal).await;
        let marker = d.block_store().block_snapshots(source).unwrap()[0].id;
        d.kernel_db().lock().set_hydration_policy(source, marker, 2).unwrap();

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(&[s("fork"), s("--name"), s("born"), s("--preset"), s("spawn")], &c)
            .await;
        assert!(result.is_ok(), "spawn fork failed: {}", result.message());

        let child = child_id(&d, "born");
        assert!(child_policy(&d, child).is_none(), "spawn must not carry the policy");
        let kid = ordered_contents(&d, child);
        assert!(
            kid.iter().any(|c| c.contains("hydration policy not carried")),
            "the drop must be visible in the fork marker: {kid:?}"
        );
    }

    /// A `window` fork keeps the marker (the prefix end) by construction, so the
    /// policy travels — no drop note.
    #[tokio::test]
    async fn fork_window_preset_carries_policy() {
        let d = test_dispatcher().await;
        seed_factory_presets(&d);
        let principal = PrincipalId::new();
        let (source, _pc) = source_with_five(&d, principal).await;
        let marker = d.block_store().block_snapshots(source).unwrap()[1].id;
        d.kernel_db().lock().set_hydration_policy(source, marker, 2).unwrap();

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(&[s("fork"), s("--name"), s("win"), s("--preset"), s("window")], &c)
            .await;
        assert!(result.is_ok(), "window fork failed: {}", result.message());

        let child = child_id(&d, "win");
        let (cm, w) = child_policy(&d, child).expect("window carries the policy");
        assert_eq!((cm.principal_id, cm.seq, w), (marker.principal_id, marker.seq, 2));
        let kid = ordered_contents(&d, child);
        assert!(
            !kid.iter().any(|c| c.contains("not carried")),
            "no drop note when the marker survives: {kid:?}"
        );
    }

    /// An ad-hoc range that excludes the marked block drops the policy (visible
    /// note) — the "iff the marker survived" case.
    #[tokio::test]
    async fn fork_adhoc_range_dropping_marker_drops_policy() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let (source, _pc) = source_with_five(&d, principal).await;
        // Mark position 0, then keep only the tail (2:end) — the marker is
        // outside the selection, so the policy must not travel.
        let marker = d.block_store().block_snapshots(source).unwrap()[0].id;
        d.kernel_db().lock().set_hydration_policy(source, marker, 2).unwrap();

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(&[s("fork"), s("--name"), s("tailonly"), s("--include"), s("2:end")], &c)
            .await;
        assert!(result.is_ok(), "ad-hoc fork failed: {}", result.message());

        let child = child_id(&d, "tailonly");
        assert!(child_policy(&d, child).is_none(), "dropped-marker fork must not carry policy");
        let kid = ordered_contents(&d, child);
        assert!(
            kid.iter().any(|c| c.contains("hydration policy not carried")),
            "drop must be visible: {kid:?}"
        );
    }

    /// A fork that drops history names what the child's first request costs
    /// against the parent's cache; a full copy costs nothing and says so by
    /// saying nothing.
    #[tokio::test]
    async fn a_filtered_fork_names_its_cost() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let (source, _pc) = source_with_five(&d, principal).await;
        let c = performer_caller(&d, source);
        let full = d.dispatch(&[s("fork"), s("--name"), s("whole")], &c).await;
        assert!(full.is_ok(), "{}", full.message());
        assert!(!full.message().contains("tokens"), "{}", full.message());

        let filtered = d.dispatch(&[s("fork"), s("--name"), s("trimmed"), s("--exclude"), s("1:2")], &c).await;
        assert!(filtered.is_ok(), "{}", filtered.message());
        assert!(filtered.message().contains("tokens"), "{}", filtered.message());
    }

    #[tokio::test]
    async fn fork_no_name() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("src"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, source);
        let result = d.dispatch(&[s("fork")], &c).await;
        assert!(result.is_ok(), "fork failed: {}", result.message());
        assert!(result.message().contains("forked to"));
    }

    #[tokio::test]
    async fn fork_with_prompt() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("src"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(
                &[
                    s("fork"),
                    s("--name"),
                    s("noted"),
                    s("--prompt"),
                    s("explore auth bug"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "fork failed: {}", result.message());
    }

    /// The requester/performer split (`docs/approval-identity.md`, "Three
    /// identities"): `kj fork`'s note and marker are drift blocks, so they
    /// carry the performer as their sender, never the requester. The new
    /// context row's `created_by` is the opposite — it names the requester
    /// who created the context.
    /// The forking context, not the forking actor, is what the child
    /// answers to (`fork_makes_the_forking_context_the_supervisor`); the row
    /// still names the requester as its creator.
    #[tokio::test]
    async fn fork_child_names_the_requester_as_its_creator() {
        let d = test_dispatcher().await;
        let requester = PrincipalId::new();
        let source = register_context(&d, Some("dir-fork-src"), None, requester);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        let performer = PrincipalId::new();
        let c = performer_caller_as(&d, source, performer).with_actor(performer, None);

        let result = d
            .dispatch(&[s("fork"), s("--name"), s("dir-fork-child")], &c)
            .await;
        assert!(result.is_ok(), "fork failed: {}", result.message());

        let child = child_id(&d, "dir-fork-child");
        let row = d.kernel_db().lock().get_context(child).unwrap().unwrap();
        assert_ne!(c.inv.principal_id, performer);
        assert_eq!(row.created_by, c.inv.principal_id, "created_by names the requester, not the performer");
    }

    /// A fork continues its source's performance: it copies the source's
    /// context character and answers to the source.
    #[tokio::test]
    async fn fork_copies_the_source_context_character_and_answers_to_it() {
        let d = test_dispatcher().await;
        let requester = PrincipalId::new();
        let top = register_context(&d, Some("senpai-fork-top"), None, requester);
        let source = register_context(&d, Some("senpai-fork-src"), Some(top), requester);
        {
            let db = d.kernel_db().lock();
            db.assign_stand_in_character(top, PrincipalId::new()).unwrap();
            db.assign_stand_in_character(source, PrincipalId::new()).unwrap();
            db.set_context_supervisor(source, Some(top)).unwrap();
        }
        d.block_store().create_document(source, crate::DocumentKind::Conversation, None).unwrap();
        let c = performer_caller(&d, source);

        let result = d.dispatch(&[s("fork"), s("--name"), s("senpai-fork-child")], &c).await;
        assert!(result.is_ok(), "fork failed: {}", result.message());
        let child = child_id(&d, "senpai-fork-child");
        let db = d.kernel_db().lock();
        assert_eq!(db.get_context(child).unwrap().unwrap().forked_from, Some(source));
        assert_eq!(
            db.context_character(child).unwrap().unwrap().principal_id,
            db.context_character(source).unwrap().unwrap().principal_id,
            "the fork is performed by its source's character"
        );
        assert_eq!(db.supervisor_of(child).unwrap(), Some(source), "and answers to the context it forked from");
        assert_eq!(db.supervisor_of(source).unwrap(), Some(top), "the source keeps its own senpai");
    }

    /// A root character's console is not forked: the fork would be a second
    /// context the root performs. The refusal points to rotate, and nothing is
    /// written.
    #[tokio::test]
    async fn a_root_console_is_not_forked() {
        let d = test_dispatcher().await;
        let root = register_root_context(&d);
        d.block_store().create_document(root, crate::DocumentKind::Conversation, None).unwrap();
        let before = d.kernel_db().lock().list_all_contexts().unwrap().len();
        for argv in [vec![s("fork"), s("--name"), s("root-fork")], vec![s("fork"), s("--compact"), s("--name"), s("root-compact")]] {
            let result = d.dispatch(&argv, &performer_caller(&d, root)).await;
            assert!(!result.is_ok(), "{argv:?} forked a root console");
            assert!(result.message().contains("root console") && result.message().contains("kj context rotate"), "{}", result.message());
        }
        assert_eq!(d.kernel_db().lock().list_all_contexts().unwrap().len(), before, "nothing was written");
    }

    #[tokio::test]
    async fn compact_fork_copies_the_source_context_character() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("senpai-compact-src"), None, principal);
        {
            let db = d.kernel_db().lock();
            let performer = PrincipalId::new();
            db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: performer, name: "compactor".into(), created_at: 0, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
            db.seed_test_slots(performer, "mock", "mock-model", &["model", "distill"]).unwrap();
            db.assign_stand_in_character(source, performer).unwrap();
        }
        d.block_store().create_document(source, crate::DocumentKind::Conversation, None).unwrap();
        setup_compact_source(&d, source, principal).await;
        let result = d.dispatch(&[s("fork"), s("--compact"), s("--name"), s("senpai-compact-child")], &performer_caller(&d, source)).await;
        assert!(result.is_ok(), "{}", result.message());
        let child = child_id(&d, "senpai-compact-child");
        let db = d.kernel_db().lock();
        let (child_row, source_row) = (db.context_character(child).unwrap().unwrap(), db.context_character(source).unwrap().unwrap());
        assert_eq!(child_row.principal_id, source_row.principal_id);
        assert_eq!(child_row.supervisor_ctx, Some(source));
    }

    #[tokio::test]
    async fn fork_note_and_marker_carry_the_performer_not_the_requester() {
        let d = test_dispatcher().await;
        let requester = PrincipalId::new();
        let source = register_context(&d, Some("perf-fork-src"), None, requester);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();

        let performer = PrincipalId::new();
        let c = performer_caller_as(&d, source, performer).with_actor(performer, None);
        assert_ne!(
            c.inv.principal_id, c.inv.actor_id,
            "fixture needs a performer distinct from the requester"
        );

        let result = d
            .dispatch(
                &[
                    s("fork"),
                    s("--name"),
                    s("perf-fork-child"),
                    s("--prompt"),
                    s("explore the bug"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "fork failed: {}", result.message());

        let child = child_id(&d, "perf-fork-child");
        let created_by = d.kernel_db().lock().get_context(child).unwrap().unwrap().created_by;
        assert_eq!(
            created_by, c.inv.principal_id,
            "created_by names the requester who created the context"
        );

        let blocks = d.block_store().block_snapshots(child).expect("snapshots");
        let drift_blocks: Vec<_> = blocks
            .iter()
            .filter(|b| b.kind == kaijutsu_types::BlockKind::Drift)
            .collect();
        assert!(
            drift_blocks.len() >= 2,
            "expected both the fork note and the fork marker, saw {}",
            drift_blocks.len()
        );
        for b in &drift_blocks {
            assert_eq!(
                b.author(),
                performer,
                "fork note/marker must carry the performer, not the requester: {:?}",
                b.content
            );
        }
    }

    #[tokio::test]
    async fn fork_help() {
        let d = test_dispatcher().await;
        let c = test_caller();
        let result = d.dispatch(&[s("fork"), s("--help")], &c).await;
        assert!(result.is_ok());
        assert!(
            result.message().contains("Usage") && result.message().contains("--prompt"),
            "clap help should list usage + flags: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn fork_compact_empty_source_errors() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("empty-src"), None, principal);

        // Create empty document
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(
                &[s("fork"), s("--compact"), s("--name"), s("compacted")],
                &c,
            )
            .await;
        assert!(
            !result.is_ok(),
            "should fail on empty source: {}",
            result.message()
        );
        assert!(
            result.message().contains("no blocks"),
            "msg: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn fork_inherits_config() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().mount("/home/user/project", crate::vfs::MemoryBackend::new()).await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("src"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();

        // Set shell config and env on source
        {
            let db = d.kernel_db().lock();
            db.upsert_context_shell(&crate::kernel_db::ContextShellRow {
                context_id: source,
                cwd: Some("/home/user/project".into()),
                updated_at: kaijutsu_types::now_millis() as i64,
            })
            .unwrap();
            db.set_context_env(source, "RUST_LOG", "debug").unwrap();
            db.set_context_env(source, "EDITOR", "vim").unwrap();
            db.add_context_egress(source, "crates.io").unwrap();
            db.add_context_egress(source, "127.0.0.1").unwrap();
        }

        let c = performer_caller(&d, source);
        let result = d.dispatch(&[s("fork"), s("--name"), s("child")], &c).await;
        assert!(result.is_ok(), "fork failed: {}", result.message());

        // Find the new context and verify config was copied
        let db = d.kernel_db().lock();
        let child = db
            .find_context_by_label("child")
            .unwrap()
            .unwrap();
        let shell = db.get_context_shell(child.context_id).unwrap().unwrap();
        assert_eq!(shell.cwd, Some("/home/user/project".into()));
        let env = db.get_context_env(child.context_id).unwrap();
        assert_eq!(env.len(), 2);
        // The fork copies the parent's egress rows too (docs/egress.md,
        // "Who changes the list") — a child starts with what its parent
        // had and no more.
        let egress = db.list_context_egress(child.context_id).unwrap();
        assert_eq!(egress, vec!["127.0.0.1".to_string(), "crates.io".to_string()]);
    }

    #[tokio::test]
    async fn fork_pwd_override() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().mount("/scratch", crate::vfs::MemoryBackend::new()).await;
        {
            use crate::vfs::VfsOps;
            d.kernel().vfs().mkdir(std::path::Path::new("/scratch/myproject"), 0o755).await.unwrap();
        }
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("src"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();

        // Set cwd on source
        {
            let db = d.kernel_db().lock();
            db.upsert_context_shell(&crate::kernel_db::ContextShellRow {
                context_id: source,
                cwd: Some("/home/user/project".into()),
                updated_at: kaijutsu_types::now_millis() as i64,
            })
            .unwrap();
        }

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(
                &[
                    s("fork"),
                    s("--name"),
                    s("research"),
                    s("--pwd"),
                    s("/scratch/myproject"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "fork failed: {}", result.message());

        let db = d.kernel_db().lock();
        let child = db
            .find_context_by_label("research")
            .unwrap()
            .unwrap();
        let shell = db.get_context_shell(child.context_id).unwrap().unwrap();
        assert_eq!(shell.cwd, Some("/scratch/myproject".into()));
    }

    /// `--pwd` must name a directory `cd` enters; a refused one forks
    /// nothing, in both the full and the compact variant.
    #[tokio::test]
    async fn fork_pwd_refuses_a_missing_directory_before_forking() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        let source = register_context(&d, Some("src"), None, PrincipalId::new());
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        let c = performer_caller(&d, source);
        let before = d.kernel_db().lock().list_active_contexts().unwrap().len();
        for argv in [
            vec![s("fork"), s("--name"), s("lost"), s("--pwd"), s("/no/such/dir")],
            vec![s("fork"), s("--compact"), s("--name"), s("lost"), s("--pwd"), s("/no/such/dir")],
        ] {
            let result = d.dispatch(&argv, &c).await;
            assert!(!result.is_ok(), "{argv:?} must refuse: {}", result.message());
            assert!(result.message().contains("--pwd '/no/such/dir' is not a directory"), "msg: {}", result.message());
        }
        assert_eq!(d.kernel_db().lock().list_active_contexts().unwrap().len(), before, "nothing is forked");
    }

    /// A child at `/`, named by `--pwd` or inherited, is forked, and the
    /// output says so. `--pwd DIR` draws no warning.
    #[tokio::test]
    async fn a_root_cwd_forks_with_a_warning() {
        use crate::vfs::VfsOps;
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().mount("/scratch", crate::vfs::MemoryBackend::new()).await;
        d.kernel().vfs().mkdir(std::path::Path::new("/scratch/work"), 0o755).await.unwrap();
        let source = register_context(&d, Some("src"), None, PrincipalId::new());
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        let c = performer_caller(&d, source);
        let mut source_cwd_is_root = false;
        for (label, pwd, warned) in [
            ("named", Some("/"), true),
            ("worked", Some("/scratch/work"), false),
            ("inherited", None, true),
        ] {
            if pwd.is_none() && !source_cwd_is_root {
                d.kernel_db().lock().upsert_context_shell(&crate::kernel_db::ContextShellRow {
                    context_id: source, cwd: Some("/".into()), updated_at: 0,
                }).unwrap();
                source_cwd_is_root = true;
            }
            let mut argv = vec![s("fork"), s("--name"), s(label)];
            if let Some(pwd) = pwd {
                argv.extend([s("--pwd"), s(pwd)]);
            }
            let result = d.dispatch(&argv, &c).await;
            assert!(result.is_ok(), "{label}: {}", result.message());
            let child = d.kernel_db().lock().find_context_by_label(label).unwrap().unwrap().context_id;
            let warning = format!(
                "\nwarning: context {short} has cwd /, which is almost always a mistake; \
                 set its work tree with `kj context set '{short}' --cwd DIR`", short = child.short());
            assert_eq!(result.message().contains(&warning), warned, "{label}: {}", result.message());
        }
    }

    /// A source cwd that `cd` no longer enters refuses the fork before any
    /// write and names `--pwd DIR`, in both variants; `--pwd` repairs it.
    /// Otherwise the child would start in a missing directory and its fork
    /// rc would not run.
    #[tokio::test]
    async fn fork_refuses_an_inherited_cwd_that_is_gone() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().mount("/scratch", crate::vfs::MemoryBackend::new()).await;
        {
            use crate::vfs::VfsOps;
            d.kernel().vfs().mkdir(std::path::Path::new("/scratch/work"), 0o755).await.unwrap();
        }
        let source = register_context(&d, Some("src"), None, PrincipalId::new());
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.kernel_db().lock().upsert_context_shell(&crate::kernel_db::ContextShellRow {
            context_id: source, cwd: Some("/scratch/gone".into()), updated_at: 0,
        }).unwrap();
        let c = performer_caller(&d, source);
        let before = d.kernel_db().lock().list_active_contexts().unwrap().len();
        for argv in [
            vec![s("fork"), s("--name"), s("lost")],
            vec![s("fork"), s("--compact"), s("--name"), s("lost")],
        ] {
            let result = d.dispatch(&argv, &c).await;
            assert!(!result.is_ok(), "{argv:?} must refuse: {}", result.message());
            assert!(result.message().contains("'/scratch/gone' is not a directory")
                && result.message().contains("--pwd DIR"), "msg: {}", result.message());
        }
        assert_eq!(d.kernel_db().lock().list_active_contexts().unwrap().len(), before, "nothing is forked");

        let result = d.dispatch(&[s("fork"), s("--name"), s("found"), s("--pwd"), s("/scratch/work")], &c).await;
        assert!(result.is_ok(), "--pwd names a directory that exists: {}", result.message());
        let db = d.kernel_db().lock();
        let child = db.find_context_by_label("found").unwrap().unwrap();
        assert_eq!(db.get_context_shell(child.context_id).unwrap().unwrap().cwd.as_deref(), Some("/scratch/work"));
    }

    /// `--pwd` lands in the same transaction as the child's row: a failed
    /// cwd write leaves no child behind.
    #[tokio::test]
    async fn fork_pwd_write_failure_leaves_no_child() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().mount("/scratch", crate::vfs::MemoryBackend::new()).await;
        let source = register_context(&d, Some("src"), None, PrincipalId::new());
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.kernel_db().lock().conn_for_ledger().execute_batch(
            "CREATE TRIGGER fail_child_cwd BEFORE INSERT ON context_shell
             BEGIN SELECT RAISE(ABORT, 'cwd write failed'); END;"
        ).unwrap();
        let c = caller_with_context(source);
        let result = d.dispatch(&[s("fork"), s("--name"), s("orphan"), s("--pwd"), s("/scratch")], &c).await;
        assert!(!result.is_ok(), "the failed cwd write must fail the fork: {}", result.message());
        assert!(d.kernel_db().lock().find_context_by_label("orphan").unwrap().is_none(), "no child is left behind");
    }

    #[tokio::test]
    async fn fork_default_stays_on_parent() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("parent"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, source);
        let result = d.dispatch(&[s("fork"), s("--name"), s("child")], &c).await;
        match &result {
            super::super::KjResult::Ok { data, message, .. } => {
                assert!(message.contains("child"), "msg: {message}");
                let ctx = data
                    .as_ref()
                    .and_then(|d| d.get("context_id"))
                    .and_then(|v| v.as_str())
                    .expect("fork should surface child context_id in data");
                assert_ne!(ctx, source.to_hex(), "child must be a new context");
            }
            other => panic!("expected Ok (stay on parent), got: {}", other.message()),
        }
    }

    /// `--switch` opts back into the old behaviour: move the caller to the child.
    #[tokio::test]
    async fn fork_switch_flag_moves_to_child() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("parent"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(&[s("fork"), s("--name"), s("child"), s("--switch")], &c)
            .await;
        match &result {
            super::super::KjResult::Switch(id, msg) => {
                assert_ne!(*id, source, "should switch to new context");
                assert!(msg.contains("child"), "msg: {msg}");
            }
            other => panic!("expected Switch with --switch, got: {}", other.message()),
        }
    }

    #[tokio::test]
    async fn fork_with_prompt_requests_turn() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("parent"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        let c = performer_caller(&d, source);
        let mut sub = d.kernel().turn_flows().subscribe("turn.requested");

        let result = d
            .dispatch(
                &[
                    s("fork"),
                    s("--name"),
                    s("child"),
                    s("--prompt"),
                    s("go explore"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "fork failed: {}", result.message());

        let msg = sub
            .try_recv()
            .expect("fork --prompt should publish a turn request");
        match msg.payload {
            crate::flows::TurnFlow::Requested {
                context_id,
                principal_id,
                content,
                ..
            } => {
                assert_ne!(context_id, source, "the turn targets the child, not parent");
                assert_eq!(principal_id, c.inv.principal_id);
                assert_eq!(content, "go explore");
            }
            other => panic!("expected Requested, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn cancelled_fork_retains_child_without_admitting_prompt_turn() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("cancelled-parent"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        let c = performer_caller(&d, source);
        c.cancel.cancel();
        let mut sub = d.kernel().turn_flows().subscribe("turn.requested");

        let result = d
            .dispatch(
                &[
                    s("fork"),
                    s("--name"),
                    s("cancelled-child"),
                    s("--prompt"),
                    s("must not start"),
                ],
                &c,
            )
            .await;

        assert!(!result.is_ok(), "cancelled fork must report partial completion");
        assert!(result.message().contains("was committed"), "{}", result.message());
        assert!(result.message().contains("no child turn was admitted"), "{}", result.message());
        assert!(
            d.kernel_db().lock().find_context_by_label("cancelled-child").unwrap().is_some(),
            "the forked child remains committed"
        );
        assert!(sub.try_recv().is_none(), "cancellation must stop the later prompt turn");
    }

    #[tokio::test]
    async fn rc_admission_fault_retains_child_without_admitting_prompt_turn() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("rc-fault-parent"), None, principal);
        d.block_store().create_document(source, crate::DocumentKind::Conversation, None).unwrap();
        let c = performer_caller(&d, source);
        let mut sub = d.kernel().turn_flows().subscribe("turn.requested");
        d.kernel_db().lock().conn_for_test_mut().authorizer(Some(|auth: AuthContext<'_>| match auth.action {
            AuthAction::Insert { table_name: "rc_runs" } => Authorization::Deny,
            _ => Authorization::Allow,
        })).unwrap();

        let result = d.dispatch(
            &[s("fork"), s("--name"), s("rc-fault-child"), s("--prompt"), s("must not start")], &c,
        ).await;
        d.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();

        assert!(!result.is_ok(), "rc admission fault must report partial fork");
        assert!(result.message().contains("was committed"), "{}", result.message());
        assert!(result.message().contains("no child turn was admitted"), "{}", result.message());
        assert!(d.kernel_db().lock().find_context_by_label("rc-fault-child").unwrap().is_some());
        assert!(sub.try_recv().is_none(), "lifecycle fault must stop later prompt admission");
    }

    #[tokio::test]
    async fn fork_without_prompt_requests_no_turn() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("parent"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        let c = performer_caller(&d, source);
        let mut sub = d.kernel().turn_flows().subscribe("turn.requested");

        let result = d.dispatch(&[s("fork"), s("--name"), s("child")], &c).await;
        assert!(result.is_ok(), "fork failed: {}", result.message());
        assert!(
            sub.try_recv().is_none(),
            "a bare fork is an inert snapshot — it must not request a turn"
        );
    }

    #[tokio::test]
    async fn fork_staged_with_prompt_requests_no_turn() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("parent"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        let c = performer_caller(&d, source);
        let mut sub = d.kernel().turn_flows().subscribe("turn.requested");

        let result = d
            .dispatch(
                &[
                    s("fork"),
                    s("--name"),
                    s("child"),
                    s("--prompt"),
                    s("go explore"),
                    s("--stage"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "fork failed: {}", result.message());
        assert!(
            sub.try_recv().is_none(),
            "a staged child is awaiting curation — no autonomous turn yet"
        );
    }

    /// A fork continues its source's performance, so a fork of a context a
    /// person performs is a person's context and runs no model turns.
    /// `kj fork --prompt` from one refuses with the turn's own refusal
    /// before it makes the child; `--compact` too, before it distills.
    /// Falsified by checking only when the child's turn starts.
    #[tokio::test]
    async fn fork_prompt_from_a_persons_context_refuses_before_making_a_child() {
        let d = test_dispatcher().await;
        let root = register_root_context(&d);
        let amy = test_reviewer_principal();
        let lane = register_context(&d, Some("amy-lane"), Some(root), amy);
        d.kernel_db().lock().assign_test_review(lane, Some(amy), None).unwrap();
        d.block_store().create_document(lane, crate::DocumentKind::Conversation, None).unwrap();
        let c = { let base = caller_with_context(lane); crate::kj::KjCaller { inv: crate::invocation::Invocation { actor_id: amy, ..base.inv.clone() }, ..base } };
        let before = d.kernel_db().lock().list_all_contexts().unwrap().len();
        let mut sub = d.kernel().turn_flows().subscribe("turn.requested");

        for argv in [
            vec![s("fork"), s("--name"), s("child"), s("--prompt"), s("go explore")],
            vec![s("fork"), s("--compact"), s("--name"), s("child"), s("--prompt"), s("go explore")],
        ] {
            let result = d.dispatch(&argv, &c).await;
            assert!(!result.is_ok(), "a person's fork runs no turn: {}", result.message());
            assert!(
                result.message().ends_with(&crate::runtime::turn_identity::person_refusal("amy")),
                "the turn's refusal: {}", result.message()
            );
        }
        assert_eq!(d.kernel_db().lock().list_all_contexts().unwrap().len(), before, "no child was made");
        assert!(sub.try_recv().is_none(), "no turn was requested");

        let bare = d.dispatch(&[s("fork"), s("--name"), s("child")], &c).await;
        assert!(bare.is_ok(), "a fork with no prompt still forks: {}", bare.message());
    }

    #[tokio::test]
    async fn fork_inherits_workspace() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("src"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();

        // Bind a workspace to source
        let ws_id = kaijutsu_types::WorkspaceId::new();
        {
            let db = d.kernel_db().lock();
            db.insert_workspace(&crate::kernel_db::WorkspaceRow {
                workspace_id: ws_id,
                                label: "test-ws".into(),
                description: None,
                created_at: kaijutsu_types::now_millis() as i64,
                created_by: principal,
                archived_at: None,
            })
            .unwrap();
            db.update_workspace(source, Some(ws_id)).unwrap();
        }

        let c = performer_caller(&d, source);
        let result = d.dispatch(&[s("fork"), s("--name"), s("child")], &c).await;
        assert!(result.is_ok(), "fork failed: {}", result.message());

        let db = d.kernel_db().lock();
        let child = db
            .find_context_by_label("child")
            .unwrap()
            .unwrap();
        assert_eq!(child.workspace_id, Some(ws_id));
    }

    // ── Track D: slots and performer across fork ────────────────────────

    // ── A fork copies its source's context character ─────────────────────

    /// A fork is the same performance's continuation: the child is performed
    /// by the source's character and answers to the source.
    #[tokio::test]
    async fn fork_is_performed_by_the_character_of_its_source() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let character_id = PrincipalId::new();
        let source = register_context(&d, Some("src"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        d.kernel_db().lock().update_performer(source, Some(character_id)).unwrap();
        let c = performer_caller(&d, source);

        let result = d.dispatch(&[s("fork"), s("--name"), s("child")], &c).await;
        assert!(result.is_ok(), "fork failed: {}", result.message());

        let db = d.kernel_db().lock();
        let child = db.find_context_by_label("child").unwrap().unwrap();
        assert_eq!(child.performer, Some(character_id));
        assert_eq!(db.supervisor_of(child.context_id).unwrap(), Some(source), "a fork answers to the context it forked from");
    }

    /// A fork copies the slots its source has, not the character's current
    /// slots: a slot edited after the source was made reaches no fork.
    #[tokio::test]
    async fn fork_copies_the_slots_of_its_source_not_the_characters_current_slots() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let character_id = PrincipalId::new();
        let source = register_context(&d, Some("first"), None, principal);
        d.block_store().create_document(source, crate::DocumentKind::Conversation, None).unwrap();
        {
            let db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
                principal_id: character_id, name: "binder".into(), created_at: 0, retired_at: None,
                handoff_ctx: None, root_ctx: None, root: false,
            }).unwrap();
            db.seed_test_slots(character_id, "mock", "mock-model", &["distill"]).unwrap();
            db.update_performer(source, Some(character_id)).unwrap();
            db.seed_test_slots(character_id, "mock", "edited-model", &["distill"]).unwrap();
        }

        for compact in [false, true] {
            let name = if compact { "compact-child" } else { "full-child" };
            let mut argv = vec![s("fork")];
            if compact {
                argv.push(s("--compact"));
                setup_compact_source(&d, source, principal).await;
            }
            argv.extend([s("--name"), s(name)]);
            let result = d.dispatch(&argv, &performer_caller(&d, source)).await;
            assert!(result.is_ok(), "{name}: {}", result.message());
            let child = child_id(&d, name);
            let db = d.kernel_db().lock();
            let slots = |ctx| db.list_context_slots(ctx).unwrap().into_iter()
                .map(|slot| ContextSlotCopy { role: slot.role, model: slot.model, max_tokens: slot.max_tokens })
                .collect::<Vec<_>>();
            assert_eq!(slots(child), slots(source), "{name}: the slots are copied verbatim");
            assert_eq!(slots(child).iter().map(|s| s.model.as_str()).collect::<Vec<_>>(), ["mock-model"], "{name}");
        }
    }

    #[derive(Debug, PartialEq)]
    struct ContextSlotCopy {
        role: String,
        model: String,
        max_tokens: Option<i64>,
    }

    /// A source with no performer forks a child with none (no performer is
    /// invented), and the child still answers to its source.
    #[tokio::test]
    async fn fork_of_unplayed_source_leaves_child_unplayed() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("src"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        // Nobody performs the source, so no caller performs it: the control plane forks it.
        let c = crate::kj::KjCaller { privileged: true, ..caller_with_context(source) };

        let result = d.dispatch(&[s("fork"), s("--name"), s("child")], &c).await;
        assert!(result.is_ok(), "fork failed: {}", result.message());

        let db = d.kernel_db().lock();
        let child = db.find_context_by_label("child").unwrap().unwrap();
        assert_eq!(child.performer, None);
        assert_eq!(db.context_character(child.context_id).unwrap(), None);
        assert_eq!(child.supervisor_ctx, Some(source), "every context answers to a senpai");
    }

    // ====================================================================
    // POSIX parity across fork kinds: --prompt drives a turn, --switch moves
    // the caller, bare fork drives nothing. Mirrors the fork_full reference
    // tests above (fork_with_prompt_requests_turn / _without_ / _switch_).
    // ====================================================================

    /// Register a mock LLM provider, give `source`'s context character a
    /// `distill` slot on it, and seed `source` with a block so compact's
    /// distillation step (an LLM call over non-empty content) can run in tests.
    /// A `source` that has a context character keeps it, and must give it a
    /// `distill` slot itself.
    async fn setup_compact_source(
        d: &super::super::KjDispatcher,
        source: kaijutsu_types::ContextId,
        principal: PrincipalId,
    ) {
        use crate::llm::{MockClient, Provider};
        use std::sync::Arc;
        d.kernel().llm().write().await.register("mock", Arc::new(Provider::Mock(MockClient::new("summary"))));
        {
            let db = d.kernel_db().lock();
            if db.get_character(principal).unwrap().is_none() {
                db.insert_character(&crate::kernel_db::CharacterRow { rc_dir: Some("coder".into()), console_ctx: None, mcp_hub_ctx: None,
                    principal_id: principal, name: format!("compact-{}", principal.short()), created_at: 0,
                    retired_at: None, handoff_ctx: None, root_ctx: None, root: false,
                }).unwrap();
            }
            if db.context_character(source).unwrap().is_none() {
                db.seed_test_slots(principal, "mock", "mock-model", &["distill"]).unwrap();
                db.assign_stand_in_character(source, principal).unwrap();
            }
        }
        // compact summarizes the source's included blocks; without content it
        // errors (see fork_compact_empty_source_errors).
        d.block_store()
            .insert_block_as(
                source,
                None,
                None,
                kaijutsu_types::Role::User,
                kaijutsu_types::BlockKind::Text,
                "hello world".to_string(),
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
                Some(principal),
            )
            .unwrap();
    }

    #[tokio::test]
    async fn fork_compact_retains_chosen_instructions_and_recent_tool_turn() {
        use kaijutsu_types::{BlockKind, ContentType, Role, Status};
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("parent"), None, principal);
        d.block_store().create_document(source, crate::DocumentKind::Conversation, None).unwrap();
        setup_compact_source(&d, source, principal).await;
        d.kernel_db().lock().set_context_env(source, "KJ_CONTINUATION_WORD_TARGET", "1800").unwrap();
        d.kernel_db().lock().set_context_env(source, "KJ_DRIFT_WORD_TARGET", "not-a-briefing").unwrap();
        let mut after = d.block_store().last_block_id(source);
        for (role, content, excluded) in [
            (Role::System, "CUSTOM-MUSICIAN-INSTRUCTIONS", false),
            (Role::System, "EXCLUDED-INSTRUCTIONS", true),
            (Role::User, "Check the revised score", false),
        ] {
            let id = d.block_store().insert_block_as(source, None, after.as_ref(), role,
                BlockKind::Text, content.to_string(), Status::Done, ContentType::Plain,
                Some(principal)).unwrap();
            if excluded {
                d.block_store().set_excluded(source, &id, true).unwrap();
            }
            after = Some(id);
        }
        let call = d.block_store().insert_tool_call_as(source, None, after.as_ref(),
            "score_check", serde_json::json!({"file": "song.abc"}), None,
            Some(principal), Some("call-score".to_string()), None).unwrap();
        d.block_store().set_status(source, &call, Status::Done).unwrap();
        d.block_store().insert_tool_result_as(source, &call, Some(&call),
            "bar 7 still fails", Status::Error, Some(1), None, Some(principal),
            Some("call-score".to_string())).unwrap();
        let result = d.dispatch(&[s("fork"), s("--compact"), s("--name"), s("child")],
            &performer_caller(&d, source)).await;
        assert!(result.is_ok(), "{}", result.message());
        let child = d.kernel_db().lock().find_context_by_label("child").unwrap().unwrap();
        assert_eq!(child.performer, d.kernel_db().lock().get_context(source).unwrap().unwrap().performer, "the fork continues the source's performance");
        let blocks = d.block_store().get(child.context_id).unwrap().doc.blocks_ordered();
        assert!(blocks.iter().any(|b| b.role == Role::System && b.content == "CUSTOM-MUSICIAN-INSTRUCTIONS"));
        assert!(!blocks.iter().any(|b| b.content == "EXCLUDED-INSTRUCTIONS" || b.content == "hello world"));
        assert!(blocks.iter().any(|b| b.content == "Check the revised score"));
        let call = blocks.iter().find(|b| b.kind == BlockKind::ToolCall).expect("native call retained");
        let result = blocks.iter().find(|b| b.kind == BlockKind::ToolResult).expect("native result retained");
        assert_eq!(call.tool_name.as_deref(), Some("score_check"));
        assert_eq!(result.tool_call_id, Some(call.id));
        assert_eq!(result.tool_use_id.as_deref(), Some("call-score"));
        assert_eq!(result.content, "bar 7 still fails");
        let summary_position = blocks.iter().position(|b| b.kind == BlockKind::Drift).unwrap();
        let request_position = blocks.iter().position(|b| b.content == "Check the revised score").unwrap();
        assert!(summary_position < request_position, "native recent evidence follows the handoff");

        let result = d.dispatch(&[s("fork"), s("--compact"), s("--name"), s("grandchild")],
            &performer_caller(&d, child.context_id)).await;
        assert!(result.is_ok(), "{}", result.message());
        let child = d.kernel_db().lock().find_context_by_label("grandchild").unwrap().unwrap();
        let blocks = d.block_store().get(child.context_id).unwrap().doc.blocks_ordered();
        assert_eq!(blocks.iter().filter(|b| b.content == "CUSTOM-MUSICIAN-INSTRUCTIONS").count(), 1);
        assert!(blocks.iter().any(|b| b.content == "Check the revised score"));
        assert!(blocks.iter().any(|b| b.kind == BlockKind::ToolResult && b.is_error && b.content == "bar 7 still fails"));
        assert!(!blocks.iter().any(|b| b.content.contains("We work as peers")), "an opted-out type gains no shared base");
        let env = d.kernel_db().lock().get_context_env(child.context_id).unwrap();
        assert!(env.iter().any(|row| row.key == "KJ_CONTINUATION_WORD_TARGET" && row.value == "1800"));
    }

    #[tokio::test(start_paused = true)]
    async fn fork_compact_refuses_source_changed_during_summary() {
        use crate::llm::{MockClient, Provider};
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("parent"), None, principal);
        d.block_store().create_document(source, crate::DocumentKind::Conversation, None).unwrap();
        setup_compact_source(&d, source, principal).await;
        d.kernel().llm().write().await.register("mock", std::sync::Arc::new(
            Provider::Mock(MockClient::new("stale summary").with_delay(std::time::Duration::from_secs(1)))));
        let c = performer_caller(&d, source);
        let args = [s("fork"), s("--compact"), s("--name"), s("stale-child")];
        let (result, ()) = tokio::join!(d.dispatch(&args, &c), async {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let block = d.block_store().last_block_id(source).unwrap();
            d.block_store().set_excluded(source, &block, true).unwrap();
        });
        assert!(!result.is_ok(), "source mutation must invalidate the summary");
        assert!(result.message().contains("changed while it was summarized"), "{}", result.message());
        assert!(d.kernel_db().lock().find_context_by_label("stale-child").unwrap().is_none());
    }

    #[tokio::test]
    async fn fork_compact_help_and_selection_conflicts() {
        let d = test_dispatcher().await;
        let c = caller_with_context(kaijutsu_types::ContextId::new());
        let help = d.dispatch(&[s("fork"), s("--help")], &c).await;
        assert!(help.is_ok());
        println!("{}", help.message());
        assert!(help.message().contains("retain chosen instructions"));
        for (flag, value) in [("--include", "end-1:"), ("--exclude", "0:1"),
            ("--preset", "spawn")] {
            let result = d.dispatch(&[s("fork"), s("--compact"), s(flag), s(value)], &c).await;
            assert!(!result.is_ok());
            assert!(result.message().contains("cannot be used with"), "{}", result.message());
        }
    }

    #[tokio::test]
    async fn fork_compact_with_prompt_requests_turn() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("parent"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        setup_compact_source(&d, source, principal).await;
        let c = performer_caller(&d, source);
        let mut sub = d.kernel().turn_flows().subscribe("turn.requested");

        let result = d
            .dispatch(
                &[s("fork"), s("--compact"), s("--prompt"), s("explore compact")],
                &c,
            )
            .await;
        assert!(result.is_ok(), "fork failed: {}", result.message());

        let msg = sub
            .try_recv()
            .expect("fork --compact --prompt should publish a turn request");
        match msg.payload {
            crate::flows::TurnFlow::Requested {
                context_id,
                principal_id,
                content,
                ..
            } => {
                assert_ne!(context_id, source, "the turn targets the child, not parent");
                assert_eq!(principal_id, c.inv.principal_id);
                assert_eq!(content, "explore compact");
            }
            other => panic!("expected Requested, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn fork_compact_without_prompt_requests_no_turn() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("parent"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        setup_compact_source(&d, source, principal).await;
        let c = performer_caller(&d, source);
        let mut sub = d.kernel().turn_flows().subscribe("turn.requested");

        let result = d.dispatch(&[s("fork"), s("--compact")], &c).await;
        assert!(result.is_ok(), "fork failed: {}", result.message());
        assert!(
            sub.try_recv().is_none(),
            "a bare compact fork must not request a turn"
        );
    }

    /// The requester/performer split for `fork --compact`: the distillation
    /// seed, the fork note, and the fork marker are all drift blocks, so
    /// they carry the performer — never the requester. `created_by` on the
    /// new context row stays the requester.
    #[tokio::test]
    async fn fork_compact_seed_note_and_marker_carry_the_performer_not_the_requester() {
        let d = test_dispatcher().await;
        let requester = PrincipalId::new();
        let source = register_context(&d, Some("perf-compact-src"), None, requester);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        setup_compact_source(&d, source, requester).await;

        let performer = PrincipalId::new();
        let c = performer_caller_as(&d, source, performer).with_actor(performer, None);
        assert_ne!(
            c.inv.principal_id, c.inv.actor_id,
            "fixture needs a performer distinct from the requester"
        );

        let result = d
            .dispatch(
                &[
                    s("fork"),
                    s("--compact"),
                    s("--name"),
                    s("perf-compact-child"),
                    s("--prompt"),
                    s("explore compact"),
                ],
                &c,
            )
            .await;
        assert!(result.is_ok(), "fork --compact failed: {}", result.message());

        let child = child_id(&d, "perf-compact-child");
        let created_by = d.kernel_db().lock().get_context(child).unwrap().unwrap().created_by;
        assert_eq!(
            created_by, c.inv.principal_id,
            "created_by names the requester who created the context"
        );

        let blocks = d.block_store().block_snapshots(child).expect("snapshots");
        let drift_blocks: Vec<_> = blocks
            .iter()
            .filter(|b| b.kind == kaijutsu_types::BlockKind::Drift)
            .collect();
        assert!(
            drift_blocks.len() >= 3,
            "expected the distillation seed, fork note, and fork marker, saw {}",
            drift_blocks.len()
        );
        for b in &drift_blocks {
            assert_eq!(
                b.author(),
                performer,
                "distillation seed/note/marker must carry the performer, not the requester: {:?}",
                b.content
            );
        }
    }

    #[tokio::test]
    async fn fork_compact_switch_flag_moves_to_child() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("parent"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        setup_compact_source(&d, source, principal).await;
        let c = performer_caller(&d, source);

        let result = d
            .dispatch(&[s("fork"), s("--compact"), s("--switch")], &c)
            .await;
        match &result {
            super::super::KjResult::Switch(id, _msg) => {
                assert_ne!(*id, source, "--switch should move to a new child context");
            }
            other => panic!("expected Switch with --switch, got: {}", other.message()),
        }
    }

    // ── 2026-07-04 papercuts: compact-fork label conflict + distill provider ──

    /// Bug 2 (2026-07-04): `kj fork --compact --name <taken>` where the label is
    /// already in use must fail with an ACTIONABLE message — the existing
    /// context's full id plus how to reach it — not a bare
    /// `label conflict: label 'X' already in use`. Before the fix the conflict
    /// surfaced only at the final DB insert, deep after the (billed) distill and
    /// a created orphan document.
    #[tokio::test]
    async fn fork_compact_label_conflict_actionable_message() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("source"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        // A working distill provider + a source block, so that WITHOUT the fix
        // the distill succeeds and the fork gets all the way to the failing
        // insert (proving the conflict is caught late).
        setup_compact_source(&d, source, principal).await;
        // The pre-existing context that owns the label.
        let taken = register_context(&d, Some("taken"), None, principal);

        let c = performer_caller(&d, source);
        let before = d.kernel_db().lock().list_active_contexts().unwrap().len();
        let result = d
            .dispatch(&[s("fork"), s("--compact"), s("--name"), s("taken")], &c)
            .await;
        assert!(!result.is_ok(), "conflicting label must fail: {}", result.message());
        let msg = result.message();
        assert!(
            msg.contains(&taken.to_hex()),
            "error must name the existing context's full id: {msg}"
        );
        assert!(
            msg.contains("switch"),
            "error must hint how to reach the existing context: {msg}"
        );
        // No partially-created context row survives the failed fork.
        let after = d.kernel_db().lock().list_active_contexts().unwrap().len();
        assert_eq!(before, after, "a conflicting fork must not create a context");
    }

    /// The label check must run BEFORE the distillation LLM call — a conflict
    /// shouldn't burn a (slow, billed) summary first. With no LLM configured the
    /// unfixed path fails inside `summarize` ("no LLM configured"); the fixed
    /// path fails earlier with the label conflict + switch hint.
    #[tokio::test]
    async fn fork_compact_label_conflict_precedes_distill() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("source"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        insert_text(&d, source, principal, "some content"); // non-empty source
        register_context(&d, Some("taken"), None, principal);

        let c = performer_caller(&d, source);
        let result = d
            .dispatch(&[s("fork"), s("--compact"), s("--name"), s("taken")], &c)
            .await;
        assert!(!result.is_ok(), "conflicting label must fail: {}", result.message());
        let msg = result.message();
        assert!(
            msg.contains("switch"),
            "label check must win over the distill: {msg}"
        );
        assert!(
            !msg.to_lowercase().contains("llm") && !msg.contains("summariz"),
            "must not have reached the distill step: {msg}"
        );
    }

    // ── block authorship: fork marker/note/compact seed ──
    //
    // A fork marker, a fork note, and the --compact distill seed are drift
    // blocks, so each carries the performer as its sender
    // (`docs/approval-identity.md`, "Three identities") — never the store's
    // own identity, and never the requester that opened the connection.
    // The child's `created_by` names the requester instead; the two
    // identities can differ and must not be conflated.

    /// A compact fork's summary runs on the `distill` slot of the forking
    /// context's slots, not the slot of the context's own type.
    ///
    /// Falsified by distilling on the chat slot.
    #[tokio::test]
    async fn fork_compact_distills_on_the_forking_contexts_distill_slot() {
        use crate::llm::{MockClient, Provider};
        use std::sync::Arc;

        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context_with_models(
            &d, Some("source"), None, principal,
            &[("model", "chatbackend", "chat-model"), ("distill", "distillbackend", "distill-model")],
        );
        d.block_store().create_document(source, crate::DocumentKind::Conversation, None).unwrap();
        insert_text(&d, source, principal, "material to distill");
        {
            let mut reg = d.kernel().llm().write().await;
            reg.register("chatbackend", Arc::new(Provider::Mock(MockClient::new("CHAT-ANSWER"))));
            reg.register("distillbackend", Arc::new(Provider::Mock(MockClient::new("DISTILL-ANSWER"))));
        }

        let c = performer_caller(&d, source);
        let result = d.dispatch(&[s("fork"), s("--compact"), s("--name"), s("child")], &c).await;
        assert!(result.is_ok(), "compact fork failed: {}", result.message());

        let seed = ordered_contents(&d, child_id(&d, "child"));
        assert!(seed.iter().any(|c| c.contains("DISTILL-ANSWER")), "{seed:?}");
        assert!(!seed.iter().any(|c| c.contains("CHAT-ANSWER")), "{seed:?}");
    }

    /// A fork that asks for distillation from a context with no `distill`
    /// slot refuses, naming the character and the fix, before it creates anything.
    ///
    /// Falsified by a compact fork that falls back to the chat model.
    #[tokio::test]
    async fn fork_compact_without_a_distill_slot_refuses_naming_the_character_and_the_fix() {
        use crate::llm::{MockClient, Provider};
        use std::sync::Arc;

        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context_with_model(&d, Some("source"), None, principal, &[]);
        d.block_store().create_document(source, crate::DocumentKind::Conversation, None).unwrap();
        insert_text(&d, source, principal, "material to distill");
        d.kernel().llm().write().await.register("mock", Arc::new(Provider::Mock(MockClient::new("MUST-NOT-RUN"))));

        let before = d.kernel_db().lock().list_active_contexts().unwrap().len();
        let c = performer_caller(&d, source);
        let result = d.dispatch(&[s("fork"), s("--compact"), s("--name"), s("child")], &c).await;
        assert!(!result.is_ok(), "a compact fork with no distill slot must refuse");
        let msg = result.message();
        assert!(msg.contains("cannot distill"), "{msg}");
        assert!(msg.contains("has no distill slot") && msg.contains("kj context rotate"), "names the character and the fix: {msg}");
        assert_eq!(d.kernel_db().lock().list_active_contexts().unwrap().len(), before, "no child was created");
    }

    /// `--model` and `--distill-model` are gone from `kj fork`: a child runs
    /// on its own slots.
    #[tokio::test]
    async fn fork_takes_no_model_flags() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("source"), None, principal);
        d.block_store().create_document(source, crate::DocumentKind::Conversation, None).unwrap();
        let c = caller_with_context(source);
        for flag in [vec![s("--model"), s("m")], vec![s("-m"), s("m")], vec![s("--distill-model"), s("m")]] {
            let mut argv = vec![s("fork"), s("--name"), s("child")];
            argv.extend(flag.clone());
            let result = d.dispatch(&argv, &c).await;
            assert!(!result.is_ok(), "{flag:?} must be refused");
            assert!(result.message().contains("unexpected argument"), "{flag:?}: {}", result.message());
        }
        assert!(d.kernel_db().lock().find_context_by_label("child").unwrap().is_none());
    }

    /// The plain fork marker (`kj fork --name`) must carry the forking
    /// caller's performer, not the store's own identity. This fixture's
    /// performer and requester are the same principal; the distinct-identity
    /// case is `fork_note_and_marker_carry_the_performer_not_the_requester`.
    #[tokio::test]
    async fn fork_marker_carries_the_forking_caller() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("source"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, source);
        assert_ne!(
            c.inv.principal_id,
            d.block_store().principal_id(),
            "fixture caller must differ from the store's own principal or the \
             assertion below is vacuous"
        );

        let result = d.dispatch(&[s("fork"), s("--name"), s("branch")], &c).await;
        assert!(result.is_ok(), "fork failed: {}", result.message());

        let child = child_id(&d, "branch");
        let blocks = d.block_store().block_snapshots(child).unwrap();
        let marker = blocks
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Drift)
            .expect("fork marker landed as a Drift block");
        assert_eq!(
            marker.id.principal_id, c.inv.principal_id,
            "fork marker must be authored by the forking caller, not the kernel"
        );
    }

    /// `kj fork --prompt` seeds a fork-note Drift block ahead of the marker;
    /// it must carry the forking caller's principal too.
    #[tokio::test]
    async fn fork_note_carries_the_forking_caller() {
        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context(&d, Some("source"), None, principal);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();

        let c = performer_caller(&d, source);
        assert_ne!(
            c.inv.principal_id,
            d.block_store().principal_id(),
            "fixture caller must differ from the store's own principal or the \
             assertion below is vacuous"
        );

        let result = d
            .dispatch(
                &[s("fork"), s("--name"), s("branch"), s("--prompt"), s("do the thing")],
                &c,
            )
            .await;
        assert!(result.is_ok(), "fork failed: {}", result.message());

        let child = child_id(&d, "branch");
        let blocks = d.block_store().block_snapshots(child).unwrap();
        let note = blocks
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Drift && b.content.contains("do the thing"))
            .expect("fork note landed as a Drift block");
        assert_eq!(
            note.id.principal_id, c.inv.principal_id,
            "fork note must be authored by the forking caller, not the kernel"
        );
    }

    /// `kj fork --compact` seeds the child with an LLM distillation as a Drift
    /// block (`DriftKind::Distill`). Same rule: it carries the forking
    /// caller's performer, not the kernel's own identity.
    #[tokio::test]
    async fn fork_compact_seed_carries_the_forking_caller() {
        use crate::llm::{MockClient, Provider};
        use std::sync::Arc;

        let d = test_dispatcher().await;
        let principal = PrincipalId::new();
        let source = register_context_with_model(&d, Some("source"), None, principal, &["distill"]);
        d.block_store()
            .create_document(source, crate::DocumentKind::Conversation, None)
            .unwrap();
        insert_text(&d, source, principal, "material to distill");

        d.kernel().llm().write().await.register(
            "mock",
            Arc::new(Provider::Mock(MockClient::new("DISTILL-SEED"))),
        );

        let c = performer_caller(&d, source);
        assert_ne!(
            c.inv.principal_id,
            d.block_store().principal_id(),
            "fixture caller must differ from the store's own principal or the \
             assertion below is vacuous"
        );

        let result = d
            .dispatch(&[s("fork"), s("--compact"), s("--name"), s("child")], &c)
            .await;
        assert!(result.is_ok(), "compact fork failed: {}", result.message());

        let child = child_id(&d, "child");
        let blocks = d.block_store().block_snapshots(child).unwrap();
        let seed = blocks
            .iter()
            .find(|b| b.kind == kaijutsu_types::BlockKind::Drift && b.content.contains("DISTILL-SEED"))
            .expect("distill seed landed as a Drift block");
        assert_eq!(
            seed.id.principal_id, c.inv.principal_id,
            "compact-fork distill seed must be authored by the forking caller, not the kernel"
        );
    }
}
