//! `kj ledger` — answer pending asks and manage standing gate rules.
//!
//! [`decide_ask`] checks reviewer identity against the ask's snapshot in a single write
//! transaction (`AlreadyDecided` records a late event without overwriting). When `--remember`
//! is given, [`learn_every_statement`] / [`learn_family_for_ask`] writes rules atomically
//! in one transaction (all statements or none).

use approval_ledger::error::LedgerError;
use approval_ledger::types::{ApprovalStatus, NewAsk, NewSignal, Origin, RuleScope, SignalSourceKind, SignalVerdict};
use clap::{Parser, Subcommand};
use kaijutsu_types::{
    AskAnswerFailure, AskAnswerFailureKind, AskAnswered, AskFilter, AskOrigin, AskStatus, AskVerdict, AskView, ContextId, PrincipalId, Remember,
    RememberResult, RememberScope,
};
use rusqlite::{Connection, Transaction, TransactionBehavior};

use super::effect::{Classify, Effect};
use super::{refs, KjCaller, KjDispatcher, KjResult};

#[derive(Parser, Debug)]
#[command(
    name = "ledger",
    about = "Answer pending approval-ledger asks left by gated kj verbs",
    disable_help_subcommand = true,
    no_binary_name = true
)]
pub(crate) struct LedgerArgs {
    #[command(subcommand)]
    command: LedgerCommand,
}

// `--remember <scope>` on `allow`/`deny`: a clap `ValueEnum`, so a typo
// (`--remember forever`) fails at parse time with clap's own "possible
// values" message rather than as a ledger error inside `ledger_decide`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
enum RememberScopeArg {
    /// Only within the context and requester that asked.
    Session,
    /// Any context and requester presenting the same statement and label.
    Always,
    /// The character that performed the ask, in any context it performs
    /// in. An allow covers kj drive, kj interrupt and kj context archive
    /// only on contexts whose supervisor that character holds, and kj context
    /// create only under a context it holds.
    Character,
}

impl RememberScopeArg {
    fn to_scope(self) -> RememberScope {
        match self {
            Self::Session => RememberScope::Session,
            Self::Always => RememberScope::Always,
            Self::Character => RememberScope::Character,
        }
    }
}

fn record_ask_identity(
    span: &tracing::Span,
    requester: &[u8],
    actor: Option<&[u8]>,
    reviewer: Option<&[u8]>,
    context: &[u8],
) {
    if let Some(id) = PrincipalId::try_from_slice(requester) {
        span.record("principal.id", id.to_string());
    }
    if let Some(id) = actor.and_then(PrincipalId::try_from_slice) {
        span.record("actor.id", id.to_string());
    }
    if let Some(id) = reviewer.and_then(PrincipalId::try_from_slice) {
        span.record("reviewer.id", id.to_string());
    }
    if let Some(id) = ContextId::try_from_slice(context) {
        span.record("context.id", id.to_string());
    }
}

/// Origin filters use the ledger's snake_case names. Clap rejects unknown
/// values before querying, so a typo cannot look like an empty queue.
#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
#[value(rename_all = "snake_case")]
enum OriginArg {
    /// A PreCall hook asks before execution.
    Hook,
    /// A hook reviews a captured result without executing source.
    HookResult,
    /// The shell tool gated a command before executing it.
    ShellGate,
    /// A privileged `kj` verb gated itself.
    KjVerb,
    /// A drift into a console waits for its person.
    Drift,
    /// A refused context waits for its reviewer.
    Refusal,
    /// A held post on a curated board waits for the board's reviewer.
    Board,
}

impl OriginArg {
    fn to_ledger(self) -> Origin {
        match self {
            Self::Hook => Origin::Hook,
            Self::HookResult => Origin::HookResult,
            Self::ShellGate => Origin::ShellGate,
            Self::KjVerb => Origin::KjVerb,
            Self::Drift => Origin::Drift,
            Self::Refusal => Origin::Refusal,
            Self::Board => Origin::Board,
        }
    }
}

/// `--status <status>` on `list`. Terminal values switch to history-style (newest first);
/// `pending`/`claimed` stay queue-style (oldest first).
#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
#[value(rename_all = "snake_case")]
enum StatusArg {
    Pending,
    Claimed,
    Allowed,
    Denied,
    Expired,
    Abandoned,
}

impl StatusArg {
    fn to_ledger(self) -> ApprovalStatus {
        match self {
            Self::Pending => ApprovalStatus::Pending,
            Self::Claimed => ApprovalStatus::Claimed,
            Self::Allowed => ApprovalStatus::Allowed,
            Self::Denied => ApprovalStatus::Denied,
            Self::Expired => ApprovalStatus::Expired,
            Self::Abandoned => ApprovalStatus::Abandoned,
        }
    }
}

/// `--verdict <verdict>` on `signal add` (values match `approval_signals.verdict`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
#[value(rename_all = "snake_case")]
enum SignalVerdictArg {
    /// Recommends raising or keeping a prompt. Advisory only.
    Escalate,
    /// Recommends denial. Advisory only.
    Deny,
    /// Recommends allow. Advisory only.
    Allow,
}

impl SignalVerdictArg {
    fn to_ledger(self) -> SignalVerdict {
        match self {
            Self::Escalate => SignalVerdict::Escalate,
            Self::Deny => SignalVerdict::Deny,
            Self::Allow => SignalVerdict::Allow,
        }
    }
}

// Validated against `crate::rc::RC_VERBS` to avoid duplicating the verb list.
fn parse_verb_arg(s: &str) -> Result<String, String> {
    if crate::rc::RC_VERBS.contains(&s) {
        Ok(s.to_string())
    } else {
        Err(format!(
            "invalid value '{s}' for '--verb': possible values are: {}",
            crate::rc::RC_VERBS.join(", ")
        ))
    }
}

/// Parse `--since <duration>` (`30m`, `2h`, `7d`).
pub(crate) fn parse_since_duration_ms(s: &str) -> Result<i64, String> {
    let bad = || {
        format!(
            "kj ledger: invalid --since {s:?} — use an integer followed by m/h/d, e.g. 30m, 2h, 7d"
        )
    };
    if s.is_empty() {
        return Err(bad());
    }
    let unit = s.chars().next_back().expect("checked non-empty above");
    let digits = &s[..s.len() - unit.len_utf8()];
    let n: i64 = digits.parse().map_err(|_| bad())?;
    if n <= 0 {
        return Err(bad());
    }
    let per_unit_ms: i64 = match unit {
        'm' => 60_000,
        'h' => 3_600_000,
        'd' => 86_400_000,
        _ => return Err(bad()),
    };
    n.checked_mul(per_unit_ms).ok_or_else(bad)
}

fn since_cutoff_ms(duration_ms: i64) -> i64 {
    kaijutsu_types::now_millis() as i64 - duration_ms
}

fn truncation_notice(shown: usize, total: i64, extra_flags: &str) -> Option<String> {
    if (shown as i64) < total {
        Some(format!(
            "showing {shown} of {total} — raise with --limit, or narrow with --since{extra_flags}"
        ))
    } else {
        None
    }
}

/// One `SignalRow` as `.data` JSON — shared by `--signals` on `list` and
/// `show`, so the two commands never drift on what a signal looks like on
/// the wire.
fn signal_row_json(s: &approval_ledger::types::SignalRow) -> serde_json::Value {
    serde_json::json!({
        "seq": s.seq,
        "source_kind": s.source_kind.to_string(),
        "source_id": s.source_id,
        "model_id": s.model_id,
        "weight_hash": s.weight_hash,
        "stmt_seq": s.stmt_seq,
        "cmd_seq": s.cmd_seq,
        "label": s.label,
        "score": s.score,
        "verdict": s.verdict.to_string(),
    })
}

/// Only compact the familiar execution/verb origins when no rich or unusual
/// state is attached; everything else falls back to the full text view so
/// decision-relevant context is never dropped.
fn can_compact_ask(
    detail: &kaijutsu_types::AskDetail,
    has_result_review: bool,
    has_completion_notice: bool,
    show_signals: bool,
) -> bool {
    let ask = &detail.summary;
    if show_signals || has_result_review || has_completion_notice {
        return false;
    }
    if !matches!(ask.origin, AskOrigin::ShellGate | AskOrigin::KjVerb | AskOrigin::Hook) {
        return false;
    }
    if ask.context_id.is_none() || ask.requester.is_none() {
        return false;
    }
    if detail.publication_abandoned.is_some() || !detail.reassignments.is_empty() {
        return false;
    }
    if detail.decision.as_ref().and_then(|d| d.auto_reason.as_deref()).is_some() {
        return false;
    }
    true
}

fn format_ask_compact(detail: &kaijutsu_types::AskDetail, denial_reason: Option<&str>) -> String {
    let ask = &detail.summary;
    let context_id = ask.context_id.expect("checked by can_compact_ask");
    let requester = ask.requester.as_ref().expect("checked by can_compact_ask");

    let mut header = format!("ask {} [{}] {}", ask.request_id, ask.status, ask.origin);
    match (detail.instance.as_deref(), detail.tool.as_deref()) {
        (Some(inst), Some(tool)) => header.push_str(&format!(" {inst}.{tool}")),
        (None, Some(tool)) => header.push_str(&format!(" {tool}")),
        (Some(inst), None) => header.push_str(&format!(" {inst}")),
        (None, None) => {}
    }

    let mut who = format!("ctx={context_id} req={}({})", requester.name, requester.id);
    match &ask.performer {
        Some(p) if p.id != requester.id => who.push_str(&format!(" perf={}({})", p.name, p.id)),
        Some(_) => {}
        None => who.push_str(" perf=-"),
    }
    if let Some(r) = &ask.reviewer {
        who.push_str(&format!(" rev={}({})", r.name, r.id));
    }
    if let Some(root) = &ask.lineage_root
        && ask.reviewer.as_ref().map(|r| r.id) != Some(root.id)
    {
        who.push_str(&format!(" root={}({})", root.name, root.id));
    }

    let mut lines = vec![header, who];
    if let Some(label) = detail.label.as_deref()
        && detail.exec_source.as_deref() != Some(label)
    {
        lines.push(format!("label: {label}"));
    }
    if let Some(cwd) = detail.cwd.as_deref() {
        lines.push(format!("cwd: {cwd}"));
    }
    if !detail.env.is_empty() {
        let multiline_env = detail.env.iter().any(|e| {
            e.value.as_deref().is_some_and(|v| v.contains('\n'))
        });
        if multiline_env {
            for e in &detail.env {
                match &e.value {
                    Some(v) => lines.push(format!("env: {}={v:?}", e.name)),
                    None => lines.push(format!("env: {} unset", e.name)),
                }
            }
        } else {
            let parts: Vec<String> = detail
                .env
                .iter()
                .map(|e| match &e.value {
                    Some(v) => format!("{}={v:?}", e.name),
                    None => format!("{} unset", e.name),
                })
                .collect();
            lines.push(format!("env: {}", parts.join(" ")));
        }
    }
    if let Some(exec_source) = detail.exec_source.as_deref() {
        if exec_source.contains('\n') {
            lines.push(format!("exec:\n{exec_source}"));
        } else {
            lines.push(format!("exec: {exec_source}"));
        }
    }
    for statement in &ask.statements {
        if ask.statements.len() == 1 && detail.exec_source.as_deref() == Some(statement.as_str()) {
            continue;
        }
        lines.push(format!("stmt: {statement}"));
    }
    // The description is not only a preview of exec/statements: a shell ask
    // embeds its captured stdin there, and a hook or verb can append a note
    // the structured fields do not repeat. Keep it verbatim so the compact
    // view never asks a reviewer to approve text they have not seen.
    if !ask.description.is_empty() {
        if ask.description.contains('\n') {
            lines.push(format!("desc:\n{}", ask.description));
        } else {
            lines.push(format!("desc: {}", ask.description));
        }
    }
    let decision = detail.decision.as_ref();
    if let Some(decided) = decision.and_then(|d| d.option.as_deref()) {
        let mut line = format!("decided: {decided}");
        if let Some(by) = decision.and_then(|d| d.decided_by.as_ref()) {
            line.push_str(&format!(" by {}({})", by.name, by.id));
        }
        lines.push(line);
    }
    if let Some(reason) = denial_reason {
        lines.push(format!("reason: {reason}"));
    }
    if matches!(ask.status, AskStatus::Allowed | AskStatus::Denied) {
        match detail.redeemed_at_ms {
            Some(at) => lines.push(format!("redeemed: {at}")),
            None if detail.exec_source.is_some() && ask.status == AskStatus::Allowed => {
                lines.push("redeemed: no (pending worker)".into())
            }
            None => lines.push("redeemed: no".into()),
        }
    }
    lines.join("\n")
}

#[derive(Subcommand, Debug)]
enum LedgerCommand {
    /// List asks. By default, shows pending asks. Excludes claimed asks unless `--status claimed` is passed.
    List {
        /// Show decided asks instead of pending asks.
        #[arg(long)]
        history: bool,
        /// Maximum number of rows to return (default: 20).
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Only include asks created within this duration of now (e.g. 30m, 2h, 7d).
        #[arg(long)]
        since: Option<String>,
        /// Only include asks from this origin.
        #[arg(long)]
        origin: Option<OriginArg>,
        /// Only include asks in this status.
        #[arg(long)]
        status: Option<StatusArg>,
        /// Attach each ask's signal rows and nest output under `{ask, signals}`.
        #[arg(long)]
        signals: bool,
        /// Only include asks the caller is authorized to answer (excludes self-authored asks and asks routed to another reviewer).
        #[arg(long)]
        answerable: bool,
    },
    /// Show one pending or decided ask, its statement, identities, decision
    /// and any denial reason, execution inputs, publication abandonment, and
    /// completion delivery.
    /// Result reviews include captured execution and the settled result, even
    /// when the command authored no transcript pair.
    Show {
        /// Ask ids to show. Multiple ids show in the compact form, so they
        /// take neither --verbose nor --json.
        /// Request ids come from `kj ledger list`.
        #[arg(required = true)]
        request_ids: Vec<String>,
        /// Also show every advisory signal attached to this ask (a rule
        /// that almost matched, a classifier's read) — informational only,
        /// never itself a gate. Off by default.
        #[arg(long)]
        signals: bool,
        /// Show the full text view and attach structured `.data`.
        #[arg(long)]
        verbose: bool,
        /// Attach structured `.data` for `--json` callers.
        #[arg(long)]
        json: bool,
    },
    /// Allow one ask (claims it first; exactly one answerer wins).
    Allow {
        /// The ask to allow. Request ids come from `kj ledger list`.
        request_id: String,
        /// Remember this decision as a standing rule, so future matching
        /// asks decide without asking anyone. Refused when any covered
        /// statement has a free variable, and for `character` when a kj
        /// command is not one that scope covers; the decision on THIS ask
        /// still stands either way. Off by default. Undo with `kj ledger
        /// forget`.
        #[arg(long)]
        remember: Option<RememberScopeArg>,
        /// With --remember: remember the command family instead of the
        /// exact text — `kj handoff note`, `git push` — so any future
        /// call of that family decides the same way, whatever its
        /// arguments. Refused when a command has a redirect, a background
        /// flag, a heredoc or a non-plain argument; the decision on THIS
        /// ask still stands.
        #[arg(long, requires = "remember")]
        family: bool,
        /// Show the full receipt text and attach structured `.data`.
        #[arg(long)]
        verbose: bool,
        /// Attach structured `.data` for `--json` callers.
        #[arg(long)]
        json: bool,
    },
    /// Deny one ask. Nothing runs.
    Deny {
        /// The ask to deny. Request ids come from `kj ledger list`.
        request_id: String,
        /// Give the asking model a reason in the denial. `kj ledger show`
        /// also shows it. Omit this option to deny without a reason.
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
        /// Save a standing rule that denies future matching asks without
        /// asking again. Off by default. Undo with `kj ledger forget`.
        #[arg(long)]
        remember: Option<RememberScopeArg>,
        /// With --remember, match the command family instead of the exact text.
        /// A redirect, background flag, heredoc, or non-plain argument prevents
        /// saving the rule but does not change this denial.
        #[arg(long, requires = "remember")]
        family: bool,
        /// Record that the reviewer's prompt was canceled. Cannot be combined
        /// with --remember or --reason.
        #[arg(long, conflicts_with_all = ["remember", "reason"])]
        cancelled: bool,
        /// Show the full receipt text and attach structured `.data`.
        #[arg(long)]
        verbose: bool,
        /// Attach structured `.data` for `--json` callers.
        #[arg(long)]
        json: bool,
    },
    /// Withdraw a pending ask you performed or requested. Nothing runs.
    Cancel {
        /// The ask to withdraw.
        request_id: String,
    },
    /// Pass a pending ask up the supervisor chain to the next holder above its
    /// reviewer. The assigned reviewer, the holder of the ask context's
    /// supervisor, or its lineage root may escalate.
    Escalate {
        /// The ask to reassign.
        request_id: String,
        /// The live character who will review the ask next, instead of the
        /// next holder up; naming yourself takes the ask over. Only the
        /// lineage root of the ask's context may use it
        #[arg(long)]
        to: Option<String>,
    },
    /// List the gate rules in force for this context: standing rules a
    /// human taught (exact-text and family, newest first, capped at
    /// `--limit`, default 20), then the gate.toml sections this context's
    /// performer reads ([global], [rc.<dir>], [character.<name>], [root])
    /// and their tiers, and any section that applies to nobody. Each names
    /// the layer that decides it.
    Rules {
        /// Newest N rules. Default 20.
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Only rules created within this long of now: an integer plus
        /// m/h/d, e.g. 30m, 2h, 7d. No absolute timestamps.
        #[arg(long)]
        since: Option<String>,
    },
    /// Forget a standing rule so its statement escalates to a human again.
    /// Only the character that made the rule can forget it.
    Forget {
        /// The rule to forget. Rule ids come from `kj ledger rules`.
        rule_id: String,
    },
    // A bare positional rather than a `--run` flag, to match `Show`'s shape:
    // the same list-vs-show split as the ask verbs, applied to the run log.
    /// List rc lifecycle runs, most recent first (default limit 20).
    /// With a run id, show script results and pending settlement.
    Runs {
        /// Show this run's per-script detail instead of the run listing.
        /// Run ids come from `kj ledger runs`. Lists all runs when omitted.
        run_id: Option<String>,
        /// Newest N runs. Default 20.
        #[arg(long, default_value_t = 20)]
        limit: u32,
        /// Only runs started within this long of now: an integer plus
        /// m/h/d, e.g. 30m, 2h, 7d. No absolute timestamps.
        #[arg(long)]
        since: Option<String>,
        /// Only runs for this context, archived or not. Accepts `.`
        /// (current), `.supervisor`, a label, or an id as `kj context list`
        /// prints it.
        #[arg(long)]
        context: Option<String>,
        /// Only runs for this rc lifecycle verb (create, fork, ...).
        #[arg(long, value_parser = parse_verb_arg)]
        verb: Option<String>,
    },
    /// List council bumps: for each context, its streak of bumps in a row,
    /// their flavors, and the council's `undo` read of the last one. With
    /// `--context`, that context's judged submissions, newest first. A bump has
    /// no ask, so `kj ledger list` does not show it.
    Bumps {
        /// Show this context's submissions instead of the per-context summary.
        /// Accepts `.` (current), a label, or a hex id prefix.
        #[arg(long)]
        context: Option<String>,
        /// Only submissions judged within this long of now: an integer plus
        /// m/h/d, e.g. 30m, 2h, 7d.
        #[arg(long, default_value = "24h")]
        since: String,
        /// Read at most this many submissions, newest first.
        #[arg(long, default_value_t = 200)]
        limit: u32,
    },
    /// Advisory signals — a rule that almost matched, a classifier's risk
    /// read — attached to an ask but never themselves a gate.
    Signal {
        #[command(subcommand)]
        command: SignalCommand,
    },
}

#[derive(Subcommand, Debug)]
enum SignalCommand {
    // Hook/classifier design notes and schema references:
    // scoring pipeline hooks call this after scoring commands.
    // Maps to approval_ask_statements.stmt_seq, approval_statement_commands.cmd_seq, approval_ledger, kube_ordinal_v8.
    /// Record an advisory signal on an ask.
    Add {
        /// Statement text for the signal.
        statement: String,
        /// Source identifier producing this signal.
        #[arg(long = "source-id")]
        source_id: Option<String>,
        /// Model identifier that scored the statement.
        #[arg(long = "model-id")]
        model_id: Option<String>,
        /// Scoring checkpoint weight hash.
        #[arg(long = "weight-hash")]
        weight_hash: Option<String>,
        /// Winning label from the scorer.
        #[arg(long)]
        label: Option<String>,
        /// Winning label score.
        #[arg(long)]
        score: Option<f64>,
        /// Statement sequence index (0-based) judged by this signal.
        #[arg(long = "stmt-seq")]
        stmt_seq: Option<i64>,
        /// Command sequence index (0-based) judged by this signal.
        #[arg(long = "cmd-seq")]
        cmd_seq: Option<i64>,
        /// Signal recommendation: escalate, deny, or allow (advisory only).
        #[arg(long, value_enum)]
        verdict: SignalVerdictArg,
        /// Create a new ask already decided allowed, carrying this signal.
        #[arg(long = "auto-allow")]
        auto_allow: bool,
        /// Attach this signal to an existing ask by request identifier.
        #[arg(long = "request-id")]
        request_id: Option<String>,
    },
}

impl KjDispatcher {
    pub(crate) async fn dispatch_ledger(&self, argv: &[String], caller: &KjCaller) -> KjResult {
        let parsed = match super::parse_or_help::<LedgerArgs>("ledger", argv) {
            Ok(parsed) => parsed,
            Err(answer) => return answer,
        };
        match parsed.command {
            LedgerCommand::List { history, limit, since, origin, status, signals, answerable } => {
                self.ledger_list(history, limit, since.as_deref(), origin, status, signals, answerable, caller)
            }
            LedgerCommand::Show { request_ids, signals, verbose, json } => {
                self.ledger_show(&request_ids, signals, verbose, json)
            }
            LedgerCommand::Allow { request_id, remember, family, verbose, json } => {
                self.ledger_decide(&request_id, AskVerdict::Allow, caller, remember, family, None, verbose, json)
            }
            LedgerCommand::Deny { request_id, reason, remember, family, cancelled, verbose, json } => {
                let verdict = if cancelled { AskVerdict::PromptCancelled } else { AskVerdict::Deny };
                self.ledger_decide(&request_id, verdict, caller, remember, family, reason.as_deref(), verbose, json)
            }
            LedgerCommand::Cancel { request_id } => self.ledger_cancel(&request_id, caller),
            LedgerCommand::Escalate { request_id, to } => self.ledger_escalate(&request_id, to.as_deref(), caller).await,
            LedgerCommand::Rules { limit, since } => {
                self.ledger_rules(limit, since.as_deref(), caller).await
            }
            LedgerCommand::Forget { rule_id } => self.ledger_forget(caller, &rule_id),
            LedgerCommand::Runs { run_id, limit, since, context, verb } => match run_id {
                Some(id) => self.ledger_run_show(&id),
                None => self.ledger_runs_list(caller, limit, since.as_deref(), context.as_deref(), verb.as_deref()),
            },
            LedgerCommand::Bumps { context, since, limit } => self.ledger_bumps(caller, context.as_deref(), &since, limit),
            LedgerCommand::Signal { command } => match command {
                SignalCommand::Add {
                    statement,
                    source_id,
                    model_id,
                    weight_hash,
                    label,
                    score,
                    stmt_seq,
                    cmd_seq,
                    verdict,
                    auto_allow,
                    request_id,
                } => self.ledger_signal_add(
                    caller,
                    &statement,
                    source_id,
                    model_id,
                    weight_hash,
                    label,
                    score,
                    stmt_seq,
                    cmd_seq,
                    verdict,
                    auto_allow,
                    request_id.as_deref(),
                ),
            },
        }
    }

    /// `kj ledger list`. `--status` fully determines both which single
    /// status is queried AND the listing's mode: a status is queue-style
    /// (oldest first, the order you drain a work queue in) unless it's
    /// terminal, in which case it's history-style (newest first) — its own
    /// terminality decides that, so `--status allowed` alone switches to
    /// history and `--status claimed` alone stays queue-style, and
    /// `--history` never needs to be passed alongside either. Without
    /// `--status`, the bare `--history` flag picks between the two modes
    /// this command has always had: the default pending-only queue, or
    /// the four-terminal-status history view.
    #[allow(clippy::too_many_arguments)]
    fn ledger_list(
        &self,
        history: bool,
        limit: u32,
        since: Option<&str>,
        origin: Option<OriginArg>,
        status: Option<StatusArg>,
        show_signals: bool,
        answerable_only: bool,
        caller: &KjCaller,
    ) -> KjResult {
        let since_ms = match since {
            Some(s) => match parse_since_duration_ms(s) {
                Ok(ms) => Some(since_cutoff_ms(ms)),
                Err(e) => return KjResult::Err(e),
            },
            None => None,
        };

        let origin = match origin.map(|o| crate::ledger_view::ask_origin(o.to_ledger())) {
            Some(None) => return KjResult::Err("kj ledger list: that origin is not listed here".into()),
            Some(Some(origin)) => Some(origin),
            None => None,
        };
        let filter = AskFilter {
            view: if history { AskView::History } else { AskView::Queue },
            status: status.map(|s| crate::kj::gate::ask_status(s.to_ledger())),
            origin,
            since_ms,
            limit: if answerable_only { None } else { Some(limit) },
        };
        let newest_first = match status {
            Some(s) => s.to_ledger().is_terminal(),
            None => history,
        };
        let is_default_pending = status.is_none() && !history;
        let (rows, total) = {
            let db = self.kernel_db.lock();
            match crate::ledger_view::list_asks(&db, &filter) {
                Ok(listing) => {
                    if answerable_only {
                        let subject = filter_subject(&db, caller);
                        let caller_is_root = db
                            .get_character(subject)
                            .ok()
                            .flatten()
                            .is_some_and(|c| c.is_live_root());
                        let mut filtered: Vec<_> = listing
                            .asks
                            .into_iter()
                            .filter(|r| {
                                let self_authored = r.performer.as_ref().map(|p| p.id) == Some(subject);
                                if self_authored {
                                    return false;
                                }
                                if caller_is_root {
                                    return true;
                                }
                                let is_reviewer = r.reviewer.as_ref().map(|p| p.id) == Some(subject);
                                let unassigned = r.reviewer.is_none();
                                let is_lineage_root = r.lineage_root.as_ref().map(|p| p.id) == Some(subject);
                                is_reviewer || unassigned || is_lineage_root
                            })
                            .collect();
                        let total = filtered.len() as u64;
                        filtered.truncate(limit as usize);
                        (filtered, total)
                    } else {
                        (listing.asks, listing.total)
                    }
                }
                Err(e) => return KjResult::Err(format!("kj ledger list: {e}")),
            }
        };

        // `--signals` fetches every listed row's advisory signals — one
        // query per row, acceptable at `--limit`'s default (20) and never
        // unbounded (the same cap that bounds the listing itself). Off by
        // default: most listings don't want per-row detail, and `.data`'s
        // shape stays the plain array-of-ids convention every other kj
        // list command uses unless a caller opts into more.
        let signals_by_row: Vec<Vec<approval_ledger::types::SignalRow>> = if show_signals {
            let db = self.kernel_db.lock();
            let conn = db.conn_for_ledger();
            let mut out = Vec::with_capacity(rows.len());
            for r in &rows {
                match approval_ledger::ask::list_signals(conn, &r.request_id) {
                    Ok(s) => out.push(s),
                    Err(e) => return KjResult::Err(format!("kj ledger list: {e}")),
                }
            }
            out
        } else {
            Vec::new()
        };

        let data = if show_signals {
            serde_json::Value::Array(
                rows.iter()
                    .zip(signals_by_row.iter())
                    .map(|(r, sigs)| {
                        serde_json::json!({
                            "request_id": r.request_id.clone(),
                            "signals": sigs.iter().map(signal_row_json).collect::<Vec<_>>(),
                        })
                    })
                    .collect(),
            )
        } else {
            serde_json::Value::Array(
                rows.iter()
                    .map(|r| serde_json::json!(r.request_id.clone()))
                    .collect(),
            )
        };
        let mut rows = rows;
        for row in &mut rows {
            // A drift ask states the drift's text; kj holds no key that reads a held body.
            self.kernel().conceal_ask_body_for_kj(row);
        }
        if rows.is_empty() {
            let msg = if is_default_pending {
                "(no pending approvals)"
            } else if newest_first {
                "(no decided asks)"
            } else {
                "(no matching asks)"
            };
            return KjResult::ok_with_data(msg.to_string(), data);
        }
        let mut lines = vec![if show_signals {
            format!("  {:<38}  {:<8}  {:<9}  {:<7}  {}", "REQUEST", "ORIGIN", "STATUS", "SIGNALS", "DESCRIPTION")
        } else {
            format!("  {:<38}  {:<8}  {:<9}  {}", "REQUEST", "ORIGIN", "STATUS", "DESCRIPTION")
        }];
        for (i, r) in rows.iter().enumerate() {
            if show_signals {
                lines.push(format!(
                    "  {:<38}  {:<8}  {:<9}  {:<7}  {}",
                    r.request_id,
                    r.origin,
                    r.status,
                    signals_by_row[i].len(),
                    r.description,
                ));
            } else {
                lines.push(format!(
                    "  {:<38}  {:<8}  {:<9}  {}",
                    r.request_id,
                    r.origin,
                    r.status,
                    r.description,
                ));
            }
        }
        lines.push(String::new());
        if let Some(notice) = truncation_notice(rows.len(), total as i64, "/--origin/--status") {
            lines.push(notice);
            lines.push(String::new());
        }
        if newest_first {
            lines.push("see full detail with: kj ledger show '<request-id>'".into());
        } else {
            lines.push("answer with: kj ledger allow '<request-id>'  |  kj ledger deny '<request-id>'".into());
        }
        KjResult::ok_with_data(lines.join("\n"), data)
    }

    fn ledger_show(&self, request_ids: &[String], show_signals: bool, verbose: bool, json: bool) -> KjResult {
        let compact = !verbose && !json;
        if !compact {
            if request_ids.len() > 1 {
                return KjResult::Err("kj ledger show: multiple request ids require compact mode (omit --verbose/--json)".into());
            }
            return match self.ledger_show_one(&request_ids[0], show_signals, false) {
                Ok((text, Some(data), _)) => KjResult::ok_with_data(text, data),
                Ok((text, None, _)) => KjResult::ok(text),
                Err(err) => KjResult::Err(err),
            };
        }
        if request_ids.len() == 1 {
            return match self.ledger_show_one(&request_ids[0], show_signals, true) {
                Ok((mut text, _, was_compacted)) => {
                    if was_compacted {
                        text.push_str("\n(--verbose for full detail)");
                    }
                    KjResult::ok(text)
                }
                Err(err) => KjResult::Err(err),
            };
        }
        let mut sections = Vec::with_capacity(request_ids.len());
        let mut any_err = false;
        let mut any_compacted = false;
        for id in request_ids {
            match self.ledger_show_one(id, show_signals, true) {
                Ok((text, _, was_compacted)) => {
                    any_compacted |= was_compacted;
                    sections.push(text);
                }
                Err(err) => {
                    any_err = true;
                    sections.push(format!("error: {err}"));
                }
            }
        }
        let mut out = sections.join("\n---\n");
        if any_compacted {
            out.push_str("\n(--verbose for full detail)");
        }
        if any_err { KjResult::Err(out) } else { KjResult::ok(out) }
    }

