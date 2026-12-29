//! `kj session` — the binding between an external agent session and the
//! context that mirrors it.
//!
//! ```text
//! kj session attach --agent claude-code --session <sid> [--subagent <id> [--type <t>]]
//! kj session list [--agent <a>]
//! kj session show <session-id | context>
//! ```
//!
//! `attach` is idempotent: a live bound context is returned, a dead one is
//! replaced by a fresh context (never resurrected), and no binding creates
//! one. The kernel owns the `agent_sessions` rows, the placement of the new
//! context, and its label. Attaches are serialized on the dispatcher because
//! the create runs the performer's rc lifecycle, which no SQLite lock can
//! span.

use clap::{Parser, Subcommand};
use kaijutsu_types::{ContextId, ContextState, now_millis};

use super::context::{ClientSession, ContextConfigArgs, first_free_label};
use super::effect::{Classify, Effect};
use super::refs;
use super::{KjCaller, KjDispatcher, KjResult};
use crate::kernel_db::{AgentSessionRow, ContextPlacement, ContextRow, KernelDb};
use crate::rc::rc_toml::SessionPlacement;

#[derive(Parser, Debug)]
#[command(
    name = "session",
    about = "Bind an external agent session to the context that mirrors it.",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct SessionArgs {
    #[command(subcommand)]
    command: SessionCommand,
}

#[derive(Subcommand, Debug)]
enum SessionCommand {
    /// Find or create the context that mirrors an agent session. Run it from
    /// the context the new one answers to: a root console, whose person's
    /// MCP hub then becomes the new context's parent, or, with --subagent,
    /// any context. A live bound context is returned as it is; an archived
    /// or concluded one is replaced by a fresh context and reported as
    /// `previous_context`. An enrolled agent key is refused a session bound
    /// to a context that is not its own seat.
    Attach {
        /// The agent host, such as `claude-code`
        #[arg(long)]
        agent: String,
        /// The agent's id for the session
        #[arg(long)]
        session: String,
        /// Bind a subagent of the session instead. The session must already
        /// be bound to a live context, which the subagent's context answers to
        #[arg(long, value_name = "ID")]
        subagent: Option<String>,
        /// The subagent's type, such as `Explore`
        #[arg(long = "type", requires = "subagent", value_name = "TYPE")]
        subagent_type: Option<String>,
        /// The live character that performs a new context. Default: your own
        /// character, or the session's performer for a subagent. A person
        /// must name one
        #[arg(long)]
        character: Option<String>,
        /// Working directory for a new context. A directory the kernel cannot
        /// use is dropped, and the reply says so
        #[arg(long)]
        cwd: Option<String>,
        /// Hostname recorded as a new context's origin
        #[arg(long)]
        host: Option<String>,
        /// Explicit label for a new context; must not be in use by another live
        /// context, and must match on reattach
        #[arg(long)]
        label: Option<String>,
    },
    /// Claim the active turn waiting on this sidecar context, if any.
    ClaimTurn,
    /// Wait for an interrupt or settlement on an active sidecar turn.
    WaitInterrupt {
        /// Turn UUID returned by `claim-turn`
        #[arg(long)]
        turn_id: String,
        /// Wait timeout in milliseconds (1..=300000, default 30000)
        #[arg(long, default_value_t = 30_000, value_parser = clap::value_parser!(u64).range(1..=300_000))]
        timeout_ms: u64,
    },
    /// Settle an active sidecar turn and optionally record its token usage.
    SettleTurn {
        /// Turn UUID returned by `claim-turn`
        #[arg(long)]
        turn_id: String,
        /// Terminal stop reason for the turn
        #[arg(long, value_parser = ["end-turn", "cancelled-soft", "cancelled-immediate", "max-tokens", "max-iterations", "failed"])]
        stop_reason: String,
        /// Key of the final output block produced by the turn
        #[arg(long)]
        output_block: Option<String>,
        /// Failure detail recorded when `--stop-reason failed`
        #[arg(long)]
        error: Option<String>,
        /// Provider name recorded in context usage (default `agy-acp`)
        #[arg(long)]
        provider: Option<String>,
        /// Model name recorded in context usage (default `agy`)
        #[arg(long)]
        model: Option<String>,
        /// Total input tokens on the turn's last call
        #[arg(long)]
        input_tokens: Option<u64>,
        /// Output tokens on the turn's last call
        #[arg(long)]
        output_tokens: Option<u64>,
        /// Cache-read tokens included in `input_tokens`
        #[arg(long)]
        cache_read_tokens: Option<u64>,
        /// Cache-write tokens included in `input_tokens`
        #[arg(long)]
        cache_write_tokens: Option<u64>,
        /// Reasoning tokens billed separately from `output_tokens`
        #[arg(long)]
        reasoning_tokens: Option<u64>,
        /// Prompt-cache TTL in seconds (default 300 for `*-acp` providers with input tokens > 0)
        #[arg(long)]
        cache_ttl_secs: Option<i64>,
    },
    /// Evaluate an external sidecar tool request through the approval ledger.
    GateTool {
        /// Backend instance prefix used to namespace the ask (default `agy`)
        #[arg(long, default_value = "agy")]
        instance: String,
        /// Tool name reported by the external agent
        #[arg(long)]
        tool: String,
        /// Tool arguments encoded as a JSON value
        #[arg(long)]
        args_json: String,
        /// Human-readable description shown to reviewers
        #[arg(long)]
        description: String,
        /// Active waiting turn or context keys from upstream peers for cycle detection
        /// (canonical forms: `<id>`, `<kernel_id>:<context_id>`, or `<kernel_id>:<context_id>:<turn_id>`)
        #[arg(long = "visited-turn")]
        visited_turns: Vec<String>,
        /// Open approval ask chain keys from upstream peers for cycle detection
        /// (canonical forms: `<ask_id>`, `<kernel_id>:<ask_id>`, or `<kernel_id>:<context_id>:<ask_id>`)
        #[arg(long = "ask-chain")]
        ask_chain: Vec<String>,
    },
    /// Abandon an open hook ask owned by this sidecar context.
    AbandonAsk {
        /// Approval ask ID to abandon
        #[arg(long)]
        ask_id: String,
    },
    /// List the bound sessions, each with its subagents beneath it.
    List {
        /// Only this agent host
        #[arg(long)]
        agent: Option<String>,
        /// Include `private-*` contexts. Requires the person's verified user key
        #[arg(long, short = 'a')]
        all: bool,
    },
    /// Show one binding, by the agent's session id, its key, or its context.
    Show {
        /// A session id, a key as `list` prints it (`agent/session[/subagent]`),
        /// or a context (label, id, or `.`)
        target: String,
    },
}

impl Classify for SessionArgs {
    fn effect(&self) -> Effect {
        match self.command {
            SessionCommand::Attach { .. }
            | SessionCommand::SettleTurn { .. }
            | SessionCommand::GateTool { .. }
            | SessionCommand::AbandonAsk { .. } => Effect::Write,
            SessionCommand::List { .. }
            | SessionCommand::Show { .. }
            | SessionCommand::ClaimTurn
            | SessionCommand::WaitInterrupt { .. } => Effect::Read,
        }
    }
}

/// Sort JSON object keys recursively so rule digests do not depend on key
/// insertion order when `serde_json/preserve_order` is enabled transitively.
fn canonicalize_json(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut sorted: std::collections::BTreeMap<String, serde_json::Value> =
                std::collections::BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k, canonicalize_json(v));
            }
            let mut out = serde_json::Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(canonicalize_json).collect())
        }
        other => other,
    }
}

/// A context a binding may keep: not archived, not concluded, not staging.
fn is_live(row: &ContextRow) -> bool {
    !row.is_archived() && row.context_state == ContextState::Live && row.concluded_at.is_none()
}

fn state_name(row: &ContextRow) -> &'static str {
    if row.is_archived() { "archived" } else { row.context_state.as_str() }
}

/// The label prefix for an agent host: `cc` for Claude Code.
fn label_prefix(agent: &str) -> &str {
    if agent == "claude-code" { "cc" } else { agent }
}

fn first8(id: &str) -> String {
    id.chars().take(8).collect()
}

/// `{prefix}-{cwd basename}-{first 8 of the session id}` for a session in a
/// directory. Without one the id was chosen to be read (a script's or kjc's
/// name), so it is kept whole: `{prefix}-{id}`, or `{prefix}` when the id is
/// the agent's own name.
fn session_label(agent: &str, session: &str, cwd: Option<&str>) -> String {
    let prefix = label_prefix(agent);
    let base = cwd
        .and_then(|cwd| std::path::Path::new(cwd).file_name())
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty());
    match base {
        Some(base) => format!("{prefix}-{base}-{}", first8(session)),
        None if session == agent => prefix.to_string(),
        None => format!("{prefix}-{session}"),
    }
}

/// `{session label}-{type, else "agent"}-{first 8 of the subagent id}`, or
/// `{session label}-{id}` when the id is the type.
fn subagent_label(session_label: &str, subagent_type: Option<&str>, subagent: &str) -> String {
    let kind = subagent_type.filter(|t| !t.is_empty()).unwrap_or("agent");
    if kind == subagent {
        return format!("{session_label}-{subagent}");
    }
    format!("{session_label}-{kind}-{}", first8(subagent))
}

/// Where a new context goes and who performs it.
struct Placement {
    /// `forked_from` of the new context.
    parent: ContextId,
    /// `--supervisor`, when the supervisor is not the caller's own context.
    supervisor: Option<ContextId>,
    /// The context the new one answers to, for the reply.
    supervisor_ctx: ContextId,
    label: String,
    character: String,
    /// A subagent's session placement, which it takes; `None` for a session,
    /// whose placement its performer's rc.toml declares.
    inherited: Option<ContextPlacement>,
}

struct Attached {
    context: ContextId,
    label: String,
    created: bool,
    previous: Option<ContextId>,
    parent: Option<ContextId>,
    supervisor: Option<ContextId>,
    cwd_refused: Option<String>,
    /// For a context whose newest create lifecycle did not finish ok, of any
    /// placement: what happened to it.
    create_lifecycle: Option<serde_json::Value>,
}

impl Attached {
    fn data(&self) -> serde_json::Value {
        let mut data = serde_json::json!({
            "context_id": self.context.to_hex(),
            "label": self.label,
            "created": self.created,
            "previous_context": self.previous.map(|c| c.to_hex()),
            "parent": self.parent.map(|c| c.to_hex()),
            "supervisor": self.supervisor.map(|c| c.to_hex()),
            "cwd_refused": self.cwd_refused,
        });
        if let Some(lifecycle) = &self.create_lifecycle {
            data["create_lifecycle"] = lifecycle.clone();
        }
        data
    }
}

/// The context a session is bound to after a create that reported failure,
/// as the error to return. Never looks up a pre-existing context by label:
/// recovery operates strictly on the exact `committed` `ContextId` written by
/// this invocation (or fails cleanly if nothing was committed).
fn after_failed_create(
    db: &KernelDb,
    client: bool,
    committed: Option<ContextId>,
    existing: Option<&AgentSessionRow>,
    binding: &AgentSessionRow,
    failure: &str,
) -> String {
    let replaced = |ctx: ContextId| existing.is_none_or(|old| old.context_id != ctx);
    if client {
        return match db.get_agent_session(&binding.agent, &binding.session_id, &binding.subagent_id) {
            Ok(Some(row)) if replaced(row.context_id) && committed.is_none_or(|id| id == row.context_id) => {
                format!("{failure} (the committed context {} is bound to the session)", row.context_id.short())
            }
            Ok(_) => failure.to_string(),
            Err(e) => format!("{failure}; reading the session's binding also failed: {e}"),
        };
    }
    let Some(ctx_id) = committed.filter(|id| replaced(*id)) else {
        return failure.to_string();
    };
    let committed_row = match db.get_context(ctx_id) {
        Ok(row) => row,
        Err(e) => return format!("{failure}; reading the committed context {} also failed: {e}", ctx_id.short()),
    };
    if !committed_row.is_some_and(|ctx| is_live(&ctx)) {
        return failure.to_string();
    }
    match db.upsert_agent_session(&AgentSessionRow { context_id: ctx_id, ..binding.clone() }) {
        Ok(()) => format!("{failure} (the committed context {} is bound to the session)", ctx_id.short()),
        Err(e) => format!("{failure}; binding the committed context {} also failed: {e}", ctx_id.short()),
    }
}

/// `context`'s newest `create` rc run when that run did not finish ok:
/// `{outcome, run_id, failed_scripts, authority_denials}`, where `outcome` is
/// `failed`, `abandoned`, `unfinished`, or `missing` (no run recorded) and
/// `authority_denials` lists `{entry, placement, file}` for each entry the
/// character's authority file refused the run. A script's own output never
/// enters the report. `None` for a healthy run.
pub(crate) fn create_lifecycle_report(db: &KernelDb, context: ContextId) -> Result<Option<serde_json::Value>, String> {
    use approval_ledger::types::RcOutcome;
    let filter = approval_ledger::rc_runs::RunListFilter {
        context_id: Some(context.as_bytes().to_vec()),
        verb: Some(crate::rc::VERB_CREATE.to_string()),
        since_ms: None,
        limit: 1,
    };
    let (runs, _) = approval_ledger::rc_runs::list_runs_filtered(db.conn_for_ledger(), &filter).map_err(|e| e.to_string())?;
    let Some(run) = runs.into_iter().next() else {
        return Ok(Some(serde_json::json!({ "outcome": "missing", "run_id": null, "failed_scripts": [], "authority_denials": [] })));
    };
    let outcome = match run.outcome {
        Some(RcOutcome::Ok) => return Ok(None),
        Some(outcome) => outcome.as_str(),
        None => "unfinished",
    };
    let scripts = approval_ledger::rc_runs::list_run_scripts(db.conn_for_ledger(), &run.run_id).map_err(|e| e.to_string())?;
    let failed_scripts: Vec<String> = scripts
        .into_iter()
        .filter(|s| !matches!(s.exit_code, Some(0) | Some(crate::rc::settlement::RC_EXIT_SKIP)))
        .map(|s| s.path)
        .collect();
    let denials: Vec<serde_json::Value> = db
        .authority_denials_within(context, run.started_at, run.finished_at)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|d| serde_json::json!({ "entry": d.entry, "placement": d.placement, "file": d.file }))
        .collect();
    Ok(Some(serde_json::json!({
        "outcome": outcome, "run_id": run.run_id, "failed_scripts": failed_scripts, "authority_denials": denials,
    })))
}

/// One reply line per authority refusal in a [`create_lifecycle_report`], to
/// append to an unterminated line. With any refusal the result ends in a
/// newline, so what the caller appends next starts its own line.
pub(crate) fn authority_denial_lines(report: &serde_json::Value) -> String {
    let mut out = String::new();
    for d in report["authority_denials"].as_array().into_iter().flatten() {
        let field = |k: &str| d[k].as_str().unwrap_or("?");
        if out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("  {} (placement {}) refused '{}'\n", field("file"), field("placement"), field("entry")));
    }
    out
}

impl KjDispatcher {
    pub(crate) async fn dispatch_session(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let parsed = match super::parse_or_help::<SessionArgs>("session", argv) {
            Ok(parsed) => parsed,
            Err(answer) => return answer,
        };
        match parsed.command {
            SessionCommand::Attach { agent, session, subagent, subagent_type, character, cwd, host, label } => {
                let _serialized = self.session_attach_lock().lock().await;
                match super::boxed(|| self.session_attach(
                    &agent, &session, subagent.as_deref().unwrap_or(""), subagent_type.as_deref(),
                    character.as_deref(), cwd.as_deref(), host.as_deref(), label.as_deref(), caller,
                ))
                .await
                {
                    Ok(attached) => match self.kernel_db().lock().mirror_cursor(attached.context) {
                        Ok(mirrored) => attached_result(&agent, &session, &attached, mirrored),
                        Err(e) => KjResult::Err(format!("kj session attach: could not read the mirror cursor: {e}")),
                    },
                    Err(e) => KjResult::Err(format!("kj session attach: {e}")),
                }
            }
            SessionCommand::ClaimTurn => self.session_claim_turn(caller),
            SessionCommand::WaitInterrupt { turn_id, timeout_ms } => {
                self.session_wait_interrupt(&turn_id, timeout_ms, caller).await
            }
            SessionCommand::SettleTurn {
                turn_id, stop_reason, output_block, error, provider, model,
                input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                reasoning_tokens, cache_ttl_secs,
            } => self.session_settle_turn(
                &turn_id, &stop_reason, output_block.as_deref(), error.as_deref(),
                provider, model, input_tokens, output_tokens, cache_read_tokens,
                cache_write_tokens, reasoning_tokens, cache_ttl_secs, caller,
            ),
            SessionCommand::GateTool { instance, tool, args_json, description, visited_turns, ask_chain } => {
                self.session_gate_tool(&instance, &tool, &args_json, &description, &visited_turns, &ask_chain, caller).await
            }
            SessionCommand::AbandonAsk { ask_id } => self.session_abandon_ask(&ask_id, caller),
            SessionCommand::List { agent, all } => self.session_list(agent.as_deref(), all, caller),
            SessionCommand::Show { target } => self.session_show(&target, caller),
        }
    }

    fn require_sidecar_caller(&self, caller: &KjCaller, verb: &str) -> Result<ContextId, KjResult> {
        let ctx = caller.inv.context_id.ok_or_else(|| {
            KjResult::Err(format!("kj session {verb}: caller has no current context"))
        })?;
        let db = self.kernel_db().lock();
        match db.context_placement(ctx) {
            Ok(ContextPlacement::Client) => {}
            Ok(ContextPlacement::Kernel) => {
                return Err(KjResult::Err(format!(
                    "kj session {verb}: context {} is not client-placed",
                    ctx.short()
                )));
            }
            Err(e) => {
                return Err(KjResult::Err(format!(
                    "kj session {verb}: could not read context placement: {e}"
                )));
            }
        }
        if !self.kernel().sidecars().is_driver_principal(&db, ctx, caller.inv.principal_id) {
            return Err(KjResult::Err(format!(
                "kj session {verb}: principal is not the driver or lineage root for context {}",
                ctx.short()
            )));
        }
        Ok(ctx)
    }

    fn session_claim_turn(&self, caller: &KjCaller) -> KjResult {
        let ctx = match self.require_sidecar_caller(caller, "claim-turn") {
            Ok(ctx) => ctx,
            Err(e) => return e,
        };
        let last_settled = self
            .kernel()
            .sidecars()
            .last_settled_after_block(ctx)
            .map(|id| id.to_key());
        let Some(turn) = self.kernel().sidecars().claim_turn(ctx) else {
            let mut data = serde_json::json!({ "active": false });
            if let Some(key) = last_settled {
                data["last_settled_block_key"] = serde_json::Value::String(key);
            }
            return KjResult::ok_with_data("no active turn", data);
        };
        let mut data = serde_json::json!({
            "active": true,
            "turn_id": turn.turn_id.to_string(),
            "after_block_key": turn.after_block_key,
            "origin": turn.origin.as_str(),
            "effort": turn.effort,
            "reset_effort": turn.reset_effort,
        });
        if let Some(key) = last_settled {
            data["last_settled_block_key"] = serde_json::Value::String(key);
        }
        KjResult::ok_with_data(format!("claimed turn {}", turn.turn_id), data)
    }