    fn ledger_show_one(
        &self,
        request_id: &str,
        show_signals: bool,
        compact: bool,
    ) -> Result<(String, Option<serde_json::Value>, bool), String> {
        let (detail, signal_rows, completion_notification, denial_reason) = {
            let db = self.kernel_db.lock();
            let detail = match crate::ledger_view::get_ask(&db, request_id) {
                Ok(Some(detail)) => detail,
                Ok(None) => return Err(format!("kj ledger: no such ask {request_id}")),
                Err(e) => return Err(format!("kj ledger show: {e}")),
            };
            let signal_rows = if show_signals {
                match approval_ledger::ask::list_signals(db.conn_for_ledger(), request_id) {
                    Ok(s) => s,
                    Err(e) => return Err(format!("kj ledger show: {e}")),
                }
            } else {
                Vec::new()
            };
            let completion_notification = match crate::runtime::completion_notice::summary(&db,
                &crate::runtime::completion_notice::Source::Approval(request_id.into())) {
                Ok(notice) => notice,
                Err(error) => return Err(format!("kj ledger show: {error}")),
            };
            let denial_reason = match approval_ledger::ask::denial_reason(db.conn_for_ledger(), request_id) {
                Ok(reason) => reason,
                Err(error) => return Err(format!("kj ledger show: {error}")),
            };
            (detail, signal_rows, completion_notification, denial_reason)
        };
        let mut detail = detail;
        let (was_concealed, mut completion_notification, mut denial_reason) = (false, completion_notification, denial_reason);
        {
            let db = self.kernel_db.lock();
            crate::ledger_view::conceal_ask_detail(
                &db,
                &mut detail,
                &crate::runtime::console_assist::ReadAs::Other,
            );
        }
        let was_concealed = was_concealed
            || (detail.summary.context_id.is_none()
                && detail.summary.description == crate::runtime::console_assist::HELD_PLACEHOLDER);
        if was_concealed {
            completion_notification = None;
            denial_reason = None;
            detail.summary.description = crate::runtime::console_assist::HELD_KJ_PLACEHOLDER.to_string();
        } else {
            self.kernel().conceal_ask_body_for_kj(&mut detail.summary);
        }
        let ask = &detail.summary;
        let result_review = if ask.origin == AskOrigin::HookResult {
            let Some(context) = ask.context_id else {
                return Err("kj ledger show: result review has a malformed context id".into());
            };
            match self.kernel().shell_operations().result_review_for_ask(request_id, context) {
                Ok(review) => review,
                Err(error) => return Err(format!("kj ledger show: {error}")),
            }
        } else { None };
        if compact && can_compact_ask(&detail, result_review.is_some(), completion_notification.is_some(), show_signals) {
            return Ok((format_ask_compact(&detail, denial_reason.as_deref()), None, true));
        }
        let context_display = match (ask.context_id, was_concealed, ask.origin) {
            (Some(context), _, _) => context.to_string(),
            // Withheld from this reader, not malformed.
            (None, true, _) | (None, _, AskOrigin::Refusal) => "-".to_string(),
            (None, false, _) => "<malformed context id>".to_string(),
        };
        // A reader who may not see the ask's principals gets none (see `conceal_ask_body`).
        let requester = ask.requester.as_ref();
        let mut lines = vec![
            format!("request:    {}", ask.request_id),
            format!("status:     {}", ask.status),
            format!("origin:     {}", ask.origin),
            format!(
                "tool:       {}.{}",
                detail.instance.as_deref().unwrap_or("-"),
                detail.tool.as_deref().unwrap_or("-")
            ),
            format!("label:      {}", detail.label.as_deref().unwrap_or("-")),
            // `context` and `principal` are two thirds of what
            // `find_redeemable` matches on, and the only reason to print
            // them here: an answered ask that mints a second ask instead of
            // redeeming has one of them differing, and no other verb shows
            // either.
            format!("context:    {context_display}"),
            format!("principal:  {}", requester.map_or_else(|| "-".to_string(), |r| format!("{} ({})", r.id, r.name))),
        ];
        for (label, who) in [("performer: ", &ask.performer), ("reviewer:  ", &ask.reviewer)] {
            match who {
                Some(p) => lines.push(format!("{label} {} ({})", p.id, p.name)),
                None => lines.push(format!("{label} -")),
            }
        }
        lines.push(format!("lineage_root: {}", ask.lineage_root.as_ref().map_or_else(
            || "-".to_string(), |root| format!("{} ({})", root.id, root.name))));
        lines.push(format!("description: {}", ask.description));
        if let Some(call) = &ask.tool_call_block_id {
            lines.push(format!("tool_call:  {}", call.to_key()));
        }
        for statement in &ask.statements {
            lines.push(format!("statement:  {statement}"));
        }
        // What an allow actually runs — the source, the directory, and the
        // free variables' recorded values. Omitted line by line when the
        // ask carries nothing for it.
        if let Some(exec_source) = &detail.exec_source {
            lines.push(format!("exec_source: {exec_source}"));
        }
        if let Some(cwd) = &detail.cwd {
            lines.push(format!("cwd:        {cwd}"));
        }
        for e in &detail.env {
            match &e.value {
                Some(v) => lines.push(format!("env:        {}={v:?}", e.name)),
                None => lines.push(format!("env:        {} unset", e.name)),
            }
        }
        let decision = detail.decision.as_ref();
        if let Some(decided) = decision.and_then(|d| d.option.as_deref()) {
            lines.push(format!("decided:    {decided}"));
        }
        if let Some(by) = decision.and_then(|d| d.decided_by.as_ref()) {
            lines.push(format!("decided_by: {} ({})", by.id, by.name));
        }
        if let Some(reason) = decision.and_then(|d| d.auto_reason.as_deref()) {
            lines.push(format!("auto:       {reason}"));
        }
        if let Some(reason) = &denial_reason {
            lines.push(format!("reason:     {reason}"));
        }
        for moved in &detail.reassignments {
            let from = moved.from.as_ref().map_or("-", |p| p.name.as_str());
            lines.push(format!("reassigned: {from} -> {} by {} at {}", moved.to.name, moved.by.name, moved.at_ms));
        }
        if let Some(reason) = &detail.publication_abandoned {
            lines.push(format!("publication: abandoned — {reason}"));
        }
        if let Some(notice) = &completion_notification {
            let status = notice["status"].as_str().expect("notification summary supplies its status");
            lines.push(format!("completion: {status}"));
            if let Some(block) = notice["block_id"].as_str() { lines.push(format!("notice:     {block}")); }
            if let Some(reason) = notice["reason"].as_str() { lines.push(format!("delivery:   {reason}")); }
        }
        // Only a decided ask can be spent, so `redeemed: no` on a pending
        // one would state a fact about a question nobody has answered.
        if matches!(ask.status, AskStatus::Allowed | AskStatus::Denied) {
            match detail.redeemed_at_ms {
                Some(at) => lines.push(format!("redeemed:   {at}")),
                // An allowed stored command is the approval worker's to run;
                // a caller's retry cannot collect it.
                None if detail.exec_source.is_some() && ask.status == AskStatus::Allowed => {
                    lines.push("redeemed:   no — the approval worker has not run it yet".into())
                }
                None => lines.push("redeemed:   no — this answer is still redeemable".into()),
            }
        }
        if show_signals {
            for s in &signal_rows {
                // Clause position: `stmt#cmd` when both are known, `stmt`
                // alone when only the statement is, `-` when the signal
                // speaks to the whole ask (both nullable — see `NewSignal`).
                let clause = match (s.stmt_seq, s.cmd_seq) {
                    (Some(stmt), Some(cmd)) => format!("{stmt}#{cmd}"),
                    (Some(stmt), None) => stmt.to_string(),
                    (None, _) => "-".to_string(),
                };
                lines.push(format!(
                    "signal:     {} {} clause={} label={} score={} verdict={}",
                    s.source_kind,
                    s.source_id.as_deref().unwrap_or("-"),
                    clause,
                    s.label.as_deref().unwrap_or("-"),
                    s.score.map(|v| v.to_string()).unwrap_or_else(|| "-".to_string()),
                    s.verdict,
                ));
            }
        }
        let principal = |p: Option<&kaijutsu_types::PrincipalRef>| (p.map(|p| p.id.to_string()), p.map(|p| p.name.clone()));
        let (actor_id, actor_name) = principal(ask.performer.as_ref());
        let (reviewer_id, reviewer_name) = principal(ask.reviewer.as_ref());
        let (lineage_root_id, lineage_root_name) = principal(ask.lineage_root.as_ref());
        let (decided_by, decided_by_name) = principal(decision.and_then(|d| d.decided_by.as_ref()));
        let mut data = serde_json::json!({
            "request_id": ask.request_id,
            "context_id": ask.context_id.map(|c| c.to_string()),
            "principal_id": requester.map(|r| r.id.to_string()),
            "principal_name": requester.map(|r| r.name.clone()),
            "actor_id": actor_id,
            "actor_name": actor_name,
            "reviewer_id": reviewer_id,
            "reviewer_name": reviewer_name,
            "lineage_root_id": lineage_root_id,
            "lineage_root_name": lineage_root_name,
            "created_at": ask.created_at_ms,
            "decided_at": ask.decided_at_ms,
            "decided_by": decided_by,
            "decided_by_name": decided_by_name,
            "decided_option": decision.and_then(|d| d.option.clone()),
            "decision_reason": denial_reason,
            "remember_scope": decision.and_then(|d| d.remember_scope.clone()),
            "redeemed_at": detail.redeemed_at_ms,
            "publication_abandoned": detail.publication_abandoned,
            "completion_notification": completion_notification,
            "status": ask.status.as_str(),
            "origin": ask.origin.as_str(),
            "instance": detail.instance,
            "tool": detail.tool,
            "hook_id": detail.hook_id,
            "tool_call_block_id": ask.tool_call_block_id.map(|b| b.to_key()),
            "description": ask.description,
            "authorized_label": detail.label,
            "statements": ask.statements,
            "exec_source": detail.exec_source,
            "cwd": detail.cwd,
            "env": detail.env.iter().map(|e| serde_json::json!({
                "name": e.name,
                "value": e.value,
            })).collect::<Vec<_>>(),
            "reassignments": detail.reassignments.iter().map(|m| serde_json::json!({
                "from": m.from.as_ref().map(|p| p.id.to_string()),
                "to": m.to.id.to_string(),
                "by": m.by.id.to_string(),
                "at": m.at_ms,
            })).collect::<Vec<_>>(),
        });
        if let Some(mut review) = result_review {
            review.captured.hook = None;
            let captured = review.captured.envelope();
            let settled = review.settled.as_ref().map(|outcome| outcome.envelope());
            lines.push(format!("captured_result: {}", serde_json::to_string(&captured).expect("shell envelope serializes")));
            match &settled {
                Some(result) => lines.push(format!("settled_result: {}", serde_json::to_string(result).expect("shell envelope serializes"))),
                None => lines.push("settled_result: awaiting review processing".into()),
            }
            let key = match &review.operation_id {
                Some(id) => crate::shell_operations::RetentionKey::Operation(id.clone()),
                None => crate::shell_operations::RetentionKey::Review(review.review_id.clone()),
            };
            let retention_error = self.kernel().shell_operations().retention_error(&key);
            if let Some(error) = &retention_error { lines.push(format!("retention_error: {error}")); }
            data["result_review"] = serde_json::json!({
                "review_id": review.review_id, "operation_id": review.operation_id,
                "captured": captured, "settled": settled, "retention_error": retention_error,
            });
        }
        if ask.origin == AskOrigin::Drift {
            let block = match self.kernel_db.lock().approval_drift_block(request_id) {
                Ok(block) => block,
                Err(e) => return Err(format!("kj ledger show: {e}")),
            };
            let state = block.and_then(|block| {
                let snapshot = self.block_store().block_snapshots(block.context_id).ok()?
                    .into_iter().find(|b| b.id == block)?;
                Some(if snapshot.is_held_drift() { "held" } else if snapshot.excluded { "dismissed" } else { "released" })
            });
            lines.push(format!("drift_block: {}", block.map_or_else(|| "-".to_string(), |b| b.to_key())));
            lines.push(format!("drift:      {}", state.unwrap_or("not found")));
            data["drift"] = serde_json::json!({
                "block_id": block.map(|b| b.to_key()), "state": state,
            });
        }
        if ask.origin == AskOrigin::Board {
            let post = match self.kernel_db.lock().approval_board_post(request_id) {
                Ok(post) => post,
                Err(e) => return Err(format!("kj ledger show: {e}")),
            };
            let state = post.as_ref().and_then(|p| {
                if !self.block_store().contains(p.document_id) {
                    let _ = self.block_store().load_one_from_db(p.document_id);
                }
                let snapshot = self.block_store().get_block_snapshot(p.document_id, &p.block_id).ok()??;
                Some(if snapshot.status == kaijutsu_types::Status::Pending && snapshot.excluded {
                    "held"
                } else if snapshot.excluded {
                    "dismissed"
                } else {
                    "released"
                })
            });
            lines.push(format!(
                "board_post: {}",
                post.as_ref().map_or_else(|| "-".to_string(), |p| p.block_id.to_key())
            ));
            lines.push(format!("board:      {}", state.unwrap_or("not found")));
            data["board"] = serde_json::json!({
                "document_id": post.as_ref().map(|p| p.document_id.to_hex()),
                "board_id": post.as_ref().map(|p| p.board_id.to_hex()),
                "block_id": post.as_ref().map(|p| p.block_id.to_key()),
                "state": state,
            });
        }
        if show_signals {
            data["signals"] = serde_json::Value::Array(signal_rows.iter().map(signal_row_json).collect());
        }
        Ok((lines.join("\n"), (!compact).then_some(data), false))
    }

    fn ledger_cancel(&self, request_id: &str, caller: &KjCaller) -> KjResult {
        let span = tracing::info_span!(
            "approval.cancel",
            ask.id = %request_id,
            decision.actor.id = %caller.inv.actor_id,
            principal.id = tracing::field::Empty,
            actor.id = tracing::field::Empty,
            reviewer.id = tracing::field::Empty,
            context.id = tracing::field::Empty,
        );
        let _guard = span.enter();
        let result = {
            let db = self.kernel_db.lock();
            if let Some(message) = console_assist_refusal(db.conn_for_ledger(), request_id, caller.inv.actor_id, caller.inv.context_id) {
                return KjResult::Err(format!("kj ledger: {message}"));
            }
            approval_ledger::decide::cancel(db.conn_for_ledger(), request_id, caller.inv.actor_id.as_bytes())
        };
        match result {
            Ok(row) => {
                record_ask_identity(&span, &row.principal_id, row.actor_id.as_deref(), row.reviewer_id.as_deref(), &row.context_id);
                tracing::info!("approval ask cancelled");
                if row.origin == Origin::Board
                    && let Err(e) = crate::kj::board::settle_board_post_answer(self.kernel(), request_id, false)
                {
                    tracing::warn!(ask = %request_id, "could not dismiss held board post on cancel: {e}");
                }
                crate::kj::gate::announce_ledger_change(&self.kernel_db, self.kernel.ledger_flows());
                KjResult::ok_with_data(
                    format!("cancelled ask {request_id}; nothing ran"),
                    serde_json::json!({ "request_id": row.request_id, "status": row.status.to_string() }),
                )
            }
            Err(e) => KjResult::Err(format!("kj ledger: {e}")),
        }
    }

    /// `kj ledger escalate`: see [`escalate_ask`] for who may climb and who
    /// may name the next reviewer with `--to`.
    async fn ledger_escalate(&self, request_id: &str, to: Option<&str>, caller: &KjCaller) -> KjResult {
        let target = match to {
            Some(name) => match self.kernel_db.lock().get_character_by_name(name) {
                Ok(Some(character)) if character.retired_at.is_none() => Some(character.principal_id),
                Ok(Some(_)) => return KjResult::Err(format!("kj ledger: character '{name}' is retired")),
                Ok(None) => return KjResult::Err(format!("kj ledger: no character named '{name}'")),
                Err(e) => return KjResult::Err(format!("kj ledger: could not resolve character '{name}': {e}")),
            },
            None => None,
        };
        let user_key = self.kernel().session_acts_as_owner(caller.inv.session_id);
        match escalate_ask(self.kernel(), caller.inv.actor_id, request_id, target, user_key) {
            Ok(answered) => {
                let reviewer = answered.summary.reviewer.as_ref();
                let reviewer_name = reviewer.map(|r| r.name.clone()).unwrap_or_default();
                KjResult::ok_with_data(
                    format!("escalated ask {request_id} to {reviewer_name}"),
                    serde_json::json!({
                        "request_id": answered.summary.request_id,
                        "reviewer_id": reviewer.map(|r| r.id.to_string()),
                        "reviewer_name": reviewer_name,
                    }),
                )
            }
            Err(failure) => KjResult::Err(format!("kj ledger: {failure}")),
        }
    }

    /// Claim + decide one ask as the calling principal, then — only if
    /// `--remember` was given and the decide succeeded — try to generalize
    /// EVERY statement of the ask into a standing rule (step 2 of the
    /// module's design; see `learn_every_statement`'s doc for why this is
    /// all-or-nothing).
    ///
    /// `remember_scope` on the `decide` call is the audit record of what the
    /// human ASKED for, independent of whether a rule ended up existing —
    /// those are different facts and this keeps them separately true even
    /// when the rule write is refused below.
    #[allow(clippy::too_many_arguments)]
    fn ledger_decide(
        &self,
        request_id: &str,
        verdict: AskVerdict,
        caller: &KjCaller,
        remember: Option<RememberScopeArg>,
        family: bool,
        reason: Option<&str>,
        verbose: bool,
        json: bool,
    ) -> KjResult {
        let allow = verdict == AskVerdict::Allow;
        let remember = remember.map(|scope| Remember { scope: scope.to_scope(), family });
        let verb = if allow { "allow" } else { "deny" };
        let user_key = self.kernel().session_acts_as_owner(caller.inv.session_id);
        match decide_ask_with_reason(self.kernel(), caller.inv.actor_id, caller.inv.context_id, request_id, verdict, remember, reason, user_key) {
            Ok(mut answered) => {
                self.kernel().conceal_ask_body_for_kj(&mut answered.summary);
                let decided = if allow { "allowed" } else { "denied" };
                let cancelled = verdict == AskVerdict::PromptCancelled;
                let message = if verbose {
                    let mut message = format!("{decided} ask {request_id} ({})", answered.summary.description);
                    if let Some(remembered) = &answered.remembered {
                        message.push_str("; ");
                        message.push_str(&remembered.note);
                    }
                    message
                } else {
                    let mut message = format!(
                        "{decided} {request_id}{}",
                        if cancelled { " (cancelled)" } else { "" },
                    );
                    if let Some(remembered) = &answered.remembered {
                        message.push_str("; ");
                        message.push_str(&remembered.note);
                    }
                    message
                };
                if !verbose && !json {
                    return KjResult::ok(message);
                }
                let mut data = serde_json::json!({
                    "request_id": answered.summary.request_id,
                    "status": answered.summary.status.as_str(),
                    "verb": verb,
                });
                if let Some(remembered) = &answered.remembered {
                    data["remembered"] = serde_json::json!({ "learned": remembered.learned, "note": remembered.note });
                }
                KjResult::ok_with_data(message, data)
            }
            Err(failure) => KjResult::Err(format!("kj ledger: {failure}")),
        }
    }

    /// `kj ledger rules --limit/--since`, most recently created first.
    /// `kj ledger rules`: every rule with a verdict for the calling
    /// context, each naming the layer that decides it — the human-taught
    /// rules (exact text and family) first, newest first and capped by
    /// `--limit`, then the `gate.toml` sections the caller's performer reads
    /// and the tiers in force from them, then the sections that apply to
    /// nobody. `.data` is the learned rule ids, the ones `forget` takes.
    async fn ledger_rules(&self, limit: u32, since: Option<&str>, caller: &KjCaller) -> KjResult {
        let since_ms = match since {
            Some(s) => match parse_since_duration_ms(s) {
                Ok(ms) => Some(since_cutoff_ms(ms)),
                Err(e) => return KjResult::Err(e),
            },
            None => None,
        };
        let filter = approval_ledger::rules::RuleListFilter { since_ms, limit: limit as i64 };
        let gate_config = crate::kj::gate_policy::load_config(self.kernel.vfs(), self.kernel.kernel_db()).await;
        let (performer, digest_rules, family_rules, total, names) = {
            let db = self.kernel_db.lock();
            let performer = match crate::kj::gate_policy::performer_of(&db, caller.inv.context_id) {
                Ok(performer) => performer,
                Err(e) => return KjResult::Err(format!("kj ledger rules: {e}")),
            };
            let conn = db.conn_for_ledger();
            let (digest, t1) = match approval_ledger::rules::list_rules_filtered(conn, &filter) {
                Ok(r) => r,
                Err(e) => return KjResult::Err(format!("kj ledger rules: {e}")),
            };
            let (family, t2) = match approval_ledger::rules::list_family_rules_filtered(conn, &filter) {
                Ok(r) => r,
                Err(e) => return KjResult::Err(format!("kj ledger rules: {e}")),
            };
            // A character rule names its character beside the scope.
            let mut names: std::collections::HashMap<Vec<u8>, String> = std::collections::HashMap::new();
            for (scope, actor) in digest.iter().map(|r| (r.scope, &r.actor_id)).chain(family.iter().map(|r| (r.scope, &r.actor_id))) {
                if scope == RuleScope::Character && let Some(actor) = actor {
                    names.entry(actor.clone()).or_insert_with(|| character_name(&db, Some(actor)));
                }
            }
            (performer, digest, family, t1 + t2, names)
        };
        let scope_text = |scope: RuleScope, actor: &Option<Vec<u8>>| match (scope, actor) {
            (RuleScope::Character, Some(actor)) => format!("character {}", names[actor]),
            (RuleScope::Character, None) => "character (none recorded)".to_string(),
            (scope, _) => scope.as_str().to_string(),
        };

        // One list, newest first, cut to `--limit` across both kinds.
        // (key, verdict, layer, created_at, rule_id)
        let mut learned: Vec<(String, &'static str, String, i64, String)> = digest_rules
            .iter()
            .map(|r| {
                (
                    r.authorized_label.clone(),
                    if r.allow { "allow" } else { "deny" },
                    format!("user rule ({}, rule {})", scope_text(r.scope, &r.actor_id), r.rule_id),
                    r.created_at,
                    r.rule_id.clone(),
                )
            })
            .chain(family_rules.iter().map(|r| {
                (
                    r.family_key.clone(),
                    if r.allow { "allow" } else { "deny" },
                    format!("user family rule ({}, rule {})", scope_text(r.scope, &r.actor_id), r.rule_id),
                    r.created_at,
                    r.rule_id.clone(),
                )
            }))
            .collect();
        learned.sort_by_key(|r| std::cmp::Reverse(r.3));
        learned.truncate(limit as usize);
        let data = serde_json::Value::Array(
            learned.iter().map(|r| serde_json::json!(r.4.clone())).collect(),
        );

        let mut lines: Vec<String> = Vec::new();
        if learned.is_empty() {
            lines.push("(no active rules)".to_string());
        } else {
            lines.push(format!("  {:<40}  {:<7}  {}", "KEY", "VERDICT", "LAYER"));
            for (key, verdict, layer, _, _) in &learned {
                lines.push(format!("  {:<40}  {:<7}  {layer}", truncate_key(key), verdict));
            }
        }
        lines.push(String::new());
        if let Some(notice) = truncation_notice(learned.len(), total, "") {
            lines.push(notice);
            lines.push(String::new());
        }
        match &gate_config {
            Ok(config) => {
                lines.push(gate_layers_line(config, performer.as_ref()));
                let entries = config.entries_for(performer.as_ref());
                if entries.is_empty() {
                    lines.push("gate.toml: no tiers apply to this context".to_string());
                } else {
                    lines.push(format!("  {:<40}  {:<7}  {}", "GATE.TOML KEY", "VERDICT", "LAYER"));
                    for (layer, key, verdict) in entries {
                        lines.push(format!("  {:<40}  {:<7}  {layer}", truncate_key(&key), verdict));
                    }
                }
                if config.allows_uncovered(performer.as_ref()) {
                    lines.push(String::new());
                    lines.push(
                        "gate.toml sets uncovered = \"allow\" for this context: every statement \
                         no key above covers runs, and no ask reaches a human. It is for a \
                         sandboxed or throwaway kernel."
                            .to_string(),
                    );
                }
                let nobody = config.applies_to_nobody();
                if !nobody.is_empty() {
                    lines.push(String::new());
                    let named: Vec<String> = nobody.iter().map(|s| s.header()).collect();
                    lines.push(format!(
                        "gate.toml sections that apply to nobody, naming no rc directory or character: {}",
                        named.join(", ")
                    ));
                }
            }
            Err(e) => lines.push(format!("gate.toml: {e}")),
        }
        lines.push(String::new());
        lines.push(
            "builtin: every kj verb declaring Read, kj ledger, and kj … --help are allowed beneath these"
                .to_string(),
        );
        lines.push("forget with: kj ledger forget '<rule-id>'".into());
        KjResult::ok_with_data(lines.join("\n"), data)
    }

    fn ledger_forget(&self, caller: &KjCaller, rule_id: &str) -> KjResult {
        let result = {
            let db = self.kernel_db.lock();
            match approval_ledger::rules::revoke(db.conn_for_ledger(), rule_id, caller.inv.actor_id.as_bytes()) {
                Ok(()) => KjResult::ok_with_data(
                    format!("forgot rule {rule_id} — its statement escalates to a human again"),
                    serde_json::json!({ "rule_id": rule_id }),
                ),
                Err(LedgerError::RuleNotFound(_)) => {
                    return KjResult::Err(format!("kj ledger: no such rule {rule_id}"));
                }
                Err(e @ LedgerError::NotRuleCreator(_)) => {
                    return KjResult::Err(format!("kj ledger forget: {e}; ask the reviewer who made it"));
                }
                Err(e) => return KjResult::Err(format!("kj ledger forget: {e}")),
            }
        };
        // A revoke is a ledger mutation like any other (its trigger bumps the
        // same `ledger_generation` counter `announce_ledger_change` reads) —
        // announce it for the same reason `ledger_decide` does.
        crate::kj::gate::announce_ledger_change(&self.kernel_db, self.kernel.ledger_flows());
        result
    }

    /// `kj ledger runs --limit/--since/--context/--verb` — the rc
    /// lifecycle run log, newest first. `.data` stays a flat array of
    /// run-id strings per the kj list-command convention (`ledger_list`/
    /// `ledger_rules` do the same). `--context` accepts `.`/label/hex
    /// prefix through the same resolver `kj context` commands use
    /// ([`refs::resolve_context_ref`]) rather than requiring a caller to
    /// type a full id.
    fn ledger_runs_list(
        &self,
        caller: &KjCaller,
        limit: u32,
        since: Option<&str>,
        context: Option<&str>,
        verb: Option<&str>,
    ) -> KjResult {
        let since_ms = match since {
            Some(s) => match parse_since_duration_ms(s) {
                Ok(ms) => Some(since_cutoff_ms(ms)),
                Err(e) => return KjResult::Err(e),
            },
            None => None,
        };

        let (rows, total) = {
            let db = self.kernel_db.lock();
            let context_id = match context {
                Some(c) => match refs::resolve_context_ref_including_archived(&refs::parse_context_ref(c), caller, &db) {
                    Ok(id) => Some(id),
                    Err(e) => return KjResult::Err(format!("kj ledger runs: {e}")),
                },
                None => None,
            };
            let filter = approval_ledger::rc_runs::RunListFilter {
                context_id: context_id.map(|c| c.as_bytes().to_vec()),
                verb: verb.map(|v| v.to_string()),
                since_ms,
                limit: limit as i64,
            };
            match approval_ledger::rc_runs::list_runs_filtered(db.conn_for_ledger(), &filter) {
                Ok(r) => r,
                Err(e) => return KjResult::Err(format!("kj ledger runs: {e}")),
            }
        };
        let data = serde_json::Value::Array(
            rows.iter().map(|r| serde_json::json!(r.run_id.clone())).collect(),
        );
        if rows.is_empty() {
            return KjResult::ok_with_data("(no rc runs recorded)".to_string(), data);
        }
        let mut lines = vec![format!(
            "  {:<38}  {:<12}  {:<16}  {:<16}  {:<8}  {:<13}  {}",
            "RUN", "CONTEXT", "PERFORMER", "DIR", "VERB", "STARTED_MS", "OUTCOME"
        )];
        for r in &rows {
            let id = ContextId::try_from_slice(&r.context_id);
            let context = id
                .map(|c| c.to_string())
                .unwrap_or_else(|| "(unparseable)".to_string());
            let performer = {
                let db = self.kernel_db.lock();
                id.and_then(|id| db.get_context(id).ok().flatten())
                    .and_then(|row| row.performer)
                    .map_or_else(|| "-".to_string(), |performer| db.name_for(performer))
            };
            let outcome = match r.outcome {
                Some(o) => o.to_string(),
                None => r.intended_outcome.map_or_else(|| "(running)".to_string(),
                    |outcome| format!("settlement pending ({outcome})")),
            };
            lines.push(format!(
                "  {:<38}  {:<12}  {:<16}  {:<16}  {:<8}  {:<13}  {}",
                r.run_id, context, performer, r.rc_dir, r.verb, r.started_at, outcome,
            ));
        }
        lines.push(String::new());
        if let Some(notice) = truncation_notice(rows.len(), total, "/--context/--verb") {
            lines.push(notice);
            lines.push(String::new());
        }
        lines.push("see one run's scripts with: kj ledger runs '<run-id>'".into());
        KjResult::ok_with_data(lines.join("\n"), data)
    }

    /// `kj ledger bumps`: each seat's bump streak, or one seat's judged
    /// submissions with `--context`.
    fn ledger_bumps(&self, caller: &KjCaller, context: Option<&str>, since: &str, limit: u32) -> KjResult {
        use approval_ledger::council::{CouncilOutcome, SubmissionFilter, bump_streak, list_council_submissions};
        let since_ms = match parse_since_duration_ms(since) {
            Ok(ms) => since_cutoff_ms(ms),
            Err(e) => return KjResult::Err(e),
        };
        let db = self.kernel_db.lock();
        let context_id = match context {
            Some(c) => match refs::resolve_context_ref(&refs::parse_context_ref(c), caller, &db) {
                Ok(id) => Some(id),
                Err(e) => return KjResult::Err(format!("kj ledger bumps: {e}")),
            },
            None => None,
        };
        let filter = SubmissionFilter {
            context_id: context_id.map(|c| c.as_bytes().to_vec()),
            since_ms: Some(since_ms),
            limit,
        };
        let submissions = match list_council_submissions(db.conn_for_ledger(), &filter) {
            Ok(rows) => rows,
            Err(e) => return KjResult::Err(format!("kj ledger bumps: {e}")),
        };
        let undo = |u: &Option<(String, f64)>| u.as_ref().map_or_else(|| "-".to_string(), |(o, p)| format!("{o} {p:.2}"));
        let short = |bytes: &[u8]| ContextId::try_from_slice(bytes).map_or_else(|| "(unparseable)".to_string(), |c| c.short());
        let label = |bytes: &[u8]| {
            ContextId::try_from_slice(bytes)
                .and_then(|c| db.get_context(c).ok().flatten())
                .and_then(|row| row.label)
                .unwrap_or_else(|| "-".to_string())
        };
        let data = serde_json::Value::Array(
            submissions
                .iter()
                .map(|s| {
                    serde_json::json!({
                        "context_id": ContextId::try_from_slice(&s.context_id).map(|c| c.to_hex()),
                        "created_at": s.created_at,
                        "outcome": s.outcome.as_str(),
                        "bumped": s.bumped,
                        "flavor": s.flavor,
                        "undo": s.undo.as_ref().map(|(o, p)| serde_json::json!({"option": o, "probability": p})),
                        "submission_digest": s.submission_digest,
                    })
                })
                .collect(),
        );
        if submissions.is_empty() {
            return KjResult::ok_with_data(format!("(no council submissions in the last {since})"), data);
        }
        let limit_notice = (submissions.len() as u32 >= limit)
            .then(|| format!("read the newest {limit} submissions only; raise --limit to read more"));

        if context_id.is_some() {
            let mut lines = vec![format!("  {:<5}  {:<6}  {:<20}  {:<18}  {}", "AGE", "RESULT", "FLAVOR", "UNDO", "SUBMISSION")];
            for s in &submissions {
                let result = match (s.bumped, s.outcome) {
                    (true, _) => "bump",
                    (false, CouncilOutcome::Allow) => "pass",
                    (false, other) => other.as_str(),
                };
                let digest = s.submission_digest.strip_prefix("sha256:").unwrap_or(&s.submission_digest);
                lines.push(format!(
                    "  {:<5}  {:<6}  {:<20}  {:<18}  {}",
                    super::format::format_age_compact(s.created_at),
                    result,
                    s.flavor.as_deref().unwrap_or("-"),
                    undo(&s.undo),
                    digest.chars().take(12).collect::<String>(),
                ));
            }
            lines.push(String::new());
            lines.extend(limit_notice);
            lines.push("a repeated SUBMISSION is the same text sent again".into());
            return KjResult::ok_with_data(lines.join("\n"), data);
        }

        // Group by seat, keeping newest-first order within and across seats.
        let mut seats: Vec<(Vec<u8>, Vec<approval_ledger::council::CouncilSubmission>)> = Vec::new();
        for s in submissions {
            match seats.iter_mut().find(|(c, _)| *c == s.context_id) {
                Some((_, rows)) => rows.push(s),
                None => seats.push((s.context_id.clone(), vec![s])),
            }
        }
        let mut lines = vec![format!(
            "  {:<10}  {:<20}  {:>6}  {:>5}  {:>6}  {:<5}  {:<18}  {}",
            "CONTEXT", "LABEL", "STREAK", "BUMPS", "PASSES", "LAST", "UNDO", "FLAVORS"
        )];
        for (context, rows) in &seats {
            let streak = bump_streak(rows);
            let bumps = rows.iter().filter(|s| s.bumped).count();
            let passes = rows.iter().filter(|s| !s.bumped && s.outcome == CouncilOutcome::Allow).count();
            let last_bump = rows.iter().find(|s| s.bumped);
            lines.push(format!(
                "  {:<10}  {:<20}  {:>6}  {:>5}  {:>6}  {:<5}  {:<18}  {}",
                short(context),
                label(context),
                streak.as_ref().map_or(0, |s| s.count),
                bumps,
                passes,
                super::format::format_age_compact(rows[0].created_at),
                last_bump.map_or_else(|| "-".to_string(), |s| undo(&s.undo)),
                streak.map_or_else(|| "-".to_string(), |s| s.flavors.join(", ")),
            ));
        }
        lines.push(String::new());
        lines.extend(limit_notice);
        lines.push(format!(
            "STREAK is bumps in a row since the seat's last submission that was not bumped (it ran or asked); window {since}."
        ));
        lines.push("see one seat's submissions with: kj ledger bumps --context '<context>'".into());
        KjResult::ok_with_data(lines.join("\n"), data)
    }

    /// Show retained script results and distinguish pending settlement from
    /// running execution. Older records can lack captured output.
    fn ledger_run_show(&self, run_id: &str) -> KjResult {
        let db = self.kernel_db.lock();
        let conn = db.conn_for_ledger();
        let run = match approval_ledger::rc_runs::get_run(conn, run_id) {
            Ok(Some(r)) => r,
            Ok(None) => return KjResult::Err(format!("kj ledger runs: no such run {run_id}")),
            Err(e) => return KjResult::Err(format!("kj ledger runs: {e}")),
        };
        let scripts = match approval_ledger::rc_runs::list_run_scripts(conn, run_id) {
            Ok(s) => s,
            Err(e) => return KjResult::Err(format!("kj ledger runs: {e}")),
        };

        let context_id = ContextId::try_from_slice(&run.context_id);
        let context = context_id.map(|c| c.to_string());
        let outcome = run.outcome.map(|o| o.to_string());
        let performer = context_id
            .and_then(|id| db.get_context(id).ok().flatten())
            .and_then(|row| row.performer)
            .map(|performer| db.name_for(performer));

        let mut lines = vec![
            format!("run:          {}", run.run_id),
            format!("context:      {}", context.as_deref().unwrap_or("(unparseable)")),
            format!("performer:    {}", performer.as_deref().unwrap_or("-")),
            format!("dir:          {}", run.rc_dir),
            format!("verb:         {}", run.verb),
            format!("started_at:   {}", run.started_at),
            format!(
                "finished_at:  {}",
                run.finished_at
                    .map(|f| f.to_string())
                    .unwrap_or_else(|| "(still running)".to_string())
            ),
            format!("outcome:      {}", outcome.as_deref().unwrap_or("(none yet)")),
        ];
        if run.outcome.is_none() && let Some(intended) = run.intended_outcome {
            lines.push(format!("settlement pending: {intended}"));
        }
        // `script_count` is NULL for a run that predates this field, or
        // that failed before its script list was ever loaded — omit the
        // line rather than print a count that was never recorded.
        if let Some(expected) = run.script_count {
            lines.push(format!("script_count: {expected}"));
        }
        if scripts.is_empty() {
            lines.push(String::new());
            lines.push("(no scripts recorded for this run)".to_string());
        } else {
            lines.push(String::new());
            lines.push(format!("  {:<4}  {:<50}  {:<6}  {}", "SEQ", "PATH", "EXIT", "SHA256"));
            for s in &scripts {
                lines.push(format!(
                    "  {:<4}  {:<50}  {:<6}  {}",
                    s.seq,
                    s.path,
                    s.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "-".to_string()),
                    s.body_sha256,
                ));
            }
        }
        // A begun record is written before execution; it can hold a refused
        // or interrupted attempt. Fewer rows means later scripts never began.
        if let Some(expected) = run.script_count {
            let recorded = scripts.len() as i64;
            if recorded < expected {
                lines.push(String::new());
                lines.push(format!(
                    "only {recorded} of {expected} scripts were attempted; the run stopped before \
                     the rest began"
                ));
            }
        }

        let mut script_data = Vec::with_capacity(scripts.len());
        for script in &scripts {
            let result = match script.result_json.as_deref().map(serde_json::from_str::<serde_json::Value>).transpose() {
                Ok(value) => value,
                Err(error) => return KjResult::Err(format!(
                    "kj ledger runs: script {} in run {run_id} has an unreadable retained result: {error}", script.seq
                )),
            };
            if script.result_json.is_some() && script.projected_at.is_none() {
                lines.push(format!("script {}: output projection pending", script.seq));
            }
            script_data.push(serde_json::json!({
                "seq": script.seq,
                "path": script.path,
                "body_sha256": script.body_sha256,
                "exit_code": script.exit_code,
                "started_at": script.started_at,
                "finished_at": script.finished_at,
                "result": result,
                "projected_at": script.projected_at,
                "output_block_id": script.output_block_id,
            }));
        }

        let data = serde_json::json!({
            "run_id": run.run_id,
            "context_id": context,
            "performer": performer,
            "rc_dir": run.rc_dir,
            "verb": run.verb,
            "started_at": run.started_at,
            "finished_at": run.finished_at,
            "outcome": outcome,
            "intended_outcome": run.intended_outcome.map(|outcome| outcome.to_string()),
            "script_count": run.script_count,
            "scripts": script_data,
        });
        KjResult::ok_with_data(lines.join("\n"), data)
    }

    /// `kj ledger signal add` — see [`SignalCommand::Add`] for the full
    /// contract. `--auto-allow` and `--request-id` are validated mutually
    /// exclusive-and-required here rather than via clap's `ArgGroup`: the
    /// error needs to name BOTH the missing choice and why (advisory vs.
    /// attach), which reads better as prose than as clap's generic
    /// "one of these is required" message.
    #[allow(clippy::too_many_arguments)]
    fn ledger_signal_add(
        &self,
        caller: &KjCaller,
        statement: &str,
        source_id: Option<String>,
        model_id: Option<String>,
        weight_hash: Option<String>,
        label: Option<String>,
        score: Option<f64>,
        stmt_seq: Option<i64>,
        cmd_seq: Option<i64>,
        verdict: SignalVerdictArg,
        auto_allow: bool,
        request_id: Option<&str>,
    ) -> KjResult {
        match (auto_allow, request_id) {
            (true, Some(_)) => {
                return KjResult::Err(
                    "kj ledger signal add: --auto-allow and --request-id are mutually exclusive \
                     — --auto-allow creates a new ask, --request-id attaches to an existing one"
                        .to_string(),
                );
            }
            (false, None) => {
                return KjResult::Err(
                    "kj ledger signal add: give --auto-allow (create a new advisory ask) or \
                     --request-id '<id>' (attach to an existing one)"
                        .to_string(),
                );
            }
            _ => {}
        }

        let sig = NewSignal {
            source_kind: SignalSourceKind::Classifier,
            source_id: source_id.clone(),
            model_id: model_id.clone(),
            weight_hash,
            stmt_seq,
            cmd_seq,
            label,
            score,
            verdict: verdict.to_ledger(),
        };

        if auto_allow {
            let Some(context_id) = caller.inv.context_id else {
                return KjResult::Err(
                    "kj ledger signal add --auto-allow: no active context to attribute this ask to"
                        .to_string(),
                );
            };
            // "advisory", not "log-only": this ask records what a classifier
            // read, and the caller may still escalate on it. Saying log-only
            // told a human the call had been waved through, which stopped
            // being true when S50 gained its escalate mode.
            let auto_reason = format!(
                "{} (advisory)",
                source_id.as_deref().unwrap_or("classifier")
            );
            let ask = NewAsk {
                context_id: context_id.as_bytes().to_vec(),
                actor_id: caller.inv.actor_id.as_bytes().to_vec(),
                reviewer_id: caller.inv.reviewer_id.unwrap_or(caller.inv.actor_id).as_bytes().to_vec(),
                principal_id: caller.inv.principal_id.as_bytes().to_vec(),
                origin: Origin::Hook,
                instance: None,
                tool: None,
                hook_id: None,
                description: statement.to_string(),
                statements: vec![],
                authorized_label: None,
                rc_run_id: None,
                expires_at: None,
                options: vec![],
                signals: vec![sig],
                // An auto-allowed advisory record, not a question anyone
                // answers, so there is nothing to run later and no
                // directory to run it in.
                cwd: None,
                exec_source: None,
                exec_stdin: None,
                continuation_epoch: None,
                env: vec![],
            };
            let result = {
                let db = self.kernel_db.lock();
                approval_ledger::ask::create_auto_allowed_ask(db.conn_for_ledger(), &ask, &auto_reason)
            };
            let new_request_id = match result {
                Ok(id) => id,
                Err(e) => return KjResult::Err(format!("kj ledger signal add: {e}")),
            };
            crate::kj::gate::announce_ledger_change(&self.kernel_db, self.kernel.ledger_flows());
            KjResult::ok_with_data(
                format!("auto-allowed ask {new_request_id} ({statement})"),
                serde_json::json!({ "request_id": new_request_id, "auto_allow": true }),
            )
        } else {
            // `request_id` is `Some` here — checked above.
            let request_id = request_id.expect("checked above: request_id is Some without --auto-allow");
            let result = {
                let db = self.kernel_db.lock();
                if let Some(message) = console_assist_refusal(db.conn_for_ledger(), request_id, caller.inv.actor_id, caller.inv.context_id) {
                    return KjResult::Err(format!("kj ledger signal add: {message}"));
                }
                approval_ledger::ask::add_signal(db.conn_for_ledger(), request_id, &sig)
            };
            match result {
                Ok(row) => {
                    crate::kj::gate::announce_ledger_change(&self.kernel_db, self.kernel.ledger_flows());
                    KjResult::ok_with_data(
                        format!("attached signal (seq {}) to ask {request_id}", row.seq),
                        serde_json::json!({ "request_id": request_id, "seq": row.seq }),
                    )
                }
                Err(LedgerError::NotFound(_)) => {
                    KjResult::Err(format!("kj ledger signal add: no such ask {request_id}"))
                }
                Err(e) => KjResult::Err(format!("kj ledger signal add: {e}")),
            }
        }
    }
}

/// Decide one ask as `answerer`, then, when `remember` asks for
/// it and the decision committed, try to write the standing rule. The
/// answer stands whether or not the rule is written.
///
/// `answerer_context` is where the answerer is, if anywhere; it is recorded
/// on a refused attempt and decides nothing. `kj ledger allow|deny` and the
/// `decideAsk` RPC both answer through here.
///
/// `decide` checks the answerer against the ask's reviewer snapshot inside
/// the same write transaction that moves the row. Every path that reaches
/// `decide` announces, because a refusal or a late answer is recorded too.
pub fn decide_ask(
    kernel: &crate::Kernel,
    answerer: PrincipalId,
    answerer_context: Option<ContextId>,
    request_id: &str,
    verdict: AskVerdict,
    remember: Option<Remember>,
    answered_with_user_key: bool,
) -> Result<AskAnswered, AskAnswerFailure> {
    // A standing allow rule changes what runs without anyone looking. By this
    // route only a person makes one; `kj ledger allow --remember` asks one.
    if remember.is_some() && verdict == AskVerdict::Allow {
        let person = kernel.kernel_db().lock().is_live_person(answerer).map_err(refused)?;
        if !(person && answered_with_user_key) {
            return Err(failure(AskAnswerFailureKind::Refused, format!(
                "only a person makes a standing allow rule; ask {request_id} is still open. Answer it without --remember"
            )));
        }
    }
    decide_ask_with_reason(kernel, answerer, answerer_context, request_id, verdict, remember, None, answered_with_user_key)
}

/// An ask only a person answers: one a `kj` verb or admin tool raised
/// (`kj/person.rs`), or one marked when every judge found the submission
/// changes kaijutsu.
fn is_person_ask(
    db: &crate::kernel_db::KernelDb,
    row: &approval_ledger::types::ApprovalRow,
) -> Result<bool, AskAnswerFailure> {
    let verb_ask = row.origin == Origin::KjVerb && row.tool.as_deref() == Some(super::person::PERSON_TOOL);
    Ok(verb_ask || db.approval_person_ask(&row.request_id).map_err(refused)?)
}

/// Who may allow an ask that stands for a change to kaijutsu itself
/// (`kj/person.rs`). An ask only a person answers takes their `user` key and no
/// one else. A shell ask holding such a verb takes anyone who may answer it, but a
/// person's allow runs the verb, so a person's other key does not give it.
fn person_answer_refusal(
    db: &crate::kernel_db::KernelDb,
    row: &approval_ledger::types::ApprovalRow,
    answerer: PrincipalId,
    answered_with_user_key: bool,
) -> Result<(), AskAnswerFailure> {
    let person = db.is_live_person(answerer).map_err(refused)?;
    let person_ask = is_person_ask(db, row)?;
    let holds_verb = || row.exec_source.as_deref().is_some_and(super::person::plans_a_gated_verb);
    let allowed = if person_ask {
        person && answered_with_user_key
    } else {
        !person || answered_with_user_key || !holds_verb()
    };
    if allowed {
        return Ok(());
    }
    Err(failure(AskAnswerFailureKind::NotReviewer, format!(
        "ask {} changes kaijutsu itself; only a person allows it, with their `user` key", row.request_id
    )))
}

/// A held console drift is released or dismissed only by its owner's verified
/// `user` key, as typing into the console is. `answered_with_user_key` is the
/// answerer's connection's own fact about its key; every other kind of ask
/// ignores it.
fn drift_needs_user_key(origin: Origin, answered_with_user_key: bool) -> bool {
    origin == Origin::Drift && !answered_with_user_key
}

fn decide_ask_with_reason(
    kernel: &crate::Kernel,
    answerer: PrincipalId,
    answerer_context: Option<ContextId>,
    request_id: &str,
    verdict: AskVerdict,
    remember: Option<Remember>,
    reason: Option<&str>,
    answered_with_user_key: bool,
) -> Result<AskAnswered, AskAnswerFailure> {
    let allow = verdict == AskVerdict::Allow;
    let span = tracing::info_span!(
        "approval.decision",
        ask.id = %request_id,
        decision.actor.id = %answerer,
        decision.verb = if allow { "allow" } else { "deny" },
        principal.id = tracing::field::Empty,
        actor.id = tracing::field::Empty,
        reviewer.id = tracing::field::Empty,
        context.id = tracing::field::Empty,
    );
    let _guard = span.enter();
    if verdict == AskVerdict::PromptCancelled && remember.is_some() {
        return Err(failure(AskAnswerFailureKind::Refused, "a cancelled prompt cannot be remembered as a rule"));
    }
    let db_handle = kernel.kernel_db();
    // The guard is released before the announcement below, which takes the
    // same non-reentrant mutex to read the committed generation.
    let result = {
        let db = db_handle.lock();
        let conn = db.conn_for_ledger();
        let answerer_id = answerer;
        let principal = answerer.as_bytes();
        let context = answerer_context.map(|c| c.as_bytes().to_vec());
        let answerer = approval_ledger::decide::Answerer { principal, context: context.as_deref() };

        let row = match approval_ledger::ask::get_approval(conn, request_id) {
            Ok(Some(row)) => row,
            Ok(None) => return Err(not_found(request_id)),
            Err(e) => return Err(refused(e)),
        };
        record_ask_identity(&span, &row.principal_id, row.actor_id.as_deref(), row.reviewer_id.as_deref(), &row.context_id);
        if allow {
            person_answer_refusal(&db, &row, answerer_id, answered_with_user_key)?;
        }
        if drift_needs_user_key(row.origin, answered_with_user_key) {
            // Reads as an ask that is not there, and names only the reason class.
            tracing::warn!(reason = "held_drift_needs_user_key", "a held drift answer was refused");
            return Err(not_found(request_id));
        }
        if row.origin == Origin::ConsoleAssist
            && let Some(message) = console_assist_refusal(conn, request_id, answerer_id, answerer_context)
        {
            return Err(failure(AskAnswerFailureKind::NotReviewer, message));
        }
        if remember.is_some() && matches!(row.origin, Origin::Drift | Origin::Refusal | Origin::Board) {
            return Err(failure(AskAnswerFailureKind::Refused, format!(
                "ask {request_id} is a {} ask, answered one at a time; no rule \
                 was learned and the ask is still open. Answer it without --remember", row.origin
            )));
        }
        if remember.is_some_and(|r| r.scope == RememberScope::Session) {
            session_remember_applies(&db, request_id, &row)?;
        }
        // An archived context cannot run or answer asks (missing context row reads as live).
        if let Some(ask_ctx) = ContextId::try_from_slice(&row.context_id)
            && context_is_archived(&db, ask_ctx, request_id)?
        {
            return Err(failure(AskAnswerFailureKind::Archived, format!(
                "ask {request_id} belongs to context {}, which is archived — an archived context runs \
                 nothing, so answering this would authorize work that can never happen. Unarchive it \
                 first if the ask still matters.",
                ask_ctx.short()
            )));
        }
        // No separate claim: `decide` checks the answerer against the
        // reviewer snapshot and moves the row in one write transaction, so
        // exactly one answer wins and a refused answerer leaves nothing
        // claimed behind it.
        let decided = approval_ledger::decide::decide_with_denial_reason(conn, request_id, approval_ledger::decide::DecideInput {
            allow,
            decided_by: Some(answerer),
            decided_option: Some(match verdict {
                AskVerdict::Allow => "allow_once",
                AskVerdict::PromptCancelled => "prompt_cancelled",
                AskVerdict::Deny => "deny",
            }),
            remember_scope: remember.map(|r| remember_scope_str(r.scope)),
            auto_reason: None,
        }, reason);
        match decided {
            Ok(row) => {
                tracing::info!(decision.status = %row.status, "approval ask decided");
                let remembered = remember.map(|r| {
                    let mut result = learn_for_answer(conn, request_id, r, allow, principal);
                    if result.learned && r.scope == RememberScope::Character {
                        let name = character_name(&db, row.actor_id.as_deref());
                        result.note.push_str(&if allow {
                            format!(" for {name}, in any context it performs in; kj drive, kj interrupt \
                                     and kj context archive are covered only on contexts whose supervisor \
                                     {name} holds, and kj context create only under a context {name} holds")
                        } else {
                            format!(" for {name}, in any context it performs in")
                        });
                    }
                    result
                });
                crate::ledger_view::summary(&db, &row)
                    .map(|summary| AskAnswered { summary, remembered })
                    .map_err(|e| failure(AskAnswerFailureKind::Refused, format!(
                        "ask {request_id} was {}, but reading it back failed: {e}", row.status
                    )))
            }
            Err(LedgerError::AlreadyDecided { status, .. }) => Err(failure(AskAnswerFailureKind::AlreadyAnswered, format!(
                "ask {request_id} was already decided ({status}) — your late answer was recorded in the \
                 event log but changed nothing"
            ))),
            Err(LedgerError::NotFound(_)) => Err(not_found(request_id)),
            Err(e @ (LedgerError::SelfApproval { .. } | LedgerError::UnauthorizedReviewer { .. }
                | LedgerError::UnresolvedIdentity { .. })) => Err(failure(AskAnswerFailureKind::NotReviewer, e.to_string())),
            Err(e) => Err(refused(e)),
        }
    };
    if let Ok(ref answered) = result
        && answered.summary.origin == AskOrigin::Board
        && let Err(e) = crate::kj::board::settle_board_post_answer(kernel, request_id, allow)
    {
        crate::kj::gate::announce_ledger_change(db_handle, kernel.ledger_flows());
        return Err(failure(
            AskAnswerFailureKind::Refused,
            format!("ask {request_id} was decided, but settling the held board post failed: {e}"),
        ));
    }
    crate::kj::gate::announce_ledger_change(db_handle, kernel.ledger_flows());
    result
}

/// Write the standing rule an answer asked for. Refusal is a result, not an
/// error: the decision already committed.
fn learn_for_answer(conn: &Connection, request_id: &str, remember: Remember, allow: bool, principal: &[u8]) -> RememberResult {
    let scope = remember_scope_str(remember.scope);
    let verb = if allow { "allow" } else { "deny" };
    let rule_scope = match remember.scope {
        RememberScope::Session => RuleScope::Session,
        RememberScope::Always => RuleScope::Always,
        RememberScope::Character => RuleScope::Character,
    };
    if rule_scope == RuleScope::Character && allow
        && let Err(why) = character_allow_learnable(conn, request_id)
    {
        return RememberResult { learned: false, note: format!("NOT remembered: {why} — the {verb} on THIS ask still stands") };
    }
    let learned = if remember.family {
        learn_family_for_ask(conn, request_id, rule_scope, allow, principal)
            .map(|keys| format!("remembered as a standing {scope} family rule for {}", keys.join(", ")))
    } else {
        learn_every_statement(conn, request_id, rule_scope, allow, principal)
            .map(|n| format!("remembered as a standing {scope} rule ({n} statement{})", if n == 1 { "" } else { "s" }))
            .map_err(|e| e.to_string())
    };
    match learned {
        Ok(note) => RememberResult { learned: true, note },
        Err(e) => RememberResult { learned: false, note: format!("NOT remembered: {e} — the {verb} on THIS ask still stands") },
    }
}

/// A session rule binds the ask's context and performer, so it is refused
/// when the context's performer changed after the ask was raised.
fn session_remember_applies(
    db: &crate::kernel_db::KernelDb,
    request_id: &str,
    row: &approval_ledger::types::ApprovalRow,
) -> Result<(), AskAnswerFailure> {
    let cannot = |why: String| failure(AskAnswerFailureKind::Refused, format!("cannot --remember session for ask {request_id}: {why}"));
    let ask_ctx = ContextId::try_from_slice(&row.context_id).ok_or_else(|| cannot("it has no valid context ID".into()))?;
    let ask_actor = row.actor_id.as_deref().and_then(PrincipalId::try_from_slice)
        .ok_or_else(|| cannot("it has no performer identity".into()))?;
    let requester = PrincipalId::try_from_slice(&row.principal_id)
        .ok_or_else(|| cannot("it has no valid requester identity".into()))?;
    let current = match db.get_context(ask_ctx) {
        Ok(Some(context)) => context,
        Ok(None) => return Err(cannot(format!("context {} is missing", ask_ctx.short()))),
        Err(e) => return Err(cannot(format!("read context {}: {e}", ask_ctx.short()))),
    };
    if current.performer.unwrap_or(requester) != ask_actor {
        return Err(cannot("the context performer changed after this ask was raised".into()));
    }
    Ok(())
}

/// Reassign a pending ask up the supervisor chain (`None`) or to `to` (lineage
/// root only). Naming `to` on a held drift is the person's own act, as
/// releasing it is: it needs `named_with_user_key`, the caller's connection's
/// own fact about its key, as [`decide_ask`] does.
pub fn escalate_ask(
    kernel: &crate::Kernel,
    caller: PrincipalId,
    request_id: &str,
    to: Option<PrincipalId>,
    named_with_user_key: bool,
) -> Result<AskAnswered, AskAnswerFailure> {
    let span = tracing::info_span!(
        "approval.escalate",
        ask.id = %request_id,
        decision.actor.id = %caller,
        principal.id = tracing::field::Empty,
        actor.id = tracing::field::Empty,
        reviewer.id = tracing::field::Empty,
        context.id = tracing::field::Empty,
    );
    let _guard = span.enter();
    let db_handle = kernel.kernel_db();
    let committed;
    let result = {
        let db = db_handle.lock();
        let row = match db.get_approval(request_id) {
            Ok(Some(row)) => row,
            Ok(None) => return Err(not_found(request_id)),
            Err(e) => return Err(failure(AskAnswerFailureKind::Refused, format!("could not read ask '{request_id}': {e}"))),
        };
        if row.origin == Origin::ConsoleAssist
            && let Some(message) = console_assist_refusal(db.conn_for_ledger(), request_id, caller, None)
        {
            return Err(failure(AskAnswerFailureKind::NotReviewer, message));
        }
        if to.is_some() && drift_needs_user_key(row.origin, named_with_user_key) {
            // Reads as an ask that is not there, and names only the reason class.
            tracing::warn!(reason = "held_drift_needs_user_key", "a held drift reassignment was refused");
            return Err(not_found(request_id));
        }
        let ask_context = ContextId::try_from_slice(&row.context_id);
        let root_authority = match ask_context.map(|context| db.live_lineage_root(context)) {
            Some(Ok(root)) => root,
            Some(Err(error)) => return Err(failure(AskAnswerFailureKind::Refused, format!(
                "could not find the lineage root of ask '{request_id}': {error}"
            ))),
            None => None,
        };
        let is_root = root_authority == Some(caller);
        if to.is_some() && !is_root {
            let root_name = root_authority.map_or_else(|| "none".to_string(), |root| db.name_for(root));
            return Err(failure(AskAnswerFailureKind::NotReviewer, format!(
                "only the lineage root ({root_name}) of ask {request_id}'s context may name its next reviewer with --to or take it over; \
                 omit --to to climb the supervisor chain"
            )));
        }
        let assigned = row.reviewer_id.as_deref() == Some(caller.as_bytes().as_slice());
        let authorized = if is_root {
            true
        } else if let Some(context) = ask_context.filter(|_| !assigned) {
            match db.get_context(context) {
                Ok(Some(_)) => match db.context_authority(context, caller, crate::kernel_db::GovernedAct::Escalate) {
                    Ok(Ok(_)) => true,
                    Ok(Err(rule)) => return Err(failure(AskAnswerFailureKind::NotReviewer, format!(
                        "{rule}; the ask's assigned reviewer may also escalate it"
                    ))),
                    Err(e) => return Err(failure(AskAnswerFailureKind::Refused, format!(
                        "could not check authority over ask '{request_id}': {e}"
                    ))),
                },
                Ok(None) => false,
                Err(e) => return Err(failure(AskAnswerFailureKind::Refused, format!("could not read ask '{request_id}''s context: {e}"))),
            }
        } else {
            false
        };
        let target = match to {
            Some(target) => match db.get_character(target) {
                Ok(Some(character)) if character.retired_at.is_none() => target,
                Ok(Some(character)) => return Err(failure(AskAnswerFailureKind::Refused, format!("character '{}' is retired", character.name))),
                Ok(None) => return Err(failure(AskAnswerFailureKind::Refused, format!("no character {}", target.short()))),
                Err(e) => return Err(failure(AskAnswerFailureKind::Refused, format!("could not resolve character {}: {e}", target.short()))),
            },
            None => next_reviewer_above(&db, request_id, &row)?,
        };
        if is_person_ask(&db, &row)? && !db.is_live_person(target).map_err(refused)? {
            return Err(failure(AskAnswerFailureKind::Refused, format!(
                "ask {request_id} changes kaijutsu itself, which only a person allows; {} is not one, so it stays where it is",
                db.name_for(target)
            )));
        }
        if let Some(ask_ctx) = ContextId::try_from_slice(&row.context_id)
            && context_is_archived(&db, ask_ctx, request_id)?
        {
            return Err(failure(AskAnswerFailureKind::Archived, format!(
                "ask {request_id} belongs to context {}, which is archived; nobody can answer it",
                ask_ctx.short()
            )));
        }
        let escalated = approval_ledger::decide::escalate_with_authority(
            db.conn_for_ledger(), request_id, caller.as_bytes(), target.as_bytes(),
            authorized.then_some(caller.as_bytes().as_slice()),
        );
        committed = escalated.is_ok();
        escalated
        .map_err(|e| match e {
            LedgerError::NotFound(_) => not_found(request_id),
            e @ LedgerError::EscalateUnauthorized { .. } => failure(AskAnswerFailureKind::NotReviewer, e.to_string()),
            e @ LedgerError::AlreadyDecided { .. } => failure(AskAnswerFailureKind::AlreadyAnswered, e.to_string()),
            e => refused(e),
        })
        .and_then(|row| {
            record_ask_identity(&span, &row.principal_id, row.actor_id.as_deref(), row.reviewer_id.as_deref(), &row.context_id);
            tracing::info!("approval ask escalated");
            crate::ledger_view::summary(&db, &row)
                .map(|summary| AskAnswered { summary, remembered: None })
                .map_err(|e| failure(AskAnswerFailureKind::Refused, format!(
                    "ask {request_id} was reassigned, but reading it back failed: {e}"
                )))
        })
    };
    if committed {
        crate::kj::gate::announce_ledger_change(db_handle, kernel.ledger_flows());
    }
    result
}

/// The next holder above an ask's current reviewer on the supervisor chain,
/// excluding the performer.
fn next_reviewer_above(
    db: &crate::kernel_db::KernelDb,
    request_id: &str,
    row: &approval_ledger::types::ApprovalRow,
) -> Result<PrincipalId, AskAnswerFailure> {
    let refuse = |message: String| failure(AskAnswerFailureKind::Refused, message);
    let current_reviewer = row.reviewer_id.as_deref().and_then(PrincipalId::try_from_slice)
        .ok_or_else(|| refuse(format!("ask '{request_id}' has no current reviewer to escalate above")))?;
    let current_name = db.get_character(current_reviewer).ok().flatten()
        .map(|character| character.name)
        .unwrap_or_else(|| current_reviewer.to_string());
    let context = ContextId::try_from_slice(&row.context_id)
        .ok_or_else(|| refuse(format!("ask '{request_id}' has no readable context to walk")))?;
    // Escalation climbs the supervisor chain past the context the current
    // reviewer holds, and never lands on the character that performed it. An
    // ask with no recorded performer climbs past the current reviewer alone.
    let performer = row.actor_id.as_deref().and_then(PrincipalId::try_from_slice);
    let query = crate::kernel_db::ReviewQuery::ask(context, performer.unwrap_or(current_reviewer));
    match db.route_review(query.above(current_reviewer)) {
        Ok(next) => Ok(next.reviewer()),
        Err(crate::kernel_db::KernelDbError::NoReviewerAbove(reason)) => Err(refuse(format!(
            "{current_name} is at the top: {reason}"
        ))),
        Err(e) => Err(refuse(format!("could not climb the supervisor chain: {e}"))),
    }
}

fn remember_scope_str(scope: RememberScope) -> &'static str {
    match scope {
        RememberScope::Session => "session",
        RememberScope::Always => "always",
        RememberScope::Character => "character",
    }
}

/// A character's name for a ledger message, or its short id when it has
/// no sheet.
fn character_name(db: &crate::kernel_db::KernelDb, id: Option<&[u8]>) -> String {
    let Some(id) = id.and_then(PrincipalId::try_from_slice) else {
        return "an unrecorded performer".to_string();
    };
    match db.get_character(id) {
        Ok(Some(character)) => character.name,
        _ => id.short(),
    }
}

/// A `character` allow covers a call only under the condition the gate
/// checks on each command (`gate_policy::serves_character`), so it is
/// learned only from an ask whose shell program the gate can read and
/// whose every `kj` command that condition can cover.
fn character_allow_learnable(conn: &Connection, request_id: &str) -> Result<(), String> {
    let row = approval_ledger::ask::get_approval(conn, request_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no such ask {request_id}"))?;
    let Some(source) = row.exec_source.as_deref() else {
        return Err("a character allow needs the ask's shell program to check each call's target, and this ask carries none".to_string());
    };
    let planned = kaish_kernel::plan_program(source).map_err(|errors| {
        let msg = errors.iter().map(|e| e.format(source)).collect::<Vec<_>>().join("\n");
        format!("the ask's program does not plan: {msg}")
    })?;
    match crate::kj::gate_policy::character_rule_refusal(&planned) {
        Some(why) => Err(why),
        None => Ok(()),
    }
}

/// Whether the ask's context is archived. A missing row reads as not
/// archived; a failed read refuses the answer rather than reading as live.
fn context_is_archived(db: &crate::kernel_db::KernelDb, context: ContextId, request_id: &str) -> Result<bool, AskAnswerFailure> {
    db.get_context(context)
        .map(|row| row.is_some_and(|c| c.is_archived()))
        .map_err(|e| failure(AskAnswerFailureKind::Refused, format!(
            "could not read the context of ask '{request_id}': {e}"
        )))
}

/// The refusal every `kj ledger` route and the `decideAsk` RPC give a console
/// assist proposal: its owner decides it in the console and nowhere else.
const CONSOLE_PROPOSAL_REFUSAL: &str = "a console proposal is decided only by its owner in the console";

/// If `request_id` is a console assist ask, record the attempt in
/// `approval_refusals` and return the refusal text; the ask stays as it was.
fn console_assist_refusal(
    conn: &Connection, request_id: &str, who: PrincipalId, context: Option<ContextId>,
) -> Option<String> {
    let row = approval_ledger::ask::get_approval(conn, request_id).ok().flatten()?;
    if row.origin != Origin::ConsoleAssist {
        return None;
    }
    let context = context.map(|c| c.as_bytes().to_vec());
    if let Err(e) = approval_ledger::decide::record_refusal(
        conn, request_id, "console_assist_owner_only", Some(who.as_bytes()), context.as_deref(),
    ) {
        tracing::warn!(ask = %request_id, "could not record the console proposal refusal: {e}");
    }
    Some(format!("ask {request_id}: {CONSOLE_PROPOSAL_REFUSAL}; it is still open"))
}

fn failure(kind: AskAnswerFailureKind, message: impl Into<String>) -> AskAnswerFailure {
    AskAnswerFailure { kind, message: message.into() }
}

fn not_found(request_id: &str) -> AskAnswerFailure {
    failure(AskAnswerFailureKind::NotFound, format!("no such ask {request_id}"))
}

fn refused(e: impl std::fmt::Display) -> AskAnswerFailure {
    failure(AskAnswerFailureKind::Refused, e.to_string())
}

/// Generalize every statement of `request_id` into standing rules atomically
/// (all statements or none, so multi-statement asks never end up half-covered).
fn learn_every_statement(
    conn: &Connection,
    request_id: &str,
    scope: RuleScope,
    allow: bool,
    created_by: &[u8],
) -> approval_ledger::error::Result<usize> {
    let statements = approval_ledger::ask::load_ask_statements(conn, request_id)?;
    // `new_unchecked` because we only have `&Connection`; uncommitted drops roll back.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    for stmt in &statements {
        approval_ledger::rules::learn_from_approval(
            &tx,
            request_id,
            stmt.stmt_seq,
            scope,
            allow,
            Some(created_by),
        )?;
    }
    let learned = statements.len();
    tx.commit()?;
    Ok(learned)
}