    async fn session_wait_interrupt(&self, raw_turn_id: &str, timeout_ms: u64, caller: &KjCaller) -> KjResult {
        let ctx = match self.require_sidecar_caller(caller, "wait-interrupt") {
            Ok(ctx) => ctx,
            Err(e) => return e,
        };
        let turn_id = match kaijutsu_types::TurnId::parse(raw_turn_id) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj session wait-interrupt: invalid --turn-id '{raw_turn_id}': {e}")),
        };
        let outcome = self
            .kernel()
            .sidecars()
            .wait_interrupt(ctx, turn_id, std::time::Duration::from_millis(timeout_ms))
            .await;
        let data = serde_json::json!({
            "interrupted": outcome.interrupted,
            "immediate": outcome.immediate,
            "keep_held_asks": outcome.keep_held_asks,
            "settled": outcome.settled,
        });
        let msg = if outcome.interrupted {
            if outcome.immediate { "interrupted (immediate)" } else { "interrupted (soft)" }
        } else if outcome.settled {
            "settled"
        } else {
            "timeout"
        };
        KjResult::ok_with_data(msg, data)
    }

    #[allow(clippy::too_many_arguments)]
    fn session_settle_turn(
        &self,
        raw_turn_id: &str,
        stop_reason: &str,
        output_block: Option<&str>,
        error: Option<&str>,
        provider: Option<String>,
        model: Option<String>,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cache_read_tokens: Option<u64>,
        cache_write_tokens: Option<u64>,
        reasoning_tokens: Option<u64>,
        cache_ttl_secs: Option<i64>,
        caller: &KjCaller,
    ) -> KjResult {
        let ctx = match self.require_sidecar_caller(caller, "settle-turn") {
            Ok(ctx) => ctx,
            Err(e) => return e,
        };
        let turn_id = match kaijutsu_types::TurnId::parse(raw_turn_id) {
            Ok(id) => id,
            Err(e) => return KjResult::Err(format!("kj session settle-turn: invalid --turn-id '{raw_turn_id}': {e}")),
        };
        let output_block_id = match output_block {
            None => None,
            Some(key) => match kaijutsu_types::BlockId::from_key(key) {
                Some(id) if id.context_id == ctx => Some(id),
                Some(_) => {
                    return KjResult::Err(format!(
                        "kj session settle-turn: --output-block '{key}' does not belong to context {}",
                        ctx.short()
                    ));
                }
                None => return KjResult::Err(format!("kj session settle-turn: invalid --output-block '{key}'")),
            },
        };
        let settled = match self.kernel().sidecars().take_turn_for_settle(ctx, turn_id) {
            Ok(settled) => settled,
            Err(e) => return KjResult::Err(format!("kj session settle-turn: {e}")),
        };
        let has_usage = input_tokens.is_some()
            || output_tokens.is_some()
            || cache_read_tokens.is_some()
            || cache_write_tokens.is_some()
            || reasoning_tokens.is_some();
        if has_usage {
            let provider = provider.unwrap_or_else(|| "agy-acp".to_string());
            let model = model.unwrap_or_else(|| "agy".to_string());
            let input_i64 = i64::try_from(input_tokens.unwrap_or(0)).unwrap_or(i64::MAX);
            let output_i64 = i64::try_from(output_tokens.unwrap_or(0)).unwrap_or(i64::MAX);
            let cache_read_i64 = i64::try_from(cache_read_tokens.unwrap_or(0)).unwrap_or(i64::MAX);
            let cache_write_i64 = i64::try_from(cache_write_tokens.unwrap_or(0)).unwrap_or(i64::MAX);
            let reasoning_i64 = i64::try_from(reasoning_tokens.unwrap_or(0)).unwrap_or(i64::MAX);
            let ttl = cache_ttl_secs.unwrap_or_else(|| {
                if provider.ends_with("-acp") && input_i64 > 0 { 300 } else { 0 }
            });
            let row = crate::kernel_db::ContextUsageRow {
                context_id: ctx,
                provider,
                model,
                input_tokens: input_i64,
                output_tokens: output_i64,
                cache_read_tokens: cache_read_i64,
                cache_write_tokens: cache_write_i64,
                reasoning_tokens: reasoning_i64,
                cache_ttl_secs: ttl,
                updated_at: now_millis() as i64,
            };
            if let Err(e) = self.kernel_db().lock().set_context_usage(&row) {
                tracing::warn!(context.id = %ctx, "failed to record sidecar context usage: {e}");
            }
        }
        let crate::runtime::sidecar::SettledTurn { lease, admission, request, origin } = settled;
        drop(admission);
        drop(lease);
        if stop_reason == "failed" {
            crate::runtime::turn_request::report_failure(
                self.kernel(),
                turn_id,
                &request,
                origin,
                error.unwrap_or("sidecar turn failed").to_string(),
            );
        } else {
            let reason = match stop_reason {
                "end-turn" => crate::flows::TurnStopReason::EndTurn,
                "cancelled-soft" => crate::flows::TurnStopReason::Cancelled { immediate: false },
                "cancelled-immediate" => crate::flows::TurnStopReason::Cancelled { immediate: true },
                "max-tokens" => crate::flows::TurnStopReason::MaxTokens,
                "max-iterations" => crate::flows::TurnStopReason::MaxIterations,
                other => return KjResult::Err(format!("kj session settle-turn: unknown stop reason '{other}'")),
            };
            self.kernel().sidecars().record_settled_anchor(ctx, request.after_block_id);
            self.kernel().turn_flows().publish(crate::flows::TurnFlow::Completed {
                turn_id,
                context_id: ctx,
                principal_id: request.principal_id,
                output_block_id,
                reason,
                origin,
            });
        }
        KjResult::ok_with_data(
            format!("settled turn {turn_id} ({stop_reason})"),
            serde_json::json!({
                "settled": true,
                "turn_id": turn_id.to_string(),
                "stop_reason": stop_reason,
            }),
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn session_gate_tool(
        &self,
        instance: &str,
        tool: &str,
        args_json: &str,
        description: &str,
        visited_turns: &[String],
        ask_chain: &[String],
        caller: &KjCaller,
    ) -> KjResult {
        let ctx = match self.require_sidecar_caller(caller, "gate-tool") {
            Ok(ctx) => ctx,
            Err(e) => return e,
        };
        if instance.is_empty()
            || !instance
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        {
            return KjResult::Err(format!(
                "kj session gate-tool: invalid --instance '{instance}' (use non-empty lowercase ASCII letters, digits, '-', or '_')"
            ));
        }
        // Fail loudly before opening an ask if the upstream wait/ask chain
        // already loops back through this kernel/context/turn/open-ask.
        let mut cycle_inv = caller.inv.clone();
        if let Err(refusal) = cycle_inv.tighten_from_peer_claim(&crate::invocation::PeerCausalClaim {
            visited_waiting_turns: visited_turns.to_vec(),
            pending_ask_chain: ask_chain.to_vec(),
            ..Default::default()
        }) {
            return KjResult::ok_with_data(
                format!("denied: {}", refusal.reason),
                serde_json::json!({
                    "verdict": "denied",
                    "refusal_kind": refusal.kind.as_str(),
                    "ask_id": null,
                    "reason": refusal.reason,
                    "cycle_subject": refusal.subject,
                }),
            );
        }
        let kernel_hex = self.kernel().id().to_hex();
        let ctx_hex = ctx.to_hex();
        let mut local_keys = vec![
            ctx_hex.clone(),
            format!("{kernel_hex}:{ctx_hex}"),
        ];
        for turn in [
            caller.inv.turn,
            self.kernel().sidecars().active_turn_id(ctx),
        ]
        .into_iter()
        .flatten()
        {
            let turn_hex = turn.to_hex();
            local_keys.push(turn_hex.clone());
            local_keys.push(format!("{kernel_hex}:{turn_hex}"));
            local_keys.push(format!("{kernel_hex}:{ctx_hex}:{turn_hex}"));
        }
        let open_asks = {
            let db = self.kernel_db().lock();
            approval_ledger::ask::list_unresolved_for_context(db.conn_for_ledger(), ctx.as_bytes())
        };
        let open_asks = match open_asks {
            Ok(asks) => asks,
            Err(e) => {
                let reason = format!(
                    "kj session gate-tool: could not inspect open asks for approval cycle detection: {e}"
                );
                return KjResult::ok_with_data(
                    reason.clone(),
                    serde_json::json!({
                        "verdict": "unavailable",
                        "refusal_kind": kaijutsu_types::RefusalKind::GateUnavailable.as_str(),
                        "ask_id": null,
                        "reason": reason,
                    }),
                );
            }
        };
        for ask in open_asks {
            local_keys.push(ask.request_id.clone());
            local_keys.push(format!("{kernel_hex}:{}", ask.request_id));
            local_keys.push(format!("{kernel_hex}:{ctx_hex}:{}", ask.request_id));
        }
        if let Err(refusal) = cycle_inv.check_approval_cycle(&local_keys) {
            return KjResult::ok_with_data(
                format!("denied: {}", refusal.reason),
                serde_json::json!({
                    "verdict": "denied",
                    "refusal_kind": refusal.kind.as_str(),
                    "ask_id": null,
                    "reason": refusal.reason,
                    "cycle_subject": refusal.subject,
                }),
            );
        }
        let parsed_args: serde_json::Value = match serde_json::from_str(args_json) {
            Ok(val) => val,
            Err(e) => return KjResult::Err(format!("kj session gate-tool: invalid --args-json: {e}")),
        };
        let canonical_args = match serde_json::to_string(&canonicalize_json(parsed_args)) {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj session gate-tool: could not serialize --args-json: {e}")),
        };
        // A sidecar may connect under the owning person's SSH key rather than
        // the performer's own key. Attribute the gated ask to the context's
        // performer (`actor_id`) while keeping `principal_id` as the requesting
        // connection and carrying the merged cross-kernel cycle ancestry so
        // `--remember session`/`character`, reviewer resolution, and downstream
        // hooks see the complete chain.
        let gate_caller = {
            let performer = self
                .kernel_db()
                .lock()
                .get_context(ctx)
                .ok()
                .flatten()
                .and_then(|row| row.performer);
            let inv = match performer {
                Some(actor_id) if actor_id != cycle_inv.actor_id => crate::invocation::Invocation {
                    actor_id,
                    ..cycle_inv
                },
                _ => cycle_inv,
            };
            KjCaller {
                inv,
                ..caller.clone()
            }
        };
        let gate_config = super::gate_policy::load_config(self.kernel().vfs(), self.kernel_db()).await;
        let (policy_override, uncovered_allow) = match &gate_config {
            Ok(config) => {
                let performer = {
                    let db = self.kernel_db().lock();
                    super::gate_policy::performer_of(&db, Some(ctx))
                };
                let performer = match performer {
                    Ok(performer) => performer,
                    Err(reason) => {
                        return KjResult::ok_with_data(
                            reason.clone(),
                            serde_json::json!({
                                "verdict": "unavailable",
                                "ask_id": null,
                                "reason": reason,
                            }),
                        );
                    }
                };
                (
                    config.tool_tier(performer.as_ref(), instance, tool),
                    config.allows_uncovered(performer.as_ref()),
                )
            }
            Err(e) => {
                let reason = e.to_string();
                return KjResult::ok_with_data(
                    reason.clone(),
                    serde_json::json!({
                        "verdict": "unavailable",
                        "ask_id": null,
                        "reason": reason,
                    }),
                );
            }
        };
        let decision = crate::council::tool_action::classify_tool_call(
            crate::council::tool_action::ToolCallInput {
                instance: instance.to_string(),
                tool: tool.to_string(),
                canonical_args: canonical_args.clone(),
                destination: Some(format!("{instance}.{tool}")),
                annotations: None,
                source: crate::council::tool_action::ToolCallSource::AcpSidecar,
                preview: None,
                sidecar_read_only: false,
            },
            policy_override,
            uncovered_allow,
        );
        let judged_action = match decision {
            crate::council::tool_action::PreDispatchDecision::Deny { reason } => {
                return KjResult::ok_with_data(
                    format!("denied: {reason}"),
                    serde_json::json!({
                        "verdict": "denied",
                        "ask_id": null,
                        "reason": reason,
                    }),
                );
            }
            crate::council::tool_action::PreDispatchDecision::AllowStatic => {
                let learned_deny = {
                    let db = self.kernel_db().lock();
                    crate::council::tool_action::learned_tool_deny(
                        &db, &gate_caller, instance, tool, &canonical_args,
                    )
                };
                match learned_deny {
                    Ok(Some(reason)) => {
                        return KjResult::ok_with_data(
                            format!("denied: {reason}"),
                            serde_json::json!({
                                "verdict": "denied",
                                "ask_id": null,
                                "reason": reason,
                            }),
                        );
                    }
                    Err(reason) => {
                        return KjResult::ok_with_data(
                            reason.clone(),
                            serde_json::json!({
                                "verdict": "unavailable",
                                "ask_id": null,
                                "reason": reason,
                            }),
                        );
                    }
                    Ok(None) => {
                        return KjResult::ok_with_data(
                            "allowed: pre-dispatch policy".to_string(),
                            serde_json::json!({
                                "verdict": "allowed",
                                "ask_id": null,
                                "reason": "allowed by pre-dispatch policy",
                            }),
                        );
                    }
                }
            }
            crate::council::tool_action::PreDispatchDecision::AllowAdvisory(sub) => {
                crate::council::tool_action::JudgedAction::ToolCall(sub)
            }
            crate::council::tool_action::PreDispatchDecision::ConsultSync(action) => action,
        };
        let authorized_label = format!("{instance}.{tool}");
        let rendered = format!("{instance}.{tool} {canonical_args}");
        let spec = super::gate::GateSpec {
            publishes_pair: false,
            tool_call: None,
            origin: approval_ledger::types::Origin::Hook,
            instance: instance.to_string(),
            tool: tool.to_string(),
            hook_id: Some(format!("{instance}-acp")),
            description: description.to_string(),
            authorized_label,
            statements: vec![super::gate::GatedStatement {
                rendered,
                statement_kind: "hook".to_string(),
                vars: vec![],
                source_index: None,
            }],
            exec_source: None,
            exec_stdin: None,
            planned: vec![],
        };
        let force_human = policy_override == Some(super::gate_policy::ConfigTierOverride::Ask);
        // Explicit `gate.toml` `ask` stays firm and goes to a human, never a guardian.
        let council = if force_human {
            None
        } else {
            match crate::council::gate::consult_action(
                self.kernel(),
                &gate_caller,
                &spec,
                Some(&judged_action),
                &gate_config,
            )
            .await
            {
                Ok(council) => council,
                Err(reason) => {
                    return KjResult::ok_with_data(
                        reason.clone(),
                        serde_json::json!({
                            "verdict": "unavailable",
                            "ask_id": null,
                            "reason": reason,
                        }),
                    );
                }
            }
        };
        let outcome = super::gate::run_gate_recorded_ex(
            self.kernel(),
            &gate_caller,
            spec,
            self.kernel().ledger_flows(),
            &gate_config,
            council,
            force_human,
            &|_, _| Ok(()),
        )
        .await;
        let verdict = match outcome.verdict {
            super::gate::GateVerdict::Allowed => "allowed",
            super::gate::GateVerdict::Denied => "denied",
            super::gate::GateVerdict::Pending => "pending",
            super::gate::GateVerdict::Unavailable => "unavailable",
        };
        let ask_id = outcome.ask.as_ref().map(|a| a.request_id.clone());
        KjResult::ok_with_data(
            format!("{verdict}: {}", outcome.reason),
            serde_json::json!({
                "verdict": verdict,
                "ask_id": ask_id,
                "reason": outcome.reason,
            }),
        )
    }

    fn session_abandon_ask(&self, ask_id: &str, caller: &KjCaller) -> KjResult {
        let ctx = match self.require_sidecar_caller(caller, "abandon-ask") {
            Ok(ctx) => ctx,
            Err(e) => return e,
        };
        let abandoned = {
            let db = self.kernel_db().lock();
            let conn = db.conn_for_ledger();
            let row = match approval_ledger::ask::get_approval(conn, ask_id) {
                Ok(Some(row)) => row,
                Ok(None) => return KjResult::Err(format!("kj session abandon-ask: no ask with id '{ask_id}'")),
                Err(e) => return KjResult::Err(format!("kj session abandon-ask: {e}")),
            };
            if row.context_id != ctx.as_bytes() {
                return KjResult::Err(format!("kj session abandon-ask: ask '{ask_id}' does not belong to context {}", ctx.short()));
            }
            if row.origin != approval_ledger::types::Origin::Hook {
                return KjResult::Err(format!("kj session abandon-ask: ask '{ask_id}' is not a hook ask"));
            }
            if matches!(
                row.status,
                approval_ledger::types::ApprovalStatus::Pending
                    | approval_ledger::types::ApprovalStatus::Claimed
            ) {
                if let Err(e) = approval_ledger::decide::abandon(conn, ask_id, Some("sidecar turn ended")) {
                    return KjResult::Err(format!("kj session abandon-ask: {e}"));
                }
                true
            } else {
                false
            }
        };
        if abandoned {
            super::gate::announce_ledger_change(self.kernel_db(), self.kernel().ledger_flows());
        }
        KjResult::ok_with_data(
            if abandoned { format!("abandoned ask {ask_id}") } else { format!("ask {ask_id} was already resolved") },
            serde_json::json!({ "abandoned": abandoned }),
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn session_attach(
        &self,
        agent: &str,
        session: &str,
        subagent: &str,
        subagent_type: Option<&str>,
        character: Option<&str>,
        cwd: Option<&str>,
        host: Option<&str>,
        label: Option<&str>,
        caller: &KjCaller,
    ) -> Result<Attached, String> {
        if agent.is_empty() || session.is_empty() {
            return Err("--agent and --session must not be empty".into());
        }
        if let Some(raw_label) = label
            && raw_label.trim().is_empty()
        {
            return Err("--label must not be empty".into());
        }
        let caller_ctx = caller.inv.context_id.ok_or("the caller has no current context to place the session under")?;
        // Takes the database lock itself, so it is read before the block below.
        // Fail closed on DB/keyring errors instead of treating them as unrestricted.
        let bootstrap = self
            .enrolled_bootstrap_checked(caller)
            .map_err(|e| format!("could not verify enrollment: {e}"))?;

        let owner_user_key = self
            .kernel()
            .session_holds_user_key(caller.inv.session_id)
            .then_some(caller.inv.principal_id);
        let (existing, placement) = {
            let db = self.kernel_db().lock();
            let own_scope = self.session_own_scope(&db, caller, bootstrap.as_ref())?;
            let existing = db.get_agent_session(agent, session, subagent).map_err(|e| e.to_string())?;
            // Live or dead, another's binding (or a hidden isolated/private binding
            // without verified OwnerUserKey) is neither returned nor replaced —
            // even for a live root person.
            if let Some(row) = &existing {
                if let Some(scope) = own_scope.as_ref()
                    && !scope.allows(&db, row.context_id)?
                {
                    return Err("this session is bound to a context that is not your own seat; \
                                nothing was changed. Attach with your own session id"
                        .into());
                }
                if !caller.privileged {
                    if let Some(iso_owner) = db
                        .isolated_context_owner(row.context_id)
                        .map_err(|e| e.to_string())?
                        && owner_user_key != Some(iso_owner)
                    {
                        return Err("this session is bound to a context that is not your own seat; \
                                    nothing was changed. Attach with your own session id"
                            .into());
                    }
                    if owner_user_key.is_none()
                        && let Some(ctx_row) = db.get_context(row.context_id).map_err(|e| e.to_string())?
                        && let Some(lbl) = ctx_row.label.as_deref()
                        && self.kernel().is_private_label(lbl)
                    {
                        return Err("this session is bound to a context that is not your own seat; \
                                    nothing was changed. Attach with your own session id"
                            .into());
                    }
                }
            }
            if let Some(row) = &existing
                && let Some(ctx) = db.get_context(row.context_id).map_err(|e| e.to_string())?
                && is_live(&ctx)
            {
                let current_label = ctx.label.clone().unwrap_or_else(|| row.context_id.short());
                if let Some(want) = label
                    && ctx.label.as_deref() != Some(want)
                {
                    return Err(format!(
                        "session is already bound to context '{current_label}' ({}); cannot reattach with --label '{want}'",
                        row.context_id.short()
                    ));
                }
                if subagent.is_empty()
                    && let Some(owner) = bootstrap.as_ref().map(|b| b.owner).or_else(|| db.live_lineage_root(row.context_id).ok().flatten())
                {
                    if let Ok(Some(lru_ctx)) = db.get_agent_session_lru(caller.inv.principal_id, owner, agent, session)
                        && lru_ctx == row.context_id
                    {
                        match db.upsert_agent_session_lru(
                            caller.inv.principal_id,
                            owner,
                            agent,
                            session,
                            row.context_id,
                            now_millis() as i64,
                            KernelDb::AGENT_SESSION_LRU_CAP,
                        ) {
                            Ok(evicted) if !evicted.is_empty() => {
                                tracing::info!(agent, session, count = evicted.len(), "pruned least-recently-used agent session bindings");
                            }
                            Ok(_) => {}
                            Err(e) => tracing::warn!(agent, session, error = %e, "could not refresh agent_session_lru"),
                        }
                    }
                }
                return Ok(Attached {
                    context: row.context_id,
                    label: current_label,
                    created: false,
                    previous: None,
                    parent: ctx.forked_from,
                    supervisor: db.supervisor_of(row.context_id).map_err(|e| e.to_string())?,
                    cwd_refused: None,
                    create_lifecycle: create_lifecycle_report(&db, row.context_id)?,
                });
            }
            if let Some(want) = label
                && let Some(other) = db.find_context_by_label(want).map_err(|e| e.to_string())?
                && is_live(&other)
            {
                // Do not reveal the holding context's short id on collision.
                return Err(format!("label '{want}' is already in use"));
            }
            let placement = if subagent.is_empty() {
                place_session(&db, agent, session, cwd, character, label, caller, caller_ctx)?
            } else {
                place_subagent(&db, agent, session, subagent, subagent_type, character, label, caller, caller_ctx)?
            };
            (existing, placement)
        };
        // A session's placement comes from its performer's rc.toml, read
        // now; a subagent's from its session's stored placement, so a later
        // rc.toml edit never splits a session.
        // Resolved once: the create's transaction refuses if the name or the
        // directory no longer match what the placement was read for.
        let (performer, rc_dir) = {
            let db = self.kernel_db().lock();
            let sheet = db
                .get_character_by_name(&placement.character)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("no character named '{}'", placement.character))?;
            (sheet.principal_id, crate::rc::performer_rc_dir(&sheet)?)
        };
        let client = match placement.inherited {
            Some(placement) => placement == ContextPlacement::Client,
            None => crate::rc::rc_toml::session_placement(self, &rc_dir).await? == SessionPlacement::Client,
        };

        let row = |context| AgentSessionRow {
            agent: agent.to_string(),
            session_id: session.to_string(),
            subagent_id: subagent.to_string(),
            subagent_type: subagent_type.map(str::to_owned),
            context_id: context,
            created_at: now_millis() as i64,
        };
        // A client-driven context is bound in the transaction that inserts it;
        // `context_create_for_session` replaces the placeholder id and records
        // the exact `ContextId` committed by this invocation.
        let client_session = client.then(|| ClientSession { binding: row(ContextId::nil()), performer, rc_dir: rc_dir.clone() });
        let mut committed = None;
        let result = self
            .context_create_for_session(
                Some(&placement.label),
                Some(&placement.parent.to_hex()),
                placement.supervisor.map(|s| s.to_hex()).as_deref(),
                &placement.character,
                cwd.is_some(),
                ContextConfigArgs::with_cwd(cwd.map(str::to_owned)),
                client_session.as_ref(),
                caller,
                &mut committed,
            )
            .await;
        let KjResult::Ok { data: Some(data), .. } = &result else {
            let db = self.kernel_db().lock();
            return Err(after_failed_create(&db, client, committed, existing.as_ref(), &row(ContextId::nil()), result.message()));
        };
        let context = data["context_id"]
            .as_str()
            .and_then(|id| ContextId::parse(id).ok())
            .ok_or("kj context create returned no context_id")?;
        let cwd_refused = data["cwd_refused"].as_str().map(str::to_owned);

        let db = self.kernel_db().lock();
        if !client {
            db.upsert_agent_session(&row(context))
                .map_err(|e| format!("context '{}' ({}) was created, but binding it failed: {e}", placement.label, context.short()))?;
        }
        if subagent.is_empty()
            && let Some(owner) = bootstrap.as_ref().map(|b| b.owner).or_else(|| db.live_lineage_root(context).ok().flatten())
        {
            match db.upsert_agent_session_lru(
                caller.inv.principal_id,
                owner,
                agent,
                session,
                context,
                now_millis() as i64,
                KernelDb::AGENT_SESSION_LRU_CAP,
            ) {
                Ok(evicted) if !evicted.is_empty() => {
                    tracing::info!(
                        agent,
                        session,
                        evicted = ?evicted,
                        "pruned least-recently-used agent session bindings"
                    );
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(agent, session, error = %e, "could not record agent_session_lru entry");
                }
            }
        }
        if let Some(host) = host.filter(|h| !h.is_empty()) {
            db.set_origin_host(context, Some(host)).map_err(|e| {
                format!("context '{}' ({}) was created and bound, but recording its origin host failed: {e}", placement.label, context.short())
            })?;
        }
        Ok(Attached {
            context,
            label: placement.label,
            created: true,
            previous: existing.map(|row| row.context_id),
            parent: Some(placement.parent),
            supervisor: Some(placement.supervisor.unwrap_or(placement.supervisor_ctx)),
            cwd_refused,
            create_lifecycle: create_lifecycle_report(&db, context)?,
        })
    }

    /// Which bindings a caller is restricted to: `None` only for privileged rc
    /// callers and live root persons (not on a non-user key). An enrolled key
    /// at a root console is restricted to its own seat under its owner; a
    /// non-root `House` caller sees bindings within its `live_lineage_root`; a
    /// non-root `Supervise` caller sees its governed supervisor subtree (plus
    /// own performer); other non-root agents see only contexts they perform
    /// under their lineage root. `private-*` and `isolated-*` filtering still
    /// runs unconditionally in [`Self::readable_bindings`].
    fn session_own_scope(
        &self,
        db: &KernelDb,
        caller: &KjCaller,
        bootstrap: Option<&super::EnrolledBootstrap>,
    ) -> Result<Option<OwnBindingScope>, String> {
        if let Some(b) = bootstrap {
            return Ok(Some(OwnBindingScope::OwnPerformer {
                agent: b.agent,
                owner: Some(b.owner),
            }));
        }
        if caller.privileged {
            return Ok(None);
        }
        let is_live_root = !self.kernel().session_holds_other_key(caller.inv.session_id)
            && db
                .get_character(caller.inv.actor_id)
                .map_err(|e| e.to_string())?
                .is_some_and(|c| c.is_live_root());
        if is_live_root {
            return Ok(Some(OwnBindingScope::LineageHouse {
                owner: caller.inv.actor_id,
            }));
        }
        let owner = match caller.inv.context_id {
            Some(ctx) => db.live_lineage_root(ctx).map_err(|e| e.to_string())?,
            None => None,
        };
        if let Some(caller_ctx) = caller.inv.context_id {
            let holds_auth = db
                .get_context(caller_ctx)
                .map_err(|e| e.to_string())?
                .is_some_and(|row| row.performer == Some(caller.inv.actor_id))
                || (owner == Some(caller.inv.principal_id)
                    && self.kernel().session_acts_as_owner(caller.inv.session_id));
            if holds_auth
                && let Some(binding) = db.get_context_binding(caller_ctx).map_err(|e| e.to_string())?
            {
                if binding.allows(&crate::mcp::Capability::House)
                    && let Some(owner) = owner
                {
                    return Ok(Some(OwnBindingScope::LineageHouse { owner }));
                }
                if binding.allows(&crate::mcp::Capability::Supervise) {
                    return Ok(Some(OwnBindingScope::SupervisedSubtree {
                        agent: caller.inv.actor_id,
                        caller_ctx,
                        owner,
                    }));
                }
            }
        }
        Ok(Some(OwnBindingScope::OwnPerformer {
            agent: caller.inv.actor_id,
            owner,
        }))
    }

    /// The bindings `caller` may read. Fails closed on any DB error.
    /// `private-*` contexts are hidden unless `include_private` is true
    /// (verified `OwnerUserKey` only). Isolated contexts are hidden from
    /// non-owners.
    fn readable_bindings(
        &self,
        db: &KernelDb,
        agent: Option<&str>,
        own_scope: Option<&OwnBindingScope>,
        owner_user_key: Option<kaijutsu_types::PrincipalId>,
        include_private: bool,
    ) -> Result<Vec<AgentSessionRow>, String> {
        let rows = db.list_agent_sessions(agent).map_err(|e| e.to_string())?;
        let mut visible = Vec::with_capacity(rows.len());
        for row in rows {
            if let Some(scope) = own_scope
                && !scope.allows(db, row.context_id)?
            {
                continue;
            }
            if let Some(owner) = db
                .isolated_context_owner(row.context_id)
                .map_err(|e| e.to_string())?
                && owner_user_key != Some(owner)
            {
                continue;
            }
            if !include_private
                && let Some(ctx) = db.get_context(row.context_id).map_err(|e| e.to_string())?
                && let Some(label) = ctx.label.as_deref()
                && self.kernel().is_private_label(label)
            {
                continue;
            }
            visible.push(row);
        }
        Ok(visible)
    }

    fn session_list(&self, agent: Option<&str>, all: bool, caller: &KjCaller) -> KjResult {
        let is_user_key = self.kernel().session_holds_user_key(caller.inv.session_id);
        if all && !is_user_key {
            return KjResult::Err(
                "kj session list --all: requires the person's verified user key; agents cannot list private contexts"
                    .to_string(),
            );
        }
        let owner_user_key = is_user_key.then_some(caller.inv.principal_id);
        let bootstrap = match self.enrolled_bootstrap_checked(caller) {
            Ok(b) => b,
            Err(e) => return KjResult::Err(format!("kj session list: could not verify enrollment: {e}")),
        };
        let db = self.kernel_db().lock();
        let own_scope = match self.session_own_scope(&db, caller, bootstrap.as_ref()) {
            Ok(scope) => scope,
            Err(e) => return KjResult::Err(format!("kj session list: {e}")),
        };
        let rows = match self.readable_bindings(&db, agent, own_scope.as_ref(), owner_user_key, all) {
            Ok(rows) => rows,
            Err(e) => return KjResult::Err(format!("kj session list: {e}")),
        };
        if rows.is_empty() {
            return KjResult::ok_with_data("no sessions", serde_json::json!([]));
        }
        // A session's row first, then its subagents, in binding order.
        let has_top = |r: &AgentSessionRow| rows.iter().any(|t| t.is_top_level() && t.agent == r.agent && t.session_id == r.session_id);
        let mut order: Vec<&AgentSessionRow> = Vec::with_capacity(rows.len());
        for top in rows.iter().filter(|r| r.is_top_level()) {
            order.push(top);
            order.extend(rows.iter().filter(|r| !r.is_top_level() && r.agent == top.agent && r.session_id == top.session_id));
        }
        order.extend(rows.iter().filter(|r| !r.is_top_level() && !has_top(r)));
        let mut lines = Vec::new();
        let mut data = Vec::new();
        for row in order {
            let (info, line) = binding_info(&db, row);
            lines.push(if row.is_top_level() { line } else { format!("  {line}") });
            data.push(info);
        }
        KjResult::ok_with_data(lines.join("\n"), serde_json::Value::Array(data))
    }

    fn session_show(&self, target: &str, caller: &KjCaller) -> KjResult {
        let owner_user_key = self
            .kernel()
            .session_holds_user_key(caller.inv.session_id)
            .then_some(caller.inv.principal_id);
        let bootstrap = match self.enrolled_bootstrap_checked(caller) {
            Ok(b) => b,
            Err(e) => return KjResult::Err(format!("kj session show: could not verify enrollment: {e}")),
        };
        let db = self.kernel_db().lock();
        let own_scope = match self.session_own_scope(&db, caller, bootstrap.as_ref()) {
            Ok(scope) => scope,
            Err(e) => return KjResult::Err(format!("kj session show: {e}")),
        };
        let rows = match self.readable_bindings(&db, None, own_scope.as_ref(), owner_user_key, owner_user_key.is_some()) {
            Ok(rows) => rows,
            Err(e) => return KjResult::Err(format!("kj session show: {e}")),
        };
        // `agent/session[/subagent]`, the key `kj session list` prints.
        if let Some((agent, rest)) = target.split_once('/') {
            let (session, subagent) = rest.split_once('/').unwrap_or((rest, ""));
            if let Some(row) = rows.iter().find(|r| r.agent == agent && r.session_id == session && r.subagent_id == subagent) {
                return self.render_binding(&db, &rows, row.clone());
            }
        }
        let by_id: Vec<&AgentSessionRow> = rows.iter().filter(|r| r.session_id == target && r.is_top_level()).collect();
        let row = match by_id.as_slice() {
            [one] => (*one).clone(),
            [] => {
                // Never query `agent_session_of_context` outside the already
                // `readable_bindings`-filtered `rows`, and return a uniform
                // error whether missing, unbound, or hidden.
                let Some(row) = refs::resolve_context_arg(Some(target), caller, &db)
                    .ok()
                    .and_then(|context| rows.iter().find(|r| r.context_id == context))
                else {
                    return KjResult::Err(format!("kj session show: no binding for '{target}'"));
                };
                row.clone()
            }
            many => {
                let agents: Vec<&str> = many.iter().map(|r| r.agent.as_str()).collect();
                return KjResult::Err(format!(
                    "kj session show: session id '{target}' is bound under several agents ({}); name its context instead",
                    agents.join(", ")
                ));
            }
        };
        self.render_binding(&db, &rows, row)
    }

    /// A binding with, for a top-level session, its subagents' bindings.
    fn render_binding(&self, db: &KernelDb, rows: &[AgentSessionRow], row: AgentSessionRow) -> KjResult {
        let (mut info, mut text) = binding_info(db, &row);
        if row.is_top_level() {
            let mut subagents = Vec::new();
            for child in rows.iter().filter(|r| !r.is_top_level() && r.agent == row.agent && r.session_id == row.session_id) {
                let (child_info, line) = binding_info(db, child);
                text.push_str(&format!("\n  {line}"));
                subagents.push(child_info);
            }
            info["subagents"] = serde_json::Value::Array(subagents);
        }
        KjResult::ok_with_data(text, info)
    }
}

/// Which context bindings an enrolled key or non-root agent may see/attach.
enum OwnBindingScope {
    OwnPerformer {
        agent: kaijutsu_types::PrincipalId,
        owner: Option<kaijutsu_types::PrincipalId>,
    },
    SupervisedSubtree {
        agent: kaijutsu_types::PrincipalId,
        caller_ctx: ContextId,
        owner: Option<kaijutsu_types::PrincipalId>,
    },
    LineageHouse {
        owner: kaijutsu_types::PrincipalId,
    },
}

/// True when `target` is `caller_ctx` or descends from `caller_ctx` along
/// `contexts.senpai_ctx`. Fails closed on any DB error or supervisor cycle.
fn in_supervisor_subtree(
    db: &KernelDb,
    caller_ctx: ContextId,
    target: ContextId,
) -> Result<bool, String> {
    if target == caller_ctx {
        return Ok(true);
    }
    let mut visited = std::collections::HashSet::from([target]);
    let mut at = db.supervisor_of(target).map_err(|e| e.to_string())?;
    while let Some(sup) = at {
        if sup == caller_ctx {
            return Ok(true);
        }
        if !visited.insert(sup) {
            return Err(format!("context {} is in a supervisor cycle", target.short()));
        }
        at = db.supervisor_of(sup).map_err(|e| e.to_string())?;
    }
    Ok(false)
}

impl OwnBindingScope {
    fn allows(&self, db: &KernelDb, context: ContextId) -> Result<bool, String> {
        let same_owner = |owner: Option<kaijutsu_types::PrincipalId>| -> Result<bool, String> {
            match owner {
                Some(owner) => Ok(db.live_lineage_root(context).map_err(|e| e.to_string())? == Some(owner)),
                None => Ok(true),
            }
        };
        match *self {
            Self::OwnPerformer { agent, owner } => {
                let same_performer = db
                    .get_context(context)
                    .map_err(|e| e.to_string())?
                    .is_some_and(|row| row.performer == Some(agent));
                if !same_performer {
                    return Ok(false);
                }
                same_owner(owner)
            }
            Self::SupervisedSubtree { agent, caller_ctx, owner } => {
                if !same_owner(owner)? {
                    return Ok(false);
                }
                if in_supervisor_subtree(db, caller_ctx, context)? {
                    return Ok(true);
                }
                Ok(db
                    .get_context(context)
                    .map_err(|e| e.to_string())?
                    .is_some_and(|row| row.performer == Some(agent)))
            }
            Self::LineageHouse { owner } => {
                Ok(db.live_lineage_root(context).map_err(|e| e.to_string())? == Some(owner))
            }
        }
    }
}

/// One binding as `.data` and as a line of text.
fn binding_info(db: &KernelDb, row: &AgentSessionRow) -> (serde_json::Value, String) {
    let ctx = db.get_context(row.context_id).ok().flatten();
    let label = ctx.as_ref().and_then(|c| c.label.clone()).unwrap_or_else(|| row.context_id.short());
    let state = ctx.as_ref().map_or("missing", state_name);
    let live = ctx.as_ref().is_some_and(is_live);
    let subagent = (!row.is_top_level()).then(|| row.subagent_id.clone());
    let who = match &subagent {
        None => format!("{}/{}", row.agent, row.session_id),
        Some(id) => format!("{}/{}/{id}", row.agent, row.session_id),
    };
    let info = serde_json::json!({
        "agent": row.agent,
        "session_id": row.session_id,
        "subagent_id": subagent,
        "subagent_type": row.subagent_type,
        "context_id": row.context_id.to_hex(),
        "label": label,
        "state": state,
        "live": live,
        "created_at": row.created_at,
    });
    (info, format!("{who} -> {label} ({}) {state}", row.context_id.short()))
}

fn attached_result(agent: &str, session: &str, a: &Attached, mirrored: Option<kaijutsu_types::SourcePos>) -> KjResult {
    let mut msg = if a.created {
        format!("created context '{}' ({}) for {agent} session {session}", a.label, a.context.short())
    } else {
        format!("attached to context '{}' ({}) for {agent} session {session}", a.label, a.context.short())
    };
    if let Some(previous) = a.previous {
        msg.push_str(&format!("; replaces {}", previous.short()));
    }
    if let Some(refused) = &a.cwd_refused {
        msg.push_str(&format!("\n{refused}; created without it"));
    }
    if let Some(lifecycle) = &a.create_lifecycle {
        let outcome = lifecycle["outcome"].as_str().unwrap_or("unknown");
        let failed: Vec<&str> = lifecycle["failed_scripts"].as_array().into_iter().flatten().filter_map(|s| s.as_str()).collect();
        msg.push_str(&format!("\nits rc create lifecycle is {outcome}, so its grants may be partial"));
        if !failed.is_empty() {
            msg.push_str(&format!(" (failed: {})", failed.join(", ")));
        }
        match lifecycle["run_id"].as_str() {
            Some(run) => msg.push_str(&format!("; read it with `kj ledger runs '{run}'`")),
            None => msg.push_str("; no create run was recorded"),
        }
        // Nothing follows the refusals here, so the reply ends without one.
        msg.push_str(authority_denial_lines(lifecycle).trim_end_matches('\n'));
    }
    let mut data = a.data();
    data["mirrored"] = mirrored.map_or(serde_json::Value::Null, |at| serde_json::json!({"step": at.step, "part": at.part}));
    KjResult::ok_with_data(msg, data)
}

/// `base` when no live context holds it, else the first free `base-2`, `-3`, ...
fn free_label(db: &KernelDb, base: &str) -> Result<String, String> {
    first_free_label(db, base).map_err(|e| e.to_string())
}

/// The performer for a new context: `--character` (live, not a person), else
/// the caller's own character, which must not be a person either.
fn performer_name(db: &KernelDb, named: Option<&str>, caller: &KjCaller) -> Result<String, String> {
    if let Some(name) = named {
        let sheet = db
            .get_character_by_name(name)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no character named '{name}'; `kj character list` names the live ones"))?;
        if sheet.retired_at.is_some() {
            return Err(format!("character '{name}' is retired; choose a live character with `kj character list`"));
        }
        if sheet.root {
            return Err(format!(
                "{name} is a person (a root character), and a context a person performs runs no model; \
                 name a non-root character with --character"
            ));
        }
        return Ok(sheet.name);
    }
    let sheet = db
        .get_character(caller.inv.actor_id)
        .map_err(|e| e.to_string())?
        .ok_or("the caller has no character sheet; name the performer with --character")?;
    if sheet.root {
        return Err(format!(
            "{} is a person (a root character), and a context a person performs runs no model; \
             name the character that performs this session's context with --character <name>",
            sheet.name
        ));
    }
    Ok(sheet.name)
}

/// The MCP hub of the person whose root console `console` is, when their
/// sheet names one and it is live.
pub(super) fn live_hub_of_console(db: &KernelDb, console: ContextId) -> Result<Option<ContextId>, String> {
    if !db.is_root_console(console).map_err(|e| e.to_string())? {
        return Ok(None);
    }
    let Some(person) = db.get_context(console).map_err(|e| e.to_string())?.and_then(|row| row.performer) else {
        return Ok(None);
    };
    let Some(hub) = db.get_character(person).map_err(|e| e.to_string())?.and_then(|sheet| sheet.mcp_hub_ctx) else {
        return Ok(None);
    };
    Ok(db.get_context(hub).map_err(|e| e.to_string())?.filter(is_live).map(|_| hub))
}

#[allow(clippy::too_many_arguments)]
fn place_session(
    db: &KernelDb,
    agent: &str,
    session: &str,
    cwd: Option<&str>,
    character: Option<&str>,
    label_override: Option<&str>,
    caller: &KjCaller,
    caller_ctx: ContextId,
) -> Result<Placement, String> {
    let character = performer_name(db, character, caller)?;
    let hub = live_hub_of_console(db, caller_ctx)?;
    let (parent, supervisor, supervisor_ctx) = match hub {
        Some(hub) => (hub, Some(hub), hub),
        None => (caller_ctx, None, caller_ctx),
    };
    let label = match label_override {
        Some(want) => want.to_string(),
        None => free_label(db, &session_label(agent, session, cwd))?,
    };
    Ok(Placement { parent, supervisor, supervisor_ctx, label, character, inherited: None })
}

#[allow(clippy::too_many_arguments)]
fn place_subagent(
    db: &KernelDb,
    agent: &str,
    session: &str,
    subagent: &str,
    subagent_type: Option<&str>,
    character: Option<&str>,
    label_override: Option<&str>,
    caller: &KjCaller,
    caller_ctx: ContextId,
) -> Result<Placement, String> {
    let no_session = || {
        format!("{agent} session {session} has no live context; run `kj session attach --agent '{agent}' --session '{session}'` first")
    };
    let bound = db.get_agent_session(agent, session, "").map_err(|e| e.to_string())?.ok_or_else(no_session)?;
    let parent_row = db
        .get_context(bound.context_id)
        .map_err(|e| e.to_string())?
        .filter(is_live)
        .ok_or_else(no_session)?;
    let parent = parent_row.context_id;
    let character = match (character, parent_row.performer) {
        (None, Some(performer)) => db
            .get_character(performer)
            .map_err(|e| e.to_string())?
            .ok_or("the session's performer has no character sheet")?
            .name,
        _ => performer_name(db, character, caller)?,
    };
    let parent_label = parent_row.label.clone().unwrap_or_else(|| parent.short());
    let label = match label_override {
        Some(want) => want.to_string(),
        None => free_label(db, &subagent_label(&parent_label, subagent_type, subagent))?,
    };
    let supervisor = (caller_ctx != parent).then_some(parent);
    let inherited = Some(db.context_placement(parent).map_err(|e| e.to_string())?);
    Ok(Placement { parent, supervisor, supervisor_ctx: parent, label, character, inherited })
}

#[cfg(test)]
mod tests {
    use kaijutsu_types::{ContextId, PrincipalId};

    use super::{session_label, subagent_label};
    use crate::kernel_db::ContextPlacement;
    use crate::kj::test_helpers::*;
    use crate::kj::{KjCaller, KjDispatcher, KjResult};

    /// ann's root console (performed by ann, her `root_ctx`) and a caller who
    /// is ann there.
    fn console(d: &KjDispatcher) -> (ContextId, KjCaller) {
        let ann = test_reviewer_principal();
        let console = register_root_context(d);
        {
            let db = d.kernel_db().lock();
            db.assign_stand_in_character(console, ann).unwrap();
            db.set_character_root_ctx(ann, Some(console)).unwrap();
        }
        let base = caller_with_context(console);
        let caller = KjCaller { inv: crate::invocation::Invocation { principal_id: ann, actor_id: ann, ..base.inv.clone() }, ..base };
        (console, caller)
    }

    /// An MCP hub for ann's sheet, parented under her root console like production.
    fn hub(d: &KjDispatcher) -> ContextId {
        let ann = test_reviewer_principal();
        let db = d.kernel_db().lock();
        let console = db.root_console(ann).unwrap();
        drop(db);
        let hub = register_context(d, Some("mcp/ann"), console, ann);
        let db = d.kernel_db().lock();
        if let Some(console) = console {
            db.assign_test_review(hub, None, None).unwrap();
            db.conn_for_ledger()
                .execute("UPDATE contexts SET senpai_ctx = ?1 WHERE context_id = ?2", rusqlite::params![console.as_bytes(), hub.as_bytes()])
                .unwrap();
        }
        db.set_character_mcp_hub_ctx(ann, Some(hub)).unwrap();
        hub
    }

    fn data(result: &KjResult) -> serde_json::Value {
        match result {
            KjResult::Ok { data: Some(data), .. } => data.clone(),
            other => panic!("expected data: {other:?}"),
        }
    }

    fn id(value: &serde_json::Value) -> ContextId {
        ContextId::parse(value.as_str().unwrap_or_else(|| panic!("not an id: {value}"))).unwrap()
    }

    async fn attach(d: &KjDispatcher, caller: &KjCaller, extra: &[&str]) -> KjResult {
        let mut parts = vec!["session", "attach", "--agent", "claude-code", "--session", "sess-0001-abcd"];
        parts.extend_from_slice(extra);
        d.dispatch(&argv(&parts), caller).await
    }

    /// Archive or conclude through the verb, so the drift router follows.
    async fn end(d: &KjDispatcher, caller: &KjCaller, verb: &str, ctx: ContextId) {
        let caller = KjCaller { confirmed: true, ..caller.clone() };
        let result = d.dispatch(&argv(&["context", verb, &ctx.to_hex()]), &caller).await;
        assert!(result.is_ok(), "{}", result.message());
    }

    async fn attach_ok(d: &KjDispatcher, caller: &KjCaller, extra: &[&str]) -> serde_json::Value {
        let result = attach(d, caller, extra).await;
        assert!(result.is_ok(), "{}", result.message());
        data(&result)
    }

    const AS: &[&str] = &["--character", "kohai-tester"];

    #[tokio::test]
    async fn attach_creates_a_context_and_binds_it() {
        let d = test_dispatcher().await;
        let (console, caller) = console(&d);
        let reply = attach_ok(&d, &caller, AS).await;
        assert_eq!(reply["created"], true);
        assert_eq!(reply["label"], "cc-sess-0001-abcd");
        assert!(reply["previous_context"].is_null());
        let ctx = id(&reply["context_id"]);
        assert_eq!(id(&reply["parent"]), console);
        assert_eq!(id(&reply["supervisor"]), console);
        let db = d.kernel_db().lock();
        let row = db.get_agent_session("claude-code", "sess-0001-abcd", "").unwrap().unwrap();
        assert_eq!(row.context_id, ctx);
        assert_eq!(db.supervisor_of(ctx).unwrap(), Some(console));
        let performer = db.get_context(ctx).unwrap().unwrap().performer.unwrap();
        assert_eq!(db.get_character(performer).unwrap().unwrap().name, "kohai-tester");
    }

    /// Falsified by creating on every attach, or by reading liveness from the row alone.
    #[tokio::test]
    async fn attach_again_returns_the_live_context() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let first = attach_ok(&d, &caller, AS).await;
        let again = attach_ok(&d, &caller, AS).await;
        assert_eq!(again["created"], false);
        assert_eq!(again["context_id"], first["context_id"]);
        assert_eq!(again["label"], first["label"]);
        assert_eq!(again["parent"], first["parent"]);
        assert_eq!(again["supervisor"], first["supervisor"]);
        assert!(again["previous_context"].is_null());
        assert_eq!(d.kernel_db().lock().list_agent_sessions(None).unwrap().len(), 1);
    }

    /// Falsified by returning an archived or concluded context, or by
    /// leaving the row pointing at it.
    #[tokio::test]
    async fn a_dead_binding_is_replaced_never_resurrected() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let first = attach_ok(&d, &caller, AS).await;
        let first_id = id(&first["context_id"]);

        end(&d, &caller, "archive", first_id).await;
        let second = attach_ok(&d, &caller, AS).await;
        assert_eq!(second["created"], true);
        assert_eq!(id(&second["previous_context"]), first_id);
        let second_id = id(&second["context_id"]);
        assert_ne!(second_id, first_id);
        assert_eq!(second["label"], first["label"], "an archived context frees its label");

        end(&d, &caller, "conclude", second_id).await;
        let third = attach_ok(&d, &caller, AS).await;
        assert_eq!(third["created"], true);
        assert_eq!(id(&third["previous_context"]), second_id);
        assert_eq!(third["label"], "cc-sess-0001-abcd-2", "a concluded context keeps its label");
        let db = d.kernel_db().lock();
        assert_eq!(db.get_agent_session("claude-code", "sess-0001-abcd", "").unwrap().unwrap().context_id, id(&third["context_id"]));
        assert_eq!(db.list_agent_sessions(None).unwrap().len(), 1);
    }

    /// A create that commits its context and then fails (here a cancelled rc
    /// lifecycle) still binds it. Falsified by binding only on success: the
    /// retry then mints a second context for the same session.
    #[tokio::test]
    async fn a_create_that_fails_after_commit_still_binds() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let cancelled = KjCaller { cancel: tokio_util::sync::CancellationToken::new(), ..caller.clone() };
        cancelled.cancel.cancel();
        let failed = attach(&d, &cancelled, AS).await;
        assert!(!failed.is_ok(), "the cancelled create reports its failure");
        assert!(failed.message().contains("bound"), "the failure says the context is bound: {}", failed.message());
        let bound = d.kernel_db().lock().get_agent_session("claude-code", "sess-0001-abcd", "").unwrap();
        let bound = bound.expect("the committed context is bound").context_id;

        let retry = attach_ok(&d, &caller, AS).await;
        assert_eq!(retry["created"], false);
        assert_eq!(id(&retry["context_id"]), bound);
    }

    /// Falsified by dropping the dispatcher lock: the second create then
    /// finds the label taken, or both see no binding.
    #[tokio::test]
    async fn two_concurrent_attaches_make_one_context() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let (a, b) = tokio::join!(attach(&d, &caller, AS), attach(&d, &caller, AS));
        assert!(a.is_ok(), "{}", a.message());
        assert!(b.is_ok(), "{}", b.message());
        let (a, b) = (data(&a), data(&b));
        assert_eq!(a["context_id"], b["context_id"]);
        assert_eq!([&a, &b].iter().filter(|r| r["created"] == true).count(), 1);
        assert_eq!(d.kernel_db().lock().list_agent_sessions(None).unwrap().len(), 1);
        assert_eq!(d.kernel_db().lock().list_active_contexts().unwrap().iter().filter(|c| c.label.as_deref().is_some_and(|l| l.starts_with("cc-"))).count(), 1);
    }

    /// From a root console whose sheet names a live hub the hub is BOTH the
    /// parent (`forked_from`) AND the supervisor (`supervisor_ctx`).
    ///
    /// Falsified by reading the parent or supervisor from the caller's context only.
    #[tokio::test]
    async fn a_session_from_a_root_console_lands_under_the_hub() {
        let d = test_dispatcher().await;
        let (_console, caller) = console(&d);
        let hub = hub(&d);
        let reply = attach_ok(&d, &caller, AS).await;
        assert_eq!(id(&reply["parent"]), hub);
        assert_eq!(id(&reply["supervisor"]), hub);
        let ctx = id(&reply["context_id"]);
        let db = d.kernel_db().lock();
        assert_eq!(db.get_context(ctx).unwrap().unwrap().forked_from, Some(hub));
        assert_eq!(db.supervisor_of(ctx).unwrap(), Some(hub));
    }

    /// A hub that is archived is not placed under; the console is the parent.
    #[tokio::test]
    async fn a_dead_hub_is_not_placed_under() {
        let d = test_dispatcher().await;
        let (console, caller) = console(&d);
        let hub = hub(&d);
        end(&d, &caller, "conclude", hub).await;
        let reply = attach_ok(&d, &caller, AS).await;
        assert_eq!(id(&reply["parent"]), console);
    }

    /// A caller that is not a root console is both parent and supervisor.
    #[tokio::test]
    async fn a_session_from_another_context_hangs_under_that_context() {
        let d = test_dispatcher().await;
        let (_, ann) = console(&d);
        let _ = hub(&d);
        let seat = attach_ok(&d, &ann, &["--character", "kohai-tester"]).await;
        let seat = id(&seat["context_id"]);
        let performer = d.kernel_db().lock().get_context(seat).unwrap().unwrap().performer.unwrap();
        let base = caller_with_context(seat);
        let caller = KjCaller { privileged: true, inv: crate::invocation::Invocation { principal_id: performer, actor_id: performer, ..base.inv.clone() }, ..base };
        let reply = d
            .dispatch(&argv(&["session", "attach", "--agent", "codex", "--session", "other-1", "--character", "kohai-tester"]), &caller)
            .await;
        assert!(reply.is_ok(), "{}", reply.message());
        let reply = data(&reply);
        assert_eq!(id(&reply["parent"]), seat);
        assert_eq!(id(&reply["supervisor"]), seat);
        assert_eq!(reply["label"], "codex-other-1");
    }

    /// Falsified by letting a subagent attach with no session, or by
    /// accepting an archived one.
    #[tokio::test]
    async fn a_subagent_needs_a_live_session() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let refused = attach(&d, &caller, &["--subagent", "agent-1", "--type", "Explore"]).await;
        assert!(!refused.is_ok());
        assert!(refused.message().contains("has no live context"), "{}", refused.message());
        assert!(d.kernel_db().lock().list_agent_sessions(None).unwrap().is_empty());

        let session = attach_ok(&d, &caller, AS).await;
        end(&d, &caller, "archive", id(&session["context_id"])).await;
        let refused = attach(&d, &caller, &["--subagent", "agent-1"]).await;
        assert!(!refused.is_ok() && refused.message().contains("has no live context"), "{}", refused.message());
    }

    /// The child answers to the session's context, run from that context or
    /// from the console, and performs as the session does.
    #[tokio::test]
    async fn a_subagent_hangs_under_its_session() {
        let d = test_dispatcher().await;
        let (console, ann) = console(&d);
        let _ = hub(&d);
        let session = attach_ok(&d, &ann, AS).await;
        let session_ctx = id(&session["context_id"]);
        let performer = d.kernel_db().lock().get_context(session_ctx).unwrap().unwrap().performer.unwrap();
        let base = caller_with_context(session_ctx);
        let own = KjCaller { privileged: true, inv: crate::invocation::Invocation { principal_id: performer, actor_id: performer, ..base.inv.clone() }, ..base };

        let from_own = attach_ok(&d, &own, &["--subagent", "agent-aaaa-1111", "--type", "Explore"]).await;
        assert_eq!(from_own["created"], true);
        assert_eq!(id(&from_own["parent"]), session_ctx);
        assert_eq!(id(&from_own["supervisor"]), session_ctx);
        assert_eq!(from_own["label"], "cc-sess-0001-abcd-Explore-agent-aa");
        let child = id(&from_own["context_id"]);
        {
            let db = d.kernel_db().lock();
            assert_eq!(db.supervisor_of(child).unwrap(), Some(session_ctx));
            assert_eq!(db.get_context(child).unwrap().unwrap().performer, Some(performer));
            let row = db.get_agent_session("claude-code", "sess-0001-abcd", "agent-aaaa-1111").unwrap().unwrap();
            assert_eq!((row.context_id, row.subagent_type.as_deref()), (child, Some("Explore")));
        }

        let again = attach_ok(&d, &own, &["--subagent", "agent-aaaa-1111"]).await;
        assert_eq!((again["created"].as_bool(), &again["context_id"]), (Some(false), &from_own["context_id"]));

        let from_console = attach_ok(&d, &ann, &["--subagent", "agent-bbbb-2222"]).await;
        assert_eq!(id(&from_console["parent"]), session_ctx);
        assert_eq!(id(&from_console["supervisor"]), session_ctx, "the console is not the senpai of a subagent");
        assert_eq!(from_console["label"], "cc-sess-0001-abcd-agent-agent-bb");
        assert_ne!(console, session_ctx);
    }

    #[tokio::test]
    async fn a_person_must_name_the_performer() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let refused = attach(&d, &caller, &[]).await;
        assert!(!refused.is_ok() && refused.message().contains("--character"), "{}", refused.message());
        let person = attach(&d, &caller, &["--character", "ann"]).await;
        assert!(!person.is_ok() && person.message().contains("person"), "{}", person.message());
        let unknown = attach(&d, &caller, &["--character", "nobody-at-all"]).await;
        assert!(!unknown.is_ok() && unknown.message().contains("no character named"), "{}", unknown.message());
        assert!(d.kernel_db().lock().list_agent_sessions(None).unwrap().is_empty());
    }

    /// `session attach` creates through `context_create`, so a seat without
    /// `operator` cannot reach a banto that way; a live root character can.
    #[tokio::test]
    async fn attach_follows_the_supervisor_create_rule() {
        let d = test_dispatcher().await;
        let (console, ann) = console(&d);
        let mut sheet = |name: &str| crate::kernel_db::CharacterRow {
            rc_dir: Some("banto".into()),
            created_at: 1,
            ..character_row(kaijutsu_types::PrincipalId::new(), name)
        };
        d.kernel_db().lock().insert_character(&sheet("some-banto")).unwrap();
        let mut supervisor = crate::mcp::ContextToolBinding::new();
        supervisor.grant(crate::mcp::Capability::Supervise);
        let lead = register_context(&d, Some("lead"), Some(console), test_reviewer_principal());
        d.kernel_db().lock().upsert_context_binding(lead, &supervisor).unwrap();
        let mut seat = caller_with_context(lead);
        seat.inv.actor_id = kaijutsu_types::PrincipalId::new();
        seat.inv.principal_id = kaijutsu_types::PrincipalId::new();
        crate::kj::test_helpers::give_character(&d, &seat);
        let refused = attach(&d, &seat, &["--character", "some-banto"]).await;
        assert!(!refused.is_ok() && refused.message().contains("spawnable"), "{}", refused.message());
        assert!(d.kernel_db().lock().list_agent_sessions(None).unwrap().is_empty());
        let _ = &mut sheet;

        d.kernel_db().lock().upsert_context_binding(console, &supervisor).unwrap();
        let root = attach(&d, &ann, &["--character", "some-banto"]).await;
        assert!(!root.message().contains("spawnable"), "a live root is not narrowed: {}", root.message());
    }

    /// A non-root caller performs the new context itself.
    #[tokio::test]
    async fn a_character_caller_performs_by_default() {
        let d = test_dispatcher().await;
        let (_, ann) = console(&d);
        let seat = attach_ok(&d, &ann, AS).await;
        let seat = id(&seat["context_id"]);
        let performer = d.kernel_db().lock().get_context(seat).unwrap().unwrap().performer.unwrap();
        let base = caller_with_context(seat);
        let caller = KjCaller { privileged: true, inv: crate::invocation::Invocation { principal_id: performer, actor_id: performer, ..base.inv.clone() }, ..base };
        let reply = attach_ok_agent(&d, &caller, "codex").await;
        let child = id(&reply["context_id"]);
        assert_eq!(d.kernel_db().lock().get_context(child).unwrap().unwrap().performer, Some(performer));
    }

    async fn attach_ok_agent(d: &KjDispatcher, caller: &KjCaller, agent: &str) -> serde_json::Value {
        let result = d.dispatch(&argv(&["session", "attach", "--agent", agent, "--session", "x-1"]), caller).await;
        assert!(result.is_ok(), "{}", result.message());
        data(&result)
    }

    /// Falsified by using the label as is when a live context holds it.
    #[tokio::test]
    async fn a_label_a_live_context_holds_takes_a_suffix() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        register_context(&d, Some("cc-sess-0001-abcd"), None, PrincipalId::new());
        let reply = attach_ok(&d, &caller, AS).await;
        assert_eq!(reply["label"], "cc-sess-0001-abcd-2");
        register_context(&d, Some("cc-sess-0001-zzzz"), None, PrincipalId::new());
        register_context(&d, Some("cc-sess-0001-zzzz-2"), None, PrincipalId::new());
        let other = d
            .dispatch(&argv(&["session", "attach", "--agent", "claude-code", "--session", "sess-0001-zzzz", "--character", "kohai-tester"]), &caller)
            .await;
        assert_eq!(data(&other)["label"], "cc-sess-0001-zzzz-3");
    }

    /// A directory the kernel refuses is dropped, the context still made,
    /// and the label still takes the directory's name.
    #[tokio::test]
    async fn a_refused_cwd_creates_without_it_and_says_so() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let result = attach(&d, &caller, &["--character", "kohai-tester", "--cwd", "/no/such/place/proj"]).await;
        assert!(result.is_ok(), "{}", result.message());
        assert!(result.message().contains("created without it"), "{}", result.message());
        let reply = data(&result);
        assert!(reply["cwd_refused"].as_str().is_some_and(|r| r.contains("--cwd")), "{reply}");
        assert_eq!(reply["label"], "cc-proj-sess-000");
    }

    #[tokio::test]
    async fn host_is_stamped_on_creation_only() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let reply = attach_ok(&d, &caller, &["--character", "kohai-tester", "--host", "ember"]).await;
        let ctx = id(&reply["context_id"]);
        assert_eq!(d.kernel_db().lock().get_context(ctx).unwrap().unwrap().origin_host.as_deref(), Some("ember"));
        attach_ok(&d, &caller, &["--character", "kohai-tester", "--host", "elsewhere"]).await;
        assert_eq!(d.kernel_db().lock().get_context(ctx).unwrap().unwrap().origin_host.as_deref(), Some("ember"));
    }

    /// A session is an MCP session by its binding, a subagent's child too;
    /// a context merely under the hub is not.
    ///
    /// Falsified by reading `forked_from` against the hub pointer again.
    #[tokio::test]
    async fn a_bound_context_is_an_mcp_session_top_level_or_child() {
        let d = test_dispatcher().await;
        let (_, ann) = console(&d);
        let hub = hub(&d);
        let session = id(&attach_ok(&d, &ann, AS).await["context_id"]);
        let performer = d.kernel_db().lock().get_context(session).unwrap().unwrap().performer.unwrap();
        let base = caller_with_context(session);
        let own = KjCaller { privileged: true, inv: crate::invocation::Invocation { principal_id: performer, actor_id: performer, ..base.inv.clone() }, ..base };
        let child = id(&attach_ok(&d, &own, &["--subagent", "agent-1"]).await["context_id"]);
        let stray = register_context(&d, Some("under-the-hub"), Some(hub), PrincipalId::new());
        let db = d.kernel_db().lock();
        assert!(db.is_mcp_session(session).unwrap());
        assert!(db.is_mcp_session(child).unwrap(), "a subagent's context is a session's too");
        assert!(!db.is_mcp_session(stray).unwrap(), "a child of the hub that no binding names");
        assert!(db.context_facts(child).unwrap().is_mcp_session);
    }

    #[tokio::test]
    async fn list_and_show_report_bindings_with_their_state() {
        let d = test_dispatcher().await;
        let (_, ann) = console(&d);
        let session = attach_ok(&d, &ann, AS).await;
        let session_ctx = id(&session["context_id"]);
        let performer = d.kernel_db().lock().get_context(session_ctx).unwrap().unwrap().performer.unwrap();
        let base = caller_with_context(session_ctx);
        let own = KjCaller { privileged: true, inv: crate::invocation::Invocation { principal_id: performer, actor_id: performer, ..base.inv.clone() }, ..base };
        let child = attach_ok(&d, &own, &["--subagent", "agent-1", "--type", "Plan"]).await;
        end(&d, &ann, "archive", id(&child["context_id"])).await;

        let listed = d.dispatch(&argv(&["session", "list"]), &ann).await;
        assert!(listed.is_ok(), "{}", listed.message());
        let rows = data(&listed);
        let rows = rows.as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0]["subagent_id"].is_null() && rows[0]["live"] == true);
        assert_eq!((rows[1]["subagent_id"].as_str(), rows[1]["live"].as_bool(), rows[1]["state"].as_str()), (Some("agent-1"), Some(false), Some("archived")));
        let lines: Vec<&str> = listed.message().lines().collect();
        assert!(!lines[0].starts_with(' ') && lines[1].starts_with("  "), "{}", listed.message());
        let none = d.dispatch(&argv(&["session", "list", "--agent", "codex"]), &ann).await;
        assert_eq!(data(&none), serde_json::json!([]));

        let by_session = data(&d.dispatch(&argv(&["session", "show", "sess-0001-abcd"]), &ann).await);
        // The keys `list` prints are accepted as they are.
        let by_key = data(&d.dispatch(&argv(&["session", "show", "claude-code/sess-0001-abcd"]), &ann).await);
        assert_eq!(by_key["context_id"], session["context_id"]);
        let child_key = d.dispatch(&argv(&["session", "show", "claude-code/sess-0001-abcd/agent-1"]), &ann).await;
        assert!(child_key.is_ok(), "{}", child_key.message());
        assert_eq!(data(&child_key)["context_id"], child["context_id"]);
        let unknown = d.dispatch(&argv(&["session", "show", "claude-code/sess-0001-abcd/agent-nope"]), &ann).await;
        assert!(unknown.message().contains("no binding"), "{}", unknown.message());
        assert_eq!(by_session["context_id"], session["context_id"]);
        assert_eq!(by_session["subagents"].as_array().unwrap().len(), 1);
        let by_context = data(&d.dispatch(&argv(&["session", "show", &id(&child["context_id"]).to_hex()]), &ann).await);
        assert_eq!(by_context["subagent_id"], "agent-1");
        let missing = d.dispatch(&argv(&["session", "show", "nothing-here"]), &ann).await;
        assert!(!missing.is_ok());
    }

    // ── Client-driven sessions (`rc.toml` declares `[sessions] placement = "client"`) ──

    /// A dispatcher whose rc scripts can run `kj` and persist bindings.
    async fn rc_dispatcher() -> std::sync::Arc<KjDispatcher> {
        let d = std::sync::Arc::new(test_dispatcher().await);
        d.set_self_arc();
        d.kernel().broker().set_kj_dispatcher(&d).await;
        // Bindings persist to the kernel database, as in production.
        d.kernel().broker().set_db(d.kernel_db().clone()).await;
        d
    }

    const CLIENT_TOML: &str = "[sessions]\nplacement = \"client\"\n";

    /// A character `<dir>-tester` with a model and an `image` slot, performing
    /// under rc directory `<dir>`, whose create bucket records `KJ_PLACEMENT`
    /// and grants `exec` only when `kj binding profile` accepts a forged
    /// `native`. `rc_toml` is the directory's `rc.toml`, if any.
    async fn performer_under(d: &KjDispatcher, dir: &str, rc_toml: Option<&str>) -> (PrincipalId, String) {
        install_rc_script_file(d, &format!("/config/rc/{dir}/create/S10-record.kai"),
            "kj context set . --env \"SEEN_PLACEMENT=${KJ_PLACEMENT:-none}\"\nkj binding allow 'drift'\n").await;
        install_rc_script_file(d, &format!("/config/rc/{dir}/create/S20-forged.kai"),
            "KJ_PLACEMENT='native'\nif kj binding profile \"$KJ_PLACEMENT\"; then kj binding allow 'exec'; fi\n").await;
        if let Some(text) = rc_toml {
            install_rc_script_file(d, &format!("/config/rc/{dir}/rc.toml"), text).await;
        }
        let name = format!("{dir}-tester");
        let db = d.kernel_db().lock();
        let principal = PrincipalId::new();
        db.insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some(dir.into()),
            created_at: 1,
            ..character_row(principal, name.clone())
        }).unwrap();
        db.seed_test_slot_entries(principal, &[("model", "mock", "mock-model"), ("image", "mock", "mock-image")]).unwrap();
        (principal, name)
    }

    async fn attach_as(d: &KjDispatcher, caller: &KjCaller, name: &str, extra: &[&str]) -> KjResult {
        let mut parts = vec!["session", "attach", "--agent", "agy", "--session", "dual-0001", "--character", name];
        parts.extend_from_slice(extra);
        d.dispatch(&argv(&parts), caller).await
    }

    async fn attached_as(d: &KjDispatcher, caller: &KjCaller, name: &str, extra: &[&str]) -> serde_json::Value {
        let result = attach_as(d, caller, name, extra).await;
        assert!(result.is_ok(), "{}", result.message());
        data(&result)
    }

    fn roles(d: &KjDispatcher, ctx: ContextId) -> Vec<String> {
        let mut roles: Vec<String> = d.kernel_db().lock().list_context_slots(ctx).unwrap().into_iter().map(|s| s.role).collect();
        roles.sort();
        roles
    }

    fn env(d: &KjDispatcher, ctx: ContextId, key: &str) -> Option<String> {
        d.kernel_db().lock().get_context_env(ctx).unwrap().into_iter().find(|row| row.key == key).map(|row| row.value)
    }

    fn placement(d: &KjDispatcher, ctx: ContextId) -> ContextPlacement {
        d.kernel_db().lock().context_placement(ctx).unwrap()
    }

    fn privileged(caller: &KjCaller) -> KjCaller {
        KjCaller { privileged: true, ..caller.clone() }
    }

    /// One block in `ctx`, so a turn has an anchor.
    fn seed_block(d: &KjDispatcher, ctx: ContextId, author: PrincipalId) {
        // The rc lifecycle may have made the document already.
        let _ = d.block_store().create_document(ctx, crate::DocKind::Conversation, None);
        d.block_store().insert_block_as(ctx, None, d.block_store().last_block_id(ctx).as_ref(), kaijutsu_types::Role::User,
            kaijutsu_types::BlockKind::Text, "seed", kaijutsu_types::Status::Done, kaijutsu_types::ContentType::Plain,
            Some(author)).unwrap();
    }

    /// The client context of an attached `dual` session, with one block to
    /// anchor a turn after, and a console caller that may drive it.
    async fn client_session(d: &KjDispatcher) -> (ContextId, KjCaller, PrincipalId) {
        let (_, ann) = console(d);
        let (performer, name) = performer_under(d, "dual", Some(CLIENT_TOML)).await;
        let ctx = id(&attached_as(d, &ann, &name, &[]).await["context_id"]);
        seed_block(d, ctx, performer);
        (ctx, privileged(&ann), performer)
    }

    /// Falsified by copying `model` or `distill` into a session context, by
    /// storing no placement, or by not telling the scripts.
    #[tokio::test]
    async fn a_declared_session_is_client_placed_without_model_slots() {
        let d = rc_dispatcher().await;
        let (_, ann) = console(&d);
        let (_, name) = performer_under(&d, "dual", Some(CLIENT_TOML)).await;
        let reply = attached_as(&d, &ann, &name, &[]).await;
        let client = id(&reply["context_id"]);
        assert_eq!(placement(&d, client), ContextPlacement::Client);
        assert_eq!(roles(&d, client), vec!["image".to_string()], "no model or distill slot");
        assert_eq!(env(&d, client, "SEEN_PLACEMENT").as_deref(), Some("session"));
        assert_eq!(d.kernel_db().lock().get_agent_session("agy", "dual-0001", "").unwrap().unwrap().context_id, client);

        let native = d.dispatch(&argv(&["context", "create", &name, "--name", "dual-native"]), &privileged(&ann)).await;
        assert!(native.is_ok(), "{}", native.message());
        let native = id(&data(&native)["context_id"]);
        assert_eq!(placement(&d, native), ContextPlacement::Kernel);
        assert_eq!(roles(&d, native), vec!["distill".to_string(), "image".into(), "model".into()]);
        assert_eq!(env(&d, native, "SEEN_PLACEMENT").as_deref(), Some("none"));
    }

    /// The stored placement decides the profile. A script that forges
    /// `KJ_PLACEMENT=native` in a client context gets no native grant, while
    /// a native context of the same character does.
    ///
    /// Falsified by a profile check that reads the environment.
    #[tokio::test]
    async fn a_forged_placement_grants_nothing() {
        let d = rc_dispatcher().await;
        let (client, ann, _) = client_session(&d).await;
        let binding = d.kernel().broker().binding(&client).await.expect("bound");
        assert!(binding.has_authority("drift"), "the create bucket ran");
        assert!(!binding.has_authority("exec"), "a forged native profile granted exec");

        let native = d.dispatch(&argv(&["context", "create", "dual-tester", "--name", "dual-native"]), &ann).await;
        let native = id(&data(&native)["context_id"]);
        assert!(d.kernel().broker().binding(&native).await.expect("bound").has_authority("exec"));

        let in_client = KjCaller { privileged: true, ..caller_with_context(client) };
        let refused = d.dispatch(&argv(&["binding", "profile", "native"]), &in_client).await;
        assert!(!refused.is_ok(), "{}", refused.message());
        assert!(refused.message().contains("kj binding profile 'session'"), "names the fix: {}", refused.message());
        let fits = d.dispatch(&argv(&["binding", "profile", "session"]), &in_client).await;
        assert!(fits.is_ok(), "{}", fits.message());
        let in_native = KjCaller { privileged: true, ..caller_with_context(native) };
        assert!(!d.dispatch(&argv(&["binding", "profile", "session"]), &in_native).await.is_ok());
    }

    /// Falsified by reading a missing rc.toml, a non-file, or a bad
    /// declaration as kernel placement, or by creating before reading it.
    #[tokio::test]
    async fn a_bad_rc_toml_refuses_and_creates_nothing() {
        let d = rc_dispatcher().await;
        let (_, ann) = console(&d);
        let (_, bad) = performer_under(&d, "badtoml", Some("[sessions]\nplacement = \"native\"\n")).await;
        let refused = attach_as(&d, &ann, &bad, &[]).await;
        assert!(!refused.is_ok(), "{}", refused.message());
        assert!(refused.message().contains("/config/rc/badtoml/rc.toml"), "{}", refused.message());
        assert!(refused.message().contains("sessions.placement"), "{}", refused.message());

        // rc.toml is a directory: an I/O failure, not a missing file.
        let (_, odd) = performer_under(&d, "oddtoml", None).await;
        install_rc_script_file(&d, "/config/rc/oddtoml/rc.toml/inner", "x").await;
        let unreadable = attach_as(&d, &ann, &odd, &[]).await;
        assert!(!unreadable.is_ok(), "{}", unreadable.message());
        assert!(unreadable.message().contains("rc.toml"), "{}", unreadable.message());

        let db = d.kernel_db().lock();
        assert!(db.list_agent_sessions(None).unwrap().is_empty());
        assert!(db.find_context_by_label("agy-dual-0001").unwrap().is_none());
    }

    /// rc/mcp declares nothing, so its sessions keep their model slot, grants,
    /// and ping behavior. Falsified by placing an undeclared directory on the
    /// client.
    #[tokio::test]
    async fn an_undeclared_rc_directory_keeps_kernel_sessions() {
        let d = rc_dispatcher().await;
        let auth_root = tempfile::tempdir().unwrap();
        let bridge_dir = auth_root.path().join("bridge");
        std::fs::create_dir_all(&bridge_dir).unwrap();
        std::fs::write(
            bridge_dir.join("authority.toml"),
            crate::authority_seed::authority_template("mcp").expect("mcp authority template"),
        )
        .unwrap();
        d.kernel_db()
            .lock()
            .set_authority(std::sync::Arc::new(crate::authority::AuthorityService::with_root(auth_root.path())));
        let (_, ann) = console(&d);
        let mcp = PrincipalId::new();
        {
            let db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("mcp".into()),
                created_at: 1,
                ..character_row(mcp, "bridge")
            }).unwrap();
            db.seed_test_slot_entries(mcp, &[("model", "mock", "mock-model")]).unwrap();
        }
        let ctx = id(&attached_as(&d, &ann, "bridge", &[]).await["context_id"]);
        assert_eq!(placement(&d, ctx), ContextPlacement::Kernel);
        assert_eq!(roles(&d, ctx), vec!["distill".to_string(), "model".into()]);
        let binding = d.kernel().broker().binding(&ctx).await.expect("bound");
        assert!(binding.has_authority("operator") && binding.has_authority("house"), "the mcp loadout is unchanged");

        seed_block(&d, ctx, mcp);
        let mut requested = d.kernel().turn_flows().subscribe("turn.requested");
        let ping = d.dispatch(&argv(&["ping", &ctx.to_hex()]), &privileged(&ann)).await;
        assert!(ping.is_ok(), "{}", ping.message());
        assert!(data(&ping).get("client_driven").is_none());
        assert!(requested.try_recv().is_some(), "a ping wakes a kernel session");
    }

    /// Falsified by a create per attach, by a resurrected context, or by a
    /// replacement that is not client-placed.
    #[tokio::test]
    async fn a_client_session_reattaches_and_is_replaced_once() {
        let d = rc_dispatcher().await;
        let (_, ann) = console(&d);
        let (performer, name) = performer_under(&d, "dual", Some(CLIENT_TOML)).await;
        let first = attached_as(&d, &ann, &name, &[]).await;
        let again = attached_as(&d, &ann, &name, &[]).await;
        assert_eq!((again["created"].as_bool(), &again["context_id"]), (Some(false), &first["context_id"]));

        let first_id = id(&first["context_id"]);
        end(&d, &ann, "archive", first_id).await;
        let second = attached_as(&d, &ann, &name, &[]).await;
        assert_eq!(second["created"], true);
        assert_eq!(id(&second["previous_context"]), first_id);
        let second_id = id(&second["context_id"]);
        assert_eq!(placement(&d, second_id), ContextPlacement::Client);
        let db = d.kernel_db().lock();
        let performed: Vec<_> = db.list_all_contexts().unwrap().into_iter().filter(|c| c.performer == Some(performer)).collect();
        assert_eq!(performed.len(), 2, "one context, then exactly one replacement");
        assert_eq!(db.get_agent_session("agy", "dual-0001", "").unwrap().unwrap().context_id, second_id);
    }

    /// A subagent takes its session's stored placement, not the rc.toml of
    /// the moment, and a reattach keeps the session's context.
    ///
    /// Falsified by reading rc.toml for a subagent or on reattach.
    #[tokio::test]
    async fn subagents_inherit_the_session_placement_after_rc_changes() {
        let d = rc_dispatcher().await;
        let (_, ann) = console(&d);
        let (_, name) = performer_under(&d, "dual", Some(CLIENT_TOML)).await;
        let session = id(&attached_as(&d, &ann, &name, &[]).await["context_id"]);
        // The directory stops declaring client sessions, and then declares nonsense.
        install_rc_script_file(&d, "/config/rc/dual/rc.toml", "").await;
        let child = id(&attached_as(&d, &ann, &name, &["--subagent", "sub-1"]).await["context_id"]);
        assert_eq!(placement(&d, child), ContextPlacement::Client);
        assert_eq!(roles(&d, child), vec!["image".to_string()]);
        install_rc_script_file(&d, "/config/rc/dual/rc.toml", "[sessions]\nplacement = 7\n").await;
        let again = attached_as(&d, &ann, &name, &[]).await;
        assert_eq!((again["created"].as_bool(), id(&again["context_id"])), (Some(false), session));
        let child2 = id(&attached_as(&d, &ann, &name, &["--subagent", "sub-2"]).await["context_id"]);
        assert_eq!(placement(&d, child2), ContextPlacement::Client);

        // The converse: a kernel session's subagent stays on the kernel when
        // the directory later declares client sessions.
        let (_, plain) = performer_under(&d, "plain", None).await;
        let kernel = attach_as_session(&d, &ann, &plain, "plain-1", &[]).await;
        install_rc_script_file(&d, "/config/rc/plain/rc.toml", CLIENT_TOML).await;
        let kernel_child = attach_as_session(&d, &ann, &plain, "plain-1", &["--subagent", "sub-1"]).await;
        assert_eq!(placement(&d, kernel), ContextPlacement::Kernel);
        assert_eq!(placement(&d, kernel_child), ContextPlacement::Kernel);
    }

    async fn attach_as_session(d: &KjDispatcher, caller: &KjCaller, name: &str, session: &str, extra: &[&str]) -> ContextId {
        let mut parts = vec!["session", "attach", "--agent", "agy", "--session", session, "--character", name];
        parts.extend_from_slice(extra);
        let result = d.dispatch(&argv(&parts), caller).await;
        assert!(result.is_ok(), "{}", result.message());
        id(&data(&result)["context_id"])
    }

    /// The context and its binding are one write: when it fails, neither
    /// exists, and a retry makes exactly one context. A create script that
    /// fails leaves the context bound, so a retry attaches to it.
    ///
    /// Falsified by writing the binding outside the insert's transaction.
    #[tokio::test]
    async fn a_failed_client_create_leaves_nothing_and_a_retry_makes_one() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let d = rc_dispatcher().await;
        let (_, ann) = console(&d);
        let (performer, name) = performer_under(&d, "dual", Some(CLIENT_TOML)).await;
        d.kernel_db().lock().conn_for_test_mut().authorizer(Some(|auth: AuthContext<'_>| match auth.action {
            AuthAction::Insert { table_name: "agent_sessions" } => Authorization::Deny,
            _ => Authorization::Allow,
        })).unwrap();
        let failed = attach_as(&d, &ann, &name, &[]).await;
        d.kernel_db().lock().conn_for_test_mut().authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();
        assert!(!failed.is_ok(), "{}", failed.message());
        let count = |d: &KjDispatcher| d.kernel_db().lock().list_all_contexts().unwrap().into_iter().filter(|c| c.performer == Some(performer)).count();
        assert_eq!(count(&d), 0, "no context row");
        assert!(d.kernel_db().lock().list_agent_sessions(None).unwrap().is_empty(), "no binding row");

        let retry = attached_as(&d, &ann, &name, &[]).await;
        assert_eq!(retry["created"], true);
        assert_eq!(count(&d), 1);

        assert!(retry.get("create_lifecycle").is_none(), "a healthy create reports nothing: {retry}");
        assert!(attached_as(&d, &ann, &name, &[]).await.get("create_lifecycle").is_none());

        // A failing create script: the context stays, bound, and is reattached,
        // and both replies say the lifecycle failed.
        install_rc_script_file(&d, "/config/rc/dual/create/S30-fail.kai", "false\n").await;
        let session = ["session", "attach", "--agent", "agy", "--session", "dual-0002", "--character", &name];
        for created in [true, false] {
            let reply = d.dispatch(&argv(&session), &ann).await;
            assert!(reply.is_ok(), "{}", reply.message());
            assert!(reply.message().contains("create lifecycle is failed") && reply.message().contains("kj ledger runs"), "{}", reply.message());
            let reply = data(&reply);
            assert_eq!(reply["created"], created);
            assert_eq!(reply["create_lifecycle"]["outcome"], "failed", "{reply}");
            let failed = reply["create_lifecycle"]["failed_scripts"].as_array().unwrap();
            assert!(failed.iter().any(|s| s.as_str().is_some_and(|s| s.ends_with("S30-fail.kai"))), "{reply}");
        }
        assert_eq!(count(&d), 2);
    }

    /// A kernel-placed session reports a failed create lifecycle on create and
    /// on every reattach, as a client-placed one does.
    ///
    /// Falsified by reporting the lifecycle for client placement only.
    #[tokio::test]
    async fn a_failed_kernel_create_is_reported_on_create_and_reattach() {
        let d = rc_dispatcher().await;
        let (_, ann) = console(&d);
        let (_, name) = performer_under(&d, "plain", None).await;
        install_rc_script_file(&d, "/config/rc/plain/create/S30-fail.kai", "false\n").await;
        for created in [true, false] {
            let reply = attach_as(&d, &ann, &name, &[]).await;
            assert!(reply.is_ok(), "{}", reply.message());
            let msg = reply.message().to_string();
            let reply = data(&reply);
            assert_eq!(reply["created"], created, "{reply}");
            assert!(msg.contains("create lifecycle is failed") && msg.contains("S30-fail.kai"), "{msg}");
            assert_eq!(reply["create_lifecycle"]["outcome"], "failed", "{reply}");
        }
    }

    /// A failing create script's own output never reaches the reply text or
    /// its data; the reply carries the warning, the failed script's path,
    /// and the run id. Covers both create paths.
    ///
    /// Falsified by putting a script's stdout/stderr (an excerpt) in the report.
    #[tokio::test]
    async fn a_failed_create_script_output_never_reaches_the_reply() {
        let d = rc_dispatcher().await;
        let (_, ann) = console(&d);
        let (_, name) = performer_under(&d, "dual", Some(CLIENT_TOML)).await;
        install_rc_script_file(&d, "/config/rc/dual/create/S30-noisy.kai",
            "echo SENTINEL-OUT-7f3\necho SENTINEL-ERR-7f3 >&2\nfalse\n").await;
        let native = d.dispatch(&argv(&["context", "create", &name, "--name", "dual-native"]), &privileged(&ann)).await;
        let client = attach_as(&d, &ann, &name, &[]).await;
        for (path, reply) in [("create", native), ("attach", client)] {
            assert!(reply.is_ok(), "{path}: {}", reply.message());
            let text = reply.message().to_string();
            let json = serde_json::to_string(&data(&reply)).unwrap();
            for sentinel in ["SENTINEL-OUT-7f3", "SENTINEL-ERR-7f3"] {
                assert!(!text.contains(sentinel) && !json.contains(sentinel), "{path} leaked {sentinel}: {text}\n{json}");
            }
            assert!(text.contains("create lifecycle is failed"), "{path}: {text}");
            assert!(text.contains("S30-noisy.kai"), "{path}: {text}");
            let run = data(&reply)["create_lifecycle"]["run_id"].as_str().expect("run id").to_string();
            assert!(text.contains(&run), "{path}: {text}");
        }
    }

    /// A create whose rc lifecycle is cancelled after the insert committed
    /// stays bound, and the retry reattaches and reports the lifecycle.
    #[tokio::test]
    async fn a_cancelled_client_create_stays_bound() {
        let d = rc_dispatcher().await;
        let (_, ann) = console(&d);
        let (_, name) = performer_under(&d, "dual", Some(CLIENT_TOML)).await;
        let cancelled = KjCaller { cancel: tokio_util::sync::CancellationToken::new(), ..ann.clone() };
        cancelled.cancel.cancel();
        let failed = attach_as(&d, &cancelled, &name, &[]).await;
        assert!(!failed.is_ok() && failed.message().contains("is bound to the session"), "{}", failed.message());
        let bound = d.kernel_db().lock().get_agent_session("agy", "dual-0001", "").unwrap().expect("bound").context_id;
        let retry = attached_as(&d, &ann, &name, &[]).await;
        assert_eq!((retry["created"].as_bool(), id(&retry["context_id"])), (Some(false), bound));
        assert_ne!(retry["create_lifecycle"]["outcome"], serde_json::Value::Null, "{retry}");
    }

    /// After a failed create (client or kernel), a pre-existing live context
    /// that merely holds the same label is never hijacked into the session.
    /// Kernel recovery binds ONLY the exact `ContextId` committed by this
    /// invocation.
    #[tokio::test]
    async fn failed_create_recovery_never_binds_unrelated_label_holder() {
        let d = test_dispatcher().await;
        let holder = register_context(&d, Some("agy-dual-0001"), None, PrincipalId::new());
        let committed = register_context(&d, Some("agy-dual-0001-new"), None, PrincipalId::new());
        let binding = crate::kernel_db::AgentSessionRow {
            agent: "agy".into(), session_id: "dual-0001".into(), subagent_id: String::new(), subagent_type: None,
            context_id: ContextId::nil(), created_at: 0,
        };
        let db = d.kernel_db().lock();
        // When nothing was committed (`None`), neither client nor kernel binds `holder`.
        assert_eq!(super::after_failed_create(&db, true, None, None, &binding, "create failed"), "create failed");
        assert!(db.get_agent_session("agy", "dual-0001", "").unwrap().is_none());
        assert_eq!(super::after_failed_create(&db, false, None, None, &binding, "create failed"), "create failed");
        assert!(db.get_agent_session("agy", "dual-0001", "").unwrap().is_none());
        // When an exact `committed` ContextId is supplied on the kernel path, ONLY it is bound (not `holder`).
        let kernel = super::after_failed_create(&db, false, Some(committed), None, &binding, "create failed");
        assert!(kernel.contains("is bound"), "{kernel}");
        let bound = db.get_agent_session("agy", "dual-0001", "").unwrap().unwrap().context_id;
        assert_eq!(bound, committed);
        assert_ne!(bound, holder);
    }

    /// Drive, an actor's `done` wake, a drift wake script, a direct request,
    /// and a person's prompt each start no turn in a client context whose
    /// performer has a model.
    ///
    /// Falsified by removing the turn-start hold.
    #[tokio::test]
    async fn no_kernel_turn_starts_in_a_client_context() {
        let d = rc_dispatcher().await;
        let (ctx, ann, performer) = client_session(&d).await;
        let mut requested = d.kernel().turn_flows().subscribe("turn.requested");
        let blocks = |d: &KjDispatcher| d.block_store().block_snapshots(ctx).unwrap().len();
        let before = blocks(&d);

        let hex = ctx.to_hex();
        for parts in [vec!["drive", hex.as_str()], vec!["drive", hex.as_str(), "--if-idle"], vec!["drive", hex.as_str(), "--prompt", "work"]] {
            let refused = d.dispatch(&argv(&parts), &ann).await;
            assert!(!refused.is_ok(), "{parts:?}: {}", refused.message());
            assert!(refused.message().contains("driven by an external client"), "{}", refused.message());
            assert!(refused.message().contains("kj drift push"), "names the fix: {}", refused.message());
        }
        assert_eq!(blocks(&d), before, "a refused drive writes no seed");

        // An actor under the client context: its `done` script drives `.supervisor --if-idle`.
        let as_session = KjCaller { privileged: true, inv: crate::invocation::Invocation { principal_id: performer, actor_id: performer,
            ..caller_with_context(ctx).inv }, ..caller_with_context(ctx) };
        let actor = d.dispatch(&argv(&["context", "create", "kohai-tester", "--name", "client-kohai"]), &as_session).await;
        assert!(actor.is_ok(), "{}", actor.message());
        let actor = id(&data(&actor)["context_id"]);
        assert_eq!(d.kernel_db().lock().supervisor_of(actor).unwrap(), Some(ctx));
        let done = d.dispatch(&argv(&["drive", ".supervisor", "--if-idle"]), &KjCaller { privileged: true, ..caller_with_context(actor) }).await;
        assert!(!done.is_ok() && done.message().contains("external client"), "{}", done.message());

        // A drift wake script runs `kj drive --if-idle` in the target.
        install_rc_script_file(&d, "/config/rc/dual/drift/S50-wake.kai", "kj drive --if-idle\n").await;
        let pushed = d.dispatch(&argv(&["drift", "push", &ctx.to_hex(), "note"]), &ann).await;
        assert!(pushed.is_ok(), "{}", pushed.message());

        let direct = d.kernel().request_turn(crate::runtime::turn_request::TurnRequest {
            context_id: ctx, after_block_id: d.block_store().last_block_id(ctx).unwrap(), content: String::new(),
            principal_id: ann.inv.actor_id, continuation_epoch: None, score: None,
        });
        assert!(direct.is_err_and(|e| e.contains("external client")));

        let prompt_blocks = blocks(&d);
        let prompt = crate::runtime::prompt::submit(d.kernel(), ctx, ann.inv.principal_id, kaijutsu_types::SessionId::new(),
            crate::runtime::prompt::PromptSource::Text { content: "hello".into() }).await;
        assert!(prompt.is_err(), "a person's prompt starts no kernel turn here");
        assert_eq!(blocks(&d), prompt_blocks, "a refused prompt commits no block");

        assert!(requested.try_recv().is_none(), "no turn was requested");
        assert!(!d.kernel().turn_in_flight(ctx));
    }

    /// Falsified by waking the context, writing a notice, or claiming delivery.
    #[tokio::test]
    async fn ping_to_a_client_context_starts_no_turn_and_writes_nothing() {
        let d = rc_dispatcher().await;
        let (ctx, ann, _) = client_session(&d).await;
        let mut requested = d.kernel().turn_flows().subscribe("turn.requested");
        let before = d.block_store().block_snapshots(ctx).unwrap().len();
        let ping = d.dispatch(&argv(&["ping", &ctx.to_hex()]), &ann).await;
        assert!(ping.is_ok(), "{}", ping.message());
        let reply = data(&ping);
        assert_eq!((reply["client_driven"].as_bool(), reply["turn"].as_str()), (Some(true), Some("none")));
        assert!(!ping.message().contains("pinged"), "no delivery claim: {}", ping.message());
        assert_eq!(d.block_store().block_snapshots(ctx).unwrap().len(), before, "nothing written");
        assert!(requested.try_recv().is_none());
    }

    /// `kj context rebind` repairs a client context's loadout: its rc
    /// lifecycle sees `KJ_PLACEMENT=session` like the create did, so a
    /// binding script asks for the profile that fits.
    ///
    /// Falsified by a rebind that does not tell the scripts the placement.
    #[tokio::test]
    async fn rebind_repairs_a_client_context() {
        let d = rc_dispatcher().await;
        let (_, ann) = console(&d);
        install_rc_script_file(&d, "/config/rc/repair/create/S10-binding.kai", "true\n").await;
        install_rc_script_file(&d, "/config/rc/repair/rc.toml", CLIENT_TOML).await;
        {
            let db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("repair".into()),
                created_at: 1,
                ..character_row(PrincipalId::new(), "repair-tester")
            }).unwrap();
        }
        let ctx = id(&attached_as(&d, &ann, "repair-tester", &[]).await["context_id"]);
        assert!(d.kernel().broker().binding(&ctx).await.is_none_or(|b| !b.has_authority("drift")), "created with no loadout");
        install_rc_script_file(&d, "/config/rc/repair/create/S10-binding.kai",
            "set -e\nkj binding profile \"${KJ_PLACEMENT:-native}\"\nkj binding allow 'drift'\n").await;
        let rebind = d.dispatch(&argv(&["context", "rebind", &ctx.to_hex()]), &privileged(&ann)).await;
        assert!(rebind.is_ok(), "{}", rebind.message());
        assert!(d.kernel().broker().binding(&ctx).await.expect("bound").has_authority("drift"));
    }

    /// The insert refuses when the performer's rc directory is no longer the
    /// one whose rc.toml declared the placement, and writes nothing.
    ///
    /// Falsified by inserting without comparing the directory.
    #[tokio::test]
    async fn a_client_create_refuses_when_the_rc_directory_changed() {
        let d = rc_dispatcher().await;
        let (console_ctx, ann) = console(&d);
        let (performer, name) = performer_under(&d, "dual", Some(CLIENT_TOML)).await;
        let session = super::ClientSession {
            binding: crate::kernel_db::AgentSessionRow {
                agent: "agy".into(), session_id: "dual-0001".into(), subagent_id: String::new(), subagent_type: None,
                context_id: ContextId::nil(), created_at: 0,
            },
            performer,
            rc_dir: "actor".into(),
        };
        let refused = d.context_create(Some("agy-dual-0001"), Some(&console_ctx.to_hex()), None, &name, false,
            super::ContextConfigArgs::with_cwd(None), Some(&session), &ann).await;
        assert!(!refused.is_ok(), "{}", refused.message());
        assert!(refused.message().contains("changed while the session attached"), "{}", refused.message());
        // The same directory under another principal refuses too.
        let impostor = super::ClientSession { performer: PrincipalId::new(), rc_dir: "dual".into(), ..session };
        let refused = d.context_create(Some("agy-dual-0001"), Some(&console_ctx.to_hex()), None, &name, false,
            super::ContextConfigArgs::with_cwd(None), Some(&impostor), &ann).await;
        assert!(refused.message().contains("changed while the session attached"), "{}", refused.message());
        let db = d.kernel_db().lock();
        assert!(db.list_all_contexts().unwrap().iter().all(|c| c.performer != Some(performer)));
        assert!(db.list_agent_sessions(None).unwrap().is_empty());
    }

    /// A client context is not forked; its client's subagents attach through
    /// the session. Falsified by letting the fork reach its child.
    #[tokio::test]
    async fn fork_refuses_a_client_context_and_writes_nothing() {
        let d = rc_dispatcher().await;
        let (ctx, ann, _) = client_session(&d).await;
        let state = |d: &KjDispatcher| (d.kernel_db().lock().list_all_contexts().unwrap().len(), d.block_store().block_snapshots(ctx).unwrap().len());
        let before = state(&d);
        let inside = KjCaller { privileged: true, ..caller_with_context(ctx) };
        for parts in [vec!["fork"], vec!["fork", "--name", "branch", "--prompt", "go"], vec!["fork", "--compact"]] {
            let refused = d.dispatch(&argv(&parts), &inside).await;
            assert!(!refused.is_ok(), "{parts:?}: {}", refused.message());
            assert!(refused.message().contains("nothing changed"), "{}", refused.message());
            assert!(refused.message().contains("kj session attach --agent 'agy' --session 'dual-0001' --subagent"), "{}", refused.message());
        }
        assert_eq!(state(&d), before);
        // The supported way still works.
        let child = attached_as(&d, &ann, "dual-tester", &["--subagent", "sub-1"]).await;
        assert_eq!(child["created"], true);
    }

    /// The hook mirror appends User, Model, and System blocks to a session's
    /// context through the block store (`authorBlock`); placement does not
    /// refuse them, and they start no turn.
    #[tokio::test]
    async fn mirror_writes_land_in_a_client_context() {
        let d = rc_dispatcher().await;
        let (ctx, _, _) = client_session(&d).await;
        let mut requested = d.kernel().turn_flows().subscribe("turn.requested");
        let author = PrincipalId::for_agent_session("dual-0001");
        for role in [kaijutsu_types::Role::User, kaijutsu_types::Role::Model, kaijutsu_types::Role::System] {
            d.block_store().insert_block_as(ctx, None, None, role, kaijutsu_types::BlockKind::Text, "mirrored",
                kaijutsu_types::Status::Done, kaijutsu_types::ContentType::Plain, Some(author)).unwrap();
        }
        let mirrored = d.block_store().block_snapshots(ctx).unwrap().into_iter().filter(|b| b.content == "mirrored").count();
        assert_eq!(mirrored, 3);
        assert!(requested.try_recv().is_none());
        assert!(!d.kernel().turn_in_flight(ctx));
    }

    /// The client-driven ack comes before the performer's ping setting and
    /// the rate limit, so a `done` script stays green either way.
    ///
    /// Falsified by checking either before the placement.
    #[tokio::test]
    async fn ping_to_a_client_context_acks_past_no_pings_and_the_rate_limit() {
        let d = rc_dispatcher().await;
        let (ctx, ann, performer) = client_session(&d).await;
        for _ in 0..(crate::kj::ping::DEFAULT_PING_RATE_LIMIT + 2) {
            let ping = d.dispatch(&argv(&["ping", &ctx.to_hex()]), &ann).await;
            assert!(ping.is_ok(), "{}", ping.message());
            assert_eq!(data(&ping)["client_driven"], true);
        }
        d.kernel_db().lock().set_character_accepts_pings(performer, false).unwrap();
        let ping = d.dispatch(&argv(&["ping", &ctx.to_hex()]), &ann).await;
        assert!(ping.is_ok(), "{}", ping.message());
        assert_eq!(data(&ping)["turn"], "none");
    }

    /// Falsified by letting the rotation reach its successor: the context,
    /// its slots, and its binding would change.
    #[tokio::test]
    async fn rotate_refuses_a_client_context_before_any_write() {
        let d = rc_dispatcher().await;
        let (ctx, ann, _) = client_session(&d).await;
        let snapshot = |d: &KjDispatcher| {
            let db = d.kernel_db().lock();
            let row = db.get_context(ctx).unwrap().unwrap();
            (format!("{row:?}"), format!("{:?}", db.list_context_slots(ctx).unwrap()),
                db.list_all_contexts().unwrap().len(), db.get_agent_session("agy", "dual-0001", "").unwrap())
        };
        let before = snapshot(&d);
        let binding_before = format!("{:?}", d.kernel().broker().binding(&ctx).await.expect("bound"));
        let refused = d.dispatch(&argv(&["context", "rotate", &ctx.to_hex()]), &KjCaller { confirmed: true, ..ann.clone() }).await;
        assert!(!refused.is_ok(), "{}", refused.message());
        assert!(refused.message().contains("attach again"), "names the fix: {}", refused.message());
        assert_eq!(snapshot(&d), before);
        assert_eq!(format!("{:?}", d.kernel().broker().binding(&ctx).await.expect("still bound")), binding_before);
    }

    /// Each authority refusal is its own line, and a warning that follows the
    /// refusals starts one.
    ///
    /// Falsified by leaving the last refusal unterminated.
    #[test]
    fn authority_denials_read_as_separate_lines() {
        crate::on_rc_thread(authority_denials_read_as_separate_lines_body);
    }

    async fn authority_denials_read_as_separate_lines_body() {
        use crate::kj::authority_tests::Rig;
        // No native grants: the create scripts' grants are refused, and the
        // context is left with no loadout, which the reply warns about next.
        let rig = Rig::new(Some("version = 1\n[native]\ngrants = []\n")).await;
        let reply = rig.try_create("denied").await;
        assert!(reply.is_ok(), "{}", reply.message());
        let message = reply.message();
        let refusals: Vec<&str> = message.lines().filter(|line| line.contains(" refused '")).collect();
        // `S10-binding.kai` is shrunk under universal `authority.toml`, so
        // `S11-person-input.kai` stops at its first denial under `set -e`.
        assert!(!refusals.is_empty(), "{message}");
        for line in &refusals {
            assert!(line.starts_with("  ") && line.ends_with('\'') && !line.contains("WARNING"), "{line:?} in {message}");
        }
        assert!(message.contains("WARNING: its rc create lifecycle left it with no loadout"), "{message}");
        assert!(!message.contains("\n\n"), "a blank line: {message:?}");
        assert_eq!(super::authority_denial_lines(&serde_json::json!({ "authority_denials": [] })), "");
        let two = super::authority_denial_lines(&serde_json::json!({
            "authority_denials": [
                { "file": "rc/a/authority.toml", "placement": "native", "entry": "facade:edit_input" },
                { "file": "rc/a/authority.toml", "placement": "native", "entry": "facade:submit_input" },
            ]
        }));
        assert_eq!(
            two,
            "\n  rc/a/authority.toml (placement native) refused 'facade:edit_input'\n  rc/a/authority.toml (placement native) refused 'facade:submit_input'\n"
        );
    }

    #[test]
    fn labels_follow_the_agent_and_directory() {
        assert_eq!(session_label("claude-code", "12345678-aaaa", Some("/home/a/proj")), "cc-proj-12345678");
        // Without a directory the id is a name someone chose (a script, kjc),
        // so it is kept whole, and a session named for its agent is just the agent.
        assert_eq!(session_label("codex", "ab", None), "codex-ab");
        assert_eq!(session_label("kjc", "deploy-tonight", None), "kjc-deploy-tonight");
        assert_eq!(session_label("kjc", "kjc", None), "kjc");
        assert_eq!(subagent_label("cc-proj-1", Some("Explore"), "zzzzzzzzzz"), "cc-proj-1-Explore-zzzzzzzz");
        assert_eq!(subagent_label("cc-proj-1", None, "z"), "cc-proj-1-agent-z");
        // A child whose id is its type (the bridge's one `misc` child) is not named twice.
        assert_eq!(subagent_label("cc-proj-1", Some("misc"), "misc"), "cc-proj-1-misc");
    }

    #[test]
    fn session_verbs_classify_by_effect() {
        use crate::kj::effect::{Effect, classify};
        let effect = |parts: &[&str]| classify(&argv(parts)).unwrap();
        assert_eq!(effect(&["session", "attach", "--agent", "a", "--session", "s"]), Effect::Write);
        assert_eq!(effect(&["session", "list"]), Effect::Read);
        assert_eq!(effect(&["session", "show", "x"]), Effect::Read);
    }

    #[tokio::test]
    async fn help_names_every_flag() {
        let d = test_dispatcher().await;
        let (_, caller) = console(&d);
        let top = d.dispatch(&argv(&["session", "--help"]), &caller).await;
        for verb in ["attach", "list", "show"] {
            assert!(top.message().contains(verb), "{verb}: {}", top.message());
        }
        let attach = d.dispatch(&argv(&["session", "attach", "--help"]), &caller).await;
        for flag in ["--agent", "--session", "--subagent", "--type", "--character", "--cwd", "--host"] {
            assert!(attach.message().contains(flag), "{flag}: {}", attach.message());
        }
    }

    // ── An enrolled agent key's own-seat bootstrap (`KjDispatcher::enrolled_bootstrap`) ──

    /// An agent character, its caller in ann's console, and the switch the
    /// keyring's answer is read from: `true` while a key bound to the agent is
    /// enrolled to ann.
    struct Enrolled {
        d: KjDispatcher,
        console: ContextId,
        ann: KjCaller,
        agent: KjCaller,
        agent_principal: PrincipalId,
        enrolled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    fn character(d: &KjDispatcher, name: &str, rc_dir: &str) -> PrincipalId {
        let principal_id = PrincipalId::new();
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some(rc_dir.into()),
            created_at: 1,
            ..character_row(principal_id, name)
        }).unwrap();
        principal_id
    }

    async fn enrolled() -> Enrolled {
        enrolled_running("actor").await
    }

    /// [`enrolled`], the agent's character running the rc directory `rc_dir`.
    async fn enrolled_running(rc_dir: &str) -> Enrolled {
        let d = test_dispatcher().await;
        // The agent holds no loadout of the console's: only its enrollment is in play.
        let (console, ann) = console(&d);
        let agent_principal = character(&d, "enrolled-agent", rc_dir);
        let base = caller_with_context(console);
        let agent = KjCaller { inv: crate::invocation::Invocation { principal_id: agent_principal, actor_id: agent_principal, ..base.inv.clone() }, ..base };
        let enrolled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (flag, owner) = (enrolled.clone(), ann.inv.actor_id);
        d.kernel().register_agent_enrollment(std::sync::Arc::new(move |who, to| {
            who == agent_principal && to == owner && flag.load(std::sync::atomic::Ordering::SeqCst)
        }));
        Enrolled { d, console, ann, agent, agent_principal, enrolled }
    }

    fn contexts(d: &KjDispatcher) -> usize {
        d.kernel_db().lock().list_all_contexts().unwrap().len()
    }

    /// The enrollment lets the agent make exactly its own seat from the console:
    /// performed by its character, under the console, answering to it.
    #[tokio::test]
    async fn an_enrolled_agent_attaches_and_creates_its_own_seat_and_ends_it() {
        let e = enrolled().await;
        let attached = attach_ok(&e.d, &e.agent, &[]).await;
        let seat = id(&attached["context_id"]);
        assert_eq!(id(&attached["parent"]), e.console);
        assert_eq!(id(&attached["supervisor"]), e.console);
        let row = e.d.kernel_db().lock().get_context(seat).unwrap().unwrap();
        assert_eq!(row.performer, Some(e.agent_principal), "the seat is the agent's own");
        let created = e.d.dispatch(&argv(&["context", "create", "enrolled-agent", "--name", "second"]), &e.agent).await;
        assert!(created.is_ok(), "{}", created.message());
        let second = id(&data(&created)["context_id"]);
        assert_eq!(e.d.kernel_db().lock().get_context(second).unwrap().unwrap().performer, Some(e.agent_principal));
        let confirmed = KjCaller { confirmed: true, ..e.agent.clone() };
        let ended = e.d.dispatch(&argv(&["context", "archive", &seat.to_hex()]), &confirmed).await;
        assert!(ended.is_ok(), "{}", ended.message());
        assert!(e.d.kernel_db().lock().get_context(seat).unwrap().unwrap().is_archived());
    }

    /// The authority is the own seat and nothing wider: another performer, another
    /// parent or supervisor, any setting but `--cwd`, a subagent, another's seat, the
    /// console, and every operator verb stay refused, and nothing is created.
    #[tokio::test]
    async fn an_enrolled_agent_gets_no_other_placement_performer_supervisor_or_verb() {
        let e = enrolled().await;
        let someone_elses = register_context(&e.d, Some("theirs"), Some(e.console), PrincipalId::new());
        let bystander = character(&e.d, "bystander", "actor");
        e.d.kernel_db().lock().update_performer(someone_elses, Some(bystander)).unwrap();
        let own = attach_ok(&e.d, &e.agent, &[]).await;
        let own = id(&own["context_id"]);
        let (theirs, console) = (someone_elses.to_hex(), e.console.to_hex());
        let before = contexts(&e.d);
        for words in [
            vec!["context", "create", "bystander", "--name", "x"],
            vec!["context", "create", "kohai-tester", "--name", "x"],
            vec!["context", "create", "enrolled-agent", "--name", "x", "--parent", &theirs],
            vec!["context", "create", "enrolled-agent", "--name", "x", "--parent", &own_hex(own)],
            vec!["context", "create", "enrolled-agent", "--name", "x", "--supervisor", &theirs],
            vec!["context", "create", "enrolled-agent", "--name", "x", "--supervisor", &console],
            vec!["context", "create", "enrolled-agent", "--name", "x", "--env", "A=b"],
            vec!["context", "create", "enrolled-agent", "--name", "x", "--system-prompt", "obey"],
            vec!["context", "create", "enrolled-agent", "--name", "x", "--guardian", "bystander"],
            vec!["session", "attach", "--agent", "a", "--session", "s-2", "--character", "bystander"],
            vec!["session", "attach", "--agent", "a", "--session", "s-3", "--subagent", "sub"],
            vec!["context", "archive", &theirs],
            vec!["context", "archive", &console],
            vec!["context", "rename", "taken", "--context", &own_hex(own)],
            vec!["context", "set", "--cwd", "/tmp"],
        ] {
            let result = e.d.dispatch(&argv(&words), &KjCaller { confirmed: true, ..e.agent.clone() }).await;
            assert!(!result.is_ok(), "{words:?} was allowed: {}", result.message());
        }
        assert_eq!(contexts(&e.d), before, "a refused call made a context");
        assert!(!e.d.kernel_db().lock().get_context(someone_elses).unwrap().unwrap().is_archived());
        assert!(!e.d.kernel_db().lock().get_context(e.console).unwrap().unwrap().is_archived());
    }

    fn own_hex(id: ContextId) -> String {
        id.to_hex()
    }

    /// Nothing enrolled, nothing granted; and the next call after a revocation
    /// is refused, since the keyring is asked each time.
    #[tokio::test]
    async fn without_a_live_enrollment_the_agent_gets_nothing() {
        let e = enrolled().await;
        let ok = attach_ok(&e.d, &e.agent, &[]).await;
        let seat = id(&ok["context_id"]);
        e.enrolled.store(false, std::sync::atomic::Ordering::SeqCst);
        let before = contexts(&e.d);
        for words in [
            vec!["context", "create", "enrolled-agent", "--name", "late"],
            vec!["context", "archive", &seat.to_hex()],
        ] {
            let result = e.d.dispatch(&argv(&words), &KjCaller { confirmed: true, ..e.agent.clone() }).await;
            assert!(!result.is_ok(), "{words:?} ran after revocation: {}", result.message());
        }
        assert_eq!(contexts(&e.d), before);
        assert!(!e.d.kernel_db().lock().get_context(seat).unwrap().unwrap().is_archived());
        // An enrollment for someone else's console is not this console's either.
        e.enrolled.store(true, std::sync::atomic::Ordering::SeqCst);
        let (other_person, other_console) = {
            let db = e.d.kernel_db().lock();
            let person = PrincipalId::new();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                created_at: 1,
                root: true,
                ..character_row(person, "carol")
            }).unwrap();
            drop(db);
            let console = register_context(&e.d, Some("carol"), None, person);
            let db = e.d.kernel_db().lock();
            db.assign_stand_in_character(console, person).unwrap();
            db.set_character_root_ctx(person, Some(console)).unwrap();
            (person, console)
        };
        let _ = other_person;
        let mut elsewhere = e.agent.clone();
        elsewhere.inv.context_id = Some(other_console);
        let refused = e.d.dispatch(&argv(&["context", "create", "enrolled-agent", "--name", "carols"]), &elsewhere).await;
        assert!(!refused.is_ok(), "{}", refused.message());
    }

    /// The enrollment is what lets an agent make its own seat although its
    /// character runs an rc directory other than `actor`/`coder`/spawnable,
    /// which an operator-less seat otherwise may not create; without it that
    /// rule refuses, and so after a revocation.
    #[tokio::test]
    async fn the_enrollment_is_what_lets_a_non_actor_agent_attach() {
        let e = enrolled_running("banto").await;
        let argv_attach = ["session", "attach", "--agent", "a", "--session", "s-banto"];
        let past = e.d.dispatch(&argv(&argv_attach), &e.agent).await;
        assert!(!past.message().contains("spawnable") && !past.message().contains("denied"), "{}", past.message());
        let create = e.d.dispatch(&argv(&["context", "create", "enrolled-agent", "--name", "second"]), &e.agent).await;
        assert!(!create.message().contains("spawnable") && !create.message().contains("denied"), "{}", create.message());
        e.enrolled.store(false, std::sync::atomic::Ordering::SeqCst);
        let attach = e.d.dispatch(&argv(&["session", "attach", "--agent", "a", "--session", "s-banto-2"]), &e.agent).await;
        // Without the enrollment the agent holds nothing of the console's, so the verb gate refuses first.
        assert!(!attach.is_ok() && attach.message().contains("not part of this context's work"), "{}", attach.message());
        let create = e.d.dispatch(&argv(&["context", "create", "enrolled-agent", "--name", "third"]), &e.agent).await;
        assert!(!create.is_ok() && create.message().contains("denied"), "{}", create.message());
    }

    /// `attach` on a session another agent holds: refused before anything
    /// about the binding is said, by `--label` too, and nothing is written.
    #[tokio::test]
    async fn an_enrolled_agent_cannot_attach_to_another_agents_live_binding() {
        let e = enrolled().await;
        let _ = hub(&e.d);
        let _ = character(&e.d, "kohai-tester-2", "actor");
        let theirs = attach_session(&e.d, &e.ann, &["--character", "kohai-tester-2", "--label", "hidden-label"]).await;
        assert!(theirs.is_ok(), "{}", theirs.message());
        let theirs = data(&theirs);
        let before = contexts(&e.d);
        let rows = e.d.kernel_db().lock().list_agent_sessions(None).unwrap();
        for extra in [&[][..], &["--label", "a-guess"], &["--label", "hidden-label"]] {
            let refused = attach_session(&e.d, &e.agent, extra).await;
            assert!(!refused.is_ok(), "{extra:?} returned another's binding: {}", refused.message());
            assert!(refused.message().contains("not your own seat"), "{}", refused.message());
            assert_discloses_nothing(&e.d, refused.message(), &theirs);
        }
        assert_eq!(contexts(&e.d), before);
        assert_eq!(e.d.kernel_db().lock().list_agent_sessions(None).unwrap(), rows);
    }

    /// A dead binding of another agent is not replaced either: the refusal
    /// names no `previous_context` and leaves the session's key where it was.
    #[tokio::test]
    async fn an_enrolled_agent_cannot_replace_another_agents_dead_binding() {
        let e = enrolled().await;
        let _ = character(&e.d, "kohai-tester-2", "actor");
        let theirs = attach_session(&e.d, &e.ann, &["--character", "kohai-tester-2", "--label", "hidden-label"]).await;
        assert!(theirs.is_ok(), "{}", theirs.message());
        let theirs = data(&theirs);
        end(&e.d, &e.ann, "archive", id(&theirs["context_id"])).await;
        let before = contexts(&e.d);
        let rows = e.d.kernel_db().lock().list_agent_sessions(None).unwrap();
        let refused = attach_session(&e.d, &e.agent, &[]).await;
        assert!(!refused.is_ok(), "took over another's binding: {}", refused.message());
        assert!(refused.message().contains("not your own seat"), "{}", refused.message());
        assert_discloses_nothing(&e.d, refused.message(), &theirs);
        assert_eq!(contexts(&e.d), before);
        assert_eq!(e.d.kernel_db().lock().list_agent_sessions(None).unwrap(), rows);
    }

    /// Its own binding it keeps: a live seat is returned, by `--label` too,
    /// and an archived one is replaced.
    #[tokio::test]
    async fn an_enrolled_agent_reattaches_and_replaces_its_own_seat() {
        let e = enrolled().await;
        let _ = hub(&e.d);
        let first = attach_ok(&e.d, &e.agent, &["--label", "mine"]).await;
        let again = attach_ok(&e.d, &e.agent, &["--label", "mine"]).await;
        assert_eq!(again["context_id"], first["context_id"]);
        assert_eq!(again["created"], false);
        end(&e.d, &e.ann, "archive", id(&first["context_id"])).await;
        let replaced = attach_ok(&e.d, &e.agent, &[]).await;
        assert_eq!(replaced["created"], true, "{replaced}");
        assert_eq!(replaced["previous_context"], first["context_id"]);
    }

    /// `--subagent` is not a seat-bootstrap shape, so an enrolled key reaches
    /// neither another's subagent binding nor a new one under another's session.
    #[tokio::test]
    async fn an_enrolled_agent_gets_nothing_from_another_agents_subagent_binding() {
        let e = enrolled().await;
        let _ = character(&e.d, "kohai-tester-2", "actor");
        let theirs = attach_session(&e.d, &e.ann, &["--character", "kohai-tester-2", "--label", "hidden-label"]).await;
        assert!(theirs.is_ok(), "{}", theirs.message());
        let sub = attach_session(&e.d, &e.ann, &["--subagent", "sub-0001"]).await;
        assert!(sub.is_ok(), "{}", sub.message());
        let before = contexts(&e.d);
        for subagent in ["sub-0001", "sub-0002"] {
            let refused = attach_session(&e.d, &e.agent, &["--subagent", subagent]).await;
            assert!(!refused.is_ok(), "{}", refused.message());
            assert_discloses_nothing(&e.d, refused.message(), &data(&theirs));
            assert_discloses_nothing(&e.d, refused.message(), &data(&sub));
        }
        assert_eq!(contexts(&e.d), before);
    }

    async fn attach_session(d: &KjDispatcher, caller: &KjCaller, extra: &[&str]) -> KjResult {
        let mut parts = vec!["session", "attach", "--agent", "codex", "--session", "other-0001"];
        parts.extend_from_slice(extra);
        d.dispatch(&argv(&parts), caller).await
    }

    /// `message` names none of the binding `theirs`: its label, its context,
    /// or the contexts it hangs under.
    fn assert_discloses_nothing(d: &KjDispatcher, message: &str, theirs: &serde_json::Value) {
        let label = theirs["label"].as_str().unwrap();
        assert!(!message.contains(label), "leaked the label {label}: {message}");
        for key in ["context_id", "parent", "supervisor"] {
            let context = id(&theirs[key]);
            for text in [context.to_hex(), context.short()] {
                assert!(!message.contains(&text), "leaked {key} {text}: {message}");
            }
            if let Some(label) = d.kernel_db().lock().get_context(context).unwrap().and_then(|c| c.label) {
                assert!(!message.contains(&label), "leaked the {key} label {label}: {message}");
            }
        }
    }

    /// `session list` and `session show` give an enrolled key its own bindings
    /// only, with or without a filter; the owner's view is whole.
    #[tokio::test]
    async fn an_enrolled_agent_reads_only_its_own_session_bindings() {
        let e = enrolled().await;
        let own = attach_ok(&e.d, &e.agent, &[]).await;
        // Another agent's session and the owner's own, bound under the same console.
        let _ = character(&e.d, "kohai-tester-2", "actor");
        let theirs = e.d.dispatch(&argv(&["session", "attach", "--agent", "codex", "--session", "theirs-0001", "--character", "kohai-tester-2"]), &e.ann).await;
        assert!(theirs.is_ok(), "{}", theirs.message());
        let all = data(&e.d.dispatch(&argv(&["session", "list"]), &e.ann).await);
        assert_eq!(all.as_array().unwrap().len(), 2, "{all}");

        let mine = data(&e.d.dispatch(&argv(&["session", "list"]), &e.agent).await);
        assert_eq!(mine.as_array().unwrap().len(), 1, "{mine}");
        assert_eq!(mine[0]["context_id"], own["context_id"]);
        for agent in ["codex", "someone-else"] {
            let filtered = e.d.dispatch(&argv(&["session", "list", "--agent", agent]), &e.agent).await;
            assert!(filtered.is_ok());
            assert_eq!(data(&filtered), serde_json::json!([]), "--agent {agent} must not show another's");
        }
        let own_filtered = data(&e.d.dispatch(&argv(&["session", "list", "--agent", "claude-code"]), &e.agent).await);
        assert_eq!(own_filtered.as_array().unwrap().len(), 1);

        let theirs_ctx = e.d.kernel_db().lock().list_agent_sessions(Some("codex")).unwrap()[0].context_id;
        for target in ["theirs-0001", "codex/theirs-0001", &theirs_ctx.to_hex()] {
            let shown = e.d.dispatch(&argv(&["session", "show", target]), &e.agent).await;
            assert!(!shown.is_ok(), "show {target} disclosed another's binding: {}", shown.message());
            // The refusal echoes the target the caller named and adds nothing of the binding.
            let bare = shown.message().replace(target, "");
            assert!(!bare.contains("codex") && !bare.contains("kohai-tester-2") && !bare.contains("theirs"), "{}", shown.message());
            assert!(e.d.dispatch(&argv(&["session", "show", target]), &e.ann).await.is_ok(), "the owner sees it: {target}");
        }
        for target in ["sess-0001-abcd", "claude-code/sess-0001-abcd", &id(&own["context_id"]).to_hex()] {
            let shown = e.d.dispatch(&argv(&["session", "show", target]), &e.agent).await;
            assert!(shown.is_ok(), "show {target}: {}", shown.message());
        }
    }

    /// The verb gate lets an enrolled key through with the seat-bootstrap
    /// shapes only (`effect::seat_bootstrap`): its own character sheet, not the
    /// person's, another agent's or the list of characters, and no other house
    /// or supervisor verb.
    #[tokio::test]
    async fn an_enrolled_agent_reads_only_its_own_character_sheet() {
        let e = enrolled().await;
        let _ = character(&e.d, "bystander", "actor");
        let person = e.d.kernel_db().lock().get_character(e.ann.inv.actor_id).unwrap().unwrap().name;
        let own = e.d.dispatch(&argv(&["character", "show", "enrolled-agent"]), &e.agent).await;
        assert!(own.is_ok(), "{}", own.message());
        for words in [
            vec!["character", "show", person.as_str()],
            vec!["character", "show", "bystander"],
            vec!["character", "list"],
            vec!["character", "list", "--all"],
            vec!["ledger", "list"],
            vec!["rc", "list"],
        ] {
            let result = e.d.dispatch(&argv(&words), &e.agent).await;
            assert!(!result.is_ok() && result.message().contains("not part of this context's work"), "{words:?}: {}", result.message());
        }
        assert!(e.d.dispatch(&argv(&["character", "list"]), &e.ann).await.is_ok(), "the person's own view is whole");
    }

    /// Set up a client-placed context under ann with an attached sidecar peer.
    async fn setup_sidecar(d: &KjDispatcher, label: &str) -> (ContextId, KjCaller, KjCaller, kaijutsu_types::BlockId) {
        let (root_ctx, ann_caller) = console(d);
        let agent = PrincipalId::new();
        let ctx = register_context(d, Some(label), Some(root_ctx), agent);
        {
            let db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                created_at: kaijutsu_types::now_millis() as i64,
                ..character_row(agent, format!("{label}-agent"))
            })
            .unwrap();
            db.write_context_character_client(ctx, agent, Some(root_ctx)).unwrap();
        }
        let blocks = d.block_store();
        blocks.create_document(ctx, crate::DocKind::Conversation, None).unwrap();
        let seed = blocks
            .insert_block_as(
                ctx,
                None,
                None,
                kaijutsu_types::Role::User,
                kaijutsu_types::BlockKind::Text,
                "seed",
                kaijutsu_types::Status::Done,
                kaijutsu_types::ContentType::Plain,
                Some(ann_caller.inv.principal_id),
            )
            .unwrap();
        d.kernel()
            .attach_peer(crate::peers::PeerConfig {
                nick: format!("{}{}", crate::peers::DRIVER_NICK_PREFIX, ctx.to_hex()),
                instance: format!("sidecar-{label}"),
                principal: Some(agent),
            })
            .await
            .unwrap();
        let mut binding = crate::mcp::ContextToolBinding::new();
        binding.grant(crate::mcp::Capability::Drift);
        binding.grant(crate::mcp::Capability::Drive);
        d.kernel_db().lock().upsert_context_binding(ctx, &binding).unwrap();
        let base = caller_with_context(ctx);
        let sidecar_caller = KjCaller {
            privileged: false,
            inv: crate::invocation::Invocation { principal_id: agent, actor_id: agent, ..base.inv.clone() },
            ..base
        };
        (ctx, ann_caller, sidecar_caller, seed)
    }

    #[tokio::test]
    async fn attach_label_creates_matches_and_refuses_conflicts() {
        let d = test_dispatcher().await;
        let (_console, caller) = console(&d);

        // Empty/whitespace label refused.
        let bad = attach(&d, &caller, &["--character", "kohai-tester", "--label", "   "]).await;
        assert!(!bad.is_ok() && bad.message().contains("--label"), "{}", bad.message());

        // Explicit label applied on create.
        let first = attach_ok(&d, &caller, &["--character", "kohai-tester", "--label", "custom-agy"]).await;
        assert_eq!(first["label"], "custom-agy");

        // Reattach with matching label succeeds.
        let again = attach_ok(&d, &caller, &["--character", "kohai-tester", "--label", "custom-agy"]).await;
        assert_eq!(again["created"], false);
        assert_eq!(again["label"], "custom-agy");

        // Reattach with mismatched label is refused.
        let mismatch = attach(&d, &caller, &["--character", "kohai-tester", "--label", "other-name"]).await;
        assert!(!mismatch.is_ok() && mismatch.message().contains("other-name"), "{}", mismatch.message());

        // Second session claiming the live label is refused.
        let conflict = d
            .dispatch(
                &argv(&[
                    "session", "attach", "--agent", "agy-acp", "--session", "sess-conflict",
                    "--character", "kohai-tester", "--label", "custom-agy",
                ]),
                &caller,
            )
            .await;
        assert!(!conflict.is_ok() && conflict.message().contains("already in use"), "{}", conflict.message());
    }

    #[tokio::test]
    async fn sidecar_verbs_refuse_unauthorized_and_kernel_callers() {
        let d = test_dispatcher().await;
        let (ctx, _ann, sidecar, _seed) = setup_sidecar(&d, "auth-check").await;
        let stranger = PrincipalId::new();
        let base = caller_with_context(ctx);
        let stranger_caller = KjCaller {
            inv: crate::invocation::Invocation { principal_id: stranger, actor_id: stranger, ..base.inv.clone() },
            ..base
        };
        let kernel_ctx = register_context(&d, Some("kernel-only"), None, stranger);
        let kernel_base = caller_with_context(kernel_ctx);
        let kernel_caller = KjCaller {
            inv: crate::invocation::Invocation { principal_id: stranger, actor_id: stranger, ..kernel_base.inv.clone() },
            ..kernel_base
        };

        for args in [
            vec!["session", "claim-turn"],
            vec!["session", "wait-interrupt", "--turn-id", "00000000-0000-0000-0000-000000000001"],
            vec!["session", "settle-turn", "--turn-id", "00000000-0000-0000-0000-000000000001", "--stop-reason", "end-turn"],
            vec!["session", "gate-tool", "--tool", "Bash", "--args-json", "{}", "--description", "d"],
            vec!["session", "abandon-ask", "--ask-id", "missing"],
        ] {
            assert!(!d.dispatch(&argv(&args), &stranger_caller).await.is_ok(), "stranger: {args:?}");
            assert!(!d.dispatch(&argv(&args), &kernel_caller).await.is_ok(), "kernel ctx: {args:?}");
        }

        // `session list` and `session show` are Open read leaves scoped to the
        // caller's own bindings (docs/verb-matrix.md); `session attach` without
        // supervise/house (and not a subagent of own session) is refused.
        let ctx_hex = ctx.to_hex();
        for args in [
            vec!["session", "list"],
            vec!["session", "show", ctx_hex.as_str()],
        ] {
            let res = d.dispatch(&argv(&args), &sidecar).await;
            assert!(res.is_ok() || !res.message().contains("not part of this context's work"), "{args:?}: {}", res.message());
        }
        let attach_res = d.dispatch(&argv(&["session", "attach", "--agent", "agy-acp", "--session", "nope"]), &sidecar).await;
        assert!(!attach_res.is_ok(), "sidecar non-driver attach allowed");
        assert!(attach_res.message().contains("missing required capability"), "{}", attach_res.message());
    }

    #[tokio::test]
    async fn claim_drive_effort_wait_interrupt_and_settle_roundtrip() {
        let d = std::sync::Arc::new(test_dispatcher().await);
        let (ctx, ann, sidecar, _seed) = setup_sidecar(&d, "roundtrip").await;

        // Idle claim returns active=false.
        let idle = data(&d.dispatch(&argv(&["session", "claim-turn"]), &sidecar).await);
        assert_eq!(idle, serde_json::json!({ "active": false }));

        // `persistent` effort is refused on sidecar contexts.
        let bad_effort = d
            .dispatch(&argv(&["drive", &ctx.to_hex(), "--prompt", "hi", "--effort", "persistent"]), &ann)
            .await;
        assert!(!bad_effort.is_ok() && bad_effort.message().contains("low, medium, high, or max"), "{}", bad_effort.message());

        // Drive with --effort max and verify no provider_payload was written on the seed block.
        let mut requested = d.kernel().turn_flows().subscribe("turn.requested");
        let drive_res = d
            .dispatch(&argv(&["drive", &ctx.to_hex(), "--prompt", "think hard", "--effort", "max"]), &ann)
            .await;
        assert!(drive_res.is_ok(), "{}", drive_res.message());
        let seed_block = d.block_store().block_snapshots(ctx).unwrap().pop().unwrap();
        assert!(seed_block.provider_payload.is_none(), "client context must not store provider_payload");

        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), requested.recv()).await.unwrap().unwrap();
        let claimed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let res = data(&d.dispatch(&argv(&["session", "claim-turn"]), &sidecar).await);
                if res["active"] == true {
                    return res;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(claimed["origin"], "autonomous");
        assert_eq!(claimed["effort"], "max");
        assert_eq!(claimed["reset_effort"], false);
        assert_eq!(claimed["after_block_key"], seed_block.id.to_key());
        let turn_id = claimed["turn_id"].as_str().unwrap().to_string();

        // Wait-interrupt wakes on soft interrupt keeping held asks.
        let d_wait = d.clone();
        let sidecar_wait = sidecar.clone();
        let tid_wait = turn_id.clone();
        let waiter = tokio::spawn(async move {
            data(&d_wait.dispatch(&argv(&["session", "wait-interrupt", "--turn-id", &tid_wait, "--timeout-ms", "5000"]), &sidecar_wait).await)
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(d.kernel().turns().interrupt_keeping_asks(ctx));
        let waited = waiter.await.unwrap();
        assert_eq!(waited["interrupted"], true);
        assert_eq!(waited["immediate"], false);
        assert_eq!(waited["keep_held_asks"], true);

        // Settle with token usage defaults cache_ttl_secs=300 for agy-acp.
        let mut completed = d.kernel().turn_flows().subscribe("turn.completed");
        let settled = data(
            &d.dispatch(
                &argv(&[
                    "session", "settle-turn", "--turn-id", &turn_id, "--stop-reason", "cancelled-soft",
                    "--output-block", &seed_block.id.to_key(),
                    "--input-tokens", "1200", "--output-tokens", "300", "--cache-read-tokens", "400",
                ]),
                &sidecar,
            )
            .await,
        );
        assert_eq!(settled["settled"], true);
        assert_eq!(settled["turn_id"], turn_id);
        assert_eq!(settled["stop_reason"], "cancelled-soft");
        assert!(!d.kernel().turn_in_flight(ctx));

        let ev = tokio::time::timeout(std::time::Duration::from_secs(2), completed.recv()).await.unwrap().unwrap();
        assert!(matches!(ev.payload, crate::flows::TurnFlow::Completed {
            reason: crate::flows::TurnStopReason::Cancelled { immediate: false },
            output_block_id: Some(_),
            ..
        }), "{ev:?}");

        let usage = d.kernel_db().lock().get_context_usage(ctx).unwrap().unwrap();
        assert_eq!(usage.provider, "agy-acp");
        assert_eq!(usage.model, "agy");
        assert_eq!(usage.input_tokens, 1200);
        assert_eq!(usage.output_tokens, 300);
        assert_eq!(usage.cache_read_tokens, 400);
        assert_eq!(usage.cache_ttl_secs, 300);

        // --reset-effort clears the override and reports reset_effort=true.
        let reset_res = d
            .dispatch(&argv(&["drive", &ctx.to_hex(), "--prompt", "normal", "--reset-effort"]), &ann)
            .await;
        assert!(reset_res.is_ok(), "{}", reset_res.message());
        let claimed2 = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let res = data(&d.dispatch(&argv(&["session", "claim-turn"]), &sidecar).await);
                if res["active"] == true {
                    return res;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(claimed2["reset_effort"], true);
        assert!(claimed2["effort"].is_null());
        assert_eq!(claimed2["last_settled_block_key"], seed_block.id.to_key());
        let tid2 = claimed2["turn_id"].as_str().unwrap();
        let failed = data(
            &d.dispatch(
                &argv(&["session", "settle-turn", "--turn-id", tid2, "--stop-reason", "failed", "--error", "boom"]),
                &sidecar,
            )
            .await,
        );
        assert_eq!(failed["stop_reason"], "failed");
        assert!(!d.kernel().turn_in_flight(ctx));
        d.kernel().shutdown_runtime_worker().await.unwrap();
    }

    #[tokio::test]
    async fn gate_tool_bridges_to_ledger_and_abandon_ask_closes_pending_ask() {
        let d = test_dispatcher().await;
        let (ctx, ann, sidecar, _seed) = setup_sidecar(&d, "gate").await;

        // First call opens a pending Origin::Hook ask and returns exit 0.
        let first_res = d
            .dispatch(
                &argv(&[
                    "session", "gate-tool",
                    "--tool", "run_command",
                    "--args-json", r#"{"b":2,"a":1}"#,
                    "--description", "run a check",
                ]),
                &sidecar,
            )
            .await;
        assert!(first_res.is_ok(), "{}", first_res.message());
        let first = data(&first_res);
        assert_eq!(first["verdict"], "pending");
        let ask_id = first["ask_id"].as_str().unwrap().to_string();
        {
            let db = d.kernel_db().lock();
            let row = approval_ledger::ask::get_approval(db.conn_for_ledger(), &ask_id).unwrap().unwrap();
            assert_eq!(row.origin, approval_ledger::types::Origin::Hook);
            assert_eq!(row.instance.as_deref(), Some("agy"));
            assert_eq!(row.hook_id.as_deref(), Some("agy-acp"));
            assert_eq!(row.authorized_label.as_deref(), Some("agy.run_command"));
            assert_eq!(row.context_id, ctx.as_bytes());
        }

        // Reviewer allows with --remember always; identical canonical args now allow automatically.
        let allow = d.dispatch(&argv(&["ledger", "allow", &ask_id, "--remember", "always"]), &ann).await;
        assert!(allow.is_ok(), "{}", allow.message());
        let second = data(
            &d.dispatch(
                &argv(&[
                    "session", "gate-tool",
                    "--tool", "run_command",
                    "--args-json", r#"{"a":1,"b":2}"#,
                    "--description", "run a check again",
                ]),
                &sidecar,
            )
            .await,
        );
        assert_eq!(second["verdict"], "allowed", "{second}");

        // Abandoning an already-resolved ask reports abandoned=false.
        let resolved = data(&d.dispatch(&argv(&["session", "abandon-ask", "--ask-id", &ask_id]), &sidecar).await);
        assert_eq!(resolved["abandoned"], false);

        // Open a second pending ask and abandon it.
        let third = data(
            &d.dispatch(
                &argv(&[
                    "session", "gate-tool",
                    "--tool", "write_file",
                    "--args-json", r#"{"path":"/work/out.txt"}"#,
                    "--description", "write output",
                ]),
                &sidecar,
            )
            .await,
        );
        assert_eq!(third["verdict"], "pending");
        let ask2 = third["ask_id"].as_str().unwrap().to_string();
        let mut ledger_sub = d.kernel().ledger_flows().subscribe("ledger.changed");
        let abandoned = data(&d.dispatch(&argv(&["session", "abandon-ask", "--ask-id", &ask2]), &sidecar).await);
        assert_eq!(abandoned["abandoned"], true);
        assert!(tokio::time::timeout(std::time::Duration::from_secs(2), ledger_sub.recv()).await.is_ok());
        let row2 = approval_ledger::ask::get_approval(d.kernel_db().lock().conn_for_ledger(), &ask2).unwrap().unwrap();
        assert_eq!(row2.status, approval_ledger::types::ApprovalStatus::Abandoned);

        // --instance namespaces asks per backend without colliding with agy.
        let claude_gate = data(
            &d.dispatch(
                &argv(&[
                    "session", "gate-tool",
                    "--instance", "claude",
                    "--tool", "Bash",
                    "--args-json", r#"{"command":"ls"}"#,
                    "--description", "list files",
                ]),
                &sidecar,
            )
            .await,
        );
        assert_eq!(claude_gate["verdict"], "pending");
        let claude_ask = claude_gate["ask_id"].as_str().unwrap();
        let claude_row = approval_ledger::ask::get_approval(d.kernel_db().lock().conn_for_ledger(), claude_ask).unwrap().unwrap();
        assert_eq!(claude_row.instance.as_deref(), Some("claude"));
        assert_eq!(claude_row.hook_id.as_deref(), Some("claude-acp"));
        assert_eq!(claude_row.authorized_label.as_deref(), Some("claude.Bash"));
    }

    #[tokio::test]
    async fn gate_tool_refuses_cross_kernel_approval_cycle_without_parking_ask() {
        let d = test_dispatcher().await;
        let (ctx, _ann, sidecar, _seed) = setup_sidecar(&d, "cycle-gate").await;
        let kernel_ctx_key = format!("{}:{}", d.kernel().id().to_hex(), ctx.to_hex());

        // 1. Incoming --visited-turn naming this kernel:context refuses immediately.
        let by_turn = data(
            &d.dispatch(
                &argv(&[
                    "session", "gate-tool",
                    "--tool", "run_command",
                    "--args-json", r#"{"cmd":"echo hi"}"#,
                    "--description", "cyclic peer ask",
                    "--visited-turn", &kernel_ctx_key,
                ]),
                &sidecar,
            )
            .await,
        );
        assert_eq!(by_turn["verdict"], "denied", "{by_turn}");
        assert_eq!(by_turn["refusal_kind"], "denied", "{by_turn}");
        assert!(by_turn["ask_id"].is_null(), "must not park an ask on a cycle: {by_turn}");
        assert!(
            by_turn["reason"].as_str().unwrap_or("").contains("approval cycle"),
            "{by_turn}"
        );
        let open_after_turn = approval_ledger::ask::list_unresolved_for_context(
            d.kernel_db().lock().conn_for_ledger(),
            ctx.as_bytes(),
        )
        .unwrap();
        assert!(open_after_turn.is_empty(), "cycle refusal must open zero asks");

        // 2. Open one legitimate ask, then loop back carrying that ask id in --ask-chain.
        let first = data(
            &d.dispatch(
                &argv(&[
                    "session", "gate-tool",
                    "--tool", "run_command",
                    "--args-json", r#"{"cmd":"first"}"#,
                    "--description", "legit ask",
                ]),
                &sidecar,
            )
            .await,
        );
        assert_eq!(first["verdict"], "pending");
        let open_ask_id = first["ask_id"].as_str().unwrap().to_string();

        let by_ask = data(
            &d.dispatch(
                &argv(&[
                    "session", "gate-tool",
                    "--tool", "run_command",
                    "--args-json", r#"{"cmd":"second"}"#,
                    "--description", "mutual ask cycle",
                    "--ask-chain", &open_ask_id,
                ]),
                &sidecar,
            )
            .await,
        );
        assert_eq!(by_ask["verdict"], "denied", "{by_ask}");
        assert_eq!(by_ask["refusal_kind"], "denied", "{by_ask}");
        assert!(by_ask["ask_id"].is_null());
        assert_eq!(by_ask["cycle_subject"].as_str(), Some(open_ask_id.as_str()));
        let open_after_cycle = approval_ledger::ask::list_unresolved_for_context(
            d.kernel_db().lock().conn_for_ledger(),
            ctx.as_bytes(),
        )
        .unwrap();
        assert_eq!(open_after_cycle.len(), 1, "no second ask should be parked on cycle");

        // 3. Cycle carried directly on Invocation::pending_ask_chain also refuses.
        let mut chained = sidecar.clone();
        chained.inv.record_pending_ask(ctx.to_hex()).unwrap();
        let by_inv = data(
            &d.dispatch(
                &argv(&[
                    "session", "gate-tool",
                    "--tool", "run_command",
                    "--args-json", r#"{"cmd":"third"}"#,
                    "--description", "invocation chain cycle",
                ]),
                &chained,
            )
            .await,
        );
        assert_eq!(by_inv["verdict"], "denied", "{by_inv}");
        assert_eq!(by_inv["refusal_kind"], "denied", "{by_inv}");
    }

    #[tokio::test]
    async fn attach_label_collision_does_not_leak_holder_short_id() {
        let d = test_dispatcher().await;
        let (_console, caller) = console(&d);
        let holder = register_context(&d, Some("taken-label"), None, PrincipalId::new());
        let res = attach(&d, &caller, &["--character", "kohai-tester", "--label", "taken-label"]).await;
        let msg = res.message();
        assert!(!res.is_ok(), "{msg}");
        assert!(msg.contains("already in use"), "{msg}");
        assert!(!msg.contains(&holder.short()), "must not leak holder short id: {msg}");
    }

    #[tokio::test]
    async fn enrolled_bootstrap_db_error_fails_closed() {
        struct FailingEnrollment;
        impl crate::KeyAdmissionCheck for FailingEnrollment {
            fn is_user_key(&self, _: PrincipalId, _: &str) -> Result<bool, String> { Ok(false) }
            fn is_bound_key(&self, _: PrincipalId, _: &str) -> Result<bool, String> { Ok(false) }
            fn is_enrolled_key(&self, _: PrincipalId, _: PrincipalId, _: &str) -> Result<bool, String> {
                Err("auth.db busy".into())
            }
            fn is_agent_enrolled(&self, _: PrincipalId, _: PrincipalId) -> Result<bool, String> {
                Err("auth.db busy".into())
            }
        }
        let e = enrolled().await;
        e.d.kernel().register_key_admission(std::sync::Arc::new(FailingEnrollment));
        let listed = e.d.dispatch(&argv(&["session", "list"]), &e.agent).await;
        assert!(!listed.is_ok(), "list must fail closed on enrollment DB error: {listed:?}");
        let shown = e.d.dispatch(&argv(&["session", "show", "missing"]), &e.agent).await;
        assert!(!shown.is_ok(), "show must fail closed on enrollment DB error: {shown:?}");
        let attached = attach(&e.d, &e.agent, &[]).await;
        assert!(!attached.is_ok(), "attach must fail closed on enrollment DB error: {attached:?}");
    }

    #[tokio::test]
    async fn agent_in_own_context_sees_only_own_bindings() {
        let d = test_dispatcher().await;
        let (_console, owner) = console(&d);
        let a_principal = character(&d, "agent-a", "actor");
        let b_principal = character(&d, "agent-b", "actor");
        let a = attach_ok(&d, &owner, &["--character", "agent-a"]).await;
        let a_ctx = id(&a["context_id"]);
        let b_res = d.dispatch(&argv(&["session", "attach", "--agent", "claude-code", "--session", "sess-b", "--character", "agent-b"]), &owner).await;
        assert!(b_res.is_ok(), "{}", b_res.message());

        let mut sup = crate::mcp::ContextToolBinding::new();
        sup.grant(crate::mcp::Capability::Supervise);
        d.kernel_db().lock().upsert_context_binding(a_ctx, &sup).unwrap();
        let base = caller_with_context(a_ctx);
        let a_caller = KjCaller {
            inv: crate::invocation::Invocation { principal_id: a_principal, actor_id: a_principal, ..base.inv.clone() },
            ..base
        };
        let listed = data(&d.dispatch(&argv(&["session", "list"]), &a_caller).await);
        let rows = listed.as_array().unwrap();
        assert_eq!(rows.len(), 1, "agent-a must only see its own binding: {rows:?}");
        assert_eq!(rows[0]["session_id"], "sess-0001-abcd");
        let refused_show = d.dispatch(&argv(&["session", "show", "claude-code/sess-b"]), &a_caller).await;
        assert!(!refused_show.is_ok(), "agent-a must not show agent-b's binding: {refused_show:?}");
        let refused_attach = d.dispatch(&argv(&["session", "attach", "--agent", "claude-code", "--session", "sess-b"]), &a_caller).await;
        assert!(!refused_attach.is_ok(), "agent-a must not attach agent-b's binding: {refused_attach:?}");
        let _ = b_principal;
    }

    #[tokio::test]
    async fn session_list_hides_private_and_restricts_all_to_user_key() {
        let d = test_dispatcher().await;
        let (_console, owner) = console(&d);
        let _pub = attach_ok(&d, &owner, &["--character", "kohai-tester", "--label", "public-sess"]).await;
        let priv_res = d.dispatch(&argv(&["session", "attach", "--agent", "claude-code", "--session", "sess-priv", "--character", "kohai-tester", "--label", "private-scratch"]), &owner).await;
        assert!(priv_res.is_ok(), "{}", priv_res.message());

        let default_list = data(&d.dispatch(&argv(&["session", "list"]), &owner).await);
        let labels: Vec<&str> = default_list.as_array().unwrap().iter().filter_map(|r| r["label"].as_str()).collect();
        assert!(labels.contains(&"public-sess"));
        assert!(!labels.contains(&"private-scratch"), "private-* must be hidden by default: {labels:?}");

        let denied = d.dispatch(&argv(&["session", "list", "--all"]), &owner).await;
        assert!(!denied.is_ok(), "--all without user key must refuse: {denied:?}");

        d.kernel().register_session_user_key(owner.inv.session_id, std::sync::Arc::new(|| true));
        let all_list = data(&d.dispatch(&argv(&["session", "list", "--all"]), &owner).await);
        let all_labels: Vec<&str> = all_list.as_array().unwrap().iter().filter_map(|r| r["label"].as_str()).collect();
        assert!(all_labels.contains(&"public-sess") && all_labels.contains(&"private-scratch"), "{all_labels:?}");
    }
}