/// Generalize an ask into family rules — one per command in the program it
/// carries — returning the keys learned. A family covers a key and never
/// arguments, so the program is re-planned from the ask's `exec_source`
/// and every command must be structurally plain
/// (`gate_policy::family_keys_for_program` names the condition otherwise).
/// An ask with no shell program (a `kj`-verb ask) has nothing to learn a
/// family from.
fn learn_family_for_ask(
    conn: &Connection,
    request_id: &str,
    scope: RuleScope,
    allow: bool,
    created_by: &[u8],
) -> Result<Vec<String>, String> {
    let row = approval_ledger::ask::get_approval(conn, request_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no such ask {request_id}"))?;
    let Some(source) = row.exec_source.as_deref() else {
        return Err(
            "this ask carries no shell program to learn a family from; --remember without \
             --family remembers its exact statement"
                .to_string(),
        );
    };
    let planned = kaish_kernel::plan_program(source).map_err(|errors| {
        let msg = errors.iter().map(|e| e.format(source)).collect::<Vec<_>>().join("\n");
        format!("the ask's program does not plan: {msg}")
    })?;
    let keys = crate::kj::gate_policy::family_keys_for_program(&planned)
        .map_err(|e| format!("a family rule covers a key, never arguments: {e}"))?;
    let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    // One transaction for the whole family set, as `learn_every_statement`
    // does: a fault mid-way leaves no half-learned family behind a message
    // that says nothing was remembered.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate).map_err(|e| e.to_string())?;
    approval_ledger::rules::learn_family_from_approval(&tx, request_id, &refs, scope, allow, Some(created_by))
        .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(keys)
}
/// The `gate.toml` sections a context `performer` plays reads, earliest
/// first, each later one reading over the ones before it; a section the
/// file does not have is marked.
fn gate_layers_line(config: &crate::kj::gate_policy::GateConfig, performer: Option<&crate::kj::gate_policy::GatePerformer>) -> String {
    use crate::kj::gate_policy::Section;
    let Some(performer) = performer else {
        return "gate.toml layers: this context has no performer, so it reads [global] alone".to_string();
    };
    let sections: Vec<String> = std::iter::once(Section::Global)
        .chain(performer.sections())
        .map(|section| match config.has_section(&section) {
            true => section.header(),
            false => format!("{} (not in the file)", section.header()),
        })
        .collect();
    let dir = performer.rc_dir.as_deref().unwrap_or("none");
    let root = if performer.root { ", a root character" } else { "" };
    format!(
        "gate.toml layers for {} (rc directory {dir}{root}), earliest first: {}",
        performer.name,
        sections.join(", ")
    )
}
fn truncate_key(s: &str) -> String {
    const LIMIT: usize = 40;
    if s.chars().count() <= LIMIT {
        return s.replace('\n', "⏎");
    }
    let head: String = s.chars().take(LIMIT - 1).collect();
    format!("{}…", head.replace('\n', "⏎"))
}

// `kj ledger` is gate-exempt in `readonly.rs`, while classification here reflects read vs write.
impl Classify for LedgerArgs {
    fn effect(&self) -> Effect {
        self.command.effect()
    }
}

impl Classify for LedgerCommand {
    fn effect(&self) -> Effect {
        match self {
            LedgerCommand::List { .. }
            | LedgerCommand::Show { .. }
            | LedgerCommand::Rules { .. }
            | LedgerCommand::Runs { .. }
            | LedgerCommand::Bumps { .. } => Effect::Read,
            LedgerCommand::Allow { .. }
            | LedgerCommand::Deny { .. }
            | LedgerCommand::Cancel { .. }
            | LedgerCommand::Escalate { .. }
            | LedgerCommand::Forget { .. } => {
                Effect::Write
            }
            LedgerCommand::Signal { command } => command.effect(),
        }
    }
}

impl Classify for SignalCommand {
    fn effect(&self) -> Effect {
        match self {
            SignalCommand::Add { .. } => Effect::Write,
        }
    }
}

/// The character a "mine" or "others" filter judges by. A scheduled rc shell
/// acts as the system principal for the context it serves, so the filter
/// follows that context's performer; every other caller is its own actor.
/// The shell sees what its performer sees, including a root performer's wider
/// view; that is intended. An archived context's shell is not judged as its
/// performer: it keeps the system principal's narrow view. `privileged` grants
/// nothing here.
pub(crate) fn filter_subject(db: &crate::kernel_db::KernelDb, caller: &KjCaller) -> kaijutsu_types::PrincipalId {
    if caller.inv.actor_id != kaijutsu_types::PrincipalId::system() {
        return caller.inv.actor_id;
    }
    caller
        .inv.context_id
        .and_then(|ctx| db.get_context(ctx).ok().flatten())
        .filter(|row| row.archived_at.is_none())
        .and_then(|row| row.performer)
        .unwrap_or(caller.inv.actor_id)
}

#[cfg(test)]
mod tests {
    use crate::kj::test_helpers::SpanCapture;
    use super::*;
    use crate::kj::gate::{run_gate, GateSpec};
    use crate::kj::test_helpers::{register_context, registered_caller, test_caller, test_dispatcher};
    use approval_ledger::types::VarBinding;
    use std::time::Duration;
    use crate::kj::test_helpers::s;
    use crate::kj::test_helpers::character_row;

    fn spec() -> GateSpec {
        GateSpec {
            publishes_pair: false, tool_call: None, origin: approval_ledger::types::Origin::KjVerb,
            instance: "builtin.kj".into(),
            tool: "cc.send".into(),
            hook_id: None,
            description: "test ask".into(),
            authorized_label: "some-target".into(),
            statements: vec![crate::kj::gate::GatedStatement {
                rendered: "kj cc send ${TARGET} ${MESSAGE}".into(),
                statement_kind: "kj_verb".into(),
                vars: vec![
                    ("TARGET".into(), VarBinding::Bound),
                    ("MESSAGE".into(), VarBinding::Free),
                ],
                source_index: None,
            }],
            exec_source: None,
            exec_stdin: None,
            planned: Vec::new(),
        }
    }

    /// A shell-gate spec with no stored command and NO free variables. With
    /// no stored command its caller's retry redeems the answer, as a `kj`
    /// verb's does; a real `shell_write` ask carries its command
    /// (`planned_shell_spec`) and runs in the approval worker. Unlike `spec()`
    /// above (whose `MESSAGE` var is deliberately free so it can never be
    /// remembered, per `the_ask_message_body_is_free_so_allow_rules_cannot_learn_it`
    /// in `kj/gate.rs`), this one can actually be learned as an allow rule.
    /// Two calls with the same `(label, rendered)` build digest-identical
    /// asks, which is what makes "remember, then ask again unattended" a
    /// meaningful test.
    fn shell_spec(label: &str, rendered: &str) -> GateSpec {
        GateSpec {
            publishes_pair: false, tool_call: None, origin: approval_ledger::types::Origin::ShellGate,
            instance: "builtin.shell_write".into(),
            tool: "shell_write".into(),
            hook_id: None,
            description: format!("shell_write: {rendered:?}"),
            authorized_label: label.to_string(),
            statements: vec![crate::kj::gate::GatedStatement {
                rendered: rendered.to_string(),
                statement_kind: "command".into(),
                vars: vec![],
                source_index: Some(0),
            }],
            exec_source: None,
            exec_stdin: None,
            planned: Vec::new(),
        }
    }

    /// Poll `list_pending` until one ask shows up, returning its id. Shared
    /// by every test below that fires `run_gate` in the background and needs
    /// the request id to answer it.
    async fn wait_for_pending(d: &crate::kj::KjDispatcher) -> String {
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let db = d.kernel_db.lock();
            if let Some(row) = approval_ledger::ask::list_pending(db.conn_for_ledger()).unwrap().first() {
                return row.request_id.clone();
            }
        }
        panic!("no ask ever went pending");
    }

    /// Non-blocking gate wrapper for tests.
    async fn gate_once(d: &crate::kj::KjDispatcher, c: &KjCaller, spec: GateSpec) -> crate::kj::gate::GateOutcome {
        run_gate(d.kernel(), c, spec, d.kernel.ledger_flows(), &crate::kj::gate_policy::no_config()).await
    }

    #[tokio::test]
    async fn ledger_list_is_empty_then_shows_a_gated_ask() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        let result = d.dispatch(&[s("ledger"), s("list")], &c).await;
        assert!(result.is_ok());
        assert!(result.message().contains("no pending approvals"));

        // The gate escalates and returns immediately, leaving a pending
        // ask; it must appear in the list.
        let first = gate_once(&d, &c, spec()).await;
        assert_eq!(first.verdict, crate::kj::gate::GateVerdict::Pending);

        let listed = d.dispatch(&[s("ledger"), s("list")], &c).await;
        assert!(listed.is_ok(), "{listed:?}");
        let listed = listed.message().to_string();
        assert!(listed.contains("test ask"), "list must show the ask: {listed}");
        assert!(listed.contains("kj ledger allow"));

        // Deny it through the verb; the next attempt must observe the
        // refusal.
        let request_id = listed
            .lines()
            .find(|l| l.contains("test ask"))
            .and_then(|l| l.split_whitespace().next())
            .expect("request id is the first column")
            .to_string();
        let result = d
            .dispatch(&[s("ledger"), s("deny"), s(&request_id)], &answering_seat())
            .await;
        assert!(result.is_ok(), "deny must succeed: {result:?}");

        let second = gate_once(&d, &c, spec()).await;
        assert!(!second.allowed());
        // A human said no. That IS a verdict — distinct from the gate
        // being unable to reach one.
        assert_eq!(second.verdict, crate::kj::gate::GateVerdict::Denied);
        assert_eq!(second.ask.expect("a denied ask has a row").request_id, request_id);
    }

    #[tokio::test]
    async fn an_archived_context_s_ask_cannot_be_answered() {
        let d = test_dispatcher().await;
        // A REGISTERED context, because the check reads the context row —
        // `test_caller` mints an id that was never stored.
        let ctx_id = crate::kj::test_helpers::register_rooted_context(&d, Some("arch-answer"), kaijutsu_types::PrincipalId::new(),
        );
        let mut c = test_caller();
        c.inv.context_id = Some(ctx_id);

        let first = gate_once(&d, &c, spec()).await;
        let request_id = first.ask.expect("an escalated ask has a row").request_id;

        {
            let db = d.kernel_db.lock();
            assert!(db.archive_context(ctx_id).expect("archive"), "was live before");
        }

        let refused = d
            .dispatch(&[s("ledger"), s("allow"), s(&request_id)], &answering_seat())
            .await;
        assert!(!refused.is_ok(), "an archived context's ask must not be answerable");
        assert!(
            refused.message().contains("archived"),
            "the refusal must say why, got: {}",
            refused.message()
        );
    }

    /// Peer answering seat (`docs/approval-identity.md`).
    fn answering_seat() -> crate::kj::KjCaller {
        let mut caller = test_caller();
        caller.inv.actor_id = crate::kj::test_helpers::test_reviewer_principal();
        caller
    }

    #[tokio::test]
    async fn decision_span_keeps_the_ask_and_deciding_actor_separate() {
        use tracing::instrument::WithSubscriber;
        use tracing_subscriber::layer::SubscriberExt;

        let spans = SpanCapture::named("approval.decision");
        let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(spans.clone()));
        // While tracing knows one dispatcher it reads a callsite's interest
        // from the registering thread's default alone, so a callsite another
        // test registered first stays disabled here. A second dispatcher ends
        // that mode, and the rebuild counts this one.
        let _every_dispatcher = tracing::Dispatch::new(tracing_subscriber::registry());
        tracing::callsite::rebuild_interest_cache();
        let d = test_dispatcher().await;
        let requester = kaijutsu_types::PrincipalId::new();
        let actor = kaijutsu_types::PrincipalId::new();
        let reviewer = kaijutsu_types::PrincipalId::new();
        let context = register_context(&d, Some("decision-context"), None, requester);
        {
            let db = d.kernel_db.lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                ..character_row(reviewer, "decision-reviewer")
            }).unwrap();
            db.assign_test_review(context, Some(actor), Some(reviewer)).unwrap();
        }
        let caller = KjCaller {
            privileged: true,
            ..KjCaller::new(crate::invocation::Invocation::new(requester, Some(context), kaijutsu_types::SessionId::new()).with_actor(actor, Some(reviewer)))
        };
        let pending = gate_once(&d, &caller, spec()).await;
        let request_id = pending.ask.expect("gate asks").request_id;
        let mut director = caller.clone();
        director.inv.actor_id = reviewer;
        let decision = d.dispatch(&[s("ledger"), s("allow"), s(&request_id)], &director).with_subscriber(dispatch).await;
        assert!(decision.is_ok(), "{decision:?}");

        let spans = spans.fields();
        let fields = spans.iter().find(|fields| fields.get("ask.id") == Some(&request_id)).expect("decision span");
        assert_eq!(fields.get("decision.actor.id"), Some(&reviewer.to_string()));
        assert_eq!(fields.get("principal.id"), Some(&requester.to_string()));
        assert_eq!(fields.get("actor.id"), Some(&actor.to_string()));
        assert_eq!(fields.get("reviewer.id"), Some(&reviewer.to_string()));
        assert_eq!(fields.get("context.id"), Some(&context.to_string()));
    }

    #[tokio::test]
    async fn ledger_allow_refuses_the_seat_that_raised_the_ask() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        let first = gate_once(&d, &c, spec()).await;
        let request_id = first.ask.expect("an escalated ask has a row").request_id;

        let refused = d
            .dispatch(&[s("ledger"), s("allow"), s(&request_id)], &c)
            .await;
        assert!(!refused.is_ok(), "a seat must not answer its own ask");
        assert!(
            refused.message().contains("the answering actor performed this operation"),
            "the refusal must say why, got: {}",
            refused.message()
        );

        {
            let db = d.kernel_db.lock();
            let conn = db.conn_for_ledger();
            // Not claimed by the refused answerer: a burnt claim would lock
            // out the seats that MAY answer.
            let row = approval_ledger::ask::get_approval(conn, &request_id).unwrap().unwrap();
            assert_eq!(row.status, approval_ledger::types::ApprovalStatus::Pending);
            assert!(row.claimed_by.is_none());

            let refusals = approval_ledger::ask::list_refusals(conn, &request_id).unwrap();
            assert_eq!(refusals.len(), 1, "the refused attempt must be on the record");
            assert_eq!(refusals[0].reason, "self_approval");
        }

        // Peer-seat approval is permitted, so the ask is still answerable.
        let allowed = d
            .dispatch(&[s("ledger"), s("allow"), s(&request_id)], &answering_seat())
            .await;
        assert!(allowed.is_ok(), "a peer seat must still be able to answer: {allowed:?}");
    }

    /// The owner is the proposal's reviewer, so the ledger's own checks would
    /// let `kj ledger allow` through; only the origin guard stops it.
    #[tokio::test]
    async fn every_ledger_route_refuses_a_console_proposal_and_leaves_it_pending() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let owner = c.inv.actor_id;
        let (console, assist) = (
            register_context(&d, Some("console-ctx"), None, owner),
            register_context(&d, Some("assist-ctx"), None, owner),
        );
        let request_id = {
            let db = d.kernel_db.lock();
            let actor = db.ensure_internal_actor(owner).unwrap();
            db.register_console_assist(assist, owner, console, actor).unwrap();
            db.create_console_proposal(assist, "create_collaborator", &serde_json::json!({"template": "t", "label": "l"}), "make l").unwrap()
        };
        let refusal = "decided only by its owner in the console";
        let mut unrefused = Vec::new();

        for argv in [
            vec![s("ledger"), s("allow"), s(&request_id)],
            vec![s("ledger"), s("deny"), s(&request_id)],
            vec![s("ledger"), s("cancel"), s(&request_id)],
            vec![s("ledger"), s("escalate"), s(&request_id)],
            signal_add_argv("make l", &["--request-id", &request_id]),
        ] {
            let result = d.dispatch(&argv, &c).await;
            if result.is_ok() || !result.message().contains(refusal) {
                unrefused.push(format!("{argv:?}: {result:?}"));
            }
        }
        // The RPC path shares `decide_ask`.
        match decide_ask(d.kernel(), owner, None, &request_id, AskVerdict::Allow, None, false) {
            Err(failure) if failure.message.contains(refusal) => {}
            other => unrefused.push(format!("decide_ask: {other:?}")),
        }
        assert!(unrefused.is_empty(), "routes that did not refuse: {unrefused:#?}");

        let db = d.kernel_db.lock();
        let conn = db.conn_for_ledger();
        let row = approval_ledger::ask::get_approval(conn, &request_id).unwrap().unwrap();
        assert_eq!(row.status, approval_ledger::types::ApprovalStatus::Pending);
        assert!(approval_ledger::ask::list_signals(conn, &request_id).unwrap().is_empty());
        let reasons: Vec<_> = approval_ledger::ask::list_refusals(conn, &request_id).unwrap()
            .into_iter().map(|r| r.reason).collect();
        assert_eq!(reasons, vec!["console_assist_owner_only"; 6], "each attempt is on the record");
        assert_eq!(db.console_proposal(&request_id).unwrap().unwrap().run_state, crate::kernel_db::ProposalRunState::Waiting);
    }

    #[tokio::test]
    async fn kj_context_create_cannot_name_an_internal_actor() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let actor_name = {
            let db = d.kernel_db.lock();
            let actor = db.ensure_internal_actor(c.inv.actor_id).unwrap();
            db.get_character(actor).unwrap().unwrap().name
        };
        let result = d.dispatch(&[s("context"), s("create"), s(&actor_name), s("--name"), s("sneaky")], &c).await;
        assert!(!result.is_ok(), "{result:?}");
        assert!(result.message().contains("no character named"), "{}", result.message());
        assert!(d.kernel_db.lock().find_context_by_label("sneaky").unwrap().is_none());
    }

    #[tokio::test]
    async fn ledger_allow_opens_the_gate_and_a_second_answer_is_loud() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        let first = gate_once(&d, &c, spec()).await;
        assert_eq!(first.verdict, crate::kj::gate::GateVerdict::Pending);
        let request_id = first.ask.expect("an escalated ask has a row").request_id;

        let result = d
            .dispatch(&[s("ledger"), s("allow"), s("--verbose"), s(&request_id)], &answering_seat())
            .await;
        assert!(result.is_ok(), "allow must succeed: {result:?}");
        assert!(result.message().starts_with("allowed ask"));

        // Answering again is a loud error naming the terminal status, never
        // a silent no-op (guarantee 6).
        let again = d
            .dispatch(&[s("ledger"), s("allow"), s(&request_id)], &answering_seat())
            .await;
        assert!(!again.is_ok());
        assert!(again.message().contains("not `pending`") || again.message().contains("already"));

        // The answer already given is redeemed by the next attempt.
        let second = gate_once(&d, &c, spec()).await;
        assert!(second.allowed());
        assert_eq!(second.ask.expect("a redeemed ask has a row").request_id, request_id);
    }

    #[tokio::test]
    async fn ledger_show_renders_the_statement_being_authorized() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        let kernel = d.kernel().clone();
        let caller = c.clone();
        let flows = d.kernel.ledger_flows().clone();
        let gate = tokio::spawn(async move {
            run_gate(&kernel, &caller, spec(), &flows, &crate::kj::gate_policy::no_config()).await
        });

        let mut request_id = String::new();
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let db = d.kernel_db.lock();
            if let Some(row) = approval_ledger::ask::list_pending(db.conn_for_ledger())
                .unwrap()
                .first()
            {
                request_id = row.request_id.clone();
                break;
            }
        }

        let result = d
            .dispatch(&[s("ledger"), s("show"), s("--verbose"), s(&request_id)], &c)
            .await;
        assert!(result.is_ok(), "{result:?}");
        let msg = result.message();
        assert!(msg.contains("kj cc send ${TARGET} ${MESSAGE}"), "{msg}");
        assert!(msg.contains("some-target"), "raw typed label, finding #3: {msg}");

        // The structured payload has to carry enough to ROUTE the ask, not
        // just print it: a client with several live sessions decides whose
        // screen this belongs on by its context, and cannot do that from
        // prose. Asserted here because the human-readable rendering above
        // would keep passing while a client silently lost the ability.
        let data = match &result {
            KjResult::Ok { data: Some(d), .. } => d.clone(),
            other => panic!("kj ledger show must emit structured data: {other:?}"),
        };
        assert_eq!(
            data["context_id"].as_str(),
            Some(c.inv.context_id.expect("the test caller has a context").to_string().as_str()),
            "show must name the context the ask belongs to: {data}"
        );
        assert_eq!(data["instance"].as_str(), Some("builtin.kj"), "{data}");
        assert_eq!(data["tool"].as_str(), Some("cc.send"), "{data}");
        assert_eq!(data["request_id"].as_str(), Some(request_id.as_str()), "{data}");

        // Clean up the pending ask so the spawned gate terminates.
        d.dispatch(&[s("ledger"), s("deny"), s(&request_id)], &answering_seat())
            .await;
        let _ = gate.await;
    }

    /// A reviewer whose prompt was cancelled denies the ask, and the ledger
    /// says the prompt was cancelled rather than answered.
    #[tokio::test]
    async fn a_cancelled_prompt_denies_the_ask_and_says_so() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let request = gate_once(&d, &c, spec()).await.ask.expect("a pending ask").request_id;
        let denied = d.dispatch(&[s("ledger"), s("deny"), s(&request), s("--cancelled")], &answering_seat()).await;
        assert!(denied.is_ok(), "{denied:?}");
        let KjResult::Ok { data: Some(data), .. } = d.dispatch(&[s("ledger"), s("show"), s("--verbose"), s(&request)], &c).await
        else { panic!("missing structured ask"); };
        assert_eq!(data["status"], "denied", "{data}");
        assert_eq!(data["decided_option"], "prompt_cancelled", "{data}");

        let other = gate_once(&d, &c, spec()).await.ask.expect("a pending ask").request_id;
        let remembered = d.dispatch(&[s("ledger"), s("deny"), s(&other), s("--cancelled"), s("--remember"), s("always")], &answering_seat()).await;
        assert!(!remembered.is_ok(), "a cancelled prompt teaches no rule: {remembered:?}");
    }

    /// An ask a model's tool call raised names that call from the moment it
    /// is visible, and an ask no call raised names none.
    #[tokio::test]
    async fn ledger_show_names_the_tool_call_that_raised_the_ask() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let context = c.inv.context_id.expect("the test caller has a context");
        let call = kaijutsu_types::BlockId::new(context, c.inv.actor_id, 7);
        let mut raised = spec();
        raised.tool_call = Some(call);
        let request = gate_once(&d, &c, raised).await.ask.expect("a pending ask").request_id;
        let shown = d.dispatch(&[s("ledger"), s("show"), s("--verbose"), s(&request)], &c).await;
        assert!(shown.message().contains(&format!("tool_call:  {}", call.to_key())), "{}", shown.message());
        let KjResult::Ok { data: Some(data), .. } = shown else { panic!("missing structured ask"); };
        assert_eq!(data["tool_call_block_id"].as_str(), Some(call.to_key().as_str()), "{data}");

        let plain = gate_once(&d, &c, spec()).await.ask.expect("a pending ask").request_id;
        let KjResult::Ok { data: Some(data), .. } = d.dispatch(&[s("ledger"), s("show"), s("--verbose"), s(&plain)], &c).await
        else { panic!("missing structured ask"); };
        assert!(data["tool_call_block_id"].is_null(), "{data}");

        // A call from another context cannot name this ask; the gate records nothing.
        let mut foreign = spec();
        foreign.tool_call = Some(kaijutsu_types::BlockId::new(kaijutsu_types::ContextId::new(), c.inv.actor_id, 1));
        let refused = gate_once(&d, &c, foreign).await;
        assert_eq!(refused.verdict, crate::kj::gate::GateVerdict::Unavailable, "{}", refused.reason);
        assert!(refused.ask.is_none());
    }

    /// The first listing and the first push carry the tool call that raised
    /// the ask; an ask no call raised carries none.
    #[tokio::test]
    async fn a_listed_ask_names_the_tool_call_that_raised_it() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let context = c.inv.context_id.expect("the test caller has a context");
        let call = kaijutsu_types::BlockId::new(context, c.inv.actor_id, 7);
        let mut raised = spec();
        raised.tool_call = Some(call);
        let from_call = gate_once(&d, &c, raised).await.ask.expect("a pending ask").request_id;
        let direct = gate_once(&d, &c, spec()).await.ask.expect("a pending ask").request_id;

        let db = d.kernel_db().lock();
        let listing = crate::ledger_view::list_asks(&db, &AskFilter::default()).unwrap();
        let of = |id: &str| listing.asks.iter().find(|a| a.request_id == id).expect("listed").clone();
        assert_eq!(of(&from_call).tool_call_block_id, Some(call));
        assert_eq!(of(&direct).tool_call_block_id, None);
        let (_, pushed) = crate::ledger_view::asks_changed_since(&db, 0).unwrap();
        assert_eq!(pushed.iter().find(|a| a.request_id == from_call).unwrap().tool_call_block_id, Some(call));
        let detail = crate::ledger_view::get_ask(&db, &from_call).unwrap().unwrap();
        assert_eq!(detail.summary.tool_call_block_id, Some(call));
    }

    /// A summary names the lineage root, and names none when the lineage
    /// has no live root. It says whether the ask carries a program.
    #[tokio::test]
    async fn a_listed_ask_names_its_lineage_root_and_whether_it_carries_a_program() {
        let d = test_dispatcher().await;
        let ann = crate::kj::test_helpers::test_reviewer_principal();
        let c = registered_caller(&d);
        let mut with_program = spec();
        with_program.exec_source = Some("echo hi".into());
        let program = gate_once(&d, &c, with_program).await.ask.unwrap().request_id;
        let plain = gate_once(&d, &c, spec()).await.ask.unwrap().request_id;

        {
            let db = d.kernel_db().lock();
            let listing = crate::ledger_view::list_asks(&db, &AskFilter::default()).unwrap();
            for ask in &listing.asks {
                assert_eq!(ask.lineage_root.as_ref().map(|r| r.id), Some(ann), "{ask:?}");
            }
            let of = |id: &str| listing.asks.iter().find(|a| a.request_id == id).unwrap().clone();
            assert!(of(&program).has_exec_source);
            assert!(!of(&plain).has_exec_source);
        }

        // The root retires: the lineage has none, and the card says so.
        d.kernel_db().lock().conn_for_ledger().execute(
            "UPDATE characters SET retired_at = 1 WHERE principal_id = ?1", [ann.as_bytes().as_slice()],
        ).unwrap();
        let db = d.kernel_db().lock();
        let listing = crate::ledger_view::list_asks(&db, &AskFilter::default()).unwrap();
        assert!(!listing.asks.is_empty());
        assert!(listing.asks.iter().all(|a| a.lineage_root.is_none()), "{listing:?}");
    }

    /// A broken supervisor chain is a fault, not a lineage without a root: the
    /// listing and an escalation refuse and name it, instead of reading as
    /// "no root" (which would turn into a misleading authorization error).
    #[tokio::test]
    async fn a_supervisor_cycle_fails_the_listing_and_the_escalation_loudly() {
        let d = test_dispatcher().await;
        let ann = crate::kj::test_helpers::test_reviewer_principal();
        let c = registered_caller(&d);
        let ctx = c.inv.context_id.unwrap();
        let ask = gate_once(&d, &c, spec()).await.ask.unwrap();
        {
            // The root context now answers to its own descendant.
            let db = d.kernel_db().lock();
            let root = db.supervisor_of(ctx).unwrap().expect("the caller's context has a senpai");
            db.conn_for_ledger().execute(
                "UPDATE contexts SET senpai_ctx = ?1 WHERE context_id = ?2",
                rusqlite::params![ctx.as_bytes().as_slice(), root.as_bytes().as_slice()],
            ).unwrap();
            let error = crate::ledger_view::list_asks(&db, &AskFilter::default()).unwrap_err();
            assert!(error.contains("cycle") && error.contains(&ask.request_id), "{error}");
        }
        let reviewer = c.clone().with_actor(ann, Some(ann));
        let refused = d.dispatch(&[s("ledger"), s("escalate"), ask.request_id.clone(), s("--to"), s("ann")], &reviewer).await;
        assert!(!refused.is_ok());
        assert!(refused.message().contains("cycle"), "a fault is named, not reported as missing authority: {}", refused.message());
        assert!(!refused.message().contains("only be escalated by its assigned reviewer"), "{}", refused.message());
    }

    #[tokio::test]
    async fn ledger_show_distinguishes_an_answer_from_an_abandoned_invocation() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let mut paired = spec();
        paired.publishes_pair = true;
        let request = gate_once(&d, &c, paired).await.ask.unwrap().request_id;
        assert!(d.dispatch(&[s("ledger"), s("allow"), s(&request)], &answering_seat()).await.is_ok());
        d.kernel_db.lock().in_transaction(|db| db.abandon_approval_pair(&request, None, "Caller stopped. Approved source did not run.")).unwrap();
        let shown = d.dispatch(&[s("ledger"), s("show"), s("--verbose"), s(&request)], &c).await;
        assert!(shown.is_ok(), "{shown:?}");
        assert!(shown.message().contains("publication: abandoned"), "{}", shown.message());
        assert!(shown.message().contains("Approved source did not run."));
        let KjResult::Ok { data: Some(data), .. } = shown else { panic!("missing structured ask"); };
        assert_eq!(data["status"], "allowed");
        assert!(data["redeemed_at"].is_number());
        assert_eq!(data["publication_abandoned"], "Caller stopped. Approved source did not run.");
    }

    /// Identity and redemption remain distinct across pending, answered and spent asks.
    #[tokio::test]
    async fn ledger_show_reports_the_principal_and_whether_the_answer_is_spent() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        let first = gate_once(&d, &c, spec()).await;
        let request_id = first.ask.expect("an escalated ask has a row").request_id;

        let show = |id: String| {
            let d = &d;
            let c = &c;
            async move { d.dispatch(&[s("ledger"), s("show"), s("--verbose"), s(&id)], c).await }
        };

        let pending = show(request_id.clone()).await;
        assert!(pending.is_ok(), "{pending:?}");
        let msg = pending.message().to_string();
        assert!(
            msg.contains(&format!("principal:  {}", c.inv.principal_id)),
            "show must name the principal that raised the ask: {msg}"
        );
        assert!(
            msg.contains(&format!("context:    {}", c.inv.context_id.expect("the test caller has a context"))),
            "show must name the context the ask belongs to: {msg}"
        );
        assert!(
            !msg.contains("redeemed:"),
            "a pending ask has no answer to spend, so it must claim nothing about redemption: {msg}"
        );
        let pending_data = match &pending {
            KjResult::Ok { data: Some(d), .. } => d.clone(),
            other => panic!("kj ledger show must emit structured data: {other:?}"),
        };
        assert!(pending_data["decided_by"].is_null(), "nobody has decided a pending ask: {pending_data}");
        assert!(pending_data["decided_at"].is_null(), "{pending_data}");
        assert!(
            pending_data["created_at"].as_i64().is_some_and(|at| at > 0),
            "created_at is a unix-epoch millisecond stamp: {pending_data}"
        );

        let answerer = answering_seat();
        let allowed = d
            .dispatch(&[s("ledger"), s("allow"), s(&request_id)], &answerer)
            .await;
        assert!(allowed.is_ok(), "{allowed:?}");

        let unspent = show(request_id.clone()).await;
        assert!(
            unspent.message().contains("redeemed:   no"),
            "an answered ask nobody has collected must say so: {}",
            unspent.message()
        );
        let data = match &unspent {
            KjResult::Ok { data: Some(d), .. } => d.clone(),
            other => panic!("kj ledger show must emit structured data: {other:?}"),
        };
        assert_eq!(
            data["principal_id"].as_str(),
            Some(c.inv.principal_id.to_string().as_str()),
            "{data}"
        );
        assert!(data["redeemed_at"].is_null(), "an unspent answer has no redemption stamp: {data}");
        assert_eq!(
            data["decided_by"].as_str(),
            Some(answerer.inv.actor_id.to_string().as_str()),
            "{data}"
        );
        assert_eq!(data["decided_option"].as_str(), Some("allow_once"), "{data}");
        assert!(data["decided_at"].as_i64().is_some_and(|at| at > 0), "{data}");
        assert!(
            unspent.message().contains(&format!("decided_by: {}", answerer.inv.actor_id)),
            "show must name who decided: {}",
            unspent.message()
        );

        // The retry collects the answer; that is what makes it spent.
        let second = gate_once(&d, &c, spec()).await;
        assert!(second.allowed(), "the stored answer must authorize the retry");

        let spent = show(request_id).await;
        let msg = spent.message().to_string();
        assert!(
            msg.contains("redeemed:") && !msg.contains("redeemed:   no"),
            "a collected answer must report its redemption stamp: {msg}"
        );
        let data = match &spent {
            KjResult::Ok { data: Some(d), .. } => d.clone(),
            other => panic!("kj ledger show must emit structured data: {other:?}"),
        };
        assert!(
            data["redeemed_at"].as_i64().is_some_and(|at| at > 0),
            "redeemed_at is a unix-epoch millisecond stamp: {data}"
        );
    }

    #[tokio::test]
    async fn ledger_show_reports_what_an_approval_runs_with() {
        let d = test_dispatcher().await;
        let ctx_id = crate::kj::test_helpers::register_rooted_context(&d, Some("show-exec-source"), PrincipalId::new(),
        );
        d.kernel_db.lock().set_context_env(ctx_id, "FOO", "asked").unwrap();
        d.kernel_db
            .lock()
            .upsert_context_shell(&crate::kernel_db::ContextShellRow {
                context_id: ctx_id,
                cwd: Some("/work/dir".into()),
                updated_at: 0,
            })
            .unwrap();
        let mut c = test_caller();
        c.inv.context_id = Some(ctx_id);

        let spec = crate::kj::shell_gate::build_shell_gate_spec("echo ${FOO} ${BAR}").unwrap();
        let first = gate_once(&d, &c, spec).await;
        let request_id = first.ask.expect("an escalated ask has a row").request_id;

        let result = d
            .dispatch(&[s("ledger"), s("show"), s("--verbose"), s(&request_id)], &c)
            .await;
        assert!(result.is_ok(), "{result:?}");
        let msg = result.message().to_string();
        assert!(msg.contains("exec_source: echo ${FOO} ${BAR}"), "{msg}");
        assert!(msg.contains("cwd:        /work/dir"), "{msg}");
        assert!(msg.contains("env:        FOO=\"asked\""), "{msg}");
        assert!(msg.contains("env:        BAR unset"), "{msg}");

        let data = match &result {
            KjResult::Ok { data: Some(d), .. } => d.clone(),
            other => panic!("kj ledger show must emit structured data: {other:?}"),
        };
        assert_eq!(data["exec_source"].as_str(), Some("echo ${FOO} ${BAR}"), "{data}");
        assert_eq!(data["cwd"].as_str(), Some("/work/dir"), "{data}");
        // Rows come in the ask's recorded order, which follows kaish's
        // free-variable listing rather than the source; look up by name.
        let env = data["env"].as_array().expect("env is an array");
        // The two free variables, and the PATH names are looked up on.
        assert_eq!(env.len(), 3, "{data}");
        let by_name = |name: &str| {
            env.iter()
                .find(|e| e["name"] == name)
                .unwrap_or_else(|| panic!("env row {name} missing: {data}"))
        };
        assert_eq!(by_name("FOO")["value"], "asked");
        assert!(by_name("BAR")["value"].is_null());

        // Clean up the pending ask so the spawned gate terminates.
        d.dispatch(&[s("ledger"), s("deny"), s(&request_id)], &answering_seat())
            .await;
    }

    /// Both decision verbs report themselves in correct English. The `deny`
    /// half is the point: the message is built from the verb name, and
    /// appending "ed" to "deny" shipped "denyed" to every human who denied
    /// an ask. The pre-existing assertion covered only the `allow` branch,
    /// where that construction happens to be correct.
    #[tokio::test]
    async fn a_decision_reports_itself_in_correct_english() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        // A distinct label per verb, or the `deny` iteration's ask would
        // collide with the `allow` iteration's (same digest + label) and get
        // REDEEMED instead of freshly created — each iteration wants its own
        // ask to decide.
        fn spec_for(label: &str) -> GateSpec {
            GateSpec { authorized_label: label.to_string(), ..spec() }
        }

        for (verb, expected) in [("allow", "allowed ask"), ("deny", "denied ask")] {
            let first = gate_once(&d, &c, spec_for(verb)).await;
            assert_eq!(first.verdict, crate::kj::gate::GateVerdict::Pending);
            let request_id = first.ask.expect("an escalated ask has a row").request_id;

            let result = d.dispatch(&[s("ledger"), s(verb), s("--verbose"), s(&request_id)], &answering_seat()).await;
            assert!(result.is_ok(), "{verb} must succeed: {result:?}");
            assert!(
                result.message().starts_with(expected),
                "`kj ledger {verb}` must report \"{expected}\", got: {}",
                result.message()
            );
        }
    }

    #[tokio::test]
    async fn ledger_show_compact_preserves_multiline_exec_cwd_env_and_drops_data() {
        let d = test_dispatcher().await;
        let ctx_id = crate::kj::test_helpers::register_rooted_context(
            &d,
            Some("compact-exec-source"),
            PrincipalId::new(),
        );
        d.kernel_db.lock().set_context_env(ctx_id, "FOO", "asked").unwrap();
        d.kernel_db
            .lock()
            .upsert_context_shell(&crate::kernel_db::ContextShellRow {
                context_id: ctx_id,
                cwd: Some("/work/project".into()),
                updated_at: 0,
            })
            .unwrap();
        let mut c = test_caller();
        c.inv.context_id = Some(ctx_id);

        let script = "printf '%s\\n' \"$FOO\"\necho \"${BAR:-fallback}\"\ntrue";
        let spec = crate::kj::shell_gate::build_shell_gate_spec(script).unwrap();
        let gated = gate_once(&d, &c, spec).await;
        let request_id = gated.ask.expect("an escalated ask has a row").request_id;

        let full = d
            .dispatch(&[s("ledger"), s("show"), s("--verbose"), s(&request_id)], &c)
            .await;
        let KjResult::Ok { message: full_msg, data: Some(full_data), .. } = &full else {
            panic!("show --verbose must emit structured data: {full:?}");
        };
        let compact = d
            .dispatch(&[s("ledger"), s("show"), s(&request_id)], &c)
            .await;
        let KjResult::Ok { message: compact_msg, data: None, .. } = &compact else {
            panic!("compact show must omit duplicate data: {compact:?}");
        };

        assert!(compact_msg.contains(&format!("ask {request_id} [pending] shell_gate")), "{compact_msg}");
        assert!(compact_msg.contains(&format!("ctx={ctx_id}")), "{compact_msg}");
        assert!(compact_msg.contains(&format!("req={}", c.inv.principal_id)) || compact_msg.contains(&c.inv.principal_id.to_string()), "{compact_msg}");
        assert!(compact_msg.contains("cwd: /work/project"), "{compact_msg}");
        assert!(compact_msg.contains("FOO=\"asked\""), "{compact_msg}");
        assert!(compact_msg.contains("BAR unset"), "{compact_msg}");
        assert!(compact_msg.contains(&format!("exec:\n{script}")), "must keep exact multiline exec_source:\n{compact_msg}");

        let full_env_bytes = serde_json::json!({ "stdout": full_msg, "data": full_data }).to_string().len();
        let compact_env_bytes = serde_json::json!({ "stdout": compact_msg, "data": serde_json::Value::Null }).to_string().len();
        println!(
            "MEASURE show: full_msg={}B compact_msg={}B | full_env={}B compact_env={}B",
            full_msg.len(),
            compact_msg.len(),
            full_env_bytes,
            compact_env_bytes,
        );
        assert!(compact_msg.len() < full_msg.len(), "{compact_msg}\nvs\n{full_msg}");
        assert!(compact_env_bytes * 2 < full_env_bytes, "{compact_env_bytes} vs {full_env_bytes}");
    }

    #[tokio::test]
    async fn ledger_show_compact_preserves_captured_stdin() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let stdin = "first input line\nsecond input line\n";
        let spec = crate::kj::shell_gate::build_shell_gate_spec_with_stdin(
            "cat", Some(stdin.to_string()),
        ).unwrap();
        let id = gate_once(&d, &c, spec).await.ask.expect("ask").request_id;

        let full = d.dispatch(&[s("ledger"), s("show"), s(&id)], &c).await;
        assert!(full.is_ok(), "{full:?}");
        assert!(full.message().contains(stdin), "{}", full.message());

        let compact = d.dispatch(&[s("ledger"), s("show"), s(&id)], &c).await;
        assert!(compact.is_ok(), "{compact:?}");
        assert!(compact.message().contains(stdin), "captured stdin missing from compact show:\n{}", compact.message());
    }

    #[tokio::test]
    async fn ledger_show_compact_multi_id_and_partial_failure() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let spec_for = |label: &str| GateSpec {
            authorized_label: label.to_string(),
            ..spec()
        };
        let id1 = gate_once(&d, &c, spec_for("multi-1")).await.ask.expect("ask1").request_id;
        let id2 = gate_once(&d, &c, spec_for("multi-2")).await.ask.expect("ask2").request_id;

        // With --verbose, multiple ids must fail loudly.
        let refused = d
            .dispatch(&[s("ledger"), s("show"), s("--verbose"), s(&id1), s(&id2)], &c)
            .await;
        assert!(!refused.is_ok(), "{refused:?}");
        assert!(refused.message().contains("compact"), "{}", refused.message());

        // By default, both render with no duplicate .data.
        let both = d
            .dispatch(&[s("ledger"), s("show"), s(&id1), s(&id2)], &c)
            .await;
        let KjResult::Ok { message, data: None, .. } = &both else {
            panic!("expected Ok with data: None, got {both:?}");
        };
        assert!(message.contains(&format!("ask {id1} [pending]")), "{message}");
        assert!(message.contains(&format!("ask {id2} [pending]")), "{message}");
        assert!(message.contains("\n---\n"), "{message}");

        // Partial failure reports the valid ask AND the missing ask with Err exit.
        let partial = d
            .dispatch(&[s("ledger"), s("show"), s(&id1), s("no-such-ask")], &c)
            .await;
        assert!(!partial.is_ok(), "partial failure must return Err: {partial:?}");
        assert!(partial.message().contains(&format!("ask {id1} [pending]")), "{}", partial.message());
        assert!(partial.message().contains("error: kj ledger: no such ask no-such-ask"), "{}", partial.message());
    }

    #[tokio::test]
    async fn ledger_show_compact_falls_back_for_signals_and_unfamiliar_origin() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let id = gate_once(&d, &c, spec()).await.ask.expect("ask").request_id;

        // `--signals` falls back to the full text view while keeping data: None.
        let with_signals = d
            .dispatch(&[s("ledger"), s("show"), s("--signals"), s(&id)], &c)
            .await;
        let KjResult::Ok { message, data: None, .. } = &with_signals else {
            panic!("expected Ok with data: None, got {with_signals:?}");
        };
        assert!(message.contains("request:    "), "must fall back to full format: {message}");

        // Unfamiliar origin (Refusal) falls back to the full text view while keeping data: None.
        let ctx_id = c.inv.context_id.expect("registered caller has context");
        let refusal_id = approval_ledger::ask::create_ask(
            d.kernel_db.lock().conn_for_ledger(),
            &NewAsk {
                context_id: ctx_id.as_bytes().to_vec(),
                principal_id: c.inv.principal_id.as_bytes().to_vec(),
                actor_id: c.inv.actor_id.as_bytes().to_vec(),
                reviewer_id: answering_seat().inv.actor_id.as_bytes().to_vec(),
                origin: Origin::Refusal,
                description: "refused context review".to_string(),
                authorized_label: Some("refusal-label".to_string()),
                instance: None,
                tool: None,
                hook_id: None,
                statements: vec![],
                rc_run_id: None,
                expires_at: None,
                options: vec![],
                signals: vec![],
                exec_source: None,
                exec_stdin: None,
                continuation_epoch: None,
                cwd: None,
                env: vec![],
            },
        )
        .expect("insert refusal ask");

        let fallback = d
            .dispatch(&[s("ledger"), s("show"), s(&refusal_id)], &c)
            .await;
        let KjResult::Ok { message, data: None, .. } = &fallback else {
            panic!("expected Ok with data: None, got {fallback:?}");
        };
        assert!(message.contains("request:    "), "unfamiliar origin must fall back: {message}");
        assert!(message.contains("origin:     refusal"), "{message}");
    }

    #[tokio::test]
    async fn ledger_allow_and_deny_compact_receipts_and_failure_modes() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let description = "shell_write: \"a synthetic command with a long judge rationale that should not ride every compact receipt\"";
        let sized = |label: &str| GateSpec {
            description: description.to_string(),
            authorized_label: label.to_string(),
            ..spec()
        };

        // Explicit --verbose allow keeps full text + structured data.
        let full_id = gate_once(&d, &c, sized("full-receipt")).await.ask.expect("ask").request_id;
        let full = d
            .dispatch(&[s("ledger"), s("allow"), s("--verbose"), s(&full_id)], &answering_seat())
            .await;
        let KjResult::Ok { message: full_msg, data: Some(full_data), .. } = &full else {
            panic!("allow --verbose must emit data: {full:?}");
        };
        assert!(full_msg.starts_with(&format!("allowed ask {full_id}")), "{full_msg}");

        // Compact allow returns one line and no duplicate .data.
        let allow_id = gate_once(&d, &c, sized("compact-allow")).await.ask.expect("ask").request_id;
        let allow_res = d
            .dispatch(&[s("ledger"), s("allow"), s(&allow_id)], &answering_seat())
            .await;
        let KjResult::Ok { message: allow_msg, data: None, .. } = &allow_res else {
            panic!("compact allow must omit data: {allow_res:?}");
        };
        assert_eq!(allow_msg, &format!("allowed {allow_id}"));

        // Compact deny returns one line and no duplicate .data.
        let deny_id = gate_once(&d, &c, sized("compact-deny")).await.ask.expect("ask").request_id;
        let deny_res = d
            .dispatch(&[s("ledger"), s("deny"), s(&deny_id)], &answering_seat())
            .await;
        let KjResult::Ok { message: deny_msg, data: None, .. } = &deny_res else {
            panic!("compact deny must omit data: {deny_res:?}");
        };
        assert_eq!(deny_msg, &format!("denied {deny_id}"));

        // Compact deny --cancelled keeps distinct (cancelled) marker.
        let cancel_id = gate_once(&d, &c, sized("compact-cancel")).await.ask.expect("ask").request_id;
        let cancel_res = d
            .dispatch(
                &[s("ledger"), s("deny"), s(&cancel_id), s("--cancelled")],
                &answering_seat(),
            )
            .await;
        let KjResult::Ok { message: cancel_msg, data: None, .. } = &cancel_res else {
            panic!("compact deny --cancelled must omit data: {cancel_res:?}");
        };
        assert_eq!(cancel_msg, &format!("denied {cancel_id} (cancelled)"));

        // Compact allow --remember on a free-variable statement preserves the partial-success warning.
        let warn_id = gate_once(&d, &c, sized("compact-warn")).await.ask.expect("ask").request_id;
        let warn_res = d
            .dispatch(
                &[s("ledger"), s("allow"), s(&warn_id), s("--remember"), s("session")],
                &answering_seat(),
            )
            .await;
        let KjResult::Ok { message: warn_msg, data: None, .. } = &warn_res else {
            panic!("compact allow --remember must omit data: {warn_res:?}");
        };
        assert!(warn_msg.starts_with(&format!("allowed {warn_id}; NOT remembered")), "{warn_msg}");
        assert!(!warn_msg.contains('\n'), "compact receipt warning stays one line: {warn_msg}");

        let full_env_bytes = serde_json::json!({ "stdout": full_msg, "data": full_data }).to_string().len();
        let compact_env_bytes = serde_json::json!({ "stdout": allow_msg, "data": serde_json::Value::Null }).to_string().len();
        println!(
            "MEASURE allow: full_msg={}B compact_msg={}B | full_env={}B compact_env={}B",
            full_msg.len(),
            allow_msg.len(),
            full_env_bytes,
            compact_env_bytes,
        );
        assert!(allow_msg.len() * 3 < full_msg.len(), "{} vs {}", allow_msg.len(), full_msg.len());
        assert!(compact_env_bytes * 3 < full_env_bytes, "{compact_env_bytes} vs {full_env_bytes}");
    }

    #[tokio::test]
    async fn ledger_show_allow_deny_default_compact_and_opt_in_verbose_json() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let stdin = "stdin line 1\nstdin line 2\n";
        let spec_stdin = crate::kj::shell_gate::build_shell_gate_spec_with_stdin(
            "cat",
            Some(stdin.to_string()),
        )
        .unwrap();
        let id = gate_once(&d, &c, spec_stdin).await.ask.expect("ask").request_id;

        // Default `show` is compact, keeps captured stdin, omits duplicate .data,
        // and includes a short discovery hint for --verbose.
        let default_show = d.dispatch(&[s("ledger"), s("show"), s(&id)], &c).await;
        let KjResult::Ok { message: default_msg, data: None, .. } = &default_show else {
            panic!("default show must be compact with data: None, got {default_show:?}");
        };
        assert!(default_msg.contains(&format!("ask {id} [pending]")), "{default_msg}");
        assert!(default_msg.contains(stdin), "default compact show must preserve stdin:\n{default_msg}");
        assert!(default_msg.contains("--verbose"), "default compact show must hint --verbose:\n{default_msg}");

        // `--verbose` restores the full view with .data.
        let full = d.dispatch(&[s("ledger"), s("show"), s("--verbose"), s(&id)], &c).await;
        let KjResult::Ok { message: full_msg, data: Some(full_data), .. } = &full else {
            panic!("show --verbose must emit full text + data, got {full:?}");
        };
        assert!(full_msg.contains("request:    "), "show --verbose must show full view:\n{full_msg}");
        assert_eq!(full_data["request_id"].as_str(), Some(id.as_str()), "{full_data}");

        // Explicit `--json` preserves structured .data.
        let json_show = d.dispatch(&[s("ledger"), s("show"), s("--json"), s(&id)], &c).await;
        let KjResult::Ok { data: Some(json_data), .. } = &json_show else {
            panic!("show --json must emit data, got {json_show:?}");
        };
        assert_eq!(json_data["request_id"].as_str(), Some(id.as_str()), "{json_data}");

        // Default `allow` is a single-line receipt with data: None.
        let allowed = d.dispatch(&[s("ledger"), s("allow"), s(&id)], &answering_seat()).await;
        let KjResult::Ok { message: allow_msg, data: None, .. } = &allowed else {
            panic!("default allow must be compact with data: None, got {allowed:?}");
        };
        assert_eq!(allow_msg, &format!("allowed {id}"));

        // `deny --verbose` and `deny --json` preserve full/structured output.
        let spec_for = |label: &str| GateSpec {
            description: "shell_write: \"long synthetic description\"".to_string(),
            authorized_label: label.to_string(),
            ..spec()
        };
        for (flags, expect_full_msg, expect_data) in [
            (vec![], false, false),
            (vec!["--verbose"], true, true),
            (vec!["--json"], false, true),
        ] {
            let tag = format!("default-receipt-{}", flags.join("-"));
            let req = gate_once(&d, &c, spec_for(&tag)).await.ask.expect("ask").request_id;
            let mut argv = vec![s("ledger"), s("deny"), s(&req)];
            for f in &flags {
                argv.push(s(f));
            }
            let res = d.dispatch(&argv, &answering_seat()).await;
            let KjResult::Ok { message, data, .. } = &res else {
                panic!("deny {flags:?} failed: {res:?}");
            };
            if expect_full_msg {
                assert!(message.starts_with(&format!("denied ask {req}")), "{flags:?}: {message}");
            } else {
                assert_eq!(message, &format!("denied {req}"), "{flags:?}");
            }
            assert_eq!(data.is_some(), expect_data, "{flags:?}: data={data:?}");
        }
    }

    #[tokio::test]
    async fn ledger_of_an_unknown_id_errors_loudly() {
        let d = test_dispatcher().await;
        let result = d
            .dispatch(&[s("ledger"), s("allow"), s("deadbeef")], &answering_seat())
            .await;
        assert!(!result.is_ok());
        assert!(result.message().contains("no such ask"));
    }

    // ── `kj ledger signal add` ─────────────────────────────────────────

    fn signal_add_argv(statement: &str, extra: &[&str]) -> Vec<String> {
        let mut argv = vec![
            s("ledger"),
            s("signal"),
            s("add"),
            s(statement),
            s("--source-id"),
            s("scorer"),
            s("--model-id"),
            s("kube_ordinal_v8"),
            s("--weight-hash"),
            s("abc123"),
            s("--label"),
            s("situation-normal"),
            s("--score"),
            s("0.6"),
            s("--verdict"),
            s("escalate"),
        ];
        argv.extend(extra.iter().map(|s| (*s).to_string()));
        argv
    }

    #[tokio::test]
    async fn ledger_signal_add_auto_allow_creates_an_allowed_ask() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        let argv = signal_add_argv("rm build artifacts now", &["--auto-allow"]);
        let result = d.dispatch(&argv, &c).await;
        assert!(result.is_ok(), "{result:?}");

        let data = match &result {
            KjResult::Ok { data: Some(v), .. } => v.clone(),
            other => panic!("kj ledger signal add --auto-allow must emit structured data: {other:?}"),
        };
        let request_id = data["request_id"].as_str().expect("request_id string").to_string();
        assert_eq!(data["auto_allow"], serde_json::json!(true));

        let db = d.kernel_db.lock();
        let row = approval_ledger::ask::get_approval(db.conn_for_ledger(), &request_id).unwrap().unwrap();
        assert_eq!(row.status, approval_ledger::types::ApprovalStatus::Allowed);
        assert!(row.decided_by.is_none(), "log-only: no human decided this");
        assert_eq!(row.decided_option.as_deref(), Some("auto_allow"));
        assert!(
            row.auto_reason.as_deref().unwrap_or_default().contains("scorer"),
            "auto_reason must name the classifier source: {:?}",
            row.auto_reason
        );

        let signals = approval_ledger::ask::list_signals(db.conn_for_ledger(), &request_id).unwrap();
        assert_eq!(signals.len(), 1);
        assert_eq!(signals[0].label.as_deref(), Some("situation-normal"));
    }

    /// The second half of the design: a hook body's later scored clauses
    /// attach to the SAME ask the first `--auto-allow` call created,
    /// rather than minting a new ask per clause.
    #[tokio::test]
    async fn ledger_signal_add_attaches_to_an_existing_ask_via_request_id() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        let first = d.dispatch(&signal_add_argv("rm build artifacts now", &["--auto-allow"]), &c).await;
        assert!(first.is_ok(), "{first:?}");
        let request_id = match &first {
            KjResult::Ok { data: Some(v), .. } => v["request_id"].as_str().unwrap().to_string(),
            other => panic!("{other:?}"),
        };

        let second = d
            .dispatch(&signal_add_argv("rm build artifacts now", &["--request-id", &request_id]), &c)
            .await;
        assert!(second.is_ok(), "{second:?}");
        let data = match &second {
            KjResult::Ok { data: Some(v), .. } => v.clone(),
            other => panic!("kj ledger signal add --request-id must emit structured data: {other:?}"),
        };
        assert_eq!(data["request_id"], serde_json::json!(request_id));
        assert_eq!(data["seq"], serde_json::json!(1), "the second attach must get seq 1, after the auto-allow call's seq 0");

        let db = d.kernel_db.lock();
        let signals = approval_ledger::ask::list_signals(db.conn_for_ledger(), &request_id).unwrap();
        assert_eq!(signals.len(), 2, "both signals must land on the ONE ask: {signals:?}");
    }

    /// `--stmt-seq`/`--cmd-seq` are the clause position (the escalation-seat
    /// gap `docs/issues.md` names) — round-trip through storage AND show up
    /// in `kj ledger show --signals`'s text, not just its `.data`.
    #[tokio::test]
    async fn ledger_signal_add_stmt_and_cmd_seq_round_trip_through_storage_and_show() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        let created = d
            .dispatch(
                &signal_add_argv(
                    "rm build artifacts now",
                    &["--auto-allow", "--stmt-seq", "0", "--cmd-seq", "2"],
                ),
                &c,
            )
            .await;
        assert!(created.is_ok(), "{created:?}");
        let request_id = match &created {
            KjResult::Ok { data: Some(v), .. } => v["request_id"].as_str().unwrap().to_string(),
            other => panic!("{other:?}"),
        };

        {
            let db = d.kernel_db.lock();
            let signals = approval_ledger::ask::list_signals(db.conn_for_ledger(), &request_id).unwrap();
            assert_eq!(signals.len(), 1);
            assert_eq!(signals[0].stmt_seq, Some(0), "{signals:?}");
            assert_eq!(signals[0].cmd_seq, Some(2), "{signals:?}");
        }

        let shown = d.dispatch(&[s("ledger"), s("show"), s("--verbose"), s(&request_id), s("--signals")], &c).await;
        assert!(shown.is_ok(), "{shown:?}");
        assert!(
            shown.message().contains("clause=0#2"),
            "kj ledger show --signals must render the clause position: {}",
            shown.message()
        );
        let data = match &shown {
            KjResult::Ok { data: Some(v), .. } => v.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(data["signals"][0]["stmt_seq"], serde_json::json!(0), "{data}");
        assert_eq!(data["signals"][0]["cmd_seq"], serde_json::json!(2), "{data}");
    }

    /// Both fields stay optional: a signal with no clause position must
    /// still render, showing `-` rather than a silently-omitted line or an
    /// invented `0`.
    #[tokio::test]
    async fn ledger_signal_add_without_stmt_seq_shows_clause_as_dash() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        let created = d.dispatch(&signal_add_argv("rm build artifacts now", &["--auto-allow"]), &c).await;
        let request_id = match &created {
            KjResult::Ok { data: Some(v), .. } => v["request_id"].as_str().unwrap().to_string(),
            other => panic!("{other:?}"),
        };

        {
            let db = d.kernel_db.lock();
            let signals = approval_ledger::ask::list_signals(db.conn_for_ledger(), &request_id).unwrap();
            assert_eq!(
                signals[0].stmt_seq, None,
                "a signal with no --stmt-seq must stay NULL, not invent 0: {signals:?}"
            );
        }

        let shown = d.dispatch(&[s("ledger"), s("show"), s(&request_id), s("--signals")], &c).await;
        assert!(shown.is_ok(), "{shown:?}");
        assert!(
            shown.message().contains("clause=-"),
            "an unset clause position must render as '-': {}",
            shown.message()
        );
    }

    #[tokio::test]
    async fn ledger_signal_add_requires_auto_allow_or_request_id() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let result = d.dispatch(&signal_add_argv("echo hi", &[]), &c).await;
        assert!(!result.is_ok());
        assert!(result.message().contains("--auto-allow"), "{}", result.message());
        assert!(result.message().contains("--request-id"), "{}", result.message());
    }

    #[tokio::test]
    async fn ledger_signal_add_auto_allow_and_request_id_are_mutually_exclusive() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let result = d
            .dispatch(&signal_add_argv("echo hi", &["--auto-allow", "--request-id", "deadbeef"]), &c)
            .await;
        assert!(!result.is_ok());
        assert!(result.message().contains("mutually exclusive"), "{}", result.message());
    }

    #[tokio::test]
    async fn ledger_signal_add_attach_to_an_unknown_ask_errors_loudly() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let result = d
            .dispatch(&signal_add_argv("echo hi", &["--request-id", "does-not-exist"]), &c)
            .await;
        assert!(!result.is_ok());
        assert!(result.message().contains("no such ask"), "{}", result.message());
    }

    #[tokio::test]
    async fn ledger_signal_add_invalid_verdict_fails_at_parse_time() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let result = d
            .dispatch(
                &[
                    s("ledger"), s("signal"), s("add"), s("echo hi"),
                    s("--verdict"), s("maybe"), s("--auto-allow"),
                ],
                &c,
            )
            .await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("escalate") && result.message().contains("allow"),
            "clap's error should name the valid choices: {}",
            result.message()
        );
    }

    // ── `--signals` on `kj ledger list`/`show` ─────────────────────────

    #[tokio::test]
    async fn ledger_show_signals_flag_includes_signal_detail() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        let created = d.dispatch(&signal_add_argv("rm build artifacts now", &["--auto-allow"]), &c).await;
        let request_id = match &created {
            KjResult::Ok { data: Some(v), .. } => v["request_id"].as_str().unwrap().to_string(),
            other => panic!("{other:?}"),
        };

        // Without --signals: no signals key at all, and no "signal:" line.
        let plain = d.dispatch(&[s("ledger"), s("show"), s("--verbose"), s(&request_id)], &c).await;
        assert!(plain.is_ok(), "{plain:?}");
        assert!(!plain.message().contains("signal:"), "{}", plain.message());
        let plain_data = match &plain {
            KjResult::Ok { data: Some(v), .. } => v.clone(),
            other => panic!("{other:?}"),
        };
        assert!(plain_data.get("signals").is_none(), "{plain_data}");

        // With --signals: the signal shows up in both the text and .data.
        let shown = d.dispatch(&[s("ledger"), s("show"), s("--verbose"), s(&request_id), s("--signals")], &c).await;
        assert!(shown.is_ok(), "{shown:?}");
        assert!(shown.message().contains("signal:"), "{}", shown.message());
        assert!(shown.message().contains("situation-normal"), "{}", shown.message());
        let data = match &shown {
            KjResult::Ok { data: Some(v), .. } => v.clone(),
            other => panic!("{other:?}"),
        };
        let signals = data["signals"].as_array().expect("signals array");
        assert_eq!(signals.len(), 1, "{data}");
        assert_eq!(signals[0]["label"], serde_json::json!("situation-normal"));
        assert_eq!(signals[0]["source_kind"], serde_json::json!("classifier"));
    }

    #[tokio::test]
    async fn ledger_list_signals_flag_adds_a_signals_column_and_reshapes_data() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        let created = d.dispatch(&signal_add_argv("rm build artifacts now", &["--auto-allow"]), &c).await;
        let request_id = match &created {
            KjResult::Ok { data: Some(v), .. } => v["request_id"].as_str().unwrap().to_string(),
            other => panic!("{other:?}"),
        };

        // Default .data stays the flat array-of-ids convention.
        let plain = d.dispatch(&[s("ledger"), s("list"), s("--status"), s("allowed")], &c).await;
        assert!(plain.is_ok(), "{plain:?}");
        let plain_data = match &plain {
            KjResult::Ok { data: Some(v), .. } => v.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(plain_data[0], serde_json::json!(request_id), "{plain_data}");

        // --signals reshapes .data to {request_id, signals} objects and
        // adds a SIGNALS column to the table.
        let with_signals = d
            .dispatch(&[s("ledger"), s("list"), s("--status"), s("allowed"), s("--signals")], &c)
            .await;
        assert!(with_signals.is_ok(), "{with_signals:?}");
        assert!(with_signals.message().contains("SIGNALS"), "{}", with_signals.message());
        let data = match &with_signals {
            KjResult::Ok { data: Some(v), .. } => v.clone(),
            other => panic!("{other:?}"),
        };
        let rows = data.as_array().expect("array of row objects");
        assert_eq!(rows.len(), 1, "{data}");
        assert_eq!(rows[0]["request_id"], serde_json::json!(request_id));
        let sigs = rows[0]["signals"].as_array().expect("signals array");
        assert_eq!(sigs.len(), 1, "{data}");
        assert_eq!(sigs[0]["label"], serde_json::json!("situation-normal"));
    }

    /// A decided ask must drop off `kj ledger list`'s live queue and show
    /// up under `kj ledger list --history` instead — the audit-trail
    /// read-back this slice adds. Asserted on the typed `.data` payload
    /// (an array of request-id strings, per the kj list-command
    /// convention), never on a substring of the human-readable table.
    #[tokio::test]
    async fn ledger_list_history_shows_a_decided_ask_and_the_plain_list_drops_it() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        let kernel = d.kernel().clone();
        let caller = c.clone();
        let flows = d.kernel.ledger_flows().clone();
        let gate = tokio::spawn(async move {
            run_gate(&kernel, &caller, spec(), &flows, &crate::kj::gate_policy::no_config()).await
        });
        let request_id = wait_for_pending(&d).await;

        let deny = d
            .dispatch(&[s("ledger"), s("deny"), s(&request_id)], &answering_seat())
            .await;
        assert!(deny.is_ok(), "deny must succeed: {deny:?}");
        let _ = gate.await;

        let plain = d.dispatch(&[s("ledger"), s("list")], &c).await;
        assert!(plain.is_ok(), "{plain:?}");
        let plain_data = match &plain {
            KjResult::Ok { data: Some(v), .. } => v.clone(),
            other => panic!("kj ledger list must emit structured data: {other:?}"),
        };
        assert!(
            !plain_data
                .as_array()
                .expect(".data must be an array")
                .iter()
                .any(|v| v.as_str() == Some(request_id.as_str())),
            "a decided ask must not appear in the live queue: {plain_data}"
        );

        let history = d
            .dispatch(&[s("ledger"), s("list"), s("--history")], &c)
            .await;
        assert!(history.is_ok(), "{history:?}");
        let history_data = match &history {
            KjResult::Ok { data: Some(v), .. } => v.clone(),
            other => panic!("kj ledger list --history must emit structured data: {other:?}"),
        };
        assert!(
            history_data
                .as_array()
                .expect(".data must be an array")
                .iter()
                .any(|v| v.as_str() == Some(request_id.as_str())),
            "the decided ask must appear in --history: {history_data}"
        );
    }

    /// `--limit` bounds the `.data` array, and the default keeps the most
    /// recently created decided ask first.
    #[tokio::test]
    async fn ledger_list_history_limit_caps_the_data_array_newest_first() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        // A distinct label per decision, or the second ask would collide
        // with the first's (same digest + label) and get REDEEMED instead
        // of freshly created — this test wants two independent decided
        // asks.
        fn spec_for(label: &str) -> GateSpec {
            GateSpec { authorized_label: label.to_string(), ..spec() }
        }

        async fn decide_one(d: &crate::kj::KjDispatcher, c: &KjCaller, label: &str, allow: bool) -> String {
            let first = gate_once(d, c, spec_for(label)).await;
            assert_eq!(first.verdict, crate::kj::gate::GateVerdict::Pending);
            let request_id = first.ask.expect("an escalated ask has a row").request_id;
            let verb = if allow { "allow" } else { "deny" };
            let result = d.dispatch(&[s("ledger"), s(verb), s(&request_id)], &answering_seat()).await;
            assert!(result.is_ok(), "{verb} must succeed: {result:?}");
            request_id
        }

        let first = decide_one(&d, &c, "first-target", false).await;
        // Force a distinct `created_at` millisecond so "newest first" is
        // asserting real ordering, not a coincidence.
        tokio::time::sleep(Duration::from_millis(5)).await;
        let second = decide_one(&d, &c, "second-target", true).await;

        let capped = d
            .dispatch(&[s("ledger"), s("list"), s("--history"), s("--limit"), s("1")], &c)
            .await;
        assert!(capped.is_ok(), "{capped:?}");
        let capped_ids: Vec<String> = match &capped {
            KjResult::Ok { data: Some(v), .. } => {
                v.as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect()
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(capped_ids, vec![second.clone()], "--limit 1 keeps only the newest decided ask");

        let all = d.dispatch(&[s("ledger"), s("list"), s("--history")], &c).await;
        let all_ids: Vec<String> = match &all {
            KjResult::Ok { data: Some(v), .. } => {
                v.as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect()
            }
            other => panic!("{other:?}"),
        };
        assert!(all_ids.contains(&first), "{all_ids:?}");
        assert!(all_ids.contains(&second), "{all_ids:?}");
    }

    /// Uses `shell_spec` (no free variables) so an allow rule can be learned.
    #[tokio::test]
    async fn remembering_an_allow_makes_the_next_identical_ask_auto_allow() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let label = "kaish-source";
        let rendered = "ls -la /srv/builds";

        let first = gate_once(&d, &c, shell_spec(label, rendered)).await;
        assert_eq!(first.verdict, crate::kj::gate::GateVerdict::Pending);
        let request_id = first.ask.expect("an escalated ask has a row").request_id;

        let result = d
            .dispatch(&[s("ledger"), s("allow"), s(&request_id), s("--remember"), s("always")], &answering_seat())
            .await;
        assert!(result.is_ok(), "allow --remember must succeed: {result:?}");
        assert!(
            result.message().contains("remembered"),
            "message must say what was remembered: {}",
            result.message()
        );

        // The next attempt at the same request redeems what just happened —
        // here, since `--remember` just taught a rule, it is the rule
        // matching rather than the specific ask being redeemed, but either
        // way the answered ask must come back allowed.
        let second = gate_once(&d, &c, shell_spec(label, rendered)).await;
        assert!(second.allowed(), "the answered ask itself must still be allowed");

        // A rule now exists. Fire another IDENTICAL, wholly unattended ask —
        // nobody calls `kj ledger allow` this time — and it must auto-allow.
        let third = gate_once(&d, &c, shell_spec(label, rendered)).await;

        assert!(
            third.allowed(),
            "a remembered allow rule must auto-allow the next identical ask: {third:?}"
        );
        assert_eq!(third.verdict, crate::kj::gate::GateVerdict::Allowed);
        assert!(
            third.reason.contains("gate policy: user rule allows"),
            "the reason must name the user-rule layer, not a human: {}",
            third.reason
        );
        let ask3 = third.ask.expect("an auto-decided ask still gets a durable row");
        assert_eq!(ask3.status, kaijutsu_types::AskStatus::Allowed);
    }

    /// A `session` rule belongs to the requester it was learned from, not
    /// to everyone who drives that context.
    #[tokio::test]
    async fn a_session_rule_does_not_cover_another_requester_in_the_same_context() {
        for family in [false, true] {
            let d = test_dispatcher().await;
            let c = registered_caller(&d);
            let spec = || crate::kj::shell_gate::build_shell_gate_spec("mkdir made").unwrap();

            let first = gate_once(&d, &c, spec()).await;
            let request_id = first.ask.expect("an escalated ask has a row").request_id;
            let mut answer = vec![s("ledger"), s("allow"), s(&request_id), s("--remember"), s("session")];
            if family {
                answer.push(s("--family"));
            }
            let result = d.dispatch(&answer, &answering_seat()).await;
            assert!(result.message().contains("remembered"), "{}", result.message());
            // The requester's own retry spends the answer, then meets the rule.
            assert!(gate_once(&d, &c, spec()).await.allowed());
            assert!(gate_once(&d, &c, spec()).await.allowed(), "family={family}");

            let mut other = c.clone();
            other.inv.principal_id = PrincipalId::new();
            let theirs = gate_once(&d, &other, spec()).await;
            assert_eq!(theirs.verdict, crate::kj::gate::GateVerdict::Pending, "family={family}: {}", theirs.reason);
        }
    }

    /// A banto-shaped house: ann's root context; banto's seat under it,
    /// performed by banto; two lanes under banto's seat; a context under
    /// ann's console; and kei's seat with a lane under it.
    struct CharacterHouse {
        banto: crate::kj::KjCaller,
        kei: crate::kj::KjCaller,
        lane_a: kaijutsu_types::ContextId,
        root: kaijutsu_types::ContextId,
    }

    fn character_house(d: &crate::kj::KjDispatcher) -> CharacterHouse {
        use crate::kj::test_helpers::{register_root_context, test_reviewer_principal};
        let ann = test_reviewer_principal();
        let root = register_root_context(d);
        let character = |name: &str| {
            let id = PrincipalId::new();
            d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("actor".into()),
                ..character_row(id, name)
            }).unwrap();
            id
        };
        let banto = character("banto");
        let kei = character("kei");
        // Each context's supervisor is its parent here (`register_context`).
        // A lane with no named performer is run by a stand-in worker: every
        // context that routes needs a context character.
        let worker = character("worker");
        let context = |label: &str, parent, played_by: Option<PrincipalId>| {
            let id = register_context(d, Some(label), Some(parent), ann);
            d.kernel_db().lock().update_performer(id, Some(played_by.unwrap_or(worker))).unwrap();
            id
        };
        let banto_seat = context("banto-seat", root, Some(banto));
        let lane_a = context("lane-a", banto_seat, None);
        context("lane-b", banto_seat, None);
        context("ann-lane", root, None);
        let kei_seat = context("kei-seat", root, Some(kei));
        context("kei-lane", kei_seat, None);
        let seat = |actor, context| {
            let base = test_caller();
            crate::kj::KjCaller {
                inv: crate::invocation::Invocation {
                    principal_id: ann,
                    actor_id: actor,
                    reviewer_id: None,
                    context_id: Some(context),
                    ..base.inv.clone()
                },
                privileged: false,
                ..base
            }
        };
        CharacterHouse { banto: seat(banto, banto_seat), kei: seat(kei, kei_seat), lane_a, root }
    }

    #[tokio::test]
    async fn a_character_rule_covers_the_lanes_whose_supervisor_its_character_holds_and_nothing_else() {
        use crate::kj::gate::GateVerdict::{Allowed, Pending};
        let d = test_dispatcher().await;
        let house = character_house(&d);
        let drive = |caller: &crate::kj::KjCaller, source: &str| {
            let caller = caller.clone();
            let spec = planned_shell_spec(source);
            let d = &d;
            async move { gate_once(d, &caller, spec).await }
        };

        let first = drive(&house.banto, "kj drive lane-a --prompt 'start the work'").await;
        assert_eq!(first.verdict, Pending, "{}", first.reason);
        let request_id = first.ask.expect("an escalated ask has a row").request_id;

        let learned = d
            .dispatch(
                &[s("ledger"), s("allow"), s(&request_id), s("--remember"), s("character"), s("--family")],
                &answering_seat(),
            )
            .await;
        assert!(learned.is_ok(), "{learned:?}");
        assert!(
            learned.message().contains("standing character family rule for kj drive")
                && learned.message().contains("only on contexts whose supervisor banto holds"),
            "{}",
            learned.message()
        );

        let lane_b = drive(&house.banto, "kj drive lane-b --prompt 'other work'").await;
        assert_eq!(lane_b.verdict, Allowed, "banto holds lane-b's senpai: {}", lane_b.reason);
        assert!(lane_b.reason.contains("user family rule allows kj drive"), "{}", lane_b.reason);

        let amy_lane = drive(&house.banto, "kj drive ann-lane --prompt 'not yours'").await;
        assert_eq!(amy_lane.verdict, Pending, "banto does not direct ann-lane: {}", amy_lane.reason);
        let own_seat = drive(&house.banto, "kj drive").await;
        assert_eq!(own_seat.verdict, Pending, "ann holds banto's own seat's senpai: {}", own_seat.reason);
        let expanded = drive(&house.banto, "kj drive $LANE --prompt 'which lane?'").await;
        assert_eq!(expanded.verdict, Pending, "an expanding target cannot be checked: {}", expanded.reason);

        let kei = drive(&house.kei, "kj drive kei-lane --prompt 'kei work'").await;
        assert_eq!(kei.verdict, Pending, "banto's rule is not kei's: {}", kei.reason);

        // `kj ledger rules` reads the caller's gate layers, so it needs a
        // caller whose context has a row.
        let mut reader = registered_caller(&d);
        reader.inv.actor_id = crate::kj::test_helpers::test_reviewer_principal();
        let rules = d.dispatch(&[s("ledger"), s("rules")], &reader).await;
        assert!(rules.message().contains("user family rule (character banto, rule "), "{}", rules.message());
        let rule_id = match &rules {
            KjResult::Ok { data: Some(data), .. } => data.as_array().unwrap()[0].as_str().unwrap().to_string(),
            other => panic!("{other:?}"),
        };
        let forgot = d.dispatch(&[s("ledger"), s("forget"), s(&rule_id)], &answering_seat()).await;
        assert!(forgot.is_ok(), "{forgot:?}");

        let after = drive(&house.banto, "kj drive lane-b --prompt 'other work'").await;
        assert_eq!(after.verdict, Pending, "a forgotten rule covers nothing: {}", after.reason);
    }

    /// A character family rule for `kj context create` covers a bare create
    /// (the new context answers to the caller's own), `--supervisor` naming a
    /// context the character holds, and any `--parent` (provenance only),
    /// and still asks for `--supervisor` naming a context it does not hold.
    #[tokio::test]
    async fn a_character_create_rule_covers_actor_of_what_it_holds() {
        use crate::kj::gate::GateVerdict::{Allowed, Pending};
        let d = test_dispatcher().await;
        let house = character_house(&d);
        let first = gate_once(&d, &house.banto, planned_shell_spec("kj context create coder --name c1")).await;
        assert_eq!(first.verdict, Pending, "{}", first.reason);
        let request_id = first.ask.expect("an escalated ask has a row").request_id;
        let learned = d
            .dispatch(
                &[s("ledger"), s("allow"), s(&request_id), s("--remember"), s("character"), s("--family")],
                &answering_seat(),
            )
            .await;
        assert!(learned.message().contains("character family rule for kj context create"), "{}", learned.message());
        assert!(d.kernel_db().lock().redeem_ask(&request_id).unwrap());

        for (source, expected) in [
            ("kj context create coder --name c2", Allowed),
            ("kj context create coder --name c3 --supervisor banto-seat", Allowed),
            ("kj context create coder --name c4 --parent ann-lane", Allowed),
            ("kj context create coder --name c5 --supervisor ann-lane", Pending),
            ("kj context create coder --name c6 --supervisor lane-b", Pending),
        ] {
            let outcome = gate_once(&d, &house.banto, planned_shell_spec(source)).await;
            assert_eq!(outcome.verdict, expected, "{source}: {}", outcome.reason);
            if expected == Allowed {
                assert!(outcome.reason.contains("(character rule "), "{source}: {}", outcome.reason);
            }
        }
    }

    #[tokio::test]
    async fn a_drift_along_the_supervisor_edge_needs_no_ask_both_ways() {
        use crate::kj::gate::GateVerdict::{Allowed, Pending};
        let d = test_dispatcher().await;
        let house = character_house(&d);
        let lane = crate::kj::KjCaller { inv: crate::invocation::Invocation { context_id: Some(house.lane_a), ..house.banto.inv.clone() }, ..house.banto.clone() };
        let root = crate::kj::KjCaller { inv: crate::invocation::Invocation { context_id: Some(house.root), actor_id: house.banto.inv.principal_id, ..house.banto.inv.clone() }, ..house.banto.clone() };
        let cases: &[(&crate::kj::KjCaller, &str, crate::kj::gate::GateVerdict)] = &[
            (&lane, "kj drift push banto-seat 'done with the first part'", Allowed),
            (&house.banto, "kj drift push lane-a 'next, the tests'", Allowed),
            (&house.banto, "kj drift push --stage lane-b 'batched'", Allowed),
            (&house.banto, "kj drift push .parent 'up to ann'", Allowed),
            (&lane, "kj drift push lane-b 'hello sibling'", Pending),
            (&house.banto, "kj drift push ann-lane 'not my kohai'", Pending),
            (&house.banto, "kj drift push kei-lane 'not my kohai'", Pending),
            (&house.kei, "kj drift push lane-a 'not my kohai'", Pending),
            (&house.banto, "kj drift push $LANE 'which one?'", Pending),
            (&house.banto, "kj drift push lane-a 'x' > /tmp/out", Pending),
            (&lane, "kj drift push .supervisor 'the first part is done'", Allowed),
            (&lane, "kj drift push .supervisor.supervisor 'two hops up'", Pending),
            (&house.banto, "kj drift push .supervisor 'up from the seat'", Allowed),
            (&root, "kj drift push .supervisor 'nobody above me'", Pending),
        ];
        for (caller, source, expected) in cases {
            let outcome = gate_once(&d, caller, planned_shell_spec(source)).await;
            assert_eq!(outcome.verdict, *expected, "{source}: {}", outcome.reason);
            if *expected == Allowed {
                assert!(outcome.reason.contains("supervisor edge"), "{source}: {}", outcome.reason);
            }
        }

        // The edge allows only what no key decides: an ask key stays firm.
        let config = Ok(crate::kj::gate_policy::GateConfig::parse("[global]\nask = [\"kj drift push\"]\n").unwrap());
        let asked = run_gate(
            d.kernel(),
            &lane,
            planned_shell_spec("kj drift push banto-seat 'still asks'"),
            d.kernel.ledger_flows(),
            &config,
        )
        .await;
        assert_eq!(asked.verdict, Pending, "{}", asked.reason);
    }

    #[tokio::test]
    async fn a_drift_to_a_fork_asks_only_up_from_a_fork_a_person_made_or_two_hops_away() {
        use crate::kj::gate::GateVerdict::{Allowed, Pending};
        let d = test_dispatcher().await;
        let house = character_house(&d);
        let seat = house.banto.inv.context_id.unwrap();
        let banto = house.banto.inv.actor_id;
        let ann = house.banto.inv.principal_id;
        let fork = |label: &str, parent: kaijutsu_types::ContextId, made_by: PrincipalId| {
            let id = crate::kj::test_helpers::register_context(&d, Some(label), Some(parent), made_by);
            d.kernel_db().lock().copy_context_character(parent, id).unwrap().expect("the parent has a context character");
            id
        };
        let own = fork("own-fork", seat, banto);
        let person = fork("person-fork", seat, ann);
        let grandchild = fork("own-grandchild", own, banto);
        // A fork of an actor is two hops from the seat.
        fork("lane-fork", house.lane_a, banto);
        let from = |context| crate::kj::KjCaller { inv: crate::invocation::Invocation { context_id: Some(context), ..house.banto.inv.clone() }, ..house.banto.clone() };
        let cases: &[(kaijutsu_types::ContextId, &str, crate::kj::gate::GateVerdict)] = &[
            (seat, "kj drift push own-fork 'take this branch'", Allowed),
            (seat, "kj drift push person-fork 'take this branch'", Allowed),
            (seat, "kj drift push own-grandchild 'deeper'", Pending),
            (own, "kj drift push banto-seat 'branch done'", Allowed),
            (own, "kj drift push own-grandchild 'down from a fork'", Allowed),
            (grandchild, "kj drift push own-fork 'deep branch done'", Allowed),
            (grandchild, "kj drift push banto-seat 'two hops up'", Pending),
            (person, "kj drift push banto-seat 'a person made me'", Pending),
            (own, "kj drift push person-fork 'sideways'", Pending),
            (seat, "kj drift push lane-fork 'a fork of a kohai'", Pending),
            (seat, "kj drift push lane-a 'the kohai'", Allowed),
            (own, "kj drift push .supervisor 'branch done'", Allowed),
            (person, "kj drift push .supervisor 'a person made me'", Pending),
            (grandchild, "kj drift push .supervisor.supervisor 'two hops up'", Pending),
        ];
        for (context, source, expected) in cases {
            let outcome = gate_once(&d, &from(*context), planned_shell_spec(source)).await;
            assert_eq!(outcome.verdict, *expected, "{source}: {}", outcome.reason);
            if *expected == Allowed {
                assert!(outcome.reason.contains("supervisor edge"), "{source}: {}", outcome.reason);
            }
        }

        let config = Ok(crate::kj::gate_policy::GateConfig::parse("[global]\nask = [\"kj drift push\"]\n").unwrap());
        let asked = run_gate(
            d.kernel(),
            &from(seat),
            planned_shell_spec("kj drift push own-fork 'still asks'"),
            d.kernel.ledger_flows(),
            &config,
        )
        .await;
        assert_eq!(asked.verdict, Pending, "{}", asked.reason);
    }

    /// An exact character rule checks the target too: the same statement
    /// asks again once its target is no longer banto's to direct. A program
    /// with a kj verb the condition does not read teaches no character
    /// allow, and the answer still stands.
    #[tokio::test]
    async fn an_exact_character_rule_rechecks_the_target_and_an_unread_verb_teaches_nothing() {
        use crate::kj::gate::GateVerdict::{Allowed, Pending};
        let d = test_dispatcher().await;
        let house = character_house(&d);
        // `kj drive` asks on the first call (no supervisor-edge bypass) and
        // supports exact character-rule target rechecking when `lane-a` moves.
        let source = "kj drive lane-a --prompt go";

        let first = gate_once(&d, &house.banto, planned_shell_spec(source)).await;
        assert_eq!(first.verdict, Pending, "{}", first.reason);
        let request_id = first.ask.expect("an escalated ask has a row").request_id;
        let learned = d
            .dispatch(&[s("ledger"), s("allow"), s(&request_id), s("--remember"), s("character")], &answering_seat())
            .await;
        assert!(learned.message().contains("standing character rule (1 statement)"), "{}", learned.message());
        // The approval worker runs the answered command once; the rule
        // covers what follows.
        assert!(d.kernel_db().lock().redeem_ask(&request_id).unwrap());
        let covered = gate_once(&d, &house.banto, planned_shell_spec(source)).await;
        assert_eq!(covered.verdict, Allowed, "{}", covered.reason);
        assert!(covered.reason.contains("user rule"), "{}", covered.reason);

        d.kernel_db().lock().set_context_supervisor(house.lane_a, Some(house.root)).unwrap();
        let moved = gate_once(&d, &house.banto, planned_shell_spec(source)).await;
        assert_eq!(moved.verdict, Pending, "lane-a is ann's now: {}", moved.reason);

        let unread = gate_once(&d, &house.banto, planned_shell_spec("kj context set lane-b --model m")).await;
        assert_eq!(unread.verdict, Pending, "{}", unread.reason);
        let unread_id = unread.ask.expect("an escalated ask has a row").request_id;
        let refused = d
            .dispatch(
                &[s("ledger"), s("allow"), s(&unread_id), s("--remember"), s("character"), s("--family")],
                &answering_seat(),
            )
            .await;
        assert!(refused.is_ok(), "the allow itself stands: {refused:?}");
        assert!(
            refused.message().contains("NOT remembered") && refused.message().contains("kj context set lane-b"),
            "{}",
            refused.message()
        );
    }

    fn planned_shell_spec(source: &str) -> GateSpec {
        crate::kj::shell_gate::build_shell_gate_spec(source).expect("test source plans")
    }

    #[tokio::test]
    async fn remembering_a_family_allows_the_next_ask_of_that_family_whatever_its_arguments() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        let first = gate_once(&d, &c, planned_shell_spec("kj handoff note 'first'")).await;
        assert_eq!(first.verdict, crate::kj::gate::GateVerdict::Pending);
        let request_id = first.ask.expect("an escalated ask has a row").request_id;

        let result = d
            .dispatch(
                &[s("ledger"), s("allow"), s(&request_id), s("--remember"), s("always"), s("--family")],
                &answering_seat(),
            )
            .await;
        assert!(result.is_ok(), "allow --remember --family must succeed: {result:?}");
        assert!(
            result.message().contains("family rule for kj handoff note"),
            "{}",
            result.message()
        );

        let second = gate_once(&d, &c, planned_shell_spec("kj handoff note 'a completely different note'")).await;
        assert_eq!(second.verdict, crate::kj::gate::GateVerdict::Allowed, "{}", second.reason);
        assert!(
            second.reason.contains("user family rule allows kj handoff note"),
            "{}",
            second.reason
        );

        // Guarantee 3 does not apply either: a free variable in the value slot.
        let free = gate_once(&d, &c, planned_shell_spec("kj handoff note ${NOTE}")).await;
        assert_eq!(free.verdict, crate::kj::gate::GateVerdict::Allowed, "{}", free.reason);

        // The structural veto: a redirect is not `handoff note`.
        let redirected = gate_once(&d, &c, planned_shell_spec("kj handoff note 'x' > ~/.bashrc")).await;
        assert_eq!(redirected.verdict, crate::kj::gate::GateVerdict::Pending, "{}", redirected.reason);

        // Listed with its layer, and forgettable like any rule.
        let rules = d.dispatch(&[s("ledger"), s("rules")], &c).await;
        assert!(rules.is_ok(), "{rules:?}");
        assert!(
            rules.message().contains("user family rule") && rules.message().contains("kj handoff note"),
            "{}",
            rules.message()
        );
        let rule_id = match &rules {
            KjResult::Ok { data: Some(v), .. } => {
                let ids = v.as_array().unwrap();
                assert_eq!(ids.len(), 1, "{ids:?}");
                ids[0].as_str().unwrap().to_string()
            }
            other => panic!("rules must carry the rule ids: {other:?}"),
        };
        let forgotten = d.dispatch(&[s("ledger"), s("forget"), s(&rule_id)], &answering_seat()).await;
        assert!(forgotten.is_ok(), "{forgotten:?}");
        let after = gate_once(&d, &c, planned_shell_spec("kj handoff note 'third'")).await;
        assert_eq!(after.verdict, crate::kj::gate::GateVerdict::Pending, "a forgotten family must not keep allowing");
    }

    /// A family DENY outranks a config allow on the same key and fires
    /// regardless of structure.
    #[tokio::test]
    async fn a_remembered_family_deny_refuses_the_next_ask_of_that_family() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let first = gate_once(&d, &c, planned_shell_spec("git push origin main")).await;
        let request_id = first.ask.expect("row").request_id;
        let result = d
            .dispatch(
                &[s("ledger"), s("deny"), s(&request_id), s("--remember"), s("always"), s("--family")],
                &answering_seat(),
            )
            .await;
        assert!(result.is_ok(), "{result:?}");

        let config = Ok(crate::kj::gate_policy::GateConfig::parse("[global]\nallow = [\"git push\"]\n").unwrap());
        let next = run_gate(
            d.kernel(),
            &c,
            planned_shell_spec("git push other branch > /tmp/log"),
            d.kernel.ledger_flows(),
            &config,
        )
        .await;
        assert_eq!(next.verdict, crate::kj::gate::GateVerdict::Denied, "{}", next.reason);
        assert!(next.reason.contains("user family rule denies git push"), "{}", next.reason);
    }

    #[tokio::test]
    async fn the_uncovered_tier_auto_allows_through_the_gate_and_a_remembered_deny_still_wins() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let sandbox = Ok(crate::kj::gate_policy::GateConfig::parse(
            "[global]\nuncovered = \"allow\"\n",
        )
        .unwrap());

        // A shape no allow list can cover: a redirect and a substituted
        // argument, exactly what a coder emits all day.
        let allowed = run_gate(
            d.kernel(),
            &c,
            planned_shell_spec("python3 $(ls build.py) --jobs 4 > /tmp/log 2>&1"),
            d.kernel.ledger_flows(),
            &sandbox,
        )
        .await;
        assert_eq!(allowed.verdict, crate::kj::gate::GateVerdict::Allowed, "{}", allowed.reason);
        assert!(
            allowed.reason.contains("global config uncovered tier allows"),
            "the durable row names the tier, not an allow list: {}",
            allowed.reason
        );

        // A human's remembered deny sits above the tier.
        let asked = gate_once(&d, &c, planned_shell_spec("git push origin main")).await;
        let request_id = asked.ask.expect("an escalated ask has a row").request_id;
        let answered = d
            .dispatch(
                &[s("ledger"), s("deny"), s(&request_id), s("--remember"), s("always"), s("--family")],
                &answering_seat(),
            )
            .await;
        assert!(answered.is_ok(), "{answered:?}");
        let denied = run_gate(
            d.kernel(),
            &c,
            planned_shell_spec("git push other branch > /tmp/log"),
            d.kernel.ledger_flows(),
            &sandbox,
        )
        .await;
        assert_eq!(denied.verdict, crate::kj::gate::GateVerdict::Denied, "{}", denied.reason);
        assert!(denied.reason.contains("user family rule denies git push"), "{}", denied.reason);
    }

    #[tokio::test]
    async fn a_remembered_exact_statement_deny_outranks_the_uncovered_tier() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let program = "python3 /srv/deploy.py --production";

        let first = gate_once(&d, &c, planned_shell_spec(program)).await;
        let request_id = first.ask.expect("an escalated ask has a row").request_id;
        let answered = d
            .dispatch(
                &[s("ledger"), s("deny"), s(&request_id), s("--remember"), s("always")],
                &answering_seat(),
            )
            .await;
        assert!(answered.is_ok(), "{answered:?}");

        let sandbox = Ok(crate::kj::gate_policy::GateConfig::parse(
            "[global]\nuncovered = \"allow\"\n",
        )
        .unwrap());
        let next = run_gate(
            d.kernel(),
            &c,
            planned_shell_spec(program),
            d.kernel.ledger_flows(),
            &sandbox,
        )
        .await;
        assert_eq!(next.verdict, crate::kj::gate::GateVerdict::Denied, "{}", next.reason);
        assert!(
            next.reason.contains("user rule denies the exact statement"),
            "{}",
            next.reason
        );
    }

    #[tokio::test]
    async fn ledger_rules_says_when_the_uncovered_tier_is_on() {
        use crate::vfs::VfsOps;
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let path = kaijutsu_types::paths::config_path(
            crate::kj::gate_policy::GATE_CONFIG_FILE,
        );

        let before = d.dispatch(&[s("ledger"), s("rules")], &c).await;
        assert!(before.is_ok(), "{before:?}");
        assert!(
            !before.message().contains("uncovered"),
            "the shipped default says nothing about it: {}",
            before.message()
        );

        d.kernel()
            .vfs()
            .write_all(
                std::path::Path::new(&path),
                b"[global]\nuncovered = \"allow\"\n",
            )
            .await
            .expect("write gate.toml");
        let after = d.dispatch(&[s("ledger"), s("rules")], &c).await;
        assert!(after.is_ok(), "{after:?}");
        assert!(
            after.message().contains("uncovered")
                && after.message().contains("no ask reaches a human"),
            "{}",
            after.message()
        );
    }

    /// A family is refused on structure, naming the condition, while the
    /// decision on the ask itself stands.
    #[tokio::test]
    async fn a_family_is_refused_when_the_ask_s_program_has_a_redirect_and_the_decision_stands() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let first = gate_once(&d, &c, planned_shell_spec("kj handoff note 'x' > /tmp/out")).await;
        let request_id = first.ask.expect("row").request_id;
        let result = d
            .dispatch(
                &[s("ledger"), s("allow"), s(&request_id), s("--remember"), s("always"), s("--family")],
                &answering_seat(),
            )
            .await;
        assert!(result.is_ok(), "the decision itself succeeds: {result:?}");
        assert!(
            result.message().contains("NOT remembered") && result.message().contains("has a redirect"),
            "{}",
            result.message()
        );
        let shown = d.dispatch(&[s("ledger"), s("show"), s("--verbose"), s(&request_id)], &c).await;
        assert!(
            shown.message().contains("redeemed:   no — the approval worker has not run it yet"),
            "an undelivered stored command is the worker's to run, not a retry's to collect: {}",
            shown.message()
        );
        let retry = gate_once(&d, &c, planned_shell_spec("kj handoff note 'x' > /tmp/out")).await;
        assert!(retry.reason.contains("approval worker"), "the approved command is the worker's: {}", retry.reason);
        assert!(d.kernel_db.lock().redeem_ask(&request_id).unwrap(), "the worker spends the answer once");
        let again = gate_once(&d, &c, planned_shell_spec("kj handoff note 'x' > /tmp/out")).await;
        assert_eq!(again.verdict, crate::kj::gate::GateVerdict::Pending, "no rule was learned");
    }

    #[tokio::test]
    async fn family_needs_remember() {
        let d = test_dispatcher().await;
        let result = d.dispatch(&[s("ledger"), s("allow"), s("01a0-x"), s("--family")], &test_caller()).await;
        assert!(!result.is_ok());
        assert!(result.message().contains("--remember"), "{}", result.message());
    }

    /// The composed view names the gate.toml tiers in force for the caller
    /// beneath the learned rules.
    #[tokio::test]
    async fn ledger_rules_lists_the_config_tiers_for_the_calling_context() {
        // The rc-shaped dispatcher mounts /config/kernel with the seeded
        // gate.toml; the plain one has no config tree at all.
        let d = crate::kj::test_helpers::test_dispatcher_rc().await;
        use crate::vfs::VfsOps;
        d.kernel()
            .vfs()
            .write_all(std::path::Path::new("/config/kernel/gate.toml"), b"[global]\nallow = [\"kj handoff note\"]\n")
            .await
            .unwrap();
        let result = d.dispatch(&[s("ledger"), s("rules")], &registered_caller(&d)).await;
        assert!(result.is_ok(), "{result:?}");
        let text = result.message();
        assert!(text.contains("no active rules"), "{text}");
        assert!(text.contains("kj handoff note") && text.contains("global config"), "{text}");
    }

    /// A scheduled rc shell is judged as its context's performer, and an
    /// archived context's shell as the system principal.
    ///
    /// Falsified by dropping the archived check in `filter_subject`.
    #[tokio::test]
    async fn filter_subject_follows_a_live_performer_and_not_an_archived_one() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let ctx = c.inv.context_id.unwrap();
        crate::kj::test_helpers::perform_with_rc_dir(&d, ctx, "actor");
        let performer = d.kernel_db.lock().get_context(ctx).unwrap().unwrap().performer.unwrap();
        let shell = KjCaller { inv: crate::invocation::Invocation { actor_id: kaijutsu_types::PrincipalId::system(), principal_id: kaijutsu_types::PrincipalId::system(), ..c.inv.clone() }, ..c.clone() };
        assert_eq!(filter_subject(&d.kernel_db.lock(), &shell), performer);
        d.kernel_db.lock().archive_context(ctx).unwrap();
        assert_eq!(filter_subject(&d.kernel_db.lock(), &shell), kaijutsu_types::PrincipalId::system());
    }

    /// `kj ledger rules` names the caller's performer, its rc directory and
    /// root flag, and the sections it reads in order, each section's entries
    /// labeled with it, the latest first. A section that names no rc
    /// directory or character is listed as applying to nobody; a context
    /// with no performer reads `[global]` alone.
    ///
    /// Falsified by listing entries by context, by dropping a layer
    /// from the listing, or by dropping the nobody line.
    #[tokio::test]
    async fn ledger_rules_shows_the_performer_s_layers_and_the_sections_that_apply_to_nobody() {
        use crate::vfs::VfsOps;
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let ctx = c.inv.context_id.unwrap();
        crate::kj::test_helpers::perform_with_rc_dir(&d, ctx, "actor");
        let performer = d.kernel_db.lock().get_context(ctx).unwrap().unwrap().performer.unwrap();
        let name = d.kernel_db.lock().get_character(performer).unwrap().unwrap().name;
        let path = kaijutsu_types::paths::config_path(crate::kj::gate_policy::GATE_CONFIG_FILE);
        let text = format!(
            "[global]\nask = [\"git push\"]\n[rc.actor]\nallow = [\"rg\"]\n[character.{name}]\ndeny = [\"dd\"]\n\
             [root]\nallow = [\"kj price set\"]\n[rc.codr]\nallow = [\"wc\"]\n[character.nobody-here]\nallow = [\"wc\"]\n"
        );
        d.kernel().vfs().write_all(std::path::Path::new(&path), text.as_bytes()).await.expect("write gate.toml");

        let rules = d.dispatch(&[s("ledger"), s("rules")], &c).await;
        assert!(rules.is_ok(), "{rules:?}");
        let out = rules.message();
        assert!(
            out.contains(&format!(
                "gate.toml layers for {name} (rc directory actor), earliest first: [global], [rc.actor], [character.{name}]\n"
            )),
            "{out}"
        );
        let row = |key: &str| out.lines().position(|l| l.trim_start().starts_with(key)).unwrap_or_else(|| panic!("{key}: {out}"));
        assert!(out.lines().nth(row("dd")).unwrap().ends_with(&format!("character config ({name})")), "{out}");
        assert!(out.lines().nth(row("rg")).unwrap().ends_with("rc config (actor)"), "{out}");
        assert!(out.lines().nth(row("git push")).unwrap().ends_with("global config"), "{out}");
        assert!(row("dd") < row("rg") && row("rg") < row("git push"), "the latest section first: {out}");
        assert!(!out.contains("kj price set"), "[root] is for a root performer: {out}");
        assert!(
            out.contains("gate.toml sections that apply to nobody, naming no rc directory or character: [rc.codr], [character.nobody-here]"),
            "{out}"
        );

        // The root console, which a root character performs, reads [root].
        let console = crate::kj::test_helpers::register_root_context(&d);
        let rules = d.dispatch(&[s("ledger"), s("rules")], &crate::kj::test_helpers::performer_caller(&d, console)).await;
        let out = rules.message();
        assert!(out.contains("gate.toml layers for ann (rc directory person, a root character), earliest first: [global], [rc.person] (not in the file), [root], [character.ann] (not in the file)"), "{out}");
        assert!(out.lines().any(|l| l.trim_start().starts_with("kj price set") && l.ends_with("root config")), "{out}");

        // A context with no performer reads [global] alone.
        let bare = crate::kj::test_helpers::register_context(&d, Some("bare"), None, kaijutsu_types::PrincipalId::new());
        let rules = d.dispatch(&[s("ledger"), s("rules")], &crate::kj::KjCaller { privileged: true, ..crate::kj::test_helpers::caller_with_context(bare) }).await;
        let out = rules.message();
        assert!(out.contains("this context has no performer, so it reads [global] alone"), "{out}");
        assert!(out.lines().any(|l| l.trim_start().starts_with("git push")) && !out.contains("rc config"), "{out}");
    }

    #[tokio::test]
    async fn forgetting_a_family_makes_the_identical_ask_escalate_again() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let source = "kj handoff note 'the same note'";
        let first = gate_once(&d, &c, planned_shell_spec(source)).await;
        let request_id = first.ask.expect("row").request_id;
        let result = d
            .dispatch(
                &[s("ledger"), s("allow"), s(&request_id), s("--remember"), s("always"), s("--family")],
                &answering_seat(),
            )
            .await;
        assert!(result.is_ok(), "{result:?}");
        let unspent = |d: &crate::kj::KjDispatcher| {
            approval_ledger::ask::redeemed_at(d.kernel_db.lock().conn_for_ledger(), &request_id).unwrap().is_none()
        };
        assert!(unspent(&d), "learning leaves the answer for the approval worker");
        let covered = gate_once(&d, &c, planned_shell_spec(source)).await;
        assert!(covered.allowed(), "{}", covered.reason);
        assert!(unspent(&d), "a covered call must not spend the worker's answer");
        let rules = d.dispatch(&[s("ledger"), s("rules")], &c).await;
        let rule_id = match &rules {
            KjResult::Ok { data: Some(v), .. } => v.as_array().unwrap()[0].as_str().unwrap().to_string(),
            other => panic!("{other:?}"),
        };
        assert!(d.dispatch(&[s("ledger"), s("forget"), s(&rule_id)], &answering_seat()).await.is_ok());
        let held = gate_once(&d, &c, planned_shell_spec(source)).await;
        assert!(!held.allowed(), "the stored answer is the worker's, not this call's: {}", held.reason);
        assert!(held.reason.contains("approval worker"), "{}", held.reason);
        assert!(d.kernel_db.lock().redeem_ask(&request_id).unwrap(), "the worker spends the answer once");
        let again = gate_once(&d, &c, planned_shell_spec(source)).await;
        assert_eq!(
            again.verdict,
            crate::kj::gate::GateVerdict::Pending,
            "no rule and no answer are left: {}",
            again.reason
        );
    }

    /// Ruling 1: a human's family allow outranks a config deny on its key.
    #[tokio::test]
    async fn a_remembered_family_allow_outranks_a_config_deny() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let first = gate_once(&d, &c, planned_shell_spec("rg -n todo src")).await;
        let request_id = first.ask.expect("row").request_id;
        let result = d
            .dispatch(
                &[s("ledger"), s("allow"), s(&request_id), s("--remember"), s("always"), s("--family")],
                &answering_seat(),
            )
            .await;
        assert!(result.is_ok(), "{result:?}");
        let config = Ok(crate::kj::gate_policy::GateConfig::parse("[global]\ndeny = [\"rg\"]\n").unwrap());
        let next = run_gate(
            d.kernel(),
            &c,
            planned_shell_spec("rg -n fixme src"),
            d.kernel.ledger_flows(),
            &config,
        )
        .await;
        assert_eq!(next.verdict, crate::kj::gate::GateVerdict::Allowed, "{}", next.reason);
        assert!(next.reason.contains("user family rule allows rg"), "{}", next.reason);
    }

    /// A session-scoped family applies to the context that raised the ask
    /// and to no other.
    #[tokio::test]
    async fn a_session_scoped_family_covers_its_own_context_only() {
        let d = test_dispatcher().await;
        let mut mine = test_caller();
        let mine_context = crate::kj::test_helpers::register_rooted_context(&d, Some("session-family-mine"), mine.inv.principal_id);
        mine.inv.context_id = Some(mine_context);
        let mut theirs = test_caller();
        let theirs_context = crate::kj::test_helpers::register_rooted_context(&d, Some("session-family-theirs"), theirs.inv.principal_id);
        theirs.inv.context_id = Some(theirs_context);
        let first = gate_once(&d, &mine, planned_shell_spec("kj handoff note 'mine'")).await;
        let request_id = first.ask.expect("row").request_id;
        let result = d
            .dispatch(
                &[s("ledger"), s("allow"), s(&request_id), s("--remember"), s("session"), s("--family")],
                &answering_seat(),
            )
            .await;
        assert!(result.is_ok(), "{result:?}");
        let same = gate_once(&d, &mine, planned_shell_spec("kj handoff note 'mine again'")).await;
        assert_eq!(same.verdict, crate::kj::gate::GateVerdict::Allowed, "{}", same.reason);
        let other = gate_once(&d, &theirs, planned_shell_spec("kj handoff note 'theirs'")).await;
        assert_eq!(other.verdict, crate::kj::gate::GateVerdict::Pending, "{}", other.reason);
    }

    /// A kj-verb ask carries no shell program, so `--family` is refused
    /// with the digest fallback named, and the decision still stands.
    #[tokio::test]
    async fn a_kj_verb_ask_cannot_teach_a_family() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let first = gate_once(&d, &c, spec()).await;
        let request_id = first.ask.expect("row").request_id;
        let result = d
            .dispatch(
                &[s("ledger"), s("allow"), s(&request_id), s("--remember"), s("always"), s("--family")],
                &answering_seat(),
            )
            .await;
        assert!(result.is_ok(), "the decision itself succeeds: {result:?}");
        assert!(
            result.message().contains("NOT remembered")
                && result.message().contains("no shell program"),
            "{}",
            result.message()
        );
    }

    /// A `kj cc send`-shaped ask has a free `MESSAGE` variable, so
    /// `--remember` must refuse to create a rule for it — while the
    /// decision on THIS ask still goes through exactly as if `--remember`
    /// had never been passed.
    #[tokio::test]
    async fn remembering_an_allow_is_refused_when_a_statement_has_a_free_variable() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        let first = gate_once(&d, &c, spec()).await;
        assert_eq!(first.verdict, crate::kj::gate::GateVerdict::Pending);
        let request_id = first.ask.expect("an escalated ask has a row").request_id;

        let result = d
            .dispatch(&[s("ledger"), s("allow"), s(&request_id), s("--remember"), s("always")], &answering_seat())
            .await;
        assert!(
            result.is_ok(),
            "the ask's own allow/deny must still succeed even when remembering is refused: {result:?}"
        );
        assert!(
            result.message().contains("NOT remembered"),
            "must say plainly that nothing was remembered: {}",
            result.message()
        );
        assert!(
            result.message().contains("MESSAGE"),
            "must name the offending free variable: {}",
            result.message()
        );
        assert!(
            result.message().contains("still stands"),
            "must make clear the decision on THIS ask was not undone: {}",
            result.message()
        );

        // No rule was learned (refused above), so this redeems the answer
        // on THIS ask, not a rule shortcut — the same request id comes back.
        let second = gate_once(&d, &c, spec()).await;
        assert!(second.allowed(), "the ask itself was allowed, independent of the refused rule");
        assert_eq!(second.ask.expect("a redeemed ask has a row").request_id, request_id);

        let db = d.kernel_db.lock();
        let count: i64 = db
            .conn_for_ledger()
            .query_row("SELECT COUNT(*) FROM approval_rules", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0, "no rule may exist after a refused remember");
    }

    /// `--remember session` round-trips through `kj ledger rules` — the
    /// scope typed on the CLI is exactly the scope the rule reports, and the
    /// structured `.data` is the array-of-ids `KjResult::ok_with_data`'s
    /// doc comment promises for list commands.
    #[tokio::test]
    async fn remember_session_scope_round_trips_through_kj_ledger_rules() {
        let d = test_dispatcher().await;
        let mut c = test_caller();
        let context = crate::kj::test_helpers::register_rooted_context(&d, Some("session-rule"), c.inv.principal_id);
        c.inv.context_id = Some(context);
        let label = "kaish-source";
        let rendered = "echo session-scoped";

        let first = gate_once(&d, &c, shell_spec(label, rendered)).await;
        assert_eq!(first.verdict, crate::kj::gate::GateVerdict::Pending);
        let request_id = first.ask.expect("an escalated ask has a row").request_id;
        let result = d
            .dispatch(&[s("ledger"), s("allow"), s(&request_id), s("--remember"), s("session")], &answering_seat())
            .await;
        assert!(result.is_ok(), "{result:?}");
        assert!(result.message().contains("session"), "{}", result.message());

        let second = gate_once(&d, &c, shell_spec(label, rendered)).await;
        assert!(second.allowed());

        let rules = d.dispatch(&[s("ledger"), s("rules")], &c).await;
        assert!(rules.is_ok(), "{rules:?}");
        assert!(rules.message().contains("session"), "{}", rules.message());
        let data = match &rules {
            KjResult::Ok { data: Some(d), .. } => d.clone(),
            other => panic!("kj ledger rules must emit structured data: {other:?}"),
        };
        let ids = data.as_array().expect(".data must be a JSON array of rule ids");
        assert_eq!(ids.len(), 1, "{data}");
        assert!(ids[0].is_string(), "{data}");
    }

    /// Session rules attach to a performer, not merely a requester and a
    /// context. A decision about coder A must not teach a rule that coder B
    /// inherits after taking over the same context.
    #[tokio::test]
    async fn a_changed_performer_cannot_remember_an_old_ask_for_the_session() {
        let d = test_dispatcher().await;
        let mut coder_a = test_caller();
        let requester = coder_a.inv.principal_id;
        let reviewer = crate::kj::test_helpers::test_reviewer_principal();
        let context = register_context(&d, Some("session-rule-performer"), None, requester);
        let actor_a = PrincipalId::new();
        let actor_b = PrincipalId::new();
        coder_a.inv.actor_id = actor_a;
        coder_a.inv.reviewer_id = Some(reviewer);
        coder_a.inv.context_id = Some(context);
        // The context's character is `actor_b`; the ask is `actor_a`'s.
        d.kernel_db
            .lock()
            .assign_test_review(context, Some(actor_b), Some(reviewer))
            .unwrap();

        let first = gate_once(&d, &coder_a, shell_spec("performer-swap", "echo reviewed")).await;
        let request_id = first.ask.expect("the first ask").request_id;

        let reviewer_call = answering_seat();
        let refused = d
            .dispatch(
                &[s("ledger"), s("allow"), s(&request_id), s("--remember"), s("session")],
                &reviewer_call,
            )
            .await;
        assert!(!refused.is_ok(), "a changed performer cannot inherit a session rule");
        assert!(refused.message().contains("performer changed"), "{}", refused.message());
        {
            let db = d.kernel_db.lock();
            let row = approval_ledger::ask::get_approval(db.conn_for_ledger(), &request_id)
                .unwrap()
                .expect("the old ask remains pending");
            assert_eq!(row.status, ApprovalStatus::Pending);
            assert!(row.claimed_by.is_none());
        }

        let plain = d
            .dispatch(&[s("ledger"), s("allow"), s(&request_id)], &reviewer_call)
            .await;
        assert!(plain.is_ok(), "the historical decision itself remains auditable: {plain:?}");
        let replay = gate_once(&d, &coder_a, shell_spec("performer-swap", "echo reviewed")).await;
        assert!(replay.allowed(), "the old ask itself remains redeemable");
        assert_eq!(replay.ask.expect("the old answer").request_id, request_id);

        let replacement = gate_once(&d, &coder_a, shell_spec("performer-swap", "echo reviewed")).await;
        let replacement_id = replacement.ask.expect("a replacement ask").request_id;
        let family_refused = d
            .dispatch(
                &[
                    s("ledger"), s("allow"), s(&replacement_id), s("--remember"), s("session"),
                    s("--family"),
                ],
                &reviewer_call,
            )
            .await;
        assert!(!family_refused.is_ok(), "family session learning has the same performer guard");
        assert!(family_refused.message().contains("performer changed"), "{}", family_refused.message());

        let db = d.kernel_db.lock();
        let rules: i64 = db
            .conn_for_ledger()
            .query_row("SELECT COUNT(*) FROM approval_rules", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rules, 0, "neither old ask may mint a session rule for actor B");
    }

    /// A remember with no way to un-remember is a trap: `kj ledger forget`
    /// must make the NEXT identical ask escalate again, exactly as if the
    /// rule had never been learned.
    #[tokio::test]
    async fn forgetting_a_rule_makes_the_next_identical_ask_escalate_again() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let label = "kaish-source";
        let rendered = "echo forget-me";

        let first = gate_once(&d, &c, shell_spec(label, rendered)).await;
        assert_eq!(first.verdict, crate::kj::gate::GateVerdict::Pending);
        let request_id = first.ask.expect("an escalated ask has a row").request_id;
        d.dispatch(&[s("ledger"), s("allow"), s(&request_id), s("--remember"), s("always")], &answering_seat())
            .await;
        let spent = |d: &crate::kj::KjDispatcher| {
            approval_ledger::ask::redeemed_at(d.kernel_db.lock().conn_for_ledger(), &request_id).unwrap().is_some()
        };
        assert!(!spent(&d), "learning leaves the answer for its caller's retry");
        // This ask has no stored command, so its caller's retry is its one
        // use. The rule covers the retry, and the retry spends the answer.
        let second = gate_once(&d, &c, shell_spec(label, rendered)).await;
        assert!(second.allowed());
        assert!(spent(&d), "the covered retry must spend the answer it made unnecessary");

        let rules = d.dispatch(&[s("ledger"), s("rules")], &c).await;
        let data = match &rules {
            KjResult::Ok { data: Some(d), .. } => d.clone(),
            other => panic!("{other:?}"),
        };
        let rule_id = data[0].as_str().expect("a rule id string").to_string();

        let forgotten = d.dispatch(&[s("ledger"), s("forget"), s(&rule_id)], &answering_seat()).await;
        assert!(forgotten.is_ok(), "{forgotten:?}");

        let rules_after = d.dispatch(&[s("ledger"), s("rules")], &c).await;
        assert!(
            rules_after.message().contains("no active rules"),
            "{}",
            rules_after.message()
        );

        // The next identical ask must escalate again — no rule left to
        // auto-allow it, and no prior answer left to redeem, so it lands
        // back on a human exactly like a first-time ask: `Pending`, not a
        // fault and not an allow.
        let outcome = gate_once(&d, &c, shell_spec(label, rendered)).await;
        assert!(!outcome.allowed(), "a forgotten rule must not keep auto-allowing: {outcome:?}");
        assert_eq!(
            outcome.verdict,
            crate::kj::gate::GateVerdict::Pending,
            "a forgotten rule sends the next ask back to a human waiting, not a ledger fault"
        );
    }

    /// A forget that lands before the caller retries leaves the one approved
    /// use in place: the retry redeems the answer, once, and the call after
    /// it asks a human again.
    #[tokio::test]
    async fn a_forget_before_the_retry_still_honors_the_answer_once() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let label = "kaish-source";
        let rendered = "echo forget-first";

        let first = gate_once(&d, &c, shell_spec(label, rendered)).await;
        let request_id = first.ask.expect("an escalated ask has a row").request_id;
        let allowed = d
            .dispatch(&[s("ledger"), s("allow"), s(&request_id), s("--remember"), s("always")], &answering_seat())
            .await;
        assert!(allowed.is_ok(), "{allowed:?}");
        let rule_id = match d.dispatch(&[s("ledger"), s("rules")], &c).await {
            KjResult::Ok { data: Some(v), .. } => v[0].as_str().expect("a rule id string").to_string(),
            other => panic!("{other:?}"),
        };
        assert!(d.dispatch(&[s("ledger"), s("forget"), s(&rule_id)], &answering_seat()).await.is_ok());

        let retry = gate_once(&d, &c, shell_spec(label, rendered)).await;
        assert!(retry.allowed(), "the human's answer still authorizes its one use: {}", retry.reason);
        assert_eq!(retry.ask.expect("the answered ask").request_id, request_id);
        let after = gate_once(&d, &c, shell_spec(label, rendered)).await;
        assert_eq!(after.verdict, crate::kj::gate::GateVerdict::Pending, "{}", after.reason);
    }

    /// Only the principal that made a rule may forget it. The performer whose
    /// ask taught the rule cannot remove a reviewer's deny and retry: `kj
    /// ledger` passes the gate's builtin tier, so this check is the control.
    /// Covers an exact rule and a family rule.
    #[tokio::test]
    async fn only_the_rules_creator_can_forget_it() {
        let d = test_dispatcher().await;
        let performer = registered_caller(&d);
        let exact = gate_once(&d, &performer, shell_spec("kaish-source", "rm -rf build")).await;
        let exact_id = exact.ask.expect("an escalated ask has a row").request_id;
        let family = gate_once(&d, &performer, planned_shell_spec("git push origin main")).await;
        let family_id = family.ask.expect("an escalated ask has a row").request_id;
        for args in [
            vec![s("ledger"), s("deny"), exact_id, s("--remember"), s("always")],
            vec![s("ledger"), s("deny"), family_id, s("--remember"), s("always"), s("--family")],
        ] {
            let taught = d.dispatch(&args, &answering_seat()).await;
            assert!(taught.is_ok(), "{taught:?}");
        }
        let rule_ids: Vec<String> = match d.dispatch(&[s("ledger"), s("rules")], &performer).await {
            KjResult::Ok { data: Some(v), .. } => {
                v.as_array().unwrap().iter().map(|id| id.as_str().unwrap().to_string()).collect()
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(rule_ids.len(), 2, "{rule_ids:?}");

        for rule_id in &rule_ids {
            let refused = d.dispatch(&[s("ledger"), s("forget"), s(rule_id)], &performer).await;
            assert!(!refused.is_ok(), "the performer must not forget the reviewer's rule: {refused:?}");
            assert!(refused.message().contains("only by its creator"), "{}", refused.message());
        }
        let still = gate_once(&d, &performer, planned_shell_spec("git push origin main")).await;
        assert_eq!(still.verdict, crate::kj::gate::GateVerdict::Denied, "{}", still.reason);

        for rule_id in &rule_ids {
            let forgotten = d.dispatch(&[s("ledger"), s("forget"), s(rule_id)], &answering_seat()).await;
            assert!(forgotten.is_ok(), "{forgotten:?}");
        }
    }

    #[tokio::test]
    async fn forgetting_an_unknown_rule_id_errors_loudly() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let result = d.dispatch(&[s("ledger"), s("forget"), s("no-such-rule")], &c).await;
        assert!(!result.is_ok());
        assert!(result.message().contains("no such rule"));
    }

    #[tokio::test]
    async fn ledger_rules_on_a_fresh_ledger_is_empty() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let result = d.dispatch(&[s("ledger"), s("rules")], &c).await;
        assert!(result.is_ok());
        assert!(result.message().contains("no active rules"));
        let data = match &result {
            KjResult::Ok { data: Some(d), .. } => d.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(data.as_array().unwrap().len(), 0);
    }

    /// `--remember <bad-value>` must fail at clap parse time with a message
    /// naming the valid choices, not deep inside `ledger_decide`.
    #[tokio::test]
    async fn an_invalid_remember_scope_fails_at_parse_time() {
        let d = test_dispatcher().await;
        let result = d
            .dispatch(&[s("ledger"), s("allow"), s("deadbeef"), s("--remember"), s("forever")], &answering_seat())
            .await;
        assert!(!result.is_ok());
        assert!(
            result.message().contains("session") && result.message().contains("always"),
            "clap's error should name the valid choices: {}",
            result.message()
        );
    }

    // ── `kj ledger runs` ────────────────────────────────────────────────

    /// A privileged caller joined to a fresh parentless "console" context,
    /// registered directly in the db (`register_context`) the way boot's
    /// `ensure_root_contexts` does — not something `kj context create`
    /// itself can mint, since a create needs a parent. Boot is not the only
    /// path that mints a parentless context: `kj context scratch`, handoff
    /// logs, the score context, the drift queue, and lost+found do too.
    /// `kj context create` from here lands as this context's child. Mirrors
    /// `rc::tests::console_caller`.
    fn console_caller(d: &KjDispatcher) -> KjCaller {
        let principal_id = kaijutsu_types::PrincipalId::new();
        // A person at a console is a live character, which `kj context create` needs.
        d.kernel_db().lock().insert_character(&crate::kernel_db::CharacterRow {
            rc_dir: Some("kohai".into()),
            ..character_row(principal_id, format!("console-{}", principal_id.short()))
        }).unwrap();
        let console = register_context(d, None, None, principal_id);
        d.kernel_db().lock().update_performer(console, Some(principal_id)).unwrap();
        KjCaller {
            privileged: true,
            ..KjCaller::new(crate::invocation::Invocation::new(principal_id, Some(console), kaijutsu_types::SessionId::new()))
        }
    }

    #[tokio::test]
    async fn ledger_runs_on_a_fresh_ledger_is_empty() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let result = d.dispatch(&[s("ledger"), s("runs")], &c).await;
        assert!(result.is_ok(), "{result:?}");
        assert!(result.message().contains("no rc runs recorded"), "{}", result.message());
        let data = match &result {
            KjResult::Ok { data: Some(d), .. } => d.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(data.as_array().unwrap().len(), 0);
    }

    /// `kj ledger runs` lists the rc lifecycle run log after a real
    /// lifecycle fires, and `.data` stays the flat array-of-ids the kj
    /// list-command convention promises (same shape `ledger_list`/
    /// `ledger_rules` use).
    #[tokio::test]
    async fn ledger_runs_lists_a_run_after_a_lifecycle_fires() {
        use crate::kj::test_helpers::install_rc_script_file;

        let d = test_dispatcher().await;
        let c = console_caller(&d);
        install_rc_script_file(&d, "/config/rc/ledgertest/create/S00-noop.kai", "true").await;

        let created = d
            .dispatch(
                &[s("context"), s("create"), s(&crate::kj::test_helpers::rc_performer(&d, "ledgertest")), s("--name"), s("ledger-runs-ctx")],
                &c,
            )
            .await;
        assert!(created.is_ok(), "context create failed: {}", created.message());

        let result = d.dispatch(&[s("ledger"), s("runs")], &c).await;
        assert!(result.is_ok(), "{result:?}");
        assert!(result.message().contains("ledgertest"), "{}", result.message());
        assert!(result.message().contains("create"), "{}", result.message());
        // The run's directory shows as DIR, beside the context's performer.
        assert!(result.message().contains("PERFORMER") && result.message().contains("DIR"), "{}", result.message());
        assert!(!result.message().contains("TYPE"), "{}", result.message());
        assert!(result.message().contains("rc-ledgertest"), "names the performer: {}", result.message());

        let data = match &result {
            KjResult::Ok { data: Some(d), .. } => d.clone(),
            other => panic!("kj ledger runs must emit structured data: {other:?}"),
        };
        let ids = data.as_array().expect(".data must be a JSON array of run ids");
        assert_eq!(ids.len(), 1, "{data}");
        assert!(ids[0].is_string(), "{data}");
    }

    /// `kj ledger runs <run-id>` shows one run's metadata plus the
    /// per-script rows the lifecycle recorded for it.
    #[tokio::test]
    async fn ledger_runs_show_lists_one_runs_scripts() {
        use crate::kj::test_helpers::install_rc_script_file;

        let d = test_dispatcher().await;
        let c = console_caller(&d);
        install_rc_script_file(&d, "/config/rc/ledgertest2/create/S00-hello.kai", "echo hi").await;

        let created = d
            .dispatch(
                &[
                    s("context"), s("create"), s(&crate::kj::test_helpers::rc_performer(&d, "ledgertest2")), s("--name"), s("ledger-run-show-ctx")],
                &c,
            )
            .await;
        assert!(created.is_ok(), "context create failed: {}", created.message());

        let list = d.dispatch(&[s("ledger"), s("runs")], &c).await;
        let data = match &list {
            KjResult::Ok { data: Some(d), .. } => d.clone(),
            other => panic!("{other:?}"),
        };
        let run_id = data[0].as_str().expect("a run id string").to_string();

        let shown = d.dispatch(&[s("ledger"), s("runs"), s(&run_id)], &c).await;
        assert!(shown.is_ok(), "{shown:?}");
        assert!(shown.message().contains("S00-hello.kai"), "{}", shown.message());
        let obj = match &shown {
            KjResult::Ok { data: Some(v), .. } => v.clone(),
            other => panic!("kj ledger runs <id> must emit structured data: {other:?}"),
        };
        assert_eq!(obj["run_id"].as_str(), Some(run_id.as_str()));
        assert_eq!(obj["rc_dir"], "ledgertest2", "{obj}");
        assert_eq!(obj["performer"], "rc-ledgertest2", "{obj}");
        assert!(shown.message().contains("dir:          ledgertest2"), "{}", shown.message());
        assert!(shown.message().contains("performer:    rc-ledgertest2"), "{}", shown.message());
        let scripts = obj["scripts"].as_array().expect("scripts array");
        assert_eq!(scripts.len(), 1, "{obj}");
        assert!(
            scripts[0]["path"].as_str().unwrap().ends_with("S00-hello.kai"),
            "{obj}"
        );
    }

    /// `script_count` set and every intended script actually recorded:
    /// the header carries the count, but no "cut short" line — a matching
    /// count is not itself a signal of anything wrong.
    #[tokio::test]
    async fn ledger_runs_show_with_matching_script_count_has_no_short_run_line() {
        use crate::kj::test_helpers::install_rc_script_file;

        let d = test_dispatcher().await;
        let c = console_caller(&d);
        install_rc_script_file(&d, "/config/rc/ledgertest3/create/S00-hello.kai", "echo hi").await;

        let created = d
            .dispatch(
                &[s("context"), s("create"), s(&crate::kj::test_helpers::rc_performer(&d, "ledgertest3")), s("--name"), s("ledger-run-count-ok")],
                &c,
            )
            .await;
        assert!(created.is_ok(), "context create failed: {}", created.message());

        let list = d.dispatch(&[s("ledger"), s("runs")], &c).await;
        let data = match &list {
            KjResult::Ok { data: Some(d), .. } => d.clone(),
            other => panic!("{other:?}"),
        };
        let run_id = data[0].as_str().expect("a run id string").to_string();

        let shown = d.dispatch(&[s("ledger"), s("runs"), s(&run_id)], &c).await;
        assert!(shown.is_ok(), "{shown:?}");
        // The count comes from the lifecycle itself, not from the test.
        assert!(shown.message().contains("script_count: 1"), "{}", shown.message());
        assert!(!shown.message().contains("scripts were attempted"), "{}", shown.message());
        let obj = match &shown {
            KjResult::Ok { data: Some(v), .. } => v.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(obj["script_count"], serde_json::json!(1));
    }

    /// The whole point of `script_count`: fewer recorded script rows than
    /// intended must render an explicit line naming the gap, distinguishing
    /// a run cancelled part-way from a run where a script actually failed.
    #[tokio::test]
    async fn ledger_runs_show_with_short_script_count_names_the_gap() {
        use approval_ledger::{rc_runs, types::RcOutcome};

        let d = test_dispatcher().await;
        let c = console_caller(&d);

        // A run that stopped part-way cannot be produced by a lifecycle that
        // finishes, so drive the same writer calls the lifecycle makes and
        // simply stop early: three scripts intended, one recorded.
        let ctx = kaijutsu_types::ContextId::new();
        let run_id = {
            let db = d.kernel_db.lock();
            let conn = db.conn_for_ledger();
            let run_id = rc_runs::start_run(conn, ctx.as_bytes(), "ledgertest4", "create").unwrap();
            rc_runs::set_run_script_count(conn, &run_id, 3).unwrap();
            let seq = rc_runs::begin_run_script(conn, &run_id,
                "/config/rc/ledgertest4/create/S00-hello.kai", "echo hi", 1).unwrap();
            rc_runs::retain_run_script_result(conn, &run_id, seq, "{}", Some(0), 2).unwrap();
            rc_runs::mark_run_script_projected(conn, &run_id, seq, None, 3).unwrap();
            rc_runs::finish_settled_run(conn, &run_id, RcOutcome::Failed).unwrap();
            run_id
        };

        let shown = d.dispatch(&[s("ledger"), s("runs"), s(&run_id)], &c).await;
        assert!(shown.is_ok(), "{shown:?}");
        assert!(shown.message().contains("1 of 3 scripts were attempted"), "{}", shown.message());
        let obj = match &shown {
            KjResult::Ok { data: Some(v), .. } => v.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(obj["script_count"], serde_json::json!(3));
    }

    #[tokio::test]
    async fn ledger_runs_show_exposes_retained_result_and_pending_settlement() {
        use approval_ledger::{rc_runs, types::RcOutcome};
        let d = test_dispatcher().await;
        let execution = crate::rc::settlement::ScriptExecution::Completed {
            result: kaish_kernel::interpreter::ExecResult::success("retained rc output"), cancelled: false,
        };
        let captured = serde_json::to_value(&execution).unwrap();
        let run_id = {
            let db = d.kernel_db.lock();
            let conn = db.conn_for_ledger();
            let run = rc_runs::start_run(conn, ContextId::new().as_bytes(), "detail", "create").unwrap();
            rc_runs::set_run_script_count(conn, &run, 1).unwrap();
            let seq = rc_runs::begin_run_script(conn, &run, "/config/rc/detail/create/S00-output.kai", "echo output", 1).unwrap();
            rc_runs::retain_run_script_result(conn, &run, seq, &captured.to_string(), Some(0), 2).unwrap();
            assert!(rc_runs::finish_settled_run(conn, &run, RcOutcome::Failed).is_err());
            run
        };
        let shown = d.dispatch(&[s("ledger"), s("runs"), s(&run_id)], &console_caller(&d)).await;
        assert!(shown.is_ok(), "{shown:?}");
        assert!(shown.message().contains("settlement pending"), "{}", shown.message());
        let KjResult::Ok { data: Some(data), .. } = shown else { panic!("run detail must be structured"); };
        assert_eq!(data["intended_outcome"], "failed");
        assert_eq!(data["scripts"][0]["result"], captured);
        assert!(data["scripts"][0]["projected_at"].is_null());
    }

    /// An unknown run id errors loudly — never a blank "show" that could
    /// read as an empty-but-real run.
    #[tokio::test]
    async fn ledger_runs_show_of_an_unknown_id_errors_loudly() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let result = d.dispatch(&[s("ledger"), s("runs"), s("no-such-run")], &c).await;
        assert!(!result.is_ok());
        assert!(result.message().contains("no such run"), "{}", result.message());
    }

    // ── `--limit`/`--since`/`--origin`/`--status`/`--context`/`--verb` ──
    //
    // The pending queue is capped too (default 20), and truncation is
    // reported loudly when rows are cut. These tests seed rows DIRECTLY through
    // `approval_ledger`'s own write API (bypassing `run_gate`/kaish
    // entirely) so a 25-row queue doesn't mean 25 real gate round trips —
    // this is a CLI listing test, not another exercise of the gate.

    /// Insert `n` pending asks with caller-controlled, strictly increasing
    /// `created_at` timestamps (`start_ms`, `start_ms + step_ms`, ...) —
    /// not the DB's own-clock default, which can't be trusted to give
    /// distinct milliseconds across a tight loop. Deterministic ordering
    /// is the whole point: `--since`/`--limit`/newest-vs-oldest-first
    /// assertions need to know exactly which id is "older".
    fn seed_pending_asks(
        conn: &rusqlite::Connection,
        ctx: ContextId,
        principal: kaijutsu_types::PrincipalId,
        origin: approval_ledger::types::Origin,
        label: &str,
        n: usize,
        start_ms: i64,
        step_ms: i64,
    ) -> Vec<String> {
        (0..n)
            .map(|i| {
                let ask = approval_ledger::types::NewAsk {
                    context_id: ctx.as_bytes().to_vec(),
                    actor_id: principal.as_bytes().to_vec(),
                    reviewer_id: principal.as_bytes().to_vec(),
                    principal_id: principal.as_bytes().to_vec(),
                    origin,
                    instance: None,
                    tool: None,
                    hook_id: None,
                    description: format!("{label} {i}"),
                    statements: vec![],
                    authorized_label: None,
                    rc_run_id: None,
                    expires_at: None,
                    options: vec![],
                    signals: vec![],
                    cwd: None,
                    exec_source: None,
                    exec_stdin: None,
                    continuation_epoch: None,
                    env: vec![],
                };
                let request_id = approval_ledger::ask::create_ask(conn, &ask).unwrap();
                conn.execute(
                    "UPDATE approvals SET created_at = ?1 WHERE request_id = ?2",
                    rusqlite::params![start_ms + (i as i64) * step_ms, request_id],
                )
                .unwrap();
                request_id
            })
            .collect()
    }

    fn data_ids(result: &KjResult) -> Vec<String> {
        match result {
            KjResult::Ok { data: Some(v), .. } => v
                .as_array()
                .expect(".data must be an array")
                .iter()
                .map(|x| x.as_str().expect("array of id strings").to_string())
                .collect(),
            other => panic!("expected structured .data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ledger_list_default_limit_caps_the_pending_queue_and_says_so() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let ctx = c.inv.context_id.expect("test caller has a context");
        {
            let db = d.kernel_db.lock();
            seed_pending_asks(
                db.conn_for_ledger(),
                ctx,
                c.inv.principal_id,
                approval_ledger::types::Origin::ShellGate,
                "ask",
                25,
                1_000,
                10,
            );
        }

        let result = d.dispatch(&[s("ledger"), s("list")], &c).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(data_ids(&result).len(), 20, "default limit must cap the pending queue at 20");
        assert!(
            result.message().contains("showing 20 of 25"),
            "a truncated listing must say so loudly: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn ledger_list_no_truncation_notice_when_nothing_is_cut() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let ctx = c.inv.context_id.expect("test caller has a context");
        {
            let db = d.kernel_db.lock();
            seed_pending_asks(
                db.conn_for_ledger(),
                ctx,
                c.inv.principal_id,
                approval_ledger::types::Origin::ShellGate,
                "ask",
                3,
                1_000,
                10,
            );
        }

        let result = d.dispatch(&[s("ledger"), s("list")], &c).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(data_ids(&result).len(), 3);
        assert!(
            !result.message().to_lowercase().contains("showing"),
            "no truncation notice belongs on an untruncated listing: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn ledger_list_limit_flag_narrows_the_pending_queue() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let ctx = c.inv.context_id.expect("test caller has a context");
        {
            let db = d.kernel_db.lock();
            seed_pending_asks(
                db.conn_for_ledger(),
                ctx,
                c.inv.principal_id,
                approval_ledger::types::Origin::ShellGate,
                "ask",
                5,
                1_000,
                10,
            );
        }

        let result = d.dispatch(&[s("ledger"), s("list"), s("--limit"), s("2")], &c).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(data_ids(&result).len(), 2);
        assert!(result.message().contains("showing 2 of 5"), "{}", result.message());
    }

    #[tokio::test]
    async fn ledger_list_since_excludes_older_asks() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let ctx = c.inv.context_id.expect("test caller has a context");
        let now = kaijutsu_types::now_millis() as i64;
        let (old_ids, new_ids) = {
            let db = d.kernel_db.lock();
            let conn = db.conn_for_ledger();
            let old = seed_pending_asks(
                conn,
                ctx,
                c.inv.principal_id,
                approval_ledger::types::Origin::ShellGate,
                "old",
                2,
                now - 5 * 3_600_000, // 5 hours ago
                1,
            );
            let new = seed_pending_asks(
                conn,
                ctx,
                c.inv.principal_id,
                approval_ledger::types::Origin::ShellGate,
                "new",
                1,
                now - 60_000, // 1 minute ago
                1,
            );
            (old, new)
        };

        let result = d.dispatch(&[s("ledger"), s("list"), s("--since"), s("30m")], &c).await;
        assert!(result.is_ok(), "{result:?}");
        let ids = data_ids(&result);
        assert_eq!(ids, new_ids, "--since 30m must keep only the row inside the window");
        for old in &old_ids {
            assert!(!ids.contains(old), "an older row leaked through --since: {ids:?}");
        }
    }

    #[tokio::test]
    async fn ledger_list_bad_since_errors_loudly_instead_of_silently_matching_everything() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let result = d.dispatch(&[s("ledger"), s("list"), s("--since"), s("5x")], &c).await;
        assert!(!result.is_ok(), "garbage --since must be refused, not treated as \"no filter\"");
        assert!(result.message().contains("--since"), "{}", result.message());
        // Must be refused as a bad DURATION, not as an unrecognized flag —
        // otherwise this assertion would pass today for the wrong reason
        // (clap's own "unexpected argument '--since'" also contains the
        // substring "--since").
        assert!(
            !result.message().contains("unexpected argument"),
            "must be a duration-format error, not clap not recognizing --since at all: {}",
            result.message()
        );
    }

    #[tokio::test]
    async fn ledger_list_origin_filter_narrows_to_the_requested_origin() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let ctx = c.inv.context_id.expect("test caller has a context");
        let (hook_ids, shell_ids) = {
            let db = d.kernel_db.lock();
            let conn = db.conn_for_ledger();
            let hook = seed_pending_asks(conn, ctx, c.inv.principal_id, approval_ledger::types::Origin::Hook, "hook", 2, 1_000, 10);
            let shell =
                seed_pending_asks(conn, ctx, c.inv.principal_id, approval_ledger::types::Origin::ShellGate, "shell", 1, 2_000, 10);
            (hook, shell)
        };

        let result = d.dispatch(&[s("ledger"), s("list"), s("--origin"), s("hook")], &c).await;
        assert!(result.is_ok(), "{result:?}");
        let ids = data_ids(&result);
        for h in &hook_ids {
            assert!(ids.contains(h), "{ids:?}");
        }
        for sg in &shell_ids {
            assert!(!ids.contains(sg), "--origin hook must exclude shell_gate rows: {ids:?}");
        }
    }

    /// `--status <bad-value>` must fail at clap parse time naming the valid
    /// choices, same guarantee `--remember` already gets.
    #[tokio::test]
    async fn ledger_list_invalid_status_fails_at_parse_time() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let result = d.dispatch(&[s("ledger"), s("list"), s("--status"), s("bogus")], &c).await;
        assert!(!result.is_ok());
        assert!(result.message().contains("pending") && result.message().contains("allowed"), "{}", result.message());
    }

    /// `--status allowed` alone (no `--history`) must show
    /// allowed asks — the user should never have to pass both.
    #[tokio::test]
    async fn ledger_list_status_allowed_implies_history_without_the_flag() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        let kernel = d.kernel().clone();
        let caller = c.clone();
        let flows = d.kernel.ledger_flows().clone();
        let gate = tokio::spawn(async move { run_gate(&kernel, &caller, spec(), &flows, &crate::kj::gate_policy::no_config()).await });
        let request_id = wait_for_pending(&d).await;
        let allow = d.dispatch(&[s("ledger"), s("allow"), s(&request_id)], &answering_seat()).await;
        assert!(allow.is_ok(), "{allow:?}");
        let _ = gate.await;

        let result = d.dispatch(&[s("ledger"), s("list"), s("--status"), s("allowed")], &c).await;
        assert!(result.is_ok(), "{result:?}");
        assert!(
            data_ids(&result).contains(&request_id),
            "--status allowed alone must show the allowed ask without --history"
        );

        let pending = d.dispatch(&[s("ledger"), s("list")], &c).await;
        assert!(
            !data_ids(&pending).contains(&request_id),
            "a decided ask must not also show in the default pending queue"
        );
    }

    /// `kj ledger list`'s default excludes `claimed` on purpose (an
    /// answerer is already working it) — but `--status claimed` must still
    /// let someone see it deliberately.
    #[tokio::test]
    async fn ledger_list_status_claimed_shows_rows_hidden_by_default() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);

        let kernel = d.kernel().clone();
        let caller = c.clone();
        let flows = d.kernel.ledger_flows().clone();
        let gate = tokio::spawn(async move { run_gate(&kernel, &caller, spec(), &flows, &crate::kj::gate_policy::no_config()).await });
        let request_id = wait_for_pending(&d).await;
        {
            let db = d.kernel_db.lock();
            approval_ledger::claim::claim(db.conn_for_ledger(), &request_id, c.inv.principal_id.as_bytes()).unwrap();
        }

        let default_list = d.dispatch(&[s("ledger"), s("list")], &c).await;
        assert!(
            !data_ids(&default_list).contains(&request_id),
            "claimed rows stay out of the default queue — an answerer already owns it"
        );

        let claimed_list = d.dispatch(&[s("ledger"), s("list"), s("--status"), s("claimed")], &c).await;
        assert!(claimed_list.is_ok(), "{claimed_list:?}");
        assert!(
            data_ids(&claimed_list).contains(&request_id),
            "--status claimed must surface it deliberately"
        );

        let _ = d.dispatch(&[s("ledger"), s("deny"), s(&request_id)], &answering_seat()).await;
        let _ = gate.await;
    }

    #[tokio::test]
    async fn ledger_rules_limit_and_since_cap_and_report_truncation() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let ctx = c.inv.context_id.expect("test caller has a context");
        let mut rule_ids = Vec::new();
        {
            let db = d.kernel_db.lock();
            let conn = db.conn_for_ledger();
            for i in 0..3 {
                let ask = approval_ledger::types::NewAsk {
                    context_id: ctx.as_bytes().to_vec(),
                    actor_id: c.inv.actor_id.as_bytes().to_vec(),
                    reviewer_id: c.inv.reviewer_id.unwrap_or(c.inv.actor_id).as_bytes().to_vec(),
                    principal_id: c.inv.principal_id.as_bytes().to_vec(),
                    origin: approval_ledger::types::Origin::ShellGate,
                    instance: None,
                    tool: None,
                    hook_id: None,
                    description: format!("rule-ask-{i}"),
                    statements: vec![approval_ledger::types::NewPlanStatement {
                        statement_digest: format!("digest-{i}"),
                        rendered: format!("echo {i}"),
                        statement_kind: "command".into(),
                        commands: vec![],
                        vars: vec![],
                    }],
                    authorized_label: Some(format!("label-{i}")),
                    rc_run_id: None,
                    expires_at: None,
                    options: vec![],
                    signals: vec![],
                    cwd: None,
                    exec_source: None,
                    exec_stdin: None,
                    continuation_epoch: None,
                    env: vec![],
                };
                let request_id = approval_ledger::ask::create_ask(conn, &ask).unwrap();
                approval_ledger::decide::decide(
                    conn,
                    &request_id,
                    approval_ledger::decide::DecideInput { allow: true, ..Default::default() },
                )
                .unwrap();
                let rule = approval_ledger::rules::learn_from_approval(
                    conn,
                    &request_id,
                    0,
                    approval_ledger::types::RuleScope::Always,
                    true,
                    None,
                )
                .unwrap();
                conn.execute(
                    "UPDATE approval_rules SET created_at = ?1 WHERE rule_id = ?2",
                    rusqlite::params![1_000 + i as i64 * 10, rule.rule_id],
                )
                .unwrap();
                rule_ids.push(rule.rule_id);
            }
        }

        let result = d.dispatch(&[s("ledger"), s("rules"), s("--limit"), s("2")], &c).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(data_ids(&result).len(), 2);
        assert!(result.message().contains("showing 2 of 3"), "{}", result.message());
    }

    #[tokio::test]
    async fn ledger_runs_context_and_verb_filters_narrow_and_limit_truncates() {
        let d = test_dispatcher().await;
        let ctx_a = crate::kj::test_helpers::register_context(&d, Some("runs-ctx-a"), None, kaijutsu_types::PrincipalId::new());
        let ctx_b = crate::kj::test_helpers::register_context(&d, Some("runs-ctx-b"), None, kaijutsu_types::PrincipalId::new());
        let c = crate::kj::test_helpers::performer_caller(&d, ctx_a);

        let (run_a1, run_a2, run_b1) = {
            let db = d.kernel_db.lock();
            let conn = db.conn_for_ledger();
            let run_a1 = approval_ledger::rc_runs::start_run(conn, ctx_a.as_bytes(), "coder", "create").unwrap();
            conn.execute("UPDATE rc_runs SET started_at = ?1 WHERE run_id = ?2", rusqlite::params![1_000, run_a1])
                .unwrap();
            let run_a2 = approval_ledger::rc_runs::start_run(conn, ctx_a.as_bytes(), "coder", "fork").unwrap();
            conn.execute("UPDATE rc_runs SET started_at = ?1 WHERE run_id = ?2", rusqlite::params![2_000, run_a2])
                .unwrap();
            let run_b1 = approval_ledger::rc_runs::start_run(conn, ctx_b.as_bytes(), "coder", "create").unwrap();
            conn.execute("UPDATE rc_runs SET started_at = ?1 WHERE run_id = ?2", rusqlite::params![3_000, run_b1])
                .unwrap();
            (run_a1, run_a2, run_b1)
        };

        let by_context = d.dispatch(&[s("ledger"), s("runs"), s("--context"), s(&ctx_a.to_string())], &c).await;
        assert!(by_context.is_ok(), "{by_context:?}");
        let ids = data_ids(&by_context);
        assert!(ids.contains(&run_a1) && ids.contains(&run_a2), "{ids:?}");
        assert!(!ids.contains(&run_b1), "--context must exclude the other context's run: {ids:?}");

        let by_verb = d.dispatch(&[s("ledger"), s("runs"), s("--verb"), s("fork")], &c).await;
        assert!(by_verb.is_ok(), "{by_verb:?}");
        assert_eq!(data_ids(&by_verb), vec![run_a2.clone()], "--verb fork must narrow to just the fork run");

        let limited = d.dispatch(&[s("ledger"), s("runs"), s("--limit"), s("1")], &c).await;
        assert!(limited.is_ok(), "{limited:?}");
        assert!(limited.message().contains("showing 1 of 3"), "{}", limited.message());

        let bad_verb = d.dispatch(&[s("ledger"), s("runs"), s("--verb"), s("nonsense")], &c).await;
        assert!(!bad_verb.is_ok(), "an unwired verb must be refused at parse time, not silently accepted");
    }

    /// `--context` takes any context reference `kj context list` prints: the
    /// short id, a label, `.`. A run log is history, so an archived context
    /// resolves too.
    #[tokio::test]
    async fn ledger_runs_context_accepts_short_id_label_and_archived_contexts() {
        let d = test_dispatcher().await;
        let live = crate::kj::test_helpers::register_context(&d, Some("runs-live"), None, kaijutsu_types::PrincipalId::new());
        let old = crate::kj::test_helpers::register_context(&d, Some("runs-old"), None, kaijutsu_types::PrincipalId::new());
        let c = crate::kj::test_helpers::performer_caller(&d, live);
        let (run_live, run_old) = {
            let db = d.kernel_db.lock();
            let conn = db.conn_for_ledger();
            let run_live = approval_ledger::rc_runs::start_run(conn, live.as_bytes(), "coder", "create").unwrap();
            let run_old = approval_ledger::rc_runs::start_run(conn, old.as_bytes(), "coder", "create").unwrap();
            assert!(db.archive_context(old).unwrap());
            (run_live, run_old)
        };

        for (reference, want) in [
            (live.short(), &run_live),
            ("runs-live".to_string(), &run_live),
            (".".to_string(), &run_live),
            (old.short(), &run_old),
            ("runs-old".to_string(), &run_old),
        ] {
            let result = d.dispatch(&[s("ledger"), s("runs"), s("--context"), s(&reference)], &c).await;
            assert!(result.is_ok(), "--context {reference}: {result:?}");
            assert_eq!(data_ids(&result), vec![want.clone()], "--context {reference}");
        }
    }

    /// The hard cut: `kj ledger delegation` is gone with the delegation table.
    #[tokio::test]
    async fn ledger_has_no_delegation_verb() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        for argv in [vec![s("ledger"), s("delegation"), s("list")], vec![s("ledger"), s("delegation"), s("grant"), s("lead"), s("--to"), s("judge")]] {
            let result = d.dispatch(&argv, &c).await;
            assert!(!result.is_ok(), "{argv:?}");
            assert!(result.message().contains("unrecognized subcommand 'delegation'"), "{}", result.message());
        }
    }

    /// Escalation follows the one authority rule: the holder of the ask
    /// context's supervisor (here also its assigned reviewer) climbs; a sibling
    /// may not. Naming the next reviewer with `--to` is the lineage root's
    /// override alone.
    #[tokio::test]
    async fn escalate_follows_the_authority_rule_and_to_is_root_only() {
        let d = test_dispatcher().await;
        let ann = crate::kj::test_helpers::test_reviewer_principal();
        let [banto, coder, sibling, judge] = [PrincipalId::new(), PrincipalId::new(), PrincipalId::new(), PrincipalId::new()];
        let root = crate::kj::test_helpers::register_root_context(&d);
        let seat = crate::kj::test_helpers::register_context(&d, Some("banto-seat"), Some(root), ann);
        let lane = crate::kj::test_helpers::register_context(&d, Some("lane"), Some(seat), ann);
        {
            let db = d.kernel_db().lock();
            for (principal_id, name) in [(banto, "banto"), (coder, "coder"), (sibling, "sibling"), (judge, "judge")] {
                db.insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: Some("actor".into()),
                    ..character_row(principal_id, name)
                }).unwrap();
            }
            db.update_performer(seat, Some(banto)).unwrap();
            db.update_performer(lane, Some(coder)).unwrap();
        }
        let mut caller = crate::kj::test_helpers::test_caller();
        caller.inv.context_id = Some(lane);
        let caller = caller.with_actor(coder, Some(banto));
        let ask = gate_once(&d, &caller, spec()).await.ask.unwrap();
        let reviewer_of = || d.kernel_db().lock().get_approval(&ask.request_id).unwrap().unwrap().reviewer_id;
        assert_eq!(reviewer_of().as_deref(), Some(banto.as_bytes().as_slice()));
        let climb = [s("ledger"), s("escalate"), ask.request_id.clone()];
        let to_judge = [s("ledger"), s("escalate"), ask.request_id.clone(), s("--to"), s("judge")];

        let refused = d.dispatch(&climb, &caller.clone().with_actor(sibling, None)).await;
        assert!(!refused.is_ok());
        assert!(refused.message().contains(&format!(
            "only lane ({})'s supervisor (banto) or its lineage root (ann) may escalate its asks", lane.short()
        )), "{}", refused.message());
        let refused = d.dispatch(&to_judge, &caller.clone().with_actor(banto, None)).await;
        assert!(!refused.is_ok());
        assert!(refused.message().contains("only the lineage root (ann)") && refused.message().contains("--to"), "{}", refused.message());
        assert_eq!(reviewer_of().as_deref(), Some(banto.as_bytes().as_slice()), "a refused escalate changes nothing");

        let climbed = d.dispatch(&climb, &caller.clone().with_actor(banto, None)).await;
        assert!(climbed.is_ok(), "{}", climbed.message());
        assert_eq!(reviewer_of().as_deref(), Some(ann.as_bytes().as_slice()));
        let named = d.dispatch(&to_judge, &caller.clone().with_actor(ann, None)).await;
        assert!(named.is_ok(), "{}", named.message());
        assert_eq!(reviewer_of().as_deref(), Some(judge.as_bytes().as_slice()));
    }

    /// The lineage root of an ask's context may reclaim it from its
    /// assigned reviewer; another root, outside that lineage, may not.
    #[tokio::test]
    async fn the_lineage_root_reclaims_an_ask_and_another_root_cannot() {
        let d = test_dispatcher().await;
        let ann = crate::kj::test_helpers::test_reviewer_principal();
        let lead = PrincipalId::new();
        let bob = PrincipalId::new();
        let caller = crate::kj::test_helpers::registered_caller(&d);
        {
            let db = d.kernel_db().lock();
            for (principal_id, name, root) in [(lead, "lead", false), (bob, "bob", true)] {
                db.insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: Some(if root { "person" } else { "actor" }.into()),
                    root,
                    ..character_row(principal_id, name)
                }).unwrap();
            }
            db.assign_test_review(caller.inv.context_id.unwrap(), None, Some(lead)).unwrap();
        }
        let ask = gate_once(&d, &caller, spec()).await.ask.unwrap();
        let reclaim = [s("ledger"), s("escalate"), ask.request_id.clone(), s("--to"), s("ann")];
        let refused = d.dispatch(&reclaim, &caller.clone().with_actor(bob, None)).await;
        assert!(!refused.is_ok(), "bob is a root, but not this ask's lineage root: {}", refused.message());
        let reclaimed = d.dispatch(&reclaim, &caller.clone().with_actor(ann, None)).await;
        assert!(reclaimed.is_ok(), "{}", reclaimed.message());
        let row = d.kernel_db().lock().get_approval(&ask.request_id).unwrap().unwrap();
        assert_eq!(row.reviewer_id.as_deref(), Some(ann.as_bytes().as_slice()));
    }

    /// Naming the next reviewer of a held drift is the person's own act, as
    /// releasing it is: the lineage root's `kj` session needs its user key
    /// for `--to` on a drift ask, though not for any other origin's.
    #[tokio::test]
    async fn escalate_to_on_a_drift_ask_needs_the_user_key() {
        let d = test_dispatcher().await;
        let ann = crate::kj::test_helpers::test_reviewer_principal();
        let lead = PrincipalId::new();
        let judge = PrincipalId::new();
        let caller = crate::kj::test_helpers::registered_caller(&d);
        {
            let db = d.kernel_db().lock();
            for (principal_id, name) in [(lead, "lead"), (judge, "judge")] {
                db.insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: Some("actor".into()),
                    ..character_row(principal_id, name)
                }).unwrap();
            }
            db.assign_test_review(caller.inv.context_id.unwrap(), None, Some(lead)).unwrap();
        }
        let amy_caller = caller.clone().with_actor(ann, None);
        let drift = gate_once(&d, &caller, GateSpec { origin: approval_ledger::types::Origin::Drift, ..spec() }).await.ask.unwrap();
        let plain = gate_once(&d, &caller, spec()).await.ask.unwrap();
        let reviewer_of = |id: &str| d.kernel_db().lock().get_approval(id).unwrap().unwrap().reviewer_id;

        let refused = d.dispatch(&[s("ledger"), s("escalate"), drift.request_id.clone(), s("--to"), s("judge")], &amy_caller).await;
        assert!(!refused.is_ok(), "no user key, no --to on a drift ask: {}", refused.message());
        assert_eq!(reviewer_of(&drift.request_id).as_deref(), Some(lead.as_bytes().as_slice()), "nothing moved");
        let other = d.dispatch(&[s("ledger"), s("escalate"), plain.request_id.clone(), s("--to"), s("judge")], &amy_caller).await;
        assert!(other.is_ok(), "another origin is unaffected: {}", other.message());

        d.kernel().register_session_user_key(caller.inv.session_id, std::sync::Arc::new(|| true));
        let allowed = d.dispatch(&[s("ledger"), s("escalate"), drift.request_id.clone(), s("--to"), s("judge")], &amy_caller).await;
        assert!(allowed.is_ok(), "{}", allowed.message());
        assert_eq!(reviewer_of(&drift.request_id).as_deref(), Some(judge.as_bytes().as_slice()));
    }

    /// With the lineage root retired, nobody may name a reviewer with
    /// `--to`, and the assigned reviewer's climb refuses by name at the
    /// retired holder above it rather than skipping it.
    #[tokio::test]
    async fn with_the_lineage_root_retired_to_is_refused_and_the_climb_names_the_retired_holder() {
        let d = test_dispatcher().await;
        let ann = crate::kj::test_helpers::test_reviewer_principal();
        let lead = PrincipalId::new();
        let judge = PrincipalId::new();
        let caller = crate::kj::test_helpers::registered_caller(&d);
        {
            let db = d.kernel_db().lock();
            for (principal_id, name) in [(lead, "lead"), (judge, "judge")] {
                db.insert_character(&crate::kernel_db::CharacterRow {
                    rc_dir: Some("actor".into()),
                    ..character_row(principal_id, name)
                }).unwrap();
            }
            db.assign_test_review(caller.inv.context_id.unwrap(), None, Some(lead)).unwrap();
        }
        let ask = gate_once(&d, &caller, spec()).await.ask.unwrap();
        d.kernel_db().lock().conn_for_ledger().execute(
            "UPDATE characters SET retired_at = 1 WHERE principal_id = ?1", [ann.as_bytes().as_slice()],
        ).unwrap();
        let reviewer = caller.with_actor(lead, Some(lead));
        let result = d.dispatch(&[s("ledger"), s("escalate"), ask.request_id.clone(), s("--to"), s("judge")], &reviewer).await;
        assert!(!result.is_ok(), "--to is the lineage root's override: {}", result.message());
        assert!(result.message().contains("only the lineage root (none)"), "{}", result.message());
        let climb = d.dispatch(&[s("ledger"), s("escalate"), ask.request_id.clone()], &reviewer).await;
        assert!(!climb.is_ok(), "{}", climb.message());
        assert!(climb.message().contains("ann") && climb.message().contains("retired"), "{}", climb.message());
        let row = d.kernel_db().lock().get_approval(&ask.request_id).unwrap().unwrap();
        assert_eq!(row.reviewer_id.as_deref(), Some(lead.as_bytes().as_slice()));
    }

    /// Omitting `--to` continues the walk reviewer resolution made: past
    /// the ancestor that yielded the current reviewer, to the next
    /// responsible character above it.
    #[tokio::test]
    async fn ledger_escalate_without_to_climbs_to_the_next_responsible_character() {
        let d = test_dispatcher().await;
        let banto = PrincipalId::new();
        let ann = crate::kj::test_helpers::test_reviewer_principal();
        let mut caller = crate::kj::test_helpers::test_caller();
        let root = crate::kj::test_helpers::register_context(&d, Some("escalate-root"), None, caller.inv.principal_id);
        let lane = crate::kj::test_helpers::register_context(&d, Some("escalate-lane"), Some(root), caller.inv.principal_id);
        caller.inv.context_id = Some(lane);
        {
            let db = d.kernel_db().lock();
            db.insert_character(&crate::kernel_db::CharacterRow {
                rc_dir: Some("banto".into()),
                ..character_row(banto, "banto")
            }).unwrap();
            db.update_performer(root, Some(ann)).unwrap();
            db.assign_test_review(lane, None, Some(banto)).unwrap();
        }
        let ask = gate_once(&d, &caller, spec()).await.ask.unwrap();
        let reviewer = caller.clone().with_actor(banto, Some(banto));
        let result = d.dispatch(&[s("ledger"), s("escalate"), ask.request_id.clone()], &reviewer).await;
        assert!(result.is_ok(), "{}", result.message());
        let row = d.kernel_db().lock().get_approval(&ask.request_id).unwrap().unwrap();
        assert_eq!(row.reviewer_id.as_deref(), Some(ann.as_bytes().as_slice()));

        // One more climb has nowhere to go: ann is responsible for the
        // root of this chain.
        let amy_reviewer = caller.with_actor(ann, Some(ann));
        let at_root = d.dispatch(&[s("ledger"), s("escalate"), ask.request_id.clone()], &amy_reviewer).await;
        assert!(!at_root.is_ok(), "{}", at_root.message());
        assert!(at_root.message().contains("at the top") && at_root.message().contains("escalate-root"), "{}", at_root.message());
    }

    /// Omitting `--to` when the ask's current reviewer is already the one
    /// responsible for the root of its chain refuses, naming that
    /// character, instead of guessing a target or falling back to the
    /// configured default.
    #[tokio::test]
    async fn ledger_escalate_without_to_refuses_at_a_root() {
        let d = test_dispatcher().await;
        let ann = crate::kj::test_helpers::test_reviewer_principal();
        let caller = crate::kj::test_helpers::registered_caller(&d);
        {
            let db = d.kernel_db().lock();
            db.assign_test_review(caller.inv.context_id.unwrap(), None, Some(ann)).unwrap();
        }
        let ask = gate_once(&d, &caller, spec()).await.ask.unwrap();
        let reviewer = caller.with_actor(ann, Some(ann));
        let result = d.dispatch(&[s("ledger"), s("escalate"), ask.request_id.clone()], &reviewer).await;
        assert!(!result.is_ok());
        assert!(result.message().contains("at the top"), "{}", result.message());
        let row = d.kernel_db().lock().get_approval(&ask.request_id).unwrap().unwrap();
        assert_eq!(
            row.reviewer_id.as_deref(), Some(ann.as_bytes().as_slice()),
            "a refused escalate must not change the ask's reviewer",
        );
    }

    mod dispatch_wiring {
        use super::*;
        use crate::kj::test_helpers::s;

        /// `kj ledger` reads the kernel DB, not a context — it must work
        /// from a shell with no context joined (the place a human goes to
        /// answer a gate).
        #[tokio::test]
        async fn ledger_works_without_a_joined_context() {
            let d = test_dispatcher().await;
            let c = KjCaller::new(crate::invocation::Invocation::new(kaijutsu_types::PrincipalId::new(), None, kaijutsu_types::SessionId::new()));
            let result = d.dispatch(&[s("ledger"), s("list")], &c).await;
            assert!(result.is_ok(), "{result:?}");
        }
    }

    /// The caller an rc `tick` shell presents: the system principal, privileged,
    /// serving `ctx`.
    fn tick_shaped(ctx: ContextId) -> KjCaller {
        let mut caller = crate::kj::test_helpers::test_caller();
        caller.inv.principal_id = kaijutsu_types::PrincipalId::system();
        caller.inv.actor_id = kaijutsu_types::PrincipalId::system();
        caller.inv.reviewer_id = None;
        caller.inv.context_id = Some(ctx);
        caller.privileged = true;
        caller
    }

    /// `--answerable` leaves out the asks the served context's own character
    /// raised, even when the rc shell runs as the privileged system principal.
    #[tokio::test]
    async fn answerable_in_a_tick_shell_leaves_out_the_served_contexts_own_asks() {
        let d = test_dispatcher().await;
        let c = registered_caller(&d);
        let ctx = c.inv.context_id.unwrap();
        let first = gate_once(&d, &c, spec()).await;
        assert_eq!(first.verdict, crate::kj::gate::GateVerdict::Pending);

        let own = d.dispatch(&[s("ledger"), s("list"), s("--answerable")], &tick_shaped(ctx)).await;
        assert!(own.is_ok(), "{own:?}");
        assert!(data_ids(&own).is_empty(), "the context's own ask is not its to answer: {own:?}");

        // The character that reviews it, serving another context, still sees it.
        let reviewer = crate::kj::test_helpers::test_reviewer_principal();
        let other = register_context(&d, None, None, reviewer);
        d.kernel_db.lock().update_performer(other, Some(reviewer)).unwrap();
        let seen = d.dispatch(&[s("ledger"), s("list"), s("--answerable")], &tick_shaped(other)).await;
        assert_eq!(data_ids(&seen).len(), 1, "the reviewer's tick sees the ask: {seen:?}");
    }

    #[tokio::test]
    async fn ledger_show_redacts_concealed_private_and_isolated_refusal_ask_details() {
        use approval_ledger::ask::create_ask;
        use approval_ledger::decide::{Answerer, DecideInput, decide};
        use approval_ledger::types::{NewAsk, Origin};
        let d = test_dispatcher().await;
        let owner = PrincipalId::new();
        let reviewer = PrincipalId::new();
        let iso = register_context(&d, Some("isolated-secret"), None, owner);
        d.kernel_db.lock().set_context_isolated(iso, owner).unwrap();
        let req = {
            let db = d.kernel_db.lock();
            let req = create_ask(db.conn_for_ledger(), &NewAsk {
                context_id: iso.as_bytes().to_vec(),
                actor_id: owner.as_bytes().to_vec(),
                reviewer_id: reviewer.as_bytes().to_vec(),
                principal_id: owner.as_bytes().to_vec(),
                origin: Origin::Refusal,
                instance: Some("secret.inst".into()),
                tool: Some("secret_tool".into()),
                hook_id: None,
                description: "top-secret-description".into(),
                statements: vec![],
                authorized_label: Some("secret-label".into()),
                rc_run_id: None,
                expires_at: None,
                options: vec![],
                signals: vec![],
                cwd: Some("/secret/cwd".into()),
                exec_source: Some("echo TOP_SECRET".into()),
                exec_stdin: None,
                continuation_epoch: None,
                env: vec![approval_ledger::types::NewAskEnv { name: "SECRET_KEY".into(), value: Some("SECRET_VAL".into()) }],
            }).unwrap();
            decide(db.conn_for_ledger(), &req, DecideInput {
                allow: false,
                decided_by: Some(Answerer { principal: reviewer.as_bytes(), context: None }),
                ..Default::default()
            }).unwrap();
            req
        };
        let caller = test_caller();
        let shown = d.dispatch(&[s("ledger"), s("show"), s("--verbose"), req], &caller).await;
        let text = shown.message();
        for needle in ["top-secret-description", "secret-label", "TOP_SECRET", "/secret/cwd", "SECRET_KEY", "SECRET_VAL", "secret.inst", "secret_tool"] {
            assert!(!text.contains(needle), "kj ledger show leaked '{needle}': {text}");
        }
    }
}
